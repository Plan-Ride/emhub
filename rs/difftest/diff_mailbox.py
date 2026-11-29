"""
On the hub, read-only: the Mail tab's folders, the first page of each folder and the newest messages opened, Python's
IMAP code against Rust's on the live mailbox (Proton Bridge). Nothing is marked read: both open as a read-only user.
Writes queries.txt and python.jsonl for emhub answer; compare with diff_compare.py.
"""
import json, sys, urllib.parse
sys.path.insert(0, sys.argv[1])
import hub  # noqa: E402

out = sys.argv[2]
conn = hub.imap_connect()
q, answers = [], []
folders = hub.mail_folders(conn)
q.append(("mailbox/folders", ""))
answers.append([200, {"folders": folders, "names": {f: hub.imap_name(f) for f in folders}, "address": hub.setting("mail_from")}])
for folder in folders[:6]:
    listed = hub.mail_list(conn, folder, "", 0)
    q.append(("mailbox/list", urllib.parse.urlencode({"folder": folder})))
    answers.append([200, listed])
    for m in listed["messages"][:8]:
        msg = hub.mail_fetch(conn, folder, m["uid"], False)
        q.append(("mailbox/message", urllib.parse.urlencode({"folder": folder, "uid": m["uid"]})))
        answers.append([200, hub.mail_view(msg)])
conn.logout()
with open(f"{out}/queries.txt", "w", encoding="utf-8") as f:
    f.writelines(f"{r}\t{x}\n" for r, x in q)
with open(f"{out}/python.jsonl", "w", encoding="utf-8") as f:
    f.writelines(json.dumps(a, ensure_ascii=False) + "\n" for a in answers)
print(len(q), "asked")
