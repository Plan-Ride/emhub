"""
On the hub: a report's actions (reply, meta, note, status) and the user's own account saves, Python against Rust on
database copies through Python's whole route(). The mails Python would send are recorded (reply_mail, status_mail)
and compared with what Rust asks Python for. Password hashes have random salts: compared by checking the new password.
"""
import io, json, os, random, sqlite3, sys, urllib.parse
from email.message import Message

folder, out = sys.argv[1], sys.argv[2]


def dump(db, since):
    conn = sqlite3.connect(db)
    cols = [c[0] for c in conn.execute("SELECT * FROM users").description]
    users = [{k: v for k, v in zip(cols, r) if k != "password_hash"} for r in conn.execute("SELECT * FROM users ORDER BY id")]
    hashes = {r[0]: r[1] for r in conn.execute("SELECT id, password_hash FROM users")}
    return {"bugs": [list(r) for r in conn.execute("SELECT id, status, lang, labels, fixed_in, updated_at FROM bugs ORDER BY id")],
            "messages": [list(r)[1:] for r in conn.execute("SELECT * FROM bug_messages WHERE id>? ORDER BY id", (since["m"],))],
            "audit": [list(r)[1:] for r in conn.execute("SELECT * FROM audit_log WHERE id>? ORDER BY id", (since["a"],))],
            "users": users, "sessions": sorted(list(r) for r in conn.execute("SELECT token_hash, user_id FROM sessions")), "hashes": hashes}


if sys.argv[3:] == ["dump"]:
    json.dump(dump(f"{out}/rs.db", json.load(open(f"{out}/since.json"))), open(f"{out}/saved.rs.json", "w"))
    sys.exit()

live = sqlite3.connect(os.environ["HUB_DB"])
for name in ("py.db", "rs.db"):
    copy = sqlite3.connect(f"{out}/{name}")
    live.backup(copy)
    copy.close()
since = {"m": live.execute("SELECT COALESCE(MAX(id), 0) FROM bug_messages").fetchone()[0], "a": live.execute("SELECT COALESCE(MAX(id), 0) FROM audit_log").fetchone()[0]}
json.dump(since, open(f"{out}/since.json", "w"))
cols = [c[0] for c in live.execute("SELECT * FROM users").description]
users = [dict(zip(cols, r)) for r in live.execute("SELECT * FROM users")]
bugs = [r[0] for r in live.execute("SELECT id FROM bugs ORDER BY RANDOM() LIMIT 25")]
sessions = {r[1]: r[0] for r in live.execute("SELECT token_hash, user_id FROM sessions")}
live.close()
os.environ.setdefault("HUB_GTFS_DIR", os.path.join(os.path.dirname(os.environ["HUB_DB"]), "gtfs"))
os.environ["HUB_DB"] = f"{out}/py.db"
sys.path.insert(0, folder)
import hub  # noqa: E402

hub.INTERNAL_KEY = ""
NOW = hub.now()
hub.now = lambda: NOW
open(f"{out}/now.txt", "w").write(str(NOW))
mails = []
hub.reply_mail = lambda conn, mid, agent, email: mails.append({"kind": "bug-reply", "message": mid, "agent": agent, "agentEmail": email})
hub.status_mail = lambda conn, mid: mails.append({"kind": "bug-status", "message": mid})
OLD = "old-password-123"
known = hub.hash_password(OLD)
people = [dict(u, password_hash=known) for u in users] + [dict(users[0], role="read-only", perms="{}"), dict(users[0], role="custom", perms='{"bugs": "rw"}')]


def ask(user, route, raw, session):
    h = object.__new__(hub.Handler)
    h.headers = Message()
    h.headers["Content-Type"] = "application/json"
    h.headers["Content-Length"] = str(len(raw))
    h.headers["Cookie"] = f"hub_session={session}"
    h.rfile, h.wfile = io.BytesIO(raw), io.BytesIO()
    h.path, h.command, h.request_version = "/admin/api/" + route, "POST", "HTTP/1.1"
    h.requestline, h.client_address, h.close_connection = "POST / HTTP/1.1", ("127.0.0.1", 0), True
    h.current_user = lambda: user
    h.log_message = lambda *a: None
    del mails[:]
    h.route("POST")
    head, body = h.wfile.getvalue().split(b"\r\n\r\n", 1)
    return [int(head.split(b" ")[1]), {"answer": json.loads(body), "follow": list(mails)}]


hub.token_hash = lambda token: token  # the test's "cookie" is the session's hash itself, so no real token is needed
random.seed(61)
q, answers = [], []
for n in range(500):
    user = random.choice(people)
    session = sessions.get(user["id"], "none")
    if random.random() < 0.7:
        bug = random.choice(bugs + [999999])
        action = random.choice(["reply", "meta", "note", "status", "nope"])
        body = {"body": random.choice(["Ďakujeme, opravené.", "", "Line\nTwo"]), "status": random.choice(["resolved", "in_progress", "x", None]),
                "notify": random.choice([True, False, None]), "lang": random.choice(["en", "sk", "de", None]),
                "labels": random.choice(["map, P2P ,map", "", "x" * 40, None]), "fixedIn": random.choice(["2.19.0", "", "2.19", "v2", None])}
        body = {k: v for k, v in body.items() if v is not None or random.random() < 0.3}
        route = f"bugs/{bug}/{action}"
    else:
        action = random.choice(["password", "email", "unlink", "oidc-only"])
        body = {"current": random.choice([OLD, "wrong"]), "new": random.choice(["new-password-456", "short"]),
                "email": random.choice(["me@b.sk", "bad", ""]), "enabled": random.choice([True, False])}
        route = f"account/{action}"
    raw = json.dumps(body).encode()
    q.append((f"post:admin/{route}", urllib.parse.urlencode({"user": json.dumps(user), "body": raw.decode(), "session": session})))
    answers.append(ask(user, route, raw, session))
with open(f"{out}/queries.txt", "w", encoding="utf-8") as f:
    f.writelines(f"{r}\t{x}\n" for r, x in q)
with open(f"{out}/python.jsonl", "w", encoding="utf-8") as f:
    f.writelines(json.dumps(a, ensure_ascii=False) + "\n" for a in answers)
json.dump(dump(f"{out}/py.db", since), open(f"{out}/saved.py.json", "w"))
codes = {}
for a in answers:
    codes[a[0]] = codes.get(a[0], 0) + 1
print(len(q), "saves; status:", dict(sorted(codes.items())), "| mails asked:", sum(len(a[1]["follow"]) for a in answers))
