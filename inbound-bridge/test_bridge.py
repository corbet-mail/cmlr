#!/usr/bin/env python3
"""Behavioural tests for the inbound HTTP -> LMTP bridge.

These pin the properties the module docstring promises, because every one of
them fails silently if broken. A status mapped the wrong way does not raise: it
makes a caller retry a hard refusal forever, or drop a message that only needed
retrying. Nothing about that shows up in a log you would notice.

Stdlib only, matching the bridge itself — no pytest, no mock library.
"""
import http.client
import http.server
import os
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import threading
import time
import unittest
import urllib.error
import urllib.request
from http.server import ThreadingHTTPServer

# The bridge reads its configuration into module-level constants at import time,
# so the environment has to be set up before the import rather than after.
os.environ.setdefault("INBOUND_BRIDGE_SECRET", "test-secret")
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))

import bridge  # noqa: E402


class FakeLMTP:
    """Stands in for smtplib.LMTP, scripted per stage.

    `script` maps a stage name to the (code, response) that stage should return.
    Any stage left out succeeds with 250. Every instance appends itself to
    `instances`, which is how the per-recipient property is observed: one
    transaction per recipient means one instance per recipient.
    """

    instances = []
    script = {}

    def __init__(self, host, port, timeout=None):
        self.host, self.port, self.timeout = host, port, timeout
        self.stages = []
        self.quit_called = False
        FakeLMTP.instances.append(self)

    def _result(self, stage):
        self.stages.append(stage)
        return FakeLMTP.script.get(stage, (250, b"ok"))

    def docmd(self, cmd, arg=None):
        return self._result(cmd.lower())

    def mail(self, sender):
        self.sender = sender
        return self._result("mail")

    def rcpt(self, recipient):
        self.recipient = recipient
        return self._result("rcpt")

    def data(self, raw):
        self.raw = raw
        return self._result("data")

    def quit(self):
        self.quit_called = True


class DeliverOneTest(unittest.TestCase):
    """The (ok, tempfail, detail) contract of a single LMTP transaction."""

    def setUp(self):
        FakeLMTP.instances = []
        FakeLMTP.script = {}
        self._real = bridge.smtplib.LMTP
        bridge.smtplib.LMTP = FakeLMTP

    def tearDown(self):
        bridge.smtplib.LMTP = self._real

    def test_clean_delivery_is_ok_and_not_tempfail(self):
        ok, tempfail, _ = bridge.deliver_one("s@example.com", "r@example.com", b"raw")
        self.assertTrue(ok)
        self.assertFalse(tempfail)

    def test_lhlo_failure_is_always_temporary(self):
        # A greeting failure says nothing about the message, only about the
        # server's current state — so it must never be reported as a refusal,
        # not even on a 5xx. Getting this wrong bounces mail because the mail
        # server was briefly busy.
        for code in (421, 500, 550):
            with self.subTest(code=code):
                FakeLMTP.script = {"lhlo": (code, b"nope")}
                ok, tempfail, _ = bridge.deliver_one("s@example.com", "r@example.com", b"raw")
                self.assertFalse(ok)
                self.assertTrue(tempfail, "an LHLO failure must be retryable regardless of code")

    def test_4xx_is_temporary_and_5xx_is_permanent(self):
        # The distinction the whole bridge exists to preserve: 4xx means "ask me
        # again", 5xx means "never ask me again". Collapsing them either
        # re-bounces a message forever or discards one that would have delivered.
        for stage in ("mail", "rcpt", "data"):
            with self.subTest(stage=stage, kind="4xx"):
                FakeLMTP.script = {stage: (450, b"later")}
                ok, tempfail, _ = bridge.deliver_one("s@example.com", "r@example.com", b"raw")
                self.assertFalse(ok)
                self.assertTrue(tempfail)
            with self.subTest(stage=stage, kind="5xx"):
                FakeLMTP.script = {stage: (550, b"never")}
                ok, tempfail, _ = bridge.deliver_one("s@example.com", "r@example.com", b"raw")
                self.assertFalse(ok)
                self.assertFalse(tempfail)

    def test_connection_is_always_closed(self):
        FakeLMTP.script = {"rcpt": (550, b"no such user")}
        bridge.deliver_one("s@example.com", "r@example.com", b"raw")
        self.assertTrue(FakeLMTP.instances[0].quit_called,
                        "a refused transaction must still close its connection")


class HttpBehaviourTest(unittest.TestCase):
    """The caller-facing half: one HTTP status per outcome, over a real socket."""

    @classmethod
    def setUpClass(cls):
        cls._real = bridge.smtplib.LMTP
        bridge.smtplib.LMTP = FakeLMTP
        cls.server = ThreadingHTTPServer(("127.0.0.1", 0), bridge.Handler)
        cls.port = cls.server.server_address[1]
        cls.thread = threading.Thread(target=cls.server.serve_forever, daemon=True)
        cls.thread.start()

    @classmethod
    def tearDownClass(cls):
        cls.server.shutdown()
        cls.server.server_close()
        bridge.smtplib.LMTP = cls._real

    def setUp(self):
        FakeLMTP.instances = []
        FakeLMTP.script = {}
        bridge.SECRET = "test-secret"
        bridge.ALLOWED_CLIENTS = set()
        bridge.PAUSE_FILE = ""

    def post(self, rcpts="r@example.com", body=b"raw message", token="test-secret", mail_from="s@example.com"):
        req = urllib.request.Request(
            f"http://127.0.0.1:{self.port}/", data=body, method="POST")
        req.add_header("X-Mail-From", mail_from)
        req.add_header("X-Rcpt-To", rcpts)
        if token is not None:
            req.add_header("Authorization", f"Bearer {token}")
        try:
            with urllib.request.urlopen(req, timeout=10) as r:
                return r.status
        except urllib.error.HTTPError as e:
            return e.code

    def test_success_is_200(self):
        self.assertEqual(self.post(), 200)

    def test_temporary_failure_is_421_so_the_caller_retries(self):
        FakeLMTP.script = {"data": (450, b"later")}
        self.assertEqual(self.post(), 421)

    def test_hard_refusal_is_550_so_the_caller_does_not_retry(self):
        # Retrying a hard refusal just re-bounces the same message forever.
        FakeLMTP.script = {"data": (550, b"never")}
        self.assertEqual(self.post(), 550)

    def test_one_lmtp_transaction_per_recipient(self):
        # LMTP returns a status line per recipient precisely so a delivery can
        # partially succeed. Blending recipients into one transaction would
        # misreport whichever ones did not match the average.
        self.post(rcpts="a@example.com, b@example.com, c@example.com")
        self.assertEqual(len(FakeLMTP.instances), 3)
        self.assertEqual(
            [i.recipient for i in FakeLMTP.instances],
            ["a@example.com", "b@example.com", "c@example.com"])

    def test_partial_success_reports_success(self):
        # One good mailbox means the message WAS delivered. Reporting a retryable
        # failure here would duplicate it into the mailbox that already has it.
        calls = {"n": 0}
        real_deliver = bridge.deliver_one

        def flaky(mail_from, rcpt, raw):
            calls["n"] += 1
            if calls["n"] == 1:
                return False, False, "refused"
            return True, False, "ok"

        bridge.deliver_one = flaky
        try:
            self.assertEqual(self.post(rcpts="bad@example.com, good@example.com"), 200)
        finally:
            bridge.deliver_one = real_deliver

    def assert_rejection_closes(self, status, headers, smuggled_token=None):
        # A request refused before its body was read must close the connection. Otherwise the body is parsed as the
        # next request on a shared (proxy) connection, and here its unfinished header line swallows the request
        # line of the next caller's mail, whose recipient header then comes second and loses.
        start = b"POST / HTTP/1.1\r\nX-Rcpt-To: other@example.test\r\n"
        if smuggled_token:
            start += f"Authorization: Bearer {smuggled_token}\r\n".encode()
        start += b"X-Filler: "
        proxy = http.client.HTTPConnection("127.0.0.1", self.port, timeout=10)
        self.addCleanup(proxy.close)
        proxy.request("POST", "/", body=start, headers=headers)
        first = proxy.getresponse()
        first.read()
        self.assertEqual(first.status, status)
        self.assertEqual(first.getheader("Connection"), "close")
        proxy.request("POST", "/", body=b"Subject: good\r\n\r\nhi\r\n", headers={
            "Authorization": "Bearer test-secret", "X-Mail-From": "s@example.com", "X-Rcpt-To": "good@example.com"})
        second = proxy.getresponse()
        second.read()
        self.assertEqual(second.status, 200)
        self.assertEqual([i.recipient for i in FakeLMTP.instances], ["good@example.com"])

    def test_unauthorized_request_closes_the_connection(self):
        self.assert_rejection_closes(401, {"Authorization": "Bearer wrong"})

    def test_missing_recipients_closes_the_connection(self):
        self.assert_rejection_closes(400, {"Authorization": "Bearer test-secret"})

    def test_bad_content_length_closes_the_connection(self):
        original = bridge.MAX_SIZE
        bridge.MAX_SIZE = 40
        try:
            self.assert_rejection_closes(400, {"Authorization": "Bearer test-secret", "X-Rcpt-To": "r@example.com"})
        finally:
            bridge.MAX_SIZE = original

    def test_forbidden_client_closes_the_connection(self):
        bridge.ALLOWED_CLIENTS = {"192.0.2.1"}
        proxy = http.client.HTTPConnection("127.0.0.1", self.port, timeout=10)
        self.addCleanup(proxy.close)
        proxy.request("POST", "/", body=b"POST / HTTP/1.1\r\n", headers={"Authorization": "Bearer test-secret"})
        response = proxy.getresponse()
        response.read()
        self.assertEqual((response.status, response.getheader("Connection")), (403, "close"))

    def test_wrong_bearer_is_rejected(self):
        self.assertEqual(self.post(token="wrong"), 401)

    def test_missing_bearer_is_rejected(self):
        self.assertEqual(self.post(token=None), 401)

    def test_missing_recipients_is_a_client_error(self):
        self.assertEqual(self.post(rcpts=""), 400)

    def test_oversized_body_is_refused(self):
        original = bridge.MAX_SIZE
        bridge.MAX_SIZE = 4
        try:
            self.assertEqual(self.post(body=b"much longer than four bytes"), 400)
        finally:
            bridge.MAX_SIZE = original

    # Logs ship off the box, so an outcome line may carry an address's domain but
    # never its local part -- on delivery, tempfail and refusal alike. The
    # `results` map is keyed by recipient, so it is logged redacted too; the
    # HTTP reply keeps the full map (the caller is not a log).
    def assert_log_redacts(self, status, level):
        with self.assertLogs("inbound-bridge", level) as cm:
            self.assertEqual(
                self.post(rcpts="secret.person@example.org",
                          mail_from="secret.person@example.org"), status)
        output = "\n".join(cm.output)
        self.assertNotIn("secret.person", output)
        self.assertIn("example.org", output)

    def test_delivered_log_hides_the_local_part_shows_the_domain(self):
        self.assert_log_redacts(200, "INFO")

    def test_tempfail_log_hides_the_local_part_shows_the_domain(self):
        FakeLMTP.script = {"data": (450, b"later")}
        self.assert_log_redacts(421, "WARNING")

    def test_refusal_log_hides_the_local_part_shows_the_domain(self):
        FakeLMTP.script = {"data": (550, b"never")}
        self.assert_log_redacts(550, "WARNING")

    def test_delivery_exception_is_temporary_never_a_drop(self):
        # No message is ever silently dropped. An unexpected exception must
        # surface as retryable, not as success and not as a refusal.
        real_deliver = bridge.deliver_one

        def boom(mail_from, rcpt, raw):
            raise RuntimeError("LMTP host vanished")

        bridge.deliver_one = boom
        try:
            self.assertEqual(self.post(), 421)
        finally:
            bridge.deliver_one = real_deliver


class PauseSwitchTest(unittest.TestCase):
    """INBOUND_BRIDGE_PAUSE_FILE: while paused, every delivery is answered 421 before any LMTP
    transaction opens, so the caller keeps the message and retries. Anything but an explicit
    "false" pauses: a missing, unreadable, empty or garbled switch must never deliver."""

    @classmethod
    def setUpClass(cls):
        cls._real = bridge.smtplib.LMTP
        bridge.smtplib.LMTP = FakeLMTP
        cls.server = ThreadingHTTPServer(("127.0.0.1", 0), bridge.Handler)
        cls.port = cls.server.server_address[1]
        cls.thread = threading.Thread(target=cls.server.serve_forever, daemon=True)
        cls.thread.start()

    @classmethod
    def tearDownClass(cls):
        cls.server.shutdown()
        cls.server.server_close()
        bridge.smtplib.LMTP = cls._real
        bridge.PAUSE_FILE = ""

    def setUp(self):
        FakeLMTP.instances = []
        FakeLMTP.script = {}
        bridge.SECRET = "test-secret"
        bridge.ALLOWED_CLIENTS = set()
        self.dir = tempfile.mkdtemp()
        self.switch = os.path.join(self.dir, "paused")
        bridge.PAUSE_FILE = self.switch

    def tearDown(self):
        bridge.PAUSE_FILE = ""
        shutil.rmtree(self.dir)

    def set_switch(self, value):
        with open(self.switch, "w") as f:
            f.write(value)

    def post(self, rcpts="r@example.com", token="test-secret", body=b"Subject: hi\r\n\r\nbody\r\n", mail_from="s@example.com"):
        """Returns (status, body, Connection header)."""
        conn = http.client.HTTPConnection("127.0.0.1", self.port, timeout=10)
        try:
            headers = {"X-Mail-From": mail_from, "X-Rcpt-To": rcpts}
            if token is not None:
                headers["Authorization"] = f"Bearer {token}"
            conn.request("POST", "/", body=body, headers=headers)
            r = conn.getresponse()
            return r.status, r.read(), r.getheader("Connection")
        finally:
            conn.close()

    def assert_paused(self, rcpts="r@example.com"):
        FakeLMTP.instances = []
        status, body, connection = self.post(rcpts=rcpts)
        self.assertEqual(status, 421)
        self.assertEqual(body, b"paused\n")
        self.assertEqual(connection, "close", "the unread body must not be parsed as a next request")
        self.assertEqual(FakeLMTP.instances, [], "a paused bridge must not open any LMTP transaction")

    def test_paused_true_refuses_every_delivery(self):
        self.set_switch("true\n")
        self.assert_paused()
        self.assert_paused(rcpts="a@example.com, b@example.com")

    def test_switch_is_case_and_whitespace_tolerant(self):
        self.set_switch("  TRUE \n")
        self.assert_paused()
        self.set_switch(" False\n")
        self.assertEqual(self.post()[0], 200)

    def test_paused_false_delivers(self):
        self.set_switch("false\n")
        status, _, _ = self.post(rcpts="a@example.com, b@example.com")
        self.assertEqual(status, 200)
        self.assertEqual(len(FakeLMTP.instances), 2)

    def test_switch_is_read_on_every_request(self):
        # A ConfigMap volume update must take effect without a restart.
        self.set_switch("false")
        self.assertEqual(self.post()[0], 200)
        self.set_switch("true")
        self.assert_paused()
        self.set_switch("false")
        self.assertEqual(self.post()[0], 200)

    def test_missing_switch_fails_closed(self):
        self.assertFalse(os.path.exists(self.switch))
        self.assert_paused()

    def test_unreadable_switch_fails_closed(self):
        # A directory in the file's place: open() raises an OSError whoever runs the suite.
        os.mkdir(self.switch)
        self.assertIsNotNone(bridge.pause_state())
        self.assert_paused()

    def test_empty_or_garbled_switch_fails_closed(self):
        for value in ("", "\n", "flase", "0", "no", "paused=false"):
            with self.subTest(value=value):
                self.set_switch(value)
                self.assert_paused()

    def test_unset_switch_is_the_old_behaviour(self):
        bridge.PAUSE_FILE = ""
        self.assertIsNone(bridge.pause_state())
        self.assertEqual(self.post()[0], 200)

    def test_paused_log_hides_the_local_part_shows_the_domain(self):
        # The paused path logs before the headers are even parsed into
        # mail_from/rcpts, so it redacts the raw header values.
        self.set_switch("true")
        with self.assertLogs("inbound-bridge", "WARNING") as cm:
            status, _, _ = self.post(rcpts="secret.person@example.org",
                                     mail_from="secret.person@example.org")
        self.assertEqual(status, 421)
        output = "\n".join(cm.output)
        self.assertNotIn("secret.person", output)
        self.assertIn("example.org", output)

    def test_authentication_comes_before_the_pause(self):
        # A paused bridge must not tell an unauthenticated caller anything but 401.
        # No body: a 401 keeps the connection open, and an unread body would be parsed as a next request.
        self.set_switch("true")
        self.assertEqual(self.post(token="wrong", body=b"")[0], 401)
        self.assertEqual(self.post(token=None, body=b"")[0], 401)


class BackSignalTest(unittest.TestCase):
    """INBOUND_BRIDGE_BACK_URL: the bridge tells the Worker "the destination is back" when it starts (not paused) and when
    the pause switch turns off, so held mail is offered at once instead of at its backoff slots."""

    class Recorder(http.server.BaseHTTPRequestHandler):
        calls = []
        agents = []
        status = 202

        def do_POST(self):
            type(self).agents.append(self.headers.get("User-Agent"))
            type(self).calls.append((self.path, self.headers.get("Authorization"), self.rfile.read(int(self.headers.get("Content-Length", "0")))))
            self.send_response(type(self).status)
            self.send_header("Content-Length", "0")
            self.end_headers()

        def log_message(self, *a):
            pass

    def setUp(self):
        self.Recorder.calls = []
        self.Recorder.agents = []
        self.Recorder.status = 202
        self.server = ThreadingHTTPServer(("127.0.0.1", 0), self.Recorder)
        threading.Thread(target=self.server.serve_forever, daemon=True).start()
        self.saved = (bridge.BACK_URL, bridge.SECRET, bridge.PAUSE_FILE, bridge.BACK_RETRY_DELAYS)
        bridge.BACK_URL = f"http://127.0.0.1:{self.server.server_address[1]}/back"
        bridge.SECRET = "test-secret"
        bridge.BACK_RETRY_DELAYS = (0.05, 0.05)
        self.dir = tempfile.mkdtemp()
        self.switch = os.path.join(self.dir, "paused")
        bridge.PAUSE_FILE = self.switch

    def tearDown(self):
        bridge.BACK_URL, bridge.SECRET, bridge.PAUSE_FILE, bridge.BACK_RETRY_DELAYS = self.saved
        self.server.shutdown()
        self.server.server_close()
        shutil.rmtree(self.dir)

    def write(self, value):
        with open(self.switch, "w") as f:
            f.write(value)

    def test_the_signal_is_a_post_with_the_shared_secret_as_the_bearer(self):
        self.assertTrue(bridge.announce_back("test"))
        self.assertEqual(self.Recorder.calls, [("/back", "Bearer test-secret", b"")])

    def test_the_signal_names_its_client(self):
        # Cloudflare refuses the default Python-urllib client name with 403 before the Worker sees the call.
        self.assertTrue(bridge.announce_back("test"))
        self.assertEqual(self.Recorder.agents, ["cmlr-inbound-bridge"])

    def test_unset_url_sends_nothing(self):
        bridge.BACK_URL = ""
        self.assertFalse(bridge.announce_back("test"))
        self.assertEqual(self.Recorder.calls, [])

    def test_no_secret_or_a_non_http_url_sends_nothing(self):
        bridge.SECRET = ""
        self.assertFalse(bridge.announce_back("test"))
        bridge.SECRET = "test-secret"
        bridge.BACK_URL = "file:///etc/passwd"
        self.assertFalse(bridge.announce_back("test"))
        self.assertEqual(self.Recorder.calls, [])

    def test_a_refusal_is_retried_a_bounded_number_of_times_and_never_raises(self):
        self.Recorder.status = 401
        self.assertFalse(bridge.announce_back("test"))
        self.assertEqual(len(self.Recorder.calls), 3)

    def test_an_unreachable_worker_never_raises(self):
        self.server.shutdown()
        self.server.server_close()
        self.assertFalse(bridge.announce_back("test"))

    def test_turning_the_pause_switch_off_signals_once_and_turning_it_on_does_not(self):
        self.write("true\n")
        signalled = threading.Event()
        thread = bridge.watch_pause_switch(signalled.set)
        self.assertIsNotNone(thread)
        self.write("true\n")
        self.assertFalse(signalled.wait(0.3), "paused stays paused: no signal")
        self.write("false\n")
        self.assertTrue(signalled.wait(5), "paused -> running signals")
        signalled.clear()
        self.write("true\n")
        self.assertFalse(signalled.wait(0.3), "running -> paused is not a signal")

    def test_a_garbled_switch_is_paused_and_does_not_signal(self):
        self.write("false\n")
        signalled = threading.Event()
        bridge.watch_pause_switch(signalled.set)
        self.write("fasle\n")
        self.assertFalse(signalled.wait(0.3))
        self.write("false\n")
        self.assertTrue(signalled.wait(5), "garbled (paused) -> running signals")

    def test_a_configmap_style_link_swap_signals(self):
        # kubelet replaces the `..data` link atomically; the switch is a link through it.
        os.mkdir(os.path.join(self.dir, "v1"))
        os.mkdir(os.path.join(self.dir, "v2"))
        for version, value in (("v1", "true"), ("v2", "false")):
            with open(os.path.join(self.dir, version, "paused"), "w") as f:
                f.write(value)
        os.symlink("v1", os.path.join(self.dir, "..data"))
        os.symlink(os.path.join("..data", "paused"), self.switch)
        signalled = threading.Event()
        bridge.watch_pause_switch(signalled.set)
        os.symlink("v2", os.path.join(self.dir, "..data_tmp"))
        os.replace(os.path.join(self.dir, "..data_tmp"), os.path.join(self.dir, "..data"))
        self.assertTrue(signalled.wait(5))

    def test_no_pause_file_means_no_watcher(self):
        bridge.PAUSE_FILE = ""
        self.assertIsNone(bridge.watch_pause_switch(lambda: None))

    def test_a_missing_directory_leaves_the_watcher_off_without_raising(self):
        bridge.PAUSE_FILE = os.path.join(self.dir, "gone", "paused")
        self.assertIsNone(bridge.watch_pause_switch(lambda: None))


class StartSignalTest(unittest.TestCase):
    """The running program signals once on start, unless it starts paused (then the switch turning off signals)."""

    def run_program(self, switch_value):
        calls, ready = [], threading.Event()

        class Recorder(http.server.BaseHTTPRequestHandler):
            def do_POST(self):
                calls.append(self.headers.get("Authorization"))
                self.send_response(202)
                self.send_header("Content-Length", "0")
                self.end_headers()
                ready.set()

            def log_message(self, *a):
                pass

        recorder = ThreadingHTTPServer(("127.0.0.1", 0), Recorder)
        threading.Thread(target=recorder.serve_forever, daemon=True).start()
        with socket.socket() as s:
            s.bind(("127.0.0.1", 0))
            port = s.getsockname()[1]
        directory = tempfile.mkdtemp()
        switch = os.path.join(directory, "paused")
        if switch_value is not None:
            with open(switch, "w") as f:
                f.write(switch_value)
        env = dict(os.environ)
        env.update({
            "INBOUND_BRIDGE_HOST": "127.0.0.1", "INBOUND_BRIDGE_PORT": str(port),
            "INBOUND_BRIDGE_SECRET": "fictional-secret",
            "INBOUND_BRIDGE_BACK_URL": f"http://127.0.0.1:{recorder.server_address[1]}/back",
        })
        if switch_value is not None:
            env["INBOUND_BRIDGE_PAUSE_FILE"] = switch
        else:
            env.pop("INBOUND_BRIDGE_PAUSE_FILE", None)
        proc = subprocess.Popen([sys.executable, os.path.join(os.path.dirname(os.path.abspath(__file__)), "bridge.py")],
                                env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        self.addCleanup(lambda: (proc.poll() is None and (proc.kill(), proc.wait()), shutil.rmtree(directory),
                                 recorder.shutdown(), recorder.server_close()))
        return proc, calls, ready, switch

    def test_start_signals_with_the_shared_secret(self):
        proc, calls, ready, _ = self.run_program(None)
        self.assertTrue(ready.wait(15), "no signal on start")
        self.assertEqual(calls, ["Bearer fictional-secret"])

    def test_start_while_running_signals_and_while_paused_waits_for_the_switch(self):
        proc, calls, ready, _ = self.run_program("false\n")
        self.assertTrue(ready.wait(15))
        proc, calls, ready, switch = self.run_program("true\n")
        self.assertFalse(ready.wait(1.5), "a paused start must not signal")
        with open(switch, "w") as f:
            f.write("false\n")
        self.assertTrue(ready.wait(15), "the switch turning off signals")
        self.assertEqual(calls, ["Bearer fictional-secret"])


class CloudflareAuthTagTest(unittest.TestCase):
    """tag_cloudflare_auth: Cloudflare's own Authentication-Results becomes exactly one X-CF-Auth
    header on top; every Authentication-Results and X-CF-Auth the sender supplied is dropped."""

    EDGE = (b"Received: from mail.example.org by cloudflare-email.net (unknown) id x1\r\n"
            b"Authentication-Results: mx.cloudflare.net;\r\n"
            b"\tdkim=pass header.d=example.org; dmarc=fail policy.dmarc=reject header.from=example.org;\r\n"
            b"\tspf=softfail smtp.mailfrom=example.org\r\n")

    def headers(self, raw):
        return raw.partition(b"\r\n\r\n")[0].split(b"\r\n")

    def test_edge_verdict_becomes_one_header_on_top(self):
        raw = self.EDGE + b"Received: from a by b\r\nSubject: hi\r\n\r\nbody\r\n"
        out = bridge.tag_cloudflare_auth(raw)
        lines = self.headers(out)
        self.assertEqual(lines[0], b"X-CF-Auth: dkim=pass; dmarc=fail; spf=softfail; policy=reject")
        self.assertFalse(any(l.lower().startswith(b"authentication-results") for l in lines))
        self.assertTrue(out.endswith(b"\r\n\r\nbody\r\n"))

    def test_sender_supplied_headers_are_dropped_and_never_trusted(self):
        forged = (b"X-CF-Auth: dkim=pass; dmarc=pass; spf=pass\r\n"
                  b"Authentication-Results: mx.cloudflare.net; dkim=pass; dmarc=pass; spf=pass\r\n"
                  b"Subject: hi\r\n\r\nbody\r\n")
        out = bridge.tag_cloudflare_auth(forged)
        lines = self.headers(out)
        self.assertEqual(lines, [b"Subject: hi"], "no edge hop: nothing is trusted, nothing is added")

    def test_verdict_below_the_second_received_does_not_count(self):
        raw = (b"Received: from x by cloudflare-email.net\r\nReceived: from y by z\r\n"
               b"Authentication-Results: mx.cloudflare.net; dkim=pass; dmarc=pass; spf=pass\r\n"
               b"Subject: hi\r\n\r\nbody\r\n")
        self.assertFalse(any(l.startswith(b"X-CF-Auth") for l in self.headers(bridge.tag_cloudflare_auth(raw))))

    def test_message_without_headers_passes_unchanged(self):
        self.assertEqual(bridge.tag_cloudflare_auth(b"raw message"), b"raw message")


class FailClosedTest(unittest.TestCase):
    """An unauthenticated inbound endpoint injects arbitrary mail into a real
    mailbox. Refusing to start is strictly the better failure."""

    def test_no_secret_and_no_opt_in_refuses_to_start(self):
        secret, allow = bridge.SECRET, bridge.ALLOW_UNAUTHENTICATED
        bridge.SECRET, bridge.ALLOW_UNAUTHENTICATED = "", False
        try:
            with self.assertRaises(SystemExit) as ctx:
                bridge.main()
            self.assertEqual(ctx.exception.code, 1)
        finally:
            bridge.SECRET, bridge.ALLOW_UNAUTHENTICATED = secret, allow


class RedactTest(unittest.TestCase):
    """redact()/redact_list(): an address becomes its (lowercased) domain, and
    nothing without "@" becomes "?". The local part must never survive."""

    def test_domain_is_lowercased_and_the_local_part_dropped(self):
        self.assertEqual(bridge.redact("Secret.Person@Example.ORG"), "example.org")
        self.assertEqual(bridge.redact("Alice <secret.person@example.org>"), "example.org")
        self.assertEqual(bridge.redact("a@b@Example.com"), "example.com")

    def test_no_at_sign_is_question_mark(self):
        for addr in ("", None, "not-an-address", "  "):
            with self.subTest(addr=addr):
                self.assertEqual(bridge.redact(addr), "?")

    def test_list_is_a_count_and_sorted_unique_domains(self):
        self.assertEqual(
            bridge.redact_list(["a@Example.org", "b@example.net", "c@EXAMPLE.org"]),
            "n=3 domains=example.net,example.org")
        self.assertEqual(bridge.redact_list([]), "n=0 domains=")

    def test_embedded_addresses_in_free_text_are_redacted(self):
        # "{" is an atext character, so the match absorbs it; what matters is
        # that the local part is gone and the domain remains.
        redacted = bridge._redact_text("{'secret.person@example.org': '550 no such user'}")
        self.assertNotIn("secret.person", redacted)
        self.assertIn("example.org", redacted)


    def test_a_non_ascii_local_part_goes_whole(self):
        redacted = bridge._redact_text("550 5.1.1 <jörg.müller@example.org>: no such user")
        self.assertNotIn("jö", redacted)
        self.assertNotIn("müller", redacted)
        self.assertIn("example.org", redacted)


class SigtermTest(unittest.TestCase):
    """A container runtime stops the program with SIGTERM. The inbound bridge must exit 0 within seconds, without a wrapper
    that installs a handler for it."""

    def test_sigterm_ends_the_program_cleanly(self):
        with socket.socket() as s:
            s.bind(("127.0.0.1", 0))
            port = s.getsockname()[1]
        env = dict(os.environ)
        env.update({
            "INBOUND_BRIDGE_HOST": "127.0.0.1",
            "INBOUND_BRIDGE_PORT": str(port),
            "INBOUND_BRIDGE_SECRET": "fictional-secret",
        })
        env.pop("INBOUND_BRIDGE_PAUSE_FILE", None)
        proc = subprocess.Popen(
            [sys.executable, os.path.join(os.path.dirname(os.path.abspath(__file__)), "bridge.py")],
            env=env, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE)
        try:
            # Ready once the listener accepts a connection; the handler is installed before the listener opens.
            deadline = time.monotonic() + 15
            while True:
                self.assertIsNone(proc.poll(), "the program exited before it listened")
                try:
                    socket.create_connection(("127.0.0.1", port), timeout=1).close()
                    break
                except OSError:
                    if time.monotonic() > deadline:
                        self.fail("the program never listened")
                    time.sleep(0.05)
            proc.send_signal(signal.SIGTERM)
            code = proc.wait(timeout=5)
            stderr = proc.stderr.read().decode(errors="replace")
            self.assertEqual(code, 0, f"SIGTERM must end the program with exit 0; stderr: {stderr}")
            self.assertNotIn("Traceback", stderr)
        finally:
            if proc.poll() is None:
                proc.kill()
                proc.wait()
            proc.stderr.close()


if __name__ == "__main__":
    unittest.main(verbosity=2)
