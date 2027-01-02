"""Reads length-prefixed messages on stdin and prints what the Python bridge's parse_message makes of each."""

import base64
import email
import json
import os
import struct
import sys

sys.path.insert(0, os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "..", "outbound-bridge"))
import bridge  # noqa: E402
from email import policy  # noqa: E402

LOST = []
# The bridge says so when it leaves an attachment behind.
bridge.LOG.warning = lambda *args: LOST.append(args)


class Envelope:
    mail_from = "env@example.org"
    rcpt_tos = ["r@example.net", "s@example.net", "r@example.net"]


def body(value):
    if isinstance(value, bytes):
        return {"bytes": base64.b64encode(value).decode()} if value else None
    return value or None


def show(raw):
    LOST.clear()
    try:
        m = bridge.parse_message(raw, Envelope())
    except Exception as exc:  # noqa: BLE001
        lost = isinstance(exc, LookupError)
        return {"error": True, "lost": lost, "why": f"{type(exc).__name__}: {exc}"}
    # Where the Python program loses content: a part it leaves behind, an enclosed message as the whole mail, or
    # bytes where the body should be.
    top = email.message_from_bytes(raw, policy=policy.default).get_content_maintype()
    m["lost"] = bool(LOST) or top == "message" or isinstance(m["text"], bytes)
    m["text"], m["html"] = body(m["text"]), body(m["html"])
    m["reply_to"] = m["reply_to"]["email"] if m["reply_to"] else None
    for key in ("subject", "message_id", "in_reply_to", "from_name", "from_email"):
        m[key] = str(m[key])
    try:
        json.dumps(m, ensure_ascii=False).encode()
    except Exception as exc:  # noqa: BLE001
        return {"error": True, "why": f"unserialisable {exc}"}
    return m


stream = sys.stdin.buffer
while True:
    head = stream.read(4)
    if len(head) < 4:
        break
    raw = stream.read(struct.unpack(">I", head)[0])
    print(json.dumps(show(raw)), flush=False)
