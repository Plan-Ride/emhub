#!/usr/bin/env python3
"""
emhub: bug reports + community bus delays for Plan&Ride (testEM), and the Plan&Ride website.

One stdlib-only process:
  /, /privacy, /support, /changelog (and /en/...)   public website, pages edited in the dashboard
  /robots.txt, /sitemap.xml                         for search engines
  /api/v1/*      public API used by the Android app and the web app (X-App-Key)
  /login, /auth  admin sign-in (local password or Authentik via OIDC)
  /dashboard     admin dashboard (bugs, community tracking, settings)
  /admin/api/*   JSON API behind the dashboard (session cookie)
  /api/v1/timetable/*   stops, boards, trips and connections from open GTFS feeds (timetable.py)

Configuration comes from environment variables (see hub.env.example).
"""
from concurrent.futures import ThreadPoolExecutor
import concurrent.futures
import base64
import binascii
import hashlib
import hmac
import html
import imaplib
import ipaddress
import json
import math
import os
import queue
import re
import secrets
import shutil
import smtplib
import socket
import sqlite3
import struct
import ssl
import sys
import threading
import time
import traceback
import urllib.error
import urllib.parse
import urllib.request
import zlib
import statistics
from collections import deque
from datetime import date, datetime, timedelta
from zoneinfo import ZoneInfo
from email.message import EmailMessage
from email import policy as email_policy
from email.parser import BytesParser
from email.utils import getaddresses, parsedate_to_datetime
from email.utils import formataddr, make_msgid
from http import HTTPStatus
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

import fares
import fleet
import sadzv
import timetable

# 1.68.0: one TLS context for every outgoing request. urllib made a new one each time (71 ms of CPU loading the CA list),
# so each fetch of sadzv, qrbus, the city page or the weather cost ~90 ms of CPU.
urllib.request.install_opener(urllib.request.build_opener(urllib.request.HTTPSHandler(context=ssl.create_default_context())))

VERSION = "1.68.0"
HERE = Path(__file__).resolve().parent
ENV = os.environ.get

PUBLIC_URL = ENV("HUB_PUBLIC_URL", "http://localhost:8080").rstrip("/")
# Older hostnames the dashboard may still be opened on (e.g. after a domain move), comma-separated.
# The Android app's signing certificates (SHA-256), as in the web server (App Links): Play Console's three and the
# team computer's build key.
APP_CERTS = [
    "F3:FD:B9:E8:A6:22:ED:94:6E:66:08:55:B1:3E:E6:D3:1E:87:5B:EE:C3:2B:04:58:A0:1B:F9:E7:10:98:AC:6B",
    "F7:31:02:25:C5:6F:3C:CA:D3:67:11:EC:3C:6B:2C:CF:79:7F:25:B2:97:4F:3C:01:4D:E4:1F:38:00:9F:5A:FA",
    "8B:D4:13:A3:90:62:0C:E7:68:72:4C:29:17:A6:73:71:F8:E8:9F:5A:88:F9:C8:E1:C9:4A:8C:46:AE:7C:3F:5D",
    "1F:28:6B:2E:70:27:60:C2:23:62:70:85:85:40:38:5A:01:2D:8E:80:CD:34:BF:7E:35:CE:EF:90:E2:D1:DA:F2",
]
ORIGINS = {PUBLIC_URL} | {o.strip().rstrip("/") for o in ENV("HUB_EXTRA_ORIGINS", "").split(",") if o.strip()}
DB_PATH = ENV("HUB_DB", str(HERE / "hub.db"))
APP_KEYS = {k.strip() for k in ENV("HUB_APP_KEYS", "dev-key").split(",") if k.strip()}
# Email and Authentik settings are edited in the dashboard (Settings) and stored in the
# database. These environment variables are only the starting values.
SETTINGS = {  # key: (env var, default, is secret)
    "admin_email": ("HUB_ADMIN_EMAIL", "", False),
    "mail_from": ("HUB_MAIL_FROM", "Plan&Ride <noreply@karafa.network>", False),
    "mail_reply_to": ("HUB_MAIL_REPLY_TO", "", False),
    "smtp_host": ("HUB_SMTP_HOST", "localhost", False),
    "smtp_port": ("HUB_SMTP_PORT", "25", False),
    "smtp_user": ("HUB_SMTP_USER", "", False),
    "smtp_pass": ("HUB_SMTP_PASS", "", True),
    "smtp_security": ("HUB_SMTP_SECURITY", "none", False),  # none | starttls | ssl
    # 1.44.0: the shared mailbox in the Mail tab, read over IMAP (Proton Bridge on this machine: 127.0.0.1:1143, STARTTLS).
    "imap_host": ("HUB_IMAP_HOST", "127.0.0.1", False),
    "imap_port": ("HUB_IMAP_PORT", "1143", False),
    "imap_user": ("HUB_IMAP_USER", "", False),
    "imap_pass": ("HUB_IMAP_PASS", "", True),
    "imap_security": ("HUB_IMAP_SECURITY", "starttls", False),  # none | starttls | ssl
    "oidc_issuer": ("HUB_OIDC_ISSUER", "", False),
    "oidc_client_id": ("HUB_OIDC_CLIENT_ID", "", False),
    "oidc_client_secret": ("HUB_OIDC_CLIENT_SECRET", "", True),
    "oidc_label": ("HUB_OIDC_LABEL", "Authentik", False),
    "oidc_role_map": ("HUB_OIDC_ROLE_MAP", "", False),  # "group = admin", one per line; see role_rules()
    "gtfs_feeds": ("HUB_GTFS_FEEDS", timetable.DEFAULT_FEEDS, False),  # transiq feed names, comma-separated
    "web_url": ("HUB_WEB_URL", "", False),  # the web version (iPhone PWA): shared trips open there
}
GTFS_DIR = Path(ENV("HUB_GTFS_DIR", str(Path(DB_PATH).parent / "gtfs")))
INVITE_HOURS = 72
SECURE_COOKIES = PUBLIC_URL.startswith("https://")
SESSION_DAYS = 14

# awaiting_release: fixed, but the version with the fix isn't out yet (Releases marks it resolved and tells the reporter).
BUG_STATUSES = ["new", "triaged", "in_progress", "awaiting_release", "resolved", "closed"]
BUG_CATEGORIES = ["crash", "ticket", "departures", "planner", "tracking", "account", "feature", "other"]
# A report is a bug or a feature suggestion; the dashboard lists them separately.
BUG_KINDS = ("bug", "feature")

# Community delay: how far back reports count, and how fast they fade.
COMMUNITY_WINDOW_S = 45 * 60
GPS_WINDOW_S = 3 * 60  # riders' phones on the bus: only this recent counts
# arrival: at the stop (a tap, or a phone on the bus standing there); position: a tap;
# gps: a phone on the bus between stops; departed / passed: the exact moment it left or
# drove past a stop (timetable times are departures, so these are the most exact delays).
REPORT_KINDS = ("arrival", "position", "gps", "departed", "passed")
PHONE_KINDS = ("gps", "departed", "passed")
EXACT_KINDS = ("departed", "passed")
COMMUNITY_HALF_LIFE_S = 10 * 60
MAX_ABS_DELAY_S = 3 * 60 * 60   # latest a bus can plausibly be
MAX_EARLY_S = 20 * 60            # earliest: a report further ahead of the timetable is a mistake
# History: earlier runs of the same trip on the same kind of day predict today's delay.
HISTORY_DAYS = 120
HISTORY_RUNS = 10
HISTORY_MIN_RUNS = 2
HISTORY_LATE_S = 120
LOCAL_ZONE = ZoneInfo("Europe/Bratislava")


# ------------------------------------------------------------------ database

SCHEMA = """
PRAGMA journal_mode=WAL;
CREATE TABLE IF NOT EXISTS map_stops (
  station_id TEXT PRIMARY KEY,
  name TEXT NOT NULL,
  lat REAL NOT NULL,
  lon REAL NOT NULL,
  orig_lat REAL,
  orig_lon REAL,
  updated_by TEXT NOT NULL DEFAULT '',
  updated_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS map_stations (
  station_id TEXT PRIMARY KEY,
  name TEXT NOT NULL,
  data TEXT NOT NULL,
  updated_by TEXT NOT NULL DEFAULT '',
  updated_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS map_children (
  child_id TEXT PRIMARY KEY,
  name TEXT NOT NULL,
  parent_id TEXT NOT NULL,
  data TEXT NOT NULL,
  updated_by TEXT NOT NULL DEFAULT '',
  updated_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS map_segments (
  segment TEXT PRIMARY KEY,
  points TEXT NOT NULL,
  source TEXT NOT NULL DEFAULT 'manual',
  updated_by TEXT NOT NULL DEFAULT '',
  updated_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS users (
  id INTEGER PRIMARY KEY,
  username TEXT UNIQUE NOT NULL,
  password_hash TEXT NOT NULL,
  email TEXT NOT NULL DEFAULT '',
  oidc_sub TEXT UNIQUE,
  oidc_name TEXT NOT NULL DEFAULT '',
  created_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS crowd_reports (
  id INTEGER PRIMARY KEY,
  created_at INTEGER NOT NULL,
  trip_key TEXT NOT NULL,
  level INTEGER NOT NULL,
  reporter TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS crowd_trip ON crowd_reports(trip_key, created_at);
CREATE TABLE IF NOT EXISTS submissions (
  id INTEGER PRIMARY KEY,
  created_at INTEGER NOT NULL,
  kind TEXT NOT NULL,
  name TEXT NOT NULL,
  email TEXT NOT NULL DEFAULT '',
  data TEXT NOT NULL,
  status TEXT NOT NULL DEFAULT 'new',
  note TEXT NOT NULL DEFAULT '',
  reviewed_by TEXT NOT NULL DEFAULT '',
  reviewed_at INTEGER
);
CREATE TABLE IF NOT EXISTS saved_replies (
  id INTEGER PRIMARY KEY,
  title TEXT NOT NULL,
  body_sk TEXT NOT NULL DEFAULT '',
  body_en TEXT NOT NULL DEFAULT '',
  updated_at INTEGER NOT NULL,
  updated_by TEXT NOT NULL DEFAULT ''
);
CREATE TABLE IF NOT EXISTS releases (
  version TEXT PRIMARY KEY,
  released_at INTEGER,
  notes_en TEXT NOT NULL DEFAULT '',
  notes_sk TEXT NOT NULL DEFAULT '',
  notified INTEGER NOT NULL DEFAULT 0,
  updated_by TEXT NOT NULL DEFAULT ''
);
CREATE TABLE IF NOT EXISTS map_history (
  id INTEGER PRIMARY KEY,
  created_at INTEGER NOT NULL,
  username TEXT NOT NULL,
  action TEXT NOT NULL,
  tbl TEXT NOT NULL,
  key_col TEXT NOT NULL,
  key TEXT NOT NULL,
  before TEXT,
  after TEXT,
  undone_at INTEGER
);
CREATE TABLE IF NOT EXISTS search_stats (
  day TEXT NOT NULL,
  kind TEXT NOT NULL,
  a TEXT NOT NULL,
  b TEXT NOT NULL DEFAULT '',
  n INTEGER NOT NULL DEFAULT 0,
  empty INTEGER NOT NULL DEFAULT 0,
  PRIMARY KEY (day, kind, a, b)
);
CREATE TABLE IF NOT EXISTS feed_history (
  day TEXT NOT NULL,
  feed TEXT NOT NULL,
  trips INTEGER,
  result TEXT NOT NULL DEFAULT '',
  alerted INTEGER NOT NULL DEFAULT 0,
  PRIMARY KEY (day, feed)
);
CREATE TABLE IF NOT EXISTS build_snapshots (
  built INTEGER PRIMARY KEY,
  data TEXT NOT NULL,
  changes TEXT NOT NULL DEFAULT ''
);
CREATE TABLE IF NOT EXISTS notices (
  id INTEGER PRIMARY KEY,
  created_at INTEGER NOT NULL,
  updated_at INTEGER NOT NULL,
  updated_by TEXT NOT NULL DEFAULT '',
  level TEXT NOT NULL DEFAULT 'info',
  title_sk TEXT NOT NULL DEFAULT '',
  title_en TEXT NOT NULL DEFAULT '',
  body_sk TEXT NOT NULL DEFAULT '',
  body_en TEXT NOT NULL DEFAULT '',
  lines TEXT NOT NULL DEFAULT '',
  stops TEXT NOT NULL DEFAULT '',
  starts_at INTEGER,
  ends_at INTEGER
);
CREATE TABLE IF NOT EXISTS audit_log (
  id INTEGER PRIMARY KEY,
  created_at INTEGER NOT NULL,
  username TEXT NOT NULL,
  action TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS trip_links (
  id INTEGER PRIMARY KEY,
  created_at INTEGER NOT NULL,
  username TEXT NOT NULL DEFAULT '',
  data TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS admin_lines (
  id INTEGER PRIMARY KEY,
  created_at INTEGER NOT NULL,
  updated_at INTEGER NOT NULL,
  updated_by TEXT NOT NULL,
  data TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS map_vias (
  segment TEXT PRIMARY KEY,
  points TEXT NOT NULL,
  updated_by TEXT NOT NULL DEFAULT '',
  updated_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS map_ways (
  way_key TEXT PRIMARY KEY,
  data TEXT NOT NULL,
  updated_by TEXT NOT NULL DEFAULT '',
  updated_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS map_routes (
  route_key TEXT PRIMARY KEY,
  stations TEXT NOT NULL,
  updated_by TEXT NOT NULL DEFAULT '',
  updated_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS sessions (
  token_hash TEXT PRIMARY KEY,
  user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
  expires_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS oidc_states (
  state TEXT PRIMARY KEY,
  verifier TEXT NOT NULL,
  mode TEXT NOT NULL,
  user_id INTEGER,
  created_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS bugs (
  id INTEGER PRIMARY KEY,
  created_at INTEGER NOT NULL,
  updated_at INTEGER NOT NULL,
  status TEXT NOT NULL DEFAULT 'new',
  category TEXT NOT NULL DEFAULT 'other',
  title TEXT NOT NULL,
  description TEXT NOT NULL,
  name TEXT NOT NULL DEFAULT '',
  email TEXT NOT NULL DEFAULT '',
  platform TEXT NOT NULL DEFAULT '',
  app_version TEXT NOT NULL DEFAULT '',
  device TEXT NOT NULL DEFAULT '',
  logs TEXT NOT NULL DEFAULT '',
  consent_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS openday_answers (
  id INTEGER PRIMARY KEY,
  created_at INTEGER NOT NULL,
  lang TEXT NOT NULL,
  liked TEXT NOT NULL DEFAULT '',
  download TEXT NOT NULL DEFAULT '',
  travel TEXT NOT NULL DEFAULT '',
  rating INTEGER,
  comment TEXT NOT NULL DEFAULT ''
);
CREATE TABLE IF NOT EXISTS submission_images (
  id INTEGER PRIMARY KEY,
  submission_id INTEGER NOT NULL REFERENCES submissions(id) ON DELETE CASCADE,
  created_at INTEGER NOT NULL,
  mime TEXT NOT NULL,
  data BLOB NOT NULL
);
CREATE TABLE IF NOT EXISTS bug_images (
  id INTEGER PRIMARY KEY,
  bug_id INTEGER NOT NULL REFERENCES bugs(id) ON DELETE CASCADE,
  created_at INTEGER NOT NULL,
  mime TEXT NOT NULL,
  data BLOB NOT NULL
);
CREATE TABLE IF NOT EXISTS bug_messages (
  id INTEGER PRIMARY KEY,
  bug_id INTEGER NOT NULL REFERENCES bugs(id) ON DELETE CASCADE,
  created_at INTEGER NOT NULL,
  kind TEXT NOT NULL,            -- reply | note | status | system
  author TEXT NOT NULL DEFAULT '',
  body TEXT NOT NULL,
  mail_status TEXT NOT NULL DEFAULT ''
);
CREATE TABLE IF NOT EXISTS community_reports (
  id INTEGER PRIMARY KEY,
  created_at INTEGER NOT NULL,
  trip_key TEXT NOT NULL,
  line TEXT NOT NULL,
  stop_index INTEGER NOT NULL,
  stop_name TEXT NOT NULL,
  scheduled_ms INTEGER NOT NULL,
  delay_s INTEGER NOT NULL,
  reporter TEXT NOT NULL,
  platform TEXT NOT NULL DEFAULT ''
);
CREATE INDEX IF NOT EXISTS community_trip ON community_reports(trip_key, created_at);
CREATE INDEX IF NOT EXISTS community_time ON community_reports(created_at);
CREATE TABLE IF NOT EXISTS blocked_reporters (
  reporter TEXT PRIMARY KEY,
  created_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS settings (
  key TEXT PRIMARY KEY,
  value TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS email_templates (
  name TEXT PRIMARY KEY,
  html TEXT NOT NULL,
  updated_at INTEGER NOT NULL,
  updated_by TEXT NOT NULL DEFAULT ''
);
CREATE TABLE IF NOT EXISTS site_pages (
  name TEXT NOT NULL,
  lang TEXT NOT NULL,
  html TEXT NOT NULL,
  updated_at INTEGER NOT NULL,
  updated_by TEXT NOT NULL DEFAULT '',
  PRIMARY KEY (name, lang)
);
CREATE TABLE IF NOT EXISTS invites (
  token_hash TEXT PRIMARY KEY,
  user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
  expires_at INTEGER NOT NULL
);
"""


class Connection(sqlite3.Connection):
    """Closed when its `with db()` ends: sqlite's own only commits, and the rest waited for garbage collection, which
    (with a traceback or other cycle holding one) kept ~500 open after 3 days until the 1024 file limit ran out."""
    def __exit__(self, *exc):
        super().__exit__(*exc)
        self.close()
        return False


def db():
    # Autocommit: handlers answer inside `with db()`, so every write must be visible
    # to the next request before the response goes out.
    # ponytail: no multi-statement transactions; fine for these small independent writes.
    conn = sqlite3.connect(DB_PATH, timeout=10, isolation_level=None, factory=Connection)
    conn.row_factory = sqlite3.Row
    conn.execute("PRAGMA foreign_keys=ON")
    return conn


# Saved replies to start with (editable and addable in the dashboard): title, Slovak, English.
DEFAULT_REPLIES = [
    ("Update the app",
     "Ďakujeme za hlásenie. Prosím, aktualizujte si Plan&Ride na najnovšiu verziu v Google Play a dajte nám vedieť, či sa to stále deje.",
     "Thanks for the report. Please update Plan&Ride to the latest version in Google Play and let us know if it still happens."),
    ("Allow alarms and reminders",
     "Ďakujeme, našli sme príčinu. Android 14 a novší spúšťa pripomienky bez povolenia „Budíky a pripomienky“ až s hodinovým oneskorením. "
     "Povoľte ho v Nastavenia > Aplikácie > Plan&Ride > Budíky a pripomienky. Pomôže aj nastaviť batériu pre Plan&Ride na „Bez obmedzení“.",
     "Thanks, we found the cause. Android 14 and newer can start reminders up to an hour late without the Alarms and reminders permission. "
     "Allow it in Settings > Apps > Plan&Ride > Alarms and reminders. Setting Plan&Ride's battery use to Unrestricted helps too."),
    ("Fixed in the next update",
     "Ďakujeme, chybu sme opravili. Oprava príde v najbližšej aktualizácii; keď vyjde, dáme vám vedieť.",
     "Thanks, we fixed it. The fix comes with the next update; we'll let you know when it's out."),
    ("Need more details",
     "Ďakujeme za hlásenie. Aby sme to vedeli opraviť, napíšte nám prosím, kedy presne sa to stalo, na akej zastávke alebo linke, a ak môžete, pošlite snímku obrazovky.",
     "Thanks for the report. To fix it, please tell us when exactly it happened, at which stop or on which line, and send a screenshot if you can."),
]


def init_db():
    with db() as conn:
        conn.executescript(SCHEMA)
        # 1.3.0: report kind (tap, arrival, rider phone GPS).
        if "kind" not in {r[1] for r in conn.execute("PRAGMA table_info(community_reports)")}:
            conn.execute("ALTER TABLE community_reports ADD COLUMN kind TEXT NOT NULL DEFAULT 'position'")
        # 1.6.0: feature suggestions next to bug reports.
        if "kind" not in {r[1] for r in conn.execute("PRAGMA table_info(bugs)")}:
            conn.execute("ALTER TABLE bugs ADD COLUMN kind TEXT NOT NULL DEFAULT 'bug'")
        # 1.1.0: per-admin "sign in with Authentik only".
        if "oidc_only" not in {r[1] for r in conn.execute("PRAGMA table_info(users)")}:
            conn.execute("ALTER TABLE users ADD COLUMN oidc_only INTEGER NOT NULL DEFAULT 0")
        # 1.34.0: the reporter's language (emails in Slovak or English), labels, the version a fix ships in.
        bug_cols = {r[1] for r in conn.execute("PRAGMA table_info(bugs)")}
        for col in ("lang", "labels", "fixed_in"):
            if col not in bug_cols:
                conn.execute(f"ALTER TABLE bugs ADD COLUMN {col} TEXT NOT NULL DEFAULT ''")
        if "role" not in {r[1] for r in conn.execute("PRAGMA table_info(users)")}:
            # Everyone so far could do everything. New accounts start with nothing, so a missed INSERT grants no access.
            conn.executescript("""BEGIN;
                ALTER TABLE users ADD COLUMN role TEXT NOT NULL DEFAULT 'custom';
                ALTER TABLE users ADD COLUMN perms TEXT NOT NULL DEFAULT '{}';
                UPDATE users SET role='admin';
                COMMIT;""")
        if not conn.execute("SELECT 1 FROM saved_replies LIMIT 1").fetchone():
            for title, body_sk, body_en in DEFAULT_REPLIES:
                conn.execute("INSERT INTO saved_replies(title, body_sk, body_en, updated_at) VALUES (?,?,?,?)",
                             (title, body_sk, body_en, now()))
        if not conn.execute("SELECT 1 FROM users LIMIT 1").fetchone():
            username = ENV("HUB_BOOTSTRAP_USER", "karafamichal")
            password = ENV("HUB_BOOTSTRAP_PASSWORD", "")
            if not password:
                password = secrets.token_urlsafe(9)
                print(f"[emhub] created admin '{username}' with password: {password}", flush=True)
            conn.execute(
                "INSERT INTO users(username, password_hash, email, created_at, role) VALUES (?,?,?,?,'admin')",
                (username, hash_password(password), ENV("HUB_ADMIN_EMAIL", ""), now()),
            )


def load_map_edits():
    """The dashboard map's edits into the timetable (applied on every rebuild, so a GTFS update keeps them)."""
    # Read and put in place as one step (1.48.0): of two reloads, the later one always has the newer tables.
    with _map_lock, db() as conn:
        timetable.edits["stops"] = {r["station_id"]: {"name": r["name"], "lat": r["lat"], "lon": r["lon"],
                                                      "origLat": r["orig_lat"] if r["orig_lat"] is not None else r["lat"],
                                                      "origLon": r["orig_lon"] if r["orig_lon"] is not None else r["lon"]}
                                    for r in conn.execute("SELECT * FROM map_stops")}
        timetable.edits["segments"] = timetable.TraceMap({r["segment"]: json.loads(r["points"]) for r in conn.execute("SELECT segment, points FROM map_segments")})
        timetable.edits["stations"] = {r["station_id"]: dict(json.loads(r["data"]), name=r["name"]) for r in conn.execute("SELECT * FROM map_stations")}
        timetable.edits["children"] = {r["child_id"]: dict(json.loads(r["data"]), name=r["name"], parent=r["parent_id"])
                                       for r in conn.execute("SELECT * FROM map_children")}
        timetable.edits["routes"] = {r["route_key"]: json.loads(r["stations"]) for r in conn.execute("SELECT * FROM map_routes")}
        timetable.edits["ways"] = {r["way_key"]: json.loads(r["data"]) for r in conn.execute("SELECT * FROM map_ways")}
        timetable.edits["vias"] = {r["segment"]: json.loads(r["points"]) for r in conn.execute("SELECT * FROM map_vias")}
        approved = [(r["id"], r["kind"], json.loads(r["data"])) for r in conn.execute(
            "SELECT id, kind, data FROM submissions WHERE status='approved' AND kind IN ('stop', 'trip') ORDER BY id")]
        timetable.edits["extra_stations"] = [dict(d, id=f"submitted-{i}") for i, kind, d in approved if kind == "stop"]
        timetable.edits["extra_trips"] = [dict(d, id=i) for i, kind, d in approved if kind == "trip"]
        # Lines added in the dashboard: one trip per departure from the first stop, the others at their minutes after it.
        for r in conn.execute("SELECT id, data FROM admin_lines ORDER BY id"):
            timetable.edits["extra_trips"].extend(line_trips(r["id"], json.loads(r["data"])))
        # Buses that go on as another line, set by admins (passengers stay on; the timetables' own come in the feeds).
        timetable.edits["links"] = [dict(json.loads(r["data"]), id=r["id"]) for r in conn.execute("SELECT id, data FROM trip_links ORDER BY id")]


def link_candidates(t, from_line, to_line):
    """
    Where a from_line bus ends and a to_line bus leaves the same stop (or one 400 m off) up to 30 minutes later: what an
    admin can link, one row per stop and pair of times, with the weekdays both run in the coming weeks.
    """
    want_a, want_b = timetable.line_key(from_line), timetable.line_key(to_line)
    if not want_a or not want_b:
        raise ValueError("Write both lines")
    starts = [b for b, trip in enumerate(t.trips) if timetable.line_key(trip[2]) == want_b]
    today = (datetime.now(timetable.ZONE).date() - t.first_day).days
    links = {(x["fromStop"], x["arrival"], x["toStop"], x["departure"]): x["id"] for x in timetable.edits.get("links", [])}
    rows = {}
    for a, ta in enumerate(t.trips):
        if timetable.line_key(ta[2]) != want_a:
            continue
        for b in starts:
            if not t.goes_on(a, b):
                continue
            tb = t.trips[b]
            key = (t.station_ids[ta[7][-1]], ta[8][-1], t.station_ids[tb[7][0]], tb[9][0])
            row = rows.setdefault(key, {
                "fromLine": ta[2], "fromStop": key[0], "arrival": key[1], "toLine": tb[2], "toStop": key[2], "departure": key[3],
                "stopName": t.names[ta[7][-1]], "toStopName": t.names[tb[7][0]], "comesFrom": t.names[ta[7][0]],
                "goesTo": tb[3] or t.names[tb[7][-1]], "weekdays": set(), "timetable": False, "linkId": links.get(key)})
            both = t.services.get(ta[6], set()) & t.services.get(tb[6], set())
            row["weekdays"] |= {(t.first_day + timedelta(days=n)).weekday() for n in both if n >= today}
            row["timetable"] |= t.block_of.get(a) is not None and t.block_of.get(a) == t.block_of.get(b)
    out = sorted((dict(r, weekdays=sorted(r["weekdays"])) for r in rows.values()), key=lambda r: (r["arrival"], r["departure"]))
    return [r for r in out if r["weekdays"] or r["linkId"]]


def line_trips(line_id, d):
    """An admin line's trips for the timetable: each departure with the stops at their minutes after the first."""
    return [{"id": f"L{line_id}-{k}", "tripId": f"line-{line_id}-{k}", "line": d["line"], "headsign": d.get("headsign", ""),
             "operator": d.get("operator", ""), "weekdays": d["weekdays"], "validFrom": d.get("validFrom"), "validTo": d.get("validTo"),
             "stops": [[sid, start + minutes * 60] for sid, minutes in d["stops"]]}
            for k, start in enumerate(d["departures"])]


def clean_admin_line(data, t):
    """
    A line as the dashboard sends it, checked: line, headsign, operator, weekdays (0 = Monday), stops [[station id,
    minutes after the first stop]] in order, departures ["HH:MM", ...] from the first stop. Raises ValueError.
    """
    line = one_line(data.get("line"), 12)
    if not line:
        raise ValueError("The line needs a number or name")
    try:
        weekdays = sorted({int(x) for x in data.get("weekdays") or [] if 0 <= int(x) <= 6})
        stops = [[str(sid), int(minutes)] for sid, minutes in data.get("stops") or []]
        departures = []
        for hhmm in data.get("departures") or []:
            h, m = (int(x) for x in str(hhmm).strip().split(":"))
            if not (0 <= h < 30 and 0 <= m < 60):
                raise ValueError
            departures.append(h * 3600 + m * 60)
    except (TypeError, ValueError):
        raise ValueError("Times are HH:MM and minutes are whole numbers") from None
    if not weekdays:
        raise ValueError("Pick at least one day")
    if not 2 <= len(stops) <= 80:
        raise ValueError("A line has 2 to 80 stops")
    if t is None or any(sid not in t.by_id for sid, _ in stops):
        raise ValueError("Each stop must be one of the timetable's stops")
    if stops[0][1] != 0 or any(b[1] < a[1] for a, b in zip(stops, stops[1:])) or stops[-1][1] > 24 * 60:
        raise ValueError("Minutes start at 0 and never go back")
    if not 1 <= len(departures) <= 300:
        raise ValueError("Add 1 to 300 departures")
    valid = [str(data.get(k) or "") for k in ("validFrom", "validTo")]
    if any(v and not re.fullmatch(r"\d{4}-\d{2}-\d{2}", v) for v in valid) or (all(valid) and valid[0] > valid[1]):
        raise ValueError("Valid from and to are dates, the first not after the second")
    return {"line": line, "headsign": one_line(data.get("headsign"), 80) or t.names[t.by_id[stops[-1][0]]],
            "operator": one_line(data.get("operator"), 80), "weekdays": weekdays, "stops": stops,
            "departures": sorted(set(departures)), "validFrom": valid[0] or None, "validTo": valid[1] or None}


# ------------------------------------------------------------------ map: history with undo, to-do list, bulk snapping

MAP_TABLES = {"map_stops": "station_id", "map_stations": "station_id", "map_children": "child_id", "map_segments": "segment",
              "map_vias": "segment", "map_routes": "route_key", "map_ways": "way_key"}


def history_targets(route, data):
    """The rows a map edit changes, as (table, key column, key): their before and after go into the history."""
    seg = f"{data.get('from')}>{data.get('to')}"
    if route in ("stop", "stop/reset"):
        return [("map_stops", "station_id", str(data.get("id")))]
    if route == "station":
        return [("map_stations", "station_id", str(data.get("id")))]
    if route in ("child", "child/remove"):
        return [("map_children", "child_id", str(data.get("child")))]
    if route in ("segment", "segment/reset") or (route == "snap" and data.get("from")):
        return [("map_segments", "segment", seg)]
    if route == "via":
        return [("map_vias", "segment", seg)]
    if route == "route" and timetable.current is not None:
        key = timetable.current.route_key(str(data.get("trip") or ""))
        return [("map_routes", "route_key", key)] if key else []
    if route == "way" and timetable.current is not None:
        key = way_edit_key(timetable.current, data)
        return [("map_ways", "way_key", key)] if key else []
    return []


def way_edit_key(t, data):
    """The row a bus edit is about: this way of the line, or (scope "line") every way of the line. None: not editable."""
    trip_id = str(data.get("trip") or "")
    own = t.own_trip(trip_id) if re.fullmatch(r"[^:]+:.+:\d{8}", trip_id) else None
    if not own:
        return None
    return timetable.line_edit_key(own) if data.get("scope") == "line" else t.route_key(trip_id)


# Two people saving on the map at once (1.48.0). One lock: a save's write and the reload of the edits after it are one
# step, so a reload that read the tables before another save can't put its older copy back over that save.
_map_lock = threading.RLock()
_map_seen = {}   # tab -> {"station": when it last loaded a stop, "trip": when a trip} (time.monotonic())
_map_saved = {}  # (table, key column, key) -> (when, tab, who) of the last change
MAP_KIND = {"map_stops": "station", "map_stations": "station", "map_children": "station",
            "map_segments": "trip", "map_vias": "trip", "map_routes": "trip", "map_ways": "trip"}


def map_loaded(tab, kind):
    """This tab now shows a stop or a trip as it is."""
    if not tab:
        return
    if len(_map_seen) > 500:  # ponytail: tabs are never removed one by one; a full table starts again
        _map_seen.clear()
    _map_seen.setdefault(tab, {})[kind] = time.monotonic()


def map_conflict(tab, targets):
    """Who changed one of these rows since this tab last loaded it (None: nobody, save it)."""
    seen = _map_seen.get(tab, {})
    for target in targets:
        saved = _map_saved.get(tuple(target))
        if saved and saved[1] != tab and saved[0] > seen.get(MAP_KIND[target[0]], float("inf")):
            return saved[2]
    return None


def set_trace(key, points):
    """One part's trace into the edits in use (None removes it), without reading all the tables again."""
    with _map_lock:
        traces = timetable.TraceMap(timetable.edits.get("segments", {}))  # a copy: readers keep the one they hold
        if points is None:
            traces.pop(key, None)
        else:
            traces[key] = points
        timetable.edits["segments"] = traces


def map_row(table, key_col, key):
    with db() as conn:
        row = conn.execute(f"SELECT * FROM {table} WHERE {key_col}=?", (key,)).fetchone()
    return dict(row) if row else None


def undo_map_change(entry):
    """Puts a map row back as it was before [entry] (removes it when it didn't exist)."""
    table, key_col = entry["tbl"], entry["key_col"]
    if MAP_TABLES.get(table) != key_col:
        raise ValueError("Not a map table")
    before = json.loads(entry["before"]) if entry["before"] else None
    with db() as conn:
        conn.execute(f"DELETE FROM {table} WHERE {key_col}=?", (entry["key"],))
        if before:
            cols = [c for c in before if re.fullmatch(r"[a-z_]+", c)]
            conn.execute(f"INSERT INTO {table}({','.join(cols)}) VALUES ({','.join('?' * len(cols))})", [before[c] for c in cols])
        conn.execute("UPDATE map_history SET undone_at=? WHERE id=?", (now(), entry["id"]))


_todo = {}


def map_todo(t):
    """
    What's still wrong on the map, most used first: stops without a place, parts still drawn straight, and traces far
    longer than the way between their stops (loops, wrong roads). Cached for 10 minutes per timetable build.
    """
    key = int(t.built)
    if key in _todo and time.time() - _todo[key][0] < 600:
        return _todo[key][1]
    traced = timetable.edits.get("segments", {})
    today = (datetime.now(timetable.ZONE).date() - t.first_day).days
    uses, first_trip, unplaced = {}, {}, {}
    for i, trip in enumerate(t.trips):
        st = trip[7]
        for k, a in enumerate(st):
            if t.lat[a] is None:
                unplaced[a] = unplaced.get(a, 0) + 1
                first_trip.setdefault(("stop", a), i)
        for a, b in zip(st, st[1:]):
            if t.lat[a] is None or t.lat[b] is None:
                continue
            pair = (a, b)
            uses[pair] = uses.get(pair, 0) + 1
            first_trip.setdefault(pair, i)

    def trip_ref(i):
        trip = t.trips[i]
        days = t.services.get(trip[6], ())
        day = t.first_day + timedelta(days=min((d for d in days if d >= today), default=max(days, default=today)))
        return {"tripId": f"{trip[0]}:{trip[1]}:{day:%Y%m%d}", "line": trip[2], "operator": trip[4]}

    straight = sorted(((n, pair) for pair, n in uses.items() if f"{t.station_ids[pair[0]]}>{t.station_ids[pair[1]]}" not in traced), reverse=True)[:150]
    detours = []
    for seg, points in traced.items():
        if len(points) < 2 or ">" not in seg:
            continue
        a, b = (t.by_id.get(x) for x in seg.split(">", 1))
        if a is None or b is None or t.lat[a] is None or t.lat[b] is None:
            continue
        direct = timetable.meters(t.lat[a], t.lon[a], t.lat[b], t.lon[b])
        length = sum(timetable.meters(p[0], p[1], q[0], q[1]) for p, q in zip(points, points[1:]))
        if length > 3 * direct + 400:
            detours.append((round(length / max(direct, 1), 1), a, b, uses.get((a, b), 0), int(length)))
    detours.sort(key=lambda x: -x[3])
    result = {
        "unplaced": [dict(id=t.station_ids[s], name=t.names[s], uses=n, **trip_ref(first_trip[("stop", s)]))
                     for s, n in sorted(unplaced.items(), key=lambda kv: -kv[1])[:100]],
        "straight": [dict(**{"from": t.station_ids[a], "to": t.station_ids[b]}, fromName=t.names[a], toName=t.names[b], uses=n,
                          **trip_ref(first_trip[(a, b)])) for n, (a, b) in straight],
        "detours": [dict(**{"from": t.station_ids[a], "to": t.station_ids[b]}, fromName=t.names[a], toName=t.names[b], uses=n,
                         times=ratio, meters=length, **(trip_ref(first_trip[(a, b)]) if (a, b) in first_trip else {}))
                    for ratio, a, b, n, length in detours[:100]],
        "counts": {"unplaced": len(unplaced), "straight": sum(1 for pair in uses if f"{t.station_ids[pair[0]]}>{t.station_ids[pair[1]]}" not in traced),
                   "detours": len(detours)},
    }
    _todo.clear()
    _todo[key] = (time.time(), result)
    return result


bulk = {"running": False}


def bulk_parts(t, operator, again=False):
    """
    {(a, b): how many of the operator's trips run it} for its parts still drawn straight; again: for the parts the
    router snapped before instead (a whole operator snapped once more; parts drawn by hand are never among them).
    """
    traced = timetable.edits.get("segments", {})
    if again:
        with db() as conn:
            routed = {r[0] for r in conn.execute("SELECT segment FROM map_segments WHERE source='osrm'")}
    uses = {}
    for trip in t.trips:
        if trip[4] != operator:
            continue
        for a, b in zip(trip[7], trip[7][1:]):
            key = f"{t.station_ids[a]}>{t.station_ids[b]}"
            if t.lat[a] is not None and t.lat[b] is not None and (key in routed if again else key not in traced):
                uses[(a, b)] = uses.get((a, b), 0) + 1
    return uses


def bulk_snap(operator, username, limit=None, again=False):
    """
    Snaps an operator's parts still drawn straight (again: the ones the router snapped before), most used first, one
    a second (the public routers ask for that), at most [limit] a run. Progress and the result are in [bulk] for the
    dashboard.
    """
    t = timetable.current
    if t is None or bulk.get("running"):
        return
    uses = bulk_parts(t, operator, again)
    limit = limit or BULK_LIMIT
    todo = [pair for pair, _ in sorted(uses.items(), key=lambda kv: -kv[1])][:limit]
    bulk.clear()
    bulk.update(running=True, operator=operator, by=username, started=now(), total=len(todo), done=0, failed=0, remaining=len(uses), limit=limit)

    def run():
        try:
            for a, b in todo:
                if not bulk.get("running"):
                    break
                key = f"{t.station_ids[a]}>{t.station_ids[b]}"
                try:
                    points = snap_segment([t.lat[a], t.lon[a]], [t.lat[b], t.lon[b]], other_ends=[p[:2] for p in t.free_spots(b)],
                                          via=timetable.edits.get("vias", {}).get(key, ()))
                except Exception:  # noqa: BLE001 - one bad part doesn't stop the run
                    points = None
                if points:
                    with _map_lock:
                        with db() as conn:
                            # a part snapped again replaces the router's own trace only
                            saved = conn.execute("""INSERT INTO map_segments(segment, points, source, updated_by, updated_at) VALUES (?,?,?,?,?)
                                                    ON CONFLICT(segment) DO """ + ("""UPDATE SET points=excluded.points,
                                                    updated_by=excluded.updated_by, updated_at=excluded.updated_at
                                                    WHERE map_segments.source='osrm'""" if again else "NOTHING"),
                                                 (key, json.dumps(points), "osrm", f"{username} (bulk)", now())).rowcount
                        if saved:  # a part someone traced meanwhile stays theirs
                            set_trace(key, points)
                    bulk["done"] += 1
                else:
                    bulk["failed"] += 1
                time.sleep(ROUTER_PAUSE)
        finally:
            bulk.update(running=False, finished=now(), remaining=max(0, bulk["remaining"] - bulk["done"]))
    threading.Thread(target=run, daemon=True).start()


# ------------------------------------------------------------------ timetable builds: feed health and what changed

def build_summary(t):
    """What a build has, to compare with the next: each operator's line with its trips, and every stop."""
    lines = {}
    for trip in t.trips:
        key = f"{trip[4]}|{trip[2]}"
        lines[key] = lines.get(key, 0) + 1
    return {"lines": lines, "stops": {t.station_ids[s]: t.names[s] for s in range(len(t.names))}}


def build_changes(old, new):
    """Lines and stops that came or went, and lines with far fewer or more trips (30 % and at least 5)."""
    ol, nl = old["lines"], new["lines"]
    changed = [{"line": k, "before": ol[k], "after": nl[k]} for k in ol.keys() & nl.keys()
               if abs(nl[k] - ol[k]) >= max(5, 0.3 * ol[k])]
    return {
        "newLines": sorted(nl.keys() - ol.keys()), "goneLines": sorted(ol.keys() - nl.keys()),
        "changedLines": sorted(changed, key=lambda x: -abs(x["after"] - x["before"]))[:200],
        "newStops": sorted(new["stops"][s] for s in new["stops"].keys() - old["stops"].keys())[:500],
        "goneStops": sorted(old["stops"][s] for s in old["stops"].keys() - new["stops"].keys())[:500],
    }


def record_build(t):
    """After each timetable build: each feed's trips today, what changed since the last build, an email when a feed broke."""
    if os.environ.get("HUB_RUST_TIMETABLE"):
        return  # 2.8.0: the Rust server records its builds
    day = datetime.now(timetable.ZONE).date().isoformat()
    alerts = []
    with db() as conn:
        for feed, trips in t.feeds.items():
            result = (timetable.downloads.get(feed) or {}).get("result", "")
            # Today's city buses not read (sadzv empty, 24 Nov): earlier days stand in, so the count alone never shows it.
            failed = trips == "failed" or result.startswith("not read")
            prev = conn.execute("SELECT trips FROM feed_history WHERE feed=? AND day<? AND trips IS NOT NULL ORDER BY day DESC LIMIT 1",
                                (feed, day)).fetchone()
            dropped = not failed and prev and prev["trips"] >= 20 and trips < 0.7 * prev["trips"]
            row = conn.execute("SELECT alerted FROM feed_history WHERE day=? AND feed=?", (day, feed)).fetchone()
            conn.execute("""INSERT INTO feed_history(day, feed, trips, result) VALUES (?,?,?,?)
                            ON CONFLICT(day, feed) DO UPDATE SET trips=excluded.trips, result=excluded.result""",
                         (day, feed, None if failed else trips, result[:200]))
            if (failed or dropped) and not (row and row["alerted"]):
                alerts.append(f"{feed}: " + (f"could not be read ({result})" if result.startswith("not read") else "could not be read" if failed
                                             else f"{trips} trips, was {prev['trips']}"))
                conn.execute("UPDATE feed_history SET alerted=1 WHERE day=? AND feed=?", (day, feed))
        summary = build_summary(t)
        last = conn.execute("SELECT data FROM build_snapshots ORDER BY built DESC LIMIT 1").fetchone()
        changes = build_changes(json.loads(last["data"]), summary) if last else {}
        conn.execute("INSERT OR REPLACE INTO build_snapshots(built, data, changes) VALUES (?,?,?)",
                     (int(t.built), json.dumps(summary), json.dumps(changes)))
        conn.execute("DELETE FROM build_snapshots WHERE built NOT IN (SELECT built FROM build_snapshots ORDER BY built DESC LIMIT 15)")
        conn.execute("DELETE FROM feed_history WHERE day < ?", ((datetime.now(timetable.ZONE).date() - timedelta(days=90)).isoformat(),))
        conn.execute("DELETE FROM search_stats WHERE day < ?", ((datetime.now(timetable.ZONE).date() - timedelta(days=SEARCH_STATS_DAYS)).isoformat(),))
    if alerts:
        to = staff_mail("timetable")
        body = "<p>A timetable feed looks broken after today's update:</p><ul>" + "".join(f"<li>{html.escape(a)}</li>" for a in alerts) + \
               f"</ul><p><a href=\"{PUBLIC_URL}/dashboard#timetable\">Open the timetable in emHUB</a></p>"
        queue_mail(to, "emHUB: a timetable feed looks broken", body)


timetable.on_loaded.append(record_build)


# ------------------------------------------------------------------ service notices and riders' statistics

def clean_notice(data):
    """A notice as the dashboard sends it, checked: Slovak and/or English text, optional lines, stops and time window."""
    out = {"level": data.get("level") if data.get("level") in ("info", "warning") else "info"}
    for k in ("title_sk", "title_en"):
        out[k] = one_line(data.get(k), 120)
    for k in ("body_sk", "body_en"):
        out[k] = clean(data.get(k), 2000)
    if not (out["title_sk"] or out["title_en"]):
        raise ValueError("A notice needs a title in Slovak or English")
    out["lines"] = ",".join(dict.fromkeys(x.strip() for x in re.split(r"[,\s]+", str(data.get("lines") or "")) if x.strip()))[:300]
    out["stops"] = clean(str(data.get("stops") or ""), 1000)
    for k in ("starts_at", "ends_at"):
        v = data.get(k)
        out[k] = int(v) if isinstance(v, (int, float)) and v > 0 else None
    if out["starts_at"] and out["ends_at"] and out["ends_at"] <= out["starts_at"]:
        raise ValueError("A notice has to end after it starts")
    return out


def active_notices(conn, at=None):
    """Notices showing now: started (or no start) and not ended (or no end)."""
    at = at or now()
    rows = conn.execute("""SELECT id, level, title_sk, title_en, body_sk, body_en, lines, stops, starts_at, ends_at, updated_at FROM notices
                           WHERE (starts_at IS NULL OR starts_at<=?) AND (ends_at IS NULL OR ends_at>?) ORDER BY level='warning' DESC, id DESC""",
                        (at, at)).fetchall()
    return [dict(r, lines=[x for x in r["lines"].split(",") if x], stops=[x.strip() for x in r["stops"].split(";") if x.strip()]) for r in rows]


def rider_stats(conn, days=30):
    """
    Per line, from riders' reports of the last [days]: trips reported, the usual delay (each trip's last report), how many
    were 3+ minutes late, by hour of the planned departure; and how full riders said the buses were.
    """
    since = now() - days * 86400
    last = conn.execute("""SELECT line, trip_key, delay_s, scheduled_ms FROM community_reports c
                           WHERE created_at>=? AND id=(SELECT MAX(id) FROM community_reports WHERE trip_key=c.trip_key)""", (since,)).fetchall()
    lines = {}
    for r in last:
        x = lines.setdefault(r["line"] or "?", {"line": r["line"] or "?", "trips": 0, "late": 0, "sum": 0, "hours": [[0, 0] for _ in range(24)]})
        x["trips"] += 1
        x["sum"] += r["delay_s"]
        x["late"] += r["delay_s"] >= 180
        if r["scheduled_ms"]:
            h = datetime.fromtimestamp(r["scheduled_ms"] / 1000, timetable.ZONE).hour
            x["hours"][h][0] += 1
            x["hours"][h][1] += r["delay_s"]
    delays = sorted(({"line": x["line"], "trips": x["trips"], "avgDelay": round(x["sum"] / x["trips"]), "lateShare": round(x["late"] / x["trips"], 2),
                      "byHour": [round(s_ / n) if n else None for n, s_ in x["hours"]]} for x in lines.values()),
                    key=lambda x: (-x["avgDelay"], -x["trips"]))
    crowd = {}
    for r in conn.execute("SELECT trip_key, level FROM crowd_reports WHERE created_at>=?", (since,)):
        line = r["trip_key"].split("|")[0] if not r["trip_key"].startswith("sadzv|") else r["trip_key"].split("|")[4] if r["trip_key"].count("|") >= 4 else "?"
        c = crowd.setdefault(line, [0, 0, 0])
        c[r["level"] - 1] += 1
    return {"days": days, "delays": delays[:200],
            "crowd": sorted(({"line": k, "seats": v[0], "standing": v[1], "full": v[2]} for k, v in crowd.items()), key=lambda x: -(x["full"] * 2 + x["standing"]))[:100]}


def audit(username, action):
    """One line in the admin activity log; the oldest go after 20 000."""
    with db() as conn:
        conn.execute("INSERT INTO audit_log(created_at, username, action) VALUES (?,?,?)", (now(), username, action[:200]))
        conn.execute("DELETE FROM audit_log WHERE id <= (SELECT MAX(id) FROM audit_log) - 20000")


class Etas:
    """Live arrival times shared as a link (2.17.0). In memory: they matter for a few hours only."""
    KEEP_S = 6 * 3600
    MAX = 20_000  # a flood can't fill the memory: past this, new links are refused until old ones expire

    def __init__(self):
        self.items, self.lock = {}, threading.Lock()

    def create(self, label, stop):
        with self.lock:
            t = now()
            for key in [k for k, v in self.items.items() if t - v["created"] > self.KEEP_S]:
                del self.items[key]
            if len(self.items) >= self.MAX:
                return None
            item = dict(id=secrets.token_urlsafe(9), token=secrets.token_urlsafe(24), label=label, stop=stop, created=t,
                        updated=0, arrivalMs=0, delaySeconds=0, line="", ended=False)
            self.items[item["id"]] = item
            return item

    def owned(self, item_id, token):
        with self.lock:
            item = self.items.get(item_id)
            return item if item and hmac.compare_digest(item["token"], str(token or "")) else None

    def get(self, item_id):
        with self.lock:
            item = self.items.get(item_id)
            return dict(item) if item and now() - item["created"] <= self.KEEP_S else None

    def end(self, item_id):
        with self.lock:
            if item_id in self.items:
                self.items[item_id]["ended"] = True


etas = Etas()


def eta_page(item):
    """The shared arrival as a small page that refreshes itself: no app, no account."""
    head = ('<!doctype html><html lang="sk"><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1">'
            '<meta name="robots" content="noindex"><title>Plan&amp;Ride · arrival</title>'
            '<style>:root{color-scheme:light dark;--bg:#F4F6FA;--card:#fff;--text:#0E1726;--muted:#5B6678;--accent:#1D4FB8}'
            '@media (prefers-color-scheme:dark){:root{--bg:#0B0F14;--card:#141B24;--text:#E8EDF5;--muted:#93A0B4;--accent:#8AB4FF}}'
            'body{margin:0;min-height:100vh;display:grid;place-items:center;background:var(--bg);color:var(--text);'
            'font:16px/1.4 system-ui,-apple-system,"Segoe UI",sans-serif}main{background:var(--card);border-radius:24px;'
            'padding:28px 26px;margin:16px;max-width:380px;width:calc(100% - 32px);box-shadow:0 10px 40px rgba(0,0,0,.12)}'
            '.k{color:var(--muted);font-size:14px;margin:0}.t{font-size:56px;font-weight:800;letter-spacing:-.02em;margin:6px 0;'
            'color:var(--accent)}.s{margin:4px 0 0}.f{color:var(--muted);font-size:12px;margin-top:18px}</style>')
    if not item:
        return head + "<main><p class=t style='font-size:28px'>Not shared any more</p><p class=s>This arrival link has ended.</p></main>"
    if item["ended"]:
        return head + f"<main><p class=k>{html.escape(item['label'])}</p><p class=t style='font-size:30px'>Arrived</p></main>"
    if not item["arrivalMs"]:
        return head + (f"<meta http-equiv=refresh content=20><main><p class=k>{html.escape(item['label'])} is on the way to "
                       f"{html.escape(item['stop'])}</p><p class=t style='font-size:28px'>Waiting for the bus…</p></main>")
    at = datetime.fromtimestamp(item["arrivalMs"] / 1000, LOCAL_ZONE)
    minutes = max(0, round((item["arrivalMs"] / 1000 - time.time()) / 60))
    late = item["delaySeconds"] // 60
    status = f"{late} min late" if late >= 2 else "on time" if late > -2 else f"{-late} min early"
    return head + (f"<meta http-equiv=refresh content=20><main><p class=k>{html.escape(item['label'])} arrives at "
                   f"{html.escape(item['stop'])}</p><p class=t>{at:%H:%M}</p><p class=s>in {minutes} min · line "
                   f"{html.escape(item['line'])} · {status}</p><p class=f>Updated {max(0, (now() - item['updated']) // 60)} min ago"
                   f" · Plan&amp;Ride</p></main>")


_weather = {}


def weather_at(lat, lon):
    """2.17.0: rain in the next 3 hours around a town (Open-Meteo, asked by emHUB, cached 30 min per ~10 km)."""
    key = (round(lat, 1), round(lon, 1))
    hit = _weather.get(key)
    if hit and hit[0] > time.time():
        return hit[1]
    try:
        data = http_json(f"https://api.open-meteo.com/v1/forecast?latitude={key[0]}&longitude={key[1]}"
                         "&hourly=precipitation,precipitation_probability&forecast_hours=3&timezone=Europe%2FBratislava")
    except ProviderError:
        return None
    hourly = data.get("hourly") or {}
    rain = round(sum(x or 0 for x in hourly.get("precipitation") or []), 1)
    chance = max([x or 0 for x in hourly.get("precipitation_probability") or []] or [0])
    result = {"rainMm": rain, "chance": chance, "rainy": rain >= 0.5 or chance >= 70}
    if len(_weather) > 2000:
        _weather.clear()
    _weather[key] = (time.time() + 1800, result)
    return result


# 2.17.0: offline timetables by region (Slovakia's regions, roughly; a stop near a border is in both).
OFFLINE_REGIONS = {
    "ba": ("Bratislavský kraj", (47.95, 16.83, 48.40, 17.40)),
    "tt": ("Trnavský kraj", (47.75, 17.10, 48.80, 17.95)),
    "tn": ("Trenčiansky kraj", (48.45, 17.55, 49.30, 18.75)),
    "nr": ("Nitriansky kraj", (47.73, 17.75, 48.60, 18.95)),
    "za": ("Žilinský kraj", (48.85, 18.25, 49.62, 19.95)),
    "bb": ("Banskobystrický kraj", (47.95, 18.70, 49.00, 20.35)),
    "po": ("Prešovský kraj", (48.75, 20.15, 49.62, 22.57)),
    "ke": ("Košický kraj", (48.35, 20.10, 49.05, 22.25)),
}
OFFLINE_DAYS = 21
_offline = {}


def offline_region(t, rid, rail=False):
    """
    A region's timetable for the apps to keep (next 21 days): its stations and every trip with two or more stops in it
    (cut to those). Cached per timetable build; the version tells the apps when to download it again.
    """
    key = (rid, int(t.built), rail)   # 2.18.0 asks with rail=1: its trains come too, with "modes" per trip
    if key not in _offline:
        south, west, north, east = OFFLINE_REGIONS[rid][1]
        inside = [s for s in range(len(t.names)) if t.lat[s] is not None and south <= t.lat[s] <= north and west <= t.lon[s] <= east]
        index = {s: i for i, s in enumerate(inside)}
        today = (datetime.now(timetable.ZONE).date() - t.first_day).days
        trips, packed, whole = [], {}, set()
        modes = []
        for i, trip in enumerate(t.trips):
            if not rail and timetable.trip_group(trip) == "rail":
                continue
            kept = [k for k, s in enumerate(trip[7]) if s in index]
            if len(kept) < 2:
                continue
            runs = t.services.get(trip[6], ())
            days = [d for d in range(OFFLINE_DAYS) if today + d in runs]
            if days:
                packed[i] = len(trips)
                if kept[0] == 0 and kept[-1] == len(trip[7]) - 1:
                    whole.add(i)
                trips.append([trip[2], trip[3] or t.names[trip[7][-1]], trip[4], [index[trip[7][k]] for k in kept],
                              [trip[9][k] for k in kept], days])
                modes.append(timetable.trip_group(trip))
        # 2.17.2: [trip, the trip its bus goes on as (riders stay on), days]; both whole in the region (none cut short).
        # Apps before 2.17.2 skip it.
        continues = {}
        for d in range(OFFLINE_DAYS):
            for a, b in t.continuations(today + d).items():
                if a in whole and b in whole:
                    continues.setdefault((packed[a], packed[b]), []).append(d)
        if len(_offline) > 20:
            _offline.clear()
        _offline[key] = {"region": rid, "version": int(t.built), "from": (datetime.now(timetable.ZONE).date()).isoformat(),
                         "stations": [[t.station_ids[s], t.names[s], round(t.lat[s], 5), round(t.lon[s], 5)] for s in inside],
                         "trips": trips, "continues": [[a, b, days] for (a, b), days in continues.items()],
                         **({"modes": modes} if rail else {})}
    return _offline[key]


_rebuilding = threading.Lock()


def rebuild_timetable():
    """The timetable built again from the files already here (no download), in the background, one at a time: an
    approved stop or connection takes effect in about half a minute."""
    def run():
        if not _rebuilding.acquire(blocking=False):
            return
        try:
            timetable.load(GTFS_DIR, gtfs_feeds())
        except Exception:  # noqa: BLE001 - the timetable in use stays
            traceback.print_exc()
        finally:
            _rebuilding.release()
    threading.Thread(target=run, daemon=True).start()


def clean_lines(value):
    """Lines boarding at a place: "34, 60101" or a list -> ["34", "60101"]."""
    items = value if isinstance(value, list) else re.split(r"[,\s]+", str(value or ""))
    return [one_line(x, 12) for x in items if one_line(x, 12)][:200]


def clean_directions(p):
    """
    A place's or sub-station's directions [{"name", "lines", "towards"}]: which lines leave from it, and the towns they
    head for (a bus that ends there or passes it later). One without directions keeps its lines as its only one.
    """
    out = []
    for d in (p.get("directions") or [])[:20]:
        lines = clean_lines(d.get("lines"))
        # Towns or stops it heads for, separated by ";" (a stop's name has commas: "Zvolen, Západ").
        towards = [one_line(x, 60) for x in (d.get("towards") if isinstance(d.get("towards"), list) else str(d.get("towards") or "").split(";"))]
        towards = [x for x in towards if x][:30]
        if lines or towards:
            out.append({"name": one_line(d.get("name"), 60), "lines": lines, "towards": towards})
    return out


def platform_fields(p):
    """Label, platform number, directions, and all their lines (what older apps and the map's tooltips read)."""
    directions = clean_directions(p)
    lines = list(dict.fromkeys(x for d in directions for x in d["lines"])) if directions else clean_lines(p.get("lines"))
    return {"label": one_line(p.get("label"), 60), "platform": one_line(p.get("platform"), 12), "lines": lines, "directions": directions}


def clean_place(p):
    lat, lon = float(p["lat"]), float(p["lon"])
    if not (47 < lat < 51 and 16 < lon < 23.5):
        raise ValueError("A place is outside Slovakia")
    return {"lat": round(lat, 6), "lon": round(lon, 6), **platform_fields(p)}


def clean_zone(z):
    """None, a circle {"type": "circle", "lat", "lon", "radius" (m)} or a drawn shape {"type": "polygon", "points"}."""
    if not z:
        return None
    if z.get("type") == "circle":
        center = clean_place(z)
        return {"type": "circle", "lat": center["lat"], "lon": center["lon"], "radius": max(10, min(3000, int(z.get("radius") or 100)))}
    points = [[clean_place({"lat": p[0], "lon": p[1]})[k] for k in ("lat", "lon")] for p in (z.get("points") or [])][:300]
    if len(points) < 3:
        raise ValueError("A zone needs at least 3 points")
    return {"type": "polygon", "points": points}


OSRM_URL = ENV("HUB_OSRM_URL", "https://router.project-osrm.org")
# Valhalla's bus profile knows bus-only roads and lanes (a bus station's own exit), which OSRM's car profile doesn't:
# it goes round the block instead. "off" leaves only OSRM.
VALHALLA_URL = ENV("HUB_VALHALLA_URL", "https://valhalla1.openstreetmap.de")
# Our own Valhalla (on the LAN) has no limit: no pause between requests. The public servers ask for one a second.
OWN_ROUTER = urllib.parse.urlsplit(VALHALLA_URL).hostname not in (None, "valhalla1.openstreetmap.de") and VALHALLA_URL != "off"
ROUTER_PAUSE = 0.0 if OWN_ROUTER else 1.0
BULK_LIMIT = 20_000 if OWN_ROUTER else 600  # parts per bulk snapping run: with our own router, an operator's whole network


_drives = {}  # (from, to) -> (valid until, seconds)


def drive_seconds(a, b):
    """Seconds by car from a to b along the roads (OSRM), or None; the same pair is asked once in 10 min."""
    hit = _drives.get((a, b))
    if hit and hit[0] > time.time():
        return hit[1]
    try:
        route = (http_json(f"{OSRM_URL}/route/v1/driving/{a[1]},{a[0]};{b[1]},{b[0]}?overview=false").get("routes") or [None])[0]
    except ProviderError:
        return None
    seconds = round(route["duration"]) if route else None
    if len(_drives) > 5000:
        _drives.clear()
    _drives[(a, b)] = (time.time() + 600, seconds)
    return seconds


def polyline6(text):
    """Valhalla's encoded shape: [[lat, lon]]."""
    out, index, lat, lon = [], 0, 0, 0
    while index < len(text):
        for which in (0, 1):
            shift = result = 0
            while True:
                c = ord(text[index]) - 63
                index += 1
                result |= (c & 0x1f) << shift
                shift += 5
                if c < 0x20:
                    break
            delta = ~(result >> 1) if result & 1 else result >> 1
            if which == 0:
                lat += delta
            else:
                lon += delta
        out.append([round(lat / 1e6, 6), round(lon / 1e6, 6)])
    return out


def valhalla_route(a, b, curb=True, via=()):
    """Like osrm_route, by bus. With `curb`, the bus leaves and arrives on the stop's side of the road; it passes `via`
    (checkpoints set in the map editor) in order."""
    side = {"preferred_side": "same"} if curb else {}
    body = {"locations": [{"lat": a[0], "lon": a[1], "type": "break", **side},
                          *({"lat": p[0], "lon": p[1], "type": "through"} for p in via),
                          {"lat": b[0], "lon": b[1], "type": "break", **side}],
            "costing": "bus", "directions_type": "none"}
    trip = http_json(VALHALLA_URL.rstrip("/") + "/route", json.dumps(body).encode(), {"Content-Type": "application/json"}).get("trip") or {}
    legs = trip.get("legs") or []
    if not legs:
        return None
    return polyline6(legs[0]["shape"])[1:-1], float((legs[0].get("summary") or {}).get("length") or 0) * 1000


def road(a, b, curb=True, via=()):
    """The way by bus from Valhalla, else by car from OSRM, through `via` in order: (points without the ends, metres)
    or None."""
    if VALHALLA_URL != "off":
        try:
            route = valhalla_route(a, b, curb, via)
            if route:
                return route
        except ProviderError:
            pass  # e.g. too busy: OSRM instead
        if OWN_ROUTER:
            time.sleep(1)  # the snapping loops don't pause for our own router: the public OSRM still wants one a second
    return osrm_route(a, b, curb, via)


def osrm_route(a, b, curb=True, via=()):
    """
    The road from a to b ([lat, lon] each) from OSRM: (points without the ends, metres), or None. With `curb`, the bus
    leaves and arrives on the kerb side of the road (the stop's side), so on a dual carriageway it starts on the right one.
    It passes `via` in order.
    """
    points = [a, *via, b]
    url = f"{OSRM_URL}/route/v1/driving/{';'.join(f'{p[1]},{p[0]}' for p in points)}?overview=full&geometries=geojson"
    sides = ";".join(["curb", *["unrestricted"] * len(via), "curb"])
    route = (http_json(url + (f"&approaches={sides}" if curb else "")).get("routes") or [None])[0]
    if not route:
        return None
    coords = [[round(lat, 6), round(lon, 6)] for lon, lat in route["geometry"]["coordinates"]]
    return coords[1:-1], float(route.get("distance") or 0)


def u_turns(points, window=20.0):
    """How often a way turns back on itself (more than 120 degrees within about 20 m each side): a bus between two stops doesn't."""
    run = [0.0]
    for p, q in zip(points, points[1:]):
        run.append(run[-1] + timetable.meters(p[0], p[1], q[0], q[1]))

    def heading(a, b):
        return math.atan2((b[1] - a[1]) * math.cos(math.radians(a[0])), b[0] - a[0])
    count, i = 0, 1
    while i < len(points) - 1:
        a = max((k for k in range(i) if run[i] - run[k] >= window), default=0)
        b = next((k for k in range(i + 1, len(points)) if run[k] - run[i] >= window), len(points) - 1)
        if run[i] - run[a] >= 8 and run[b] - run[i] >= 8:
            turn = abs((heading(points[i], points[b]) - heading(points[a], points[i]) + math.pi) % (2 * math.pi) - math.pi)
            if turn > math.radians(120):
                count, i = count + 1, b
                continue
        i += 1
    return count


def snap_segment(a, b, pause=None, other_ends=(), via=()):
    """
    The road between two stops, from the bus's spot at a to the spot of b it goes to (both included), or None. From the bus's own platform at a: leaving and arriving on
    the kerb side, and the plain way. The kerb rule keeps a bus on its side of a dual carriageway, but where a stop's
    point is on the other side it loops round to reach it (line 1, Partizanska cesta in Banska Bystrica). Each turn back
    counts as 300 m; the kerb way wins a near tie. other_ends: b's other free spots; the one reached most directly wins
    (the trip then stops there: Timetable.traced_spot). `pause`: the routing servers ask for one request a second.
    """
    pause = ROUTER_PAUSE if pause is None else pause
    tried = [(snap_one(a, end, pause, via), end) for end in [tuple(b), *map(tuple, other_ends)]]
    tried = [(way, end) for way, end in tried if way]
    if not tried:
        return None
    way, end = min(tried, key=lambda x: x[0][1] + 300 * u_turns([tuple(a), *x[0][0], x[1]]))
    # The trace starts and ends exactly at the spots it was made for: which of two close places a trip stops at is then
    # known, not guessed from the road's last point (Okresny urad: 25 m apart, the road's end nearer the wrong one).
    return [[a[0], a[1]], *way[0], [end[0], end[1]]]


def through_checkpoints(a, b, via, pause):
    """
    The way through checkpoints set in the editor, stretch by stretch (stop to checkpoint, checkpoint to checkpoint, on
    to the stop), so one turn the map data doesn't allow can't send the whole way round the block. A stretch the router
    can only do the long way (more than twice the distance: line 5 north of the Nove Kaliste roundabout) is drawn
    straight between the checkpoints: they say where the bus goes. (points without the ends, metres).
    """
    chain, points, total = [tuple(a), *via, tuple(b)], [], 0.0
    for i, (p, q) in enumerate(zip(chain, chain[1:])):
        straight = timetable.meters(p[0], p[1], q[0], q[1])
        try:
            leg = road(p, q, curb=False)
        except ProviderError:
            leg = None
        if not leg or leg[1] > straight * 2 + 150:
            leg = ([], straight)
        if i:
            points.append([p[0], p[1]])
        points += leg[0]
        total += leg[1]
        time.sleep(pause)
    return points, total


def snap_one(a, b, pause, via=()):
    """The best way from a to b (through `via`): (points, metres), or None (no way, or a way three times the distance)."""
    if via:
        return through_checkpoints(a, b, [tuple(p) for p in via], pause)
    kerb = road(a, b)
    time.sleep(pause)
    plain = road(a, b, curb=False)
    if not kerb or not plain:
        kerb = plain = kerb or plain
        if not kerb:
            return None

    def cost(route):
        return route[1] + 300 * u_turns([tuple(a), *route[0], tuple(b)])
    best = plain if cost(plain) < cost(kerb) * 0.9 - 50 else kerb
    # A way three times the distance (4.8 km for 0.9 km into Zvolen AS) is the router lost, not the bus: none.
    chain = [tuple(a), *via, tuple(b)]
    if best[1] > sum(timetable.meters(p[0], p[1], q[0], q[1]) for p, q in zip(chain, chain[1:])) * 3 + 1000:
        return None
    return best


# ------------------------------------------------------------------ open day demo phones (the app's demo build)

# One clock for every demo phone: each works out where in the tour it is from the tour's start ("epoch"), so the phones
# nobody is touching show the same thing at the same time. The dashboard's Server tab sets what they show, for all of
# them, a group or one: the tour ("tour"), one step held on screen ("hold", e.g. the Google Play code) or no tour ("off");
# a message, which steps the tour has, a wave across the table, blinking a phone. 1.61.0: groups, the kiosk (the app as
# the device owner: no home, recents or status bar) and the touch lock, a PIN to unlock a phone on the spot, the app
# updated or removed from here, where visitors picked a phone up and which tabs they opened, QR code scans.
DEMO_FILE = Path(DB_PATH).parent / "demo.json"
DEMO_APK = Path(DB_PATH).parent / "demo.apk"
DEMO_MODES = ("tour", "hold", "off")
DEMO_OWN = ("mode", "hold", "message", "kiosk", "locked")   # what a phone or group may have of its own
_demo_devices = {}   # device id -> what it last said (in memory: a restart forgets them until they connect again)
_demo_sockets = {}   # device id -> its open WebSocket (/api/v1/demo/live), so the dashboard's orders arrive at once
_demo_visits = {}    # device id -> when a visitor picked it up (seconds), while they use it
_demo_screens = {}   # device id -> the tab its visitor is on (a new one counts as a tab opened)
_demo_facts = [0, {}]  # (when, facts) for the tour's map and counter slides, a minute old at most
_demo_lock = threading.Lock()
_demo_file_lock = threading.Lock()


def demo_saved():
    try:
        saved = json.loads(DEMO_FILE.read_text(encoding="utf-8"))
    except (OSError, ValueError):
        saved = {}
    saved.setdefault("epoch", 0)
    saved.setdefault("mode", "tour")
    saved.setdefault("hold", "")
    saved.setdefault("idleSeconds", 60)
    saved.setdefault("resetAt", 0)
    saved.setdefault("message", {"text": "", "style": "slide"})
    saved.setdefault("steps", [])    # the tour's steps in order ([] = the app's own)
    saved.setdefault("kiosk", False)  # the app holds the screen (device owner's lock task)
    saved.setdefault("locked", False)  # touches do nothing: the phones show only what the dashboard says
    saved.setdefault("lockAt", 0)    # when kiosk or lock was last turned on: a phone unlocked with the PIN before it locks again
    saved.setdefault("pin", "")      # unlocks a phone on the spot (five taps in the top left corner)
    saved.setdefault("apk", {})      # {"sha256", "size", "version", "at"}: the uploaded demo build
    saved.setdefault("devices", {})  # id -> {"name", "group", "mode", "hold", "message", "kiosk", "locked", "resetAt", "offsetMs", "updateAt", "removeAt"}
    saved.setdefault("visits", {})   # "YYYY-MM-DD" -> {id: [visits, seconds]}
    saved.setdefault("stats", {})    # "YYYY-MM-DD" -> {"steps": {step: n}, "tabs": {tab: n}, "qr": n}
    return saved


def demo_write(change):
    """Read, change and save demo.json in one go (the dashboard and the phones' visit counts both write it)."""
    with _demo_file_lock:
        saved = demo_saved()
        if not saved["pin"]:
            saved["pin"] = f"{secrets.randbelow(10 ** 6):06d}"
        change(saved)
        for key in ("visits", "stats"):
            for old in sorted(saved[key])[:-30]:
                del saved[key][old]
        tmp = DEMO_FILE.with_suffix(".tmp")
        tmp.write_text(json.dumps(saved, ensure_ascii=False), encoding="utf-8")
        tmp.replace(DEMO_FILE)
        return saved


def demo_facts():
    """Numbers for the tour: carriers, stops and today's journey searches (a minute old at most)."""
    if time.time() - _demo_facts[0] > 60:
        t = timetable.current
        with db() as conn:
            row = conn.execute("SELECT SUM(n) n FROM search_stats WHERE kind='route' AND day=?",
                               (datetime.now(timetable.ZONE).date().isoformat(),)).fetchone()
        _demo_facts[:] = [time.time(), {"operators": len({trip[4] for trip in t.trips}) if t else 0,
                                        "stops": len(t.names) if t else 0, "searchesToday": int(row["n"] or 0)}]
    return _demo_facts[1]


def demo_for(saved, device):
    """What one phone does: its own choices where it has them, else everyone's."""
    own = saved["devices"].get(device, {})
    message = own.get("message") if own.get("message", {}).get("text") else saved["message"]
    pick = lambda key: own[key] if key in own else saved[key]  # noqa: E731
    return {"now": int(time.time() * 1000), "epoch": saved["epoch"], "mode": own.get("mode") or saved["mode"],
            "hold": own.get("hold") if own.get("mode") else saved["hold"], "idleSeconds": saved["idleSeconds"],
            "resetAt": max(saved["resetAt"], own.get("resetAt", 0)), "name": own.get("name", ""), "group": own.get("group", ""),
            "message": message.get("text", ""), "messageStyle": message.get("style", "slide"),
            "steps": saved["steps"], "offsetMs": int(own.get("offsetMs", 0)),
            "kiosk": bool(pick("kiosk")), "locked": bool(pick("locked")), "lockAt": max(saved["lockAt"], own.get("lockAt", 0)),
            "pinHash": hashlib.sha256(saved["pin"].encode()).hexdigest() if saved["pin"] else "",
            "apkSha": saved["apk"].get("sha256", ""), "updateAt": own.get("updateAt", 0), "removeAt": own.get("removeAt", 0),
            "facts": demo_facts()}


def demo_record(device, data):
    """What a phone says it shows now; a visitor picking it up or putting it down counts as a visit, a new tab as a tab opened."""
    steps = data.get("steps") if isinstance(data.get("steps"), list) else []
    visitor = bool(data.get("visitor"))
    battery = data.get("battery")
    screen = clean(data.get("screen"), 40)
    with _demo_lock:
        if device not in _demo_devices and len(_demo_devices) >= 50:
            return
        _demo_devices[device] = {"id": device, "model": clean(data.get("model"), 60), "version": clean(data.get("version"), 30),
                                 "touring": bool(data.get("touring")), "visitor": visitor, "step": clean(data.get("step"), 60),
                                 "screen": screen, "seen": now(),
                                 "battery": battery if isinstance(battery, int) and 0 <= battery <= 100 else None,
                                 "charging": bool(data.get("charging")),
                                 "owner": bool(data.get("owner")), "kioskOn": bool(data.get("kioskOn")),
                                 "lockOn": bool(data.get("lockOn")), "unlocked": bool(data.get("unlocked")),
                                 "apkSha": clean(data.get("apkSha"), 64), "updating": clean(data.get("updating"), 80),
                                 "steps": [[clean(x[0], 30), clean(x[1], 60)] for x in steps[:40] if isinstance(x, list) and len(x) == 2]}
        started = _demo_visits.get(device)
        tab = screen if visitor and screen and _demo_screens.get(device) != screen else None
        if visitor:
            _demo_screens[device] = screen
        else:
            _demo_screens.pop(device, None)
        if visitor and started is None:
            _demo_visits[device] = now()
            change = "start"
        elif not visitor and started is not None:
            del _demo_visits[device]
            change = "end"
        else:
            change = None
        if change is None and tab is None:
            return
    day = datetime.now(LOCAL_ZONE).date().isoformat()
    picked_at = clean(data.get("fromStep"), 60)

    def count(saved):
        stats = saved["stats"].setdefault(day, {})
        if change:
            row = saved["visits"].setdefault(day, {}).setdefault(device, [0, 0])
            if change == "start":
                row[0] += 1
                if picked_at:
                    stats.setdefault("steps", {})[picked_at] = stats.get("steps", {}).get(picked_at, 0) + 1
            else:
                row[1] += now() - started
        if tab:
            stats.setdefault("tabs", {})[tab] = stats.get("tabs", {}).get(tab, 0) + 1
    demo_write(count)


def demo_push(devices=None, extra=None):
    """The phones (all, or these) told at once what to show now; [extra] instead for a one-off order (blink)."""
    saved = demo_saved()
    with _demo_lock:
        targets = [(d, ws) for d, ws in _demo_sockets.items() if devices is None or d in devices]
    for d, ws in targets:
        try:
            ws.send_json(extra or dict(demo_for(saved, d), type="control"))
        except OSError:
            pass


def demo_qr_scan():
    """The open day page opened from the phones' QR code."""
    day = datetime.now(LOCAL_ZONE).date().isoformat()
    demo_write(lambda saved: saved["stats"].setdefault(day, {}).update(qr=saved["stats"].get(day, {}).get("qr", 0) + 1))


# ------------------------------------------------------------------ 1.65.0: delays for phones without data, signed

# Phones with data fetch a packet of the live buses around them and broadcast it (Bluetooth LE, Google Nearby); phones
# without data only listen. emHUB signs each packet (ECDSA P-256, SHA-256) and the app checks it with the public key it
# carries, so a phone can't pass on made-up delays. Pure Python: the server has no crypto library, and Android verifies
# P-256 on every version (Ed25519 only from Android 13).
_P256 = (0xffffffff00000001000000000000000000000000ffffffffffffffffffffffff,
         0xffffffff00000000ffffffffffffffffbce6faada7179e84f3b9cac2fc632551,
         (0x6b17d1f2e12c4247f8bce6e563a440f277037d812deb33a0f4a13945d898c296,
          0x4fe342e2fe1a7f9b8ee7eb4a7c0f9e162bce33576b315ececbb6406837bf51f5))
P2P_KEY_PATH = Path(ENV("HUB_P2P_KEY", str(Path(DB_PATH).parent / "p2p-key")))
P2P_BOX = (0.05, 0.07)        # degrees around the phone: ~5.5 km each way
P2P_WIRE_MAX = 500            # bytes: one Bluetooth LE read (an attribute holds 512)
_p2p_cache, _p2p_lock = {}, threading.Lock()


def _ec_add(a, b):
    p = _P256[0]
    if a is None:
        return b
    if b is None:
        return a
    if a[0] == b[0] and (a[1] + b[1]) % p == 0:
        return None
    m = (3 * a[0] * a[0] - 3) * pow(2 * a[1], -1, p) if a == b else (b[1] - a[1]) * pow(b[0] - a[0], -1, p)
    x = (m * m - a[0] - b[0]) % p
    return x, (m * (a[0] - x) - a[1]) % p


def _ec_mul(k, point):
    out = None
    while k:
        if k & 1:
            out = _ec_add(out, point)
        point, k = _ec_add(point, point), k >> 1
    return out


def p2p_key():
    """The signing key (made once, kept beside the database, readable only by emHUB)."""
    if not P2P_KEY_PATH.exists():
        P2P_KEY_PATH.write_text(f"{secrets.randbelow(_P256[1] - 1) + 1:x}\n")
        os.chmod(P2P_KEY_PATH, 0o600)
    return int(P2P_KEY_PATH.read_text().strip(), 16)


def p2p_public_der(d):
    """The public key as X.509 SubjectPublicKeyInfo (what Android's KeyFactory reads), DER."""
    x, y = _ec_mul(d, _P256[2])
    return bytes.fromhex("3059301306072a8648ce3d020106082a8648ce3d030107034200") + b"\x04" + x.to_bytes(32, "big") + y.to_bytes(32, "big")


def _der_int(v):
    b = v.to_bytes(33, "big").lstrip(b"\x00")
    b = b"\x00" + b if b[0] & 0x80 else b
    return b"\x02" + bytes([len(b)]) + b


def p2p_sign(d, message):
    """ECDSA over SHA-256, DER-encoded (Java's SHA256withECDSA)."""
    n = _P256[1]
    z = int.from_bytes(hashlib.sha256(message).digest(), "big")
    while True:
        k = secrets.randbelow(n - 1) + 1
        r = _ec_mul(k, _P256[2])[0] % n
        s = pow(k, -1, n) * (z + r * d) % n
        if r and s:
            break
    body = _der_int(r) + _der_int(s)
    return b"\x30" + bytes([len(body)]) + body


def p2p_signed(d, head, rows):
    """
    One broadcast packet: deflate(JSON {"p": payload, "s": base64 signature}), the payload head + {"r": rows}; rows are
    dropped from the end until it fits one Bluetooth LE read. Returns (wire, rows kept).
    """
    while True:
        payload = json.dumps(dict(head, r=rows), separators=(",", ":"), ensure_ascii=False)
        wire = zlib.compress(json.dumps({"p": payload, "s": base64.b64encode(p2p_sign(d, payload.encode())).decode()},
                                        separators=(",", ":"), ensure_ascii=False).encode(), 9)
        if len(wire) <= P2P_WIRE_MAX or not rows:
            return wire, len(rows)
        rows = rows[:max(0, min(len(rows) - 1, len(rows) * P2P_WIRE_MAX // len(wire)))]


def p2p_wire(vehicles, at, d, lat, lon, crowd_of=lambda keys: 0):
    """
    The buses packet {"v": 1, "k": "b", "at": epoch s, "r": [[hub trip id, sadzv line id, sadzv trip number, delay s,
    how full 0-3]]}: the live buses nearest the phone. Nothing about the phone that asked is in it.
    """
    live = sorted((v for v in vehicles if v.get("delay") is not None),
                  key=lambda v: (v["lat"] - lat) ** 2 + ((v["lon"] - lon) * 0.66) ** 2)
    rows = [[v["tripId"], *(v.get("sadzv") or [0, 0]), int(v["delay"]), crowd_of(v.get("keys") or ())] for v in live]
    return p2p_signed(d, {"v": 1, "k": "b", "at": at}, rows)


def p2p_hash(station_id):
    """
    2.19.0: a stop as a phone without data asks for it over Bluetooth: 24 bits of FNV-1a over emHUB's station id (the
    id the offline timetables carry). Three fit in one Bluetooth advertisement; a rare clash goes to the nearest stop.
    """
    h = 0x811C9DC5
    for b in str(station_id).encode("utf-8"):
        h = ((h ^ b) * 0x01000193) & 0xFFFFFFFF
    return h & 0xFFFFFF


_p2p_hashes = (None, {})  # (timetable, {hash: [station index]})


def p2p_stations(t, h):
    """The stations a question's code stands for, in the timetable [t] (worked out once per timetable)."""
    global _p2p_hashes
    with _p2p_lock:
        if _p2p_hashes[0] is not t:
            table = {}
            for s, sid in enumerate(t.station_ids):
                table.setdefault(p2p_hash(sid), []).append(s)
            _p2p_hashes = (t, table)
        return _p2p_hashes[1].get(h, [])


def p2p_board_wire(station, departures, delays, notices, at, d, station_id="", answer=False):
    """
    The stop packet {"v": 1, "k": "s", "at", "st": stop name, "n": [[notice sk, notice en]], "r": [[line, headsign,
    leaves epoch s, delay s or null, hub trip id, its stop number here]]}: the next departures from the stop nearest the
    phone, with the live delays known, and the notices that concern it (its lines or its stop, or everyone). The trip id
    and stop number let a phone without data follow the bus (its stops from the offline timetables until it has data).
    """
    rows = [[x["line"], x["headsign"][:28], x["at"] // 1000, delays.get(x["tripId"]), x["tripId"], x.get("seq", 0)] for x in departures]
    # "sid": which stop it is, so a phone that asked for it (by its code) knows this is its answer.
    # "q": an answer to a question (the asked stop or a cover stop), never shown as the stop around the phone (EM-0137).
    head = {"v": 1, "k": "s", "at": at, "st": station, "sid": station_id, "n": notices, **({"q": 1} if answer else {})}
    return p2p_signed(d, head, rows)


def p2p_notices(conn, station, lines):
    """Up to two short notices for a stop: those naming one of its lines or the stop itself, and those for everyone."""
    out = []
    for n in active_notices(conn):
        for_here = (not n["lines"] and not n["stops"]) or set(n["lines"]) & lines or any(x.lower() in station.lower() for x in n["stops"])
        if for_here:
            out.append([(n["title_sk"] or "")[:90], (n["title_en"] or n["title_sk"] or "")[:90]])
    return out[:2]


def p2p_board_for(t, s, delays, answer=False):
    """A station's signed board (next departures, live delays known, notices), kept 30 s per station."""
    key = ("answer" if answer else "stop", t.station_ids[s])
    with _p2p_lock:
        hit = _p2p_cache.get(key)
        if hit and time.time() - hit[0] < 30:
            return hit[1]
    departures = t.departures([s], int(time.time()), limit=14, groups=timetable.GROUPS)
    with db() as conn:
        notices = p2p_notices(conn, t.names[s], {x["line"] for x in departures})
    board = p2p_board_wire(t.names[s], departures, delays, notices, now(), p2p_key(), t.station_ids[s], answer)[0]
    with _p2p_lock:
        _p2p_cache[key] = (time.time(), board)
    return board


def p2p_asked(codes, lat, lon):
    """
    2.19.0: the boards a phone with data broadcasts for questions it heard ("departures from these stops", by code): each
    code's station nearest to the phone, within 60 km. The live delays come from the buses around the phone.
    """
    t = timetable.current
    if t is None:
        return None
    boards = []
    for code in codes[:3]:
        near = [(timetable.meters(lat, lon, t.lat[s], t.lon[s]), s) for s in p2p_stations(t, code) if t.lat[s] is not None]
        near = [x for x in near if x[0] <= 60_000]
        if near:
            s = min(near)[1]
            # 1.66.1: the live delays of the buses around that stop (not around the phone that heard the question).
            boards.append(base64.b64encode(p2p_board_for(t, s, p2p_delays_near(t.lat[s], t.lon[s]), answer=True)).decode())
    return {"boards": boards, "at": now()}


def p2p_delays_near(lat, lon):
    """The live delays (hub trip id: seconds) of the buses around a place, from its buses packet (kept 30 s per ~1 km)."""
    p2p_pack(round(lat, 3), round(lon, 3))
    with _p2p_lock:
        hit = _p2p_cache.get((round(round(lat, 3), 2), round(round(lon, 3), 2)))
    return hit[1][2] if hit else {}


def p2p_pack(lat, lon):
    """
    The signed packets for a place: the buses around (kept 30 s per ~1 km square) and the stop nearest the phone
    (kept 30 s per stop). Phones ask every minute.
    """
    t = timetable.current
    if t is None:
        return None
    cell = (round(lat, 2), round(lon, 2))
    with _p2p_lock:
        hit = _p2p_cache.get(cell)
        fresh = hit and time.time() - hit[0] < 30
    if fresh:
        wire, count, delays = hit[1]
    else:
        box = (lat - P2P_BOX[0], lon - P2P_BOX[1], lat + P2P_BOX[0], lon + P2P_BOX[1])
        with db() as conn:
            reported = {r[0] for r in conn.execute("SELECT DISTINCT trip_key FROM community_reports WHERE created_at>=?",
                                                   (now() - COMMUNITY_WINDOW_S,))}

            def delay_of(keys):
                return next((x for x in (trip_delay(conn, k) for k in keys if k in reported) if x), None)

            def crowd_of(keys):
                return next((c["level"] for c in (crowd_now(conn, k) for k in keys) if c), 0)
            vehicles = t.vehicles(int(time.time()), box, delay_of, sadzv.vehicles(), with_keys=True)
            wire, count = p2p_wire(vehicles, now(), p2p_key(), lat, lon, crowd_of)
        delays = {v["tripId"]: int(v["delay"]) for v in vehicles if v.get("delay") is not None}
        with _p2p_lock:
            _p2p_cache[cell] = (time.time(), (wire, count, delays))
    out = {"wire": base64.b64encode(wire).decode(), "buses": count, "at": now()}
    near = t.near(lat, lon, 400, 1, timetable.GROUPS)
    if near:
        stop = near[0]
        key = ("stop", stop["id"])
        with _p2p_lock:
            hit = _p2p_cache.get(key)
            board = hit[1] if hit and time.time() - hit[0] < 30 else None
        out["board"] = base64.b64encode(p2p_board_for(t, t.by_id[stop["id"]], delays)).decode()
    with _p2p_lock:
        for old in [c for c, (at, _) in _p2p_cache.items() if time.time() - at > 120]:
            del _p2p_cache[old]
    return out


# 1.64.0: the open day page's questionnaire (anonymous: no name, e-mail or address is kept).
SURVEY = {"liked": ("live", "planner", "follow", "watch", "tickets", "map"),
          "download": ("have", "yes", "maybe", "no"),
          "travel": ("daily", "weekly", "sometimes", "rarely")}
SURVEY_THANKS = {
    "sk": '<section><h1>Ďakujeme!</h1><p class="lead">Vaše odpovede nám pomôžu Plan&amp;Ride zlepšiť.</p><div class="actions">'
          '<a class="btn" href="https://play.google.com/store/apps/details?id=com.ksjd.testem&amp;hl=sk">Stiahnuť z Google Play</a>'
          '<a class="btn quiet" href="%WEB_URL%">Otvoriť v prehliadači</a></div></section>',
    "en": '<section><h1>Thank you!</h1><p class="lead">Your answers help us make Plan&amp;Ride better.</p><div class="actions">'
          '<a class="btn" href="https://play.google.com/store/apps/details?id=com.ksjd.testem&amp;hl=en">Get it on Google Play</a>'
          '<a class="btn quiet" href="%WEB_URL%">Open in the browser</a></div></section>',
}


def survey_answer(form, lang):
    """One filled-in questionnaire (form: parse_qs lists); unknown choices are dropped. False when nothing was answered."""
    one = lambda key: next((v for v in form.get(key, []) if v in SURVEY[key]), "")  # noqa: E731
    liked = ",".join(v for v in SURVEY["liked"] if v in form.get("liked", []))
    rating = next((int(v) for v in form.get("rating", []) if v in ("1", "2", "3", "4", "5")), None)
    comment = clean(" ".join(form.get("comment", [""])[:1]), 500)
    row = (liked, one("download"), one("travel"), rating, comment)
    if not any(row):
        return False
    with db() as conn:
        conn.execute("INSERT INTO openday_answers(created_at, lang, liked, download, travel, rating, comment) VALUES (?,?,?,?,?,?,?)",
                     (now(), lang, *row))
    return True


def survey_summary():
    """Counts of every answer, today's number, the average rating and the newest comments, for the Demo tab."""
    day_start = int(datetime.now(LOCAL_ZONE).replace(hour=0, minute=0, second=0, microsecond=0).timestamp())
    with db() as conn:
        rows = conn.execute("SELECT * FROM openday_answers ORDER BY id DESC").fetchall()
    counts = {key: dict.fromkeys(values, 0) for key, values in SURVEY.items()}
    for r in rows:
        for v in filter(None, r["liked"].split(",")):
            counts["liked"][v] = counts["liked"].get(v, 0) + 1
        for key in ("download", "travel"):
            if r[key]:
                counts[key][r[key]] += 1
    ratings = [r["rating"] for r in rows if r["rating"]]
    return {"total": len(rows), "today": sum(r["created_at"] >= day_start for r in rows), "counts": counts,
            "rating": round(sum(ratings) / len(ratings), 1) if ratings else None, "ratings": len(ratings),
            "comments": [{"at": r["created_at"], "text": r["comment"], "lang": r["lang"]} for r in rows if r["comment"]][:50]}


# ------------------------------------------------------------------ settings

_settings = {}
_settings_lock = threading.Lock()


def setting(key):
    """Dashboard value if one was saved, else the environment's starting value."""
    with _settings_lock:
        if not _settings:
            with db() as conn:
                _settings.update({r["key"]: r["value"] for r in conn.execute("SELECT key, value FROM settings")})
            _settings["_loaded"] = "1"
        if key in _settings:
            return _settings[key]
    env_var, default, _ = SETTINGS[key]
    return ENV(env_var, default)


def save_settings(conn, values):
    for key, value in values.items():
        conn.execute("INSERT INTO settings(key, value) VALUES (?,?) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
                     (key, value))
    with _settings_lock:
        _settings.clear()
    _discovery.clear()  # the issuer may have changed


def fare_table():
    """1.54.0: what a ride costs (fares.py), as saved in the dashboard or the price lists it starts from."""
    setting("admin_email")  # fills the cache of saved values
    with _settings_lock:
        saved = _settings.get("fares")
    return fares.load(saved)


_fare_zones = {}


def fare_zones():
    """IDS BBSK's zones and the tariff units between them (ids_bbsk_zones.json), read once."""
    if not _fare_zones:
        with open(os.path.join(os.path.dirname(os.path.abspath(__file__)), "ids_bbsk_zones.json"), encoding="utf-8") as f:
            _fare_zones.update(json.load(f))
        # 1.55.0: the region's official stops with their zones (opendata.bbsk.sk, CC BY-SA) come first.
        with open(os.path.join(os.path.dirname(os.path.abspath(__file__)), "ids_bbsk_stops.json"), encoding="utf-8") as f:
            _fare_zones["official"] = json.load(f)
    return _fare_zones


# 2.0.0: the Rust server prices planner legs as add_tariffs does, from the same table and zones.
timetable.snapshot_extra = lambda: {"fares": fare_table(), "fare_zones": fare_zones()}


def fares_due():
    """Price lists that end within a week or have ended: the dashboard reminds the admins to type in the new one."""
    return [{"name": name, "validTo": day} for name, day in fares.due(fare_table(), datetime.now(ZoneInfo("Europe/Bratislava")).date())]


def add_tariffs(journeys):
    """Each bus of a journey says which tariff it goes by (GET fares has the prices), where one is known."""
    table = fare_table()
    kinds = {t["id"]: t["kind"] for t in table["tariffs"]}
    for j in journeys:
        for leg in j["legs"]:
            tariff = fares.tariff_of(table, leg.get("operator")) if leg.get("type") == "trip" else None
            if not tariff:
                continue
            leg["tariff"] = tariff
            if kinds[tariff] == "units":
                # IDS BBSK: the price goes by the tariff units between the zones of the two stops.
                n = fares.units(fare_zones(), leg["from"], leg["to"], fare_zones().get("official"))
                if n is not None:
                    leg["units"] = n


def smtp_label():
    return f"{setting('smtp_host')}:{setting('smtp_port')} ({setting('smtp_security')})"


def now():
    return int(time.time())


# ------------------------------------------------------------------ who may do what

# Dashboard tabs that can be given to someone. Users, settings, templates, saved replies and the activity log are
# admins only. Changing the website too: its pages run scripts on the dashboard's own address, so anyone who could edit
# them could act as the next admin who opens the site.
TABS = ("bugs", "ideas", "submissions", "lines", "releases", "notices", "community", "timetable", "map", "fleet", "site", "server",
        "demo", "mail")
ADMIN_WRITE_TABS = ("site",)
# People's own correspondence: the read-only role doesn't include it, only a ticked box (or admin) does.
PRIVATE_TABS = ("mail",)
ROLES = ("admin", "read-only", "custom")


def can(user, tab, need):
    """need: "r" or "w"."""
    if user["role"] == "admin":
        return True
    if tab not in TABS or (need == "w" and tab in ADMIN_WRITE_TABS):
        return False
    if user["role"] == "read-only":
        return need == "r" and tab not in PRIVATE_TABS
    return user["role"] == "custom" and need in json.loads(user["perms"]).get(tab, "")


def staff_mail(tab):
    """Who hears about new things in a tab: the address in Settings, else everyone who may change that tab (not read-only)."""
    return setting("admin_email") or ",".join(
        u["email"] for u in db().execute("SELECT email, role, perms FROM users WHERE email<>''") if can(u, tab, "w"))


def clean_access(data):
    """(role, perms as stored) from what a form or a role rule says."""
    role, perms = data.get("role"), data.get("perms") or {}
    if role not in ROLES:
        raise ValueError("The role must be admin, read-only or custom")
    if role != "custom":
        return role, "{}"
    if not isinstance(perms, dict) or any(tab not in TABS or level not in ("r", "w", "rw") for tab, level in perms.items()):
        raise ValueError(f"Access looks like bugs:rw, with tabs from: {', '.join(TABS)}")
    if any("w" in perms.get(tab, "") for tab in ADMIN_WRITE_TABS):
        raise ValueError("Only admins can change the website")
    return role, json.dumps(perms, sort_keys=True)


def role_rules(text):
    """
    The Authentik groups setting, one line each: "group = admin", "group = read-only" or "group = bugs:rw map:r".
    Returns [(group, role, perms)]; a mistake raises ValueError, so it's refused when saved.
    """
    rules = []
    for line in text.splitlines():
        group, sep, value = (x.strip() for x in line.partition("="))
        if not line.strip():
            continue
        if not sep or not group or not value:
            raise ValueError(f"Write it as: group = admin ({line.strip()[:60]})")
        if value.lower() in ("admin", "read-only"):
            rules.append((group, *clean_access({"role": value.lower()})))
        else:
            perms = {tab: level for tab, _, level in (x.partition(":") for x in value.lower().split())}
            rules.append((group, *clean_access({"role": "custom", "perms": perms})))
    return rules


def group_access(rules, groups):
    """A user's (role, perms) from their Authentik groups: every matching rule counts, none means no access."""
    hits = [r for r in rules if r[0] in groups]
    if any(role == "admin" for _, role, _ in hits):
        return "admin", "{}"
    if hits and all(role == "read-only" for _, role, _ in hits):
        return "read-only", "{}"
    perms = {}
    for _, role, stored in hits:
        for tab, level in (dict.fromkeys(set(TABS) - set(PRIVATE_TABS), "r") if role == "read-only" else json.loads(stored)).items():
            perms[tab] = "".join(c for c in "rw" if c in perms.get(tab, "") + level)
    return "custom", json.dumps(perms, sort_keys=True)


def sync_roles(conn, user_id, info):
    """
    Authentik's groups decide the role, at each Authentik sign-in. False when it sent no groups: without them nobody
    could tell a removed user from a current one. The last admin stays one, so a typo can't lock everyone out.
    """
    text = setting("oidc_role_map")
    if not text.strip():
        return True
    if not isinstance(info.get("groups"), list):
        return False
    role, perms = group_access(role_rules(text), info["groups"])
    changed = conn.execute(
        """UPDATE users SET role=?, perms=? WHERE id=? AND (role<>? OR perms<>?) AND (?='admin' OR role<>'admin' OR EXISTS
           (SELECT 1 FROM users o WHERE o.id<>users.id AND o.role='admin' AND o.password_hash<>'!'))""",
        (role, perms, user_id, role, perms, role)).rowcount
    if changed:
        map_room.kick(user_id)
    return True


# ------------------------------------------------------------------ passwords & sessions

def hash_password(password):
    salt = secrets.token_bytes(16)
    digest = hashlib.scrypt(password.encode(), salt=salt, n=2**14, r=8, p=1)
    return "scrypt$" + base64.b64encode(salt).decode() + "$" + base64.b64encode(digest).decode()


def check_password(password, stored):
    try:
        _, salt, digest = stored.split("$")
        actual = hashlib.scrypt(password.encode(), salt=base64.b64decode(salt), n=2**14, r=8, p=1)
        return hmac.compare_digest(actual, base64.b64decode(digest))
    except ValueError:
        return False


DUMMY_HASH = hash_password(secrets.token_urlsafe(16))


def token_hash(token):
    return hashlib.sha256(token.encode()).hexdigest()


def create_session(conn, user_id):
    token = secrets.token_urlsafe(32)
    conn.execute(
        "INSERT INTO sessions(token_hash, user_id, expires_at) VALUES (?,?,?)",
        (token_hash(token), user_id, now() + SESSION_DAYS * 86400),
    )
    conn.execute("DELETE FROM sessions WHERE expires_at < ?", (now(),))
    return token


def session_cookie(token, max_age):
    parts = [f"hub_session={token}", "Path=/", "HttpOnly", "SameSite=Lax", f"Max-Age={max_age}"]
    if SECURE_COOKIES:
        parts.append("Secure")
    return "; ".join(parts)


# sadzv lookups for the planner run beside the timetable search.
LIVE_POOL = ThreadPoolExecutor(max_workers=4)

class RateLimiter:
    """Fixed-window counter per key. ponytail: in-memory, resets on restart; fine for one process."""

    def __init__(self, limit, window_s):
        self.limit, self.window = limit, window_s
        self.hits = {}
        self.lock = threading.Lock()

    def allow(self, key):
        t = time.time()
        with self.lock:
            start, count = self.hits.get(key, (t, 0))
            if t - start > self.window:
                start, count = t, 0
            if count >= self.limit:
                return False
            self.hits[key] = (start, count + 1)
            if len(self.hits) > 50_000:
                self.hits = {k: v for k, v in self.hits.items() if t - v[0] <= self.window}
            return True


login_limiter = RateLimiter(10, 15 * 60)
user_login_limiter = RateLimiter(20, 60 * 60)  # per username: many addresses guessing one account
bug_limiter = RateLimiter(10, 60 * 60)
submission_limiter = RateLimiter(20, 60 * 60)  # per IP: missing stops and connections sent from the apps
eta_limiter = RateLimiter(30, 60 * 60)  # shared arrival links per IP an hour
report_limiter = RateLimiter(1200, 60 * 60)  # per IP: phones on mobile data share addresses
reporter_limiter = RateLimiter(300, 60 * 60)  # per rider: GPS every 15 s is 240 an hour
survey_limiter = RateLimiter(300, 60 * 60)  # per IP: a school's visitors share one address
p2p_ask_limiter = RateLimiter(240, 60 * 60)  # per IP: questions heard (each with its cover questions)
p2p_limiter = RateLimiter(240, 60 * 60)  # per IP: a sharing phone asks once a minute; phones on mobile data share addresses
timetable_limiter = RateLimiter(2000, 60 * 60)  # per IP: a planner search is a few requests
share_limiter = RateLimiter(30, 60 * 60)  # per IP: new share codes
claim_limiter = RateLimiter(12, 15 * 60)  # per IP: codes tried (6 digits: guessing one takes ~40 000 windows)


class Shares:
    """
    Sharing a bus by a one-time code. The server makes a 6-digit code (valid CODE_S) the sharer tells someone; that
    person enters it with their name; the sharer sees the name and accepts or declines; only then does the other side
    get the bus, and from then on each side may send where it is and sees the other's last position (POSITION_S fresh).
    Each side holds a random token for its half. ponytail: in memory (a restart ends shares), one process.
    """
    CODE_S = 10 * 60
    POSITION_S = 5 * 60
    KEEP_S = 6 * 3600  # answered shares are forgotten after this

    def __init__(self):
        self.items = {}  # id -> dict
        self.lock = threading.Lock()
        self.sockets = {}  # share id -> {"owner": set(WebSocket), "claim": set(WebSocket)}

    def attach(self, share_id, side, ws):
        with self.lock:
            self.sockets.setdefault(share_id, {"owner": set(), "claim": set()})[side].add(ws)

    def detach(self, share_id, side, ws):
        with self.lock:
            self.sockets.get(share_id, {}).get(side, set()).discard(ws)

    def push(self, share, side, message):
        """A message to every open connection of one side ("owner" / "claim") of a share."""
        with self.lock:
            targets = list(self.sockets.get(share["id"], {}).get(side, ()))
        for ws in targets:
            ws.send_json(message)

    def changed(self, share):
        """Status news to both sides: someone entered the code (the sharer gets the name), accepted, declined, ended."""
        self.push(share, "owner", {"type": "status", "status": share["status"], "name": share["name"]})
        body = {"type": "status", "status": share["status"], "label": share["label"]}
        if share["status"] == "accepted":
            body["trip"] = share["trip"]
        self.push(share, "claim", body)

    def _sweep(self, t):
        for key in [k for k, v in self.items.items() if t - v["created"] > self.KEEP_S or (v["status"] == "waiting" and t > v["expires"])]:
            del self.items[key]

    def create(self, trip, label):
        t = now()
        with self.lock:
            self._sweep(t)
            active = {v["code"] for v in self.items.values() if v["status"] == "waiting"}
            code = next(c for c in (f"{secrets.randbelow(1_000_000):06d}" for _ in range(100)) if c not in active)
            # pos/claimPos: where each side last was (only after the sharer accepted; overwritten, never kept).
            share = dict(id=secrets.token_urlsafe(12), code=code, owner=secrets.token_urlsafe(24), trip=trip, label=label,
                         created=t, expires=t + self.CODE_S, status="waiting", name="", claim=None, claimToken=None,
                         pos=None, claimPos=None)
            self.items[share["id"]] = share
            return share

    def claim(self, code, name):
        t = now()
        with self.lock:
            self._sweep(t)
            share = next((v for v in self.items.values() if v["code"] == code and v["status"] == "waiting" and t <= v["expires"]), None)
            if not share:
                return None
            # One use: the code is spent, whatever the sharer answers.
            share.update(status="asked", name=name, claim=secrets.token_urlsafe(12), claimToken=secrets.token_urlsafe(24))
        self.changed(share)
        return share

    def owned(self, share_id, token):
        with self.lock:
            share = self.items.get(share_id)
            return share if share and hmac.compare_digest(share["owner"], token or "") else None

    def claimed(self, claim_id, token):
        with self.lock:
            share = next((v for v in self.items.values() if v["claim"] == claim_id), None)
            return share if share and hmac.compare_digest(share["claimToken"] or "", token or "") else None


shares = Shares()


class WebSocket:
    """
    A server-side WebSocket (RFC 6455) on a request's socket: text frames only, pings answered, our own pings when
    quiet. ponytail: one thread per connection (ThreadingHTTPServer); fine for the few shares open at a time.
    """
    GUID = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11"
    IDLE_S = 30

    def __init__(self, sock):
        self.sock, self.lock, self.open = sock, threading.Lock(), True

    @classmethod
    def accept(cls, handler):
        key = handler.headers["Sec-WebSocket-Key"].strip()
        accept = base64.b64encode(hashlib.sha1((key + cls.GUID).encode()).digest()).decode()
        handler.send_response(101, "Switching Protocols")
        handler.send_header("Upgrade", "websocket")
        handler.send_header("Connection", "Upgrade")
        handler.send_header("Sec-WebSocket-Accept", accept)
        handler.end_headers()
        handler.wfile.flush()
        sock = handler.connection
        sock.settimeout(cls.IDLE_S)
        return cls(sock)

    def _send(self, opcode, payload=b""):
        header = bytes([0x80 | opcode])
        n = len(payload)
        header += bytes([n]) if n < 126 else bytes([126]) + struct.pack(">H", n) if n < 65536 else bytes([127]) + struct.pack(">Q", n)
        with self.lock:
            if not self.open:
                return
            try:
                self.sock.sendall(header + payload)
            except OSError:
                self.open = False

    def send_json(self, data):
        self._send(1, json.dumps(data).encode())

    def close(self):
        """Ends messages() at once: the thread reading it is woken by the socket shutting down."""
        self.open = False
        try:
            self.sock.shutdown(socket.SHUT_RDWR)
        except OSError:
            pass

    def _read(self, n):
        data = b""
        while len(data) < n:
            chunk = self.sock.recv(n - len(data))
            if not chunk:
                raise ConnectionError("closed")
            data += chunk
        return data

    def messages(self):
        """Text messages from the client as JSON objects, until it closes (or goes quiet past a ping)."""
        waiting_pong = False
        while self.open:
            try:
                b1, b2 = self._read(2)
            except socket.timeout:
                if waiting_pong:
                    break
                waiting_pong = True
                self._send(9)  # ping: anyone still there?
                continue
            except (ConnectionError, OSError):
                break
            waiting_pong = False
            opcode, n = b1 & 0x0F, b2 & 0x7F
            try:
                if n == 126:
                    n = struct.unpack(">H", self._read(2))[0]
                elif n == 127:
                    n = struct.unpack(">Q", self._read(8))[0]
                if n > 64_000:
                    break
                mask = self._read(4) if b2 & 0x80 else b"\0\0\0\0"
                payload = bytes(c ^ mask[i % 4] for i, c in enumerate(self._read(n)))
            except (ConnectionError, OSError):
                break
            if opcode == 8:
                self._send(8)
                break
            if opcode == 9:
                self._send(10, payload)
            elif opcode == 1:
                try:
                    message = json.loads(payload.decode("utf-8"))
                except (ValueError, UnicodeDecodeError):
                    continue
                if isinstance(message, dict):
                    yield message
        self.open = False


class MapRoom:
    """
    Everyone with the dashboard's map open, each over a WebSocket: who is on which stop or trip, and every edit pushed
    to the others as it's saved. Who saves over whom is decided at the save (map_conflict), not by who has what open.
    """
    def __init__(self):
        self.lock = threading.Lock()
        self.people = {}  # WebSocket -> {"name", "tab", "station", "trip"}

    def join(self, ws, name, tab):
        with self.lock:
            self.people[ws] = {"name": name, "tab": tab, "station": None, "trip": None}

    def leave(self, ws):
        with self.lock:
            self.people.pop(ws, None)

    def kick(self, user_id):
        """Access changed: the dashboard reconnects and is checked again."""
        with self.lock:
            targets = [ws for ws in self.people if ws.user_id == user_id]
        for ws in targets:
            ws.close()

    def focus(self, ws, station, trip):
        with self.lock:
            if ws in self.people:
                self.people[ws].update(station=station, trip=trip)

    def editors(self):
        with self.lock:
            return [dict(p) for p in self.people.values()]

    def push(self, message, skip_tab=None):
        with self.lock:
            targets = [ws for ws, p in self.people.items() if p["tab"] != skip_tab]

        def run():  # off the saving request: a connection that stopped reading must not hold a save
            for ws in targets:
                try:
                    ws.send_json(message)
                except Exception:  # noqa: BLE001 - that one is gone; the others still get it
                    pass
        if targets:
            threading.Thread(target=run, daemon=True).start()

    def presence(self):
        self.push({"type": "presence", "editors": self.editors()})


map_room = MapRoom()


def position_of(data):
    """A position sent by one side of a share: checked numbers only."""
    lat, lon = float(data.get("lat")), float(data.get("lon"))
    if not (-90 <= lat <= 90 and -180 <= lon <= 180):
        raise ValueError("Bad position")
    return {"lat": round(lat, 6), "lon": round(lon, 6), "accuracy": min(10_000, max(0, int(data.get("accuracy") or 0))), "at": now()}


def fresh_position(pos):
    return pos if pos and now() - pos["at"] <= Shares.POSITION_S else None


# ------------------------------------------------------------------ email

# Editable in the dashboard. Placeholders: {{x}} is escaped text, {{{x}}} is prepared HTML.
TEMPLATES = {
    "admin_new_bug": ("New bug (to admins)", ["bug_id", "title", "description_html", "name", "email", "category", "platform", "app_version", "device", "logs_lines", "created", "dashboard_url"]),
    "user_ack": ("Report received (to reporter)", ["bug_id", "title", "description_html", "name", "platform", "app_version", "created"]),
    "user_reply": ("Admin reply (to reporter)", ["bug_id", "title", "name", "reply_html", "agent", "status_label"]),
    "user_status": ("Status changed (to reporter)", ["bug_id", "title", "name", "status_label", "created"]),
    "user_fixed": ("Fixed in a released version (to reporter)", ["bug_id", "title", "name", "version", "created"]),
    "user_ack.sk": ("Report received (to reporter, Slovak)", ["bug_id", "title", "description_html", "name", "platform", "app_version", "created"]),
    "user_reply.sk": ("Admin reply (to reporter, Slovak)", ["bug_id", "title", "name", "reply_html", "agent", "status_label"]),
    "user_status.sk": ("Status changed (to reporter, Slovak)", ["bug_id", "title", "name", "status_label", "created"]),
    "user_fixed.sk": ("Fixed in a released version (to reporter, Slovak)", ["bug_id", "title", "name", "version", "created"]),
    "invite": ("Admin invitation", ["username", "invited_by", "invite_url", "expires_hours", "dashboard_url"]),
    "test": ("Test email", ["username", "smtp", "dashboard_url"]),
}


def default_template(name):
    return (HERE / "emails" / f"{name}.html").read_text(encoding="utf-8")


def template_source(name):
    with db() as conn:
        row = conn.execute("SELECT html FROM email_templates WHERE name=?", (name,)).fetchone()
    return row["html"] if row else default_template(name)


def render_template(name, values, source=None):
    """{{name}} placeholders, HTML-escaped. {{{name}}} inserts raw (pre-escaped) HTML."""
    text = source if source is not None else template_source(name)
    text = re.sub(r"\{\{\{(\w+)\}\}\}", lambda m: str(values.get(m.group(1), "")), text)
    return re.sub(r"\{\{(\w+)\}\}", lambda m: html.escape(str(values.get(m.group(1), ""))), text)


def html_to_text(markup):
    markup = re.sub(r"(?is)<(style|head)\b.*?</\1>", "", markup)
    markup = re.sub(r"(?i)<br\s*/?>|</p>|</tr>|</h\d>|</div>", "\n", markup)
    text = html.unescape(re.sub(r"<[^>]+>", "", markup))
    return re.sub(r"\n\s*\n\s*\n+", "\n\n", "\n".join(line.strip() for line in text.splitlines())).strip()


def paragraphs(text):
    """Plain text from a user or admin -> safe HTML paragraphs."""
    blocks = [b.strip() for b in re.split(r"\n\s*\n", text or "") if b.strip()]
    return "".join(
        '<p style="margin:0 0 14px 0;">' + html.escape(b).replace("\n", "<br>") + "</p>" for b in blocks
    )


mail_queue = queue.Queue()


def send_mail_now(to, subject, html_body, reply_to=""):
    msg = EmailMessage()
    msg["From"] = setting("mail_from")
    msg["To"] = to
    msg["Subject"] = subject
    msg["Message-ID"] = make_msgid(domain="karafa.network")
    if reply_to:
        msg["Reply-To"] = reply_to
    msg.set_content(html_to_text(html_body))
    msg.add_alternative(html_body, subtype="html")
    smtp_send(msg)


def smtp_send(msg):
    host, port, security = setting("smtp_host"), int(setting("smtp_port") or 25), setting("smtp_security")
    if security == "ssl":
        server = smtplib.SMTP_SSL(host, port, timeout=20, context=ssl.create_default_context())
    else:
        server = smtplib.SMTP(host, port, timeout=20)
    with server:
        if security == "starttls":
            server.starttls(context=ssl.create_default_context())
        if setting("smtp_user"):
            server.login(setting("smtp_user"), setting("smtp_pass"))
        server.send_message(msg)


# ------------------------------------------------------------------ the shared mailbox (1.44.0)

def imap_connect():
    """A signed-in IMAP connection to the shared mailbox; ValueError when it isn't set up."""
    host, security = setting("imap_host"), setting("imap_security")
    if not host or not setting("imap_user"):
        raise ValueError("The mailbox isn't set up yet: an admin adds the IMAP server in Settings")
    context = ssl.create_default_context()
    if host in ("127.0.0.1", "localhost", "::1"):
        # Proton Bridge on this machine has its own self-signed certificate; the connection never leaves the host.
        context.check_hostname, context.verify_mode = False, ssl.CERT_NONE
    port = int(setting("imap_port") or 143)
    conn = imaplib.IMAP4_SSL(host, port, ssl_context=context, timeout=20) if security == "ssl" else imaplib.IMAP4(host, port, timeout=20)
    if security == "starttls":
        conn.starttls(ssl_context=context)
    conn.login(setting("imap_user"), setting("imap_pass"))
    return conn


def imap_folder(name):
    """A folder name made safe to quote in a command."""
    name = str(name or "INBOX")
    if not name or len(name) > 200 or re.search(r'["\\\x00-\x1f]', name):
        raise ValueError("Unknown folder")
    return '"' + name + '"'


def imap_select(conn, folder, readonly=True):
    status, _ = conn.select(imap_folder(folder), readonly=readonly)
    if status != "OK":
        raise ValueError("Unknown folder")


def mail_folders(conn):
    out = []
    for line in conn.list()[1]:
        m = re.match(rb'\((.*?)\) (?:"[^"]*"|NIL) (.*)', line or b"")
        if not m or b"\\Noselect" in m.group(1):
            continue
        name = m.group(2).decode("utf-8", "replace").strip()
        out.append(name[1:-1].replace('\\"', '"') if name.startswith('"') else name)
    # Inbox first, then the usual folders, then the rest by name.
    order = ["INBOX", "Sent", "Drafts", "Archive", "Starred", "All Mail", "Spam", "Trash"]
    return sorted(out, key=lambda n: (order.index(n) if n in order else len(order), n.lower()))


def imap_name(raw):
    """A folder name as people read it: IMAP sends other letters as modified UTF-7 ("Plaveck&AP0-" is "Plavecký")."""
    def letters(m):
        b64 = m.group(1).replace(",", "/")
        return base64.b64decode(b64 + "=" * (-len(b64) % 4)).decode("utf-16-be") if b64 else "&"
    try:
        return re.sub(r"&([A-Za-z0-9+,]*)-", letters, raw)
    except ValueError:
        return raw


def mail_header(msg, key):
    try:
        return str(msg.get(key, "") or "")
    except Exception:  # noqa: BLE001 - a broken header shows empty, not as an error
        return ""


def mail_date(msg):
    try:
        return int(parsedate_to_datetime(mail_header(msg, "Date")).timestamp())
    except Exception:  # noqa: BLE001
        return 0


def mail_list(conn, folder, q="", page=0, size=50):
    """The newest messages first, [size] a page: uid, from, to, subject, date, seen, answered."""
    imap_select(conn, folder)
    if q:
        conn.literal = q.encode("utf-8")
        status, data = conn.uid("SEARCH", "CHARSET", "UTF-8", "TEXT")
    else:
        status, data = conn.uid("SEARCH", None, "ALL")
    uids = (data[0] or b"").split() if status == "OK" else []
    total = len(uids)
    # Newest first by the date each arrived: Bridge numbers messages in the order it synced them, not by date.
    # ponytail: the dates of the whole folder each time, fine for thousands; IMAP SORT if folders get huge.
    arrived = {}
    if uids:
        _, rows = conn.uid("FETCH", "1:*", "(UID INTERNALDATE)")
        for row in rows or []:
            line = row[0] if isinstance(row, tuple) else row
            m = re.search(rb"UID (\d+)", line or b"")
            d = re.search(rb'INTERNALDATE "([^"]+)"', line or b"")
            if m and d:
                arrived[m.group(1)] = time.mktime(imaplib.Internaldate2tuple(b'INTERNALDATE "' + d.group(1) + b'"'))
    chunk = sorted(uids, key=lambda u: (arrived.get(u, 0), int(u)), reverse=True)[page * size:(page + 1) * size]
    if not chunk:
        return {"total": total, "messages": []}
    _, rows = conn.uid("FETCH", b",".join(chunk).decode(), "(UID FLAGS BODY.PEEK[HEADER.FIELDS (FROM TO SUBJECT DATE)])")
    found = {}
    for row in rows:
        if not isinstance(row, tuple):
            continue
        uid = re.search(rb"UID (\d+)", row[0])
        flags = re.search(rb"FLAGS \(([^)]*)\)", row[0])
        if not uid:
            continue
        head = BytesParser(policy=email_policy.default).parsebytes(row[1], headersonly=True)
        flag_text = flags.group(1).decode() if flags else ""
        found[uid.group(1)] = {"uid": int(uid.group(1)), "from": mail_header(head, "From"), "to": mail_header(head, "To"),
                               "subject": mail_header(head, "Subject"), "date": mail_date(head),
                               "seen": "\\Seen" in flag_text, "answered": "\\Answered" in flag_text}
    return {"total": total, "messages": [found[u] for u in chunk if u in found]}


def mail_fetch(conn, folder, uid, mark_seen):
    """The whole message, parsed. Opening it marks it read only for those who may change the mailbox."""
    imap_select(conn, folder, readonly=not mark_seen)
    status, rows = conn.uid("FETCH", str(int(uid)), "(BODY.PEEK[])")
    raw = next((r[1] for r in rows or [] if isinstance(r, tuple)), None) if status == "OK" else None
    if raw is None:
        raise LookupError("This message isn't there any more")
    if mark_seen:
        conn.uid("STORE", str(int(uid)), "+FLAGS", "(\\Seen)")
    return BytesParser(policy=email_policy.default).parsebytes(raw)


def mail_view(msg):
    body = msg.get_body(preferencelist=("html", "plain"))
    content = body.get_content() if body else ""
    html_part = body is not None and body.get_content_subtype() == "html"
    parts = [{"n": n, "name": a.get_filename() or "attachment", "size": len(a.get_payload(decode=True) or b"")}
             for n, a in enumerate(msg.iter_attachments())]
    return {"from": mail_header(msg, "From"), "to": mail_header(msg, "To"), "cc": mail_header(msg, "Cc"),
            "replyTo": mail_header(msg, "Reply-To"), "subject": mail_header(msg, "Subject"), "date": mail_date(msg),
            "messageId": mail_header(msg, "Message-ID"),
            "html": content if html_part else "", "text": html_to_text(content) if html_part else content, "attachments": parts}


def mail_compose(conn, data, draft=False):
    """The email written in the Mail tab. A draft may still miss its recipients and text."""
    to, cc = mail_addresses(data.get("to")), mail_addresses(data.get("cc"))
    subject, body = one_line(data.get("subject"), 300), clean(data.get("body"), 100_000)
    if not draft and (not to or not body):
        raise ValueError("Add who it goes to and write something")
    msg = EmailMessage()
    msg["From"] = setting("mail_from")
    if to:
        msg["To"] = ", ".join(to)
    if cc:
        msg["Cc"] = ", ".join(cc)
    msg["Subject"] = subject
    msg["Message-ID"] = make_msgid(domain=setting("mail_from").rpartition("@")[2].strip("> ") or "karafa.net")
    # A reply keeps its thread: from the email replied to, or from the draft it was saved in.
    original = data.get("replyTo") or {}
    if original.get("uid"):
        old = mail_fetch(conn, original.get("folder") or "INBOX", int(original["uid"]), False)
        thread = (mail_header(old, "Message-ID"), (mail_header(old, "References") + " " + mail_header(old, "Message-ID")).strip())
    elif data.get("draftUid"):
        old = mail_fetch(conn, "Drafts", int(data["draftUid"]), False)
        thread = (mail_header(old, "In-Reply-To"), mail_header(old, "References"))
    else:
        thread = ("", "")
    if thread[0]:
        msg["In-Reply-To"], msg["References"] = thread[0], thread[1] or thread[0]
    msg.set_content(body)
    return msg, to


def mail_drop_draft(conn, uid):
    """The saved draft goes once it's sent or saved again."""
    imap_select(conn, "Drafts", readonly=False)
    conn.uid("STORE", str(int(uid)), "+FLAGS", "(\\Deleted)")
    conn.uid("EXPUNGE", str(int(uid)))


_mail_inbox = {}  # the inbox at the last look: {"unread", "next"}; the Mail tab's count


def mail_inbox_status(conn):
    """Unread count and next UID of the inbox; open dashboards hear "mail" when either changed (new or read mail)."""
    status, data = conn.status('"INBOX"', "(UNSEEN UIDNEXT)")
    if status != "OK":
        return
    found = dict(re.findall(rb"(UNSEEN|UIDNEXT) (\d+)", data[0] or b""))
    seen = {"unread": int(found.get(b"UNSEEN", 0)), "next": int(found.get(b"UIDNEXT", 0))}
    if seen != _mail_inbox:
        _mail_inbox.update(seen)
        publish("mail")


def mail_watch():
    """A look at the inbox every 20 s. ponytail: polling; IMAP IDLE if mail has to show up faster."""
    last_error = None
    while True:
        time.sleep(20)
        if not setting("imap_host") or not setting("imap_user"):
            continue
        try:
            conn = imap_connect()
            try:
                mail_inbox_status(conn)
            finally:
                conn.logout()
            last_error = None
        except Exception as error:  # noqa: BLE001 - Bridge down or restarting: try again next time, say it once
            if str(error) != last_error:
                print(f"[emhub] mailbox check failed: {error}", file=sys.stderr, flush=True)
                last_error = str(error)


def mail_addresses(value):
    """Addresses typed in To/Cc: each must look like one, at most 20."""
    found = [a for _, a in getaddresses([one_line(value, 2000)]) if a]
    if len(found) > 20 or not all(EMAIL_RE.match(a) for a in found):
        raise ValueError("Check the addresses")
    return found


def queue_mail(to, subject, html_body, message_id=None, reply_to=""):
    """Sends in the background; the result lands in bug_messages.mail_status when message_id is given."""
    if to:
        mail_queue.put((to, subject, html_body, message_id, reply_to))


def mail_worker():
    while True:
        to, subject, body, message_id, reply_to = mail_queue.get()
        status = "sent"
        try:
            send_mail_now(to, subject, body, reply_to)
        except Exception as error:  # noqa: BLE001 - any SMTP failure is reported, not fatal
            status = f"failed: {error}"[:300]
            print(f"[emhub] mail to {to} failed: {error}", file=sys.stderr, flush=True)
        if message_id:
            with db() as conn:
                conn.execute("UPDATE bug_messages SET mail_status=? WHERE id=?", (status, message_id))


def bug_created_mails(bug_id):
    """A new report's mails: to the team that looks after its tab, and the reporter's confirmation (when they left an
    address). 2.0.0: also asked for by the Rust server, which saves app reports (POST /internal/bug-mails)."""
    with db() as conn:
        bug = conn.execute("SELECT * FROM bugs WHERE id=?", (bug_id,)).fetchone()
    if not bug:
        return
    code, feature = bug_code(bug["id"]), bug["kind"] == "feature"
    queue_mail(staff_mail("ideas" if feature else "bugs"), f"[{code}] {'New suggestion' if feature else 'New bug'}: {bug['title']}",
               render_template("admin_new_bug", bug_values(bug)))
    if bug["email"]:
        queue_mail(bug["email"], user_subject("ack", bug), render_template(user_template("user_ack", bug), bug_values(bug)),
                   reply_to=setting("mail_reply_to"))


def reply_mail(conn, message_id, agent, agent_email):
    """An admin's reply (bug_messages row) to its reporter, in their language (2.0.0: also asked for by the Rust server)."""
    m = conn.execute("SELECT * FROM bug_messages WHERE id=?", (message_id,)).fetchone()
    bug = conn.execute("SELECT * FROM bugs WHERE id=?", (m["bug_id"],)).fetchone() if m else None
    if bug and bug["email"]:
        values = bug_values(bug, reply_html=paragraphs(m["body"]), agent=agent)
        queue_mail(bug["email"], user_subject("reply", bug), render_template(user_template("user_reply", bug), values),
                   message_id, setting("mail_reply_to") or agent_email)


def status_mail(conn, message_id):
    """A report's new status (bug_messages row) to its reporter (2.0.0: also asked for by the Rust server)."""
    m = conn.execute("SELECT * FROM bug_messages WHERE id=?", (message_id,)).fetchone()
    bug = conn.execute("SELECT * FROM bugs WHERE id=?", (m["bug_id"],)).fetchone() if m else None
    if bug and bug["email"]:
        queue_mail(bug["email"], user_subject("status", bug), render_template(user_template("user_status", bug), bug_values(bug)),
                   message_id, setting("mail_reply_to"))


def bug_code(bug_id):
    return f"EM-{bug_id:04d}"


MAX_IMAGES, MAX_IMAGE_BYTES, MAX_IMAGE_SIDE = 5, 4_000_000, 8000
# Start-of-frame markers (baseline, progressive, ...): they carry the picture size.
JPEG_SOF = {0xC0, 0xC1, 0xC2, 0xC3, 0xC5, 0xC6, 0xC7, 0xC9, 0xCA, 0xCB, 0xCD, 0xCE, 0xCF}


def clean_jpeg(blob):
    """Rebuild a JPEG from its own segments, or raise ValueError. Drops APP1..APP15 and comments (EXIF with GPS,
    XMP, anything smuggled in) and bytes after the end marker (a polyglot's HTML/ZIP tail); caps the picture size
    so a tiny file can't decode into gigabytes in the dashboard."""
    if not blob.startswith(b"\xff\xd8"):
        raise ValueError("Only JPEG images")
    out, i, size = [b"\xff\xd8"], 2, None
    while True:
        if i + 4 > len(blob) or blob[i] != 0xFF:
            raise ValueError("An image is damaged")
        marker, length = blob[i + 1], int.from_bytes(blob[i + 2:i + 4], "big")
        segment = blob[i:i + 2 + length]
        if length < 2 or len(segment) != 2 + length:
            raise ValueError("An image is damaged")
        if marker in JPEG_SOF and length >= 7:
            size = int.from_bytes(segment[5:7], "big"), int.from_bytes(segment[7:9], "big")
        if marker == 0xDA:  # start of scan: picture data follows up to the end marker
            end = blob.rfind(b"\xff\xd9")
            if size is None or end < i:
                raise ValueError("An image is damaged")
            out.append(blob[i:end + 2])
            break
        if not (0xE1 <= marker <= 0xEF or marker == 0xFE):
            out.append(segment)
        i += 2 + length
    if not all(0 < side <= MAX_IMAGE_SIDE for side in size):
        raise ValueError(f"An image is too large (max {MAX_IMAGE_SIDE} px)")
    return b"".join(out)


MAX_VIDEO_BYTES = 50_000_000
VIDEO_DIR = Path(DB_PATH).parent / "bug-videos"
# Boxes that hold a recording's details, not its picture or sound: the place it was taken (an iPhone's ©xyz and
# com.apple.quicktime.location.ISO6709), the phone, the time, an XMP packet.
VIDEO_DETAILS = {b"udta", b"meta", b"uuid", b"XMP_"}
VIDEO_CONTAINERS = {b"moov", b"trak", b"mdia", b"minf", b"stbl", b"edts"}


def clean_video(blob):
    """
    An MP4 or QuickTime video from a bug report, or ValueError. Every box must be whole and the boxes must fill the file
    (nothing smuggled after them). Boxes with the recording's details (where it was filmed above all) become "free"
    boxes of the same size, zeroed: nothing moves, so the offsets into the picture data stay right without re-encoding.
    Returns (mime, cleaned bytes).
    """
    data = bytearray(blob)

    def walk(start, end, depth):
        i = start
        while i < end:
            if i + 8 > end:
                raise ValueError("The video is damaged")
            size, kind, head = int.from_bytes(data[i:i + 4], "big"), bytes(data[i + 4:i + 8]), 8
            if size == 1:
                if i + 16 > end:
                    raise ValueError("The video is damaged")
                size, head = int.from_bytes(data[i + 8:i + 16], "big"), 16
            elif size == 0 and depth == 0:
                size = end - i
            if size < head or i + size > end:
                raise ValueError("The video is damaged")
            if kind in VIDEO_DETAILS:
                data[i + 4:i + 8] = b"free"
                data[i + head:i + size] = bytes(size - head)
            elif kind in VIDEO_CONTAINERS and depth < 8:
                walk(i + head, i + size, depth + 1)
            i += size

    if len(data) < 16 or bytes(data[4:8]) != b"ftyp":
        raise ValueError("Only MP4 or MOV videos")
    brand = bytes(data[8:12])
    walk(0, len(data), 0)
    return ("video/quicktime" if brand == b"qt  " else "video/mp4"), bytes(data)


def bug_video(value):
    """One video with a bug report (base64, at most 50 MB): (mime, cleaned bytes) or None."""
    if not value:
        return None
    try:
        blob = base64.b64decode(str(value), validate=True)
    except ValueError:
        raise ValueError("The video could not be read") from None
    if len(blob) > MAX_VIDEO_BYTES:
        raise ValueError("The video is too large (max 50 MB)")
    return clean_video(blob)


def video_of(bug_id):
    """The report's video file, or None."""
    return next((f for f in (VIDEO_DIR / f"{bug_id}.mp4", VIDEO_DIR / f"{bug_id}.mov") if f.exists()), None)


def bug_images(values):
    """Screenshots or photos sent with a bug report: base64 JPEG (the apps re-encode whatever the user picks),
    at most 5 of 4 MB each. Only JPEG: one format to check, and nothing a browser could run as a script."""
    if not values:
        return []
    if not isinstance(values, list) or len(values) > MAX_IMAGES:
        raise ValueError(f"At most {MAX_IMAGES} images")
    images = []
    for value in values:
        try:
            blob = base64.b64decode(str(value), validate=True)
        except ValueError:
            raise ValueError("An image could not be read") from None
        if len(blob) > MAX_IMAGE_BYTES:
            raise ValueError("An image is too large (max 4 MB)")
        images.append(("image/jpeg", clean_jpeg(blob)))
    return images


STATUS_SK = {"new": "nové", "triaged": "posúdené", "in_progress": "rieši sa", "awaiting_release": "opravené, čaká na aktualizáciu",
             "resolved": "vyriešené", "closed": "uzavreté"}


def bug_lang(bug):
    """The reporter's language: "sk" or "en" (English only when the app or web said so, or the text clearly is)."""
    return "en" if (bug["lang"] if "lang" in bug.keys() else "") == "en" else "sk"


def user_template(name, bug):
    """A reporter email in their language: user_ack.sk for Slovak reporters, user_ack for English ones."""
    return f"{name}.sk" if bug_lang(bug) == "sk" else name


def user_subject(kind, bug, **values):
    code, sk = bug_code(bug["id"]), bug_lang(bug) == "sk"
    return {
        "ack": f"[{code}] " + ("Vaše hlásenie sme dostali" if sk else "We got your report"),
        "reply": f"Re: [{code}] {bug['title']}",
        "status": f"[{code}] " + (f"Stav: {STATUS_SK.get(bug['status'], bug['status'])}" if sk else f"Status: {bug['status'].replace('_', ' ')}"),
        "fixed": f"[{code}] " + (f"Opravené vo verzii {values.get('version')}" if sk else f"Fixed in version {values.get('version')}"),
    }[kind]


def guess_lang(data, logs, text):
    """The app or web says its language; older versions only in the logs header ("language en"); else the text tells."""
    said = str(data.get("language") or "").lower()[:2]
    if said in ("sk", "en"):
        return said
    m = re.search(r"\blanguage (sk|en)\b", logs[:2000])
    if m:
        return m.group(1)
    if re.search(r"[áäčďéíĺľňóôŕšťúýž]", text.lower()):
        return "sk"
    words = set(re.findall(r"[a-z']+", text.lower()))
    english = {"the", "is", "are", "isn't", "it's", "there's", "and", "when", "with", "this", "that", "in", "of", "both",
               "same", "doesn't", "don't", "not", "app", "bus", "time", "notification", "from", "there", "it", "it's", "but"}
    return "en" if len(words & english) >= 2 else "sk"  # Slovak typed without diacritics has none of these


def bug_values(bug, **extra):
    values = dict(bug)
    sk = bug_lang(bug) == "sk"
    values.update(
        bug_id=bug_code(bug["id"]),
        name=bug["name"] or ("" if sk else "there"),
        created=time.strftime("%d.%m.%Y %H:%M", time.localtime(bug["created_at"])),
        status_label=STATUS_SK.get(bug["status"], bug["status"]) if sk else bug["status"].replace("_", " "),
        dashboard_url=f"{PUBLIC_URL}/dashboard#bug/{bug['id']}",
        logs_lines=len(bug["logs"].splitlines()),
        description_html=paragraphs(bug["description"]),
    )
    values.update(extra)
    return values


def sample_values(name, user):
    """Realistic values for template previews and the test email."""
    bug = {"id": 42, "title": "QR code doesn't refresh after the phone wakes up", "description": "Every morning the code stays old until I reopen the app.\n\nPixel 8, Android 16.",
           "name": "Jana", "email": "jana@example.com", "status": "in_progress", "category": "ticket", "platform": "android",
           "app_version": "2.1.0", "device": "Google Pixel 8, Android 16", "logs": "a\nb\nc", "created_at": now(),
           "lang": "sk" if name.endswith(".sk") else "en"}
    values = bug_values(bug, reply_html=paragraphs("Thanks, Jana. A fix is in version 2.1.1.\n\nDoes it also happen on Wi-Fi?"),
                        agent=user["username"], version="2.1.1")
    values.update(username="newadmin" if name == "invite" else user["username"], invited_by=user["username"],
                  invite_url=PUBLIC_URL + "/invite?token=example", expires_hours=INVITE_HOURS, smtp=smtp_label())
    return values


# ------------------------------------------------------------------ website

# name: (path, {lang: (menu label, page title, description)}). Slovak at /path, English at /en/path.
SITE_PAGES = {
    "home": ("", {
        "sk": ("Domov", "Plan&Ride: autobusy na Slovensku naživo", "Odchody naživo, vyhľadávač spojení a sledovanie autobusu so živým upozornením."),
        "en": ("Home", "Plan&Ride: every bus in Slovakia, live", "Live departures, a journey planner and following your bus with a live notification."),
    }),
    "changelog": ("changelog", {
        "sk": ("Čo je nové", "Čo je nové v Plan&Ride", "Zmeny v každej verzii aplikácie Plan&Ride."),
        "en": ("What's new", "What's new in Plan&Ride", "What changed in each version of Plan&Ride."),
    }),
    "support": ("support", {
        "sk": ("Podpora", "Podpora Plan&Ride", "Ako nahlásiť chybu, navrhnúť funkciu a kontakt."),
        "en": ("Support", "Plan&Ride support", "How to report a bug, suggest a feature, and contact us."),
    }),
    "privacy": ("privacy", {
        "sk": ("Súkromie", "Zásady ochrany súkromia Plan&Ride", "Čo aplikácia Plan&Ride posiela kam a vaše práva."),
        "en": ("Privacy", "Plan&Ride privacy policy", "What the Plan&Ride app sends where, and your rights."),
    }),
    # 1.61.0: the open day phones' QR code (not in the menu or the footer).
    "openday": ("den", {
        "sk": ("Deň otvorených dverí", "Plan&Ride: ďakujeme, že ste si ho vyskúšali", "Stiahnite si Plan&Ride do Androidu alebo ho otvorte na iPhone."),
        "en": ("Open day", "Plan&Ride: thanks for trying it", "Get Plan&Ride on Android or open it on an iPhone."),
    }),
    # 1.55.0: linked from the footer only, not the main menu.
    "sources": ("sources", {
        "sk": ("Zdroje údajov", "Zdroje údajov Plan&Ride", "Otvorené údaje, ktoré Plan&Ride používa, a ich licencie."),
        "en": ("Data sources", "Plan&Ride data sources", "The open data Plan&Ride uses, and their licences."),
    }),
}
SITE_FOOTER_ONLY = ("sources", "openday")
SITE_LANGS = ("sk", "en")
NOINDEX = {"X-Robots-Tag": "noindex"}
SITE_WORDS = {"sk": {"nav": "Hlavná ponuka", "admin": "Správa", "other": "English"},
              "en": {"nav": "Main menu", "admin": "Admin", "other": "Slovensky"}}


def site_url(name, lang):
    path = SITE_PAGES[name][0]
    return ("/en/" if lang == "en" else "/") + path


def robots_txt():
    # /login and /invite aren't listed: a crawler must be able to fetch them to see their noindex.
    rules = ["User-agent: *", "Disallow: /admin/", "Disallow: /api/", "Disallow: /auth/", "", f"Sitemap: {PUBLIC_URL}/sitemap.xml", ""]
    return "\n".join(rules)


def sitemap_xml():
    urls = "".join(f"<url><loc>{PUBLIC_URL}{site_url(name, lang)}</loc></url>" for name in SITE_PAGES if name != "openday" for lang in SITE_LANGS)
    return f'<?xml version="1.0" encoding="UTF-8"?><urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">{urls}</urlset>'


def site_route(path):
    """(page, lang) for a website path, or None."""
    lang = "sk"
    if path == "/en" or path.startswith("/en/"):
        lang, path = "en", path[3:]
    path = path.strip("/")
    for name, (page_path, _) in SITE_PAGES.items():
        if path == page_path:
            return name, lang
    return None


def site_default(name, lang):
    return (HERE / "site" / f"{name}.{lang}.html").read_text(encoding="utf-8")


def site_source(name, lang):
    with db() as conn:
        row = conn.execute("SELECT html FROM site_pages WHERE name=? AND lang=?", (name, lang)).fetchone()
    return row["html"] if row else site_default(name, lang)


def render_site(name, lang, content=None):
    """A whole page: the shared layout around the page's (edited or default) content."""
    label, title, description = SITE_PAGES[name][1][lang]
    other = "en" if lang == "sk" else "sk"
    current = ' aria-current="page"'
    nav = "".join(
        f'<a href="{site_url(n, lang)}"{current if n == name else ""}>{html.escape(p[1][lang][0])}</a>'
        for n, p in SITE_PAGES.items() if n not in SITE_FOOTER_ONLY
    )
    words = SITE_WORDS[lang]
    values = {
        "lang": lang, "page": name, "title": title, "description": description, "nav": nav, "nav_label": words["nav"],
        "home_url": site_url("home", lang), "url": PUBLIC_URL + site_url(name, lang), "url_sk": PUBLIC_URL + site_url(name, "sk"), "url_en": PUBLIC_URL + site_url(name, "en"),
        "lang_switch": f'<a href="{site_url(name, other)}" hreflang="{other}" lang="{other}">{words["other"]}</a>',
        "admin_label": words["admin"], "year": datetime.now(LOCAL_ZONE).year,
        "sources_url": site_url("sources", lang), "sources_label": SITE_PAGES["sources"][1][lang][0],
        "content": (site_source(name, lang) if content is None else content).replace("%WEB_URL%", html.escape(setting("web_url") or "https://app.par.karafa.net")),
    }
    return render_template("", values, (HERE / "site" / "layout.html").read_text(encoding="utf-8"))


# ------------------------------------------------------------------ community delays

def aggregate_delay(reports, now_s):
    """
    Community delay for one trip from its reports (dicts with delay_s, created_at, reporter).
    Latest report per reporter counts, weighted by age (half-life), after dropping outliers
    more than 5 min away from the median when there are 3+ reporters.
    """
    latest = {}
    for r in sorted(reports, key=lambda r: r["created_at"]):
        if now_s - r["created_at"] <= COMMUNITY_WINDOW_S:
            latest[r["reporter"]] = r
    rows = list(latest.values())
    if not rows:
        return None
    delays = sorted(r["delay_s"] for r in rows)
    median = delays[len(delays) // 2]
    if len(rows) >= 3:
        rows = [r for r in rows if abs(r["delay_s"] - median) <= 300] or rows
    weights = [0.5 ** ((now_s - r["created_at"]) / COMMUNITY_HALF_LIFE_S) for r in rows]
    delay = sum(w * r["delay_s"] for w, r in zip(weights, rows)) / sum(weights)
    newest = max(rows, key=lambda r: r["created_at"])
    return {
        "delaySeconds": int(round(delay)),
        "reporters": len(rows),
        "updatedAt": newest["created_at"] * 1000,
        "lastStopIndex": newest.get("stop_index"),
        "lastStopName": newest.get("stop_name"),
    }


# ------------------------------------------------------------------ live dashboard (Server-Sent Events)

_listeners = set()
_listeners_lock = threading.Lock()
MAX_LISTENERS = 20  # open dashboards; each holds a thread


# 2.0.0: open dashboards hold their event stream at the Rust server (in front); it hears of changes made here through
# POST /internal/publish (loopback only, with this key).
INTERNAL_KEY = ENV("HUB_INTERNAL_KEY", "")
RS_URL = ENV("HUB_RS_URL", "http://127.0.0.1:8080")


def publish(kind):
    """Tell open dashboards that "bugs" or "community" changed; they reload that view."""
    with _listeners_lock:
        for q in _listeners:
            try:
                q.put_nowait(kind)
            except queue.Full:
                pass
    if INTERNAL_KEY:
        threading.Thread(target=_tell_rust, args=(kind,), daemon=True).start()


def _tell_rust(kind):
    try:
        urllib.request.urlopen(urllib.request.Request(RS_URL + "/internal/publish", kind.encode(), {
            "X-Internal-Key": INTERNAL_KEY, "Content-Type": "text/plain"}), timeout=5).close()
    except Exception as error:  # noqa: BLE001 - the Rust server restarting: the dashboards reload on their next event
        print(f"[emhub] publish {kind}: {error}", flush=True)


def local_day_range(day):
    """[start, end) epoch seconds of a YYYY-MM-DD day in Slovakia, or None."""
    try:
        start = datetime.combine(date.fromisoformat(day), datetime.min.time(), LOCAL_ZONE).timestamp()
    except (TypeError, ValueError):
        return None
    return int(start), int(start) + 86400


def trip_run(trip_key):
    """
    (the same trip on any day, its date) from a community key, or None. Keys are
    "sadzv|lineId|trip|YYYY-MM-DD|line" or "line|first stop|first departure epoch ms".
    """
    parts = trip_key.split("|")
    if parts[0] == "sadzv" and len(parts) >= 5:
        return "|".join(parts[:3] + parts[4:]), parts[3]
    if len(parts) >= 3 and parts[-1].isdigit():
        start = datetime.fromtimestamp(int(parts[-1]) / 1000, LOCAL_ZONE)
        return "|".join(parts[:-1]) + start.strftime("|%H:%M"), start.date().isoformat()
    return None


def day_type(day):
    # ponytail: public holidays count as workdays; add a holiday list if their runs skew predictions.
    weekday = date.fromisoformat(day).weekday()
    return "saturday" if weekday == 5 else "sunday" if weekday == 6 else "workday"


def history_reports(conn, trip_key):
    """This trip's reports on its last HISTORY_RUNS runs on the same kind of day, today's left out:
    {date: [(delay s, exact, stop index)]}, newest first."""
    run = trip_run(trip_key)
    if not run:
        return {}
    trip, day = run
    kind = day_type(day)
    parts = trip_key.split("|")
    prefix = "|".join(parts[:3] if parts[0] == "sadzv" else parts[:-1]) + "|"
    runs = {}
    # 1.68.0: a range on the trip_key index; LIKE scanned every report of the last HISTORY_DAYS (20 ms of each plan)
    for key, delay_s, report_kind, stop_index in conn.execute(
        """SELECT trip_key, delay_s, kind, stop_index FROM community_reports WHERE trip_key >= ? AND trip_key < ? AND created_at>=?
           AND reporter NOT IN (SELECT reporter FROM blocked_reporters)""",
        (prefix, prefix[:-1] + "}", now() - HISTORY_DAYS * 86400),
    ):
        other = trip_run(key)
        if other and other[0] == trip and other[1] != day and day_type(other[1]) == kind:
            runs.setdefault(other[1], []).append((delay_s, report_kind in EXACT_KINDS, stop_index))
    return dict(sorted(runs.items(), reverse=True)[:HISTORY_RUNS])


def run_delay(reports):
    """One run's (or one stop's) delay: the exact departure moments when there are some, else every report."""
    return statistics.median([x for x, exact, _ in reports if exact] or [x for x, _, _ in reports])


def history_runs(conn, trip_key):
    """This trip's delay on each of its last runs on the same kind of day, {date: seconds}, today's left out."""
    return {d: run_delay(r) for d, r in history_reports(conn, trip_key).items()}


def history_by_stop(runs):
    """
    How late the bus usually is at each stop of the trip (index = stop number), from the runs' reports there: a stop
    with reports on at least HISTORY_MIN_RUNS runs counts; one between two such stops is in between them, before the
    first or after the last the same as it. [] when no stop has enough.
    """
    per_stop = {}
    for reports in runs.values():
        at = {}
        for r in reports:
            if r[2] is not None and r[2] >= 0:
                at.setdefault(r[2], []).append(r)
        for i, rs in at.items():
            per_stop.setdefault(i, []).append(run_delay(rs))
    known = {i: statistics.median(v) for i, v in per_stop.items() if len(v) >= HISTORY_MIN_RUNS}
    if not known:
        return []
    keys = sorted(known)
    out = []
    for i in range(keys[-1] + 1):
        before = max((k for k in keys if k <= i), default=None)
        after = min((k for k in keys if k >= i), default=None)
        if before is None or after is None or before == after:
            out.append(int(known[before if before is not None else after]))
        else:
            out.append(int(known[before] + (known[after] - known[before]) * (i - before) / (after - before)))
    return out


def transfer_odds(conn, arriving_key, leaving_key, slack_s):
    """
    2.17.0: how often a change worked on earlier days: the first bus's delay against the next one's (its usual delay
    when it has no report that day) and the time between them. {"worked", "runs"}, or None with too few runs.
    """
    arriving = history_runs(conn, arriving_key)
    if len(arriving) < HISTORY_MIN_RUNS:
        return None
    leaving = history_runs(conn, leaving_key)
    usual = statistics.median(leaving.values()) if leaving else 0
    return {"worked": sum(a - leaving.get(d, usual) <= slack_s for d, a in arriving.items()), "runs": len(arriving)}


def crowd_now(conn, trip_key):
    """How full the bus is from riders on it: the newest report in the last 20 min, {"level": 1-3, "minutesAgo"}."""
    row = conn.execute("""SELECT level, created_at FROM crowd_reports WHERE trip_key=? AND created_at>=?
                          AND reporter NOT IN (SELECT reporter FROM blocked_reporters) ORDER BY created_at DESC LIMIT 1""",
                       (trip_key, now() - 20 * 60)).fetchone()
    return {"level": row["level"], "minutesAgo": (now() - row["created_at"]) // 60} if row else None


def trip_history(conn, trip_key):
    """How late this trip usually is: its last runs on the same kind of day, today's run left out."""
    reports = history_reports(conn, trip_key)
    if len(reports) < HISTORY_MIN_RUNS:
        return None
    recent = [run_delay(r) for r in reports.values()]
    return {
        "delaySeconds": int(statistics.median(recent)),  # the whole trip (apps before 2.17.2)
        "runs": len(recent),
        "lateRuns": sum(d >= HISTORY_LATE_S for d in recent),
        "dayType": day_type(trip_run(trip_key)[1]),
        # 2.17.2: at each stop, so the apps can say how late it usually is where the bus is now
        "byStop": history_by_stop(reports),
    }


def trip_delay(conn, trip_key):
    """Riders' phones on the bus (last 3 min) beat everything; otherwise all reports (45 min)."""
    rows = [dict(r) for r in conn.execute(
        """SELECT delay_s, created_at, reporter, stop_index, stop_name, kind FROM community_reports
           WHERE trip_key=? AND created_at>=? AND reporter NOT IN (SELECT reporter FROM blocked_reporters)""",
        (trip_key, now() - COMMUNITY_WINDOW_S),
    )]
    gps = [r for r in rows if r["kind"] in PHONE_KINDS and now() - r["created_at"] <= GPS_WINDOW_S]
    used = gps or rows
    result = aggregate_delay(used, now())
    if result:
        # "gps" when what it's made of came from phones on the bus (automatic mode), also once those reports are
        # older than 3 minutes (the bus between two far-apart stops); "riders" only when taps are in it. The apps
        # still rank it first only while it's fresh (they check updatedAt).
        result["source"] = "gps" if all(r["kind"] in PHONE_KINDS for r in used) else "riders"
    return result


def community_delay(key):
    """GET community/delay: riders' delay of a trip now, how late it usually is, how full it is."""
    with db() as conn:
        delay = trip_delay(conn, key)
        # EM-0093: nobody on this part of the bus yet, but riders who got on earlier (it went on as this trip).
        for other in ([] if delay or timetable.current is None else timetable.current.same_bus_keys(key)):
            delay = trip_delay(conn, other)
            if delay:
                break
        return {"trip": key, "delay": delay, "history": trip_history(conn, key), "crowd": crowd_now(conn, key)}


# ------------------------------------------------------------------ OIDC (Authentik)

_discovery = {}


def oidc_enabled():
    return bool(setting("oidc_issuer") and setting("oidc_client_id"))


WELL_KNOWN = "/.well-known/openid-configuration"


def normalize_issuer(value):
    """Accept the issuer or the full "OpenID Configuration URL" Authentik shows."""
    value = value.strip()
    if value.endswith(WELL_KNOWN):
        value = value[: -len(WELL_KNOWN)]
    return value.rstrip("/") + "/" if value else ""


class ProviderError(Exception):
    """Authentik (or the proxy in front of it) answered with something unusable."""


def http_json(url, data=None, headers=None):
    """Outgoing JSON request. Sends our own User-Agent: Cloudflare in front of Authentik
    answers 403 to Python's default "Python-urllib"."""
    request = urllib.request.Request(url, data=data, headers={
        "User-Agent": f"emhub/{VERSION} (+{PUBLIC_URL})", "Accept": "application/json", **(headers or {})})
    try:
        with urllib.request.urlopen(request, timeout=10) as res:
            return json.load(res)
    except urllib.error.HTTPError as error:
        detail = error.read(300).decode("utf-8", "replace").strip()
        raise ProviderError(f"{url} answered HTTP {error.code}" + (f": {detail}" if detail else "")) from error
    except urllib.error.URLError as error:
        raise ProviderError(f"Couldn't reach {url}: {error.reason}") from error
    except (json.JSONDecodeError, UnicodeDecodeError) as error:
        raise ProviderError(f"{url} didn't return JSON") from error


def oidc_config():
    if not _discovery:
        config = http_json(normalize_issuer(setting("oidc_issuer")).rstrip("/") + WELL_KNOWN)
        missing = [k for k in ("authorization_endpoint", "token_endpoint", "userinfo_endpoint") if not config.get(k)]
        if missing:
            raise ProviderError("The OpenID configuration has no " + ", ".join(missing))
        _discovery.update(config)
    return _discovery


def b64url(raw):
    return base64.urlsafe_b64encode(raw).rstrip(b"=").decode()


def oidc_redirect_uri():
    return PUBLIC_URL + "/auth/oidc/callback"


def oidc_exchange(code, verifier):
    """Code -> tokens -> userinfo. Userinfo comes straight from the provider over TLS,
    so the id_token signature does not need checking here (OIDC Core 3.1.3.7)."""
    config = oidc_config()
    form = urllib.parse.urlencode({
        "grant_type": "authorization_code",
        "code": code,
        "redirect_uri": oidc_redirect_uri(),
        "client_id": setting("oidc_client_id"),
        "client_secret": setting("oidc_client_secret"),
        "code_verifier": verifier,
    }).encode()
    tokens = http_json(config["token_endpoint"], data=form)
    if not tokens.get("access_token"):
        raise ProviderError("The token response had no access token")
    info = http_json(config["userinfo_endpoint"], headers={"Authorization": "Bearer " + tokens["access_token"]})
    if not info.get("sub"):
        raise ProviderError("The userinfo response had no user id (sub); add the openid scope to the provider")
    return info


# ------------------------------------------------------------------ HTTP

def clean(value, limit):
    return str(value or "").strip()[:limit]


def one_line(value, limit):
    """Titles and names end up in email headers: no line breaks or control characters."""
    return re.sub(r"[\x00-\x1f\x7f]+", " ", clean(value, limit)).strip()


# Dashboard pages: scripts and styles are inline, fonts come from Google, the only other
# requests go back to emhub itself. Blocks injected external scripts and data leaving.
CSP = ("default-src 'self'; script-src 'self' 'unsafe-inline'; style-src 'self' 'unsafe-inline' https://fonts.googleapis.com; "
       "font-src https://fonts.gstatic.com; img-src 'self' data:; connect-src 'self'; frame-src 'self'; "
       "frame-ancestors 'none'; base-uri 'none'; form-action 'self'; object-src 'none'")
# The dashboard also has the map: Leaflet from unpkg (pinned, with its hash) and OpenStreetMap's tiles.
CSP_DASHBOARD = CSP.replace("script-src 'self' 'unsafe-inline'", "script-src 'self' 'unsafe-inline' https://unpkg.com") \
    .replace("style-src 'self' 'unsafe-inline'", "style-src 'self' 'unsafe-inline' https://unpkg.com") \
    .replace("img-src 'self' data:", "img-src 'self' data: https://tile.openstreetmap.org https://unpkg.com")


def trusted_proxy(address):
    """cloudflared and the web server reach emhub over the LAN or loopback."""
    try:
        ip = ipaddress.ip_address(address)
    except ValueError:
        return False
    return ip.is_private or ip.is_loopback


EMAIL_RE = re.compile(r"^[^@\s]+@[^@\s]+\.[^@\s]+$")


# ------------------------------------------------------------------ timetable API (app, web, dashboard)

def gtfs_feeds():
    return [f.strip() for f in setting("gtfs_feeds").split(",") if f.strip()]


def when_param(value):
    """Epoch seconds, or a local ISO time ("2026-09-30T07:00"); empty = now."""
    if not value:
        return now()
    if re.fullmatch(r"\d{9,11}", value):
        return int(value)
    moment = datetime.fromisoformat(value)
    return int((moment if moment.tzinfo else moment.replace(tzinfo=LOCAL_ZONE)).timestamp())


def walk_leg(a, b, at_ms, arriving):
    """A walk between two stops 30 m or more apart (planner leg format), ending at at_ms (arriving) or
    starting then; None when they are the same place."""
    if a.get("lat") is None or b.get("lat") is None or a.get("name") == b.get("name"):
        return None  # the same stop (its platforms can be some way apart)
    d = timetable.meters(a["lat"], a["lon"], b["lat"], b["lon"])
    if d < 30:
        return None
    ms = (int(d / timetable.WALK_SPEED) + 60) * 1000
    start = at_ms - ms if arriving else at_ms
    return {"type": "walk", "from": {k: a[k] for k in ("id", "name", "lat", "lon") if k in a},
            "to": {k: b[k] for k in ("id", "name", "lat", "lon") if k in b}, "departure": start, "arrival": start + ms}


def add_transfer_odds(t, journeys):
    """2.17.0: each change gets how often it worked on earlier days ("transfer": {"worked", "runs"}), when known."""
    def key(leg):
        try:
            feed, rest = leg["tripId"].split(":", 1)
            tid, day = rest.rsplit(":", 1)
            index = t.trip_index[(feed, tid)]
            keys = t.community_keys(index, datetime.strptime(day, "%Y%m%d").date())
            return keys[-1]  # the sadzv key when it's a city bus (riders report under it), else the timetable one
        except (KeyError, ValueError, AttributeError):
            return None
    with db() as conn:
        for journey in journeys:
            legs = [leg for leg in journey["legs"] if leg.get("type") == "trip" and leg.get("tripId")]
            for a, b in zip(legs, legs[1:]):
                ka, kb = key(a), key(b)
                if ka and kb:
                    odds = transfer_odds(conn, ka, kb, (b["departure"] - a["arrival"]) // 1000)
                    if odds:
                        b["transfer"] = odds


# "Arrive by": how far before the wanted arrival connections are searched.
ARRIVE_WINDOW_S = 4 * 3600


def merge_live(journeys, live):
    """Timetable and live (sadzv) connections by departure; the live copy of the same bus wins, it can be followed live."""
    def same_bus(j, leg):
        legs = [x for x in j["legs"] if x["type"] == "trip"]
        a, b = (legs[0]["line"], leg["line"]) if legs else ("", "")
        return len(legs) == 1 and abs(legs[0]["departure"] - leg["departure"]) <= 60_000 and \
            (a == b or a.endswith(b) or b.endswith(a))
    bus = lambda j: next(x for x in j["legs"] if x["type"] == "trip")  # noqa: E731 - a live one may start with a walk
    kept = [j for j in journeys if not any(same_bus(j, bus(l)) for l in live)]
    # EM-0088: sadzv can list one bus twice (its stop has two entries): one card per set of buses ridden.
    out, seen = [], set()
    for j in sorted(kept + live, key=lambda j: (j["departure"], j["arrival"])):
        key = tuple((x["line"], x["departure"], x["arrival"]) for x in j["legs"] if x["type"] == "trip")
        if key not in seen:
            seen.add(key)
            out.append(j)
    return out


SEARCH_STATS_DAYS = 90


def count_search(route, query, status, body):
    """
    What riders search, counted per day (1.50.0): each pair of stops a connection was asked for and how often nothing
    was found, and stop names typed that matched no stop. Only counts: no rider, device, address or time of day.
    The apps' searches ahead (pre=1) aren't a rider asking, so they don't count. Never fails a search.
    """
    try:
        if status != 200 or query.get("pre"):
            return
        if route == "plan":
            row = ("route", body["from"]["id"], body["to"]["id"], int(not body["connections"]))
        elif route == "stops" and not body["stops"] and 4 <= len((query.get("q") or "").strip()) <= 40:
            row = ("stop", " ".join(timetable.fold(query["q"])), "", 1)
        else:
            return
        with db() as conn:
            conn.execute("""INSERT INTO search_stats(day, kind, a, b, n, empty) VALUES (?,?,?,?,1,?)
                            ON CONFLICT(day, kind, a, b) DO UPDATE SET n=n+1, empty=empty+excluded.empty""",
                         (datetime.now(LOCAL_ZONE).date().isoformat(), *row))
    except Exception:  # noqa: BLE001
        traceback.print_exc()


def search_stats(days):
    """The dashboard's view of count_search: the last `days` days, most searched first."""
    t = timetable.current
    since = (datetime.now(LOCAL_ZONE).date() - timedelta(days=days - 1)).isoformat()
    name = lambda sid: t.names[t.by_id[sid]] if t and sid in t.by_id else sid  # noqa: E731
    with db() as conn:
        routes = [{"from": name(r["a"]), "to": name(r["b"]), "searches": r["n"], "empty": r["e"]} for r in conn.execute(
            "SELECT a, b, SUM(n) n, SUM(empty) e FROM search_stats WHERE kind='route' AND day>=? GROUP BY a, b ORDER BY n DESC LIMIT 400",
            (since,))]
        stops = [{"text": r["a"], "searches": r["n"]} for r in conn.execute(
            "SELECT a, SUM(n) n FROM search_stats WHERE kind='stop' AND day>=? GROUP BY a ORDER BY n DESC LIMIT 40", (since,))]
        per_day = [{"day": r["day"], "searches": r["n"], "empty": r["e"]} for r in conn.execute(
            "SELECT day, SUM(n) n, SUM(empty) e FROM search_stats WHERE kind='route' AND day>=? GROUP BY day ORDER BY day", (since,))]
    places = {}
    for r in routes:
        for end in ("from", "to"):
            places[r[end]] = places.get(r[end], 0) + r["searches"]
    return {"days": days, "perDay": per_day, "routes": routes[:40],
            "empty": sorted((r for r in routes if r["empty"]), key=lambda r: -r["empty"])[:40],
            "stops": [{"name": k, "searches": v} for k, v in sorted(places.items(), key=lambda kv: -kv[1])[:40]],
            "notFound": stops}


def timetable_query(route, query):
    """(HTTP status, body) for GET timetable/<route>."""
    t = timetable.current
    if t is None:
        return 503, {"error": "Timetable is loading, try again in a minute"}
    limit = lambda default, top: max(1, min(top, int(query.get("n") or default)))  # noqa: E731
    # 1.57.0: "modes" (bus,city,rail) from apps that know trains and towns; without it the answers stay as before.
    groups, new_app = timetable.parse_groups(query.get("modes")), "modes" in query
    if route == "stops":
        if query.get("q"):
            return 200, {"stops": t.search(query["q"], limit(18, 50), groups, towns=new_app)}
        if query.get("lat") and query.get("lon"):
            return 200, {"stops": t.near(float(query["lat"]), float(query["lon"]), min(2000, int(query.get("radius") or 300)),
                                         limit(10, 50), groups)}
        return 400, {"error": "q or lat and lon are required"}
    if route == "departures":
        if query.get("stop"):
            ids = query["stop"].split(",")
            stations = [s for i in ids for s in (t.resolve_many(i) if i.startswith("town:") else [t.by_id.get(i)]) if s is not None]
        elif query.get("lat") and query.get("lon"):
            radius = min(1000, int(query.get("radius") or 150))
            stations = [t.by_id[s["id"]] for s in t.near(float(query["lat"]), float(query["lon"]), radius, 20, groups)]
        else:
            return 400, {"error": "stop or lat and lon are required"}
        exclude = {f for f in (query.get("exclude") or "").split(",") if f}
        return 200, {"departures": t.departures(stations, when_param(query.get("time")), limit(30, 200), exclude,
                                                ending=query.get("ending") in ("1", "true"), groups=groups),
                     "stops": [t.station_json(s) for s in stations]}
    if route == "weather":
        try:
            lat, lon = float(query.get("lat")), float(query.get("lon"))
        except (TypeError, ValueError):
            return 400, {"error": "lat and lon are required"}
        if not (47 < lat < 51 and 16 < lon < 23.5):
            return 400, {"error": "That place is outside Slovakia"}
        result = weather_at(lat, lon)
        return (200, result) if result else (502, {"error": "No weather right now"})
    if route == "offline":
        return 200, {"version": int(t.built), "regions": [{"id": k, "name": v[0], "bbox": v[1]} for k, v in OFFLINE_REGIONS.items()]}
    if route == "offline/region":
        rid = query.get("id")
        if rid not in OFFLINE_REGIONS:
            return 404, {"error": "No such region"}
        return 200, offline_region(t, rid, rail=query.get("rail") in ("1", "true"))
    if route == "drive":
        # EM-0072: the drive from about where the rider is to their stop, along the roads at their speeds (OSRM's car
        # profile: town streets, 90 km/h roads, 130 km/h motorways). The apps send their position rounded to ~100 m.
        try:
            a = tuple(round(float(x), 3) for x in (query.get("from") or "").split(",")[:2])
            b = tuple(round(float(x), 4) for x in (query.get("to") or "").split(",")[:2])
        except ValueError:
            a = b = ()
        if len(a) != 2 or len(b) != 2 or not all(47 < p[0] < 51 and 16 < p[1] < 23.5 for p in (a, b)):
            return 400, {"error": "from and to: lat,lon in Slovakia"}
        seconds = drive_seconds(a, b)
        return (200, {"seconds": seconds}) if seconds is not None else (502, {"error": "No route by car"})
    if route == "path":
        # EM-0064: the roads between a trip's stops for the apps' maps, as drawn or snapped in the dashboard. Stops come
        # as positions (a live S.A.D. bus doesn't know the timetable's stations): of the stations near each, a pair with
        # a road trace between them. A hop without one is [] (a straight line).
        try:
            stops = [tuple(float(x) for x in p.split(",")[:2]) for p in (query.get("stops") or "").split(";") if p][:80]
        except ValueError:
            return 400, {"error": "stops: lat,lon;lat,lon;..."}
        traces = timetable.edits["segments"]
        # EM-0119: train stations too (near() leaves them out for apps from before trains), so a train follows the railway.
        near = [[s["id"] for s in t.near(lat, lon, 300, 5, timetable.GROUPS)] for lat, lon in stops]
        return 200, {"hops": [next((traces[f"{x}>{y}"] for x in a for y in b if f"{x}>{y}" in traces), [])
                              for a, b in zip(near, near[1:])]}
    if route == "bus":
        # 1.52.0: the apps read sadzv themselves and ask here when its bus position is old or it doesn't answer
        try:
            line_id, number = int(query.get("lineId") or 0), int(query.get("trip") or 0)
        except ValueError:
            return 400, {"error": "lineId and trip are numbers"}
        bus = t.city_bus(line_id, number, int(time.time()), sadzv.vehicles()) if line_id else None
        # 1.68.0: "checked": a city trip of today, whose number emHUB checked against the bus's start and place. The app
        # then takes this answer over sadzv's bus under that number (null = that bus runs another trip or none is known).
        return 200, {"bus": bus, "checked": bool(line_id) and t.city_trip(line_id, number), "at": now()}
    if route == "trip":
        trip = t.trip(query.get("id") or "") if re.fullmatch(r"[^:]+:.+:\d{8}", query.get("id") or "") else None
        return (200, trip) if trip else (404, {"error": "No such trip"})
    if route == "plan":
        # 1.57.0: "from"/"to" may be a town ("town:zvolen"): its main bus and train station.
        origins, targets = t.resolve_many(query.get("from") or ""), t.resolve_many(query.get("to") or "")
        if not origins or not targets:
            return 404, {"error": "Stop not found", "from": bool(origins), "to": bool(targets)}
        origin, target = origins[0], targets[0]
        when, count = when_param(query.get("time")), limit(5, 10)
        # EM-0053, "arrive by": `time` is when the rider wants to be there. Connections are searched from a few hours
        # before it and only those arriving in time are kept: the ones that leave latest.
        arrive_by = when if query.get("arrive") in ("1", "true") else None
        if arrive_by is not None:
            when = arrive_by - ARRIVE_WINDOW_S
        found = count * 4 if arrive_by is not None else count
        # SAD Zvolen's live data is asked at the same time as the timetable is searched (about 1 s each).
        a = (t.lat[origin], t.lon[origin]) if t.lat[origin] is not None else sadzv.locate(t.names[origin], t.town_center(origin))
        b = (t.lat[target], t.lon[target]) if t.lat[target] is not None else sadzv.locate(t.names[target], t.town_center(target))
        name_of = lambda lat, lon: next((s["name"] for s in t.near(lat, lon, 120, 1)), None)  # noqa: E731
        live_job = LIVE_POOL.submit(sadzv.journeys, a, b, when, found, name_of) if a and b and "city" in groups else None
        # change: the rider's least time between two buses in minutes (app setting; 0 = any), 1 by default.
        raw = str(query.get("change") or "")
        change = min(30, int(raw)) * 60 if raw.isdigit() else timetable.CHANGE_S
        journeys = t.plan_many(origins, targets, when, found, query.get("direct") in ("1", "true"), change,
                               walk_start=query.get("walkstart") not in ("0", "false"), groups=groups,
                               walk_end=query.get("walkend") not in ("0", "false"))
        if live_job:
            # City buses aren't in the open timetables: SAD Zvolen's live data adds its direct buses.
            live = live_job.result()
            for j in live:
                # sadzv counts stops up to 250 m away as the searched ones: when the bus really leaves from (or
                # gets to) another stop nearby, say so with a short walk instead of renaming it (EM-0024).
                bus = j["legs"][0]
                before = walk_leg(t.station_json(origin), bus["from"], bus["departure"], arriving=True)
                after = walk_leg(bus["to"], t.station_json(target), bus["arrival"], arriving=False)
                j["legs"] = [leg for leg in (before, bus, after) if leg]
                j["departure"], j["arrival"] = j["legs"][0]["departure"], j["legs"][-1]["arrival"]
            journeys = merge_live(journeys, live)
        if arrive_by is not None:
            journeys = [j for j in journeys if j["arrival"] <= arrive_by * 1000][-count:]
        journeys = journeys[:count]
        add_transfer_odds(t, journeys)
        add_tariffs(journeys)
        end = lambda value, s: t.town_json(value[5:].replace("-", " ")) if str(value).startswith("town:") else t.station_json(s)  # noqa: E731
        return 200, {"from": end(query.get("from") or "", origin), "to": end(query.get("to") or "", target), "connections": journeys}
    return 404, {"error": "Not found"}


PLAN_CACHE_S = 15
_plans, _plans_lock = {}, threading.Lock()  # query -> (until, Future of (status, body))


def plan_answer(route, query):
    """
    timetable_query for plan, an answer kept 15 s (1.68.0): the same search asked again (the app's search ahead, pre=1,
    then the rider's own; phones at one stop) is searched once, and those asking at once wait for that one search.
    Without a time, "now" counts in 15 s steps. Nothing may change the answer it returns: others get the same one.
    """
    key = tuple(sorted((k, v) for k, v in query.items() if k != "pre"))
    if "time" not in query:
        key += (("now", int(time.time()) // PLAN_CACHE_S),)
    with _plans_lock:
        hit = _plans.get(key)
        mine = not hit or hit[0] < time.time()
        if mine:
            if len(_plans) > 500:
                for k in [k for k, v in _plans.items() if v[0] < time.time()]:
                    del _plans[k]
            hit = _plans[key] = (time.time() + PLAN_CACHE_S, concurrent.futures.Future())
    if mine:
        try:
            hit[1].set_result(timetable_query(route, query))
        except BaseException as error:  # noqa: BLE001
            hit[1].set_exception(error)
            with _plans_lock:
                _plans.pop(key, None)
    return hit[1].result(timeout=120)


class Handler(BaseHTTPRequestHandler):
    server_version = "emhub/" + VERSION
    protocol_version = "HTTP/1.1"
    timeout = 60  # idle keep-alive connections don't hold a thread forever

    # ---- plumbing

    def log_message(self, fmt, *args):
        if fmt.startswith("Request timed out"):
            return  # idle keep-alive connection closed by our timeout; normal
        print(f"[emhub] {self.client_ip()} {fmt % args}", flush=True)

    def client_ip(self):
        # cloudflared sets CF-Connecting-IP; only trust it when the hop itself is local/LAN.
        direct = self.client_address[0]
        forwarded = self.headers.get("CF-Connecting-IP") or self.headers.get("X-Forwarded-For", "").split(",")[0].strip()
        if forwarded and trusted_proxy(direct):
            return forwarded
        return direct

    def send(self, status, body=b"", content_type="application/json", headers=None):
        self._status = status
        hook = self.__dict__.pop("_before_send", None)
        if hook and status < 400:
            hook()
        if isinstance(body, (dict, list)):
            body = json.dumps(body).encode()
        elif isinstance(body, str):
            body = body.encode()
        self.send_response(status)
        self.send_header("Content-Type", content_type + ("; charset=utf-8" if "json" in content_type or "html" in content_type else ""))
        self.send_header("Content-Length", str(len(body)))
        self.send_header("X-Content-Type-Options", "nosniff")
        self.send_header("Referrer-Policy", "same-origin")
        if content_type == "text/html":
            self.send_header("X-Frame-Options", "DENY")
            self.send_header("Cache-Control", "no-store")
            self.send_header("Content-Security-Policy", (headers or {}).pop("Content-Security-Policy", CSP))
        if SECURE_COOKIES:
            self.send_header("Strict-Transport-Security", "max-age=31536000")
        for key, value in (headers or {}).items():
            if isinstance(value, list):
                for v in value:
                    self.send_header(key, v)
            else:
                self.send_header(key, value)
        self.end_headers()
        self._sent_at = time.monotonic()  # from here on it's the network: the Server page shows it apart
        if self.command != "HEAD":
            self.wfile.write(body)

    def redirect(self, location, cookies=None):
        self.send(HTTPStatus.SEE_OTHER, b"", "text/plain", {"Location": location, "Set-Cookie": cookies or []})

    def error(self, status, message, cors=False):
        self.send(status, {"error": message}, headers=self.cors() if cors else None)

    MAX_BODY = 20_000_000
    MAX_BODY_BUGS = 90_000_000  # a bug report may carry a few photos and a video (50 MB, base64)

    def read_body(self, limit=1_000_000):
        """The body dispatch() already read (every request's body is always consumed)."""
        if len(self._raw) > limit:
            raise ValueError("Request too large")
        return self._raw

    def json_body(self, limit=1_000_000):
        if hasattr(self, "_json"):
            return self._json
        raw = self.read_body(limit)
        data = json.loads(raw or b"{}")
        self._json = data
        if not isinstance(data, dict):
            raise ValueError("Expected a JSON object")
        return data

    def cors(self):
        return {
            "Access-Control-Allow-Origin": "*",
            "Access-Control-Allow-Headers": "Content-Type, X-App-Key",
            "Access-Control-Allow-Methods": "GET, POST, OPTIONS",
            "Access-Control-Max-Age": "86400",
        }

    def cookies(self):
        jar = {}
        for part in (self.headers.get("Cookie") or "").split(";"):
            if "=" in part:
                k, v = part.strip().split("=", 1)
                jar[k] = v
        return jar

    def current_user(self):
        token = self.cookies().get("hub_session")
        if not token:
            return None
        with db() as conn:
            row = conn.execute(
                """SELECT users.* FROM sessions JOIN users ON users.id=sessions.user_id
                   WHERE token_hash=? AND expires_at>?""",
                (token_hash(token), now()),
            ).fetchone()
        return dict(row) if row else None

    def static(self, name, content_type="text/html", headers=None):
        self.send(200, (HERE / "static" / name).read_bytes(), content_type, headers)

    # ---- routing

    def do_OPTIONS(self):
        self.send(204, b"", "text/plain", self.cors())

    def do_HEAD(self):
        self.do_GET()

    def do_GET(self):
        self.dispatch("GET")

    def do_POST(self):
        self.dispatch("POST")

    def dispatch(self, method):
        started = self._sent_at = time.monotonic()
        try:
            self.route(method)
        finally:
            stream = "Upgrade" in self.headers or "text/event-stream" in (self.headers.get("Accept") or "")
            # Only answered routes: unknown ones (401/404) would let anyone grow the table.
            if not stream and (self._status < 400 or self._status >= 500):
                end = time.monotonic()
                ms, sending = (end - started) * 1000, (end - max(started, self._sent_at)) * 1000
                t = timings.setdefault(route_group(urllib.parse.urlsplit(self.path).path), [0, 0.0, 0.0, 0.0])
                t[0] += 1
                t[1] += ms
                t[2] = max(t[2], ms)
                t[3] += sending
                version = (self.headers.get("X-App-Version") or "")[:40]
                if version and (version in app_versions or len(app_versions) < 50):
                    app_versions[version] = app_versions.get(version, 0) + 1

    def route(self, method):
        self.__dict__.pop("_json", None)  # one connection serves many requests: never another request's body
        self.__dict__.pop("_before_send", None)
        self._status = 500
        url = urllib.parse.urlsplit(self.path)
        path, query = url.path, dict(urllib.parse.parse_qsl(url.query))
        # Read the whole body up front, even when a handler ignores it: on a keep-alive
        # connection unread bytes would become the start of the next request ("{}GET").
        length = int(self.headers.get("Content-Length") or 0)
        if length > (self.MAX_BODY_BUGS if path == "/api/v1/bugs" else self.MAX_BODY):
            self.close_connection = True
            return self.error(413, "Request too large", cors=path.startswith("/api/"))
        self._raw = self.rfile.read(length) if length > 0 else b""
        try:
            if path in ("/internal/bug-mails", "/internal/mail", "/internal/reload") and method == "POST":
                # 2.0.0: the Rust server saved something and asks for its mails, or for what Python keeps in memory to
                # be read again (only it has the key).
                given = self.headers.get("X-Internal-Key") or ""
                if len(INTERNAL_KEY) < 32 or not hmac.compare_digest(given.encode(), INTERNAL_KEY.encode()):
                    return self.error(404, "Not found")
                return self.internal(path, self.json_body())
            if path.startswith("/api/v1/"):
                return self.public_api(method, path[len("/api/v1/"):], query)
            if path.startswith("/admin/api/"):
                route_ = path[len("/admin/api/"):]
                who = self.current_user()
                if method == "POST" and who:
                    targets, body, tab = [], {}, self.headers.get("X-Map-Tab") or ""
                    if route_.startswith("map/"):
                        try:
                            body = self.json_body()
                            targets = history_targets(route_[4:], body)
                        except ValueError:
                            targets = []
                    # Routing takes its time and gives everyone the same answer: it runs beside the others (it locks
                    # only its own writes). Every other map save is one at a time.
                    routing = route_ == "map/snap" and not body.get("force")
                    if route_.startswith("map/") and not routing:
                        with _map_lock:
                            other = map_conflict(tab, targets)
                            if other:
                                return self.send(409, {"error": f"{other} changed this a moment ago. It is shown again as it is now: "
                                                                "check it and save again.", "conflict": True})
                            return self.signed_post(who, route_, query, targets, tab)
                    return self.signed_post(who, route_, query, targets, tab)
                return self.admin_api(method, route_, query)
            return self.pages(method, path, query)
        except (ValueError, json.JSONDecodeError) as error:
            self.error(400, str(error), cors=path.startswith("/api/"))
        except Exception:  # noqa: BLE001 - keep serving; log the trace
            traceback.print_exc()
            note_error(f"{method} {path}")
            self.error(500, "Server error", cors=path.startswith("/api/"))

    def internal(self, path, data):
        """The Rust server's requests (keyed, loopback): mails for what it saved; reloading settings, map edits, links."""
        kind = "bug-created" if path == "/internal/bug-mails" else data.get("kind")
        if kind == "bug-created":
            bug_created_mails(int(data["id"]))
        elif kind == "bug-reply":
            with db() as conn:
                reply_mail(conn, int(data["message"]), str(data.get("agent") or ""), str(data.get("agentEmail") or ""))
        elif kind == "bug-status":
            with db() as conn:
                status_mail(conn, int(data["message"]))
        elif kind == "settings":
            with _settings_lock:
                _settings.clear()
            _discovery.clear()
            timetable.changed()  # the fares in the snapshot
        elif kind == "kick":  # 2.6.0: someone's access changed in Rust; the map's socket is still here
            map_room.kick(int(data["user"]))
        elif kind == "map-edits":
            load_map_edits()
            t = timetable.current
            if t is not None and data.get("apply"):
                for step in data["apply"]:
                    {"stations": t.apply_station_edits, "routes": t.apply_routes, "link": t.link}[step]()
            if data.get("rebuild"):
                rebuild_timetable()
            timetable.changed()
        else:
            return self.error(400, "kind")
        return self.send(204, b"", "text/plain")

    def signed_post(self, who, route_, query, targets, tab):
        """A signed-in POST: audited, and a map edit's rows written to the history (and to who changed what last)."""
        if True:  # ponytail: kept at its old depth so the diff stays small
            if True:
                if True:
                    before = [(target, map_row(*target)) for target in targets]

                    def record():
                        # Before the answer goes out, so the next request (the dashboard redrawing) already sees it.
                        audit(who["username"], route_)
                        for target, old in before:
                            new = map_row(*target)
                            if new != old:
                                _map_saved[tuple(target)] = (time.monotonic(), tab, who["oidc_name"] or who["username"])
                                with db() as conn:
                                    conn.execute("""INSERT INTO map_history(created_at, username, action, tbl, key_col, key, before, after)
                                                    VALUES (?,?,?,?,?,?,?,?)""", (now(), who["username"], route_[4:], *target,
                                                                                 json.dumps(old) if old else None, json.dumps(new) if new else None))
                    self._before_send = record
                try:
                    return self.admin_api("POST", route_, query)
                finally:
                    timetable.changed()  # 2.0.0: map and line edits reach the Rust server's snapshot

    # ---- pages & auth

    def pages(self, method, path, query):
        page = site_route(path)
        if method == "GET" and page and page[0] == "openday" and query.get("z") == "qr":
            demo_qr_scan()
        if method == "POST" and page and page[0] == "openday":
            if not survey_limiter.allow(self.client_ip()):
                return self.error(429, "Too many requests")
            form = urllib.parse.parse_qs(self.read_body(10_000).decode(errors="replace"))
            if not survey_answer(form, page[1]):
                return self.send(303, b"", headers={"Location": site_url("openday", page[1])})
            return self.send(200, render_site(*page, content=SURVEY_THANKS[page[1]]), "text/html")
        if method == "GET" and page:
            return self.send(200, render_site(*page), "text/html")
        if method == "GET" and path == "/robots.txt":
            return self.send(200, robots_txt(), "text/plain")
        if method == "GET" and path == "/sitemap.xml":
            return self.send(200, sitemap_xml(), "application/xml")
        if method == "GET" and path.startswith("/eta/"):
            return self.send(200, eta_page(etas.get(path[len("/eta/"):])), "text/html")
        if method == "GET" and path == "/.well-known/assetlinks.json":
            # Links shared before 2.18.5 (par.karafa.net/f) open the Android app too (App Links); the web server has the same.
            return self.send(200, [{"relation": ["delegate_permission/common.handle_all_urls"],
                                    "target": {"namespace": "android_app", "package_name": "com.ksjd.testem",
                                               "sha256_cert_fingerprints": APP_CERTS}}])
        if method == "GET" and path == "/f":
            # A followed bus shared from the app: the web version opens it (the app's link stays the same if it moves).
            trip = query.get("t", "")
            web = setting("web_url").rstrip("/")
            if web and re.fullmatch(r"[A-Za-z0-9_-]{1,3000}", trip):
                return self.redirect(web + "/?follow=" + trip)
            return self.send(404, b"<!doctype html><meta charset=utf-8><title>Plan&amp;Ride</title>"
                             b"<p>This shared bus can't be opened here. Open it in Plan&amp;Ride.</p>", "text/html")
        if method == "GET" and path == "/mark.png":
            return self.static("mark.png", "image/png")
        if method == "GET" and path == "/login":
            # Already signed in (e.g. from the website's Admin link): straight to the dashboard.
            return self.redirect("/dashboard") if self.current_user() else self.static("login.html", headers=NOINDEX)
        if method == "GET" and path == "/dashboard":
            if not self.current_user():
                return self.redirect("/login")
            # Never from the browser's cache: a new version's buttons show on the next load.
            return self.send(200, (HERE / "static" / "dashboard.html").read_bytes(), "text/html",
                             {"Content-Security-Policy": CSP_DASHBOARD, "Cache-Control": "no-store"})
        if method == "GET" and path == "/brand.css":
            return self.static("brand.css", "text/css")
        if method == "GET" and path == "/favicon.svg":
            return self.static("favicon.svg", "image/svg+xml")
        if method == "GET" and path == "/favicon.ico":  # what browsers and crawlers ask for without a <link>: the blue logo
            return self.static("mark.png", "image/png")
        if method == "GET" and path == "/auth/config":
            return self.send(200, {"oidc": oidc_enabled(), "oidcLabel": setting("oidc_label")})
        if method == "POST" and path == "/auth/login":
            return self.password_login()
        if method == "POST" and path == "/auth/logout":
            token = self.cookies().get("hub_session")
            if token:
                with db() as conn:
                    conn.execute("DELETE FROM sessions WHERE token_hash=?", (token_hash(token),))
            return self.redirect("/login", [session_cookie("", 0)])
        if method == "GET" and path == "/invite":
            return self.static("invite.html", headers=NOINDEX)
        if method == "GET" and path == "/auth/invite/check":
            with db() as conn:
                row = self.invite_row(conn, query.get("token", ""))
            return self.send(200, {"ok": bool(row), "username": row["username"] if row else ""})
        if method == "POST" and path == "/auth/invite":
            return self.accept_invite()
        if method == "GET" and path == "/auth/oidc/start":
            return self.oidc_start(query.get("mode", "login"))
        if method == "GET" and path == "/auth/oidc/callback":
            return self.oidc_callback(query)
        self.error(404, "Not found")

    def invite_row(self, conn, token):
        if not token:
            return None
        return conn.execute(
            """SELECT users.id, users.username FROM invites JOIN users ON users.id=invites.user_id
               WHERE token_hash=? AND expires_at>?""",
            (token_hash(token), now()),
        ).fetchone()

    def accept_invite(self):
        form = dict(urllib.parse.parse_qsl(self.read_body(10_000).decode()))
        token = form.get("token", "")
        back = "/invite?token=" + urllib.parse.quote(token)
        if not login_limiter.allow(self.client_ip()):
            return self.redirect(back + "&error=rate")
        password = form.get("password", "")
        if len(password) < 10:
            return self.redirect(back + "&error=short")
        if password != form.get("confirm", ""):
            return self.redirect(back + "&error=mismatch")
        with db() as conn:
            row = self.invite_row(conn, token)
            if not row:
                return self.redirect(back + "&error=expired")
            conn.execute("UPDATE users SET password_hash=? WHERE id=?", (hash_password(password), row["id"]))
            conn.execute("DELETE FROM invites WHERE user_id=?", (row["id"],))  # one-time link
            session = create_session(conn, row["id"])
        self.redirect("/dashboard#settings", [session_cookie(session, SESSION_DAYS * 86400)])

    def send_invite(self, conn, invited, inviter):
        """New one-time link (older ones stop working). Returns (link, error or None)."""
        token = secrets.token_urlsafe(32)
        conn.execute("DELETE FROM invites WHERE user_id=?", (invited["id"],))
        conn.execute("INSERT INTO invites(token_hash, user_id, expires_at) VALUES (?,?,?)",
                     (token_hash(token), invited["id"], now() + INVITE_HOURS * 3600))
        link = f"{PUBLIC_URL}/invite?token={token}"
        values = {"username": invited["username"], "invited_by": inviter["username"], "invite_url": link,
                  "expires_hours": INVITE_HOURS, "dashboard_url": PUBLIC_URL + "/dashboard"}
        try:
            send_mail_now(invited["email"], "You're invited to emhub", render_template("invite", values),
                          inviter["email"] or setting("mail_reply_to"))
            return link, None
        except Exception as error:  # noqa: BLE001 - the admin gets the link to pass on instead
            return link, str(error)

    def password_login(self):
        form = dict(urllib.parse.parse_qsl(self.read_body(10_000).decode()))
        username = form.get("username", "").strip()[:60]
        if not login_limiter.allow(self.client_ip()) or not user_login_limiter.allow(username.lower()):
            return self.redirect("/login?error=rate")
        with db() as conn:
            user = conn.execute("SELECT * FROM users WHERE username=?", (username,)).fetchone()
            # A missing user costs the same scrypt as a wrong password.
            ok = check_password(form.get("password", ""), user["password_hash"] if user else DUMMY_HASH)
            if not user or not ok:
                return self.redirect("/login?error=invalid")
            # Groups decide this user's access: a password would keep it after Authentik took it away. Admins keep theirs
            # as the way in when Authentik is down.
            if user["oidc_only"] or (user["oidc_sub"] and setting("oidc_role_map").strip() and user["role"] != "admin"):
                return self.redirect("/login?error=oidc_only")
            token = create_session(conn, user["id"])
        self.redirect("/dashboard", [session_cookie(token, SESSION_DAYS * 86400)])

    def oidc_start(self, mode):
        if not oidc_enabled():
            return self.redirect("/login?error=oidc_off")
        user = self.current_user()
        if mode == "link" and not user:
            return self.redirect("/login")
        state, verifier = secrets.token_urlsafe(24), secrets.token_urlsafe(48)
        with db() as conn:
            conn.execute("DELETE FROM oidc_states WHERE created_at<?", (now() - 600,))
            conn.execute(
                "INSERT INTO oidc_states(state, verifier, mode, user_id, created_at) VALUES (?,?,?,?,?)",
                (state, verifier, "link" if mode == "link" else "login", user["id"] if user else None, now()),
            )
        params = urllib.parse.urlencode({
            "response_type": "code",
            "client_id": setting("oidc_client_id"),
            "redirect_uri": oidc_redirect_uri(),
            "scope": "openid email profile",
            "state": state,
            "code_challenge": b64url(hashlib.sha256(verifier.encode()).digest()),
            "code_challenge_method": "S256",
        })
        try:
            endpoint = oidc_config()["authorization_endpoint"]
        except ProviderError as error:
            return self.oidc_failed(mode, error)
        self.redirect(endpoint + "?" + params)

    def oidc_failed(self, mode, error):
        """Back to where the user came from, with the reason."""
        _discovery.clear()  # retry discovery next time
        print(f"[emhub] OIDC {mode} failed: {error}", file=sys.stderr, flush=True)
        if mode == "link" and self.current_user():
            return self.redirect("/dashboard#settings/oidc-error:" + urllib.parse.quote(str(error)[:300], safe=""))
        return self.redirect("/login?error=oidc_failed")

    def oidc_callback(self, query):
        with db() as conn:
            row = conn.execute(
                "DELETE FROM oidc_states WHERE state=? AND created_at>=? RETURNING *",
                (query.get("state", ""), now() - 600),
            ).fetchone()
        if not row:
            return self.redirect("/login?error=oidc_state")
        if "error" in query or "code" not in query:
            # e.g. access_denied: the user declined, or the app isn't allowed for them in Authentik
            reason = query.get("error_description") or query.get("error") or "no code returned"
            return self.oidc_failed(row["mode"], f"Authentik said: {reason}")
        try:
            info = oidc_exchange(query["code"], row["verifier"])
        except ProviderError as error:
            return self.oidc_failed(row["mode"], error)
        sub = info.get("sub")
        label = info.get("preferred_username") or info.get("email") or sub
        with db() as conn:
            if row["mode"] == "link":
                current = self.current_user()
                if not current or current["id"] != row["user_id"]:
                    return self.redirect("/login")
                taken = conn.execute("SELECT id FROM users WHERE oidc_sub=? AND id<>?", (sub, current["id"])).fetchone()
                if taken:
                    return self.redirect("/dashboard#settings/link-taken")
                conn.execute("UPDATE users SET oidc_sub=?, oidc_name=? WHERE id=?", (sub, label, current["id"]))
                sync_roles(conn, current["id"], info)
                return self.redirect("/dashboard#settings/linked")
            user = conn.execute("SELECT * FROM users WHERE oidc_sub=?", (sub,)).fetchone()
            if not user:
                return self.redirect("/login?error=not_linked")
            conn.execute("UPDATE users SET oidc_name=? WHERE id=?", (label, user["id"]))
            if not sync_roles(conn, user["id"], info):
                return self.oidc_failed("login", "Authentik sent no groups: add the profile scope to the provider")
            token = create_session(conn, user["id"])
        self.redirect("/dashboard", [session_cookie(token, SESSION_DAYS * 86400)])

    # ---- public API (app + web)

    def public_api(self, method, route, query):
        if route == "health":
            return self.send(200, {"ok": True, "version": VERSION}, headers=self.cors())
        if method == "GET" and route == "shares/live":
            return self.share_socket(query)
        given = self.headers.get("X-App-Key", "")
        if not any(hmac.compare_digest(given.encode(), k.encode()) for k in APP_KEYS):
            return self.error(401, "Missing or wrong app key", cors=True)
        if method == "GET" and route.startswith("timetable/"):
            if not timetable_limiter.allow(self.client_ip()):
                return self.error(429, "Too many requests", cors=True)
            status, body = (plan_answer if route == "timetable/plan" else timetable_query)(route[len("timetable/"):], query)
            count_search(route[len("timetable/"):], query, status, body)
            return self.send(status, body, headers=self.cors())
        if method == "GET" and route == "p2p/pack":
            # 1.65.0: the signed packet a phone with data broadcasts to phones without (see p2p_wire).
            if not p2p_limiter.allow(self.client_ip()):
                return self.error(429, "Too many requests", cors=True)
            try:
                lat, lon = float(query.get("lat") or ""), float(query.get("lon") or "")
            except ValueError:
                lat = lon = 0.0
            if not (47 < lat < 50 and 16.5 < lon < 23):
                return self.error(400, "lat and lon in Slovakia", cors=True)
            pack = p2p_pack(round(lat, 3), round(lon, 3))
            return self.send(200, pack, headers=self.cors()) if pack else self.error(503, "Timetable not loaded", cors=True)
        if method == "GET" and route == "p2p/boards":
            # 2.19.0: boards for stops a phone without data asked for (its question heard over Bluetooth): codes only,
            # nothing about who asked; the phone with data broadcasts the answer to everyone around.
            if not p2p_ask_limiter.allow(self.client_ip()):
                return self.error(429, "Too many requests", cors=True)
            try:
                lat, lon = float(query.get("lat") or ""), float(query.get("lon") or "")
                codes = [int(x, 16) & 0xFFFFFF for x in (query.get("codes") or "").split(",") if x][:3]
            except ValueError:
                lat = lon = 0.0
                codes = []
            if not (47 < lat < 50 and 16.5 < lon < 23) or not codes:
                return self.error(400, "codes, and lat and lon in Slovakia", cors=True)
            asked = p2p_asked(codes, round(lat, 3), round(lon, 3))
            return self.send(200, asked, headers=self.cors()) if asked else self.error(503, "Timetable not loaded", cors=True)
        if method == "GET" and route == "p2p/key":
            return self.send(200, {"key": base64.b64encode(p2p_public_der(p2p_key())).decode()}, headers=self.cors())
        if route.startswith("shares"):
            return self.share_api(method, route, query)
        if method == "POST" and route == "bugs":
            return self.submit_bug()
        if method == "POST" and route == "community/reports":
            return self.submit_report()
        if method == "GET" and route == "community/delay":
            key = clean(query.get("trip"), 300)
            if not key:
                return self.error(400, "trip is required", cors=True)
            return self.send(200, community_delay(key), headers=self.cors())
        if method == "POST" and route == "community/crowd":
            # 2.17.0: how full the bus is, from a rider on it (the apps ask only once it has left their stop).
            data = self.json_body(limit=2_000)
            reporter, key = clean(data.get("reporter"), 64), clean(data.get("tripKey"), 300)
            level = data.get("level")
            if not reporter or not key or level not in (1, 2, 3):
                return self.error(400, "tripKey, reporter and level 1-3 are required", cors=True)
            if not (report_limiter.allow(self.client_ip()) and reporter_limiter.allow(reporter)):
                return self.error(429, "Too many reports", cors=True)
            with db() as conn:
                conn.execute("INSERT INTO crowd_reports(created_at, trip_key, level, reporter) VALUES (?,?,?,?)",
                             (now(), key, level, reporter))
                return self.send(201, {"crowd": crowd_now(conn, key)}, headers=self.cors())
        if method == "GET" and route == "notices":
            with db() as conn:
                return self.send(200, {"notices": active_notices(conn)}, headers=self.cors())
        if method == "GET" and route == "fares":
            return self.send(200, fare_table(), headers=self.cors())
        if method == "POST" and route == "submissions":
            return self.submit_submission()
        if method == "GET" and route == "demo/apk":
            # The demo build uploaded in the dashboard (Server tab, Demo phones): the phones install it when told to.
            if not DEMO_APK.exists():
                return self.error(404, "No demo build uploaded")
            return self.send(200, DEMO_APK.read_bytes(), "application/vnd.android.package-archive")
        if method == "GET" and route == "demo/live":
            return self.demo_socket(query)
        if route.startswith("eta"):
            return self.eta_api(method, route, query)
        self.error(404, "Not found", cors=True)

    def demo_socket(self, query):
        """
        A demo phone's live line: GET /api/v1/demo/live?id=<device> as a WebSocket (with the app key). The server sends
        {"type": "control"} (what to show, the tour clock, kiosk and lock, update) at once and whenever the dashboard
        changes it; the phone sends {"type": "state", ...} when it changes and every 5 s, answered with the clock.
        """
        device = clean(query.get("id"), 64)
        if not device or "websocket" not in (self.headers.get("Upgrade") or "").lower() or not self.headers.get("Sec-WebSocket-Key"):
            return self.error(400, "id and a WebSocket request are required", cors=True)
        ws = WebSocket.accept(self)
        with _demo_lock:
            _demo_sockets[device] = ws
        try:
            ws.send_json(dict(demo_for(demo_saved(), device), type="control"))
            for message in ws.messages():
                if message.get("type") == "state":
                    demo_record(device, message)
                    # "t": the phone's own send time back, so it knows how long the way there and back took (its clock).
                    ws.send_json(dict(demo_for(demo_saved(), device), type="control", t=message.get("t")))
        finally:
            with _demo_lock:
                if _demo_sockets.get(device) is ws:
                    del _demo_sockets[device]
            if _demo_visits.get(device) is not None:  # gone mid-visit: the visit ends now
                demo_record(device, dict(_demo_devices.get(device, {}), visitor=False))
            self.close_connection = True

    def share_socket(self, query):
        """
        A share over a WebSocket: GET /api/v1/shares/live?side=owner&id=<share id>&token=… (the sharer) or
        side=claim&id=<claim id>&token=… (the one who entered the code). The server pushes status changes and the other
        side's positions; the client sends {"type": "position", "lat", "lon", "accuracy"} once the share is accepted.
        The share's own token is the key, so the web version connects straight here.
        """
        side = query.get("side")
        share = shares.owned(query.get("id"), query.get("token")) if side == "owner" else \
            shares.claimed(query.get("id"), query.get("token")) if side == "claim" else None
        if not share or "websocket" not in (self.headers.get("Upgrade") or "").lower() or not self.headers.get("Sec-WebSocket-Key"):
            return self.error(404, "No such share, or not a WebSocket request", cors=True)
        ws = WebSocket.accept(self)
        shares.attach(share["id"], side, ws)
        try:
            # What has happened so far, then the other side's last position.
            ws.send_json({"type": "status", "status": share["status"], "name": share["name"],
                                                             "label": share["label"], **({"trip": share["trip"]} if side == "claim" and share["status"] == "accepted" else {})})
            other = fresh_position(share["claimPos"] if side == "owner" else share["pos"])
            if other and share["status"] == "accepted":
                ws.send_json({"type": "position", "position": other})
            for message in ws.messages():
                if message.get("type") != "position" or share["status"] != "accepted":
                    continue
                try:
                    pos = position_of(message)
                except (TypeError, ValueError):
                    continue
                share["pos" if side == "owner" else "claimPos"] = pos
                shares.push(share, "claim" if side == "owner" else "owner", {"type": "position", "position": pos})
        finally:
            shares.detach(share["id"], side, ws)
            self.close_connection = True

    def map_socket(self, user, query):
        """
        The map's live channel: GET /admin/api/map/live?tab=<id> as a WebSocket (signed in, from our own pages). The
        client says what it has open ({"type": "focus", "station", "trip"}); the server sends who is where
        ({"type": "presence"}) and what others saved ({"type": "changed"}).
        """
        origin = (self.headers.get("Origin") or "").rstrip("/")
        if origin not in ORIGINS or "websocket" not in (self.headers.get("Upgrade") or "").lower() or not self.headers.get("Sec-WebSocket-Key"):
            return self.error(400, "Not a WebSocket request from the dashboard")
        ws = WebSocket.accept(self)
        ws.user_id = user["id"]
        map_room.join(ws, user["oidc_name"] or user["username"], str(query.get("tab") or "")[:40])
        editor = can(user, "map", "w")  # someone only looking never holds a stop against those editing it
        try:
            map_room.presence()
            for message in ws.messages():
                if message.get("type") == "focus" and editor:
                    station, trip = message.get("station"), message.get("trip")
                    map_room.focus(ws, str(station)[:200] if station else None, str(trip)[:300] if trip else None)
                    map_room.presence()
        finally:
            map_room.leave(ws)
            map_room.presence()
            self.close_connection = True

    def share_api(self, method, route, query):
        """One-time share codes (Shares): create, claim, the sharer's answer, and both sides asking how it went."""
        parts = route.strip("/").split("/")
        cors = self.cors()
        if method == "POST" and route == "shares":
            if not share_limiter.allow(self.client_ip()):
                return self.error(429, "Too many shares, try again later", cors=True)
            data = self.json_body(limit=8_000)
            trip = str(data.get("trip") or "")
            if not re.fullmatch(r"[A-Za-z0-9_-]{1,3000}", trip):
                return self.error(400, "trip is required", cors=True)
            share = shares.create(trip, one_line(data.get("label"), 120))
            return self.send(201, {"id": share["id"], "code": share["code"], "token": share["owner"], "expiresAt": share["expires"]}, headers=cors)
        if method == "POST" and route == "shares/claim":
            if not claim_limiter.allow(self.client_ip()):
                return self.error(429, "Too many tries, wait a few minutes", cors=True)
            data = self.json_body(limit=2_000)
            code, name = str(data.get("code") or "").strip(), one_line(data.get("name"), 80)
            if not re.fullmatch(r"\d{6}", code) or not name:
                return self.error(400, "A 6-digit code and your name are needed", cors=True)
            share = shares.claim(code, name)
            if not share:
                return self.error(404, "No such code, or it was already used or expired", cors=True)
            return self.send(200, {"claimId": share["claim"], "token": share["claimToken"], "label": share["label"]}, headers=cors)
        if method == "GET" and len(parts) == 3 and parts[1] == "claim":
            share = shares.claimed(parts[2], query.get("token"))
            if not share:
                return self.error(404, "Not found", cors=True)
            body = {"status": share["status"], "label": share["label"]}
            if share["status"] == "accepted":
                body["trip"] = share["trip"]
                body["position"] = fresh_position(share["pos"])
            return self.send(200, body, headers=cors)
        if method == "POST" and len(parts) == 4 and parts[1] == "claim" and parts[3] == "position":
            data = self.json_body(limit=2_000)
            share = shares.claimed(parts[2], data.get("token"))
            if not share or share["status"] != "accepted":
                return self.error(404, "Not shared", cors=True)
            share["claimPos"] = position_of(data)
            shares.push(share, "owner", {"type": "position", "position": share["claimPos"]})
            return self.send(200, {"ok": True, "position": fresh_position(share["pos"])}, headers=cors)
        if len(parts) >= 2:
            self._share_body = {} if method == "GET" else self.json_body(limit=2_000)
            share = shares.owned(parts[1], query.get("token") if method == "GET" else self._share_body.get("token"))
            if not share:
                return self.error(404, "Not found", cors=True)
            if method == "GET" and len(parts) == 2:
                status = "expired" if share["status"] == "waiting" and now() > share["expires"] else share["status"]
                return self.send(200, {"status": status, "name": share["name"], "code": share["code"], "expiresAt": share["expires"],
                                       "position": fresh_position(share["claimPos"]) if status == "accepted" else None}, headers=cors)
            if method == "POST" and len(parts) == 3 and parts[2] == "position":
                if share["status"] != "accepted":
                    return self.error(409, "Not accepted", cors=True)
                share["pos"] = position_of(self._share_body)
                shares.push(share, "claim", {"type": "position", "position": share["pos"]})
                return self.send(200, {"ok": True, "position": fresh_position(share["claimPos"])}, headers=cors)
            if method == "POST" and len(parts) == 3 and parts[2] in ("accept", "decline", "cancel"):
                if parts[2] != "cancel" and share["status"] != "asked":
                    return self.error(409, "Nobody has entered the code yet", cors=True)
                share["status"] = {"accept": "accepted", "decline": "declined", "cancel": "cancelled"}[parts[2]]
                shares.changed(share)
                return self.send(200, {"status": share["status"]}, headers=cors)
        return self.error(404, "Not found", cors=True)

    def submit_bug(self):
        if not bug_limiter.allow(self.client_ip()):
            return self.error(429, "Too many reports, try again later", cors=True)
        data = self.json_body(limit=90_000_000)  # photos, and a video (base64) since 1.62.0
        if data.get("consent") is not True:
            return self.error(400, "Consent is required", cors=True)
        kind = data.get("kind") if data.get("kind") in BUG_KINDS else "bug"
        description = clean(data.get("description"), 10_000)
        logs = clean(data.get("logs"), 1_000_000) if kind == "bug" else ""
        email = one_line(data.get("email"), 200)
        title = one_line(data.get("title"), 140)
        # Only the logs are essential; name, email, summary and text are all optional.
        if kind == "feature" and not description and not title:
            return self.error(400, "Describe your idea", cors=True)
        if kind == "bug" and not description and not logs:
            return self.error(400, "Describe the problem or attach logs", cors=True)
        title = title or one_line(description.splitlines()[0] if description else "", 80)
        title = title or f"Logs from {one_line(data.get('platform'), 20) or 'app'}"
        if email and not EMAIL_RE.match(email):
            return self.error(400, "Email address looks wrong", cors=True)
        category = "feature" if kind == "feature" else data.get("category") if data.get("category") in BUG_CATEGORIES else "other"
        images = bug_images(data.get("images"))
        video = bug_video(data.get("video"))
        t = now()
        with db() as conn:
            cur = conn.execute(
                """INSERT INTO bugs(created_at, updated_at, status, category, title, description, name, email,
                   platform, app_version, device, logs, consent_at, kind, lang) VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)""",
                (t, t, "new", category, title, description, one_line(data.get("name"), 120), email,
                 one_line(data.get("platform"), 20), one_line(data.get("appVersion"), 40), one_line(data.get("device"), 200),
                 logs, t, kind, guess_lang(data, logs, title + " " + description)),
            )
            bug = conn.execute("SELECT * FROM bugs WHERE id=?", (cur.lastrowid,)).fetchone()
            for mime, blob in images:
                conn.execute("INSERT INTO bug_images(bug_id, created_at, mime, data) VALUES (?,?,?,?)", (bug["id"], t, mime, blob))
            conn.execute(
                "INSERT INTO bug_messages(bug_id, created_at, kind, author, body) VALUES (?,?,?,?,?)",
                (bug["id"], t, "system", "", "Report received" + (f" with {len(images)} image(s)" if images else "")
                 + (" and a video" if video and images else " with a video" if video else "")
                 + (", confirmation sent to reporter" if email else "")),
            )
        if video:
            # On disk, not in the database (its daily backups stay small).
            VIDEO_DIR.mkdir(exist_ok=True)
            (VIDEO_DIR / f'{bug["id"]}.{"mov" if video[0] == "video/quicktime" else "mp4"}').write_bytes(video[1])
        bug_created_mails(bug["id"])
        publish("bugs")
        self.send(201, {"id": bug["id"], "code": bug_code(bug["id"])}, headers=self.cors())

    def submit_submission(self):
        """
        2.17.0: a stop, a connection or a problem a rider says the timetable lacks. Kept for an admin, who approves it
        before it changes anything. A stop: name, lat, lon. A trip: line, weekdays (0 = Monday), stops [[station id,
        "HH:MM"], ...]. A problem: station id and text.
        """
        if not submission_limiter.allow(self.client_ip()):
            return self.error(429, "Too many submissions, try again later", cors=True)
        data = self.json_body(limit=18_000_000)  # 1.63.0: up to 3 screenshots (EM-0120)
        kind, name = data.get("kind"), clean(data.get("name"), 80)
        if kind not in ("stop", "trip", "problem") or not name:
            return self.error(400, "kind (stop, trip or problem) and name are required", cors=True)
        t = timetable.current
        try:
            if kind == "stop":
                lat, lon = float(data["lat"]), float(data["lon"])
                if not (47 < lat < 51 and 16 < lon < 23.5):
                    raise ValueError("That place is outside Slovakia")
                body = {"name": one_line(data.get("stopName"), 80), "lat": round(lat, 6), "lon": round(lon, 6)}
                if not body["name"]:
                    raise ValueError("The stop needs a name")
            elif kind == "trip":
                stops = []
                for sid, hhmm in data.get("stops") or []:
                    h, m = (int(x) for x in str(hhmm).split(":"))
                    if t is None or str(sid) not in t.by_id or not (0 <= h < 30 and 0 <= m < 60):
                        raise ValueError("Each stop needs a known stop and a time HH:MM")
                    stops.append([str(sid), h * 3600 + m * 60])
                if len(stops) < 2 or len(stops) > 80 or any(b[1] < a[1] for a, b in zip(stops, stops[1:])):
                    raise ValueError("At least two stops, in order of time")
                weekdays = sorted({int(d) for d in data.get("weekdays") or [] if 0 <= int(d) <= 6})
                line = one_line(data.get("line"), 12)
                if not weekdays or not line:
                    raise ValueError("The line and at least one day are required")
                body = {"line": line, "weekdays": weekdays, "stops": stops, "headsign": one_line(data.get("headsign"), 80),
                        "operator": one_line(data.get("operator"), 80)}
            else:
                text = clean(data.get("text"), 2000)
                if not text:
                    raise ValueError("Say what the problem is")
                body = {"station": clean(data.get("station"), 200), "text": text}
            if isinstance(data.get("images"), list) and len(data["images"]) > 3:
                raise ValueError("At most 3 screenshots")
            images = bug_images(data.get("images"))  # JPEG only, location and other photo details dropped
        except (KeyError, TypeError, ValueError) as error:
            return self.error(400, str(error) if isinstance(error, ValueError) and str(error)[:1].isupper() else "Check the details", cors=True)
        with db() as conn:
            sid = conn.execute("INSERT INTO submissions(created_at, kind, name, email, data) VALUES (?,?,?,?,?)",
                               (now(), kind, name, clean(data.get("email"), 120), json.dumps(body))).lastrowid
            for mime, blob in images:
                conn.execute("INSERT INTO submission_images(submission_id, created_at, mime, data) VALUES (?,?,?,?)", (sid, now(), mime, blob))
        publish("submissions")
        return self.send(201, {"id": sid}, headers=self.cors())

    def eta_api(self, method, route, query):
        """
        2.17.0: a live arrival time anyone can open in a browser (no app): POST eta {label, stop} -> {id, token, url};
        POST eta/<id> {token, arrivalMs, delaySeconds, line} keeps it current; DELETE-like POST eta/<id>/end.
        """
        parts = route.split("/")
        if method == "POST" and route == "eta":
            data = self.json_body(limit=2_000)
            if not eta_limiter.allow(self.client_ip()):
                return self.error(429, "Too many shared arrivals", cors=True)
            item = etas.create(one_line(data.get("label"), 60), one_line(data.get("stop"), 80))
            if item is None:
                return self.error(503, "Sharing is busy, try again later", cors=True)
            return self.send(201, {"id": item["id"], "token": item["token"], "url": PUBLIC_URL.rstrip("/") + "/eta/" + item["id"]},
                             headers=self.cors())
        if method == "POST" and len(parts) in (2, 3):
            data = self.json_body(limit=2_000)
            item = etas.owned(parts[1], data.get("token"))
            if not item:
                return self.error(404, "No such arrival", cors=True)
            if len(parts) == 3 and parts[2] == "end":
                etas.end(item["id"])
            else:
                try:
                    item.update(arrivalMs=int(data.get("arrivalMs") or 0), delaySeconds=int(data.get("delaySeconds") or 0),
                                line=one_line(data.get("line"), 12), updated=now())
                except (TypeError, ValueError):
                    return self.error(400, "arrivalMs and delaySeconds are numbers", cors=True)
            return self.send(200, {"ok": True}, headers=self.cors())
        return self.error(404, "Not found", cors=True)

    def submit_report(self):
        data = self.json_body(limit=10_000)
        reporter = clean(data.get("reporter"), 64)
        trip_key = clean(data.get("tripKey"), 300)
        if not reporter or not trip_key:
            return self.error(400, "tripKey and reporter are required", cors=True)
        if not (report_limiter.allow(self.client_ip()) and reporter_limiter.allow(reporter)):
            return self.error(429, "Too many reports", cors=True)
        scheduled_ms = int(data.get("scheduledMs") or 0)
        # Server clock decides "now", so a phone with a wrong clock cannot skew the delay.
        delay = now() - scheduled_ms // 1000
        if data.get("kind") == "arrival":
            delay = max(0, delay)  # at the stop before departure time: it waits, so on time
        if delay > MAX_ABS_DELAY_S or delay < -MAX_EARLY_S:
            return self.error(400, "That stop time is too far from now", cors=True)
        kind = data.get("kind") if data.get("kind") in REPORT_KINDS else "position"
        with db() as conn:
            blocked = conn.execute("SELECT 1 FROM blocked_reporters WHERE reporter=?", (reporter,)).fetchone()
            if not blocked:
                conn.execute(
                    """INSERT INTO community_reports(created_at, trip_key, line, stop_index, stop_name, scheduled_ms,
                       delay_s, reporter, platform, kind) VALUES (?,?,?,?,?,?,?,?,?,?)""",
                    (now(), trip_key, clean(data.get("line"), 40), int(data.get("stopIndex") or 0),
                     clean(data.get("stopName"), 120), scheduled_ms, delay, reporter, clean(data.get("platform"), 20), kind),
                )
            # A blocked reporter gets the same answer, so blocking is not obvious to them.
            result = trip_delay(conn, trip_key)
        publish("community")
        self.send(201, {"delay": result, "yourDelaySeconds": delay}, headers=self.cors())

    # ---- admin API

    def events(self):
        """Stream "bugs"/"community"/"mail" change events to an open dashboard (text/event-stream)."""
        q = queue.Queue(maxsize=50)
        with _listeners_lock:
            if len(_listeners) >= MAX_LISTENERS:
                return self.error(503, "Too many open dashboards")
            _listeners.add(q)
        self.close_connection = True
        try:
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.send_header("Cache-Control", "no-cache")
            self.send_header("X-Accel-Buffering", "no")
            self.end_headers()
            self.wfile.write(b"retry: 5000\n\n")
            self.wfile.flush()
            while True:
                try:
                    message = f"event: {q.get(timeout=20)}\ndata: {{}}\n\n"
                except queue.Empty:
                    if not self.current_user():
                        return  # removed or signed out while it was open
                    message = ": ping\n\n"  # keeps proxies (Cloudflare) from closing an idle stream
                self.wfile.write(message.encode())
                self.wfile.flush()
        except OSError:
            pass  # dashboard closed
        finally:
            with _listeners_lock:
                _listeners.discard(q)

    def route_tabs(self, method, route, query):
        """The tabs that open a route: () for any signed-in user, None for admins only, which is what anything not named
        here gets, so a new route is closed until someone opens it."""
        parts = route.strip("/").split("/")
        top = parts[0]
        get = method == "GET"
        if (get and route in ("me", "stats", "events")) or (not get and top == "account"):
            return ()  # their own account; stats leave out what they can't read
        if top == "bugs":
            if len(parts) > 1 and parts[1].isdigit():
                return self.bug_tab(int(parts[1]))
            return ("ideas",) if query.get("kind") == "feature" else ("bugs",)
        if top == "preview":
            return self.bug_tab(int(self.json_body().get("bugId") or 0))
        if get and route in ("labels", "replies"):  # reading a report uses these two
            return ("bugs", "ideas")
        if get and route == "releases":  # so does the "fixed in" choice
            return ("releases", "bugs", "ideas")
        if top == "timetable" and len(parts) > 1 and parts[1] not in ("status", "update", "feeds", "searches"):
            return ("timetable", "lines", "map")  # stop search and the like, what the apps can ask anyway
        if top == "fleet":
            return ("fleet", "map") if "map" in query else ("fleet",)
        if top == "mailbox":
            return ("mail",)
        tab = {"timetable": "timetable", "feeds": "timetable", "map": "map", "stops": "map", "lines": "lines", "links": "lines",
               "submissions": "submissions", "releases": "releases", "notices": "notices", "community": "community",
               "site": "site", "server": "server", "demo": "demo"}.get(top)
        return (tab,) if tab else None

    def bug_tab(self, bug_id):
        with db() as conn:
            row = conn.execute("SELECT kind FROM bugs WHERE id=?", (bug_id,)).fetchone()
        return ("ideas",) if row and row["kind"] == "feature" else ("bugs",)

    def allowed(self, user, method, route, query):
        if user["role"] == "admin":
            return True
        tabs = self.route_tabs(method, route, query)
        return tabs == () or (tabs is not None and any(can(user, tab, "r" if method == "GET" else "w") for tab in tabs))

    def admin_api(self, method, route, query):
        user = self.current_user()
        if not user:
            return self.error(401, "Sign in first")
        if method == "POST":
            # Cross-site forms cannot send JSON with a custom content type without a preflight.
            if "application/json" not in (self.headers.get("Content-Type") or ""):
                return self.error(415, "JSON only")
            origin = self.headers.get("Origin")
            if origin and origin.rstrip("/") not in ORIGINS:
                return self.error(403, "Wrong origin")
        # Every route below this line: the only place access is decided, before any handler runs.
        if not self.allowed(user, method, route, query):
            if method == "POST":
                audit(user["username"], "refused: " + route[:200])
            return self.error(403, "Your account can't do this")
        if method == "GET" and route == "events":
            return self.events()
        if route.split("/")[0] == "mailbox":
            return self.mailbox(user, method, route, query)
        if route == "timetable/status":
            return self.send(200, dict(timetable.status(GTFS_DIR, gtfs_feeds()), feedList=setting("gtfs_feeds"),
                                       source=" then ".join(u for u in (timetable.CIS_URL, timetable.FEED_URL) if u)))
        if method == "POST" and route == "timetable/update":
            timetable.request_update()
            return self.send(202, {"ok": True})
        if method == "POST" and route == "timetable/feeds":
            names = [f.strip() for f in re.split(r"[,\s]+", str(self.json_body().get("feeds", ""))) if f.strip()]
            if not names or not all(re.fullmatch(r"[a-z0-9_-]{1,60}", f) for f in names):
                return self.error(400, "Feed names are lowercase letters, digits, - and _")
            with db() as conn:
                save_settings(conn, {"gtfs_feeds": ",".join(dict.fromkeys(names))})
            timetable.log(f"{user['username']} changed the feed list: {', '.join(names)}")
            timetable.request_update()
            return self.send(200, {"ok": True})
        if method == "GET" and route == "feeds/health":
            # Each feed's trips per day (last 30 days) and the last builds' changes.
            with db() as conn:
                days = [r["day"] for r in conn.execute("SELECT DISTINCT day FROM feed_history ORDER BY day DESC LIMIT 30")][::-1]
                rows = conn.execute("SELECT * FROM feed_history WHERE day>=? ORDER BY feed, day", (days[0] if days else "",)).fetchall()
                feeds = {}
                for r in rows:
                    feeds.setdefault(r["feed"], {})[r["day"]] = {"trips": r["trips"], "alerted": r["alerted"], "result": r["result"]}
                builds = [{"built": r["built"], "changes": json.loads(r["changes"] or "{}")}
                          for r in conn.execute("SELECT built, changes FROM build_snapshots ORDER BY built DESC LIMIT 10")]
            return self.send(200, {"days": days, "feeds": feeds, "builds": builds})
        if method == "GET" and route == "timetable/searches":
            return self.send(200, search_stats(max(1, min(SEARCH_STATS_DAYS, int(query.get("days") or 30)))))
        if method == "GET" and route.startswith("timetable/"):
            status, body = timetable_query(route[len("timetable/"):], query)
            return self.send(status, body)
        if route.startswith("map/"):
            return self.map_api(user, method, route[len("map/"):], query)
        if method == "GET" and route == "lines":
            # Lines added here, with their stops by name; and every operator in the timetable, to pick from.
            t = timetable.current
            with db() as conn:
                rows = [dict(r, data=json.loads(r["data"])) for r in conn.execute("SELECT * FROM admin_lines ORDER BY id DESC")]
            for r in rows:
                r["data"]["stopNames"] = [t.names[t.by_id[s]] if t and s in t.by_id else s for s, _ in r["data"]["stops"]]
            operators = sorted({trip[4] for trip in t.trips if trip[4]}) if t else []
            return self.send(200, {"lines": rows, "operators": operators})
        if method == "POST" and re.fullmatch(r"lines(/\d+)?(/delete)?", route):
            parts = route.split("/")
            line_id = int(parts[1]) if len(parts) > 1 else None
            with db() as conn:
                if line_id is not None and not conn.execute("SELECT 1 FROM admin_lines WHERE id=?", (line_id,)).fetchone():
                    return self.error(404, "No such line")
                if route.endswith("/delete"):
                    conn.execute("DELETE FROM admin_lines WHERE id=?", (line_id,))
                else:
                    try:
                        body = json.dumps(clean_admin_line(self.json_body(limit=200_000), timetable.current))
                    except ValueError as error:
                        return self.error(400, str(error))
                    if line_id is None:
                        line_id = conn.execute("INSERT INTO admin_lines(created_at, updated_at, updated_by, data) VALUES (?,?,?,?)",
                                               (now(), now(), user["username"], body)).lastrowid
                    else:
                        conn.execute("UPDATE admin_lines SET data=?, updated_at=?, updated_by=? WHERE id=?",
                                     (body, now(), user["username"], line_id))
            load_map_edits()
            rebuild_timetable()  # in the planner, boards and offline packs in about half a minute
            return self.send(200, {"ok": True, "id": line_id})
        if method == "GET" and route == "links":
            t = timetable.current
            with db() as conn:
                rows = [dict(json.loads(r["data"]), id=r["id"], created_at=r["created_at"], username=r["username"])
                        for r in conn.execute("SELECT * FROM trip_links ORDER BY id DESC")]
            for r in rows:  # still in the timetable? (a new timetable version can move the times)
                found = t.manual.get(r["id"], ([], [])) if t else ([], [])
                r["found"] = bool(found[0] and found[1])
            return self.send(200, {"links": rows, "fromTimetable": sum(len(g) for g in t.blocks) - sum(
                len(a) + len(b) for a, b in t.manual.values() if a and b) if t else 0})
        if method == "GET" and route == "links/candidates":
            t = timetable.current
            if t is None:
                return self.error(503, "Timetable is loading, try again in a minute")
            return self.send(200, {"pairs": link_candidates(t, query.get("from") or "", query.get("to") or "")})
        if method == "POST" and re.fullmatch(r"links(/\d+/delete)?", route):
            t = timetable.current
            if t is None:
                return self.error(503, "Timetable is loading, try again in a minute")
            with db() as conn:
                if route == "links":
                    data = self.json_body()
                    want = {k: data.get(k) for k in ("fromLine", "fromStop", "arrival", "toLine", "toStop", "departure")}
                    pair = next((r for r in link_candidates(t, str(want["fromLine"] or ""), str(want["toLine"] or ""))
                                 if all(r[k] == want[k] for k in ("fromStop", "arrival", "toStop", "departure"))), None)
                    if pair is None:
                        return self.error(400, "These buses don't meet: the second has to leave the stop where the first ends, within 30 minutes")
                    if pair["linkId"]:
                        return self.error(409, "Already linked")
                    want.update(fromLine=pair["fromLine"], toLine=pair["toLine"], stopName=pair["stopName"])
                    conn.execute("INSERT INTO trip_links(created_at, username, data) VALUES (?,?,?)", (now(), user["username"], json.dumps(want)))
                else:
                    conn.execute("DELETE FROM trip_links WHERE id=?", (int(route.split("/")[1]),))
            load_map_edits()
            t.link()  # cheap: no rebuild, the next search uses it
            return self.send(200, {"ok": True})
        if method == "POST" and route == "stops/new":
            # A stop the timetable lacks, placed on the map by an admin (kept like an approved rider's stop).
            data = self.json_body()
            try:
                lat, lon = float(data["lat"]), float(data["lon"])
            except (KeyError, TypeError, ValueError):
                return self.error(400, "lat and lon are required")
            stop_name = one_line(data.get("name"), 80)
            if not stop_name or not (47 < lat < 51 and 16 < lon < 23.5):
                return self.error(400, "A name and a place in Slovakia are required")
            with db() as conn:
                sid = conn.execute("""INSERT INTO submissions(created_at, kind, name, data, status, reviewed_by, reviewed_at)
                                      VALUES (?,?,?,?,?,?,?)""", (now(), "stop", user["username"],
                                   json.dumps({"name": stop_name, "lat": round(lat, 6), "lon": round(lon, 6)}), "approved",
                                   user["username"], now())).lastrowid
            load_map_edits()
            rebuild_timetable()
            return self.send(200, {"ok": True, "id": f"submitted-{sid}"})
        if method == "GET" and route == "notices":
            with db() as conn:
                return self.send(200, {"notices": [dict(r) for r in conn.execute("SELECT * FROM notices ORDER BY id DESC LIMIT 200")], "now": now()})
        if method == "POST" and re.fullmatch(r"notices(/\d+)?(/delete)?", route):
            parts = route.split("/")
            nid = int(parts[1]) if len(parts) > 1 else None
            with db() as conn:
                if nid is not None and not conn.execute("SELECT 1 FROM notices WHERE id=?", (nid,)).fetchone():
                    return self.error(404, "No such notice")
                if route.endswith("/delete"):
                    conn.execute("DELETE FROM notices WHERE id=?", (nid,))
                else:
                    n = clean_notice(self.json_body(limit=20_000))
                    cols = list(n)
                    if nid is None:
                        nid = conn.execute(f"INSERT INTO notices(created_at, updated_at, updated_by, {','.join(cols)}) VALUES (?,?,?,{','.join('?' * len(cols))})",
                                           [now(), now(), user["username"], *n.values()]).lastrowid
                    else:
                        conn.execute(f"UPDATE notices SET updated_at=?, updated_by=?, {', '.join(c + '=?' for c in cols)} WHERE id=?",
                                     [now(), user["username"], *n.values(), nid])
            return self.send(200, {"ok": True, "id": nid})
        if method == "GET" and route == "community/stats":
            days = min(max(int(query.get("days") or 30), 1), 365) if str(query.get("days") or "30").isdigit() else 30
            with db() as conn:
                return self.send(200, rider_stats(conn, days))
        if method == "GET" and route == "fares":
            return self.send(200, dict(fare_table(), categories=fares.CATEGORIES, due=fares_due()))
        if method == "POST" and route == "fares":
            data = self.json_body(limit=200_000)
            try:
                table = fares.DEFAULT if data.get("reset") else fares.clean(data)
            except (ValueError, KeyError, TypeError) as e:
                return self.error(400, str(e) or "Check the fares")
            with db() as conn:
                save_settings(conn, {"fares": json.dumps(table, ensure_ascii=False)})
            audit(user["username"], "fares " + ("reset to the price lists" if data.get("reset") else "changed"))
            return self.send(200, dict(table, categories=fares.CATEGORIES))
        if method == "GET" and route == "replies":
            with db() as conn:
                return self.send(200, {"replies": [dict(x) for x in conn.execute("SELECT * FROM saved_replies ORDER BY title")]})
        if method == "POST" and re.fullmatch(r"replies(/\d+)?(/delete)?", route):
            parts = route.split("/")
            rid = int(parts[1]) if len(parts) > 1 else None
            with db() as conn:
                if rid is not None and not conn.execute("SELECT 1 FROM saved_replies WHERE id=?", (rid,)).fetchone():
                    return self.error(404, "No such reply")
                if route.endswith("/delete"):
                    conn.execute("DELETE FROM saved_replies WHERE id=?", (rid,))
                    return self.send(200, {"ok": True})
                data = self.json_body(limit=40_000)
                title, body_sk, body_en = one_line(data.get("title"), 80), clean(data.get("bodySk"), 10_000), clean(data.get("bodyEn"), 10_000)
                if not title or not (body_sk or body_en):
                    return self.error(400, "A reply needs a title and a text in Slovak or English")
                if rid is None:
                    rid = conn.execute("INSERT INTO saved_replies(title, body_sk, body_en, updated_at, updated_by) VALUES (?,?,?,?,?)",
                                       (title, body_sk, body_en, now(), user["username"])).lastrowid
                else:
                    conn.execute("UPDATE saved_replies SET title=?, body_sk=?, body_en=?, updated_at=?, updated_by=? WHERE id=?",
                                 (title, body_sk, body_en, now(), user["username"], rid))
                return self.send(200, {"ok": True, "id": rid})
        if method == "GET" and route == "releases":
            # Versions with fixes marked for them, and the ones already released.
            with db() as conn:
                counts = {r["fixed_in"]: dict(r) for r in conn.execute(
                    """SELECT fixed_in, COUNT(*) n, SUM(email<>'') with_email FROM bugs WHERE fixed_in<>'' GROUP BY fixed_in""")}
                released = {r["version"]: dict(r) for r in conn.execute("SELECT * FROM releases")}
                versions = sorted(set(counts) | set(released), key=lambda v: [int(x) for x in v.split(".")], reverse=True)
                return self.send(200, {"releases": [dict(version=v, fixes=counts.get(v, {}).get("n", 0),
                                                         withEmail=counts.get(v, {}).get("with_email", 0) or 0,
                                                         **{k: released.get(v, {}).get(k) for k in ("released_at", "notified", "notes_en", "notes_sk")})
                                                    for v in versions]})
        m = re.fullmatch(r"releases/(\d+(?:\.\d+){1,3})(/draft|/notes|/release)?", route)
        if m:
            version, what = m.group(1), m.group(2) or ""
            with db() as conn:
                if method == "GET" and what == "/draft":
                    return self.send(200, release_draft(conn, version))
                if method == "POST" and what == "/notes":
                    data = self.json_body(limit=20_000)
                    conn.execute("""INSERT INTO releases(version, notes_en, notes_sk, updated_by) VALUES (?,?,?,?)
                                    ON CONFLICT(version) DO UPDATE SET notes_en=excluded.notes_en, notes_sk=excluded.notes_sk,
                                    updated_by=excluded.updated_by""",
                                 (version, clean(data.get("en"), 4000), clean(data.get("sk"), 4000), user["username"]))
                    return self.send(200, {"ok": True})
                if method == "POST" and what == "/release":
                    # Released: every reporter of a fix in it (who left an email) hears so, once, in their language.
                    row = conn.execute("SELECT notified FROM releases WHERE version=?", (version,)).fetchone()
                    if row and row["notified"]:
                        return self.error(409, f"{version} was already announced to its reporters")
                    conn.execute("""INSERT INTO releases(version, released_at, updated_by) VALUES (?,?,?)
                                    ON CONFLICT(version) DO UPDATE SET released_at=excluded.released_at, updated_by=excluded.updated_by""",
                                 (version, now(), user["username"]))
                    sent = 0
                    for bug in conn.execute("SELECT * FROM bugs WHERE fixed_in=?", (version,)).fetchall():
                        if bug["status"] not in ("resolved", "closed"):
                            conn.execute("UPDATE bugs SET status='resolved', updated_at=? WHERE id=?", (now(), bug["id"]))
                        if not bug["email"]:
                            continue
                        cur = conn.execute("INSERT INTO bug_messages(bug_id, created_at, kind, author, body, mail_status) VALUES (?,?,?,?,?,?)",
                                           (bug["id"], now(), "system", user["username"], f"Released in {version}: reporter told", "queued"))
                        queue_mail(bug["email"], user_subject("fixed", bug, version=version),
                                   render_template(user_template("user_fixed", bug), bug_values(bug, version=version)),
                                   cur.lastrowid, setting("mail_reply_to"))
                        sent += 1
                    conn.execute("UPDATE releases SET notified=1 WHERE version=?", (version,))
                    publish("bugs")
                    return self.send(200, {"ok": True, "emailed": sent})
            return self.error(404, "Not found")
        if method == "GET" and route == "labels":
            with db() as conn:
                found = {}
                for r in conn.execute("SELECT labels FROM bugs WHERE labels<>''"):
                    for x in r["labels"].split(","):
                        found[x] = found.get(x, 0) + 1
                return self.send(200, {"labels": sorted(found.items(), key=lambda kv: -kv[1])})
        if method == "GET" and route == "fleet":
            return self.send(200, fleet.snapshot(full="map" not in query))
        if method == "GET" and route == "server":
            return self.send(200, server_health())
        if method == "GET" and route == "demo":
            saved = demo_saved()
            day = datetime.now(LOCAL_ZONE).date().isoformat()
            today = saved["visits"].get(day, {})
            with _demo_lock:
                devices = []
                for d in _demo_devices.values():
                    shown = demo_for(saved, d["id"])
                    own = saved["devices"].get(d["id"], {})
                    visits, seconds = today.get(d["id"], [0, 0])
                    if d["id"] in _demo_visits:
                        seconds += now() - _demo_visits[d["id"]]
                    devices.append(dict(d, mode=shown["mode"], hold=shown["hold"], name=shown["name"], group=shown["group"],
                                        own=own.get("mode", ""), message=own.get("message", {}).get("text", ""),
                                        offsetMs=shown["offsetMs"], kiosk=shown["kiosk"], locked=shown["locked"],
                                        current=not saved["apk"] or d.get("apkSha") == saved["apk"].get("sha256"),
                                        online=d["id"] in _demo_sockets, visits=visits, visitSeconds=seconds))
            devices.sort(key=lambda d: (d["group"], d["name"] or d["model"], d["id"]))
            return self.send(200, dict(demo_for(saved, ""), mode=saved["mode"], hold=saved["hold"], devices=devices, pin=saved["pin"],
                                       apk=saved["apk"], kiosk=saved["kiosk"], locked=saved["locked"],
                                       groups=sorted({v.get("group") for v in saved["devices"].values() if v.get("group")}),
                                       stats=saved["stats"].get(day, {}), survey=survey_summary(),
                                       visits=sum(v[0] for v in today.values()), visitSeconds=sum(v[1] for v in today.values())))
        if method == "POST" and route == "demo/apk":
            # The demo build, base64 in JSON (the admin API takes JSON only); ~5 MB.
            try:
                apk = base64.b64decode(self.json_body(limit=40_000_000).get("apk") or "", validate=True)
            except (ValueError, binascii.Error):
                return self.error(400, "Not a base64 APK")
            if len(apk) < 1000 or apk[:2] != b"PK":
                return self.error(400, "Not an APK")
            tmp = DEMO_APK.with_suffix(".tmp")
            tmp.write_bytes(apk)
            tmp.replace(DEMO_APK)
            sha = hashlib.sha256(apk).hexdigest()
            demo_write(lambda saved: saved.update(apk={"sha256": sha, "size": len(apk), "at": now(), "by": user["username"]}))
            audit(user["username"], f"demo phones: build uploaded {sha[:12]} ({len(apk)} bytes)")
            demo_push()
            return self.send(200, {"ok": True, "sha256": sha})
        if method == "POST" and route == "demo":
            # For all phones, a group ("group") or one ("device"): mode tour/hold/off ("" = follow all), restart, reset, idle,
            # name, group, message, steps (the tour's order), wave/line, blink, kiosk and lock (on/off), pin, update, remove.
            data, at = self.json_body(), int(time.time() * 1000)
            device, group, action = clean(data.get("device"), 64), clean(data.get("group"), 40), data.get("action")
            if action == "blink" and device:
                demo_push([device], {"type": "blink"})
                return self.send(200, {"ok": True})
            if action == "wave":
                gap = max(100, min(5000, int(data.get("gapMs") or 700)))
                with _demo_lock:
                    order = [d["id"] for d in _demo_devices.values() if d["id"] in _demo_sockets]
            elif action == "line":
                order = []
            error = None
            pushed = None  # the phones to tell (None: all)

            def change(saved):
                nonlocal error, pushed
                # The phones this is for: one, a group's, or (None) all of them.
                ids = [device] if device else [d for d, v in saved["devices"].items() if v.get("group") == group] if group else None
                pushed = ids
                targets = [saved["devices"].setdefault(d, {}) for d in ids] if ids is not None else [saved]
                on = bool(data.get("on"))
                for target in targets:
                    if action == "mode" and (data.get("mode") in DEMO_MODES or (ids is not None and data.get("mode") == "")):
                        target["mode"] = data["mode"]
                        target["hold"] = clean(data.get("hold"), 30)
                    elif action in ("kiosk", "locked"):
                        target[action] = on
                        if on:
                            target["lockAt"] = at
                    elif action == "follow" and ids is not None:  # back to what all phones do
                        for key in DEMO_OWN:
                            target.pop(key, None)
                    elif action == "reset":
                        target["resetAt"] = at
                    elif action == "message":
                        target["message"] = {"text": clean(data.get("text"), 300), "style": "strip" if data.get("style") == "strip" else "slide"}
                    elif action == "update" and ids is not None and saved["apk"]:
                        target["updateAt"] = at
                    elif action == "remove" and ids is not None:
                        target["removeAt"] = at
                    elif action == "name" and device:
                        target["name"] = clean(data.get("name"), 40)
                    elif action == "setgroup" and device:
                        target["group"] = clean(data.get("name"), 40)
                    elif ids is None and action == "restart":
                        saved["epoch"] = at
                    elif ids is None and action == "idle":
                        saved["idleSeconds"] = max(15, min(600, int(data.get("idleSeconds") or 60)))
                    elif ids is None and action == "pin" and re.fullmatch(r"\d{4,8}", str(data.get("pin") or "")):
                        saved["pin"] = str(data["pin"])
                    elif ids is None and action == "steps" and isinstance(data.get("steps"), list):
                        saved["steps"] = [clean(x, 30) for x in data["steps"][:40] if isinstance(x, str)]
                        saved["epoch"] = at
                    elif ids is None and action in ("wave", "line"):
                        named = lambda d: (saved["devices"].get(d, {}).get("name") or _demo_devices.get(d, {}).get("model", ""), d)  # noqa: E731
                        for other in saved["devices"].values():
                            other.pop("offsetMs", None)
                        for i, d in enumerate(sorted(order, key=named)):
                            saved["devices"].setdefault(d, {})["offsetMs"] = i * gap
                    else:
                        error = "Unknown action for this target"
                if ids is None and action in ("mode", "kiosk", "locked"):
                    # For all phones: every phone's own choice of it goes, and a new choice starts the tour again from
                    # the intro (carrying on mid-tour at "Vaše farby" after holding the QR code looked broken).
                    for own in saved["devices"].values():
                        for key in (("mode", "hold") if action == "mode" else (action,)):
                            own.pop(key, None)
                    if action == "mode":
                        saved["epoch"] = at
            demo_write(change)
            if error:
                return self.error(400, error)
            audit(user["username"], f"demo phones{' ' + device if device else ' group ' + group if group else ''}: "
                                    f"{action} {data.get('mode', '')} {data.get('hold', '')} {data.get('on', '')}".strip())
            demo_push(pushed)
            return self.send(200, {"ok": True})
        if method == "POST" and route == "server/backup":
            return self.send(200, {"ok": True, "name": backup_db().name, "backups": list_backups()})
        if method == "GET" and route == "audit":
            with db() as conn:
                return self.send(200, {"entries": [dict(r) for r in conn.execute("SELECT * FROM audit_log ORDER BY id DESC LIMIT 300")]})
        if method == "GET" and route == "submissions":
            with db() as conn:
                rows = [dict(r, data=json.loads(r["data"])) for r in conn.execute(
                    "SELECT * FROM submissions ORDER BY status='new' DESC, id DESC LIMIT 300")]
                shots = {}
                for r in conn.execute("SELECT id, submission_id FROM submission_images ORDER BY id"):
                    shots.setdefault(r["submission_id"], []).append(r["id"])
            for r in rows:
                r["images"] = shots.get(r["id"], [])
            t = timetable.current
            for r in rows:  # the stops of a trip by name, for reading it
                if r["kind"] == "trip" and t is not None:
                    r["data"]["stopNames"] = [t.names[t.by_id[s]] if s in t.by_id else s for s, _ in r["data"]["stops"]]
            return self.send(200, {"submissions": rows})
        if method == "GET" and re.fullmatch(r"submissions/\d+/images/\d+", route):
            _, sub_id, _, image_id = route.split("/")
            with db() as conn:
                image = conn.execute("SELECT mime, data FROM submission_images WHERE id=? AND submission_id=?", (int(image_id), int(sub_id))).fetchone()
            if not image:
                return self.error(404, "No such image")
            # A rider's bytes: never sniffed, scripted or framed, even when opened on their own (as a bug report's).
            return self.send(200, bytes(image["data"]), image["mime"], {
                "Cache-Control": "private, max-age=86400", "Content-Security-Policy": "default-src 'none'; sandbox",
                "Content-Disposition": f'inline; filename="submission-{sub_id}-{image_id}.jpg"'})
        if method == "POST" and re.fullmatch(r"submissions/\d+/(approve|reject|done)", route):
            sid, action = int(route.split("/")[1]), route.split("/")[2]
            note = clean(self.json_body().get("note"), 500)
            status = {"approve": "approved", "reject": "rejected", "done": "done"}[action]
            with db() as conn:
                row = conn.execute("SELECT kind FROM submissions WHERE id=?", (sid,)).fetchone()
                if not row:
                    return self.error(404, "No such submission")
                conn.execute("UPDATE submissions SET status=?, note=?, reviewed_by=?, reviewed_at=? WHERE id=?",
                             (status, note, user["username"], now(), sid))
            if row["kind"] in ("stop", "trip") and status in ("approved", "rejected"):
                load_map_edits()
                rebuild_timetable()  # the stop or connection in (or out of) the timetable in about half a minute
            publish("submissions")
            return self.send(200, {"ok": True, "status": status})
        parts = route.strip("/").split("/")
        with db() as conn:
            if method == "GET" and route == "me":
                return self.send(200, {
                    "username": user["username"], "email": user["email"],
                    "oidcLinked": bool(user["oidc_sub"]), "oidcName": user["oidc_name"], "oidcOnly": bool(user["oidc_only"]),
                    "oidcEnabled": oidc_enabled(), "oidcLabel": setting("oidc_label"),
                    "smtp": smtp_label(), "adminEmail": setting("admin_email"),
                    "publicUrl": PUBLIC_URL, "role": user["role"],
                    "access": {tab: "".join(c for c in "rw" if can(user, tab, c)) for tab in TABS},
                    "rolesFromGroups": bool(setting("oidc_role_map").strip()) and bool(user["oidc_sub"]),
                })
            if method == "GET" and route == "stats":
                counts = {r["status"]: r["n"] for r in conn.execute("SELECT status, COUNT(*) n FROM bugs WHERE kind='bug' GROUP BY status")}
                ideas = {r["status"]: r["n"] for r in conn.execute("SELECT status, COUNT(*) n FROM bugs WHERE kind='feature' GROUP BY status")}
                active = conn.execute(
                    "SELECT COUNT(DISTINCT trip_key) FROM community_reports WHERE created_at>=?", (now() - COMMUNITY_WINDOW_S,)
                ).fetchone()[0]
                reports_today = conn.execute(
                    "SELECT COUNT(*) FROM community_reports WHERE created_at>=?", (now() - 86400,)
                ).fetchone()[0]
                waiting = conn.execute("SELECT COUNT(*) FROM submissions WHERE status='new'").fetchone()[0]
                shown = {"bugs": ("bugs", counts), "ideas": ("ideas", ideas), "activeTrips": ("community", active),
                         "reportsToday": ("community", reports_today), "submissions": ("submissions", waiting),
                         "mailUnread": ("mail", _mail_inbox.get("unread", 0))}
                return self.send(200, {k: v for k, (tab, v) in shown.items() if can(user, tab, "r")})
            if method == "GET" and route == "bugs":
                sql, args = "SELECT id, created_at, updated_at, status, category, title, name, email, platform, kind, lang, labels, fixed_in, app_version FROM bugs", []
                where = ["kind=?"]
                args.append(query.get("kind") if query.get("kind") in BUG_KINDS else "bug")
                if query.get("status") in BUG_STATUSES:
                    where.append("status=?")
                    args.append(query["status"])
                elif query.get("status") == "open":
                    where.append("status NOT IN ('resolved','closed')")
                if query.get("label"):
                    where.append("(','||labels||',') LIKE ?")
                    args.append("%," + clean(query["label"], 30).lower() + ",%")
                if query.get("q"):
                    where.append("(title LIKE ? OR description LIKE ? OR email LIKE ? OR name LIKE ?)")
                    args += ["%" + query["q"] + "%"] * 4
                if where:
                    sql += " WHERE " + " AND ".join(where)
                rows = conn.execute(sql + " ORDER BY updated_at DESC LIMIT 300", args).fetchall()
                return self.send(200, [dict(r, code=bug_code(r["id"])) for r in rows])
            if parts[0] == "bugs" and len(parts) >= 2 and parts[1].isdigit():
                return self.admin_bug(conn, user, method, int(parts[1]), "/".join(parts[2:]))
            if method == "GET" and route == "community/trips":
                # Default: the last 6 hours; ?day=YYYY-MM-DD for any past day, ?line= to narrow it.
                span = local_day_range(query["day"]) if query.get("day") else (now() - 6 * 3600, now() + 60)
                if not span:
                    return self.error(400, "day must be YYYY-MM-DD")
                sql = """SELECT trip_key, line, MIN(created_at) first, MAX(created_at) last, COUNT(*) n,
                         COUNT(DISTINCT reporter) riders FROM community_reports WHERE created_at>=? AND created_at<?"""
                args = list(span)
                if query.get("line"):
                    sql += " AND line=?"
                    args.append(clean(query["line"], 40))
                rows = conn.execute(sql + " GROUP BY trip_key ORDER BY last DESC LIMIT 300", args).fetchall()
                trips = []
                for r in rows:
                    last = conn.execute("""SELECT delay_s, stop_name FROM community_reports WHERE trip_key=?
                                           ORDER BY created_at DESC LIMIT 1""", (r["trip_key"],)).fetchone()
                    worst = conn.execute("SELECT MAX(delay_s) FROM community_reports WHERE trip_key=?", (r["trip_key"],)).fetchone()[0]
                    trips.append(dict(r, delay=trip_delay(conn, r["trip_key"]), history=trip_history(conn, r["trip_key"]),
                                      last_delay=last["delay_s"], last_stop=last["stop_name"], max_delay=worst))
                return self.send(200, trips)
            if method == "GET" and route == "community/reports":
                sql = "SELECT * FROM community_reports"
                args = []
                if query.get("trip"):
                    sql += " WHERE trip_key=?"
                    args.append(query["trip"])
                rows = conn.execute(sql + " ORDER BY created_at DESC LIMIT 300", args).fetchall()
                blocked = {r[0] for r in conn.execute("SELECT reporter FROM blocked_reporters")}
                return self.send(200, [dict(r, blocked=r["reporter"] in blocked) for r in rows])
            if method == "POST" and route == "community/delete":
                conn.execute("DELETE FROM community_reports WHERE id=?", (int(self.json_body()["id"]),))
                return self.send(200, {"ok": True})
            if method == "POST" and route == "community/block":
                data = self.json_body()
                reporter = clean(data.get("reporter"), 64)
                if data.get("unblock"):
                    conn.execute("DELETE FROM blocked_reporters WHERE reporter=?", (reporter,))
                else:
                    conn.execute("INSERT OR IGNORE INTO blocked_reporters VALUES (?,?)", (reporter, now()))
                return self.send(200, {"ok": True})
            if method == "POST" and route == "account/password":
                data = self.json_body()
                if not check_password(data.get("current", ""), user["password_hash"]):
                    return self.error(400, "Current password is wrong")
                if len(data.get("new", "")) < 10:
                    return self.error(400, "Use at least 10 characters")
                conn.execute("UPDATE users SET password_hash=? WHERE id=?", (hash_password(data["new"]), user["id"]))
                conn.execute("DELETE FROM sessions WHERE user_id=? AND token_hash<>?",
                             (user["id"], token_hash(self.cookies()["hub_session"])))
                return self.send(200, {"ok": True})
            if method == "POST" and route == "account/email":
                email = clean(self.json_body().get("email"), 200)
                if email and not EMAIL_RE.match(email):
                    return self.error(400, "Email address looks wrong")
                conn.execute("UPDATE users SET email=? WHERE id=?", (email, user["id"]))
                return self.send(200, {"ok": True})
            if method == "POST" and route == "account/unlink":
                if user["oidc_only"]:
                    return self.error(400, "Turn off \"Authentik only\" first, or you could not sign in at all")
                if setting("oidc_role_map").strip() and user["role"] != "admin":
                    return self.error(400, "Your access comes from your Authentik groups, so ask an admin to unlink you")
                conn.execute("UPDATE users SET oidc_sub=NULL, oidc_name='' WHERE id=?", (user["id"],))
                return self.send(200, {"ok": True})
            if method == "POST" and route == "account/oidc-only":
                enabled = bool(self.json_body().get("enabled"))
                if enabled and not (user["oidc_sub"] and oidc_enabled()):
                    return self.error(400, "Link your Authentik account first")
                conn.execute("UPDATE users SET oidc_only=? WHERE id=?", (int(enabled), user["id"]))
                if enabled:
                    # Password sessions end; only this one (and future Authentik ones) stay.
                    conn.execute("DELETE FROM sessions WHERE user_id=? AND token_hash<>?",
                                 (user["id"], token_hash(self.cookies()["hub_session"])))
                return self.send(200, {"ok": True})
            if method == "GET" and route == "admins":
                rows = conn.execute(
                    """SELECT id, username, email, oidc_name, oidc_only, created_at, role, perms, password_hash='!' AS invited,
                       (SELECT MAX(expires_at) FROM invites WHERE user_id=users.id) AS invite_expires
                       FROM users ORDER BY id"""
                ).fetchall()
                groups = bool(setting("oidc_role_map").strip())
                return self.send(200, [dict(r, me=r["id"] == user["id"], perms=json.loads(r["perms"]),
                                            fromGroups=groups and bool(r["oidc_name"])) for r in rows])
            if method == "POST" and route == "admins":
                data = self.json_body()
                username = clean(data.get("username"), 60)
                email = clean(data.get("email"), 200)
                if not re.fullmatch(r"[a-zA-Z0-9._-]{3,60}", username):
                    return self.error(400, "Username: 3 to 60 letters, digits, dots, dashes or underscores")
                if not EMAIL_RE.match(email):
                    return self.error(400, "Enter the email address the invitation goes to")
                role, perms = clean_access(data)
                try:
                    # "!" can never match a password: the account works only after the invite is accepted.
                    cur = conn.execute("INSERT INTO users(username, password_hash, email, created_at, role, perms) VALUES (?,?,?,?,?,?)",
                                       (username, "!", email, now(), role, perms))
                except sqlite3.IntegrityError:
                    return self.error(400, "That username is taken")
                invited = conn.execute("SELECT * FROM users WHERE id=?", (cur.lastrowid,)).fetchone()
                link, failed = self.send_invite(conn, invited, user)
                return self.send(201, {"ok": True, "link": link, "mailError": failed})
            if parts[0] == "admins" and len(parts) == 3 and parts[1].isdigit() and method == "POST":
                target = conn.execute("SELECT * FROM users WHERE id=?", (int(parts[1]),)).fetchone()
                if not target:
                    return self.error(404, "No such admin")
                if parts[2] == "resend":
                    if target["password_hash"] != "!":
                        return self.error(400, "This admin has already set a password")
                    link, failed = self.send_invite(conn, target, user)
                    return self.send(200, {"ok": True, "link": link, "mailError": failed})
                if parts[2] == "access":
                    if target["id"] == user["id"]:
                        return self.error(400, "Another admin has to change your own access")
                    role, perms = clean_access(self.json_body())
                    # Asked again in the one statement: two admins demoting each other can't both win.
                    done = conn.execute("UPDATE users SET role=?, perms=? WHERE id=? AND (SELECT role FROM users WHERE id=?)='admin'",
                                        (role, perms, target["id"], user["id"])).rowcount
                    if not done:
                        return self.error(403, "Your account can't do this")
                    map_room.kick(target["id"])
                    return self.send(200, {"ok": True})
                if parts[2] == "remove":
                    if target["id"] == user["id"]:
                        return self.error(400, "You can't remove yourself")
                    active = conn.execute("SELECT COUNT(*) FROM users WHERE role='admin' AND password_hash<>'!' AND id<>?", (target["id"],)).fetchone()[0]
                    if not active:
                        return self.error(400, "At least one admin with a password must stay")
                    if not conn.execute("DELETE FROM users WHERE id=? AND (SELECT role FROM users WHERE id=?)='admin'",
                                        (target["id"], user["id"])).rowcount:
                        return self.error(403, "Your account can't do this")
                    map_room.kick(target["id"])
                    return self.send(200, {"ok": True})
            if method == "GET" and route == "settings":
                values = {k: ("" if secret else setting(k)) for k, (_, _, secret) in SETTINGS.items()}
                values.update({k + "_set": bool(setting(k)) for k, (_, _, secret) in SETTINGS.items() if secret})
                return self.send(200, dict(values, redirect_uri=oidc_redirect_uri()))
            if method == "POST" and route == "settings":
                data = self.json_body()
                changes = {}
                for key, (_, _, secret) in SETTINGS.items():
                    if key not in data:
                        continue
                    value = clean(data[key], 4000 if key == "oidc_role_map" else 500)
                    if secret and not value and not data.get(key + "_clear"):
                        continue  # blank secret = keep the saved one
                    changes[key] = value
                role_rules(changes.get("oidc_role_map", ""))
                if "smtp_security" in changes and changes["smtp_security"] not in ("none", "starttls", "ssl"):
                    return self.error(400, "Security must be none, starttls or ssl")
                if "smtp_port" in changes and not changes["smtp_port"].isdigit():
                    return self.error(400, "Port must be a number")
                if "imap_security" in changes and changes["imap_security"] not in ("none", "starttls", "ssl"):
                    return self.error(400, "Security must be none, starttls or ssl")
                if "imap_port" in changes and not changes["imap_port"].isdigit():
                    return self.error(400, "Port must be a number")
                for key in ("admin_email", "mail_reply_to"):
                    if changes.get(key) and not all(EMAIL_RE.match(a.strip()) for a in changes[key].split(",")):
                        return self.error(400, "Check the email addresses")
                if changes.get("oidc_issuer"):
                    changes["oidc_issuer"] = normalize_issuer(changes["oidc_issuer"])
                if changes.get("oidc_issuer") and not changes["oidc_issuer"].startswith("https://"):
                    return self.error(400, "The issuer must be an https:// address")
                issuer = changes.get("oidc_issuer", setting("oidc_issuer"))
                client_id = changes.get("oidc_client_id", setting("oidc_client_id"))
                if bool(issuer) != bool(client_id):
                    return self.error(400, "Authentik needs both the issuer URL and the client ID (or neither)")
                if not changes.get("oidc_issuer", setting("oidc_issuer")) and conn.execute(
                        "SELECT 1 FROM users WHERE oidc_only=1").fetchone():
                    return self.error(400, "Some admins sign in with Authentik only; turn that off before removing Authentik")
                save_settings(conn, changes)
                return self.send(200, {"ok": True, "saved": sorted(changes)})
            if method == "POST" and route == "settings/test-oidc":
                if not oidc_enabled():
                    return self.error(400, "Save an issuer and client ID first")
                _discovery.clear()  # always check afresh
                try:
                    config = oidc_config()
                except ProviderError as error:
                    _discovery.clear()
                    return self.error(502, str(error))
                return self.send(200, {"ok": True, "issuer": config.get("issuer", "")})
            if method == "GET" and route == "templates":
                names = {r["name"]: dict(r) for r in conn.execute("SELECT name, updated_at, updated_by FROM email_templates")}
                return self.send(200, [
                    {"name": n, "label": label, "placeholders": ph, "custom": n in names,
                     "updated_at": names.get(n, {}).get("updated_at"), "updated_by": names.get(n, {}).get("updated_by")}
                    for n, (label, ph) in TEMPLATES.items()
                ])
            if parts[0] == "templates" and len(parts) >= 2 and parts[1] in TEMPLATES:
                name = parts[1]
                action = parts[2] if len(parts) > 2 else ""
                if method == "GET" and not action:
                    return self.send(200, {"name": name, "html": template_source(name), "default": default_template(name)})
                if method == "POST" and action == "preview":
                    return self.send(200, {"html": render_template(name, sample_values(name, user), self.json_body(400_000).get("html", ""))})
                if method == "POST" and action == "save":
                    source = str(self.json_body(400_000).get("html", ""))
                    if not source.strip():
                        return self.error(400, "The template is empty")
                    conn.execute("""INSERT INTO email_templates(name, html, updated_at, updated_by) VALUES (?,?,?,?)
                                    ON CONFLICT(name) DO UPDATE SET html=excluded.html, updated_at=excluded.updated_at,
                                    updated_by=excluded.updated_by""", (name, source, now(), user["username"]))
                    return self.send(200, {"ok": True})
                if method == "POST" and action == "reset":
                    conn.execute("DELETE FROM email_templates WHERE name=?", (name,))
                    return self.send(200, {"ok": True})
            if method == "GET" and route == "site":
                edited = {(r["name"], r["lang"]): dict(r) for r in conn.execute("SELECT name, lang, updated_at, updated_by FROM site_pages")}
                return self.send(200, [
                    {"name": n, "lang": lang, "label": p[1][lang][0], "url": site_url(n, lang), "custom": (n, lang) in edited,
                     "updated_at": edited.get((n, lang), {}).get("updated_at"), "updated_by": edited.get((n, lang), {}).get("updated_by")}
                    for n, p in SITE_PAGES.items() for lang in SITE_LANGS
                ])
            if parts[0] == "site" and len(parts) >= 3 and parts[1] in SITE_PAGES and parts[2] in SITE_LANGS:
                name, lang = parts[1], parts[2]
                action = parts[3] if len(parts) > 3 else ""
                if method == "GET" and not action:
                    return self.send(200, {"name": name, "lang": lang, "html": site_source(name, lang), "default": site_default(name, lang)})
                if method == "POST" and action == "preview":
                    return self.send(200, {"html": render_site(name, lang, str(self.json_body(400_000).get("html", "")))})
                if method == "POST" and action == "save":
                    source = str(self.json_body(400_000).get("html", ""))
                    if not source.strip():
                        return self.error(400, "The page is empty")
                    conn.execute("""INSERT INTO site_pages(name, lang, html, updated_at, updated_by) VALUES (?,?,?,?,?)
                                    ON CONFLICT(name, lang) DO UPDATE SET html=excluded.html, updated_at=excluded.updated_at,
                                    updated_by=excluded.updated_by""", (name, lang, source, now(), user["username"]))
                    return self.send(200, {"ok": True})
                if method == "POST" and action == "reset":
                    conn.execute("DELETE FROM site_pages WHERE name=? AND lang=?", (name, lang))
                    return self.send(200, {"ok": True})
            if method == "POST" and route == "mail/test":
                to = user["email"] or setting("admin_email")
                if not to:
                    return self.error(400, "Add your email address first")
                try:
                    send_mail_now(to, "emhub test email", render_template("test", sample_values("test", user)))
                except Exception as error:  # noqa: BLE001
                    return self.error(502, f"Sending failed: {error}")
                return self.send(200, {"ok": True, "to": to})
            if method == "POST" and route == "preview":
                data = self.json_body()
                bug = conn.execute("SELECT * FROM bugs WHERE id=?", (int(data.get("bugId") or 0),)).fetchone()
                if not bug:
                    return self.error(404, "No such bug")
                values = bug_values(bug, reply_html=paragraphs(data.get("body", "")), agent=user["username"])
                return self.send(200, {"html": render_template(user_template("user_reply", values), values)})
        self.error(404, "Not found")

    def mailbox(self, user, method, route, query):
        """The Mail tab: the shared mailbox through IMAP, replies through the same SMTP as every other email."""
        try:
            conn = imap_connect()
        except ValueError as error:
            return self.error(503, str(error))
        except (OSError, imaplib.IMAP4.error) as error:
            return self.error(502, f"Can't reach the mailbox ({error}). Is Proton Bridge running?")
        try:
            folder = query.get("folder") or "INBOX"
            if method == "GET" and route == "mailbox/folders":
                folders = mail_folders(conn)
                return self.send(200, {"folders": folders, "names": {f: imap_name(f) for f in folders}, "address": setting("mail_from")})
            if method == "GET" and route == "mailbox/list":
                page = int(query["page"]) if str(query.get("page", "")).isdigit() else 0
                return self.send(200, mail_list(conn, folder, one_line(query.get("q"), 100), page))
            if method == "GET" and route == "mailbox/message":
                msg = mail_fetch(conn, folder, int(query.get("uid") or 0), can(user, "mail", "w"))
                return self.send(200, mail_view(msg))
            if method == "GET" and route == "mailbox/attachment":
                parts = list(mail_fetch(conn, folder, int(query.get("uid") or 0), False).iter_attachments())
                n = int(query.get("n") or 0)
                if not 0 <= n < len(parts):
                    return self.error(404, "No such attachment")
                name = re.sub(r"[^\w.\- ]+", "_", parts[n].get_filename() or "attachment")[:100]
                # Always a download, never shown here: an attached page could otherwise run on the dashboard's address.
                return self.send(200, parts[n].get_payload(decode=True) or b"", "application/octet-stream",
                                 {"Content-Disposition": f'attachment; filename="{name}"'})
            if method == "POST" and route == "mailbox/send":
                data = self.json_body()
                msg, to = mail_compose(conn, data)
                try:
                    smtp_send(msg)
                except Exception as error:  # noqa: BLE001 - shown to the sender, nothing is lost
                    return self.error(502, f"Not sent: {error}")
                original = data.get("replyTo") or {}
                if original.get("uid"):
                    imap_select(conn, original.get("folder") or "INBOX", readonly=False)
                    conn.uid("STORE", str(int(original["uid"])), "+FLAGS", "(\\Answered)")
                if data.get("draftUid"):
                    mail_drop_draft(conn, data["draftUid"])
                audit(user["username"], f"mail to {', '.join(to)}: {msg['Subject']}")
                return self.send(200, {"ok": True})
            if method == "POST" and route == "mailbox/draft":
                # Saved in the mailbox's Drafts, so it's there in Proton too; saving again replaces it.
                data = self.json_body()
                msg, _ = mail_compose(conn, data, draft=True)
                status, answer = conn.append(imap_folder("Drafts"), "(\\Draft \\Seen)", None, msg.as_bytes())
                if status != "OK":
                    return self.error(502, "The mailbox didn't save the draft")
                if data.get("draftUid"):
                    mail_drop_draft(conn, data["draftUid"])
                new_uid = re.search(rb"APPENDUID \d+ (\d+)", b" ".join(a for a in answer if isinstance(a, bytes)))
                return self.send(200, {"ok": True, "uid": int(new_uid.group(1)) if new_uid else None})
            if method == "POST" and route == "mailbox/move":
                data = self.json_body()
                imap_select(conn, data.get("folder") or "INBOX", readonly=False)
                target = data.get("to")
                if target not in mail_folders(conn):
                    return self.error(400, "Unknown folder")
                status, _ = conn.uid("MOVE", str(int(data.get("uid") or 0)), imap_folder(target))
                if status != "OK":
                    return self.error(502, "The mailbox refused to move it")
                audit(user["username"], f"mail moved to {target}")
                return self.send(200, {"ok": True})
            return self.error(404, "Not found")
        except (ValueError, LookupError) as error:
            return self.error(400, str(error))
        except (OSError, imaplib.IMAP4.error) as error:
            return self.error(502, f"The mailbox didn't answer ({error})")
        finally:
            try:
                if method == "POST" or route == "mailbox/message":
                    mail_inbox_status(conn)  # read, moved or replied: the count changes for everyone now
                conn.logout()
            except Exception:  # noqa: BLE001
                pass

    def map_api(self, user, method, route, query):
        """The dashboard's map: stops, buses now, a trip's way; moving stops and drawing or snapping road traces."""
        if method == "GET" and route == "live":
            return self.map_socket(user, query)
        t = timetable.current
        if t is None:
            return self.error(503, "Timetable is loading, try again in a minute")
        tab = self.headers.get("X-Map-Tab") or ""

        def changed(**what):
            """Tell the others on the map (not this tab) what was just saved."""
            map_room.push({"type": "changed", "by": user["oidc_name"] or user["username"], **what}, skip_tab=tab)

        def box():
            south, west, north, east = (float(x) for x in (query.get("bbox") or "").split(","))
            return south, west, north, east
        if method == "GET" and route == "stations":
            return self.send(200, {"stations": t.stations_in(*box())})
        if method == "GET" and route == "lines":
            return self.send(200, {"routes": t.line_routes(query.get("q") or "")})
        if method == "GET" and route == "todo":
            return self.send(200, map_todo(t))
        if method == "GET" and route == "history":
            with db() as conn:
                rows = [dict(r) for r in conn.execute("SELECT id, created_at, username, action, tbl, key, undone_at FROM map_history ORDER BY id DESC LIMIT 200")]
            for row in rows:  # stop ids and parts by name, for reading
                ids = row["key"].split(">") if ">" in row["key"] else [row["key"]]
                row["what"] = " → ".join(t.names[t.by_id[x]] if x in t.by_id else x for x in ids)
            return self.send(200, {"history": rows})
        if method == "GET" and route == "bulk":
            ops = sorted({trip[4] for trip in t.trips if trip[4]})
            return self.send(200, {"status": dict(bulk, limit=BULK_LIMIT), "operators": ops})
        if method == "GET" and route == "vehicles":
            with db() as conn:
                reported = {r[0] for r in conn.execute("SELECT DISTINCT trip_key FROM community_reports WHERE created_at>=?",
                                                       (now() - COMMUNITY_WINDOW_S,))}
                cache = {}

                def delay_of(keys):
                    for key in keys:
                        if key in reported:
                            if key not in cache:
                                cache[key] = trip_delay(conn, key)
                            if cache[key]:
                                return cache[key]
                    return None
                return self.send(200, {"vehicles": t.vehicles(int(time.time()), box(), delay_of, sadzv.vehicles()), "at": now()})
        if method == "GET" and route == "station":
            s = t.by_id.get(query.get("id") or "")
            map_loaded(tab, "station")
            return self.send(200, t.station_detail(s)) if s is not None else self.error(404, "No such stop")
        if method == "GET" and route == "trip":
            shape = t.trip_shape(query.get("id") or "") if re.fullmatch(r"[^:]+:.+:\d{8}", query.get("id") or "") else None
            if not query.get("peek"):  # peek: only the lines drawn again, the panel still shows what it had
                map_loaded(tab, "trip")
            return self.send(200, shape) if shape else self.error(404, "No such trip")
        if method != "POST":
            return self.error(404, "Not found")
        data = self.json_body()
        if route in ("stop", "stop/reset"):
            s = t.by_id.get(str(data.get("id")))
            if s is None:
                return self.error(404, "No such stop")
            sid = t.station_ids[s]
            with db() as conn:
                if route == "stop/reset":
                    old = conn.execute("SELECT orig_lat, orig_lon FROM map_stops WHERE station_id=?", (sid,)).fetchone()
                    conn.execute("DELETE FROM map_stops WHERE station_id=?", (sid,))
                    if old and old["orig_lat"] is not None:
                        t.lat[s], t.lon[s] = old["orig_lat"], old["orig_lon"]  # where the timetable had it
                else:
                    lat, lon = float(data["lat"]), float(data["lon"])
                    if not (47 < lat < 51 and 16 < lon < 23.5):
                        return self.error(400, "That's outside Slovakia")
                    old = conn.execute("SELECT orig_lat, orig_lon FROM map_stops WHERE station_id=?", (sid,)).fetchone()
                    orig = (old["orig_lat"], old["orig_lon"]) if old else (t.lat[s], t.lon[s])
                    conn.execute("""INSERT INTO map_stops(station_id, name, lat, lon, orig_lat, orig_lon, updated_by, updated_at)
                                    VALUES (?,?,?,?,?,?,?,?) ON CONFLICT(station_id) DO UPDATE SET lat=excluded.lat, lon=excluded.lon,
                                    updated_by=excluded.updated_by, updated_at=excluded.updated_at""",
                                 (sid, t.names[s], lat, lon, orig[0], orig[1], user["username"], now()))
                    t.lat[s], t.lon[s] = lat, lon  # in use right away; the rebuild keeps it
            load_map_edits()
            changed(station=sid)
            return self.send(200, t.station_json(s))
        m_undo = re.fullmatch(r"history/(\d+)/undo", route)
        if m_undo:
            with db() as conn:
                entry = conn.execute("SELECT * FROM map_history WHERE id=?", (int(m_undo.group(1)),)).fetchone()
            if not entry:
                return self.error(404, "No such change")
            if entry["undone_at"]:
                return self.error(409, "Already undone")
            newer = map_row(entry["tbl"], entry["key_col"], entry["key"])
            if (json.dumps(newer) if newer else None) != entry["after"]:
                return self.error(409, "Changed again since: undo the newer change first")
            undo_map_change(dict(entry))
            load_map_edits()
            t.apply_station_edits()
            t.apply_routes()
            if entry["tbl"] == "map_stops":
                rebuild_timetable()  # a stop's place is used across the timetable
            changed(segment=entry["key"] if ">" in entry["key"] else None, station=None if ">" in entry["key"] else entry["key"])
            return self.send(200, {"ok": True})
        if route == "bulk":
            if bulk.get("running"):
                return self.error(409, f"Already snapping {bulk.get('operator')}")
            operator = one_line(data.get("operator"), 120)
            if operator == "stop":
                bulk["running"] = False
                return self.send(200, {"ok": True})
            if not any(trip[4] == operator for trip in t.trips):
                return self.error(400, "No such operator in the timetable")
            again = data.get("again") is True
            if not again and not bulk_parts(t, operator):
                # nothing straight is left: the dashboard asks whether to snap the operator's snapped parts once more
                return self.send(200, {"ok": True, "total": 0, "snapped": len(bulk_parts(t, operator, True))})
            bulk_snap(operator, user["username"], again=again)
            return self.send(202, {"ok": True, "total": bulk.get("total", 0)})
        if route == "station":
            # A station's extra places, zone and central flag; fields left out stay as they are.
            s = t.by_id.get(str(data.get("id")))
            if s is None:
                return self.error(404, "No such stop")
            sid = t.station_ids[s]
            with db() as conn:
                row = conn.execute("SELECT name, data FROM map_stations WHERE station_id=?", (sid,)).fetchone()
                current = json.loads(row["data"]) if row else {}
                own_name = t.orig_names.get(s, t.names[s])  # the timetable's: a later timetable finds the stop by it
                if "rename" in data:  # "" or the timetable's own name: back to the timetable's
                    name = one_line(data["rename"], 80)
                    current["rename"] = "" if name == own_name else name
                if "deleted" in data:
                    current["deleted"] = bool(data["deleted"])
                if "places" in data:
                    current["places"] = [clean_place(p) for p in (data["places"] or [])][:100]
                if "zone" in data:
                    current["zone"] = clean_zone(data["zone"])
                if "central" in data:
                    current["central"] = bool(data["central"])
                if not current.get("central"):  # no longer central: its sub-stations are ordinary stops again
                    conn.execute("DELETE FROM map_children WHERE parent_id=?", (sid,))
                if not any(current.get(k) for k in ("places", "zone", "central", "rename", "deleted")):
                    conn.execute("DELETE FROM map_stations WHERE station_id=?", (sid,))
                else:
                    conn.execute("""INSERT INTO map_stations(station_id, name, data, updated_by, updated_at) VALUES (?,?,?,?,?)
                                    ON CONFLICT(station_id) DO UPDATE SET data=excluded.data, updated_by=excluded.updated_by,
                                    updated_at=excluded.updated_at""", (sid, own_name, json.dumps(current), user["username"], now()))
            load_map_edits()
            t.apply_station_edits()
            changed(station=sid)
            return self.send(200, t.station_detail(s))
        if route in ("child", "child/remove"):
            # A central station's sub-station: another stop that is its platform for some lines.
            child = t.by_id.get(str(data.get("child")))
            if child is None:
                return self.error(404, "No such stop")
            with db() as conn:
                if route == "child/remove":
                    conn.execute("DELETE FROM map_children WHERE child_id=?", (t.station_ids[child],))
                else:
                    parent = t.by_id.get(str(data.get("parent")))
                    if parent is None or parent == child:
                        return self.error(400, "Pick another stop as the central one")
                    if parent not in t.central:
                        return self.error(400, "Make the station central first")
                    if child in t.central:
                        return self.error(400, "A central station can't be a sub-station")
                    conn.execute("""INSERT INTO map_children(child_id, name, parent_id, data, updated_by, updated_at) VALUES (?,?,?,?,?,?)
                                    ON CONFLICT(child_id) DO UPDATE SET parent_id=excluded.parent_id, data=excluded.data,
                                    updated_by=excluded.updated_by, updated_at=excluded.updated_at""",
                                 (t.station_ids[child], t.names[child], t.station_ids[parent],
                                  json.dumps(platform_fields(data)), user["username"], now()))
            load_map_edits()
            t.apply_station_edits()
            changed(station=t.station_ids[t.parent_of[child][0]] if child in t.parent_of else str(data.get("parent") or ""),
                    child=t.station_ids[child])
            return self.send(200, t.station_detail(t.parent_of[child][0]) if child in t.parent_of else t.station_detail(child))
        if route in ("segment", "segment/reset"):
            key = f"{data.get('from')}>{data.get('to')}"
            if data.get("from") not in t.by_id or data.get("to") not in t.by_id:
                return self.error(404, "No such stop")
            with db() as conn:
                points = None
                if route == "segment/reset":
                    conn.execute("DELETE FROM map_segments WHERE segment=?", (key,))
                else:
                    points = [[float(p[0]), float(p[1])] for p in data.get("points") or []][:2000]
                    conn.execute("""INSERT INTO map_segments(segment, points, source, updated_by, updated_at) VALUES (?,?,?,?,?)
                                    ON CONFLICT(segment) DO UPDATE SET points=excluded.points, source=excluded.source,
                                    updated_by=excluded.updated_by, updated_at=excluded.updated_at""",
                                 (key, json.dumps(points), "manual", user["username"], now()))
            set_trace(key, points)
            changed(segment=key)
            return self.send(200, {"ok": True})
        if route == "via":
            # Checkpoints for one stop-to-stop part: snapping goes through them in order ([] removes them).
            key = f"{data.get('from')}>{data.get('to')}"
            if data.get("from") not in t.by_id or data.get("to") not in t.by_id:
                return self.error(404, "No such stop")
            try:
                points = [[round(float(p[0]), 6), round(float(p[1]), 6)] for p in data.get("points") or []][:25]
            except (TypeError, ValueError, IndexError):
                return self.error(400, "Checkpoints are [lat, lon] pairs")
            if any(not (47 < p[0] < 51 and 16 < p[1] < 23.5) for p in points):
                return self.error(400, "A checkpoint is outside Slovakia")
            with db() as conn:
                if points:
                    conn.execute("""INSERT INTO map_vias(segment, points, updated_by, updated_at) VALUES (?,?,?,?)
                                    ON CONFLICT(segment) DO UPDATE SET points=excluded.points, updated_by=excluded.updated_by,
                                    updated_at=excluded.updated_at""", (key, json.dumps(points), user["username"], now()))
                else:
                    conn.execute("DELETE FROM map_vias WHERE segment=?", (key,))
            load_map_edits()
            changed(segment=key)
            return self.send(200, {"ok": True})
        if route == "way":
            # 1.51.0: what riders read on a bus (line number, headsign, operator) and whether it runs at all, for one way
            # of a line or (scope "line") all of them. Fields left out stay; "" goes back to the timetable's.
            key = way_edit_key(t, data)
            if not key:
                return self.error(400, "A rider's submitted connection is changed in Submissions, not here")
            with db() as conn:
                row = conn.execute("SELECT data FROM map_ways WHERE way_key=?", (key,)).fetchone()
                current = json.loads(row["data"]) if row else {}
                for field, limit in (("line", 12), ("headsign", 80), ("operator", 80)):
                    if field in data:
                        current[field] = one_line(data[field], limit)
                if "hidden" in data:
                    current["hidden"] = bool(data["hidden"])
                current = {k: v for k, v in current.items() if v}
                if not current:
                    conn.execute("DELETE FROM map_ways WHERE way_key=?", (key,))
                else:
                    conn.execute("""INSERT INTO map_ways(way_key, data, updated_by, updated_at) VALUES (?,?,?,?)
                                    ON CONFLICT(way_key) DO UPDATE SET data=excluded.data, updated_by=excluded.updated_by,
                                    updated_at=excluded.updated_at""", (key, json.dumps(current), user["username"], now()))
            load_map_edits()
            t.apply_routes()
            changed(trip=str(data.get("trip")), route=key)
            return self.send(200, {"ok": True})
        if route == "route":
            # A way's stops set by hand (S.A.D. leaves some out, a regional feed may too); [] goes back to the timetable's.
            key = t.route_key(str(data.get("trip") or ""))
            if not key:
                return self.error(400, "A rider's submitted connection is changed in Submissions, not here")
            stations = [str(x) for x in data.get("stations") or [] if str(x) in t.by_id][:120]
            with db() as conn:
                if len(stations) < 2:
                    conn.execute("DELETE FROM map_routes WHERE route_key=?", (key,))
                else:
                    conn.execute("""INSERT INTO map_routes(route_key, stations, updated_by, updated_at) VALUES (?,?,?,?)
                                    ON CONFLICT(route_key) DO UPDATE SET stations=excluded.stations, updated_by=excluded.updated_by,
                                    updated_at=excluded.updated_at""", (key, json.dumps(stations), user["username"], now()))
            load_map_edits()
            t.apply_routes()
            changed(trip=str(data.get("trip")), route=key)
            return self.send(200, {"ok": True})
        if route == "snap":
            # Every stop-to-stop part of the trip along the roads (OSRM), except parts drawn by hand.
            shape = t.trip_shape(str(data.get("id") or ""))
            if not shape:
                return self.error(404, "No such trip")
            done, failed = 0, 0

            def drawn_by_hand(key):
                with db() as conn:
                    return conn.execute("SELECT 1 FROM map_segments WHERE segment=? AND source='manual'", (key,)).fetchone() is not None
            for seg in shape["segments"]:
                key = f"{seg['from']}>{seg['to']}"
                # One part only (the dashboard goes part by part, to show its progress).
                if data.get("from") and (seg["from"], seg["to"]) != (data.get("from"), data.get("to")):
                    continue
                if len(seg["points"]) < 2 or (data.get("keep") and seg["traced"]) or (drawn_by_hand(key) and not data.get("force")):
                    continue
                # 1.58.0: a train part follows the railway (gtfs.sk); the road router would pull it onto a road.
                if key in timetable.rail_traces and not data.get("force"):
                    continue
                try:
                    # Not under the map lock: several people snap at once, and the others' saves go on meanwhile.
                    points = snap_segment(seg["points"][0], seg["points"][-1],
                                          other_ends=[p[:2] for p in t.free_spots(t.by_id[seg["to"]])],
                                          via=timetable.edits.get("vias", {}).get(key, ()))
                except ProviderError:
                    points = False  # the router not answering: what was there stays
                with _map_lock:
                    # Looked at again now: a part drawn by hand while this one was routed stays as drawn.
                    if drawn_by_hand(key) and not data.get("force"):
                        continue
                    with db() as conn:
                        if not points:
                            if points is None:
                                # No sensible way: an earlier snap that went wrong goes too (a straight line until drawn by hand).
                                if conn.execute("DELETE FROM map_segments WHERE segment=? AND source='osrm'", (key,)).rowcount:
                                    set_trace(key, None)
                            failed += 1
                            continue
                        conn.execute("""INSERT INTO map_segments(segment, points, source, updated_by, updated_at) VALUES (?,?,?,?,?)
                                        ON CONFLICT(segment) DO UPDATE SET points=excluded.points, source=excluded.source,
                                        updated_by=excluded.updated_by, updated_at=excluded.updated_at""",
                                     (key, json.dumps(points), "osrm", user["username"], now()))
                    set_trace(key, points)
                    done += 1
                time.sleep(ROUTER_PAUSE)  # the public routers ask for at most one request a second
            if done or failed:
                changed(trip=str(data.get("id")), segment=f"{data.get('from')}>{data.get('to')}" if data.get("from") else None)
            return self.send(200, {"snapped": done, "failed": failed, "trip": t.trip_shape(str(data.get("id")))})
        return self.error(404, "Not found")

    def admin_bug(self, conn, user, method, bug_id, action):
        bug = conn.execute("SELECT * FROM bugs WHERE id=?", (bug_id,)).fetchone()
        if not bug:
            return self.error(404, "No such bug")
        if method == "GET" and not action:
            messages = conn.execute("SELECT * FROM bug_messages WHERE bug_id=? ORDER BY id", (bug_id,)).fetchall()
            images = conn.execute("SELECT id, mime, length(data) size FROM bug_images WHERE bug_id=? ORDER BY id", (bug_id,)).fetchall()
            return self.send(200, dict(bug, code=bug_code(bug_id), messages=[dict(m) for m in messages],
                                       images=[dict(i) for i in images], lang=bug_lang(bug), similar=similar_bugs(conn, bug),
                                       video={"size": video_of(bug_id).stat().st_size} if video_of(bug_id) else None))
        if method == "GET" and action == "video":
            file = video_of(bug_id)
            if not file:
                return self.error(404, "No video")
            blob, total = file.read_bytes(), file.stat().st_size
            headers = {"Cache-Control": "private, max-age=86400", "Content-Security-Policy": "default-src 'none'; sandbox",
                       "Accept-Ranges": "bytes", "Content-Disposition": f'inline; filename="{bug_code(bug_id)}{file.suffix}"'}
            m = re.fullmatch(r"bytes=(\d*)-(\d*)", self.headers.get("Range") or "")
            if m and (m[1] or m[2]):
                first, last = (int(m[1]), min(int(m[2] or total - 1), total - 1)) if m[1] else (max(0, total - int(m[2])), total - 1)
                if first > last:
                    return self.send(416, b"", "text/plain", {"Content-Range": f"bytes */{total}"})
                headers["Content-Range"] = f"bytes {first}-{last}/{total}"
                return self.send(206, blob[first:last + 1], "video/quicktime" if file.suffix == ".mov" else "video/mp4", headers)
            return self.send(200, blob, "video/quicktime" if file.suffix == ".mov" else "video/mp4", headers)
        if method == "GET" and action.startswith("images/") and action[7:].isdigit():
            image = conn.execute("SELECT mime, data FROM bug_images WHERE id=? AND bug_id=?", (int(action[7:]), bug_id)).fetchone()
            if not image:
                return self.error(404, "No such image")
            # Reporter-supplied bytes: never sniffed, scripted or framed, even when opened on their own.
            return self.send(200, bytes(image["data"]), image["mime"], {
                "Cache-Control": "private, max-age=86400", "Content-Security-Policy": "default-src 'none'; sandbox",
                "Content-Disposition": f'inline; filename="{bug_code(bug_id)}-{action[7:]}.jpg"'})
        if method != "POST":
            return self.error(404, "Not found")
        data = self.json_body()
        t = now()
        status = data.get("status") if data.get("status") in BUG_STATUSES else bug["status"]
        if action == "reply":
            body = clean(data.get("body"), 20_000)
            if not body:
                return self.error(400, "Write a reply first")
            if not bug["email"]:
                return self.error(400, "This reporter left no email address")
            cur = conn.execute(
                "INSERT INTO bug_messages(bug_id, created_at, kind, author, body, mail_status) VALUES (?,?,?,?,?,?)",
                (bug_id, t, "reply", user["username"], body, "queued"),
            )
            conn.execute("UPDATE bugs SET status=?, updated_at=? WHERE id=?", (status, t, bug_id))
            reply_mail(conn, cur.lastrowid, user["username"], user["email"])
            return self.send(200, {"ok": True})
        if action == "meta":
            # The reporter's language (which emails they get), labels, and the version the fix ships in.
            lang = data.get("lang") if data.get("lang") in ("sk", "en") else bug["lang"]
            labels = ",".join(dict.fromkeys(x for x in (one_line(v, 30).lower() for v in str(data.get("labels", bug["labels"])).split(",")) if x))[:300]
            fixed_in = one_line(data.get("fixedIn", bug["fixed_in"]), 20)
            if fixed_in and not re.fullmatch(r"\d+(\.\d+){1,3}", fixed_in):
                return self.error(400, "A version looks like 2.17.1")
            # A version set: it waits for that release; taken off again: back to being worked on.
            if fixed_in and bug["status"] not in ("resolved", "closed"):
                status = "awaiting_release"
            elif not fixed_in and bug["status"] == "awaiting_release":
                status = "in_progress"
            else:
                status = bug["status"]
            conn.execute("UPDATE bugs SET lang=?, labels=?, fixed_in=?, status=?, updated_at=? WHERE id=?",
                         (lang, labels, fixed_in, status, t, bug_id))
            if status != bug["status"]:
                conn.execute("INSERT INTO bug_messages(bug_id, created_at, kind, author, body) VALUES (?,?,?,?,?)",
                             (bug_id, t, "status", user["username"], f"{bug['status']} -> {status}"))
            return self.send(200, {"ok": True})
        if action == "note":
            body = clean(data.get("body"), 20_000)
            if not body:
                return self.error(400, "Write a note first")
            conn.execute("INSERT INTO bug_messages(bug_id, created_at, kind, author, body) VALUES (?,?,?,?,?)",
                         (bug_id, t, "note", user["username"], body))
            conn.execute("UPDATE bugs SET updated_at=? WHERE id=?", (t, bug_id))
            return self.send(200, {"ok": True})
        if action == "status":
            if status == bug["status"]:
                return self.send(200, {"ok": True})
            notify = bool(data.get("notify")) and bool(bug["email"])
            cur = conn.execute(
                "INSERT INTO bug_messages(bug_id, created_at, kind, author, body, mail_status) VALUES (?,?,?,?,?,?)",
                (bug_id, t, "status", user["username"], f"{bug['status']} -> {status}", "queued" if notify else ""),
            )
            conn.execute("UPDATE bugs SET status=?, updated_at=? WHERE id=?", (status, t, bug_id))
            if notify:
                status_mail(conn, cur.lastrowid)
            return self.send(200, {"ok": True})
        self.error(404, "Not found")


def crash_signature(logs):
    """The exception of a crash in the logs ("java.lang.IllegalStateException: ..."), without numbers, or ''."""
    m = re.search(r"FATAL EXCEPTION[\s\S]{0,400}?\n.*?((?:[\w$]+\.)+[\w$]*(?:Exception|Error)\b[^\n]*)", logs or "")
    return re.sub(r"\d+", "#", m.group(1).strip())[:200] if m else ""


def similar_bugs(conn, bug, limit=5):
    """Other reports that may be the same problem: the same crash, or mostly the same words in the title."""
    words = lambda text: {w for w in re.findall(r"\w{3,}", text.lower())}  # noqa: E731
    mine, crash = words(bug["title"]), crash_signature(bug["logs"])
    found = []
    for o in conn.execute("SELECT id, title, status, logs FROM bugs WHERE id<>? AND kind=? ORDER BY id DESC LIMIT 400",
                          (bug["id"], bug["kind"])):
        theirs = words(o["title"])
        overlap = len(mine & theirs) / max(1, len(mine | theirs))
        same_crash = bool(crash) and crash == crash_signature(o["logs"])
        if same_crash or overlap >= 0.5:
            found.append((same_crash, overlap, {"id": o["id"], "code": bug_code(o["id"]), "title": o["title"],
                                                 "status": o["status"], "why": "same crash" if same_crash else "similar title"}))
    found.sort(key=lambda x: (not x[0], -x[1]))
    return [f[2] for f in found[:limit]]


def release_draft(conn, version):
    """Play notes from the bugs and suggestions fixed in [version]: bullet lists in English and Slovak, to edit."""
    rows = conn.execute("SELECT id, kind, title, lang FROM bugs WHERE fixed_in=? ORDER BY kind DESC, id", (version,)).fetchall()
    items = [dict(r, code=bug_code(r["id"])) for r in rows]
    fixes = [r for r in items if r["kind"] == "bug"]
    ideas = [r for r in items if r["kind"] == "feature"]

    def notes(new, fixed):
        lines = [f"• {x['title']}" for x in ideas] + [f"• {fixed}: {x['title']}" for x in fixes]
        return "\n".join(lines) if lines else ""
    return {"version": version, "items": items, "en": notes("New", "Fixed"), "sk": notes("Nové", "Opravené")}


# ------------------------------------------------------------------ server health and database backups

STARTED = time.time()
BACKUP_DIR = Path(ENV("HUB_BACKUP_DIR", str(Path(DB_PATH).parent / "backups")))
BACKUP_KEEP = 14
timings = {}  # "app: timetable/plan" -> [requests, total ms, slowest ms, ms spent sending], since the server started
recent_errors = deque(maxlen=30)
app_versions = {}  # X-App-Version -> requests since the server started


def route_group(path):
    """ "app: timetable/plan", "admin: bugs/#": two parts of the route, numbers as #, so the table stays small."""
    parts = ["#" if p.isdigit() else p for p in path.strip("/").split("/")]
    if parts[:2] == ["api", "v1"]:
        return "app: " + "/".join(parts[2:4])
    if parts[:2] == ["admin", "api"]:
        return "admin: " + "/".join(parts[2:4])
    return "pages"


def note_error(where):
    recent_errors.appendleft({"at": now(), "where": where, "error": traceback.format_exc()[-2000:]})


def backup_db():
    """A consistent copy of the database (sqlite's online backup) in BACKUP_DIR; keeps the newest BACKUP_KEEP."""
    BACKUP_DIR.mkdir(parents=True, exist_ok=True)
    target = BACKUP_DIR / f"hub-{datetime.now(LOCAL_ZONE):%Y-%m-%d-%H%M%S}.db"
    src, dst = db(), sqlite3.connect(target)
    try:
        src.backup(dst)
    finally:
        dst.close()
        src.close()
    for old in sorted(BACKUP_DIR.glob("hub-*.db"))[:-BACKUP_KEEP]:
        old.unlink()
    return target


def list_backups():
    return [{"name": p.name, "size": p.stat().st_size, "at": int(p.stat().st_mtime)} for p in sorted(BACKUP_DIR.glob("hub-*.db"), reverse=True)]


def backup_worker():
    """A backup once a day. ponytail: hourly check of the newest backup's age, so the hour drifts with restarts."""
    time.sleep(60)
    while True:
        try:
            newest = max((p.stat().st_mtime for p in BACKUP_DIR.glob("hub-*.db")), default=0)
            if time.time() - newest > 23.5 * 3600:
                print(f"[emhub] database backup {backup_db().name}", flush=True)
        except Exception:  # noqa: BLE001 - try again in an hour; shown on the Server page
            traceback.print_exc()
            note_error("daily backup")
        time.sleep(3600)


def server_health():
    """What the Server page shows: this process, the machine, the database, request times, recent errors."""
    out = {"version": VERSION, "started": int(STARTED), "now": now(), "threads": threading.active_count(), "mailQueue": mail_queue.qsize()}
    try:  # Linux only
        for line in Path("/proc/self/status").read_text().splitlines():
            if line.startswith("VmRSS:"):
                out["rss"] = int(line.split()[1]) * 1024
        mem = dict(line.split(":", 1) for line in Path("/proc/meminfo").read_text().splitlines() if ":" in line)
        out["memTotal"], out["memAvailable"] = (int(mem[k].split()[0]) * 1024 for k in ("MemTotal", "MemAvailable"))
        out["load"] = [round(x, 2) for x in os.getloadavg()]
        out["cpus"] = os.cpu_count()
    except (OSError, KeyError, AttributeError):
        pass
    disk = shutil.disk_usage(Path(DB_PATH).parent)
    out["disk"] = {"total": disk.total, "free": disk.free}
    # The -wal and -shm files come and go (a checkpoint, a restart): one gone between listing and measuring is 0.
    def size(p):
        try:
            return os.stat(p).st_size
        except FileNotFoundError:
            return 0
    out["dbSize"] = sum(size(DB_PATH + end) for end in ("", "-wal", "-shm"))
    out["routes"] = sorted(({"route": k, "count": c, "avgMs": round(t / c), "sendMs": round(w / c), "maxMs": round(m)} for k, (c, t, m, w) in list(timings.items())),
                           key=lambda x: -x["count"])
    out["errors"] = list(recent_errors)
    out["appVersions"] = sorted(({"version": k, "requests": v} for k, v in list(app_versions.items())), key=lambda x: -x["requests"])
    with db() as conn:
        out["reportedVersions"] = [dict(r) for r in conn.execute(
            """SELECT platform, app_version AS version, COUNT(*) AS reports, MAX(created_at) AS last FROM bugs
               WHERE created_at>=? AND app_version<>'' GROUP BY platform, app_version ORDER BY last DESC LIMIT 20""", (now() - 90 * 86400,))]
    out["backups"] = list_backups()
    return out


class Server(ThreadingHTTPServer):
    daemon_threads = True
    # 1.68.0: socketserver queues only 5 connections not yet accepted; at 100 requests at once the kernel dropped the
    # rest (266 since boot) and their clients retried after 1, 3, 7, 15 s (a 21 s request in the load test).
    request_queue_size = 128

    def handle_error(self, request, client_address):
        # Clients closing idle connections is normal; log only real errors.
        if not isinstance(sys.exc_info()[1], (ConnectionError, TimeoutError)):
            super().handle_error(request, client_address)


def main():
    init_db()
    # Recovery if no admin is left: python3 hub.py make-admin <username>
    if len(sys.argv) == 3 and sys.argv[1] == "make-admin":
        with db() as conn:
            changed = conn.execute("UPDATE users SET role='admin', perms='{}' WHERE username=?", (sys.argv[2],)).rowcount
        print(f"{sys.argv[2]} {'is an admin now' if changed else 'unchanged: no such user'}")
        return
    # Recovery if Authentik is down: python3 hub.py allow-password <username>
    if len(sys.argv) == 3 and sys.argv[1] == "allow-password":
        with db() as conn:
            changed = conn.execute("UPDATE users SET oidc_only=0 WHERE username=?", (sys.argv[2],)).rowcount
        print(f"password sign-in {'allowed again' if changed else 'unchanged: no such user'} for {sys.argv[2]}")
        return
    threading.Thread(target=mail_worker, daemon=True).start()
    if not os.environ.get("HUB_RUST_JOBS"):  # 2.9.0: the Rust server makes the daily backup
        threading.Thread(target=backup_worker, daemon=True).start()
    if not os.environ.get("HUB_RUST_JOBS"):  # 2.10.0: the Rust server looks at the inbox
        threading.Thread(target=mail_watch, daemon=True).start()
    if ENV("HUB_TIMETABLE", "on") != "off":
        load_map_edits()  # moved stops and road traces, kept through every timetable rebuild
        timetable.start(GTFS_DIR, gtfs_feeds, collect=sadzv.collect)
    host, port = ENV("HUB_HOST", "0.0.0.0"), int(ENV("HUB_PORT", "8080"))
    print(f"[emhub] listening on {host}:{port}, public URL {PUBLIC_URL}", flush=True)
    Server((host, port), Handler).serve_forever()


if __name__ == "__main__":
    main()
