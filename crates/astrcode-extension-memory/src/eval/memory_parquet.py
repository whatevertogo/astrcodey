import json
import sys
import pyarrow.parquet as pq


def extract_text(msg: dict) -> str:
    raw = msg.get("text")
    if raw is None:
        raw = msg.get("content")
    if isinstance(raw, str):
        text = raw
    elif isinstance(raw, list):
        parts = []
        for item in raw:
            if isinstance(item, str):
                parts.append(item)
            elif isinstance(item, dict):
                val = item.get("text") or item.get("content")
                if isinstance(val, str):
                    parts.append(val)
        text = "\n".join(parts)
    else:
        text = ""

    if not text.strip() and msg.get("tool_calls"):
        try:
            text = json.dumps(msg["tool_calls"], ensure_ascii=False, default=str)
        except Exception:
            text = ""
    return text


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
        # Preserve 1-to-1 array indices so gold (session_id, message) indices stay aligned.
        for m in raw_msgs:
            if isinstance(m, str):
                try:
                    m = json.loads(m)
                except Exception:
                    msgs.append({"role": "", "text": ""})
                    continue
            if isinstance(m, dict):
                msgs.append({
                    "role": str(m.get("role") or ""),
                    "text": extract_text(m),
                })
            else:
                msgs.append({"role": "", "text": ""})
        out = {
            "session_id": str(row.get("session_id") or ""),
            "sent_at": str(row.get("sent_at") or ""),
            "messages": msgs,
        }
        sys.stdout.write(json.dumps(out, ensure_ascii=False, default=str) + "\n")
