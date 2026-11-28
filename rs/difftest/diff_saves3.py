"""
On the hub: POST settings and POST fares, Python against Rust on database copies through Python's whole route(), as
an admin. Compared: answers, the settings table (values compared, never printed: it holds secrets) and the log.
"""
import copy, io, json, os, random, sqlite3, sys, urllib.parse
from email.message import Message

folder, out = sys.argv[1], sys.argv[2]


def dump(db, since):
    conn = sqlite3.connect(db)
    return {"settings": sorted(list(r) for r in conn.execute("SELECT key, value FROM settings")),
            "audit": [list(r)[1:] for r in conn.execute("SELECT * FROM audit_log WHERE id>? ORDER BY id", (since,))]}


if sys.argv[3:] == ["dump"]:
    json.dump(dump(f"{out}/rs.db", json.load(open(f"{out}/since.json"))), open(f"{out}/saved.rs.json", "w"))
    sys.exit()

live = sqlite3.connect(os.environ["HUB_DB"])
for name in ("py.db", "rs.db"):
    c = sqlite3.connect(f"{out}/{name}")
    live.backup(c)
    c.close()
since = live.execute("SELECT COALESCE(MAX(id), 0) FROM audit_log").fetchone()[0]
json.dump(since, open(f"{out}/since.json", "w"))
cols = [c[0] for c in live.execute("SELECT * FROM users").description]
admin = dict(zip(cols, live.execute("SELECT * FROM users WHERE role='admin' LIMIT 1").fetchone()))
live.close()
os.environ.setdefault("HUB_GTFS_DIR", os.path.join(os.path.dirname(os.environ["HUB_DB"]), "gtfs"))
os.environ["HUB_DB"] = f"{out}/py.db"
sys.path.insert(0, folder)
import hub, fares  # noqa: E402

hub.INTERNAL_KEY = ""
NOW = hub.now()
hub.now = lambda: NOW
open(f"{out}/now.txt", "w").write(str(NOW))


def ask(route, raw):
    h = object.__new__(hub.Handler)
    h.headers = Message()
    h.headers["Content-Type"] = "application/json"
    h.headers["Content-Length"] = str(len(raw))
    h.rfile, h.wfile = io.BytesIO(raw), io.BytesIO()
    h.path, h.command, h.request_version = "/admin/api/" + route, "POST", "HTTP/1.1"
    h.requestline, h.client_address, h.close_connection = "POST / HTTP/1.1", ("127.0.0.1", 0), True
    h.current_user = lambda: admin
    h.log_message = lambda *a: None
    h.route("POST")
    head, body = h.wfile.getvalue().split(b"\r\n\r\n", 1)
    return [int(head.split(b" ")[1]), {"answer": json.loads(body), "follow": []}]


random.seed(71)
q, answers = [], []
settings = [{"admin_email": "a@b.sk, c@d.sk"}, {"admin_email": "bad"}, {"mail_reply_to": ""}, {"smtp_port": "587"}, {"smtp_port": "x"}, {"smtp_port": ""},
            {"smtp_security": "tls"}, {"smtp_security": "starttls", "imap_security": "ssl"}, {"smtp_pass": ""}, {"smtp_pass": "", "smtp_pass_clear": True},
            {"smtp_pass": "s3cret"}, {"oidc_issuer": "http://auth.example/app/"}, {"oidc_issuer": "https://auth.example/application/o/hub/.well-known/openid-configuration"},
            {"oidc_issuer": "", "oidc_client_id": ""}, {"oidc_client_id": "abc"}, {"oidc_role_map": "admins = admin\nviewers = read-only\nmap = map:rw bugs:r"},
            {"oidc_role_map": "broken line"}, {"oidc_role_map": "x = site:w"}, {"oidc_role_map": "x = nope:rw"}, {"web_url": "https://app.example"},
            {"gtfs_feeds": "a,b"}, {"oidc_label": "  Sign in  "}, {"smtp_host": 5}, {}]
for body in settings + [random.choice(settings) for _ in range(20)]:
    raw = json.dumps(body).encode()
    q.append(("post:admin/settings", urllib.parse.urlencode({"user": json.dumps(admin), "body": raw.decode()})))
    answers.append(ask("settings", raw))
base = copy.deepcopy(fares.DEFAULT)
tables = [base, {"reset": True}, {}, {"tariffs": []}, {"tariffs": "x"}]
for _ in range(60):
    t = copy.deepcopy(base)
    x = random.choice(t["tariffs"])
    change = random.randrange(12)
    if change == 0: x["kind"] = "zone"
    elif change == 1: x["name"] = "  Two   words  "
    elif change == 2: x["operators"] = ["A", "B" * 90]
    elif change == 3: x["validTo"] = "30.11.2026"
    elif change == 4 and "prices" in x: x["prices"]["full"] = [50.0, 60]
    elif change == 5 and "prices" in x: x["prices"]["kid"] = [1, 2]
    elif change == 6 and "bands" in x: x["bands"].reverse()
    elif change == 7 and "bands" in x: x["bands"][0]["upTo"] = "4"
    elif change == 8: x["transferMinutes"] = 9999
    elif change == 9: t["tariffs"].append(copy.deepcopy(x))
    elif change == 10 and "as" in x: x["as"]["ztp"] = "free"
    else: x["id"] = "Žilina MHD"
    tables.append(t)
for body in tables:
    raw = json.dumps(body, ensure_ascii=False).encode()
    q.append(("post:admin/fares", urllib.parse.urlencode({"user": json.dumps(admin), "body": raw.decode()})))
    answers.append(ask("fares", raw))
with open(f"{out}/queries.txt", "w", encoding="utf-8") as f:
    f.writelines(f"{r}\t{x}\n" for r, x in q)
with open(f"{out}/python.jsonl", "w", encoding="utf-8") as f:
    f.writelines(json.dumps(a, ensure_ascii=False) + "\n" for a in answers)
json.dump(dump(f"{out}/py.db", since), open(f"{out}/saved.py.json", "w"))
codes = {}
for a in answers:
    codes[a[0]] = codes.get(a[0], 0) + 1
print(len(q), "saves; status:", dict(sorted(codes.items())))
