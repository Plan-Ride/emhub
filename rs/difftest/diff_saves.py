"""
On the hub: the dashboard's saves moved to Rust (notices, replies, community/delete and block, releases/<v>/notes),
Python against Rust on database copies, through Python's whole route() (sign-in, JSON only, origin, access, activity
log). Users: real rows and made-up roles; nobody signs in. Compared: answers and the tables they change.
"""
import io, json, os, random, sqlite3, sys, urllib.parse
from email.message import Message

folder, out = sys.argv[1], sys.argv[2]
TABLES = {"notices": "id", "saved_replies": "id", "blocked_reporters": "reporter", "releases": "version"}


def dump(db, audit_since):
    conn = sqlite3.connect(db)
    d = {t: sorted([list(r) for r in conn.execute(f"SELECT * FROM {t}")], key=repr) for t in TABLES}
    d["community_reports"] = conn.execute("SELECT COUNT(*), COALESCE(SUM(id), 0) FROM community_reports").fetchone()
    d["audit"] = [list(r)[1:] for r in conn.execute("SELECT * FROM audit_log WHERE id>? ORDER BY id", (audit_since,))]
    return d


if sys.argv[3:] == ["dump"]:
    json.dump(dump(f"{out}/rs.db", json.load(open(f"{out}/since.json"))), open(f"{out}/saved.rs.json", "w"))
    sys.exit()

live = sqlite3.connect(os.environ["HUB_DB"])
for name in ("py.db", "rs.db"):
    copy = sqlite3.connect(f"{out}/{name}")
    live.backup(copy)
    copy.close()
since = live.execute("SELECT COALESCE(MAX(id), 0) FROM audit_log").fetchone()[0]
json.dump(since, open(f"{out}/since.json", "w"))
users = [dict(zip([c[0] for c in live.execute("SELECT * FROM users").description], r)) for r in live.execute("SELECT * FROM users")]
reports = [r[0] for r in live.execute("SELECT id FROM community_reports ORDER BY RANDOM() LIMIT 30")]
reporters = [r[0] for r in live.execute("SELECT DISTINCT reporter FROM community_reports LIMIT 10")]
notice_ids = [r[0] for r in live.execute("SELECT id FROM notices")]
reply_ids = [r[0] for r in live.execute("SELECT id FROM saved_replies")]
live.close()
os.environ.setdefault("HUB_GTFS_DIR", os.path.join(os.path.dirname(os.environ["HUB_DB"]), "gtfs"))
os.environ["HUB_DB"] = f"{out}/py.db"
sys.path.insert(0, folder)
import hub  # noqa: E402

hub.INTERNAL_KEY = ""
NOW = hub.now()
hub.now = lambda: NOW
open(f"{out}/now.txt", "w").write(str(NOW))
base = users[0]
made = [dict(base, role=r, perms=json.dumps(p), username=f"t-{r}-{'-'.join(p)}") for r, p in
        [("admin", {}), ("read-only", {}), ("custom", {"notices": "rw"}), ("custom", {"bugs": "rw", "community": "r"}), ("custom", {"community": "w", "releases": "rw"})]]
people = users + made + [None]


def ask(user, route, raw, ctype="application/json", origin=None):
    h = object.__new__(hub.Handler)
    h.headers = Message()
    h.headers["Content-Type"] = ctype
    h.headers["Content-Length"] = str(len(raw))
    if origin:
        h.headers["Origin"] = origin
    h.rfile, h.wfile = io.BytesIO(raw), io.BytesIO()
    h.path, h.command, h.request_version = "/admin/api/" + route, "POST", "HTTP/1.1"
    h.requestline, h.client_address, h.close_connection = "POST / HTTP/1.1", ("127.0.0.1", 0), True
    h.current_user = lambda: user
    h.log_message = lambda *a: None
    h.route("POST")
    head, body = h.wfile.getvalue().split(b"\r\n\r\n", 1)
    return [int(head.split(b" ")[1]), json.loads(body)]


random.seed(51)
public = hub.PUBLIC_URL
q, answers = [], []
for n in range(700):
    user = random.choice(people)
    pick = random.random()
    if pick < 0.3:
        nid = random.choice(notice_ids + [None, None, 999999])
        route = "notices" + (f"/{nid}" if nid else "") + ("/delete" if random.random() < 0.15 else "")
        body = {"level": random.choice(["info", "warning", "x"]), "title_sk": random.choice(["Výluka", "", None, "Riadok\nnový"]),
                "title_en": random.choice(["Diversion", ""]), "body_sk": random.choice(["Text", ""]), "lines": random.choice(["33, 34 33", "", None, "60101"]),
                "stops": random.choice(["Zvolen, AS;Detva", "", None]), "starts_at": random.choice([None, NOW, NOW + 100, 0, True, "x"]),
                "ends_at": random.choice([None, NOW + 50, NOW + 5000])}
    elif pick < 0.55:
        rid = random.choice(reply_ids + [None, None, 999999])
        route = "replies" + (f"/{rid}" if rid else "") + ("/delete" if random.random() < 0.15 else "")
        body = {"title": random.choice(["Thanks", "", "A\tB"]), "bodySk": random.choice(["Ďakujeme", ""]), "bodyEn": random.choice(["Thanks", ""])}
    elif pick < 0.7:
        route = "community/delete"
        body = random.choice([{"id": random.choice(reports)}, {"id": str(random.choice(reports))}, {"id": "abc"}, {}])
    elif pick < 0.85:
        route = "community/block"
        body = {"reporter": random.choice(reporters + ["", "new-one"]), "unblock": random.choice([False, True, None])}
    else:
        route = random.choice(["releases/2.19.0/notes", "releases/2.19/notes", "releases/9.9.9.9/notes"])
        body = {"en": random.choice(["Fixes", ""]), "sk": random.choice(["Opravy", None])}
    raw = json.dumps(body).encode()
    ctype = random.choice(["application/json"] * 9 + ["text/plain"])
    origin = random.choice([None, None, public, public + "/", "https://evil.example"])
    q.append((f"post:admin/{route}", urllib.parse.urlencode({"user": json.dumps(user), "body": raw.decode(), "ctype": ctype, **({"origin": origin} if origin else {})})))
    answers.append(ask(user, route, raw, ctype, origin))
with open(f"{out}/queries.txt", "w", encoding="utf-8") as f:
    f.writelines(f"{r}\t{x}\n" for r, x in q)
with open(f"{out}/python.jsonl", "w", encoding="utf-8") as f:
    f.writelines(json.dumps(a, ensure_ascii=False) + "\n" for a in answers)
json.dump(dump(f"{out}/py.db", since), open(f"{out}/saved.py.json", "w"))
codes = {}
for a in answers:
    codes[a[0]] = codes.get(a[0], 0) + 1
print(len(q), "saves; status:", dict(sorted(codes.items())))
