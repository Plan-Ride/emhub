"""
On the hub: mail templates, website pages, invitations (admins), access changes, removals, the test mail, the reply
preview and the public website pages, Python against Rust on database copies through Python's whole route(). Mails
Python would send (send_mail_now) and map socket kicks are recorded and compared with what Rust records in test mode.
Invitation tokens are numbered ("test-token-0", ...) on both sides.
"""
import io, json, os, random, sqlite3, sys, urllib.parse
from email.message import Message

folder, out = sys.argv[1], sys.argv[2]


def dump(db, since):
    conn = sqlite3.connect(db)
    return {"users": [list(r) for r in conn.execute("SELECT * FROM users ORDER BY id")],
            "invites": sorted(list(r) for r in conn.execute("SELECT * FROM invites")),
            "templates": sorted(list(r) for r in conn.execute("SELECT * FROM email_templates")),
            "site": sorted(list(r) for r in conn.execute("SELECT * FROM site_pages")),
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
users = [dict(zip(cols, r)) for r in live.execute("SELECT * FROM users ORDER BY id")]
bugs = [r[0] for r in live.execute("SELECT id FROM bugs ORDER BY RANDOM() LIMIT 15")]
top = live.execute("SELECT MAX(id) FROM users").fetchone()[0]
live.close()
os.environ.setdefault("HUB_GTFS_DIR", os.path.join(os.path.dirname(os.environ["HUB_DB"]), "gtfs"))
os.environ["HUB_DB"] = f"{out}/py.db"
sys.path.insert(0, folder)
import hub  # noqa: E402

hub.INTERNAL_KEY = ""
NOW = hub.now()
hub.now = lambda: NOW
follow = []
hub.send_mail_now = lambda to, subject, html_body, reply_to="": follow.append({"sent": [to, subject, html_body, reply_to]})
hub.map_room.kick = lambda uid: follow.append({"path": "/internal/reload", "kind": "kick", "user": uid})
tokens = iter(range(10 ** 6))
hub.secrets.token_urlsafe = lambda n=None: f"test-token-{next(tokens)}"
admin = next(u for u in users if u["role"] == "admin")
people = [admin, dict(admin, email=""), dict(admin, id=admin["id"] + 1000, username="other-admin"),
          dict(admin, role="read-only", perms="{}"), dict(admin, role="custom", perms='{"site": "r"}'), dict(admin, role="custom", perms='{"bugs": "rw"}')]


def ask(user, method, path, raw=b""):
    h = object.__new__(hub.Handler)
    h.headers = Message()
    h.headers["Content-Type"] = "application/json"
    h.headers["Content-Length"] = str(len(raw))
    h.rfile, h.wfile = io.BytesIO(raw), io.BytesIO()
    h.path, h.command, h.request_version = path, method, "HTTP/1.1"
    h.requestline, h.client_address, h.close_connection = f"{method} / HTTP/1.1", ("127.0.0.1", 0), True
    h.current_user = lambda: user
    h.log_message = lambda *a: None
    del follow[:]
    h.route(method)
    head, body = h.wfile.getvalue().split(b"\r\n\r\n", 1)
    status = int(head.split(b" ")[1])
    ctype = next(l.split(b":", 1)[1].strip().decode() for l in head.split(b"\r\n") if l.lower().startswith(b"content-type"))
    return status, ctype, body


random.seed(81)
q, answers = [], []
names = [t for t in hub.TEMPLATES] + ["nope"]
pages = [(n, l) for n in hub.SITE_PAGES for l in hub.SITE_LANGS] + [("home", "de"), ("nope", "sk")]
for route in ["templates", "site"] + [f"templates/{n}" for n in names] + [f"site/{n}/{l}" for n, l in pages]:
    status, _, body = ask(admin, "GET", "/admin/api/" + route)
    q.append((f"admin/view/{route}", urllib.parse.urlencode({"user": json.dumps(admin)})))
    answers.append([status, json.loads(body)])
for path in ["/", "/en", "/en/", "/changelog", "/en/support", "/privacy/", "/sources", "/en/sources", "/den", "/nope", "/robots.txt", "/sitemap.xml"]:
    status, ctype, body = ask(None, "GET", path)
    q.append(("page", urllib.parse.urlencode({"path": path})))
    answers.append([200, [ctype.split(";")[0], body.decode()]] if status == 200 and path != "/den" else [404, {"error": "Not found"}])
html = ["<p>{{title}} {{{reply_html}}} {{nope}}</p>", "", "   ", None, "Ďakujeme {{name}} %WEB_URL%", 5]
for n in range(400):
    user = random.choice(people)
    pick = random.random()
    if pick < 0.25:
        route = f"templates/{random.choice(names[:-1])}/{random.choice(['preview', 'save', 'reset'])}"
        body = {"html": random.choice(html)} if random.random() < 0.9 else {}
    elif pick < 0.45:
        n_, l = random.choice(pages[:-2])
        route = f"site/{n_}/{l}/{random.choice(['preview', 'save', 'reset'])}"
        body = {"html": random.choice(html)} if random.random() < 0.9 else {}
    elif pick < 0.55:
        route, body = "mail/test", {}
    elif pick < 0.65:
        route, body = "preview", {"bugId": random.choice(bugs + [0, "abc", str(bugs[0]), 999999, None]), "body": random.choice(["Hello\n\nThere", ""])}
    elif pick < 0.85:
        route = "admins"
        body = {"username": random.choice(["new.user", "ab", "x" * 61, admin["username"], " spaced-name ", f"u{n}"]),
                "email": random.choice(["new@b.sk", "bad", ""]),
                "role": random.choice(["admin", "read-only", "custom", "boss", None]),
                "perms": random.choice([{"bugs": "rw"}, {"site": "w"}, {"nope": "r"}, {"map": "x"}, [], "x", None, {}])}
    else:
        target = random.choice([u["id"] for u in users] + list(range(top + 1, top + 6)) + [999999])
        route = f"admins/{target}/{random.choice(['resend', 'access', 'remove'])}"
        body = {"role": random.choice(["admin", "read-only", "custom"]), "perms": random.choice([{"bugs": "r"}, {"site": "rw"}])}
    raw = json.dumps(body, ensure_ascii=False).encode()
    status, _, answer = ask(user, "POST", "/admin/api/" + route, raw)
    q.append((f"post:admin/{route}", urllib.parse.urlencode({"user": json.dumps(user), "body": raw.decode()})))
    answers.append([status, {"answer": json.loads(answer), "follow": list(follow)}])
with open(f"{out}/queries.txt", "w", encoding="utf-8") as f:
    f.writelines(f"{r}\t{x}\t{NOW}\n" for r, x in q)
with open(f"{out}/python.jsonl", "w", encoding="utf-8") as f:
    f.writelines(json.dumps(a, ensure_ascii=False) + "\n" for a in answers)
json.dump(dump(f"{out}/py.db", since), open(f"{out}/saved.py.json", "w"))
codes = {}
for a in answers:
    codes[a[0]] = codes.get(a[0], 0) + 1
print(len(q), "asked; status:", dict(sorted(codes.items())))
