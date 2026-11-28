"""
On the hub, read-only: every report's mails as Python makes them (queue_mail recorded, nothing sent) against Rust's
(emhub answer "mail"): recipients, subject, HTML, the text part, the message they belong to, reply-to.
"""
import json, sys, urllib.parse
sys.path.insert(0, sys.argv[1])
import hub  # noqa: E402

out = sys.argv[2]
made = []
hub.queue_mail = lambda to, subject, html, message_id=None, reply_to="": made.append([to, subject, html, hub.html_to_text(html), message_id, reply_to]) if to else None
q, answers = [], []
with hub.db() as conn:
    bugs = [r[0] for r in conn.execute("SELECT id FROM bugs ORDER BY id")]
    messages = [(r[0], r[1], r[2]) for r in conn.execute("SELECT id, kind, author FROM bug_messages WHERE kind IN ('reply', 'status') ORDER BY id")]
for b in bugs:
    del made[:]
    hub.bug_created_mails(b)
    q.append(("mail", urllib.parse.urlencode({"request": json.dumps({"kind": "bug-created", "id": b})})))
    answers.append([200, list(made)])
with hub.db() as conn:
    for mid, kind, author in messages:
        del made[:]
        if kind == "reply":
            hub.reply_mail(conn, mid, author, "agent@example.com")
            request = {"kind": "bug-reply", "message": mid, "agent": author, "agentEmail": "agent@example.com"}
        else:
            hub.status_mail(conn, mid)
            request = {"kind": "bug-status", "message": mid}
        q.append(("mail", urllib.parse.urlencode({"request": json.dumps(request)})))
        answers.append([200, list(made)])
with open(f"{out}/queries.txt", "w", encoding="utf-8") as f:
    f.writelines(f"{r}\t{x}\n" for r, x in q)
with open(f"{out}/python.jsonl", "w", encoding="utf-8") as f:
    f.writelines(json.dumps(a, ensure_ascii=False) + "\n" for a in answers)
print(len(q), "asked,", sum(len(a[1]) for a in answers), "mails")
