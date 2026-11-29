"""
Timetables for the app's planner, boards and trips, from GTFS feeds: a first source set in HUB_CIS_URL
and transiq for the rest.

Feeds are downloaded once a day into HUB_GTFS_DIR, loaded into memory (about 620k stop
times for all of Slovakia) and swapped in whole, so requests never see a half-built one.
Stops of all feeds with the same name are one station ("Zvolen, AS" is served by several
carriers), so changes between carriers work. Connections use the Connection Scan Algorithm.

Times inside a day are seconds since the day's GTFS base (noon minus 12 h, local time),
which keeps daylight-saving days right.
"""
import array
import bisect
import collections
import ctypes
import functools
import csv
import hashlib
import io
import json
import math
import os
import re
import threading
import time
import traceback
import unicodedata
import urllib.error
import urllib.request
import zipfile
from datetime import date, datetime, timedelta
from email.utils import formatdate
from pathlib import Path
from zoneinfo import ZoneInfo

ZONE = ZoneInfo("Europe/Bratislava")
FEED_URL = os.environ.get("HUB_GTFS_URL", "https://transiq.xhyrom.dev/gtfs/sk/{}.zip")
# A feed source tried first ("{}" is the feed's name); a feed it doesn't have (404) comes from FEED_URL. Empty: FEED_URL only.
CIS_URL = os.environ.get("HUB_CIS_URL", "")
# Buses only for now: add "zsr" for trains (zssk.zip is the same feed again).
DEFAULT_FEEDS = ",".join([
    "sad-zvolen-as", "sad-lucenec-as", "sad-zilina-as", "sad-trencin-as", "sad-prievidza-as",
    "sad-poprad-as", "sad-presov-sk", "sad-humenne-as", "sad-dunajska-streda-as", "arriva-liorbus-as",
    "arriva-michalovce-as", "arriva-nitra-as", "arriva-nove-zamky-as", "arriva-trnava-as", "eurobus-as",
    "ids-bk_regional", "dpmp", "slovak-lines-express-as", "regiojet-as", "a-express-sro",
    "cestovna-kancelaria-daka", "zsr", "dpb", "mhd-pezinok", "mhd-malacky", "mhd-topolcany"])
# 1.56.0: feeds published openly by their owners, fetched from there (all CC BY 4.0; named on the website's and the
# app's Data sources pages). A feed not listed here comes from our CIS conversion, else transiq.
FEED_SOURCES = {
    # 1.57.0: ŽSR's trains from the national open data catalogue (CC BY 1.0); its download link changes with every
    # upload, so the catalogue is asked for the current one.
    "zsr": "nkod:ebeeedf1-aca2-451a-bdc0-35d536714888",
    "dpb": "https://www.arcgis.com/sharing/rest/content/items/aba12fd2cbac4843bc7406151bc66106/data",  # data.bratislava.sk
    "mhd-pezinok": "https://github.gtfs.sk/azlines/pezinok.zip",      # gtfs.sk
    "mhd-malacky": "https://github.gtfs.sk/azlines/malacky.zip",
    "mhd-topolcany": "https://github.gtfs.sk/azlines/topolcany.zip",
}
# City feeds name their stops without the town ("Hlavná stanica"); the town goes in front, as in the regional feeds
# ("Bratislava, Hlavná stanica"), unless the name starts with a village the other feeds know ("Malé Bedzany, rázcestie").
FEED_TOWN = {"dpb": "Bratislava", "mhd-pezinok": "Pezinok", "mhd-malacky": "Malacky", "mhd-topolcany": "Topoľčany"}


def source_url(feed):
    """Where a FEED_SOURCES feed is downloaded from now ("nkod:<dataset>": the catalogue's current file)."""
    url = FEED_SOURCES[feed]
    if not url.startswith("nkod:"):
        return url
    body = json.dumps({"language": "sk", "page": 1, "pageSize": 1, "filters": {"id": [url[5:]]}, "requiredFacets": []}).encode()
    request = urllib.request.Request("https://data.slovensko.sk/datasets/search", body, {"Content-Type": "application/json",
                                                                                       "User-Agent": "emhub"})
    with urllib.request.urlopen(request, timeout=60) as response:
        item = json.load(response)["items"][0]
    return next(d["downloadUrl"] for d in item["distributions"] if d.get("downloadUrl"))


# ŽSR writes its stations short and without a comma ("Zvolen osob.st.", "Žiar n.Hronom"); the apps show them as the bus
# stops are written: "Zvolen, osobná stanica", "Žiar nad Hronom, železničná stanica". Abroad ("Praha hl.n.") stays.
RAIL_FEEDS = {"zsr"}
RAIL_WORDS = [(r"\bosob\.\s*st\.?", "osobná stanica"), (r"\bhl\.\s*st\.?", "hlavná stanica"),
              (r"\bnákl\.\s*st\.?", "nákladná stanica"), (r"\bzast\.?$", "zastávka"),
              (r"\bn\.\s*(?=\w)", "nad "), (r"\bp\.\s*(?=\w)", "pod ")]


def rail_name(name, towns):
    """towns: folded town -> the town as the bus stops write it."""
    full = name.strip()
    for pattern, words in RAIL_WORDS:
        full = re.sub(pattern, words, full)
    parts = [p for p in re.split(r"[\s,\-]+", full) if p]
    for k in range(len(parts), 0, -1):
        town = towns.get(town_key(" ".join(parts[:k])))
        if town:
            return f"{town}, {' '.join(parts[k:]) or 'železničná stanica'}"
    return full


# 1.57.0: the three kinds of transport the apps can switch: buses between towns, city transport, trains.
GROUPS = ("bus", "city", "rail")
OLD_APPS = frozenset({"bus", "city"})   # a request without "modes": an app from before trains


def parse_groups(text):
    """The "modes" parameter ("bus,city,rail") as a set; missing or empty: buses and city transport, as before trains."""
    groups = frozenset(x for x in str(text or "").split(",") if x in GROUPS)
    return groups or OLD_APPS


def trip_group(trip):
    if trip[5] == "rail":
        return "rail"
    return "city" if trip[0] in CITY_FEEDS or trip[5] in ("tram", "trolleybus") else "bus"


def with_town(name, town, known, lat=None, lon=None):
    """known: town or village -> where its stops are. A village keeps its own name only when it is near (Topoľčany's
    "Malé Bedzany"); Bratislava's "Studená" is a street there, not the village by Fiľakovo."""
    first = name.split(",")[0].strip()
    near = lat is not None and any(meters(lat, lon, a, b) < 15_000 for a, b in known.get(first, ()))
    return name if first == town or near else f"{town}, {name}"


def town_key(town):
    """A town's name for matching, abbreviations written out: "Žiar n.Hronom" and "Žiar nad Hronom" are one town."""
    for pattern, words in RAIL_WORDS[4:]:
        town = re.sub(pattern, words, town)
    return " ".join(fold(town))

CHANGE_S = 60             # changing vehicles at one station (cp.sk allows 1 min at the same stop, EM-0022)
WALK_M = 500              # stations this close are joined by a footpath (EM-0105: Zvolen EUROPA SC - Nám.SNP is 415 m)
WALK_SPEED = 1.2 / 1.3    # m/s along a straight line (streets are ~30 % longer)
SAME_NAME_M = 1500        # same-named stops further apart are different stations
DAYS_BACK, DAYS_AHEAD = 2, 120
CONTINUE_S = 30 * 60       # a bus going on as another trip (same block) waits at most this long between them
MAX_VEHICLES = 6          # a connection uses at most this many buses
MAX_TRAVEL_S = 24 * 3600  # and leaves within this long (a village's first bus may be tomorrow)
SLACK_S, SLACK_SHARE = 10 * 60, 0.15  # a journey with fewer changes may arrive this much later
MODES = {0: "tram", 2: "rail", 3: "bus", 11: "trolleybus", 200: "coach"}
NEVER = ("deleted", "")    # the service of a trip whose stops were deleted in the map editor: no day
CITY_FEED = "sad-zvolen-as-city"   # S.A.D. Zvolen city buses read from sadzv (sadzv.collect)
DPMBB_FEED = "dpmbb"                # Banská Bystrica's lines 1-8 from DPMBB's published timetables (dpmbb.json)
CITY_FEEDS = {CITY_FEED, DPMBB_FEED, "dpb", "mhd-pezinok", "mhd-malacky", "mhd-topolcany", "dpmp"}   # city transport (the "city" group)
def city_operator(lat):
    """sadzv doesn't say who runs a line (DPMBB or S.A.D. Zvolen in Banská Bystrica), so name the city's transport."""
    return "MHD Banská Bystrica" if lat and lat > 48.66 else "MHD Zvolen"
PORTAL_M = 400                     # a bus on the city's map page this close to where a trip should be runs that trip
START_S = 240                      # a bus that left its first stop (fleet data) this near a trip's time there runs that trip
CITY_REUSE_DAYS = 14               # a day read from sadzv stands in for later days of its kind this long


def mode_of(route_type):
    t = int(route_type or 3)
    return MODES.get(t) or ("rail" if 100 <= t < 200 else "coach" if 200 <= t < 300 else "bus")


def fold(text):
    """Lowercase ASCII words: "Zvolen,,Zlatý Potok" -> ["zvolen", "zlaty", "potok"]."""
    plain = unicodedata.normalize("NFD", text).encode("ascii", "ignore").decode().lower()
    return re.findall(r"[a-z0-9]+", plain)


def clean_name(name):
    """CIS names use ",," for a missing part: "Banská Bystrica,,Magurská otoč." -> "Banská Bystrica, Magurská otoč."."""
    return ", ".join(" ".join(p.split()) for p in name.split(",") if p.strip())


def meters(lat1, lon1, lat2, lon2):
    x = math.radians(lon2 - lon1) * math.cos(math.radians((lat1 + lat2) / 2))
    return math.hypot(x, math.radians(lat2 - lat1)) * 6_371_000


def seconds(text):
    h, m, s = text.split(":")
    return int(h) * 3600 + int(m) * 60 + int(s)


def base_epoch(day):
    """GTFS times count from noon minus 12 hours (differs from midnight on DST days)."""
    return int(datetime(day.year, day.month, day.day, 12, tzinfo=ZONE).timestamp()) - 43200


# ------------------------------------------------------------------ stop search

def prefix_match(token, words, i):
    """Can `token` be split into non-empty prefixes of words[i], words[i+1], ...? Returns words used, or 0."""
    if i >= len(words):
        return 0
    w = words[i]
    if len(w) >= 3 and len(token) > len(w) and token.startswith(w):
        return 1  # the timetable abbreviates, the rider doesn't: "nabrezie" -> "Štadlerovo nábr."
    for k in range(min(len(token), len(w)), 0, -1):
        if token[:k] != w[:k]:
            continue
        if k == len(token):
            return 1
        rest = prefix_match(token[k:], words, i + 1)
        if rest:
            return 1 + rest
    return 0


def word_index(names):
    """
    {key: [n]} of names (lists of words) a typed word can start in: its first letter, and its first two letters, which
    prefix_match finds in one word (w[:2], also an abbreviation of 3+ letters) or as the starts of two in a row.
    """
    index = {}
    for n, words in enumerate(names):
        keys = {w[0] for w in words if w} | {w[:2] for w in words if len(w) >= 2} | {a[0] + b[0] for a, b in zip(words, words[1:]) if a and b}
        for key in keys:
            index.setdefault(key, []).append(n)
    return index


def candidates(index, token):
    """The names that the first typed word can match (match_score needs it to start a word)."""
    return index.get(token[:2], ())


def match_score(tokens, words):
    """
    cp.sk-style shortcuts: each typed word starts a word of the name, in order, words may be
    skipped ("zvol zla po kon", "z z p k" -> "Zvolen, Zlatý Potok konečná"), and one typed
    word may cover several ("bb as" -> "Banská Bystrica, AS"). None = no match; higher is better.
    """
    best = None

    def go(t, i, penalty, first):
        nonlocal best
        if t == len(tokens):
            # Starting at the town and typing whole words rank first; busier stations break ties.
            score = -penalty + (4 if first == 0 else 0) + (2 if tokens[-1] == words[i - 1] else 0)
            best = score if best is None else max(best, score)
            return
        for j in range(i, len(words)):
            used = prefix_match(tokens[t], words, j)
            if used:
                go(t + 1, j + used, penalty + (j - i) * 3 * (t > 0) + (used - 1) * 2, j if t == 0 else first)

    go(0, 0, 0, 0)
    return best


# ------------------------------------------------------------------ the loaded timetable

class Timetable:
    def __init__(self, feeds, today=None, city=(), dpmbb=None):
        """feeds: {name: path to GTFS zip}; city: days of city buses read by sadzv.collect."""
        today = today or datetime.now(ZONE).date()
        self.built = time.time()
        self.first_day = today - timedelta(days=DAYS_BACK)
        self.station_ids, self.names, self.lat, self.lon, self.words, self.weight = [], [], [], [], [], []
        self.by_id = {}
        self.trips = []          # (feed, trip_id, line, headsign, operator, mode, service, stations, arr, dep, platforms)
        self.trip_index = {}
        self.services = {}       # (feed, service_id) -> set of day numbers since first_day
        self.feeds = {}
        self.city = {}           # trip index -> (lineId, route, trip number, line, sadzv platform ids) of city buses
        self.city_platforms = {} # sadzv platform id (str) -> [name, lat, lon, number, stop id]
        self._days = {}
        self._city_day = (None, {})  # (day number, {(sadzv line id, trip number): trip index}) for trusted()
        self._lock = threading.Lock()
        self._building = threading.Lock()
        self.city_rows, self.platforms_of = {}, {}
        self.base_trips = {}     # trip index -> the timetable's own trip, for regional buses whose stops were set by hand
        self.feed_blocks = {}    # (feed, trip_id) -> (feed, block_id): GTFS blocks, one vehicle
        stops = {}               # (feed, stop_id) -> (name, lat, lon, platform)
        raw_trips = []
        for feed, path in feeds.items():
            try:
                self._read_feed(feed, path, stops, raw_trips)
            except Exception:  # noqa: BLE001 - one broken feed must not take the others down
                traceback.print_exc()
                log(f"{feed}: could not read the feed")
                self.feeds[feed] = "failed"
        station_of = self._stations(stops)
        for feed, trip_id, line, headsign, operator, mode, service, rows in raw_trips:
            rows.sort()
            ids = [station_of.get((feed, r[1])) for r in rows]
            keep = [k for k, s in enumerate(ids) if s is not None]
            if len(keep) < 2:
                continue
            self.trip_index[(feed, trip_id)] = len(self.trips)
            self.trips.append((feed, trip_id, line, headsign, operator, mode, service,
                               tuple(ids[k] for k in keep), tuple(rows[k][2] for k in keep),
                               tuple(rows[k][3] for k in keep), tuple(stops[(feed, rows[k][1])][3] for k in keep)))
            for s in ids:
                if s is not None:
                    self.weight[s] += 1
        # Stops moved by hand first: city buses join our stops where they really are (Part.cesta and Part.cesta ČS PL
        # were swapped, so lines 7 and 8 went by the petrol station), then again for the stops the city buses add.
        self.apply_stop_edits()
        try:
            self._add_city(city)
        except Exception:  # noqa: BLE001 - the regional timetable still works without city buses
            traceback.print_exc()
            log("city buses: could not add them")
        try:
            self._add_dpmbb(dpmbb)
        except Exception:  # noqa: BLE001 - the rest of the timetable still works without them
            traceback.print_exc()
            log("DPMBB: could not add its trips")
        try:
            self._add_extra()
        except Exception:  # noqa: BLE001 - a bad approved submission must not stop the timetable
            traceback.print_exc()
            log("riders' submissions: could not add them")
        self.apply_routes()  # regional ways too (city ones were done in _add_city), also with no city buses read
        self.apply_stop_edits()
        self.apply_station_edits()
        self._footpaths()
        self.link()

    # ---- buses that go on as another trip (passengers stay on)

    def link(self):
        """
        Trips one bus runs one after another, passengers staying on (60103 into Krupina goes on as 60104 to Zvolen):
        GTFS blocks (our CIS feeds take them from the timetables' "pokračuje na linke" notes) and the links admins set
        in emHUB (city buses have no such data). Called again when an admin changes a link.
        """
        groups = {}
        for key, block in self.feed_blocks.items():
            t = self.trip_index.get(key)
            if t is not None:
                groups.setdefault(block, []).append(t)
        blocks = [g for g in groups.values() if len(g) > 1]
        self.block_of = {t: i for i, g in enumerate(blocks) for t in g}  # the timetables' own
        self.manual = {}  # link id -> (trips it ends, trips it goes on as)
        if edits.get("links"):
            ends, starts = {}, {}
            for t, trip in enumerate(self.trips):
                ends.setdefault((line_key(trip[2]), self.station_ids[trip[7][-1]], trip[8][-1]), []).append(t)
                starts.setdefault((line_key(trip[2]), self.station_ids[trip[7][0]], trip[9][0]), []).append(t)
            for x in edits["links"]:
                a = ends.get((line_key(x["fromLine"]), x["fromStop"], x["arrival"]), [])
                b = starts.get((line_key(x["toLine"]), x["toStop"], x["departure"]), [])
                self.manual[x["id"]] = (a, b)
                if a and b:
                    blocks.append(a + b)
        self.blocks = blocks
        self._chains = {}
        with self._lock:
            self._days.clear()

    def goes_on(self, a, b):
        """Trip b can carry on trip a's bus: it leaves from where a ends (or 400 m from it), at most CONTINUE_S later."""
        ta, tb = self.trips[a], self.trips[b]
        gap = tb[9][0] - ta[8][-1]
        sa, sb = ta[7][-1], tb[7][0]
        if not 0 <= gap <= CONTINUE_S:
            return False
        return sa == sb or None not in (self.lat[sa], self.lat[sb]) and meters(self.lat[sa], self.lon[sa], self.lat[sb], self.lon[sb]) <= 400

    def continuations(self, n):
        """{trip index: the trip its bus goes on as} on day n (days since first_day), in the order they run."""
        found = self._chains.get(n)
        if found is None:
            found = {}
            for group in self.blocks:
                running = sorted((t for t in set(group) if n in self.services.get(self.trips[t][6], ())), key=lambda t: self.trips[t][9][0])
                for a, b in zip(running, running[1:]):
                    if a not in found and self.goes_on(a, b):
                        found[a] = b
            self._chains[n] = found
        return found

    def through(self, t, n):
        """
        Trip t's stops on day n and then those of each trip its bus goes on as: [(arriving trip, k, leaving trip, k)].
        Where one ends and the next starts at the same stop, that's one stop (arrival of the first, departure of the next).
        """
        out = [(t, k, t, k) for k in range(len(self.trips[t][7]))]
        nxt, seen = self.continuations(n), {t}
        while nxt.get(t) is not None and nxt[t] not in seen:
            prev, t = t, nxt[t]
            seen.add(t)
            rest = [(t, k, t, k) for k in range(len(self.trips[t][7]))]
            if self.trips[prev][7][-1] == self.trips[t][7][0]:
                out[-1] = (prev, out[-1][1], t, 0)
                rest = rest[1:]
            out += rest
        return out

    def _add_extra(self):
        """
        Stops and connections riders sent in and an admin approved (2.17.0: the timetable lacked them, e.g. a bus only
        cp.sk knew). A trip runs on its weekdays, between the stations named, at the times given.
        """
        for st in edits.get("extra_stations", []):
            if st["id"] in self.by_id:
                continue
            self.station_ids.append(st["id"])
            self.names.append(st["name"])
            self.lat.append(st["lat"])
            self.lon.append(st["lon"])
            self.words.append(fold(st["name"]))
            self.weight.append(0)
            self.by_id[st["id"]] = len(self.names) - 1
        for x in edits.get("extra_trips", []):
            stops = [(self.by_id.get(sid), secs) for sid, secs in x["stops"]]
            if len(stops) < 2 or any(s is None for s, _ in stops):
                log(f"submission {x['id']}: a stop of it is no longer in the timetable, left out")
                continue
            service = ("extra", str(x["id"]))
            start, end = x.get("validFrom") or "0000-00-00", x.get("validTo") or "9999-99-99"
            self.services[service] = {n for n in range(DAYS_BACK + DAYS_AHEAD + 1)
                                      if (self.first_day + timedelta(days=n)).weekday() in x["weekdays"]
                                      and start <= (self.first_day + timedelta(days=n)).isoformat() <= end}
            trip_id = x.get("tripId") or f"submission-{x['id']}"
            self.trip_index[("extra", trip_id)] = len(self.trips)
            times = tuple(secs for _, secs in stops)
            self.trips.append(("extra", trip_id, x["line"], x.get("headsign") or self.names[stops[-1][0]], x.get("operator") or "",
                               "bus", service, tuple(s for s, _ in stops), times, times, tuple("" for _ in stops)))
            for s, _ in stops:
                self.weight[s] += 1

    def _add_dpmbb(self, data):
        """
        Banská Bystrica's lines 1-8 as DPMBB publishes them (dpmbb.json): sadzv has only
        part of their trips (trolleybus 6 at 7:38 from Štadlerovo nábrežie was missing, submission 5). A trip sadzv
        already has on that day (same line, half its stops at the same times) is left to sadzv, whose buses are live.
        EM-0134: day by day, not by kind of day: sadzv's list misses different trips each day (line 1 at Plážové
        kúpalisko had 7 trips 11:00-12:10 on 25.11. and 2 on 26.11.), and a trip sadzv had on one workday was dropped
        from all of them, so the 11:37 trolleybus was in neither and its stops couldn't be shown.
        """
        if not data:
            return
        bb = lambda s: self.lat[s] is not None and 48.66 < self.lat[s] < 48.80 and 19.0 < self.lon[s] < 19.3  # noqa: E731
        key = lambda name: "".join(fold(name))  # noqa: E731 - "Úrad PV SR" is sadzv's "Úrad PVSR"
        by_name = {}
        for pid, s in getattr(self, "city_station_of", {}).items():
            if bb(s):
                by_name.setdefault(key(self.city_platforms[pid][0]), s)
        town = [s for s in range(len(self.names)) if self.names[s].startswith("Banská Bystrica,") and bb(s)]

        def station(name):
            if key(name) in by_name:
                return by_name[key(name)]
            words = fold(name)
            # Our shortened names: "Roosevelt.nem." is "Rooseveltova nemocnica", "Nám.Ľ.Štúra" is "Námestie Ľ. Štúra, Kaufland".
            fits = [s for s in town if len(fold(self.names[s].split(",", 1)[1])) >= 2  # one word ("Tajovského") is too loose
                    and match_score(fold(self.names[s].split(",", 1)[1]), words) is not None]
            s = min(fits, key=lambda s: len(self.names[s])) if fits else None
            by_name[key(name)] = s
            return s

        have = set()  # (line, station, second of the day, day number): what sadzv has on each day
        for t in self.trips:
            if t[0] == CITY_FEED:
                stops = [(t[2], s, secs % 86400) for s, secs in zip(t[7], t[9])]
                for n in self.services.get(t[6], ()):
                    have.update(x + (n,) for x in stops)
        added = same = 0
        missing = set()
        for x in data.get("trips", []):
            rows = []
            for name, secs in x["stops"]:
                s = station(name)
                if s is None:
                    missing.add(name)
                elif not rows or rows[-1][0] != s:
                    rows.append((s, secs))
            if len(rows) < 2:
                continue
            # Day by day: the days it runs, less those sadzv has it on. At least half its stops at the same times: two
            # shared stops alone were another trip (22:39 at Štadlerovo nábrežie).
            start = x.get("validFrom") or "0000-00-00"
            enough = max(2, len(rows) // 2)
            runs = {n for n in range(DAYS_BACK + DAYS_AHEAD + 1)
                    if (self.first_day + timedelta(days=n)).weekday() in set(x["days"])
                    and (self.first_day + timedelta(days=n)).isoformat() >= start
                    and sum((x["line"], s, secs % 86400, n) in have for s, secs in rows) < enough}
            if not runs:
                same += 1
                continue
            service = (DPMBB_FEED, f'{x["line"]}-{x["trip"]}')
            self.services[service] = runs
            trip_id = f'{x["line"]}-{x["trip"]}'
            self.trip_index[(DPMBB_FEED, trip_id)] = len(self.trips)
            times = tuple(secs for _, secs in rows)
            self.trips.append((DPMBB_FEED, trip_id, x["line"], self.names[rows[-1][0]], data.get("operator", "DPMBB"), "trolleybus",
                               service, tuple(s for s, _ in rows), times, times, tuple("" for _ in rows)))
            for s, _ in rows:
                self.weight[s] += 1
            added += 1
        self.feeds[DPMBB_FEED] = added
        log(f"DPMBB: {added} trips added, {same} already in sadzv" + (f"; stops not found: {', '.join(sorted(missing))}" if missing else ""))

    def _add_city(self, collections):
        """
        S.A.D. Zvolen city buses, each read day also standing in for later days of the same kind
        (sadzv only gives today). Their stops join our stations: the same-named one nearby, or in
        the same town when ours has no position (then it gets sadzv's), else a new station.
        """
        if not collections:
            return
        # A day saved with no trips (sadzv answering empty, 24 Nov) must not stand for that date: the last day of its kind does.
        collections = sorted((c for c in collections if c.get("trips")), key=lambda c: c["date"])
        if not collections:
            return
        kind = lambda d: max(d.weekday(), 4)  # noqa: E731 - 4 workday, 5 Saturday, 6 Sunday; ponytail: holidays count as workdays
        read = [date.fromisoformat(c["date"]) for c in collections]
        use = {}
        for n in range(DAYS_BACK + DAYS_AHEAD + 1):
            d = self.first_day + timedelta(days=n)
            pick = d if d in read else next((r for r in reversed(read)
                                             if r < d and kind(r) == kind(d) and (d - r).days <= CITY_REUSE_DAYS), None)
            if pick:
                use.setdefault(pick, set()).add(n)
        for c in collections:
            self.city_platforms.update(c["platforms"])
        stops = {}
        for pid, (name, lat, lon, _, stop_id) in self.city_platforms.items():
            stops.setdefault(stop_id, []).append((pid, name, lat, lon))
        station_of, platforms_of = {}, {}
        # 1.58.3: a city stop is not the train station beside it ("Železničná stanica" in Banská Bystrica was merged
        # into ŽSR's "Banská Bystrica" 50 m away, so the map had one point for both).
        self._trains_only = {s for s in range(len(self.names)) if self.rail_only(s)}
        for members in stops.values():
            name = max({m[1] for m in members}, key=lambda n: sum(m[1] == n for m in members))
            lat = sum(m[2] for m in members) / len(members)
            lon = sum(m[3] for m in members) / len(members)
            s = self._city_station(name, lat, lon)
            for m in members:
                station_of[m[0]] = s
                platforms_of.setdefault(s, []).append(m[0])
        count = 0
        for c, day in zip(collections, read):
            service = ("sadzv", c["date"])
            self.services[service] = use.get(day, set())
            if not self.services[service]:
                continue
            for t in c["trips"]:
                rows = [(station_of[str(pid)], secs, str(pid)) for pid, secs in t["stops"] if str(pid) in station_of]
                if len(rows) < 2:
                    continue
                self.city_rows[len(self.trips)] = rows  # S.A.D.'s own, for the editor's stop lists (apply_routes)
                trip_id = f'{c["date"].replace("-", "")}-{t["lineId"]}-{t["route"]}-{t["trip"]}'
                self.trip_index[(CITY_FEED, trip_id)] = len(self.trips)
                self.city[len(self.trips)] = (t["lineId"], t["route"], t["trip"], t["line"], tuple(r[2] for r in rows))
                self.trips.append((CITY_FEED, trip_id, t["line"], clean_name(t["headsign"]), city_operator(self.lat[rows[0][0]]), "bus", service,
                                   tuple(r[0] for r in rows), tuple(r[1] for r in rows), tuple(r[1] for r in rows),
                                   tuple(str(self.city_platforms[r[2]][3]) for r in rows)))
                for r in rows:
                    self.weight[r[0]] += 1
                count += 1
        self.feeds[CITY_FEED] = count
        self.platforms_of = platforms_of
        self.city_station_of = station_of
        self.apply_routes()

    def apply_routes(self):
        """
        The ways' stops set in the map editor, on the city trips in use: right after a save, no rebuild (that took
        half a minute or more). Each trip starts again from S.A.D.'s own stops, so a stop taken off the list goes too.
        """
        routes = edits.get("routes", {})
        self._uncut()
        for index, rows in self.city_rows.items():
            city, trip = self.city[index], self.trips[index]
            own = routes.get(f"{city[0]}-{city[1]}")
            new = self._own_stops(rows, own, self.platforms_of) if own else rows
            self.trips[index] = trip[:7] + (tuple(r[0] for r in new), tuple(r[1] for r in new), tuple(r[1] for r in new),
                                           tuple(str(self.city_platforms[r[2]][3]) for r in new))
            self.city[index] = city[:4] + (tuple(r[2] for r in new),)
        # Regional and intercity buses (GTFS): each way is a line's list of stops; its trips start again from their own.
        for index, base in self.base_trips.items():
            self.trips[index] = base
        self.base_trips = {}
        ways = {k for k in routes if k.startswith("g:")}
        if ways:
            for index, key in enumerate(self.way_keys()):
                if key not in ways:
                    continue
                trip = self.trips[index]
                rows = list(zip(trip[7], trip[9], trip[10], trip[8]))  # (station, departure, platform, arrival)
                new = self._own_stops(rows, routes[key], None)
                if new is rows:
                    continue
                self.base_trips[index] = trip
                self.trips[index] = trip[:7] + (tuple(r[0] for r in new), tuple(r[3] if len(r) > 3 else r[1] for r in new),
                                               tuple(r[1] for r in new), tuple(r[2] for r in new))
        self._cut()

    def way_keys(self):
        """Each trip's way key as the timetable has it (None for riders' submitted trips), worked out once."""
        if not hasattr(self, "_way_keys") or len(self._way_keys) != len(self.trips):  # also an empty timetable (every feed failed)
            self._way_keys = [None if trip[0] == "extra" else f"{self.city[i][0]}-{self.city[i][1]}" if i in self.city
                              else self.way_key(self.base_trips.get(i, trip)) for i, trip in enumerate(self.trips)]
        return self._way_keys

    def _uncut(self):
        """Trips as the timetable has them again: deleted stops back in, and the ways' own line, headsign and operator
        (before anything else is worked out from them)."""
        for index, (trip, city) in getattr(self, "uncut", {}).items():
            self.trips[index] = trip
            if city:
                self.city[index] = city
        self.uncut = {}

    def _cut(self):
        """
        Stops deleted in the map editor (1.49.0) leave every trip: the bus no longer stops there, the other stops keep
        their times. A trip left with fewer than two stops never runs. Undone by _uncut, so deleting is taken back whole.
        """
        self._uncut()
        gone = getattr(self, "deleted", set())
        self.services[NEVER] = set()
        # 1.51.0: a way's (or a whole line's) number, headsign and operator set in the editor, and ways hidden there.
        ways = edits.get("ways", {})
        keys = self.way_keys() if ways else ()
        for index, trip in enumerate(self.trips if gone or ways else ()):
            e = {}
            if ways:
                e = {k: v for row in (ways.get(line_edit_key(trip)), ways.get(keys[index])) if row for k, v in row.items() if v}
            if not e and gone.isdisjoint(trip[7]):
                continue
            keep = [k for k, st in enumerate(trip[7]) if st not in gone]
            city = self.city.get(index)
            self.uncut[index] = (trip, city)
            if e:
                trip = (trip[0], trip[1], e.get("line") or trip[2], e.get("headsign") or trip[3], e.get("operator") or trip[4],
                        trip[5], NEVER if e.get("hidden") else trip[6]) + trip[7:]
                self.trips[index] = trip
            if len(keep) == len(trip[7]):
                continue
            if len(keep) < 2:
                self.trips[index] = trip[:6] + (NEVER,) + trip[7:]
                continue
            self.trips[index] = trip[:7] + tuple(tuple(part[k] for k in keep) for part in trip[7:11])
            if city:
                self.city[index] = city[:4] + (tuple(city[4][k] for k in keep),)
        for cache in ("_trip_boxes", "_stops_at", "_busy", "_station_groups", "_town_index"):  # from the trips' stops: again on next use
            self.__dict__.pop(cache, None)
        self._chains = {}
        with self._lock:
            self._days.clear()  # each day's connections are built from the trips: again on next use

    def _own_stops(self, rows, own, platforms_of):
        """
        A city way's stops as set in the map editor (S.A.D. leaves some out and nothing tells which): the trip keeps
        its own stops' times, the ones added between them are timed by distance, ones before or after them by the bus's
        speed. Stops of the trip left out of the list go. A stop moved to another place in the list (1.46.0) is timed
        like an added one, between the stops that kept their order; it keeps its own platform. A stop the bus passes
        twice (a loop) is matched visit by visit. Unchanged when fewer than two of the trip's stops are left in their
        order (e.g. the whole list turned round).
        rows: [(station, seconds, sadzv platform id)]; platforms_of None (a regional bus): added stops get no platform.
        """
        own_platform = {r[0]: r[2] for r in rows}

        def platform(s, near):
            if s in own_platform:
                return own_platform[s]  # a moved stop: where this trip stopped at it
            return "" if platforms_of is None else (platforms_of.get(s) or [near])[0]
        want = [self.by_id[x] for x in own if x in self.by_id]
        mine = [r[0] for r in rows]
        # Which entries of the list are the trip's own stops, as (place in the list, place in the trip).
        at = {s: n for n, s in enumerate(mine)}
        pairs = [(i, at[s]) for i, s in enumerate(want) if s in at]
        if len(at) != len(mine) or any(p[1] >= q[1] for p, q in zip(pairs, pairs[1:])):
            # A stop the bus passes twice (a loop), or stops moved in the list: the longest run of the list that is in
            # the trip's order keeps its times (longest common subsequence); the rest are timed between them.
            n, m = len(want), len(mine)
            run = [[0] * (m + 1) for _ in range(n + 1)]
            for i in range(n - 1, -1, -1):
                for j in range(m - 1, -1, -1):
                    run[i][j] = run[i + 1][j + 1] + 1 if want[i] == mine[j] else max(run[i + 1][j], run[i][j + 1])
            pairs, i, j = [], 0, 0
            while i < n and j < m:
                if want[i] == mine[j]:
                    pairs.append((i, j))
                    i, j = i + 1, j + 1
                elif run[i + 1][j] >= run[i][j + 1]:
                    i += 1
                else:
                    j += 1
        if len(pairs) < 2:
            return rows
        known = {i: rows[j] for i, j in pairs}
        out, i, first, last = [], pairs[0][0], pairs[0][0], pairs[-1][0]
        while i <= last:
            if i in known:
                out.append(known[i])
                i += 1
                continue
            j = next(j for j in range(i, last + 1) if j in known)
            a, b = out[-1], known[j]
            chain = [a[0], *want[i:j], b[0]]
            legs = [meters(self.lat[x], self.lon[x], self.lat[y], self.lon[y]) if None not in (self.lat[x], self.lat[y]) else 1.0
                    for x, y in zip(chain, chain[1:])]
            total, run_m = sum(legs) or 1.0, 0.0
            for s, leg in zip(want[i:j], legs):
                run_m += leg
                # ponytail: the stop's first sadzv platform, not necessarily this way's side
                out.append((s, a[1] + round((b[1] - a[1]) * run_m / total), platform(s, a[2])))
            i = j
        # Stops added after the bus's last stop or before its first (S.A.D. ends line 7 at Moskovska razc., the rest of
        # the way set in the editor): timed at the bus's own average speed there, else about 20 km/h.
        def dist(x, y):
            return meters(self.lat[x], self.lon[x], self.lat[y], self.lon[y]) if None not in (self.lat[x], self.lat[y]) else 400.0
        span = sum(dist(x[0], y[0]) for x, y in zip(out, out[1:]))
        speed = span / (out[-1][1] - out[0][1]) if out[-1][1] > out[0][1] and span else 5.5
        for s in want[last + 1:]:
            out.append((s, out[-1][1] + round(dist(out[-1][0], s) / speed), platform(s, out[-1][2])))
        for s in reversed(want[:first]):
            out.insert(0, (s, out[0][1] - round(dist(s, out[0][0]) / speed), platform(s, out[0][2])))
        return out

    def route_key(self, trip_id):
        """
        The way a trip belongs to, whose stops the editor can set: a city one "<line id>-<route>", a regional or
        intercity one "g:<hash>" of its feed, line and own stops. None for riders' submitted trips.
        """
        feed, rest = trip_id.split(":", 1)
        index = self.trip_index.get((feed, rest.rsplit(":", 1)[0]))
        if index is None or feed == "extra":
            return None
        city = self.city.get(index)
        own = self.base_trips.get(index) or getattr(self, "uncut", {}).get(index, (self.trips[index],))[0]
        return f"{city[0]}-{city[1]}" if city else self.way_key(own)

    def own_trip(self, trip_id):
        """The trip as the timetable has it (before the editor's stops, names and hiding), or None."""
        feed, rest = trip_id.split(":", 1)
        index = self.trip_index.get((feed, rest.rsplit(":", 1)[0]))
        if index is None or feed == "extra":
            return None
        return self.base_trips.get(index) or getattr(self, "uncut", {}).get(index, (self.trips[index],))[0]

    def way_key(self, trip):
        return "g:" + hashlib.sha1("|".join([trip[0], trip[2], *(self.station_ids[s] for s in trip[7])]).encode()).hexdigest()[:16]

    def _city_station(self, name, lat, lon):
        """Our station for a sadzv stop ("Námestie SNP" is "Zvolen, Nám.SNP"), or a new one."""
        words = fold(name)

        def named(s):
            own = fold(self.names[s].split(",", 1)[1]) if "," in self.names[s] else self.words[s]
            return own and words and (match_score(own, words) is not None or match_score(words, own) is not None)
        near, town = [], None
        for s in range(len(self.names)):
            if self.lat[s] is None or abs(self.lat[s] - lat) > 0.05 or abs(self.lon[s] - lon) > 0.07 or s in getattr(self, "_trains_only", ()):
                continue
            d = meters(lat, lon, self.lat[s], self.lon[s])
            near.append((d, s))
        near.sort()
        for d, s in near:
            # A similar name only counts close by: "Ďumbierska" 280 m from "Ďumbierska ŠZŠ" is another stop.
            if d <= 120 and named(s) or d <= 25:
                return s
        town = next((self.names[s].split(",")[0].strip() for d, s in near if "," in self.names[s] and d < 5000), None)
        if town:
            # The closest name, not the first that fits: "Partizánska cesta" is "Part.cesta", not "Part.cesta ČS PL".
            fits = [s for s in range(len(self.names)) if self.lat[s] is None and self.names[s].startswith(town + ",") and named(s)]
            if fits:
                s = min(fits, key=lambda s: (abs(len(fold(self.names[s].split(",", 1)[1])) - len(words)), len(self.names[s])))
                self.lat[s], self.lon[s] = lat, lon
                return s
        display = clean_name(name if not town or fold(name)[:len(fold(town))] == fold(town) else f"{town}, {name}")
        sid, n = " ".join(fold(display)), 1
        while sid in self.by_id:
            sid, n = f"{' '.join(fold(display))}~{n}", n + 1
        self.station_ids.append(sid)
        self.names.append(display)
        self.lat.append(lat)
        self.lon.append(lon)
        self.words.append(fold(display))
        self.weight.append(0)
        self.by_id[sid] = len(self.names) - 1
        return len(self.names) - 1

    def _read_feed(self, feed, path, stops, raw_trips):
        with zipfile.ZipFile(path) as zf:
            def rows(name):
                if name not in zf.namelist():
                    return []
                return csv.DictReader(io.TextIOWrapper(zf.open(name), "utf-8-sig"))
            last = self.first_day + timedelta(days=DAYS_BACK + DAYS_AHEAD)
            weekdays = ("monday", "tuesday", "wednesday", "thursday", "friday", "saturday", "sunday")
            for r in rows("calendar.txt"):
                start = max(datetime.strptime(r["start_date"], "%Y%m%d").date(), self.first_day)
                end = min(datetime.strptime(r["end_date"], "%Y%m%d").date(), last)
                days = self.services.setdefault((feed, r["service_id"]), set())
                d = start
                while d <= end:
                    if r[weekdays[d.weekday()]] == "1":
                        days.add((d - self.first_day).days)
                    d += timedelta(days=1)
            for r in rows("calendar_dates.txt"):
                d = datetime.strptime(r["date"], "%Y%m%d").date()
                if not self.first_day <= d <= last:
                    continue
                days = self.services.setdefault((feed, r["service_id"]), set())
                (days.add if r["exception_type"] == "1" else days.discard)((d - self.first_day).days)
            town = FEED_TOWN.get(feed)
            # The towns and villages of the feeds read before (the city feeds come last in the list).
            known = {}
            if town or feed in RAIL_FEEDS:
                for name, la, lo, *_ in stops.values():
                    places = known.setdefault(name.split(",")[0].strip(), [])
                    if la is not None and len(places) < 20:
                        places.append((la, lo))
            rail_towns = {town_key(k): k for k in known} if feed in RAIL_FEEDS else None
            for r in rows("stops.txt"):
                if r.get("location_type") not in (None, "", "0"):
                    continue
                lat, lon = float(r["stop_lat"] or 0), float(r["stop_lon"] or 0)
                ok = 47 < lat < 51 and 16 < lon < 23.5 or 35 < lat < 60 and 5 < lon < 30
                name = clean_name(r["stop_name"])
                name = (rail_name(name, rail_towns) if rail_towns is not None
                        else with_town(name, town, known, lat if ok else None, lon if ok else None) if town else name)
                stops[(feed, r["stop_id"])] = (name, lat if ok else None, lon if ok else None,
                                               (r.get("platform_code") or "").strip())
            agencies = {r.get("agency_id", ""): r["agency_name"].strip() for r in rows("agency.txt")}
            routes = {r["route_id"]: (r["route_short_name"].strip() or r["route_long_name"].strip(),
                                      agencies.get(r.get("agency_id", ""), next(iter(agencies.values()), "")),
                                      mode_of(r["route_type"])) for r in rows("routes.txt")}
            trips = {}
            for r in rows("trips.txt"):
                if r["service_id"] and (feed, r["service_id"]) in self.services and self.services[(feed, r["service_id"])]:
                    line, operator, mode = routes.get(r["route_id"], ("", "", "bus"))
                    trips[r["trip_id"]] = (line, clean_name(r.get("trip_headsign") or ""), operator, mode, (feed, r["service_id"]), [])
                    if r.get("block_id"):
                        self.feed_blocks[(feed, r["trip_id"])] = (feed, r["block_id"])
            for r in rows("stop_times.txt"):
                trip = trips.get(r["trip_id"])
                if trip is None or r.get("pickup_type") == "1" and r.get("drop_off_type") == "1":
                    continue
                arr, dep = r["arrival_time"] or r["departure_time"], r["departure_time"] or r["arrival_time"]
                if arr and dep:
                    trip[5].append((int(r["stop_sequence"]), r["stop_id"], seconds(arr), seconds(dep)))
            for trip_id, (line, headsign, operator, mode, service, st) in trips.items():
                raw_trips.append((feed, trip_id, line, headsign, operator, mode, service, st))
            self.feeds[feed] = len(trips)

    def _stations(self, stops):
        by_name = {}
        for key, (name, lat, lon, _) in stops.items():
            by_name.setdefault(name, []).append((key, lat, lon))
        station_of = {}
        for name, members in by_name.items():
            clusters = []  # [anchor lat, lon, [keys], [coords]]
            for key, lat, lon in sorted(members, key=lambda m: m[1] is None):
                home = next((c for c in clusters if lat is None or meters(c[0], c[1], lat, lon) <= SAME_NAME_M), None) \
                    if clusters else None
                if home is None:
                    home = [lat, lon, [], []]
                    clusters.append(home)
                home[2].append(key)
                if lat is not None:
                    home[3].append((lat, lon))
            base = " ".join(fold(name))
            for n, (_, _, keys, coords) in enumerate(sorted(clusters, key=lambda c: -len(c[2]))):
                sid = base if n == 0 else f"{base}~{n}"
                # Names that differ only in case or accents fold alike: the city stop "Banská Bystrica, Železničná
                # stanica" and the train station "…, železničná stanica" got one id, and the map lost one of them.
                extra = len(clusters)
                while sid in self.by_id:
                    sid = f"{base}~{extra}"
                    extra += 1
                if sid != base and n == 0:
                    print(f"[timetable] same station id: {name!r} is {sid}", flush=True)
                index = len(self.names)
                self.station_ids.append(sid)
                self.names.append(name)
                self.lat.append(sum(c[0] for c in coords) / len(coords) if coords else None)
                self.lon.append(sum(c[1] for c in coords) / len(coords) if coords else None)
                self.words.append(fold(name))
                self.weight.append(0)
                self.by_id[sid] = index
                for key in keys:
                    station_of[key] = index
        return station_of

    def _footpaths(self):
        grid = {}
        for s, (lat, lon) in enumerate(zip(self.lat, self.lon)):
            if lat is not None:
                grid.setdefault((int(lat * 200), int(lon * 130)), []).append(s)  # ~550 m cells
        self.foot = [[] for _ in self.names]
        for (gy, gx), members in grid.items():
            near = [t for dy in (-1, 0, 1) for dx in (-1, 0, 1) for t in grid.get((gy + dy, gx + dx), ())]
            for s in members:
                for t in near:
                    if t != s:
                        d = meters(self.lat[s], self.lon[s], self.lat[t], self.lon[t])
                        if d <= WALK_M:
                            self.foot[s].append((t, int(d / WALK_SPEED) + 60))

    # ---- the map (dashboard): stop positions moved by hand, road traces, buses running now

    def apply_stop_edits(self):
        """
        Stops moved in the dashboard's map keep their place through every rebuild: found by station id, or (renamed in
        a new GTFS) by the same name near where it was. Returns how many were placed.
        """
        placed = 0
        for sid, e in edits["stops"].items():
            s = self.by_id.get(sid)
            if s is None:
                s = next((i for i, n in enumerate(self.names) if n == e["name"] and self.lat[i] is not None
                          and meters(self.lat[i], self.lon[i], e["origLat"], e["origLon"]) <= 500), None)
            if s is not None:
                self.lat[s], self.lon[s] = e["lat"], e["lon"]
                placed += 1
        return placed

    def _edited(self, sid, name):
        """A station an edit is about: by id, or (renamed in a new GTFS) the one station of that name."""
        if sid in self.by_id:
            return self.by_id[sid]
        same = [i for i, n in enumerate(self.names) if n == name]
        return same[0] if len(same) == 1 else None

    def apply_station_edits(self):
        """
        Stations set up in the dashboard: extra places (each may say which lines board there), a zone around the
        station (circle or drawn shape), and central stations whose sub-stations are their platforms for some lines.
        """
        self.places, self.zones, self.central, self.children, self.parent_of = {}, {}, set(), {}, {}
        for s, name in getattr(self, "orig_names", {}).items():  # the timetable's names back, then the ones set now
            self.names[s], self.words[s] = name, fold(name)
        was, self.orig_names, self.deleted = getattr(self, "deleted", set()), {}, set()
        for sid, e in edits["stations"].items():
            s = self._edited(sid, e.get("name"))
            if s is None:
                continue
            if e.get("rename"):
                self.orig_names[s] = self.names[s]
                self.names[s], self.words[s] = e["rename"], fold(e["rename"])
            if e.get("deleted"):
                self.deleted.add(s)
            if e.get("places"):
                self.places[s] = e["places"]
            if e.get("zone"):
                self.zones[s] = e["zone"]
            if e.get("central"):
                self.central.add(s)
        for sid, e in edits["children"].items():
            child, parent = self._edited(sid, e.get("name")), self.by_id.get(e.get("parent"))
            if child is None or parent is None or child == parent:
                continue
            info = {"label": e.get("label") or "", "platform": e.get("platform") or "", "lines": e.get("lines") or [],
                    "directions": e.get("directions") or []}
            self.children.setdefault(parent, []).append((child, info))
            self.parent_of[child] = (parent, info)
        for cache in ("_search_words", "_towns", "_station_groups", "_town_index"):  # built from the names
            self.__dict__.pop(cache, None)
        if self.deleted != was:
            self._cut()

    def platform_for(self, s, line, trip=None, k=None):
        """
        Where a bus of line `line` stops at station s, if set up in the dashboard: a place of s, or s itself as a central
        station's sub-station. A place or sub-station has directions, each with its lines and the towns it heads towards;
        with the trip known (trip, its stop number k), a direction "towards" a town fits buses that end there or pass it
        later. The best fit wins: a direction towards where the bus ends beats one towards a town it only passes (a bus
        to Dudince through Krupina goes to "towards Dudince", not "towards Krupina"); then a direction with lines beats
        one without. (lat, lon, label) or None.
        """
        own = line_key(line)
        heading = ends = None
        if trip is not None and k is not None:
            pinned = self.pinned_spot(s, trip, k)
            if pinned:
                return pinned
        if trip is not None and k is not None:
            end = trip[3] or self.names[trip[7][-1]]
            ends = name_keys(end) | name_keys(self.names[trip[7][-1]])
            heading = ends | {key for x in trip[7][k + 1:] for key in name_keys(self.names[x])}
        best, best_score = None, 0
        candidates = [(p["lat"], p["lon"], p) for p in getattr(self, "places", {}).get(s, ())]
        parent = getattr(self, "parent_of", {}).get(s)
        if parent and self.lat[s] is not None:
            candidates.append((self.lat[s], self.lon[s], parent[1]))
        for lat, lon, spot in candidates:
            for d in directions_of(spot):
                lines = {line_key(x) for x in d.get("lines") or ()}
                towards = {" ".join(fold(x)) for x in d.get("towards") or () if x}
                if lines and own not in lines:
                    continue
                if towards and (heading is None or not towards & heading):
                    continue
                score = (4 if towards and towards & ends else 2 if towards else 0) + (1 if lines else 0)
                if score > best_score:
                    best, best_score = (lat, lon, spot.get("platform") or spot.get("label") or ""), score
        if best is None and trip is not None and k is not None:
            best = self.traced_spot(s, trip, k) or self.kerb_side(s, trip, k)
        return best

    def pinned_spot(self, s, trip, k):
        """
        The spot of station s that the road trace into it (or, at the first stop, out of it) ends on exactly: picked in
        the map editor ("Line ends at"), or by snapping. It decides where the trip stops, before any direction or rule.
        (lat, lon, platform) or None.
        """
        stops, ids = trip[7], self.station_ids
        if k > 0:
            end = edits["segments"].get(f"{ids[stops[k - 1]]}>{ids[s]}", [])[-1:]
        else:
            end = edits["segments"].get(f"{ids[s]}>{ids[stops[k + 1]]}", [])[:1] if k + 1 < len(stops) else []
        if not end:
            return None
        spots = [(p["lat"], p["lon"], p.get("platform") or p.get("label") or "") for p in getattr(self, "places", {}).get(s, ())]
        spots += [(self.lat[c], self.lon[c], info.get("platform") or "") for c, info in getattr(self, "children", {}).get(s, ())]
        spots.append((self.lat[s], self.lon[s], ""))
        e = end[0]
        return next((p for p in spots if p[0] is not None and meters(p[0], p[1], e[0], e[1]) <= 2), None)

    def free_spots(self, s):
        """
        Where a bus may stop at station s when no direction says which: its places without directions and its own
        point, (lat, lon, label) each. Only for a stop with up to two places: a bus station's bays don't count.
        """
        spots = [(p["lat"], p["lon"], p.get("platform") or p.get("label") or "")
                 for p in getattr(self, "places", {}).get(s, ()) if not directions_of(p)]
        if not spots or len(spots) > 2 or s in getattr(self, "central", ()) or self.lat[s] is None:
            return []
        return spots + [(self.lat[s], self.lon[s], "")]

    def traced_spot(self, s, trip, k):
        """
        Of a stop's free spots, the one the trip's road traces go to (snapping picks the one reached without a detour:
        Namestie slobody, 44 m apart on one side of the road, one only after a loop round the block). Lines and stops
        then always meet. None without a trace there.
        """
        spots = self.free_spots(s)
        if not spots:
            return None
        stops = trip[7]
        # The way there decides (snapping goes stop by stop, the next part leaves from where this one arrived).
        into = edits["segments"].get(f"{self.station_ids[stops[k - 1]]}>{self.station_ids[s]}", [])[-1:] if k > 0 else []
        out = edits["segments"].get(f"{self.station_ids[s]}>{self.station_ids[stops[k + 1]]}", [])[:1] if k + 1 < len(stops) else []
        end = (into or out or [None])[0]
        return min(spots, key=lambda p: meters(p[0], p[1], end[0], end[1])) if end else None

    def kerb_side(self, s, trip, k):
        """
        No direction set up: of station s's places without directions and its own point, the one on the right of the
        way the bus goes from the stop before to the one after (traffic keeps right), so it stops on its own side of
        the road (Zvolen, Rakos: a platform added across the road, for buses to Banska Bystrica). (lat, lon, label) or None.
        """
        spots = [(p["lat"], p["lon"], p.get("platform") or p.get("label") or "")
                 for p in getattr(self, "places", {}).get(s, ()) if not directions_of(p)]
        # Only a stop with its place across the road: a bus station's bays (Zvolen AS has 21) have no "right side".
        if len(spots) != 1 or s in getattr(self, "central", ()) or self.lat[s] is None:
            return None
        spots.append((self.lat[s], self.lon[s], ""))
        stops = trip[7]
        before, after = stops[max(k - 1, 0)], stops[min(k + 1, len(stops) - 1)]
        if before == after or self.lat[before] is None or self.lat[after] is None:
            return None
        cos = math.cos(math.radians(self.lat[s]))
        dx, dy = (self.lon[after] - self.lon[before]) * cos, self.lat[after] - self.lat[before]
        size = math.hypot(dx, dy) or 1
        lat0, lon0 = sum(p[0] for p in spots) / len(spots), sum(p[1] for p in spots) / len(spots)
        # How far left of the way the bus goes, in metres (negative = on its right).
        left = {p: (dx * (p[0] - lat0) - dy * (p[1] - lon0) * cos) / size * 111_000 for p in spots}
        # Two places along the same side (Namestie slobody: 44 m apart, 6 m across) aren't two sides of the road.
        if max(left.values()) - min(left.values()) < 10:
            return None
        return min(spots, key=left.get)

    def position_for(self, s, line, trip=None, k=None):
        p = self.platform_for(s, line, trip, k)
        return (p[0], p[1]) if p else (self.lat[s], self.lon[s])

    def in_zone(self, s, lat, lon):
        """Whether a point is in station s's zone (a circle, or a drawn shape)."""
        z = getattr(self, "zones", {}).get(s)
        if not z:
            return False
        if z.get("type") == "circle":
            return meters(lat, lon, z["lat"], z["lon"]) <= z["radius"]
        return inside_polygon(lat, lon, z.get("points") or [])

    def with_platforms(self, stations):
        """Central stations bring their sub-stations along (departures from the central one list theirs too)."""
        out = list(stations)
        for s in stations:
            out += [c for c, _ in getattr(self, "children", {}).get(s, ()) if c not in out]
        return out

    def serving(self, s):
        """What stops at station s, for the dashboard's choices: its lines (with where they go) and platform numbers."""
        if not hasattr(self, "_stops_at"):  # station -> (trip, stop number), built once (about a second for all of Slovakia)
            self._stops_at = {}
            for t, trip in enumerate(self.trips):
                for k, st in enumerate(trip[7]):
                    self._stops_at.setdefault(st, []).append((t, k))
        lines, platforms, ways = {}, set(), {}
        for t, k in self._stops_at.get(s, ()):
            trip = self.trips[t]
            if k < len(trip[7]) - 1:  # where it goes from here (not where it ends)
                head = trip[3] or self.names[trip[7][-1]]
                lines.setdefault(trip[2], set()).add(head)
                # Buses whose next stop is the same leave the same way: one direction for the dashboard to offer.
                way = ways.setdefault(self.names[trip[7][k + 1]], {"lines": set(), "headsigns": {}, "trips": 0})
                way["lines"].add(trip[2])
                way["headsigns"][head] = way["headsigns"].get(head, 0) + 1
                way["trips"] += 1
            if trip[10][k]:
                platforms.add(trip[10][k])
        order = lambda x: (len(x) > 3, x.zfill(6))  # noqa: E731 - city lines first, then by number
        directions = [{"next": nxt, "lines": sorted(w["lines"], key=order), "trips": w["trips"],
                       "headsigns": [h for h, _ in sorted(w["headsigns"].items(), key=lambda kv: -kv[1])][:8]}
                      for nxt, w in sorted(ways.items(), key=lambda kv: -kv[1]["trips"])]
        return {"lines": [{"line": line, "headsigns": sorted(h)[:3]} for line, h in sorted(lines.items(), key=lambda kv: order(kv[0]))],
                "platforms": sorted(platforms, key=lambda x: x.zfill(4)), "directions": directions[:12]}

    def station_detail(self, s):
        """Everything set up for a station, for the dashboard, with what stops there (for its choices)."""
        parent = self.parent_of.get(s)
        return dict(self.station_json(s), places=self.places.get(s, []), zone=self.zones.get(s), central=s in self.central,
                    serving=self.serving(s),
                    moved=self.station_ids[s] in edits["stops"],
                    deleted=s in self.deleted, timetableName=self.orig_names.get(s),
                    parent=dict(self.station_json(parent[0]), **parent[1]) if parent else None,
                    children=[dict(self.station_json(c), serving=self.serving(c), **info) for c, info in self.children.get(s, ())])

    def stations_in(self, south, west, north, east, limit=4000):
        """Stations in a box, with what was set up for them by hand."""
        moved = set(edits["stops"])
        out = []
        for s in range(len(self.names)):
            if self.lat[s] is None or not (south <= self.lat[s] <= north and west <= self.lon[s] <= east):
                continue
            row = dict(self.station_json(s), weight=self.weight[s], moved=self.station_ids[s] in moved)
            if s in self.places:
                row["places"] = self.places[s]
            if s in self.zones:
                row["zone"] = self.zones[s]
            if s in self.central:
                row["central"] = True
            if s in self.parent_of:
                row["parent"] = self.station_ids[self.parent_of[s][0]]
            if s in self.deleted:
                row["deleted"] = True
            out.append(row)
        out.sort(key=lambda x: -x["weight"])
        return out[:limit]

    def fits_trace(self, a, b, line, trip, k):
        """
        A road trace between a and b made for this trip's platforms there: not one snapped to another place of the stop
        (Namestie slobody: drawn to it, the line zig-zagged from the trace to the trip's platform and back).
        """
        traced = edits["segments"].get(f"{self.station_ids[a]}>{self.station_ids[b]}")
        if not traced:
            return False

        def fits(s, at, end):
            if at is None:
                return True
            mine = meters(at[0], at[1], end[0], end[1])
            others = [meters(p[0], p[1], end[0], end[1]) for p in self.positions_of(s) if (p[0], p[1]) != (at[0], at[1])]
            return mine <= 60 or not others or min(others) + 20 > mine
        return fits(a, self.position_for(a, line, trip, k), traced[0]) and fits(b, self.position_for(b, line, trip, k + 1), traced[-1])

    def positions_of(self, s):
        """Every place a bus may stop at station s: its places, its sub-stations and its own point."""
        out = [(p["lat"], p["lon"]) for p in getattr(self, "places", {}).get(s, ())]
        out += [(self.lat[c], self.lon[c]) for c, _ in getattr(self, "children", {}).get(s, ())]
        return [p for p in out + [(self.lat[s], self.lon[s])] if p[0] is not None]

    def segment_points(self, a, b, line=None, trip=None, k=None):
        """
        The way between two stations (where `line` stops there; with the trip and a's stop number k, at the platform for
        the way it heads): the road trace drawn or snapped, else a straight line.
        """
        traced = edits["segments"].get(f"{self.station_ids[a]}>{self.station_ids[b]}")
        ends = ([self.position_for(a, line, trip, k), self.position_for(b, line, trip, None if k is None else k + 1)] if line
                else [(self.lat[a], self.lon[a]), (self.lat[b], self.lon[b])])
        if not traced:
            return ends
        inner = [tuple(p) for p in traced]
        # A trace that starts or ends exactly at this trip's spot (snapped since 1.27.1): not twice.
        if meters(*ends[0], *inner[0]) < 1:
            inner = inner[1:]
        if inner and meters(*ends[1], *inner[-1]) < 1:
            inner = inner[:-1]
        return [ends[0], *inner, ends[1]]

    def community_keys(self, index, service_day):
        """The keys riders' reports for this trip go under (as the apps make them, LiveRepository.communityKey)."""
        trip = self.trips[index]
        base = base_epoch(service_day)
        keys = [f"{trip[2]}|{self.names[trip[7][0]]}|{(base + trip[9][0]) * 1000}"]
        city = self.city.get(index)
        if city:
            keys.append(f"sadzv|{city[0]}|{city[2]}|{service_day.isoformat()}|{city[3]}")
        return keys

    def same_bus_keys(self, key):
        """
        EM-0093: the keys of the other trips the same bus runs as (60111 from Ružomberok goes on as 60115 at Zvolen,
        then 60102, 60261). Riders report under the trip they got on; one following a later part asks under its own.
        """
        try:
            line, first, ms = key.rsplit("|", 2)
            ms = int(ms)
        except ValueError:
            return []
        by_start = getattr(self, "_by_start", None)
        if by_start is None:
            by_start = {}
            for i, trip in enumerate(self.trips):
                by_start.setdefault((trip[2], self.names[trip[7][0]], trip[9][0]), []).append(i)
            self._by_start = by_start
        out = []
        d = datetime.fromtimestamp(ms / 1000, ZONE).date()
        for service_day in (d, d - timedelta(days=1)):  # a trip starting after midnight belongs to the day before
            n = (service_day - self.first_day).days
            back = {b: a for a, b in self.continuations(n).items()}
            for i in by_start.get((line, first, ms // 1000 - base_epoch(service_day)), ()):
                if n not in self.services.get(self.trips[i][6], ()):
                    continue
                root, seen = i, {i}
                while back.get(root) is not None and back[root] not in seen:
                    root = back[root]
                    seen.add(root)
                chain = dict.fromkeys(x for _, _, x, _ in self.through(root, n))
                out += [k for x in chain if x != i for k in self.community_keys(x, service_day)]
        return out

    BOX_MARGIN = 0.03  # degrees (~3 km): road traces and moved stops stray a little from the stops' own box

    def trip_box(self, index):
        """(south, west, north, east) around a trip's stops, widened by BOX_MARGIN; None without positions. Cached."""
        cache = self.__dict__.setdefault("_trip_boxes", {})
        if index not in cache:
            pts = [(self.lat[s], self.lon[s]) for s in self.trips[index][7] if self.lat[s] is not None]
            m = self.BOX_MARGIN
            cache[index] = (min(p[0] for p in pts) - m, min(p[1] for p in pts) - m,
                            max(p[0] for p in pts) + m, max(p[1] for p in pts) + m) if pts else None
        return cache[index]

    def _spot(self, trip, t):
        """(next stop, lat, lon) where the timetable has `trip` t seconds into its day, None when it isn't on the road."""
        st, arr, dep = trip[7], trip[8], trip[9]
        if t < dep[0] or t > arr[-1]:
            return None
        k = next((k for k in range(len(st) - 1) if t <= arr[k + 1]), len(st) - 2)
        a, b = st[k], st[k + 1]
        if self.lat[a] is None or self.lat[b] is None:
            return None
        f = 0.0 if t <= dep[k] else min(1.0, (t - dep[k]) / max(1, arr[k + 1] - dep[k]))
        return (b, *along(self.segment_points(a, b, trip[2], trip, k), f))

    def _fits(self, trip, t, v, base):
        """
        How far bus v (lat, lon, delay s[, folded destination, plate, left its first stop (epoch s)]) is from where `trip`
        would be t seconds into its day (base: that day's epoch) with v's delay; None when v isn't that trip. qrbus's fleet
        data says when the bus left its first stop: within START_S of the trip's time there, and 2 x PORTAL_M of its
        place, it is that trip (on 28 Nov 2026 every start was within 2 min of the right trip, while trip numbers were
        wrong). Without it: going to the trip's end (by word starts: the timetable's "Roosevelt.nem." is the city page's
        "Rooseveltova nemocnica") and within PORTAL_M.
        """
        started = v[5] if len(v) > 5 else 0
        if started and abs(started - base - trip[8][0]) > START_S:
            return None
        if not started and len(v) > 3 and v[3]:
            end = fold((trip[3] or self.names[trip[7][-1]]).split(",", 1)[-1])
            if match_score(end, v[3]) is None and match_score(v[3], end) is None:
                return None
        at = self._spot(trip, t - v[2])
        far = meters(at[1], at[2], v[0], v[1]) if at else None
        return far if far is not None and far <= (2 * PORTAL_M if started else PORTAL_M) else None

    def _portal_bus(self, trip, t, buses, taken=(), base=0):
        """
        The bus [(lat, lon, delay s, folded destination, plate[, left its first stop])] without a trip of its own (the
        city's map page, or a trip number that doesn't fit) that runs `trip`, t seconds into its day: the nearest that fits.
        No destination known: by place (and start) alone.
        """
        best = None
        for v in buses:
            far = None if v[4] in taken else self._fits(trip, t, v, base)
            if far is not None and (best is None or far < best[0]):
                best = (far, v)
        return best and best[1]

    def trusted(self, when, gps):
        """
        The city buses whose trip number fits: that trip runs where the bus is, to its destination, from when it left its
        first stop (_fits). On 28 Nov 2026 the trolleybuses' numbers didn't match sadzv's list of the day (3017 sent 343
        while running 339, 3014 sent 342 going the other way), so their trips stayed grey or got another bus. Returns
        (keys, plates of those buses, which the matching by place leaves to them).
        """
        d = datetime.fromtimestamp(when, ZONE).date()
        day, t, base = (d - self.first_day).days, when - base_epoch(d), base_epoch(d)
        if self._city_day[0] != day:
            self._city_day = (day, {(c[0], c[2]): i for i, c in self.city.items() if day in self.services.get(self.trips[i][6], ())})
        keys, plates = set(), set()
        for k, b in gps.items():
            i = self._city_day[1].get(k) if k[1] != "portal" else None
            if i is not None and self._fits(self.trips[i], t, b, base) is not None:
                keys.add(k)
                if len(b) > 4 and b[4]:
                    plates.add(b[4])
        return keys, plates

    def city_trip(self, line_id, trip_number):
        """Whether (line id, trip number) is a city trip of the day trusted() last looked at (city_bus calls it first)."""
        return (line_id, trip_number) in self._city_day[1]

    def city_line_ids(self):
        """{line number: {sadzv line ids}} of the city buses (a number can be Zvolen's and Banska Bystrica's)."""
        if not getattr(self, "_line_ids", None):
            ids = {}
            for c in self.city.values():
                ids.setdefault(c[3], set()).add(c[0])
            self._line_ids = ids
        return self._line_ids

    def city_bus(self, line_id, trip_number, when, gps):
        """
        Where one city bus is at `when` (the apps ask when sadzv's own answer is old or missing): {"lat", "lon",
        "delaySeconds", "source": "bus" (its GPS from sadzv) or "city" (the city's map page)}, None when nobody knows.
        """
        trusted, taken = self.trusted(when, gps)
        bus = gps.get((line_id, trip_number)) if (line_id, trip_number) in trusted else None
        if bus:
            return {"lat": bus[0], "lon": bus[1], "delaySeconds": bus[2], "source": "bus"}
        buses = gps.get((line_id, "portal"))
        if not buses:
            return None
        d = datetime.fromtimestamp(when, ZONE).date()
        day = (d - self.first_day).days
        for index, city in self.city.items():
            trip = self.trips[index]
            if city[0] == line_id and city[2] == trip_number and day in self.services.get(trip[6], ()):
                bus = self._portal_bus(trip, when - base_epoch(d), buses, taken, base_epoch(d))
                if bus:
                    return {"lat": bus[0], "lon": bus[1], "delaySeconds": bus[2], "source": "city"}
        return None

    def vehicles(self, when, box, delay_of=lambda keys: None, gps=None, with_keys=False):
        """
        Buses on the road at `when` (epoch s) in box (south, west, north, east): where the timetable puts them, or, with
        riders' reports (delay_of(keys) -> {"delaySeconds", "source"}), as late as they are ("live"). Along the road
        traces where there are some. A city bus sending its own GPS (gps: {(line id, trip number): (lat, lon, delay s)},
        sadzv) is where it says, with its delay; only a rider's phone on board comes first. While sadzv has none, the
        city's map page stands in (gps[(line id, "portal")]: [(lat, lon, delay s, folded destination, plate)]): it
        doesn't say which trip a bus runs, so a bus goes to the trip of its line and destination that would be within
        PORTAL_M of it with that delay ("city").
        """
        gps = gps or {}
        trusted, taken = self.trusted(when, gps)  # ponytail: the first trip near a portal bus keeps it, not the nearest of all trips
        south, west, north, east = box
        d = datetime.fromtimestamp(when, ZONE).date()
        out, seen = [], set()
        for day in (self.day(d - timedelta(days=1)), self.day(d)):
            t0 = when - day.base
            lo = bisect.bisect_left(day.deps, t0 - 3 * 3600)
            hi = bisect.bisect_right(day.deps, t0 + 3600)
            # ~240 000 connections are ~9 000 trips: one fast pass drops the repeats before the per-trip work.
            for run in dict.fromkeys([c[4] for c in day.conns[lo:hi]]):
                index, shift = divmod(run, 3)
                service_day = day.date + timedelta(days=shift - 1)
                # Yesterday's connections hold today's trips too (after midnight): each trip once.
                if (index, service_day) in seen:
                    continue
                seen.add((index, service_day))
                tb = self.trip_box(index)
                if tb is None or tb[0] > north or tb[2] < south or tb[1] > east or tb[3] < west:
                    continue  # the whole route is off the map: skip the delay lookups and road traces
                trip = self.trips[index]
                offset = base_epoch(service_day) - day.base
                keys = self.community_keys(index, service_day)
                root = day.vehicle.get(run)
                if root is not None:
                    # EM-0091: a bus going on as another trip (60104 at Krupina): riders who followed it from the start
                    # report under that trip's key. ponytail: only the first trip's key, not each one in between.
                    keys += self.community_keys(root // 3, day.date + timedelta(days=root % 3 - 1))
                live = delay_of(keys)
                city = self.city.get(index)
                bus = gps.get((city[0], city[2])) if city and service_day == d and (city[0], city[2]) in trusted                     and not (live and live.get("source") == "gps") else None
                st = trip[7]
                if bus:
                    live = {"delaySeconds": bus[2], "source": "bus"}
                elif (city or trip[0] == DPMBB_FEED) and service_day == d and not (live and live.get("source") == "gps"):
                    # 1.67.0: DPMBB's trolleybus trips (sadzv's list lacks them) have no sadzv line id: its line's ids by number
                    ids = (city[0],) if city else self.city_line_ids().get(trip[2], ())
                    bus = self._portal_bus(trip, t0 - offset, [b for i in ids for b in gps.get((i, "portal"), ())], taken, when - (t0 - offset))
                    if bus:
                        taken.add(bus[4])
                        live = {"delaySeconds": bus[2], "source": "city"}
                at = self._spot(trip, t0 - (live["delaySeconds"] if live else 0) - offset)
                if not at:
                    continue
                b = at[0]
                lat, lon = bus[:2] if bus else at[1:]
                if not (south <= lat <= north and west <= lon <= east):
                    continue
                out.append({"tripId": f"{trip[0]}:{trip[1]}:{service_day:%Y%m%d}", "line": trip[2], "headsign": trip[3] or self.names[st[-1]],
                            "mode": trip[5], "operator": trip[4], "lat": round(lat, 6), "lon": round(lon, 6),
                            "next": self.names[b], "live": bool(live), "delay": live["delaySeconds"] if live else None,
                            "source": live.get("source") if live else None, **({"plate": bus[4]} if bus and len(bus) > 4 else {}),
                            # 1.65.0: how the apps name a S.A.D. Zvolen city bus (sadzv line id, trip number), for nearby phones.
                            **({"sadzv": [city[0], city[2]]} if city else {}),
                            # 1.65.0: the riders' keys of the trip, for how full it is (nearby phones' packets)
                            **({"keys": keys} if with_keys else {})})
        return out

    def trip_shape(self, trip_id):
        """A trip's stops and the way between each two, for drawing and editing its road traces."""
        trip = self.trip(trip_id)
        if not trip:
            return None
        trip["routeKey"] = self.route_key(trip_id)
        own = self.own_trip(trip_id)
        if own:  # what the editor set for this way and for its whole line, and what the timetable says
            ways = edits.get("ways", {})
            trip["timetable"] = {"line": own[2], "headsign": own[3], "operator": own[4]}
            trip["wayEdit"], trip["lineEdit"] = ways.get(trip["routeKey"]) or {}, ways.get(line_edit_key(own)) or {}
        trip["ownStops"] = trip["routeKey"] in edits.get("routes", {})
        index = self.trip_index[(trip_id.split(":", 1)[0], trip_id.split(":", 1)[1].rsplit(":", 1)[0])]
        # The parts of every trip the bus runs as: 60103 goes on as 60111 to Ruzomberok, and that part was only dots.
        day = (datetime.strptime(trip_id.rsplit(":", 1)[1], "%Y%m%d").date() - self.first_day).days
        runs = list(dict.fromkeys(td for _, _, td, _ in self.through(index, day)))
        trip["segments"] = [{"from": self.station_ids[a], "to": self.station_ids[b],
                             "points": (self.segment_points(a, b, self.trips[x][2], self.trips[x], k)
                                        if self.lat[a] is not None and self.lat[b] is not None else []),
                             "traced": self.fits_trace(a, b, self.trips[x][2], self.trips[x], k),
                             "via": edits.get("vias", {}).get(f"{self.station_ids[a]}>{self.station_ids[b]}", [])}
                            for x in runs for k, (a, b) in enumerate(zip(self.trips[x][7], self.trips[x][7][1:]))]
        return trip

    # ---- per-day connections

    def day(self, d, groups=None):
        """Connections usable on day d: that day's trips, the previous day's after midnight, the next day's.
        groups: only these kinds of transport (GROUPS); a day of each choice is kept like the whole one."""
        if groups is not None and set(GROUPS) - set(groups):
            return self._filtered_day(d, frozenset(groups))
        with self._lock:
            cached = self._days.get(d)
            if cached:
                return cached
        # One build at a time: every map tab asks for the buses now at once after a restart, and each building its own
        # copy of the day (a few hundred MB, seconds each) ran the hub out of memory (9 GB, 2026-10-12). The rest wait
        # and take it from the cache.
        with self._building:
            with self._lock:
                cached = self._days.get(d)
            return cached or self._build_day(d)

    def _filtered_day(self, d, groups):
        key = (d, groups)
        with self._lock:
            cached = self._days.get(key)
        if cached:
            return cached
        full = self.day(d)
        with self._building:
            with self._lock:
                cached = self._days.get(key)
            if cached:
                return cached
            allowed = [trip_group(trip) in groups for trip in self.trips]
            day = Day(d, full.base, [c for c in full.conns if allowed[c[4] // 3]], full.vehicle)
            with self._lock:
                if len(self._days) >= 6:
                    self._days.pop(next(iter(self._days)))
                self._days[key] = day
            return day

    def station_groups(self):
        """Per station: the kinds of transport stopping there."""
        if len(getattr(self, "_station_groups", ())) != len(self.names):  # stations added since (lines, map edits)
            groups = [set() for _ in self.names]
            for trip in self.trips:
                g = trip_group(trip)
                for s in trip[7]:
                    groups[s].add(g)
            self._station_groups = groups
        return self._station_groups

    def rail_only(self, s):
        return self.station_groups()[s] == {"rail"}

    def towns(self):
        """
        1.57.0: towns with more than one station, folded name -> (name, main stations). A town's main stations are its
        busiest bus station (its AS when it has one) and its busiest train station: a search from a town starts there.
        """
        if not hasattr(self, "_town_index"):
            groups, members = self.station_groups(), {}
            for s, name in enumerate(self.names):
                if "," in name and s not in self.deleted and groups[s]:
                    town = name.split(",")[0].strip()
                    entry = members.setdefault(town_key(town), [town, []])
                    if len(town) > len(entry[0]):
                        entry[0] = town   # "Žiar nad Hronom" rather than "Žiar n.Hronom"
                    entry[1].append(s)

            def main(stations, group, preferred):
                found = [s for s in stations if group in self.station_groups()[s]]
                return max(found, key=lambda s: (fold(self.names[s].split(",", 1)[1])[:2] in preferred, self.weight[s]), default=None)

            index = {}
            for key, (town, stations) in members.items():
                if len(stations) < 2:
                    continue
                bus = main(stations, "bus", (["as"], ["aut", "st"], ["autobusova", "stanica"]))
                rail = main(stations, "rail", (["hlavna", "stanica"], ["osobna", "stanica"], ["zeleznicna", "stanica"]))
                picked = [s for s in (bus, rail) if s is not None] or [max(stations, key=lambda s: self.weight[s])]
                index[key] = (town, picked)
            self._town_index = index
        return self._town_index

    def town_json(self, key):
        town, picked = self.towns()[key]
        return {"id": "town:" + key.replace(" ", "-"), "name": town, "town": True,
                "lat": self.lat[picked[0]], "lon": self.lon[picked[0]],
                "modes": sorted(set().union(*(self.station_groups()[s] for s in picked)))}

    def resolve_many(self, value):
        """A town ("town:zvolen"): its main stations; else the one station resolve() finds. [] when nothing fits."""
        if str(value).startswith("town:"):
            hit = self.towns().get(str(value)[5:].replace("-", " "))
            return list(hit[1]) if hit else []
        s = self.resolve(value)
        return [] if s is None else [s]

    def _build_day(self, d):
        n = (d - self.first_day).days
        base = base_epoch(d)
        conns = []
        for shift in (-1, 0, 1):
            offset = base_epoch(d + timedelta(days=shift)) - base
            for t, trip in enumerate(self.trips):
                if n + shift not in self.services.get(trip[6], ()):
                    continue
                run = t * 3 + shift + 1
                st, arr, dep = trip[7], trip[8], trip[9]
                for k in range(len(st) - 1):
                    dt = dep[k] + offset
                    if shift == -1 and dt < 0 or shift == 1 and dt > 2 * 86400:
                        continue
                    conns.append((dt, arr[k + 1] + offset, st[k], st[k + 1], run, k))
        conns.sort()
        vehicle = {}  # run -> the run whose bus it is (it goes on as that one)
        for shift in (-1, 0, 1):
            for a, b in self.continuations(n + shift).items():
                ra, rb = a * 3 + shift + 1, b * 3 + shift + 1
                vehicle[rb] = vehicle.get(ra, ra)
        day = Day(d, base, conns, vehicle)
        with self._lock:
            if len(self._days) >= 6:
                self._days.pop(next(iter(self._days)))
            self._days[d] = day
        return day

    def run_trip(self, day, run):
        """(trip tuple, service date) of a run from Day.conns."""
        t, shift = divmod(run, 3)
        return self.trips[t], day.date + timedelta(days=shift - 1)

    # ---- API helpers

    def station_json(self, s):
        return {"id": self.station_ids[s], "name": self.names[s], "lat": self.lat[s], "lon": self.lon[s],
                "modes": sorted(self.station_groups()[s])}

    def search_words(self):
        """
        Each station's words for search. A name without its town ("Lipovec", a part of Zvolen) gets the town of the
        nearest station within 1.5 km that has one in front, so "z lipo" finds it like "Zvolen, Lipovec" (EM-0065).
        """
        if not hasattr(self, "_search_words"):
            cell = lambda lat, lon: (int(lat * 60), int(lon * 40))  # noqa: E731 - about 1.9 km by 1.9 km
            towns = {}
            for s, name in enumerate(self.names):
                if "," in name and self.lat[s] is not None:
                    towns.setdefault(cell(self.lat[s], self.lon[s]), []).append(s)
            words = list(self.words)
            for s, name in enumerate(self.names):
                if "," in name or self.lat[s] is None:
                    continue
                y, x = cell(self.lat[s], self.lon[s])
                near = [(meters(self.lat[s], self.lon[s], self.lat[o], self.lon[o]), o)
                        for dy in (-1, 0, 1) for dx in (-1, 0, 1) for o in towns.get((y + dy, x + dx), ())]
                d, o = min(near, default=(None, None))
                if d is not None and d <= 1500:
                    town = fold(self.names[o].split(",")[0])
                    if town != words[s][:len(town)]:
                        words[s] = town + words[s]
            for s in range(len(words)):
                if self.rail_only(s):
                    words[s] = words[s] + ["vlak"]   # "zvolen vlak" finds the train station
            self._search_words = words
            self._search_index = word_index(words)
        return self._search_words

    def search(self, text, limit=18, groups=OLD_APPS, towns=False):
        """towns: a matching town comes first ("Zvolen", the whole town). Train-only stations only when groups has rail."""
        tokens = fold(text)
        if not tokens:
            return []
        found = []
        if towns:
            index = self.__dict__.get("_town_search")
            if index is None or index[0] is not self.towns():
                keys = list(self.towns())
                index = self._town_search = (self.towns(), keys, word_index([k.split() for k in keys]))
            for n in candidates(index[2], tokens[0]):
                key = index[1][n]
                town = self.towns()[key][0]
                score = match_score(tokens, key.split())
                if score is not None and len(tokens) <= len(key.split()):
                    found.append((-score - 100, 0, town, ("town", key)))
        words_of = self.search_words()
        for s in candidates(self._search_index, tokens[0]):  # 1.68.0: was every station with the letter, 80 ms a search
            words = words_of[s]
            if s in self.deleted:
                continue
            if "rail" not in groups and self.rail_only(s):
                continue
            score = match_score(tokens, words)
            if score is not None:
                found.append((-score, -self.weight[s], self.names[s], s))
        found.sort(key=lambda x: x[:3])
        return [self.town_json(s[1]) if isinstance(s, tuple) else self.station_json(s) for *_, s in found[:limit]]

    def near(self, lat, lon, radius=300, limit=10, groups=OLD_APPS):
        def distance(s):
            if self.in_zone(s, lat, lon):
                return 0.0
            return min([meters(lat, lon, self.lat[s], self.lon[s])] + [meters(lat, lon, p["lat"], p["lon"]) for p in self.places.get(s, ())])
        found = sorted((distance(s), s) for s in range(len(self.names))
                       if self.lat[s] is not None and s not in self.deleted
                       and abs(self.lat[s] - lat) < 0.05 and abs(self.lon[s] - lon) < 0.07
                       and ("rail" in groups or not self.rail_only(s)))
        return [dict(self.station_json(s), meters=round(d)) for d, s in found if d <= radius][:limit]

    def town_center(self, s):
        """Mean position of the stations of the town in station s's name ("Zvolen, AS" -> Zvolen), or None."""
        town = self.names[s].split(",")[0].strip()
        if not hasattr(self, "_towns"):
            sums = {}
            for i, name in enumerate(self.names):
                if self.lat[i] is not None:
                    acc = sums.setdefault(name.split(",")[0].strip(), [0.0, 0.0, 0])
                    acc[0] += self.lat[i]
                    acc[1] += self.lon[i]
                    acc[2] += 1
            self._towns = {k: (v[0] / v[2], v[1] / v[2]) for k, v in sums.items()}
        return self._towns.get(town)

    def resolve(self, value):
        """A station id, or failing that the best name match (routes saved by name)."""
        if value in self.by_id:
            return self.by_id[value]
        hit = self.search(value, 1)
        return self.by_id[hit[0]["id"]] if hit else None

    def departures(self, stations, when, limit=30, exclude=(), ending=False, groups=OLD_APPS):
        """Buses leaving the stations from `when`. ending: also buses that end their trip there ("ends": true);
        sadzv lists those as departures too (Banská Bystrica city buses at a terminus, EM-0019)."""
        d = datetime.fromtimestamp(when, ZONE).date()
        rows = []
        stations = self.with_platforms(stations)
        for day in (self.day(d - timedelta(days=1)), self.day(d)):
            t0 = when - day.base
            for s in stations:
                conns = [(c, False) for c in day.from_station.get(s, ())]
                if ending:
                    conns += [(c, True) for c in day.to_station.get(s, ())]
                for c, arriving in conns:
                    dep, arr, _, _, run, k = day.conns[c]
                    at = arr if arriving else dep
                    if at < t0:
                        continue
                    trip, service_day = self.run_trip(day, run)
                    if arriving and k + 2 != len(trip[7]):  # only the trip's last stop
                        continue
                    if any(trip[0].startswith(x) for x in exclude):  # "sad-zvolen-as" also drops its city buses
                        continue
                    if trip_group(trip) not in groups:
                        continue
                    rows.append((day.base + at, trip, service_day, k + arriving, s, arriving))
        rows.sort(key=lambda r: r[0])
        out, seen = [], set()
        for at, trip, service_day, k, s, arriving in rows:
            key = (trip[0], trip[1], service_day)
            if key in seen:
                continue
            seen.add(key)
            set_up = self.platform_for(s, trip[2], trip, k)
            headsign, continues = trip[3] or self.names[trip[7][-1]], None
            if not arriving:
                chain = self.through(self.trip_index[(trip[0], trip[1])], (service_day - self.first_day).days)
                if len(chain) > len(trip[7]):
                    end = self.trips[chain[-1][2]]
                    headsign, continues = end[3] or self.names[end[7][-1]], self.continues_json(chain, service_day)
            out.append({"at": at * 1000, "tripId": f"{trip[0]}:{trip[1]}:{service_day:%Y%m%d}", "line": trip[2],
                        "headsign": headsign, "operator": trip[4], "mode": trip[5], "group": trip_group(trip),
                        **({"continues": continues} if continues else {}),
                        "platform": (set_up[2] if set_up and set_up[2] else trip[10][k]), "stop": self.station_json(s), "seq": k, "feed": trip[0],
                        **({"ends": True} if arriving else {})})
            if len(out) >= limit:
                break
        return out

    def line_routes(self, line, limit=60):
        """
        Every way line `line` goes ("34", "60101"): one trip for each list of stops, dated the next day it runs, the
        most frequent first. For drawing the roads of buses that aren't on the road right now. Not a line: the ways
        through a stop ("zvolen as"), or from one stop to another ("bb as > zvolen as", also with → or " - ").
        """
        want = line_key(line)
        if not want:
            return []
        today = (datetime.now(ZONE).date() - self.first_day).days
        groups = {}
        for i, trip in enumerate(self.trips):
            if line_key(trip[2]) == want:
                groups.setdefault((trip[0], tuple(trip[7])), []).append(i)
        if not groups:
            parts = [p for p in re.split(r"\s*(?:→|->|>|\s-\s)\s*", str(line)) if p.strip()][:2]
            ends = [{self.by_id[x["id"]] for x in self.search(p, 6)} for p in parts]
            if not parts or not all(ends):
                return []
            for i, trip in enumerate(self.trips):
                st = trip[7]
                first = next((k for k, s in enumerate(st) if s in ends[0]), None)
                if first is not None and (len(ends) == 1 or any(s in ends[1] for s in st[first + 1:])):
                    groups.setdefault((trip[0], tuple(st)), []).append(i)
        out = []
        for (_, stops), indexes in groups.items():
            trip = self.trips[indexes[0]]
            days = self.services.get(trip[6], ())
            day = self.first_day + timedelta(days=min((d for d in days if d >= today), default=max(days, default=today)))
            out.append({"tripId": f"{trip[0]}:{trip[1]}:{day:%Y%m%d}", "line": trip[2], "headsign": trip[3] or self.names[stops[-1]],
                        "hidden": trip[6] == NEVER,
                        "from": self.names[stops[0]], "to": self.names[stops[-1]], "stops": len(stops), "trips": len(indexes),
                        "operator": trip[4]})
        out.sort(key=lambda r: (-r["trips"], r["from"], r["to"]))
        return out[:limit]

    def trip(self, trip_id):
        feed, tid, day_text = trip_id.split(":", 1)[0], *trip_id.split(":", 1)[1].rsplit(":", 1)
        index = self.trip_index.get((feed, tid))
        if index is None:
            return None
        trip = self.trips[index]
        service_day = datetime.strptime(day_text, "%Y%m%d").date()
        base = base_epoch(service_day)
        stops = []
        chain = self.through(index, (service_day - self.first_day).days)
        for ta, ka, td, k in chain:
            trip_k = self.trips[td]
            s = trip_k[7][k]
            stop = dict(self.station_json(s), arrival=(base + self.trips[ta][8][ka]) * 1000, departure=(base + trip_k[9][k]) * 1000,
                        platform=trip_k[10][k])
            set_up = self.platform_for(s, trip_k[2], trip_k, k)
            if set_up:
                stop.update(lat=set_up[0], lon=set_up[1], platform=set_up[2] or stop["platform"])
            if s in self.zones:
                stop["zone"] = self.zones[s]
            if s in self.parent_of:
                stop["central"] = self.station_json(self.parent_of[s][0])
            stops.append(stop)
        city = self.city.get(index)
        if city:  # sadzv's platform, stop order and stop of each stop (the apps move a change and follow it live)
            for k, pid in enumerate(city[4]):
                stops[k].update(platformId=int(pid), seq=k + 1, stopId=self.city_platforms[pid][4])
        out = {"tripId": trip_id, "line": trip[2], "headsign": trip[3] or stops[-1]["name"], "operator": trip[4],
               "mode": trip[5], "stops": stops}
        if city:  # 1.66.1: which S.A.D. Zvolen bus it is, so an app following the timetable trip asks for its live delay
            out["live"] = {"lineId": city[0], "route": city[1], "trip": city[2]}
        if len(chain) > len(trip[7]):
            out["headsign"] = self.trips[chain[-1][2]][3] or stops[-1]["name"]
            out["continues"] = self.continues_json(chain, service_day)
        return out

    def continues_json(self, chain, service_day):
        """Where the bus goes on as another line: [{seq (in the stops), line, headsign, stop, tripId}]."""
        out = []
        for x, (_, _, td, k) in enumerate(chain):
            if x and k == 0 and chain[x - 1][2] != td:
                t = self.trips[td]
                out.append({"seq": x, "line": t[2], "headsign": t[3] or self.names[t[7][-1]], "stop": self.names[t[7][0]],
                            "tripId": f"{t[0]}:{t[1]}:{service_day:%Y%m%d}"})
        return out

    # ---- connection search (CSA)

    def plan_many(self, origins, targets, when, count=5, direct=False, change=CHANGE_S, walk_start=True, groups=None, walk_end=True):
        """
        1.57.0: connections from any of `origins` to any of `targets` (a town's main bus and train station): each pair
        searched, then merged. A connection another one beats (leaves no earlier, arrives no later, with no more vehicles)
        is dropped. Two train-only stations: trains only, whatever the rider switched on.
        """
        if len(origins) == 1 and len(targets) == 1 and self.rail_only(origins[0]) and self.rail_only(targets[0]):
            groups = frozenset({"rail"})
        found = []
        for o in origins:
            for t in targets:
                if o != t:
                    found += self.plan(o, t, when, count, direct, change, walk_start, groups, walk_end)
        vehicles = lambda j: sum(leg["type"] == "trip" for leg in j["legs"])  # noqa: E731
        found.sort(key=lambda j: (j["departure"], j["arrival"], vehicles(j)))
        # 1.58.2: one that leaves earlier and arrives at the same time stays (a bus the rider can take, see _earlier_direct).
        beats = lambda k, j: (k["departure"] >= j["departure"] and vehicles(k) <= vehicles(j)  # noqa: E731
                              and (k["arrival"] < j["arrival"] or k["arrival"] == j["arrival"] and k["departure"] == j["departure"]))
        kept = []
        for j in found:
            if any(beats(k, j) for k in kept):
                continue
            kept = [k for k in kept if not beats(j, k)] + [j]
        return sorted(kept, key=lambda j: j["departure"])[:count]

    def plan(self, origin, target, when, count=5, direct=False, change=CHANGE_S, walk_start=True, groups=None, walk_end=True):
        """
        Up to `count` connections leaving `origin` from `when` (epoch s). Each is the one with the
        fewest vehicles that arrives at most a little later than the fastest, and among equal
        arrivals the one that leaves last. change: the least time between two buses (s), the rider's setting.
        walk_start=False: board at `origin` itself, no walk to another stop first (a change stop the rider chose).
        """
        day = self.day(datetime.fromtimestamp(when, ZONE).date(), groups)
        t = when - day.base
        out = []
        for _ in range(count * 4):
            if len(out) >= count or t >= 2 * 86400:
                break
            found = self._search(day, origin, target, t, 1 if direct else MAX_VEHICLES, change, walk_start)
            if not found:
                break
            arrival, vehicles = found
            legs = self._latest(day, origin, target, t, arrival, vehicles, change, walk_start)
            if not legs:
                break
            journey = self._journey(day, self._tidy(day, legs, origin, target, t, change))
            buses = lambda j: sum(leg["type"] == "trip" for leg in j["legs"])  # noqa: E731
            if not walk_end and journey["legs"][-1]["type"] == "walk":
                # 2.18.0: the rider doesn't want to walk to another stop: only buses that stop at the searched one.
                t = (day.conns[legs[0][1]][0] if legs[0][0] == "trip" else legs[0][2]) + 60
                continue
            if out and out[-1]["arrival"] == journey["arrival"]:
                # Same arrival, later start: better only without an extra change. A city bus that
                # catches the same regional bus further on must not replace that direct bus (EM-0014).
                if buses(journey) <= buses(out[-1]):
                    out[-1] = journey
            else:
                out.append(journey)
            t = (day.conns[legs[0][1]][0] if legs[0][0] == "trip" else legs[0][2]) + 60
        return sorted(out + self._earlier_direct(day, origin, target, when - day.base, out), key=lambda j: j["departure"])

    def _earlier_direct(self, day, origin, target, t0, found):
        """
        1.58.2: the search above keeps, per arrival, the bus that leaves last, so a direct bus leaving earlier and
        getting there just as early was never shown (12 from Zvolen, Nám.SNP 15:50 -> Zlatý Potok 16:05, hidden by the
        1 at 15:53 -> 16:05). Direct buses leaving before the last found connection come back when they arrive no
        later than the next found one leaving after them; one per arrival (the one leaving last).
        """
        if not found:
            return []
        conns, ids = day.conns, day.from_station.get(origin, [])
        last = found[-1]["departure"] // 1000 - day.base
        have = {leg["tripId"] for j in found for leg in j["legs"] if leg["type"] == "trip"}
        by_arrival = {}
        for i in ids[bisect.bisect_left(ids, bisect.bisect_left(day.deps, t0)):]:
            dep, _, _, _, run, k = conns[i]
            if dep >= last:
                break
            trip, service_day = self.run_trip(day, run)
            if f"{trip[0]}:{trip[1]}:{service_day:%Y%m%d}" in have:
                continue
            stops = trip[7]
            kk = next((x for x in range(k + 1, len(stops)) if stops[x] == target), None)
            j = self._conn_at(day, conns[i], kk - 1) if kk is not None else None
            nxt = next((f for f in found if f["departure"] // 1000 - day.base >= dep), None)
            if j is None or nxt is None or conns[j][1] > nxt["arrival"] // 1000 - day.base:
                continue
            by_arrival[conns[j][1]] = (i, j)
        return [self._journey(day, [("trip", i, j)]) for i, j in by_arrival.values()]

    def _conn_at(self, day, conn, k):
        """The index in day.conns of the same run's connection from its k-th stop, None when the day doesn't have it."""
        trip = self.run_trip(day, conn[4])[0]
        offset = conn[0] - trip[9][conn[5]]
        want = (trip[9][k] + offset, trip[8][k + 1] + offset, trip[7][k], trip[7][k + 1], conn[4], k)
        i = bisect.bisect_left(day.conns, want)
        return i if i < len(day.conns) and day.conns[i] == want else None

    def _tidy(self, day, legs, origin, target, t0, change):
        """
        EM-0105. The scans look for the latest start and the earliest end, which a walk to the bus's next stop or from
        its stop before the target beats by a minute; and they leave a bus at the last stop a change still works from.
        A rider does neither: the bus is boarded at the searched stop and ridden to the searched stop when it stops
        there, and a change is made without a walk when the two buses share a stop, else onto the next bus at the
        busiest stop it can be caught at, off the first bus as early as that allows (the most time for the walk).
        """
        conns, legs = day.conns, list(legs)
        if len(legs) >= 2 and legs[0][0] == "walk" and legs[1][0] == "trip":
            c = conns[legs[1][1]]
            stops = self.run_trip(day, c[4])[0][7]
            for k in range(c[5] - 1, -1, -1):
                i = self._conn_at(day, c, k) if stops[k] == origin else None
                if i is not None and conns[i][0] >= t0:
                    legs[:2] = [("trip", i, legs[1][2])]
                    break
        if len(legs) >= 2 and legs[-1][0] == "walk" and legs[-2][0] == "trip":
            c = conns[legs[-2][2]]
            stops = self.run_trip(day, c[4])[0][7]
            for k in range(c[5] + 1, len(stops) - 1):
                j = self._conn_at(day, c, k) if stops[k + 1] == target else None
                if j is not None:
                    legs[-2:] = [("trip", legs[-2][1], j)]
                    break
        busy = self.__dict__.get("_busy")
        if busy is None:
            busy = self._busy = collections.Counter(s for trip in self.trips for s in trip[7])
        p = 0
        while p < len(legs) - 1:
            q = p + 1 if legs[p + 1][0] == "trip" else p + 2
            if legs[p][0] != "trip" or q >= len(legs) or legs[q][0] != "trip":
                p += 1
                continue
            on1, off1, on2, off2 = conns[legs[p][1]], conns[legs[p][2]], conns[legs[q][1]], conns[legs[q][2]]
            one, two = self.run_trip(day, off1[4])[0], self.run_trip(day, on2[4])[0]
            shift1, shift2 = off1[1] - one[8][off1[5] + 1], on2[0] - two[9][on2[5]]
            best = None
            for ka in range(on1[5] if on1[4] == off1[4] else 0, len(one[7]) - 1):
                a, arr = one[7][ka + 1], one[8][ka + 1] + shift1
                walks = {a: 0, **dict(self.foot[a])}
                for kb in range((off2[5] if off2[4] == on2[4] else len(two[7]) - 2) + 1):
                    b, w = two[7][kb], walks.get(two[7][kb])
                    if w is None or arr + w + change > two[9][kb] + shift2:
                        continue
                    rank = (w == 0, busy[b], -arr, kb)
                    if best is None or rank > best[0]:
                        best = (rank, ka, kb, a, b, arr, w)
            if best and (best[1], best[2]) != (off1[5], on2[5]):
                _, ka, kb, a, b, arr, w = best
                j, i = self._conn_at(day, off1, ka), self._conn_at(day, on2, kb)
                if i is not None and j is not None:
                    legs[p:q + 1] = [("trip", legs[p][1], j), *([("walk", a, arr, b, w)] if w else []), ("trip", i, legs[q][2])]
                    q = p + (2 if w else 1)
            p = q
        return legs

    def _targets(self, target):
        """Stations from which the target is reached, with the walk it takes."""
        return {target: 0, **{s: w for s, w in self.foot[target]}}

    def _earliest(self, day, origin, target, t0, change, walk_start=True):
        """The earliest arrival at the target with any number of vehicles, in one pass (None: unreachable today)."""
        conns, ends, foot, vehicle = day.conns, self._targets(target), self.foot, day.vehicle
        ready = [math.inf] * len(self.names)
        ready[origin] = t0
        for s, w in (foot[origin] if walk_start else ()):
            ready[s] = min(ready[s], t0 + w)
        on, best, horizon = set(), math.inf, t0 + MAX_TRAVEL_S
        for i in range(bisect.bisect_left(day.deps, t0), len(conns)):
            dep, arr, a, b, run, _ = conns[i]
            if dep >= best or dep > horizon:
                break
            run = vehicle.get(run, run)  # a bus going on as another trip: the same vehicle
            if run not in on:
                if ready[a] > dep:
                    continue
                on.add(run)
            if b in ends and arr + ends[b] < best:
                best = arr + ends[b]
            if arr + change < ready[b]:
                ready[b] = arr + change
                for s2, w in foot[b]:
                    if arr + w + change < ready[s2]:
                        ready[s2] = arr + w + change
        return None if best == math.inf else best

    def _search(self, day, origin, target, t0, rounds, change=CHANGE_S, walk_start=True):
        """
        Connection scan in rounds: round r finds the earliest arrivals using at most r vehicles.
        Returns (arrival, vehicles) of the pick: the fewest vehicles arriving within the slack of the fastest.
        """
        if NATIVE is not None and type(t0) is int and type(change) is int:
            out = (ctypes.c_int64 * 2)()
            code = NATIVE.planner_search(_native_net(self, day), origin, target, t0, rounds, change, walk_start, MAX_TRAVEL_S,
                                         SLACK_S, SLACK_SHARE, out)
            if code >= 0:
                return (out[0], out[1]) if code else None
        conns, ends, vehicle = day.conns, self._targets(target), day.vehicle
        start = bisect.bisect_left(day.deps, t0)
        horizon = t0 + MAX_TRAVEL_S
        if rounds > 1:
            # One quick pass finds the fastest arrival; the rounds then only scan up to it plus the slack
            # (twice, for safety) instead of a whole day, which made long trips take seconds.
            fastest = self._earliest(day, origin, target, t0, change, walk_start)
            if fastest is None:
                return None
            horizon = min(horizon, fastest + 2 * (SLACK_S + (fastest - t0) * SLACK_SHARE))
        ready = [math.inf] * len(self.names)  # per station: when a vehicle can be boarded there (a list: fast)
        ready[origin] = t0
        for s, w in (self.foot[origin] if walk_start else ()):
            ready[s] = min(ready[s], t0 + w)
        found = []                # (arrival at target, round)
        best = math.inf
        for r in range(1, rounds + 1):
            new, on = {}, set()   # new[station] = arrival in this round
            for i in range(start, len(conns)):
                dep, arr, a, b, run, _ = conns[i]
                if dep >= best or dep > horizon:
                    break
                run = vehicle.get(run, run)
                if run not in on:
                    if ready[a] > dep:
                        continue
                    on.add(run)
                if arr < new.get(b, math.inf):
                    new[b] = arr
                    if b in ends and arr + ends[b] < best:
                        best = arr + ends[b]
            end = min((arr + ends[s] for s, arr in new.items() if s in ends), default=None)
            if end is not None:
                found.append((end, r))
                # Rounds only add vehicles: the first within the slack of the fastest is the pick already.
                if rounds > 1 and end <= fastest + SLACK_S + (fastest - t0) * SLACK_SHARE:
                    return end, r
            if not new or r == rounds:
                break
            ready = ready[:]
            for s, arr in new.items():
                if arr + change < ready[s]:
                    ready[s] = arr + change
                # EM-0082: a walk to another stop comes on top of the change time (off the bus, the walk, onto the next).
                for s2, w in self.foot[s]:
                    if arr + w + change < ready[s2]:
                        ready[s2] = arr + w + change
        if not found:
            return None
        fastest = min(found)[0]
        slack = SLACK_S + (fastest - t0) * SLACK_SHARE
        arrival, r = min((f for f in found if f[0] <= fastest + slack), key=lambda f: (f[1], f[0]))
        return arrival, r

    def _latest(self, day, origin, target, t0, deadline, rounds, change=CHANGE_S, walk_start=True):
        """
        The mirror of _search: with at most `rounds` vehicles and arriving by `deadline`, the
        journey that leaves `origin` last. Same legs format.
        """
        if NATIVE is not None and type(t0) is int and type(deadline) is int and type(change) is int:
            out = (ctypes.c_int32 * 200)()
            n = NATIVE.planner_latest(_native_net(self, day), origin, target, t0, deadline, rounds, change, walk_start, out, 200)
            if n >= 0:
                return [("trip", out[k + 1], out[k + 2]) if out[k] else ("walk", *out[k + 1:k + 5]) for k in range(0, n, 5)] or None
        conns, ends, vehicle = day.conns, self._targets(target), day.vehicle
        starts = {origin: 0, **{s: w for s, w in (self.foot[origin] if walk_start else ())}}
        # need[r] = (per station: latest arrival there by vehicle that still works, {station: what comes next})
        times = [-math.inf] * len(self.names)
        for s, w in ends.items():
            times[s] = deadline - w
        need = [(times, {s: ("end", w) for s, w in ends.items()})]
        departures = [{}]         # per round: station -> (departure, board conn, alight conn)
        found = []                # (departure from origin, round, start station)
        best = -math.inf
        top = bisect.bisect_right(day.arrivals, deadline) - 1
        for r in range(1, rounds + 1):
            (prev, prev_how), new, off = need[r - 1], {}, {}
            for j in range(top, -1, -1):
                i = day.by_arrival[j]
                dep, arr, a, b, run, _ = conns[i]
                if arr <= best or arr < t0:
                    break
                if dep < t0:
                    continue
                run = vehicle.get(run, run)
                if run not in off:
                    if prev[b] < arr:
                        continue
                    off[run] = i
                if dep > new.get(a, (-math.inf,))[0]:
                    new[a] = (dep, i, off[run])
                    if a in starts and dep - starts[a] > best:
                        best = dep - starts[a]
            departures.append(new)
            start = max(((dep - starts[s], s) for s, (dep, _, _) in new.items() if s in starts), default=None)
            if start:
                found.append((start[0], r, start[1]))
            if not new or r == rounds:
                break
            nxt, how = prev[:], dict(prev_how)
            for s, (dep, _, _) in new.items():
                if dep - change > nxt[s]:
                    nxt[s], how[s] = dep - change, ("dep", r, s)
                for s2, w in self.foot[s]:
                    if dep - w - change > nxt[s2]:
                        nxt[s2], how[s2] = dep - w - change, ("walk", r, s, w)
            need.append((nxt, how))
        if not found:
            return None
        leave, r, s = max(found, key=lambda f: (f[0], -f[1]))
        legs = [("walk", origin, leave, s, starts[s])] if s != origin else []
        while True:
            _, board, alight = departures[r][s]
            legs.append(("trip", board, alight))
            b = conns[alight][3]
            how = need[r - 1][1][b]
            if how[0] == "end":
                if b != target:
                    legs.append(("walk", b, conns[alight][1], target, how[1]))
                return legs
            r, s = how[1], how[2]
            if how[0] == "walk":
                legs.append(("walk", b, conns[alight][1], s, how[3]))

    def leg_stop(self, s, trip, k):
        """Where a connection gets on or off: the station, at the place or platform set up for this line in the dashboard."""
        stop = dict(self.station_json(s), seq=k, platform=trip[10][k])
        set_up = self.platform_for(s, trip[2], trip, k)
        if set_up:
            stop.update(lat=set_up[0], lon=set_up[1], platform=set_up[2] or stop["platform"])
        if s in self.parent_of:
            stop["central"] = self.station_json(self.parent_of[s][0])
        return stop

    def _journey(self, day, legs):
        out = []
        for leg in legs:
            if leg[0] == "walk":
                _, a, at, b, w = leg
                out.append({"type": "walk", "from": self.station_json(a), "to": self.station_json(b),
                            "departure": (day.base + at) * 1000, "arrival": (day.base + at + w) * 1000})
                continue
            _, i, j = leg
            first, last = day.conns[i], day.conns[j]
            trip, service_day = self.run_trip(day, first[4])
            to_trip, to_k = self.run_trip(day, last[4])[0], last[5] + 1
            out.append({"type": "trip", "tripId": f"{trip[0]}:{trip[1]}:{service_day:%Y%m%d}", "line": trip[2],
                        "headsign": trip[3] or self.names[trip[7][-1]], "operator": trip[4], "mode": trip[5], "group": trip_group(trip),
                        "from": self.leg_stop(first[2], trip, first[5]), "to": self.leg_stop(last[3], to_trip, to_k),
                        "departure": (day.base + first[0]) * 1000, "arrival": (day.base + last[1]) * 1000})
            if first[4] != last[4]:
                # The bus goes on as another trip (60103 becomes 60104 at Krupina): still one bus, no change. Its stops
                # (trip()) run on through the next trip's, so the stop it's left at is counted along all of them.
                n = (service_day - self.first_day).days
                stops = self.through(first[4] // 3, n)
                end = self.trips[stops[-1][2]]
                out[-1]["headsign"] = end[3] or self.names[end[7][-1]]
                out[-1]["to"]["seq"] = next((x for x, s in enumerate(stops) if s[0] == last[4] // 3 and s[1] == to_k), to_k)
                out[-1]["continues"] = self.continues_json(stops, service_day)
            city = self.city.get(first[4] // 3)
            if city:
                # A city bus: the apps follow it live in sadzv (its stop order counts from 1).
                line_id, route, number, line, pids = city
                # sadzv only knows today's run: on another day the apps open the timetable trip instead
                # (tripId with fromIndex/toIndex, the same as any timetable leg).
                out[-1]["live"] = {"lineId": line_id, "routeNumber": route, "tripNumber": number, "line": line,
                                   "stopId": self.city_platforms[pids[first[5]]][4], "fromIndex": first[5], "toIndex": out[-1]["to"]["seq"]}
                out[-1]["from"].update(platformId=int(pids[first[5]]), seq=first[5] + 1)
                if first[4] == last[4]:
                    out[-1]["to"].update(platformId=int(pids[last[5] + 1]), seq=last[5] + 2)
        return {"departure": out[0]["departure"], "arrival": out[-1]["arrival"], "legs": out}


# ------------------------------------------------------------------ the compiled planner (planner/, Rust)
# The planner's three scans over a day's ~1 000 000 connections took up to 4 s a search in Python. libplanner.so runs
# the same scans (planner/src/lib.rs, line for line; test_planner.py compares them) ~50x faster and lets other requests
# run meanwhile. Without the file (a development machine), or with HUB_NATIVE_PLANNER=off, Python's own loops run.

class _Net(ctypes.Structure):
    _fields_ = [("n_conns", ctypes.c_int32), *((k, ctypes.POINTER(ctypes.c_int32)) for k in ("dep", "arr", "a", "b", "veh", "by_arrival")),
                ("n_veh", ctypes.c_int32), ("n_stations", ctypes.c_int32),
                *((k, ctypes.POINTER(ctypes.c_int32)) for k in ("foot_off", "foot_to", "foot_w"))]


def _load_native():
    if os.environ.get("HUB_NATIVE_PLANNER", "on") == "off":
        return None
    try:
        lib = ctypes.CDLL(str(Path(__file__).with_name("libplanner.so")))
    except OSError:
        return None
    i32, i64, net = ctypes.c_int32, ctypes.c_int64, ctypes.POINTER(_Net)
    lib.planner_search.argtypes = [net, i32, i32, i64, i32, i64, i32, i64, i64, ctypes.c_double, ctypes.POINTER(i64)]
    lib.planner_latest.argtypes = [net, i32, i32, i64, i64, i32, i64, i32, ctypes.POINTER(i32), i32]
    lib.planner_search.restype = lib.planner_latest.restype = i32
    return lib


NATIVE = _load_native()


def _ints(values):
    """(the numbers as 32-bit ints, a pointer to them for the library); the first keeps the second alive."""
    data = array.array("i", values) or array.array("i", [0])  # never an empty one: the library gets a real address
    return data, ctypes.cast((ctypes.c_int32 * len(data)).from_buffer(data), ctypes.POINTER(ctypes.c_int32))


def _native_net(tt, day):
    """The day's connections and the walking links laid out for the library; made once a day (~1 s), kept on it."""
    made = day.__dict__.get("_native")
    if made is None or made[0] is not tt.foot:
        offsets, to, walk = [0], [], []
        for links in tt.foot:
            to += [s for s, _ in links]
            walk += [w for _, w in links]
            offsets.append(len(to))
        vehicle = day.vehicle
        veh = [vehicle.get(c[4], c[4]) for c in day.conns]
        cols = [_ints(col) for col in ([c[0] for c in day.conns], [c[1] for c in day.conns], [c[2] for c in day.conns],
                                       [c[3] for c in day.conns], veh, day.by_arrival, offsets, to, walk)]
        p = [c[1] for c in cols]
        net = _Net(len(day.conns), *p[:6], max(veh, default=-1) + 1, len(tt.names), *p[6:])
        made = day._native = (tt.foot, net, cols)
    return made[1]


class Day:
    def __init__(self, d, base, conns, vehicle=None):
        self.date, self.base, self.conns, self.vehicle = d, base, conns, vehicle or {}
        self.deps = [c[0] for c in conns]
        self.by_arrival = sorted(range(len(conns)), key=lambda i: conns[i][1])
        self.arrivals = [conns[i][1] for i in self.by_arrival]
        self.from_station, self.to_station = {}, {}
        for i, c in enumerate(conns):
            self.from_station.setdefault(c[2], []).append(i)
            self.to_station.setdefault(c[3], []).append(i)


def along(points, f):
    """The point a fraction f of the way along a polyline [(lat, lon), …]."""
    if len(points) < 2:
        return points[0]
    lengths = [meters(*p, *q) for p, q in zip(points, points[1:])]
    goal, total = f * sum(lengths), 0.0
    for (p, q), l in zip(zip(points, points[1:]), lengths):
        if total + l >= goal and l > 0:
            g = (goal - total) / l
            return p[0] + (q[0] - p[0]) * g, p[1] + (q[1] - p[1]) * g
        total += l
    return points[-1]


@functools.lru_cache(maxsize=20000)
def name_keys(name):
    """
    A stop's name as a direction can say it: the whole name, or just its town. "Zvolen, Západ" -> {"zvolen zapad",
    "zvolen"}, so "towards Krupina" fits every Krupina stop while "towards Zvolen, Západ" fits only that one.
    """
    return frozenset((" ".join(fold(str(name))), " ".join(fold(str(name).split(",")[0]))))


def directions_of(spot):
    """A place's or sub-station's directions; one set up before directions existed has its lines as its only one."""
    return spot.get("directions") or ([{"name": "", "lines": spot.get("lines") or [], "towards": []}] if spot.get("lines") else [])


def line_edit_key(trip):
    """The key of an edit for every way of a line: the timetable's own operator and line number."""
    return f"l:{trip[4]}|{trip[2]}"


def line_key(line):
    """A line as the dashboard writes it and the timetable has it: "60101", "Linka 34" -> "34"."""
    return str(line or "").strip().split(" ")[-1].lower()


def inside_polygon(lat, lon, points):
    """Ray casting: is (lat, lon) inside the polygon [[lat, lon], …]?"""
    inside, j = False, len(points) - 1
    for i in range(len(points)):
        (yi, xi), (yj, xj) = points[i], points[j]
        if (yi > lat) != (yj > lat) and lon < (xj - xi) * (lat - yi) / ((yj - yi) or 1e-12) + xi:
            inside = not inside
        j = i
    return inside


# Map edits from the dashboard (the hub loads them from its database): moved stops by station id
# {"name", "lat", "lon", "origLat", "origLon"}; road traces between two stations "from>to" -> [[lat, lon], …];
# stations' extra places, zones and the central flag {"name", "places": [{"label", "platform", "lat", "lon", "lines", "directions"}],
# "zone", "central"}; and sub-stations of central stations {"name", "parent", "label", "platform", "lines", "directions"} by the
# sub-station's id. A direction is {"name", "lines", "towards"}; "lines" of a place is all its directions' lines together.
# 1.58.0: train parts follow the railway. gtfs.sk's copy of ŽSR's feed has each train's shape traced along
# OpenStreetMap's railways (© OpenStreetMap contributors, ODbL); only the shapes are taken from it, the timetable stays
# ŽSR's own. "a>b" (station ids) -> points; a part drawn or snapped in the dashboard wins over it.
RAIL_SHAPES = "zsr-shapes"
RAIL_SHAPES_URL = "https://github.gtfs.sk/modified-zsr-feed/gtfs.zip"
rail_traces = {}


class TraceMap(dict):
    """The traces drawn and snapped in the dashboard (the database), with the railway traces under them."""

    def get(self, key, default=None):
        return dict.__getitem__(self, key) if dict.__contains__(self, key) else rail_traces.get(key, default)

    def __contains__(self, key):
        return dict.__contains__(self, key) or key in rail_traces

    def __getitem__(self, key):
        return dict.__getitem__(self, key) if dict.__contains__(self, key) else rail_traces[key]


def rail_shapes(path):
    """{train as written ("Os 7336", "EC 120"): [(lat, lon), …]} from gtfs.sk's copy of ŽSR's feed."""
    with zipfile.ZipFile(path) as zf:
        def rows(name):
            return csv.DictReader(io.TextIOWrapper(zf.open(name), "utf-8-sig"))
        shape_of = {}
        for r in rows("trips.txt"):
            if r.get("shape_id"):
                shape_of.setdefault((r.get("trip_short_name") or "").strip(), r["shape_id"])
        points = {}
        for r in rows("shapes.txt"):
            points.setdefault(r["shape_id"], []).append((int(r["shape_pt_sequence"]), float(r["shape_pt_lat"]), float(r["shape_pt_lon"])))
    shapes = {sid: [(a, b) for _, a, b in sorted(p)] for sid, p in points.items()}
    return {train: shapes[sid] for train, sid in shape_of.items() if sid in shapes}


def build_rail_traces(t, shapes):
    """The railway between each two stations a train stops at, cut from the train's shape (stations within 400 m of it)."""
    traces, ids = {}, t.station_ids
    for trip in t.trips:
        if trip[0] not in RAIL_FEEDS:
            continue
        stops = trip[7]
        keys = [f"{ids[a]}>{ids[b]}" for a, b in zip(stops, stops[1:])]
        shape = shapes.get(trip[2])
        if not shape or all(k in traces for k in keys):
            continue
        scale = math.cos(math.radians(shape[0][0]))
        at, prev = 0, None
        for k, s in enumerate(stops):
            if t.lat[s] is None:
                prev = None
                continue
            la, lo = t.lat[s], t.lon[s]
            best, where = math.inf, None
            for i in range(at, len(shape)):
                d = (shape[i][0] - la) ** 2 + ((shape[i][1] - lo) * scale) ** 2
                if d < best:
                    best, where = d, i
            if where is None or math.sqrt(best) * 111_000 > 400:
                prev = None
                continue
            if prev is not None and where > prev and keys[k - 1] not in traces:
                traces[keys[k - 1]] = [list(p) for p in shape[prev:where + 1]]
            prev, at = where, where
    return traces


edits = {"stops": {}, "segments": TraceMap(), "stations": {}, "children": {}, "routes": {}, "vias": {}, "extra_stations": [],
         "extra_trips": [], "links": []}


# ------------------------------------------------------------------ downloads, the daily refresh, the log

current = None  # the Timetable in use; replaced whole
LOG = collections.deque(maxlen=300)   # (epoch s, text) for the dashboard
downloads = {}                        # feed -> {"at", "result"} of the last download attempt
_update_lock = threading.Lock()
_wake = threading.Event()


def log(text):
    LOG.append((int(time.time()), text))
    print(f"[timetable] {text}", flush=True)


def fetch(url, path):
    """The feed at url if it changed since our copy (which must have come from the same place), else None."""
    source = path.with_suffix(".src")  # where our copy came from: a copy from elsewhere is never "unchanged"
    request = urllib.request.Request(url, headers={"User-Agent": "emhub (Plan&Ride)"})
    if path.exists() and source.exists() and source.read_text() == url:
        request.add_header("If-Modified-Since", formatdate(path.stat().st_mtime, usegmt=True))
    try:
        with urllib.request.urlopen(request, timeout=120) as response:
            data = response.read()
    except urllib.error.HTTPError as error:
        if error.code == 304:
            return None
        raise
    zipfile.ZipFile(io.BytesIO(data)).testzip()
    tmp = path.with_suffix(".tmp")
    tmp.write_bytes(data)
    tmp.replace(path)
    source.write_text(url)
    return data


def download(folder, feeds):
    """Fetch feeds that changed (If-Modified-Since); a failed download keeps the previous file.
    Our CIS conversion first; only a feed it doesn't have (404) falls back to transiq."""
    folder.mkdir(parents=True, exist_ok=True)
    changed = 0
    if any(f in feeds for f in RAIL_FEEDS):
        try:
            fetch(RAIL_SHAPES_URL, folder / f"{RAIL_SHAPES}.zip")
        except Exception as error:  # noqa: BLE001 - the previous shapes stay
            log(f"railway shapes: {error}")
    for feed in feeds:
        path = folder / f"{feed}.zip"
        try:
            try:
                url = source_url(feed) if feed in FEED_SOURCES else CIS_URL.format(feed) if CIS_URL else FEED_URL.format(feed)
                data = fetch(url, path)
            except urllib.error.HTTPError as error:
                if feed in FEED_SOURCES or not CIS_URL or error.code != 404:
                    raise
                url = FEED_URL.format(feed)
                data = fetch(url, path)
            origin = "official" if feed in FEED_SOURCES else "cis" if url != FEED_URL.format(feed) else "transiq"
            result = "unchanged" if data is None else f"updated ({len(data) // 1024} kB, {origin})"
            changed += data is not None
        except urllib.error.HTTPError as error:
            result = f"HTTP {error.code}"
        except Exception as error:  # noqa: BLE001
            result = f"failed: {error}"
        downloads[feed] = {"at": int(time.time()), "result": result}
        if result != "unchanged":
            log(f"{feed}: {result}")
    return changed


def city_days(folder):
    """The days of city buses read by sadzv.collect, oldest first."""
    days = []
    for path in sorted(Path(folder).glob("sadzv-*.json")):
        try:
            days.append(json.loads(path.read_text(encoding="utf-8")))
        except Exception as error:  # noqa: BLE001
            log(f"{path.name}: {error}")
    return days


def load(folder, feeds):
    global current
    started = time.time()
    paths = {f: folder / f"{f}.zip" for f in feeds if (folder / f"{f}.zip").exists()}
    dpmbb = folder / f"{DPMBB_FEED}.json"
    built = Timetable(paths, city=city_days(folder), dpmbb=json.loads(dpmbb.read_text(encoding="utf-8")) if dpmbb.exists() else None)
    today = datetime.now(ZONE).date()
    for d in (today - timedelta(days=1), today, today + timedelta(days=1)):  # the map's buses now and the first search mustn't wait
        built.day(d)
    # 1.57.0: today without trains (apps before 2.18.0), towns and the search words ready too, and the planner's arrays.
    built.towns()
    built.search_words()
    built._busy = collections.Counter(s for trip in built.trips for s in trip[7])  # 1.68.0: the first plan took 0.8 s for it
    for day in (built.day(today), built.day(today, OLD_APPS)):
        if NATIVE is not None:
            _native_net(built, day)
    shapes = folder / f"{RAIL_SHAPES}.zip"
    if any(f in paths for f in RAIL_FEEDS) and shapes.exists():
        try:
            global rail_traces
            rail_traces = build_rail_traces(built, rail_shapes(shapes))
        except Exception as error:  # noqa: BLE001 - trains drawn straight, nothing worse
            log(f"railway shapes not read: {error}")
    current = built
    changed()
    for step in on_loaded:
        try:
            step(built)
        except Exception:  # noqa: BLE001 - a report about the build never stops the build
            traceback.print_exc()
    failed = [f for f, n in built.feeds.items() if n == "failed"]
    log(f"loaded {len(built.trips)} trips, {len(built.names)} stations from {len(paths)} feeds "
        f"in {time.time() - started:.0f} s" + (f"; failed: {', '.join(failed)}" if failed else ""))


_collect = None  # sadzv.collect, set by start(): today's city buses
on_loaded = []  # emHUB's own steps after each build (feed health, what changed), each given the new timetable


def update(folder, feeds, fetch=True):
    """Download (optional), read today's city buses (once a day) and rebuild; one at a time."""
    if not _update_lock.acquire(blocking=False):
        return False
    try:
        if os.environ.get("HUB_RUST_TIMETABLE"):  # 2.8.0: the Rust server downloads and reads sadzv; here it is only loaded
            fetch = False
        if fetch:
            log(f"checking {len(feeds)} feeds for updates")
            download(folder, feeds)
        if _collect and not os.environ.get("HUB_RUST_TIMETABLE"):
            try:
                if _collect(folder):
                    downloads[CITY_FEED] = {"at": int(time.time()), "result": "read"}
            except Exception as error:  # noqa: BLE001 - the previous days still stand in
                log(f"city buses not read: {error}")
                # emHUB's feed alert: the trip count hardly moves (earlier days stand in), so say it outright.
                downloads[CITY_FEED] = {"at": int(time.time()), "result": f"not read: {error}"}
        load(folder, feeds)
    except Exception as error:  # noqa: BLE001 - keep the previous timetable
        traceback.print_exc()
        log(f"update failed, keeping the previous timetable: {error}")
    finally:
        _update_lock.release()
    return True


def refresher(folder, feeds):
    """Load at start (downloading anything missing), then refresh every night at 04:30 or when asked."""
    # A feed we don't have, or don't know the source of (from before 1.12.0), is fetched right away.
    update(folder, feeds(), fetch=any(not (folder / f"{f}.zip").exists() or not (folder / f"{f}.src").exists() for f in feeds()))
    while True:
        now = datetime.now(ZONE)
        wake = now.replace(hour=4, minute=30, second=0, microsecond=0)
        if wake <= now:
            wake += timedelta(days=1)
        _wake.wait((wake - now).total_seconds())
        _wake.clear()
        update(folder, feeds())


def start(folder, feeds, collect=None):
    """feeds: a function returning the feed list (it can change in the dashboard); collect: sadzv.collect."""
    global _collect
    _collect = collect
    threading.Thread(target=refresher, args=(Path(folder), feeds), daemon=True).start()
    if SNAPSHOT:
        threading.Thread(target=snapshot_writer, daemon=True).start()


# ------------------------------------------------------------------ the snapshot for emHUB 2 (Rust)
# 2.0.0: the Rust server answers the apps' timetable questions from the timetable built here: after each load and
# each map edit the whole of it goes to HUB_SNAPSHOT (JSON) and the Rust server reloads it. Written by a forked copy of
# this process, so requests here don't wait for it. Empty HUB_SNAPSHOT: none written.
SNAPSHOT = os.environ.get("HUB_SNAPSHOT", "")
generation, _changed_at = 0, 0.0
snapshot_extra = lambda: {}  # noqa: E731 - hub.py sets it: what the snapshot carries besides the timetable (prices, zones)


def changed():
    """The timetable or its edits changed: a new snapshot is written once things are quiet for 3 s."""
    global generation, _changed_at
    generation += 1
    _changed_at = time.time()


def snapshot(t):
    """Everything the Rust server needs to answer as this Timetable does, as plain JSON values."""
    services, service_index = [], {}
    for key, days in t.services.items():
        service_index[key] = len(services)
        services.append(sorted(days))
    trips = [[tr[0], tr[1], tr[2], tr[3], tr[4], tr[5], service_index.get(tr[6], -1), tr[7], tr[8], tr[9], tr[10]]
             for tr in t.trips]
    segments = {}
    for key in set(edits["segments"]) | set(rail_traces):
        points = edits["segments"].get(key)
        if points:
            segments[key] = [list(p) for p in points]
    return {
        "version": 1, "generation": generation, "built": t.built, "first_day": t.first_day.isoformat(),
        "station_ids": t.station_ids, "names": t.names, "lat": t.lat, "lon": t.lon, "weight": t.weight,
        "words": t.search_words(), "groups": [sorted(g) for g in t.station_groups()], "deleted": sorted(t.deleted),
        "towns": [[key, town, picked] for key, (town, picked) in t.towns().items()],
        "trips": trips, "services": services, "blocks": t.blocks,
        "places": {str(s): v for s, v in t.places.items()}, "zones": {str(s): v for s, v in t.zones.items()},
        "central": sorted(t.central), "children": {str(s): [[c, info] for c, info in v] for s, v in t.children.items()},
        "parent_of": {str(s): [p, info] for s, (p, info) in t.parent_of.items()},
        "segments": segments,
        "city": {str(i): [c[0], c[1], c[2], c[3], list(c[4])] for i, c in t.city.items()},
        "city_platforms": {str(k): v for k, v in t.city_platforms.items()},
        "foot": t.foot,
        **snapshot_extra(),
    }


def write_snapshot(t, path):
    """In a forked copy (the data as it is at this moment, no lock held long here): JSON to path, swapped in whole."""
    pid = os.fork()
    if pid == 0:
        code = 1
        try:
            tmp = f"{path}.{os.getpid()}.tmp"
            with open(tmp, "w", encoding="utf-8") as f:
                json.dump(snapshot(t), f, ensure_ascii=False, separators=(",", ":"))
            os.replace(tmp, path)
            code = 0
        finally:
            os._exit(code)
    deadline = time.time() + 300
    while time.time() < deadline:
        done, status = os.waitpid(pid, os.WNOHANG)
        if done:
            return os.waitstatus_to_exitcode(status) == 0
        time.sleep(0.5)
    os.kill(pid, 9)
    os.waitpid(pid, 0)
    return False


def snapshot_writer():
    written = None
    while True:
        time.sleep(2)
        t = current
        if t is None or written == (id(t), generation) or time.time() - _changed_at < 3:
            continue
        key, started = (id(t), generation), time.time()
        try:
            ok = write_snapshot(t, SNAPSHOT)
        except Exception:  # noqa: BLE001
            traceback.print_exc()
            ok = False
        log(f"snapshot for the Rust server {'written' if ok else 'FAILED'} in {time.time() - started:.1f} s")
        written = key


def request_update():
    """Ask the refresher to download and rebuild now (the dashboard's button)."""
    _wake.set()


def status(folder, feeds):
    t = current
    files = {}
    for feed in feeds:
        path = Path(folder) / f"{feed}.zip"
        files[feed] = {"size": path.stat().st_size if path.exists() else None,
                       "modified": int(path.stat().st_mtime) if path.exists() else None,
                       "trips": (t.feeds.get(feed) if t else None), **downloads.get(feed, {})}
    days = sorted(Path(folder).glob("sadzv-*.json"))
    if days:
        files[CITY_FEED] = {"size": days[-1].stat().st_size, "modified": int(days[-1].stat().st_mtime),
                            "trips": t.feeds.get(CITY_FEED) if t else None,
                            "result": f"{len(days)} days read from sadzv, latest {days[-1].stem[6:]}", "at": int(days[-1].stat().st_mtime)}
        if downloads.get(CITY_FEED, {}).get("result", "").startswith("not read"):  # today's read failed: the Timetable page says so
            files[CITY_FEED].update(downloads[CITY_FEED], result=downloads[CITY_FEED]["result"] + "; " + files[CITY_FEED]["result"])
    return {"ready": t is not None, "busy": _update_lock.locked(), "builtAt": int(t.built) if t else None,
            "trips": len(t.trips) if t else 0, "stations": len(t.names) if t else 0, "feeds": files,
            "log": [{"at": at, "text": text} for at, text in reversed(LOG)]}
