"""
On the hub: releases/<v>/release (the "fixed in" mails) and releases/<v>/draft, submissions/<id>/(approve|reject|done),
stops/new and lines, Python against Rust on database copies through Python's whole route(). Python loads a timetable
and writes its snapshot for Rust (the lines are checked against its stops). Recorded on both sides: queued mails and
the timetable rebuilds asked for.
"""
import io, json, os, random, sqlite3, sys, urllib.parse
from email.message import Message

folder, out = sys.argv[1], sys.argv[2]


def dump(db, since):
    conn = sqlite3.connect(db)
    return {"bugs": [list(r) for r in conn.execute("SELECT id, status, updated_at FROM bugs ORDER BY id")],
            "messages": [list(r)[1:] for r in conn.execute("SELECT * FROM bug_messages WHERE id>? ORDER BY id", (since["m"],))],
            "releases": sorted(list(r) for r in conn.execute("SELECT * FROM releases")),
            "submissions": [list(r) for r in conn.execute("SELECT * FROM submissions ORDER BY id")],
            "lines": [list(r) for r in conn.execute("SELECT * FROM admin_lines ORDER BY id")],
            "audit": [list(r)[1:] for r in conn.execute("SELECT * FROM audit_log WHERE id>? ORDER BY id", (since["a"],))]}


if sys.argv[3:] == ["dump"]:
    json.dump(dump(f"{out}/rs.db", json.load(open(f"{out}/since.json"))), open(f"{out}/saved.rs.json", "w"))
    sys.exit()

live = sqlite3.connect(os.environ["HUB_DB"])
for name in ("py.db", "rs.db"):
    c = sqlite3.connect(f"{out}/{name}")
    live.backup(c)
    c.close()
since = {"m": live.execute("SELECT COALESCE(MAX(id), 0) FROM bug_messages").fetchone()[0], "a": live.execute("SELECT COALESCE(MAX(id), 0) FROM audit_log").fetchone()[0]}
json.dump(since, open(f"{out}/since.json", "w"))
cols = [c[0] for c in live.execute("SELECT * FROM users").description]
admin = dict(zip(cols, live.execute("SELECT * FROM users WHERE role='admin' LIMIT 1").fetchone()))
versions = [r[0] for r in live.execute("SELECT DISTINCT fixed_in FROM bugs WHERE fixed_in<>''")]
subs = [r[0] for r in live.execute("SELECT id FROM submissions")]
lines = [r[0] for r in live.execute("SELECT id FROM admin_lines")]
top_line = live.execute("SELECT COALESCE(MAX(id), 0) FROM admin_lines").fetchone()[0]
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
with open(f"{out}/snapshot.json", "w", encoding="utf-8") as f:
    json.dump(timetable.snapshot(timetable.current), f, ensure_ascii=False, separators=(",", ":"))
t = timetable.current
follow = []
hub.queue_mail = lambda to, subject, html, message_id=None, reply_to="": follow.append({"queued": [to, subject, html, message_id, reply_to]}) if to else None
hub.load_map_edits = lambda: None
hub.rebuild_timetable = lambda *a, **k: follow.append({"path": "/internal/reload", "kind": "map-edits", "rebuild": True})
hub.publish = lambda kind: None
people = [admin, admin, admin, dict(admin, role="read-only", perms="{}"), dict(admin, role="custom", perms='{"lines": "rw", "releases": "rw"}'),
          dict(admin, role="custom", perms='{"submissions": "w", "map": "w"}')]


def ask(user, method, route, raw=b""):
    h = object.__new__(hub.Handler)
    h.headers = Message()
    h.headers["Content-Type"] = "application/json"
    h.headers["Content-Length"] = str(len(raw))
    h.rfile, h.wfile = io.BytesIO(raw), io.BytesIO()
    h.path, h.command, h.request_version = "/admin/api/" + route, method, "HTTP/1.1"
    h.requestline, h.client_address, h.close_connection = f"{method} / HTTP/1.1", ("127.0.0.1", 0), True
    h.current_user = lambda: user
    h.log_message = lambda *a: None
    del follow[:]
    h.route(method)
    head, body = h.wfile.getvalue().split(b"\r\n\r\n", 1)
    return int(head.split(b" ")[1]), json.loads(body)


random.seed(91)
q, answers = [], []
for v in versions + ["9.9.9", "1.2.3.4.5"]:
    status, body = ask(admin, "GET", f"releases/{v}/draft")
    q.append((f"admin/view/releases/{v}/draft", urllib.parse.urlencode({"user": json.dumps(admin)})))
    answers.append([status, body])
ids = list(t.by_id)
for n in range(500):
    user = random.choice(people)
    pick = random.random()
    if pick < 0.08:
        route, body = f"releases/{random.choice(versions + ['9.9.9'])}/release", {}
    elif pick < 0.3:
        route = f"submissions/{random.choice(subs + [999999])}/{random.choice(['approve', 'reject', 'done', 'approve'])}"
        body = random.choice([{"note": "Thanks"}, {}, {"note": "  x  " * 200}, {"note": 5}])
    elif pick < 0.45:
        route = "stops/new"
        body = {"lat": random.choice([48.57, "48.123456789", 52, "x", None, True, "nan", " 48.5 "]), "lon": random.choice([19.12, "19.1", 25, None]),
                "name": random.choice(["Nová zastávka", "", "  A\nB  ", None, "x" * 100])}
        body = {k: v for k, v in body.items() if v is not None or random.random() < 0.5}
    else:
        lid = random.choice(lines + [None, None, None, 999999, "delete"])
        route = "lines" + (f"/{lid}" if lid is not None else "") + ("/delete" if lid not in (None, "delete") and random.random() < 0.15 else "")
        stops = sorted(random.sample(ids, random.choice([1, 2, 3, 5])), key=str)
        minutes = sorted(random.sample(range(1, 200), len(stops) - 1)) if len(stops) > 1 else []
        stop_list = [[s, m] for s, m in zip(stops, [0] + minutes)]
        change = random.randrange(30)
        if change == 0: stop_list[0][1] = 3
        elif change == 1: stop_list = [["nope", 0], ["nope2", 5]]
        elif change == 2: stop_list[-1][1] = "x"
        elif change == 3: stop_list = "ab"
        elif change == 4: stop_list = [[s, str(m)] for s, m in stop_list]
        body = {"line": random.choice(["33"] * 6 + ["", "  60 1  ", "x" * 20, None, 7]), "headsign": random.choice(["", "Zvolen", None]),
                "operator": random.choice(["SAD Zvolen", ""]), "weekdays": random.choice([[0, 1, 2]] * 8 + [[], [9], ["3", 3, "x"][:2], "12", None, [7, 8]]),
                "stops": stop_list, "departures": random.choice([["6:00", "06:00", "23:59"]] * 8 + [[], ["25:00"], ["30:00"], ["6"], [" 7:05 "], [600], None]),
                "validFrom": random.choice([None, "2026-12-01", "2026-1-1", ""]), "validTo": random.choice([None, "2026-11-30", "2027-01-01"])}
    raw = json.dumps(body, ensure_ascii=False).encode()
    status, answer = ask(user, "POST", route, raw)
    q.append((f"post:admin/{route}", urllib.parse.urlencode({"user": json.dumps(user), "body": raw.decode()})))
    answers.append([status, {"answer": answer, "follow": list(follow)}])
with open(f"{out}/queries.txt", "w", encoding="utf-8") as f:
    f.writelines(f"{r}\t{x}\t{NOW}\n" for r, x in q)
with open(f"{out}/python.jsonl", "w", encoding="utf-8") as f:
    f.writelines(json.dumps(a, ensure_ascii=False) + "\n" for a in answers)
json.dump(dump(f"{out}/py.db", since), open(f"{out}/saved.py.json", "w"))
codes = {}
for a in answers:
    codes[a[0]] = codes.get(a[0], 0) + 1
print(len(q), "asked; status:", dict(sorted(codes.items())), "| lines saved:", sum(1 for x, a in zip(q, answers) if x[0].startswith("post:admin/lines") and a[0] == 200))
