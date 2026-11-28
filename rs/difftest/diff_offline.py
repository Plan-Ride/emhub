"""On the hub: offline region packs (and the region list), Python against Rust from the same timetable."""
import json, sys, urllib.parse
sys.path.insert(0, sys.argv[1])
import hub, timetable  # noqa: E402

out = sys.argv[2]
hub.load_map_edits()
timetable.load(hub.GTFS_DIR, hub.gtfs_feeds())
t = timetable.current
with open(f"{out}/snapshot.json", "w", encoding="utf-8") as f:
    json.dump(timetable.snapshot(t), f, ensure_ascii=False, separators=(",", ":"))
q = [("offline", "")] + [("offline/region", urllib.parse.urlencode({"id": r, **({"rail": "1"} if rail else {})})) for r in hub.OFFLINE_REGIONS for rail in (False, True)]
q += [("offline/region", "id=xx"), ("offline/region", "")]
answers = [list(hub.timetable_query(r, dict(urllib.parse.parse_qsl(x)))) for r, x in q]
with open(f"{out}/queries.txt", "w", encoding="utf-8") as f:
    f.writelines(f"{r}\t{x}\n" for r, x in q)
with open(f"{out}/python.jsonl", "w", encoding="utf-8") as f:
    f.writelines(json.dumps(a, ensure_ascii=False) + "\n" for a in answers)
print(len(q), "asked;", sum(len(a[1].get("trips", [])) for a in answers if a[0] == 200), "trips in the packs")
