"""
On the hub: the map editor, Python against Rust (emhub mapanswer) on database copies, one request after another, the
views asked again between the saves (so each save's effect is compared too). Python loads its own timetable; Rust
builds its own from the same copy. Compared: answers, what each save tells the others on the map, the map tables and
the history. Snapping and the buses now are left out (the routers and the live buses answer differently each time).
"""
import io, json, os, random, sqlite3, sys, urllib.parse
from email.message import Message

folder, out = sys.argv[1], sys.argv[2]
TABLES = ("map_stops", "map_stations", "map_children", "map_segments", "map_vias", "map_routes", "map_ways", "trip_links")


def dump(db, since):
    conn = sqlite3.connect(db)
    d = {t: sorted([list(r) for r in conn.execute(f"SELECT * FROM {t}")], key=repr) for t in TABLES}
    d["history"] = [list(r)[1:] for r in conn.execute("SELECT * FROM map_history WHERE id>? ORDER BY id", (since,))]
    return d


if sys.argv[3:] == ["dump"]:
    json.dump(dump(f"{out}/rs.db", json.load(open(f"{out}/since.json"))), open(f"{out}/saved.rs.json", "w"))
    sys.exit()

live = sqlite3.connect(os.environ["HUB_DB"])
for name in ("py.db", "rs.db"):
    c = sqlite3.connect(f"{out}/{name}")
    live.backup(c)
    c.close()
since = live.execute("SELECT COALESCE(MAX(id), 0) FROM map_history").fetchone()[0]
json.dump(since, open(f"{out}/since.json", "w"))
cols = [c[0] for c in live.execute("SELECT * FROM users").description]
admin = dict(zip(cols, live.execute("SELECT * FROM users WHERE role='admin' LIMIT 1").fetchone()))
live.close()
os.environ.setdefault("HUB_GTFS_DIR", os.path.join(os.path.dirname(os.environ["HUB_DB"]), "gtfs"))
os.environ["HUB_DB"] = f"{out}/py.db"
sys.path.insert(0, folder)
import hub, timetable  # noqa: E402

hub.INTERNAL_KEY = ""
NOW = hub.now()
hub.now = lambda: NOW
hub.load_map_edits()
timetable.load(hub.GTFS_DIR, hub.gtfs_feeds())
t = timetable.current
changed = []
hub.map_room.push = lambda message, skip_tab=None: changed.append({k: v for k, v in message.items() if k not in ("type", "by")}) if message.get("type") == "changed" else None
hub.rebuild_timetable = lambda *a, **k: None
hub.publish = lambda kind: None
TAB = "tab-1"


def ask(method, route, query=None, body=None):
    raw = json.dumps(body, ensure_ascii=False).encode() if body is not None else b""
    h = object.__new__(hub.Handler)
    h.headers = Message()
    h.headers["Content-Type"] = "application/json"
    h.headers["Content-Length"] = str(len(raw))
    h.headers["X-Map-Tab"] = TAB
    h.rfile, h.wfile = io.BytesIO(raw), io.BytesIO()
    h.path = "/admin/api/" + route + ("?" + urllib.parse.urlencode(query) if query else "")
    h.command, h.request_version = method, "HTTP/1.1"
    h.requestline, h.client_address, h.close_connection = f"{method} / HTTP/1.1", ("127.0.0.1", 0), True
    h.current_user = lambda: admin
    h.log_message = lambda *a: None
    del changed[:]
    h.route(method)
    head, data = h.wfile.getvalue().split(b"\r\n\r\n", 1)
    return int(head.split(b" ")[1]), json.loads(data)


q, answers = [], []


def get(route, query):
    status, body = ask("GET", route, query)
    q.append((f"get:{route}", urllib.parse.urlencode({"user": json.dumps(admin), "tab": TAB, "query": json.dumps(query)})))
    answers.append([status, body])
    return body


def post(route, body):
    status, answer = ask("POST", route, body=body)
    q.append((f"post:{route}", urllib.parse.urlencode({"user": json.dumps(admin), "tab": TAB, "body": json.dumps(body, ensure_ascii=False)})))
    answers.append([status, {"answer": answer, "changed": changed[0] if changed else None}])
    return answer


random.seed(101)
placed = [s for s in range(len(t.names)) if t.lat[s] is not None and 48.5 < t.lat[s] < 48.7 and 19.0 < t.lon[s] < 19.3 and t.weight[s] > 20]
ids = [t.station_ids[s] for s in random.sample(placed, 8)]
central, sub1, sub2, plain = ids[0], ids[1], ids[2], ids[3]
get("map/stations", {"bbox": "48.55,19.08,48.60,19.16"})
get("map/stations", {"bbox": "x"})
for line in ("33", "60101", "4", "zvolen as > detva", "nothing here"):
    get("map/lines", {"q": line})
routes = get("map/lines", {"q": "33"})["routes"] + get("map/lines", {"q": "4"})["routes"]
trips = [r["tripId"] for r in routes[:6]]
get("map/todo", {})
get("map/history", {})
get("map/bulk", {})
for sid in ids + ["nope"]:
    get("map/station", {"id": sid})
for tid in trips + ["x:y:20260101", "bad"]:
    get("map/trip", {"id": tid})
s0 = t.by_id[plain]
post("map/stop", {"id": plain, "lat": t.lat[s0] + 0.0004, "lon": t.lon[s0] - 0.0003})
post("map/stop", {"id": plain, "lat": 60, "lon": 19})
post("map/stop", {"id": plain, "lat": "x", "lon": 19})
post("map/stop", {"id": "nope", "lat": 48.6, "lon": 19.1})
get("map/station", {"id": plain})
post("map/stop/reset", {"id": plain})
get("map/station", {"id": plain})
c0 = t.by_id[central]
post("map/station", {"id": central, "central": True, "places": [{"lat": t.lat[c0] + 0.0002, "lon": t.lon[c0], "label": "A", "platform": "1", "lines": "33, 34"}]})
post("map/station", {"id": central, "zone": {"type": "circle", "lat": t.lat[c0], "lon": t.lon[c0], "radius": 5000}})
post("map/station", {"id": central, "zone": {"type": "polygon", "points": [[48.5, 19.0], [48.6, 19.0]]}})
post("map/station", {"id": central, "places": [{"lat": 10, "lon": 10}]})
post("map/station", {"id": sub2, "rename": "Nové meno, zastávka"})
post("map/station", {"id": plain, "deleted": True})
get("map/station", {"id": central})
post("map/child", {"child": sub1, "parent": central, "label": "B", "platform": "2", "directions": [{"name": "Na Detvu", "lines": ["33", "34"], "towards": "Detva; Zvolen, AS"}]})
post("map/child", {"child": sub2, "parent": sub1})
post("map/child", {"child": central, "parent": central})
get("map/station", {"id": central})
get("map/station", {"id": sub1})
a, b = t.station_ids[t.trips[0][7][0]], t.station_ids[t.trips[0][7][1]]
post("map/segment", {"from": a, "to": b, "points": [[48.6, 19.1], [48.61, 19.12], [48.62, 19.13]]})
post("map/segment", {"from": a, "to": "nope", "points": []})
post("map/via", {"from": a, "to": b, "points": [[48.605, 19.11]]})
post("map/via", {"from": a, "to": b, "points": [[10, 10]]})
post("map/via", {"from": a, "to": b, "points": [["x", 1]]})
for tid in trips[:3]:
    get("map/trip", {"id": tid})
if trips:
    shape = get("map/trip", {"id": trips[0]})
    stops = [s["id"] for s in shape.get("stops", [])] if isinstance(shape, dict) else []
    post("map/way", {"trip": trips[0], "line": "33X", "headsign": "Skúška"})
    post("map/way", {"trip": trips[0], "scope": "line", "operator": "Iný dopravca"})
    get("map/trip", {"id": trips[0]})
    post("map/way", {"trip": trips[0], "line": "", "headsign": ""})
    post("map/way", {"trip": trips[0], "scope": "line", "operator": ""})
    if len(stops) > 3:
        post("map/route", {"trip": trips[0], "stations": stops[:1] + stops[2:] + [plain]})
        get("map/trip", {"id": trips[0]})
        post("map/route", {"trip": trips[0], "stations": []})
    post("map/route", {"trip": ""})
    post("map/way", {"trip": "nope"})
for line in ("33", "4"):
    get("map/lines", {"q": line})
post("map/segment/reset", {"from": a, "to": b})
post("map/via", {"from": a, "to": b, "points": []})
post("map/station", {"id": plain, "deleted": False})
post("map/child/remove", {"child": sub1})
post("map/station", {"id": central, "central": False, "places": [], "zone": None})
with hub.db() as conn:
    newest = conn.execute("SELECT MAX(id) FROM map_history").fetchone()[0] or 0
for n in (newest - 1, newest - 4, since + 1, 999999):
    post(f"map/history/{n}/undo", {})
get("map/history", {})
pairs = get("links/candidates", {"from": "33", "to": "33"})
get("links/candidates", {"from": "", "to": "33"})
get("links", {})
if isinstance(pairs, dict) and pairs.get("pairs"):
    p = pairs["pairs"][0]
    post("links", {k: p[k] for k in ("fromLine", "fromStop", "arrival", "toLine", "toStop", "departure")})
    post("links", {k: p[k] for k in ("fromLine", "fromStop", "arrival", "toLine", "toStop", "departure")})
    links = get("links", {})
    post(f"links/{links['links'][0]['id']}/delete", {})
post("links", {"fromLine": "33", "fromStop": "x", "arrival": 1, "toLine": "33", "toStop": "y", "departure": 2})
get("links", {})
with open(f"{out}/queries.txt", "w", encoding="utf-8") as f:
    f.writelines(f"{r}\t{x}\t{NOW}\n" for r, x in q)
with open(f"{out}/python.jsonl", "w", encoding="utf-8") as f:
    f.writelines(json.dumps(a, ensure_ascii=False) + "\n" for a in answers)
json.dump(dump(f"{out}/py.db", since), open(f"{out}/saved.py.json", "w"))
codes = {}
for x in answers:
    codes[x[0]] = codes.get(x[0], 0) + 1
print(len(q), "asked; status:", dict(sorted(codes.items())))
