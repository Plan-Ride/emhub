"""
On the hub: POST bugs, Python against Rust, each on its own copy of the database (<out>/py.db, <out>/rs.db; videos
beside each in bug-videos/). Compared: answers, and what each saved (bugs, bug_images by hash, bug_messages, videos).
Run again with "dump" for Rust's copy.
"""
import base64, hashlib, io, json, os, random, sqlite3, struct, sys, urllib.parse
from email.message import Message
from pathlib import Path

folder, out = sys.argv[1], sys.argv[2]


def dump(db, since):
    conn = sqlite3.connect(db)
    bugs = [list(r) for r in conn.execute("SELECT * FROM bugs WHERE id>? ORDER BY id", (since,))]
    images = [[r[0], r[1], hashlib.sha256(r[2]).hexdigest()] for r in conn.execute("SELECT bug_id, mime, data FROM bug_images WHERE bug_id>? ORDER BY id", (since,))]
    messages = [list(r) for r in conn.execute("SELECT bug_id, created_at, kind, author, body FROM bug_messages WHERE bug_id>? ORDER BY id", (since,))]
    videos = {f.name: hashlib.sha256(f.read_bytes()).hexdigest() for f in sorted((Path(db).parent / "bug-videos").glob("*")) if int(f.stem) > since}
    return {"bugs": bugs, "images": images, "messages": messages, "videos": videos}


if sys.argv[3:] == ["dump"]:
    json.dump(dump(f"{out}/rs.db", json.load(open(f"{out}/since.json"))), open(f"{out}/saved.rs.json", "w"))
    sys.exit()

live = sqlite3.connect(os.environ["HUB_DB"])
for name in ("py.db", "rs.db"):
    copy = sqlite3.connect(f"{out}/{name}")
    live.backup(copy)
    copy.close()
since = live.execute("SELECT COALESCE(MAX(id), 0) FROM bugs").fetchone()[0]
json.dump(since, open(f"{out}/since.json", "w"))
jpegs = [bytes(r[0]) for r in live.execute("SELECT data FROM bug_images ORDER BY id DESC LIMIT 6")]
live.close()
real_video = next((f.read_bytes() for f in sorted((Path(os.environ["HUB_DB"]).parent / "bug-videos").glob("*.mp4"))), None)

os.environ["HUB_DB"] = f"{out}/py.db"
sys.path.insert(0, folder)
import hub  # noqa: E402

hub.INTERNAL_KEY = ""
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
        h.public_api("POST", "bugs", {})
    except (ValueError, json.JSONDecodeError) as error:
        return [400, {"error": str(error)}]
    head, body = h.wfile.getvalue().split(b"\r\n\r\n", 1)
    return [int(head.split(b" ")[1]), json.loads(body)]


def app1(j):  # an EXIF block with "GPS" right after the start
    gps = b"Exif\x00\x00GPS 48.73N 19.14E" + bytes(40)
    return j[:2] + b"\xff\xe1" + struct.pack(">H", len(gps) + 2) + gps + j[2:]


def comment(j):
    c = b"hidden <script>"
    return j[:2] + b"\xff\xfe" + struct.pack(">H", len(c) + 2) + c + j[2:]


def huge(j):
    i = 2
    while i < len(j) - 9:
        if j[i] == 0xFF and j[i + 1] in hub.JPEG_SOF:
            return j[:i + 5] + struct.pack(">HH", 9000, 100) + j[i + 9:]
        i += 2 + int.from_bytes(j[i + 2:i + 4], "big")
    return j


def box(kind, body):
    return struct.pack(">I", 8 + len(body)) + kind + body


mp4 = box(b"ftyp", b"isom" + bytes(4) + b"isom") + box(b"moov", box(b"udta", b"\xa9xyz+48.7+19.1/") + box(b"trak", box(b"meta", bytes(12)) + box(b"tkhd", bytes(20)))) + box(b"mdat", os.urandom(300))
mov = box(b"ftyp", b"qt  " + bytes(4) + b"qt  ") + box(b"moov", box(b"uuid", bytes(16))) + box(b"mdat", bytes(50))
videos = [mp4, mov, mp4[:-10], b"RIFF" + bytes(30), mp4 + b"tail!", box(b"ftyp", b"isom" + bytes(8)) + struct.pack(">I", 0) + b"mdat" + bytes(20)]
if real_video:
    videos.append(real_video)
images = jpegs + [app1(j) for j in jpegs[:3]] + [comment(j) for j in jpegs[:2]] + [j + b"<html>polyglot</html>" for j in jpegs[:2]]
images += [jpegs[0][:len(jpegs[0]) // 2], b"\x89PNG\r\n\x1a\n" + bytes(20), huge(jpegs[0])] if jpegs else []
random.seed(31)
q, answers = [], []
for n in range(160):
    ip = f"10.1.{n % 40}.{random.randint(1, 3)}"
    body = {"consent": random.choice([True] * 9 + [False, "true", None]), "kind": random.choice(["bug", "bug", "feature", "x", None]),
            "title": random.choice(["", "Bus not shown", "Line\nbreak\ttab\x07", "A" * 300, None]),
            "description": random.choice(["", "Mapa neukazuje autobus", "The bus is not on the map and it's late", "line1 line2", "x\r\ny", None]),
            "logs": random.choice(["", "Plan&Ride 2.19.0\nlanguage en\n...", "FATAL EXCEPTION: main\njava.lang.IllegalStateException: boom 42", None]),
            "email": random.choice(["", "a@b.sk", "bad@", "x y@z.sk", "a@b", "me@mail.example.com", None]),
            "name": random.choice(["", "Mišo", "Ann\nB", None]), "platform": random.choice(["android", "web", "ios", "", None]),
            "appVersion": random.choice(["2.19.0", "", None]), "device": random.choice(["Pixel 8", "", None]),
            "category": random.choice(["crash", "planner", "nope", None]), "language": random.choice(["en", "SK", "de", None, ""])}
    if random.random() < 0.4 and images:
        body["images"] = [base64.b64encode(random.choice(images)).decode() for _ in range(random.randint(1, 3))]
    if random.random() < 0.05:
        body["images"] = random.choice([["not base64!"], "text", [base64.b64encode(images[0]).decode()] * 6]) if images else "x"
    if random.random() < 0.25:
        body["video"] = base64.b64encode(random.choice(videos)).decode()
    raw = json.dumps(body).encode()
    q.append(("post:bugs", urllib.parse.urlencode({"body": raw.decode(), "ip": ip})))
    answers.append(ask(raw, ip))
for _ in range(12):  # past the 10 an hour of one address
    raw = json.dumps({"consent": True, "description": "again"}).encode()
    q.append(("post:bugs", urllib.parse.urlencode({"body": raw.decode(), "ip": "10.9.9.9"})))
    answers.append(ask(raw, "10.9.9.9"))
with open(f"{out}/queries.txt", "w", encoding="utf-8") as f:
    f.writelines(f"{r}\t{x}\n" for r, x in q)
with open(f"{out}/python.jsonl", "w", encoding="utf-8") as f:
    f.writelines(json.dumps(a, ensure_ascii=False) + "\n" for a in answers)
json.dump(dump(f"{out}/py.db", since), open(f"{out}/saved.py.json", "w"))
codes = {}
for a in answers:
    codes[a[0]] = codes.get(a[0], 0) + 1
saved = json.load(open(f"{out}/saved.py.json"))
print(len(q), "reports; status:", dict(sorted(codes.items())), "| saved:", len(saved["bugs"]), "bugs,", len(saved["images"]), "images,", len(saved["videos"]), "videos")
