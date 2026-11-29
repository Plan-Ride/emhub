"""
On the hub: the timetable built by Python (timetable.load) against the one built by Rust (emhub build), from the same
feeds and a copy of the database (the map edits, lines, submissions, settings). Step 1 (python): copies the database
and writes python.json. Step 2 (compare): every field of the two snapshots, the first differences shown.
"""
import json, os, sqlite3, sys

folder, out = sys.argv[1], sys.argv[2]
if sys.argv[3:] == ["compare"]:
    a, b = json.load(open(f"{out}/python.json")), json.load(open(f"{out}/rust.json"))
    for key in sorted(set(a) | set(b)):
        if key in ("built", "generation"):
            continue
        x, y = a.get(key), b.get(key)
        if x == y:
            print(f"same      {key}")
            continue
        print(f"DIFFERENT {key}")
        if isinstance(x, list) and isinstance(y, list):
            print(f"   lengths py {len(x)} rs {len(y)}")
            n = 0
            for i, (p, r) in enumerate(zip(x, y)):
                if p != r:
                    print(f"   [{i}] py {json.dumps(p, ensure_ascii=False)[:300]}\n   [{i}] rs {json.dumps(r, ensure_ascii=False)[:300]}")
                    n += 1
                    if n >= 4:
                        break
            print(f"   differing items: {sum(1 for p, r in zip(x, y) if p != r)}")
        elif isinstance(x, dict) and isinstance(y, dict):
            only_py, only_rs = set(x) - set(y), set(y) - set(x)
            diff = [k for k in set(x) & set(y) if x[k] != y[k]]
            print(f"   keys py {len(x)} rs {len(y)}; only py {sorted(only_py)[:5]} only rs {sorted(only_rs)[:5]}; differing {len(diff)}")
            for k in sorted(diff)[:3]:
                print(f"   [{k}] py {json.dumps(x[k], ensure_ascii=False)[:300]}\n   [{k}] rs {json.dumps(y[k], ensure_ascii=False)[:300]}")
        else:
            print(f"   py {json.dumps(x)[:300]}\n   rs {json.dumps(y)[:300]}")
    sys.exit()

live = sqlite3.connect(os.environ["HUB_DB"])
c = sqlite3.connect(f"{out}/hub.db")
live.backup(c)
c.close()
live.close()
os.environ.setdefault("HUB_GTFS_DIR", os.path.join(os.path.dirname(os.environ["HUB_DB"]), "gtfs"))
os.environ["HUB_DB"] = f"{out}/hub.db"
sys.path.insert(0, folder)
import hub, timetable  # noqa: E402

hub.load_map_edits()
timetable.load(hub.GTFS_DIR, hub.gtfs_feeds())
with open(f"{out}/python.json", "w", encoding="utf-8") as f:
    json.dump(timetable.snapshot(timetable.current), f, ensure_ascii=False, separators=(",", ":"))
print("python:", len(timetable.current.trips), "trips")
