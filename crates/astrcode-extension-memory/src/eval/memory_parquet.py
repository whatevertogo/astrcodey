import json
import sys
import pyarrow.parquet as pq

path = sys.argv[1]
table = pq.read_table(path)
for batch in table.to_batches():
    for row in batch.to_pylist():
        raw_msgs = row.get("messages") or []
        if isinstance(raw_msgs, str):
            try:
                raw_msgs = json.loads(raw_msgs)
            except Exception:
                raw_msgs = []
        msgs = []
        for m in raw_msgs:
            if isinstance(m, str):
                try:
                    m = json.loads(m)
                except Exception:
                    continue
            if isinstance(m, dict):
                msgs.append(m)
        out = {
            "session_id": str(row.get("session_id") or ""),
            "sent_at": str(row.get("sent_at") or ""),
            "messages": msgs,
        }
        sys.stdout.write(json.dumps(out, ensure_ascii=False, default=str) + "\n")
