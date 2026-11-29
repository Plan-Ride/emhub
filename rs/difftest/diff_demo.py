"""
On the hub: the Demo tab (GET demo, POST demo for all phones, a group and one) and the open day page with its
questionnaire, Python against Rust, each on its own copy of the database and demo.json. No phone is connected, so the
devices list is empty on both sides. Compared: answers (without "now"), demo.json afterwards, the questionnaire table.
"""
import io, json, os, random, shutil, sqlite3, sys, urllib.parse
from email.message import Message

folder, out = sys.argv[1], sys.argv[2]


def strip_now(x):
    if isinstance(x, dict):
        return {k: strip_now(v) for k, v in x.items() if k not in ("now",)}
    if isinstance(x, list):
        return [strip_now(v) for v in x]
    return x


def dump(side):
    conn = sqlite3.connect(f"{out}/{side}/hub.db")
    demo = json.load(open(f"{out}/{side}/demo.json")) if os.path.exists(f"{out}/{side}/demo.json") else {}
    for v in demo.get("devices", {}).values():
        for k in ("lockAt", "resetAt", "updateAt", "removeAt"):
            v.pop(k, None)
    for k in ("epoch", "lockAt", "resetAt"):
        demo.pop(k, None)
    return {"demo": demo, "answers": [list(r)[2:] for r in conn.execute("SELECT * FROM openday_answers ORDER BY id")]}


if sys.argv[3:] == ["dump"]:
    json.dump(dump("rs"), open(f"{out}/saved.rs.json", "w"))
    rs = [json.loads(l) for l in open(f"{out}/rust.jsonl")]
    with open(f"{out}/rust.jsonl", "w") as f:
        f.writelines(json.dumps(strip_now(a), ensure_ascii=False) + "\n" for a in rs)
    sys.exit()

live_db = os.environ["HUB_DB"]
for side in ("py", "rs"):
    os.makedirs(f"{out}/{side}", exist_ok=True)
    c = sqlite3.connect(f"{out}/{side}/hub.db")
    sqlite3.connect(live_db).backup(c)
    c.close()
    if os.path.exists(os.path.join(os.path.dirname(live_db), "demo.json")):
        shutil.copy(os.path.join(os.path.dirname(live_db), "demo.json"), f"{out}/{side}/demo.json")
live = sqlite3.connect(live_db)
cols = [c[0] for c in live.execute("SELECT * FROM users").description]
admin = dict(zip(cols, live.execute("SELECT * FROM users WHERE role='admin' LIMIT 1").fetchone()))
live.close()
os.environ.setdefault("HUB_GTFS_DIR", os.path.join(os.path.dirname(live_db), "gtfs"))
os.environ["HUB_DB"] = f"{out}/py/hub.db"
sys.path.insert(0, folder)
import hub  # noqa: E402

hub.INTERNAL_KEY = ""
NOW = hub.now()
hub.now = lambda: NOW
hub.publish = lambda kind: None


def ask(method, path, raw=b"", ctype="application/json"):
    h = object.__new__(hub.Handler)
    h.headers = Message()
    h.headers["Content-Type"] = ctype
    h.headers["Content-Length"] = str(len(raw))
    h.rfile, h.wfile = io.BytesIO(raw), io.BytesIO()
    h.path, h.command, h.request_version = path, method, "HTTP/1.1"
    h.requestline, h.client_address, h.close_connection = f"{method} / HTTP/1.1", ("127.0.0.1", 0), True
    h.current_user = lambda: admin
    h.log_message = lambda *a: None
    h.route(method)
    head, data = h.wfile.getvalue().split(b"\r\n\r\n", 1)
    status = int(head.split(b" ")[1])
    ctype = next((l.split(b":", 1)[1].strip().decode() for l in head.split(b"\r\n") if l.lower().startswith(b"content-type")), "")
    location = next((l.split(b":", 1)[1].strip().decode() for l in head.split(b"\r\n") if l.lower().startswith(b"location")), None)
    return status, ctype, data, location


q, answers = [], []


def view():
    status, _, data, _ = ask("GET", "/admin/api/demo")
    q.append(("admin/view/demo", urllib.parse.urlencode({"user": json.dumps(admin)})))
    answers.append([status, strip_now(json.loads(data))])


random.seed(111)
view()
actions = [{"action": "mode", "mode": "hold", "hold": "qr"}, {"action": "mode", "mode": "x"}, {"action": "mode", "mode": "tour"},
           {"action": "kiosk", "on": True}, {"action": "locked", "on": False}, {"action": "reset"}, {"action": "message", "text": "Vitajte!", "style": "strip"},
           {"action": "message", "text": ""}, {"action": "restart"}, {"action": "idle", "idleSeconds": 5}, {"action": "idle", "idleSeconds": "x"},
           {"action": "pin", "pin": "1234"}, {"action": "pin", "pin": "12"}, {"action": "steps", "steps": ["intro", "live", 5, "map"]},
           {"action": "wave", "gapMs": 50}, {"action": "line"}, {"action": "nope"},
           {"action": "name", "device": "phone-1", "name": "Stôl A"}, {"action": "setgroup", "device": "phone-1", "name": "Vchod"},
           {"action": "mode", "device": "phone-1", "mode": "off"}, {"action": "mode", "device": "phone-1", "mode": ""},
           {"action": "message", "group": "Vchod", "text": "Skupina"}, {"action": "follow", "device": "phone-1"}, {"action": "follow"},
           {"action": "update", "device": "phone-1"}, {"action": "remove", "device": "phone-2"}, {"action": "restart", "device": "phone-1"},
           {"action": "blink", "device": "phone-1"}, {"action": "kiosk", "group": "Vchod", "on": True}]
for body in actions:
    raw = json.dumps(body, ensure_ascii=False).encode()
    status, _, data, _ = ask("POST", "/admin/api/demo", raw)
    q.append(("post:admin/demo", urllib.parse.urlencode({"user": json.dumps(admin), "body": raw.decode()})))
    answers.append([status, {"answer": json.loads(data), "follow": []}])
    if random.random() < 0.3:
        view()
view()
for lang, path in (("sk", "/den"), ("en", "/en/den")):
    status, ctype, data, loc = ask("GET", path)
    q.append(("openday", urllib.parse.urlencode({"lang": lang})))
    answers.append([status, [ctype.split(";")[0], data.decode(), loc]])
    for form in ("liked=live&liked=map&liked=nope&download=yes&travel=daily&rating=5&comment=Super+appka", "", "rating=9", "comment=%C4%8Eakujem"):
        status, ctype, data, loc = ask("POST", path, form.encode(), "application/x-www-form-urlencoded")
        q.append(("openday", urllib.parse.urlencode({"lang": lang, "body": form, "post": "1"})))
        answers.append([status, [ctype.split(";")[0] if status == 200 else "text/html", data.decode() if status == 200 else "", loc]])
view()
with open(f"{out}/queries.txt", "w", encoding="utf-8") as f:
    f.writelines(f"{r}\t{x}\t{NOW}\n" for r, x in q)
with open(f"{out}/python.jsonl", "w", encoding="utf-8") as f:
    f.writelines(json.dumps(a, ensure_ascii=False) + "\n" for a in answers)
json.dump(dump("py"), open(f"{out}/saved.py.json", "w"))
print(len(q), "asked")
