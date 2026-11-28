"""
On the hub: the public writes (community/reports, community/crowd), Python against Rust, each on its own copy of the
database (<out>/py.db, <out>/rs.db), the same sequence of requests at one fixed moment. Compared: the answers and the
rows each wrote (tables.py.json / tables.rs.json, written by dump_tables() below; run again with "dump").
"""
import io, json, os, random, sqlite3, sys, urllib.parse
from email.message import Message

folder, out = sys.argv[1], sys.argv[2]
TABLES = ("community_reports", "crowd_reports")


def dump_tables(db, since):
    conn = sqlite3.connect(db)
    return {t: [list(r) for r in conn.execute(f"SELECT * FROM {t} WHERE id>? ORDER BY id", (since[t],))] for t in TABLES}


if sys.argv[3:] == ["dump"]:
    since = json.load(open(f"{out}/since.json"))
    json.dump(dump_tables(f"{out}/rs.db", since), open(f"{out}/tables.rs.json", "w"))
    sys.exit()

live = sqlite3.connect(os.environ["HUB_DB"])
for name in ("py.db", "rs.db"):
    copy = sqlite3.connect(f"{out}/{name}")
    live.backup(copy)
    copy.close()
since = {t: live.execute(f"SELECT COALESCE(MAX(id), 0) FROM {t}").fetchone()[0] for t in TABLES}
json.dump(since, open(f"{out}/since.json", "w"))
trips = [r[0] for r in live.execute("SELECT DISTINCT trip_key FROM community_reports ORDER BY created_at DESC LIMIT 300")]
blocked = [r[0] for r in live.execute("SELECT reporter FROM blocked_reporters")]
NOW = live.execute("SELECT MAX(created_at) FROM community_reports").fetchone()[0] + 60
live.close()

os.environ["HUB_DB"] = f"{out}/py.db"
sys.path.insert(0, folder)
import hub  # noqa: E402

hub.INTERNAL_KEY = ""  # no live dashboard hears of the test
hub.now = lambda: NOW
open(f"{out}/now.txt", "w").write(str(NOW))
KEY = next(iter(hub.APP_KEYS))


def ask(route, raw, ip):
    h = object.__new__(hub.Handler)
    h.headers = Message()
    h.headers["Content-Type"] = "application/json"
    h.headers["X-App-Key"] = KEY
    h.wfile, h._raw, h.command, h.request_version = io.BytesIO(), raw, "POST", "HTTP/1.1"
    h.requestline, h.client_address, h.close_connection = "POST / HTTP/1.1", ("127.0.0.1", 0), True
    h.client_ip = lambda: ip
    h.log_message = lambda *a: None
    try:
        h.public_api("POST", route, {})
    except (ValueError, json.JSONDecodeError) as error:
        return [400, {"error": str(error)}]
    head, body = h.wfile.getvalue().split(b"\r\n\r\n", 1)
    return [int(head.split(b" ")[1]), json.loads(body)]


random.seed(21)
reporters = [f"r{i:04d}" for i in range(60)] + blocked[:5]
q, answers = [], []
for n in range(3000):
    ip = random.choice(["10.0.0.1", "10.0.0.2", "198.51.100.7"])
    if random.random() < 0.75:
        route = "community/reports"
        body = {"reporter": random.choice(reporters), "tripKey": random.choice(trips), "line": random.choice(["33", "60101", " 7 ", "", None]),
                "stopIndex": random.choice([0, 3, 12, None, "5"]), "stopName": random.choice(["Zvolen, AS", "Nám. SNP", "", None]),
                "scheduledMs": (NOW + random.choice([-600, -120, 0, 300, 900, -1300, 4 * 3600, -11000])) * 1000 + random.randint(0, 999),
                "platform": random.choice(["1", "", None]), "kind": random.choice(["gps", "position", "arrival", "departed", "passed", "x", None])}
        if random.random() < 0.05:
            body = random.choice([{}, {"reporter": "x"}, {"tripKey": "y"}, {"reporter": 5, "tripKey": True, "scheduledMs": "12a"}, [1, 2]])
    else:
        route = "community/crowd"
        body = {"reporter": random.choice(reporters), "tripKey": random.choice(trips), "level": random.choice([1, 2, 3, 1.0, True, 0, 4, "2", None])}
    raw = json.dumps(body).encode() if random.random() > 0.01 else random.choice([b"", b"{bad", b"x" * 20000])
    q.append((f"post:{route}", urllib.parse.urlencode({"body": raw.decode(), "ip": ip})))
    answers.append(ask(route, raw, ip))
for _ in range(350):  # one rider past the hourly limit
    raw = json.dumps({"reporter": "flood", "tripKey": trips[0], "scheduledMs": NOW * 1000}).encode()
    q.append(("post:community/reports", urllib.parse.urlencode({"body": raw.decode(), "ip": "10.9.9.9"})))
    answers.append(ask("community/reports", raw, "10.9.9.9"))
with open(f"{out}/queries.txt", "w", encoding="utf-8") as f:
    f.writelines(f"{r}\t{x}\n" for r, x in q)
with open(f"{out}/python.jsonl", "w", encoding="utf-8") as f:
    f.writelines(json.dumps(a, ensure_ascii=False) + "\n" for a in answers)
json.dump(dump_tables(f"{out}/py.db", since), open(f"{out}/tables.py.json", "w"))
codes = {}
for a in answers:
    codes[a[0]] = codes.get(a[0], 0) + 1
print(len(q), "writes; answers by status:", dict(sorted(codes.items())))
