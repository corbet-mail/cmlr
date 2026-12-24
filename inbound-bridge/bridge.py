#!/usr/bin/env python3
"""Inbound HTTP -> LMTP bridge.

Some inbound-mail integrations can only speak HTTP, never raw SMTP/LMTP --
the motivating example is Cloudflare Email Routing, whose Worker runs on an
edge-compute platform where the only way to reach anything is `fetch()`,
not a TCP socket. This bridge is the other half of that bargain: it accepts
one POST per inbound message (envelope sender/recipients carried in
headers, the raw RFC 5322 message as the body) over whatever gets an HTTP
request onto this host -- an HTTP tunnel client, a reverse proxy, a mesh
VPN peer forwarding a port, the bridge neither knows nor cares -- and hands
it to a real mail server's local LMTP listener for normal delivery
(mailbox storage, Sieve filtering, alias/catch-all resolution: all of that
is the mail server's job, never this bridge's).

Security: binds loopback (or whatever LISTEN_HOST is set to) only; a
caller must present the shared secret as `Authorization: Bearer <token>`.
An unconfigured secret is treated as a deployment bug, not a supported
"auth disabled" mode -- see INBOUND_BRIDGE_ALLOW_UNAUTHENTICATED below for
the one deliberate exception.

Reliability: one LMTP transaction per recipient (LMTP gives one status
line per RCPT after DATA, unlike SMTP's one line for the whole
transaction, so blending recipients into a single caller-facing result
would misreport whichever ones didn't match the average). A temp-failure
(4xx) maps to HTTP 421 so the caller's own retry logic re-delivers; a hard
refusal (5xx) maps to HTTP 550 so the caller does NOT retry (retrying a
hard refusal just re-bounces the same message forever); success maps to
200. No message is ever silently dropped -- every outcome is a
distinguishable HTTP status the caller can act on correctly.

Stdlib only (http.server + smtplib), no third-party dependencies.
"""
import ctypes, logging, os, re, signal, smtplib, socket, sys, threading, time, urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

LISTEN_HOST = os.environ.get("INBOUND_BRIDGE_HOST", "127.0.0.1")
LISTEN_PORT = int(os.environ.get("INBOUND_BRIDGE_PORT", "2526"))
LMTP_HOST = os.environ.get("LMTP_HOST", "127.0.0.1")
LMTP_PORT = int(os.environ.get("LMTP_PORT", "24"))
# The name announced in LHLO. A SPAM-SCORE INPUT on every message this bridge
# ever delivers -- see the `lhloName` option in ../inbound-bridge.nix for the
# measurement and the reasoning. socket.getfqdn() rather than a bare label as
# the fallback, so an operator who never sets it still gets a qualified name.
LMTP_LHLO_NAME = os.environ.get("LMTP_LHLO_NAME", "").strip() or socket.getfqdn()
SECRET = os.environ.get("INBOUND_BRIDGE_SECRET", "").strip()
ALLOW_UNAUTHENTICATED = os.environ.get("INBOUND_BRIDGE_ALLOW_UNAUTHENTICATED", "").strip().lower() in (
    "1", "true", "yes",
)
MAX_SIZE = int(os.environ.get("INBOUND_BRIDGE_MAX_SIZE", str(64 * 1024 * 1024)))
# Seconds to wait on the LMTP socket. This bounds the SLOWEST phase of ingest --
# the mail server's post-DATA work (filtering, indexing, fsync) -- not the
# network, which is loopback. Too low on a small or loaded host and a delivery
# that would have succeeded is reported as a tempfail, whereupon the caller
# re-offers the same message forever.
LMTP_TIMEOUT = int(os.environ.get("INBOUND_BRIDGE_LMTP_TIMEOUT", "60"))
ALLOWED_CLIENTS = {
    a.strip() for a in os.environ.get("INBOUND_BRIDGE_ALLOWED_CLIENTS", "").split(",") if a.strip()
}

# Pause switch (optional). When INBOUND_BRIDGE_PAUSE_FILE names a file, every delivery is answered HTTP 421
# "paused" BEFORE any LMTP transaction is opened, and the caller (the Worker's spool) keeps the message and
# retries. The file is read on every request, so a ConfigMap volume change takes effect without a restart.
# Content "false" = running; "true" = paused; anything else, an empty file or a missing/unreadable file = paused
# (fail closed: a typo must not hide a wanted pause, and a refused delivery is only a delay, never a loss).
# Unset = the feature is off and the bridge behaves exactly as before.
PAUSE_FILE = os.environ.get("INBOUND_BRIDGE_PAUSE_FILE", "").strip()

# "The destination is back" signal (optional). INBOUND_BRIDGE_BACK_URL is the Worker's `POST /back` endpoint
# (the Worker spools mail while this bridge refuses it and retries on a backoff). The bridge calls it, with
# the shared secret as the bearer, on the two events that clear a hold: it STARTS (not paused), and the pause
# switch turns from paused to running. The Worker then offers its held mail now instead of at its backoff
# slots. Event driven: the pause switch is watched with inotify (no polling); where inotify is unavailable the
# watcher stays off and the Worker's own backoff covers it. Unset = the feature is off. Best effort: a failed
# call changes nothing but when held mail is retried.
BACK_URL = os.environ.get("INBOUND_BRIDGE_BACK_URL", "").strip()
BACK_TIMEOUT = 10
BACK_RETRY_DELAYS = (2, 10)  # seconds before the 2nd and 3rd attempt of one signal

LOG = logging.getLogger("inbound-bridge")


# Envelope addresses are personal data (who mailed whom) and logs ship off this
# box, so a log line may carry only an address's domain -- never its local part,
# and never a hash of it (a hash would still identify that part across logs).
# redact() is the one conversion every log line below goes through;
# redact_list() summarises a recipient list as a count and its domains;
# _redact_text() applies the same rule to an address embedded in free text a
# server sent back (LMTP replies commonly echo the recipient they refuse).
def redact(addr):
    """The domain of one envelope address, lowercased, or "?" if it has none."""
    text = str(addr or "").strip()
    if "<" in text and ">" in text:
        text = text[text.index("<") + 1 : text.index(">", text.index("<"))].strip()
    if "@" not in text:
        return "?"
    match = re.match(r"[a-z0-9.-]+", text.rsplit("@", 1)[-1].strip().lower())
    domain = match.group(0).rstrip(".") if match else ""
    return domain or "?"


def redact_list(addrs):
    """`n=<count> domains=<sorted unique domains>` for a list of addresses."""
    addrs = list(addrs or [])
    domains = sorted({redact(a) for a in addrs})
    return f"n={len(addrs)} domains={','.join(domains)}"


# The local part is anything up to whitespace or a delimiter, so a non-ASCII local part (jörg@...) goes whole.
_EMAIL_RE = re.compile(r'[^\s<>()\[\]{},;:"@]+@[A-Za-z0-9.-]+')


def _redact_text(text):
    """Replace any address embedded in free text by its domain, for logging only."""
    return _EMAIL_RE.sub(lambda m: redact(m.group(0)), str(text))


def pause_state():
    """Returns None when deliveries may proceed, else the reason string."""
    if not PAUSE_FILE:
        return None
    try:
        with open(PAUSE_FILE, encoding="utf-8", errors="replace") as f:
            value = f.read(64).strip().lower()
    except OSError as e:
        return f"switch unreadable ({e.__class__.__name__})"
    if value == "false":
        return None
    if value == "true":
        return "paused"
    return f"switch garbled ({value[:20]!r})"


def announce_back(reason):
    """POSTs the "destination is back" signal; returns True when the Worker acknowledged it. Never raises."""
    if not BACK_URL:
        return False
    if not SECRET or not BACK_URL.lower().startswith(("http://", "https://")):
        LOG.warning("back signal (%s) not sent: needs INBOUND_BRIDGE_SECRET and an http(s) INBOUND_BRIDGE_BACK_URL", reason)
        return False
    for attempt in range(len(BACK_RETRY_DELAYS) + 1):
        # Cloudflare answers 403 to the default Python-urllib client name before the Worker sees the request (seen live 2026-12-19).
        request = urllib.request.Request(BACK_URL, data=b"", method="POST", headers={"Authorization": f"Bearer {SECRET}", "User-Agent": "cmlr-inbound-bridge"})
        try:
            with urllib.request.urlopen(request, timeout=BACK_TIMEOUT) as response:
                response.read(256)
                LOG.info("back signal sent (%s): HTTP %s", reason, response.status)
                return True
        except Exception as e:  # noqa: BLE001
            LOG.warning("back signal failed (%s, attempt %d): %s", reason, attempt + 1, e)
        if attempt < len(BACK_RETRY_DELAYS):
            time.sleep(BACK_RETRY_DELAYS[attempt])
    return False


def announce_back_async(reason):
    """The signal on its own thread, so neither the listener nor the watcher waits for the network."""
    thread = threading.Thread(target=announce_back, args=(reason,), name="announce-back", daemon=True)
    thread.start()
    return thread


_IN_MODIFY, _IN_ATTRIB, _IN_CLOSE_WRITE, _IN_MOVED_TO, _IN_CREATE, _IN_DELETE = 0x2, 0x4, 0x8, 0x80, 0x100, 0x200
_PAUSE_EVENTS = _IN_MODIFY | _IN_ATTRIB | _IN_CLOSE_WRITE | _IN_MOVED_TO | _IN_CREATE | _IN_DELETE


def watch_pause_switch(on_running):
    """Calls on_running() each time the pause switch turns from paused to running. Event driven: an inotify watch on
    the switch's directory (a ConfigMap volume swaps its `..data` link in that directory, an edited file changes in
    it), re-reading the switch on every event. Returns the watcher thread, or None when there is no switch or no
    inotify (the caller's backoff then stands)."""
    if not PAUSE_FILE:
        return None
    try:
        libc = ctypes.CDLL(None, use_errno=True)
        fd = libc.inotify_init1(os.O_CLOEXEC)
        if fd < 0:
            raise OSError(ctypes.get_errno(), "inotify_init1")
        directory = os.path.dirname(os.path.abspath(PAUSE_FILE)) or "."
        if libc.inotify_add_watch(fd, os.fsencode(directory), _PAUSE_EVENTS) < 0:
            os.close(fd)
            raise OSError(ctypes.get_errno(), f"inotify_add_watch {directory}")
    except (OSError, AttributeError) as e:
        LOG.warning("pause switch not watched (%s): the Worker's own backoff will find the bridge running again", e)
        return None
    paused = pause_state() is not None

    def run():
        nonlocal paused
        while True:
            try:
                if not os.read(fd, 4096):
                    return
            except OSError:
                return
            now_paused = pause_state() is not None
            if paused and not now_paused:
                LOG.info("pause switch turned off")
                on_running()
            paused = now_paused

    thread = threading.Thread(target=run, name="pause-watch", daemon=True)
    thread.start()
    return thread


# Cloudflare Email Routing prepends one `Authentication-Results: mx.cloudflare.net;` header
# (dkim/dmarc/spf as it verified them at the edge). The Worker never sees the client IP or HELO,
# so this is the only sender-authentication signal behind the spooler. Anything the sender
# supplied in the same header names is untrusted (Cloudflare's header is the topmost one), so
# every Authentication-Results and any X-CF-Auth in the message is removed and exactly one
# `X-CF-Auth: dkim=..; dmarc=..; spf=..` built from Cloudflare's own header is added on top.
# Only an Authentication-Results header above the second Received, behind a first Received that
# says `by cloudflare-email.net`, counts. Stalwart's spam rules score the result; no header, no score.
_AUTH_METHOD = re.compile(r"\b(dkim|dmarc|spf)=(pass|fail|softfail|none|neutral|temperror|permerror)\b", re.I)
_DMARC_POLICY = re.compile(r"policy\.dmarc=(none|quarantine|reject)\b", re.I)


def tag_cloudflare_auth(raw):
    sep = b"\r\n\r\n" if b"\r\n\r\n" in raw[:65536] else b"\n\n"
    head, mid, body = raw.partition(sep)
    nl = b"\r\n" if sep.startswith(b"\r") else b"\n"
    lines = head.split(nl)
    blocks, cur = [], []
    for ln in lines:
        if ln[:1] in (b" ", b"\t") and cur:
            cur.append(ln)
        else:
            if cur:
                blocks.append(cur)
            cur = [ln]
    if cur:
        blocks.append(cur)
    verdict, kept, edge_hop, received = None, [], False, 0
    for b in blocks:
        name = b[0].split(b":", 1)[0].strip().lower()
        if name == b"received":
            received += 1
            edge_hop = edge_hop or (received == 1 and b"by cloudflare-email.net" in b" ".join(b))
        if name == b"authentication-results":
            text = b" ".join(x.strip() for x in b).decode("latin-1")
            # Cloudflare's header sits above the second Received (its own hop is the first one).
            if verdict is None and edge_hop and received == 1 and re.match(r"authentication-results:\s*mx\.cloudflare\.net\b", text, re.I):
                verdict = text
            continue
        if name == b"x-cf-auth":
            continue
        kept.append(b)
    out = []
    if verdict is not None:
        seen = {}
        for m, r in _AUTH_METHOD.findall(verdict):
            seen.setdefault(m.lower(), r.lower())
        pol = _DMARC_POLICY.search(verdict)
        parts = [f"{m}={seen[m]}" for m in ("dkim", "dmarc", "spf") if m in seen]
        if pol and seen.get("dmarc") == "fail":
            parts.append(f"policy={pol.group(1).lower()}")
        if parts:
            out.append(("X-CF-Auth: " + "; ".join(parts)).encode())
    flat = [ln for b in kept for ln in b]
    return nl.join(out + flat) + mid + body


def deliver_one(mail_from, rcpt, raw):
    """One LMTP transaction for a single recipient. Returns (ok, tempfail, detail).

    Deliberately per-recipient rather than one multi-RCPT transaction:
    LMTP (unlike SMTP) gives an individual status line per recipient after
    DATA specifically so a multi-recipient delivery can partially succeed.
    Averaging that into one result for the whole POST would force a single
    caller-facing status where several recipients were actually right and
    others actually wrong; calling this once per recipient instead means
    every entry in the caller's result map reflects what really happened
    to that one mailbox.
    """
    lmtp = smtplib.LMTP(LMTP_HOST, LMTP_PORT, timeout=LMTP_TIMEOUT)
    try:
        code, resp = lmtp.docmd("LHLO", LMTP_LHLO_NAME)     # LMTP greets with LHLO, not HELO/EHLO
        if code >= 400:
            return False, True, f"LHLO {code} {resp!r}"
        code, resp = lmtp.mail(mail_from or "")
        if code >= 400:
            return False, code < 500, f"MAIL {code} {resp!r}"
        code, resp = lmtp.rcpt(rcpt)
        if code >= 400:
            return False, code < 500, f"RCPT {code} {resp!r}"
        code, resp = lmtp.data(raw)
        return code < 400, (400 <= code < 500), f"DATA {code} {resp!r}"
    finally:
        try:
            lmtp.quit()
        except Exception:
            pass


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *a):
        pass  # we log ourselves, with our own format and level

    def _reply(self, code, msg, close=False):
        b = (msg + "\n").encode()
        try:
            self.send_response(code)
            self.send_header("Content-Type", "text/plain")
            self.send_header("Content-Length", str(len(b)))
            if close:
                self.close_connection = True
                self.send_header("Connection", "close")
            self.end_headers()
            self.wfile.write(b)
        except (BrokenPipeError, ConnectionResetError) as e:
            # Observed in production: a caller can disconnect the instant it
            # has what it needs, and that sometimes lands between us
            # finishing delivery and us writing the HTTP response back --
            # i.e. AFTER the code=200 (successful-delivery) case already
            # fully succeeded. Letting that write failure raise uncaught
            # previously surfaced to the caller as a failed POST despite the
            # message already being delivered, which risks a retry-induced
            # DUPLICATE delivery on any caller that treats "no response" as
            # "try again" -- the caller has no way to know the first attempt
            # actually landed. Delivery itself is unaffected either way;
            # just log it so a real pattern of these stays visible without
            # tearing down the request thread over what is, from the
            # mailbox's point of view, a non-event.
            LOG.warning("reply write failed (caller disconnected, code=%s): %s", code, e)

    def do_POST(self):
        if ALLOWED_CLIENTS and self.client_address[0] not in ALLOWED_CLIENTS:
            # Defense-in-depth only, not the real access control: on the
            # common deployment shape (this bridge on loopback, behind an
            # HTTP tunnel client or reverse proxy) every request arrives
            # from that one local process's address regardless of who the
            # original remote caller actually was, so this mostly narrows
            # "which local processes may talk to the bridge at all" rather
            # than "which remote parties may inject mail". The bearer
            # secret below is what actually gates that.
            LOG.warning("client %s not in allow-list", self.client_address)
            return self._reply(403, "forbidden", close=True)
        if SECRET and self.headers.get("Authorization", "") != f"Bearer {SECRET}":
            LOG.warning("auth fail from %s", self.client_address)
            return self._reply(401, "unauthorized", close=True)
        pause = pause_state()
        if pause is not None:
            # Before the body is read and before LMTP: nothing is consumed or delivered. Close the connection
            # so the unread body cannot be parsed as the next request on a keep-alive socket.
            LOG.warning("paused: refused delivery from=%s %s (%s)",
                        redact((self.headers.get("X-Mail-From") or "").strip()),
                        redact_list([(r.strip().strip("<>")) for r in (self.headers.get("X-Rcpt-To") or "").split(",") if r.strip()]),
                        pause)
            self.close_connection = True
            return self._reply(421, "paused", close=True)
        mail_from = (self.headers.get("X-Mail-From") or "").strip().strip("<>")
        rcpts = [r.strip().strip("<>") for r in (self.headers.get("X-Rcpt-To") or "").split(",") if r.strip()]
        if not rcpts:
            return self._reply(400, "missing X-Rcpt-To", close=True)
        try:
            n = int(self.headers.get("Content-Length", "0"))
        except ValueError:
            n = 0
        if n <= 0 or n > MAX_SIZE:
            return self._reply(400, f"bad content length {n}", close=True)
        raw = tag_cloudflare_auth(self.rfile.read(n))

        results, ok_any, tempfail_any = {}, False, False
        for r in rcpts:
            try:
                ok, tempfail, detail = deliver_one(mail_from, r, raw)
            except Exception as e:  # noqa: BLE001
                ok, tempfail, detail = False, True, f"exc {e}"
            results[r] = detail
            ok_any = ok_any or ok
            tempfail_any = tempfail_any or (tempfail and not ok)
        if ok_any:
            LOG.info("delivered from=%s %s %s", redact(mail_from), redact_list(rcpts),
                     _redact_text(results))
            return self._reply(200, f"delivered {results}")
        if tempfail_any:
            LOG.warning("tempfail from=%s %s %s", redact(mail_from), redact_list(rcpts),
                        _redact_text(results))
            return self._reply(421, f"temp failure {results}")
        LOG.warning("refused from=%s %s %s", redact(mail_from), redact_list(rcpts),
                    _redact_text(results))
        return self._reply(550, f"refused {results}")


def main():
    logging.basicConfig(
        level=os.environ.get("INBOUND_BRIDGE_LOG_LEVEL", "INFO"),
        format="%(asctime)s %(levelname)s %(name)s %(message)s",
        stream=sys.stdout,
    )
    if not SECRET and not ALLOW_UNAUTHENTICATED:
        # No shared secret configured, and nobody explicitly opted into
        # running open -- refuse to start, the same fail-closed default the
        # sibling outbound bridge uses when it has no relay keys configured
        # at all. An unauthenticated inbound endpoint that injects arbitrary
        # mail into a real mailbox is a strictly worse failure mode than a
        # service that refuses to start, and a mere warning log for that
        # condition is exactly the kind of thing that goes unnoticed until
        # it's an incident.
        LOG.error(
            "no INBOUND_BRIDGE_SECRET configured and INBOUND_BRIDGE_ALLOW_UNAUTHENTICATED "
            "is not set -- refusing to start unauthenticated"
        )
        sys.exit(1)
    if not SECRET:
        LOG.warning(
            "running UNAUTHENTICATED (INBOUND_BRIDGE_ALLOW_UNAUTHENTICATED is set) -- "
            "only safe if nothing untrusted can reach %s:%d", LISTEN_HOST, LISTEN_PORT,
        )
    LOG.info(
        "inbound-bridge on %s:%d -> LMTP %s:%d (max %d bytes)",
        LISTEN_HOST, LISTEN_PORT, LMTP_HOST, LMTP_PORT, MAX_SIZE,
    )
    # SIGTERM (what a container runtime or service manager sends to stop) ends the program the way Ctrl-C does: the
    # listener closes and the process exits 0, so it can run as /bin/cmlr-inbound-bridge without a wrapper.
    signal.signal(signal.SIGTERM, signal.default_int_handler)
    server = ThreadingHTTPServer((LISTEN_HOST, LISTEN_PORT), Handler)
    if BACK_URL:
        # Listening already (the socket is bound): anything the Worker sends at once waits in the accept queue.
        watch_pause_switch(lambda: announce_back_async("pause switch off"))
        if pause_state() is None:
            announce_back_async("start")
    try:
        server.serve_forever()
    except KeyboardInterrupt:
        LOG.info("stopping")
    finally:
        server.server_close()


if __name__ == "__main__":
    main()
