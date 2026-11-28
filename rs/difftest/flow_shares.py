"""
Shares and arrival links, step by step, against a server (host:port): python3 flow_shares.py 127.0.0.1:8081 > py.json
and 127.0.0.1:8092 > rs.json, then compare. Random ids, codes, tokens and times are replaced by placeholders, so
only the behaviour is compared. App key: HUB_APP_KEYS. Nothing is written to the database (shares live in memory).
"""
import base64, http.client, json, os, re, socket, struct, sys, time

host, port = sys.argv[1].split(":")
KEY = os.environ["HUB_APP_KEYS"].strip('"').split(",")[0]
steps = []


def call(method, path, body=None):
    c = http.client.HTTPConnection(host, int(port), timeout=20)
    data = json.dumps(body).encode() if isinstance(body, dict) else body
    c.request(method, path, body=data, headers={"X-App-Key": KEY, "Content-Type": "application/json", "CF-Connecting-IP": "203.0.113.50"})
    r = c.getresponse()
    raw = r.read()
    try:
        out = json.loads(raw)
    except ValueError:
        out = raw.decode(errors="replace")
    return r.status, out


def note(name, value):
    steps.append([name, value])
    return value


class WS:
    def __init__(self, path):
        self.s = socket.create_connection((host, int(port)), timeout=10)
        key = base64.b64encode(os.urandom(16)).decode()
        self.s.sendall((f"GET {path} HTTP/1.1\r\nHost: x\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {key}\r\n"
                        f"Sec-WebSocket-Version: 13\r\nX-App-Key: {KEY}\r\n\r\n").encode())
        head = b""
        while b"\r\n\r\n" not in head:
            head += self.s.recv(1)
        self.status = int(head.split(b" ")[1])
        self.buf = b""

    def send(self, obj):
        payload = json.dumps(obj).encode()
        mask = os.urandom(4)
        n = len(payload)
        header = bytes([0x81, 0x80 | n]) if n < 126 else bytes([0x81, 0x80 | 126]) + struct.pack(">H", n)
        self.s.sendall(header + mask + bytes(c ^ mask[i % 4] for i, c in enumerate(payload)))

    def _read(self, n):
        while len(self.buf) < n:
            chunk = self.s.recv(4096)
            if not chunk:
                raise ConnectionError
            self.buf += chunk
        out, self.buf = self.buf[:n], self.buf[n:]
        return out

    def recv(self):
        while True:
            b1, b2 = self._read(2)
            n = b2 & 0x7F
            if n == 126:
                n = struct.unpack(">H", self._read(2))[0]
            payload = self._read(n)
            if b1 & 0x0F == 1:
                return json.loads(payload)


def norm(v):
    text = json.dumps(v, sort_keys=True)
    text = re.sub(r'"(id|token|claimId|owner)": "[A-Za-z0-9_-]{12,40}"', r'"\1": "<random>"', text)
    text = re.sub(r'"code": "\d{6}"', '"code": "<code>"', text)
    text = re.sub(r'"(expiresAt|at)": \d+', r'"\1": "<time>"', text)
    text = re.sub(r'/eta/[A-Za-z0-9_-]{12}', '/eta/<id>', text)
    text = re.sub(r'Updated \d+ min ago', 'Updated <n> min ago', text)
    return json.loads(text)


trip = "c2FkLXp2b2xlbi1hcw_L060101-1-20261128"
s, share = call("POST", "/api/v1/shares", {"trip": trip, "label": "Ann's bus\n"})
note("create", [s, share])
note("create bad trip", call("POST", "/api/v1/shares", {"trip": "a b"}))
note("owner status waiting", call("GET", f"/api/v1/shares/{share['id']}?token={share['token']}"))
note("owner wrong token", call("GET", f"/api/v1/shares/{share['id']}?token=x"))
note("accept before claim", call("POST", f"/api/v1/shares/{share['id']}/accept", {"token": share["token"]}))
owner = WS(f"/api/v1/shares/live?side=owner&id={share['id']}&token={share['token']}")
note("owner socket", [owner.status, owner.recv()])
note("claim bad code", call("POST", "/api/v1/shares/claim", {"code": "12345", "name": "Bob"}))
wrong = "000000" if share["code"] != "000000" else "000001"
note("claim wrong code", call("POST", "/api/v1/shares/claim", {"code": wrong, "name": "Bob"}))
s, claim = call("POST", "/api/v1/shares/claim", {"code": share["code"], "name": "Bob\tB"})
note("claim", [s, claim])
note("owner hears the claim", owner.recv())
note("code used twice", call("POST", "/api/v1/shares/claim", {"code": share["code"], "name": "Eve"}))
note("claim status asked", call("GET", f"/api/v1/shares/claim/{claim['claimId']}?token={claim['token']}"))
note("claim position before accept", call("POST", f"/api/v1/shares/claim/{claim['claimId']}/position", {"token": claim["token"], "lat": 48.7, "lon": 19.1}))
claimer = WS(f"/api/v1/shares/live?side=claim&id={claim['claimId']}&token={claim['token']}")
note("claim socket", [claimer.status, claimer.recv()])
note("accept", call("POST", f"/api/v1/shares/{share['id']}/accept", {"token": share["token"]}))
note("owner hears accepted", owner.recv())
note("claimer hears accepted", claimer.recv())
note("owner position", call("POST", f"/api/v1/shares/{share['id']}/position", {"token": share["token"], "lat": 48.7361234567, "lon": "19.1461", "accuracy": 99999}))
note("claimer hears owner", claimer.recv())
claimer.send({"type": "position", "lat": 48.71, "lon": 19.12, "accuracy": 12})
note("owner hears claimer (socket)", owner.recv())
note("bad position", call("POST", f"/api/v1/shares/{share['id']}/position", {"token": share["token"], "lat": 200, "lon": 0}))
note("claim position", call("POST", f"/api/v1/shares/claim/{claim['claimId']}/position", {"token": claim["token"], "lat": 48.72, "lon": 19.13}))
note("owner hears claimer (api)", owner.recv())
note("owner status accepted", call("GET", f"/api/v1/shares/{share['id']}?token={share['token']}"))
note("claim status accepted", call("GET", f"/api/v1/shares/claim/{claim['claimId']}?token={claim['token']}"))
note("late socket gets the last position", (lambda w: [w.status, w.recv(), w.recv()])(WS(f"/api/v1/shares/live?side=claim&id={claim['claimId']}&token={claim['token']}")))
note("cancel", call("POST", f"/api/v1/shares/{share['id']}/cancel", {"token": share["token"]}))
note("claimer hears cancelled", claimer.recv())
note("socket wrong token", WS(f"/api/v1/shares/live?side=owner&id={share['id']}&token=nope").status)
note("unknown share route", call("GET", "/api/v1/shares"))
s, eta = call("POST", "/api/v1/eta", {"label": "Ann <b>", "stop": "Zvolen, AS"})
note("eta create", [s, eta])
note("eta page waiting", call("GET", f"/eta/{eta['id']}"))
note("eta update", call("POST", f"/api/v1/eta/{eta['id']}", {"token": eta["token"], "arrivalMs": (int(time.time()) + 600) * 1000, "delaySeconds": 190, "line": "60101"}))
note("eta bad numbers", call("POST", f"/api/v1/eta/{eta['id']}", {"token": eta["token"], "arrivalMs": "soon"}))
note("eta wrong token", call("POST", f"/api/v1/eta/{eta['id']}", {"token": "x"}))
note("eta page", call("GET", f"/eta/{eta['id']}"))
note("eta end", call("POST", f"/api/v1/eta/{eta['id']}/end", {"token": eta["token"]}))
note("eta page ended", call("GET", f"/eta/{eta['id']}"))
note("eta page unknown", call("GET", "/eta/nope"))
print(json.dumps([[n, norm(v)] for n, v in steps], ensure_ascii=False, indent=1))
