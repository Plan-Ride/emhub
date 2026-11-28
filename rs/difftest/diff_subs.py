"""
On the hub: POST submissions, Python against Rust on database copies (<out>/py.db, <out>/rs.db), with the timetable
loaded (trip stops are checked against it; Rust gets its snapshot). Compared: answers and saved rows.
"""
import base64, hashlib, io, json, os, random, sqlite3, sys, urllib.parse
from email.message import Message

folder, out = sys.argv[1], sys.argv[2]


def dump(db, since):
    conn = sqlite3.connect(db)
    rows = [list(r) for r in conn.execute("SELECT id, kind, name, email, data, status FROM submissions WHERE id>? ORDER BY id", (since,))]
    shots = [[r[0], r[1], hashlib.sha256(r[2]).hexdigest()] for r in conn.execute("SELECT submission_id, mime, data FROM submission_images WHERE submission_id>? ORDER BY id", (since,))]
    return {"rows": rows, "images": shots}


if sys.argv[3:] == ["dump"]:
    json.dump(dump(f"{out}/rs.db", json.load(open(f"{out}/since.json"))), open(f"{out}/saved.rs.json", "w"))
    sys.exit()

live = sqlite3.connect(os.environ["HUB_DB"])
for name in ("py.db", "rs.db"):
    copy = sqlite3.connect(f"{out}/{name}")
    live.backup(copy)
    copy.close()
since = live.execute("SELECT COALESCE(MAX(id), 0) FROM submissions").fetchone()[0]
json.dump(since, open(f"{out}/since.json", "w"))
jpegs = [bytes(r[0]) for r in live.execute("SELECT data FROM bug_images ORDER BY id DESC LIMIT 3")]
live.close()
os.environ.setdefault("HUB_GTFS_DIR", str(os.path.join(os.path.dirname(os.environ["HUB_DB"]), "gtfs")))  # the live feeds, not the copy's folder
os.environ["HUB_DB"] = f"{out}/py.db"
sys.path.insert(0, folder)
import hub, timetable  # noqa: E402

hub.INTERNAL_KEY = ""
hub.load_map_edits()
timetable.load(hub.GTFS_DIR, hub.gtfs_feeds())
t = timetable.current
with open(f"{out}/snapshot.json", "w", encoding="utf-8") as f:
    json.dump(timetable.snapshot(t), f, ensure_ascii=False, separators=(",", ":"))
NOW = hub.now()
hub.now = lambda: NOW
open(f"{out}/now.txt", "w").write(str(NOW))
KEY = next(iter(hub.APP_KEYS))


def ask(raw, ip):
    h = object.__new__(hub.Handler)
    h.headers = Message()
    h.headers["Content-Type"] = "application/json"
    h.headers["X-App-Key"] = KEY
    h.wfile, h._raw, h.command, h.request_version = io.BytesIO(), raw, "POST", "HTTP/1.1"
    h.requestline, h.client_address, h.close_connection = "POST / HTTP/1.1", ("127.0.0.1", 0), True
    h.client_ip = lambda: ip
    h.log_message = lambda *a: None
    try:
        h.public_api("POST", "submissions", {})
    except (ValueError, json.JSONDecodeError) as error:
        return [400, {"error": str(error)}]
    head, body = h.wfile.getvalue().split(b"\r\n\r\n", 1)
    return [int(head.split(b" ")[1]), json.loads(body)]


random.seed(41)
ids = t.station_ids
q, answers = [], []
for n in range(400):
    kind = random.choice(["stop", "trip", "problem", "x", None])
    body = {"kind": kind, "name": random.choice(["Mišo", "", "Ann B", None]), "email": random.choice(["a@b.sk", "", None])}
    if kind == "stop":
        body.update(lat=random.choice([48.7361234567, "48.7", 52.0, None, True, "x"]), lon=random.choice([19.1461, "19.15", 30, None]),
                    stopName=random.choice(["Nová zastávka", "", "Line\nbreak", None]))
    elif kind == "trip":
        a = sorted(random.sample(range(5 * 60, 22 * 60), random.randint(1, 5)))
        stops = [[random.choice(ids + ["nope"]) if random.random() < 0.95 else 12, f"{m // 60}:{m % 60:02d}"] for m in a]
        if random.random() < 0.1:
            stops = random.choice([[["a"]], [["x", "7"]], "ab", [[ids[0], "07:00"], [ids[1], "06:00"]], [[ids[0], "25:99"], [ids[1], "26:00"]], None])
        body.update(stops=stops, weekdays=random.choice([[0, 1, 2, 3, 4], [5, 6, 6], [7, "3"], [], None, ["x"]]), line=random.choice(["33", "", "60101 long line name", None]),
                    headsign=random.choice(["Zvolen, AS", "", None]), operator=random.choice(["SAD", None]))
    elif kind == "problem":
        body.update(station=random.choice([ids[0], "", None]), text=random.choice(["Bus doesn't stop here", "", "Ž" * 3000, None]))
    if random.random() < 0.2 and jpegs:
        body["images"] = [base64.b64encode(random.choice(jpegs)).decode() for _ in range(random.randint(1, 4))]
    raw = json.dumps(body).encode()
    ip = f"10.2.{n % 30}.1"
    q.append(("post:submissions", urllib.parse.urlencode({"body": raw.decode(), "ip": ip})))
    answers.append(ask(raw, ip))
with open(f"{out}/queries.txt", "w", encoding="utf-8") as f:
    f.writelines(f"{r}\t{x}\n" for r, x in q)
with open(f"{out}/python.jsonl", "w", encoding="utf-8") as f:
    f.writelines(json.dumps(a, ensure_ascii=False) + "\n" for a in answers)
json.dump(dump(f"{out}/py.db", since), open(f"{out}/saved.py.json", "w"))
codes = {}
for a in answers:
    codes[a[0]] = codes.get(a[0], 0) + 1
print(len(q), "submissions; status:", dict(sorted(codes.items())))
