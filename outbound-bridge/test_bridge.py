#!/usr/bin/env python3
"""Behavioural tests for the SMTP -> HTTP-API outbound bridge.

This listener has no authentication of its own, and it holds the only
credentials that can spend a paid provider account's sending quota. Its access
control is therefore the whole security model, and its default must fail closed
— the module's own comments record a previous version that defaulted the bind
address to 0.0.0.0, turning a forgotten environment variable into an open relay.
Those defaults are pinned here so that regression cannot recur quietly.

The other properties tested are the ones the docstring calls out as structural
rather than enforced: at most one relay per message, and never a silent drop.

Stdlib unittest, no pytest.
"""
import asyncio
import base64
import http.server
import inspect
import ipaddress
import os
import re
import select
import signal
import socket
import subprocess
import sys
import tempfile
import threading
import time
import unittest

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))

import bridge  # noqa: E402


class AccessControlTest(unittest.TestCase):
    """An unset allow-list means loopback, never everyone."""

    def test_empty_allow_list_means_loopback_only(self):
        nets = bridge._parse_allowed_clients("")
        self.assertEqual(
            set(nets),
            {ipaddress.ip_network("127.0.0.1/32"), ipaddress.ip_network("::1/128")},
            "an unset allow-list must be loopback, not a wildcard")

    def test_whitespace_only_allow_list_also_means_loopback(self):
        self.assertEqual(bridge._parse_allowed_clients("   "),
                         bridge._parse_allowed_clients(""))

    def test_bare_address_becomes_a_host_route(self):
        nets = bridge._parse_allowed_clients("192.0.2.5")
        self.assertEqual(nets, [ipaddress.ip_network("192.0.2.5/32")])

    def test_cidr_and_mixed_families_parse(self):
        nets = bridge._parse_allowed_clients("10.0.0.0/24, 192.0.2.5, 2001:db8::/32")
        self.assertEqual(nets, [
            ipaddress.ip_network("10.0.0.0/24"),
            ipaddress.ip_network("192.0.2.5/32"),
            ipaddress.ip_network("2001:db8::/32"),
        ])

    def test_default_nets_admit_loopback_and_refuse_the_internet(self):
        original = bridge.ALLOWED_CLIENT_NETS
        bridge.ALLOWED_CLIENT_NETS = bridge._parse_allowed_clients("")
        try:
            self.assertTrue(bridge._client_allowed("127.0.0.1"))
            self.assertTrue(bridge._client_allowed("::1"))
            # The open-relay case. If this ever passes, anyone who can reach the
            # socket can spend the account's sending quota.
            self.assertFalse(bridge._client_allowed("203.0.113.5"))
            self.assertFalse(bridge._client_allowed("10.0.0.1"))
        finally:
            bridge.ALLOWED_CLIENT_NETS = original

    def test_unparseable_or_absent_address_is_refused(self):
        for addr in (None, "", "not-an-ip", "127.0.0.1extra"):
            with self.subTest(addr=addr):
                self.assertFalse(bridge._client_allowed(addr))


class SafeDefaultsTest(unittest.TestCase):
    """The defaults that turn a forgotten variable into a safe config."""

    def test_listen_host_defaults_to_loopback(self):
        # Guards the recorded incident: this once defaulted to 0.0.0.0.
        self.assertEqual(
            os.environ.get("BRIDGE_HOST", "127.0.0.1"), "127.0.0.1")
        self.assertIn(bridge.LISTEN_HOST, ("127.0.0.1", "::1"),
                      "the bind address must default to loopback")


class ChainTest(unittest.TestCase):
    """Failover order, and the refusal to narrow it silently."""

    def setUp(self):
        self._registry = dict(bridge.RELAY_REGISTRY)
        self._chain_env = os.environ.get("BRIDGE_RELAY_CHAIN")

    def tearDown(self):
        bridge.RELAY_REGISTRY.clear()
        bridge.RELAY_REGISTRY.update(self._registry)
        if self._chain_env is None:
            os.environ.pop("BRIDGE_RELAY_CHAIN", None)
        else:
            os.environ["BRIDGE_RELAY_CHAIN"] = self._chain_env

    def test_unknown_relay_name_is_a_hard_failure(self):
        # A typo must never quietly shrink the failover chain — losing a relay
        # silently is discovered only when the others are already down.
        os.environ["BRIDGE_RELAY_CHAIN"] = "brevo,typoed-provider"
        with self.assertRaises(SystemExit):
            bridge.build_chain()

    def test_chain_includes_only_relays_with_a_key(self):
        for name in bridge.RELAY_REGISTRY:
            bridge.RELAY_REGISTRY[name] = (bridge.RELAY_REGISTRY[name][0], "")
        bridge.RELAY_REGISTRY["resend"] = (bridge.RELAY_REGISTRY["resend"][0], "key")
        os.environ.pop("BRIDGE_RELAY_CHAIN", None)
        self.assertEqual([n for n, _ in bridge.build_chain()], ["resend"])

    def test_explicit_order_is_honoured(self):
        for name in bridge.RELAY_REGISTRY:
            bridge.RELAY_REGISTRY[name] = (bridge.RELAY_REGISTRY[name][0], "key")
        os.environ["BRIDGE_RELAY_CHAIN"] = "resend,brevo"
        self.assertEqual([n for n, _ in bridge.build_chain()], ["resend", "brevo"])


class FakeSession:
    def __init__(self, ip="127.0.0.1"):
        self.peer = (ip, 12345)


class FakeEnvelope:
    def __init__(self, content, mail_from="s@example.com", rcpt_tos=None):
        self.content = content
        self.mail_from = mail_from
        self.rcpt_tos = rcpt_tos or ["r@example.net"]


MESSAGE = (
    b"From: Sender <s@example.com>\r\n"
    b"To: Recipient <r@example.net>\r\n"
    b"Subject: test\r\n"
    b"\r\n"
    b"body\r\n"
)


class DeliveryTest(unittest.TestCase):
    """One relay per message, and no silent drops."""

    def _handler(self, chain):
        h = bridge.BridgeHandler.__new__(bridge.BridgeHandler)
        h.chain = chain
        h.ms_routing_enabled = False
        h.ms_routing_name = None
        h.ms_routing_fn = None
        return h

    def _run(self, handler, session=None, envelope=None):
        return asyncio.run(handler.handle_DATA(
            None,
            session or FakeSession(),
            envelope or FakeEnvelope(MESSAGE)))

    def test_stops_at_the_first_relay_that_accepts(self):
        # This early return IS the "at most one relay per message" guarantee.
        # Nothing else enforces it, so a message must never reach relay two once
        # relay one has accepted it — that would send it twice.
        calls = []

        async def ok(client, m):
            calls.append("first")
            return True, "accepted"

        async def should_not_run(client, m):
            calls.append("second")
            return True, "accepted"

        reply = self._run(self._handler([("first", ok), ("second", should_not_run)]))
        self.assertTrue(reply.startswith("250"), reply)
        self.assertEqual(calls, ["first"], "a delivered message must not be relayed again")

    def test_falls_over_to_the_next_relay_on_failure(self):
        calls = []

        async def fails(client, m):
            calls.append("first")
            return False, "quota exhausted"

        async def succeeds(client, m):
            calls.append("second")
            return True, "accepted"

        reply = self._run(self._handler([("first", fails), ("second", succeeds)]))
        self.assertTrue(reply.startswith("250"), reply)
        self.assertEqual(calls, ["first", "second"])

    def test_a_raising_relay_is_a_failure_not_a_crash(self):
        async def explodes(client, m):
            raise RuntimeError("provider DNS broke")

        async def succeeds(client, m):
            return True, "accepted"

        reply = self._run(self._handler([("boom", explodes), ("ok", succeeds)]))
        self.assertTrue(reply.startswith("250"), reply)

    def test_total_failure_defers_rather_than_bouncing(self):
        # 4xx keeps the message queued on the calling MTA. A 5xx here would
        # bounce mail because every provider happened to be briefly unreachable.
        async def fails(client, m):
            return False, "down"

        reply = self._run(self._handler([("a", fails), ("b", fails)]))
        self.assertTrue(reply.startswith("451"), reply)

    def test_empty_chain_defers_rather_than_dropping(self):
        reply = self._run(self._handler([]))
        self.assertTrue(reply.startswith("451"), reply)

    def test_disallowed_client_is_refused_at_data_too(self):
        # Defence in depth: handle_MAIL already checks, but this must not trust
        # that it fired.
        original = bridge.ALLOWED_CLIENT_NETS
        bridge.ALLOWED_CLIENT_NETS = bridge._parse_allowed_clients("")

        async def ok(client, m):
            raise AssertionError("a disallowed client must never reach a relay")

        try:
            reply = self._run(self._handler([("ok", ok)]),
                              session=FakeSession("203.0.113.5"))
            self.assertTrue(reply.startswith("550"), reply)
        finally:
            bridge.ALLOWED_CLIENT_NETS = original


SECRET_MESSAGE = (
    b"From: Secret Person <secret.person@example.org>\r\n"
    b"To: Recipient <secret.person@example.net>\r\n"
    b"Subject: test\r\n"
    b"\r\n"
    b"body\r\n"
)


def secret_envelope():
    return FakeEnvelope(SECRET_MESSAGE, mail_from="secret.person@example.org",
                        rcpt_tos=["secret.person@example.net"])


class LogRedactionTest(unittest.TestCase):
    """Logs ship off the box, so a delivery/failure line may carry an address's
    domain but never its local part -- delivery, relay failure and the
    all-relays-failed deferral alike (a relay's reply can echo the address)."""

    def _handler(self, chain):
        h = bridge.BridgeHandler.__new__(bridge.BridgeHandler)
        h.chain = chain
        h.ms_routing_enabled = False
        h.ms_routing_name = None
        h.ms_routing_fn = None
        return h

    def _assert_redacted(self, output, *domains):
        self.assertNotIn("secret.person", output)
        for domain in domains:
            self.assertIn(domain, output)

    def test_delivered_log_hides_the_local_part_shows_the_domains(self):
        async def ok(client, m):
            return True, "accepted"

        with self.assertLogs("mail-bridge", "INFO") as cm:
            reply = asyncio.run(self._handler([("first", ok)]).handle_DATA(
                None, FakeSession(), secret_envelope()))
        self.assertTrue(reply.startswith("250"), reply)
        self._assert_redacted("\n".join(cm.output), "example.org", "example.net")

    def test_relay_failure_log_hides_the_local_part_shows_the_domain(self):
        async def refuses(client, m):
            return False, "550 rejected for secret.person@example.org"

        async def ok(client, m):
            return True, "accepted"

        with self.assertLogs("mail-bridge", "WARNING") as cm:
            reply = asyncio.run(self._handler([("first", refuses), ("second", ok)]).handle_DATA(
                None, FakeSession(), secret_envelope()))
        self.assertTrue(reply.startswith("250"), reply)
        # The relay-failure line carries only the domain its own detail named.
        self._assert_redacted("\n".join(cm.output), "example.org")

    def test_all_relays_failed_log_hides_the_local_part_shows_the_domain(self):
        async def refuses(client, m):
            return False, "550 rejected for secret.person@example.org"

        with self.assertLogs("mail-bridge", "WARNING") as cm:
            reply = asyncio.run(self._handler([("first", refuses)]).handle_DATA(
                None, FakeSession(), secret_envelope()))
        self.assertTrue(reply.startswith("451"), reply)
        self._assert_redacted("\n".join(cm.output), "example.org")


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
        self.assertEqual(
            bridge._redact_text("550 rejected for secret.person@example.org"),
            "550 rejected for example.org")

    def test_a_non_ascii_local_part_goes_whole(self):
        redacted = bridge._redact_text("550 5.1.1 <jörg.müller@example.org>: no such user")
        self.assertNotIn("jö", redacted)
        self.assertNotIn("müller", redacted)
        self.assertIn("example.org", redacted)


class ParseTest(unittest.TestCase):
    def test_addresses_are_extracted_with_names(self):
        self.assertEqual(
            bridge._addrs("Alice <a@example.com>, b@example.net"),
            [{"email": "a@example.com", "name": "Alice"},
             {"email": "b@example.net", "name": ""}])

    def test_empty_header_yields_no_addresses(self):
        self.assertEqual(bridge._addrs(""), [])
        self.assertEqual(bridge._addrs(None), [])

    def test_message_parses_into_sender_and_recipients(self):
        m = bridge.parse_message(MESSAGE, FakeEnvelope(MESSAGE))
        self.assertEqual(m["from_email"], "s@example.com")
        self.assertEqual(m["rcpts"], ["r@example.net"])
        self.assertEqual(m["subject"], "test")

    def test_envelope_recipients_win_over_header_recipients(self):
        # The envelope is authoritative, and it must stay that way. A Bcc
        # recipient exists only in the envelope, so deriving recipients from the
        # To: header would silently fail to deliver to them — and a header
        # recipient absent from the envelope must not receive a copy either.
        envelope = FakeEnvelope(MESSAGE, rcpt_tos=["bcc@example.org"])
        m = bridge.parse_message(MESSAGE, envelope)
        self.assertEqual(m["rcpts"], ["bcc@example.org"])
        self.assertNotIn("r@example.net", m["rcpts"])

    def test_duplicate_envelope_recipients_are_collapsed(self):
        # One relay call per message, so a duplicated recipient would otherwise
        # become a duplicate delivery.
        envelope = FakeEnvelope(MESSAGE, rcpt_tos=["a@example.net", "a@example.net", "b@example.net"])
        m = bridge.parse_message(MESSAGE, envelope)
        self.assertEqual(m["rcpts"], ["a@example.net", "b@example.net"])


class FakeResponse:
    status_code = 200
    text = "{}"

    def __init__(self, payload):
        self._payload = payload

    def json(self):
        return self._payload


# What each provider answers on success, as far as the senders check it.
_OK_PAYLOADS = {
    "api.smtp2go.com": {"data": {"succeeded": 1}},
    "api.postmarkapp.com": {"ErrorCode": 0},
}


class RecordingClient:
    """Stands in for httpx.AsyncClient: records each POST, answers success."""

    def __init__(self):
        self.posts = []

    async def post(self, url, headers=None, json=None, extensions=None):
        self.posts.append({"url": url, "json": json})
        for host, payload in _OK_PAYLOADS.items():
            if host in url:
                return FakeResponse(payload)
        return FakeResponse({})


class RelayBodyTest(unittest.TestCase):
    """Run one relay sender against a parsed message; return its JSON body."""

    def setUp(self):
        # Dual-stack: no NAT64 lookups, the senders post to the real names.
        self._nat64 = bridge.NAT64_RESOLVERS
        bridge.NAT64_RESOLVERS = []

    def tearDown(self):
        bridge.NAT64_RESOLVERS = self._nat64

    def body(self, sender, raw, rcpts=None):
        m = bridge.parse_message(raw, FakeEnvelope(raw, rcpt_tos=rcpts))
        client = RecordingClient()
        ok, detail = asyncio.run(sender(client, m))
        self.assertTrue(ok, detail)
        self.assertEqual(len(client.posts), 1)
        return client.posts[0]["json"]


REPLY = (
    b"From: Alice <alice@example.org>\r\n"
    b"To: Bob <bob@example.net>\r\n"
    b"Subject: Re: planning\r\n"
    b"Message-ID: <reply-2@example.org>\r\n"
    b"In-Reply-To: <msg-1@example.net>\r\n"
    b"References: <msg-0@example.net>\r\n"
    b" <msg-1@example.net>\r\n"
    b"\r\n"
    b"Sounds good.\r\n"
)

REFS = "<msg-0@example.net> <msg-1@example.net>"


class ThreadingTest(RelayBodyTest):
    """A reply must stay in its conversation at the recipient."""

    def test_parse_keeps_the_threading_headers(self):
        m = bridge.parse_message(REPLY, FakeEnvelope(REPLY))
        self.assertEqual(m["message_id"], "<reply-2@example.org>")
        self.assertEqual(m["in_reply_to"], "<msg-1@example.net>")
        # Folded References unfold into the ordered id list.
        self.assertEqual(m["references"], ["<msg-0@example.net>", "<msg-1@example.net>"])

    def test_a_new_message_has_no_threading(self):
        m = bridge.parse_message(MESSAGE, FakeEnvelope(MESSAGE))
        self.assertEqual((m["in_reply_to"], m["references"]), ("", []))
        for name, sender in bridge.RELAY_REGISTRY.items():
            with self.subTest(relay=name):
                body = self.body(sender[0], MESSAGE)
                text = repr(body)
                self.assertNotIn("In-Reply-To", text)
                self.assertNotIn("in_reply_to", text)
                self.assertNotIn("References", text)

    def test_resend_passes_headers(self):
        body = self.body(bridge.send_resend, REPLY)
        self.assertEqual(body["headers"], {"In-Reply-To": "<msg-1@example.net>", "References": REFS})

    def test_mailersend_uses_its_dedicated_fields(self):
        body = self.body(bridge.send_mailersend, REPLY)
        self.assertEqual(body["in_reply_to"], "<msg-1@example.net>")
        self.assertEqual(body["references"], ["<msg-0@example.net>", "<msg-1@example.net>"])
        self.assertNotIn("headers", body)  # custom headers are a paid-plan feature there

    def test_mailersend_leaves_out_ids_outside_its_character_set(self):
        raw = REPLY.replace(b"<msg-0@example.net>", b"<a/b@example.net>")
        body = self.body(bridge.send_mailersend, raw)
        self.assertEqual(body["references"], ["<msg-1@example.net>"])

    def test_smtp2go_passes_custom_headers_next_to_reply_to(self):
        raw = REPLY.replace(b"Subject:", b"Reply-To: team@example.org\r\nSubject:")
        body = self.body(bridge.send_smtp2go, raw)
        self.assertEqual(body["custom_headers"], [
            {"header": "Reply-To", "value": "team@example.org"},
            {"header": "In-Reply-To", "value": "<msg-1@example.net>"},
            {"header": "References", "value": REFS},
        ])

    def test_smtp2go_asks_for_a_definite_answer(self):
        self.assertIs(self.body(bridge.send_smtp2go, MESSAGE)["fastaccept"], False)

        class Undecided(RecordingClient):
            async def post(self, url, headers=None, json=None, extensions=None):
                return FakeResponse({"data": {"email_id": "x"}})

        m = bridge.parse_message(MESSAGE, FakeEnvelope(MESSAGE))
        ok, detail = asyncio.run(bridge.send_smtp2go(Undecided(), m))
        self.assertFalse(ok, detail)

    def test_postmark_passes_headers_and_keeps_our_message_id(self):
        body = self.body(bridge.send_postmark, REPLY)
        self.assertEqual(body["Headers"], [
            {"Name": "Message-ID", "Value": "<reply-2@example.org>"},
            {"Name": "In-Reply-To", "Value": "<msg-1@example.net>"},
            {"Name": "References", "Value": REFS},
        ])

    def test_brevo_sends_no_standard_headers(self):
        # Brevo documents that standard headers are not supported.
        body = self.body(bridge.send_brevo, REPLY)
        self.assertNotIn("headers", body)


def addressed(*headers):
    return b"".join([b"From: Alice <alice@example.org>\r\n", *(h + b"\r\n" for h in headers), b"Subject: hi\r\n\r\nhi\r\n"])


class VisibilityTest(RelayBodyTest):
    """A recipient the message does not show in To or Cc must not be shown by the provider either."""

    def shown(self, raw, rcpts):
        m = bridge.parse_message(raw, FakeEnvelope(raw, rcpt_tos=rcpts))
        self.assertEqual(m["rcpts"], rcpts)  # the choice of the provider still sees the envelope
        return m["to"], m["cc"], m["bcc"]

    def test_two_hidden_at_one_domain(self):
        raw = addressed(b"To: someone@example.com")
        self.assertEqual(self.shown(raw, ["one@example.net", "two@example.net"]),
                         (["alice@example.org"], [], ["one@example.net", "two@example.net"]))

    def test_mixed_and_without_regard_to_case(self):
        raw = addressed(b"To: Bob <Bob@Example.net>", b"Cc: carol@example.net")
        self.assertEqual(self.shown(raw, ["bob@example.net", "CAROL@example.net", "eve@example.net"]),
                         (["bob@example.net"], ["CAROL@example.net"], ["eve@example.net"]))

    def test_only_cc_in_this_envelope_is_the_to(self):
        raw = addressed(b"To: bob@example.com", b"Cc: carol@example.net")
        self.assertEqual(self.shown(raw, ["carol@example.net", "eve@example.net"]),
                         (["carol@example.net"], [], ["eve@example.net"]))

    def test_only_one_hidden_is_the_to(self):
        raw = addressed(b"To: someone@example.com")
        self.assertEqual(self.shown(raw, ["eve@example.net"]), (["eve@example.net"], [], []))

    def test_a_forward_has_its_recipient_in_no_header(self):
        raw = addressed(b"To: alias@example.com", b"Cc: other@example.com")
        self.assertEqual(self.shown(raw, ["home@example.net"]), (["home@example.net"], [], []))

    def test_the_sender_among_the_hidden_is_named_once(self):
        self.assertEqual(self.shown(addressed(), ["Alice@example.org", "eve@example.net"]),
                         (["alice@example.org"], [], ["eve@example.net"]))

    def test_a_display_name_containing_an_address_shows_nobody(self):
        raw = addressed(b'To: "eve@example.net" <bob@example.net>')
        self.assertEqual(self.shown(raw, ["bob@example.net", "eve@example.net"]),
                         (["bob@example.net"], [], ["eve@example.net"]))

    def test_a_folded_header(self):
        raw = addressed(b"To: Bob <bob@example.net>,\r\n Carol\r\n <carol@example.net>")
        self.assertEqual(self.shown(raw, ["bob@example.net", "carol@example.net"]),
                         (["bob@example.net", "carol@example.net"], [], []))

    def test_several_to_headers(self):
        raw = addressed(b"To: bob@example.net", b"To: carol@example.net")
        self.assertEqual(self.shown(raw, ["bob@example.net", "carol@example.net", "eve@example.net"]),
                         (["bob@example.net", "carol@example.net"], [], ["eve@example.net"]))

    def test_every_provider_gets_its_own_field_names(self):
        raw = addressed(b"To: bob@example.net", b"Cc: carol@example.net")
        rcpts = ["bob@example.net", "carol@example.net", "eve@example.net", "mallory@example.net"]
        to, cc, bcc = rcpts[:1], rcpts[1:2], rcpts[2:]

        def objects(addresses):
            return [{"email": a} for a in addresses]

        expected = {
            "brevo": {"to": objects(to), "cc": objects(cc), "bcc": objects(bcc)},
            "mailersend": {"to": objects(to), "cc": objects(cc), "bcc": objects(bcc)},
            "resend": {"to": to, "cc": cc, "bcc": bcc},
            "smtp2go": {"to": to, "cc": cc, "bcc": bcc},
            "postmark": {"To": ",".join(to), "Cc": ",".join(cc), "Bcc": ",".join(bcc)},
        }
        self.assertEqual(set(expected), set(bridge.RELAY_REGISTRY))
        for name, fields in expected.items():
            with self.subTest(relay=name):
                body = self.body(bridge.RELAY_REGISTRY[name][0], raw, rcpts)
                self.assertEqual({k: v for k, v in body.items() if k.lower() in ("to", "cc", "bcc")}, fields)
                plain = self.body(bridge.RELAY_REGISTRY[name][0], raw, ["bob@example.net"])
                self.assertEqual({k.lower() for k in plain} & {"cc", "bcc"}, set())


def calendar_mail(method=b"REPLY", ctype_method=True):
    """A calendar mail shaped like the ones our mail server sends.

    multipart/mixed[
      multipart/related[
        multipart/alternative[text/plain, text/html, text/calendar; method=...],
        image/png (inline, Content-ID)],
      application/ics event.ics (attachment)]
    """
    param = b"; method=" + method if ctype_method else b""
    ics = b"BEGIN:VCALENDAR\r\nMETHOD:" + method + b"\r\nBEGIN:VEVENT\r\nUID:ev-1@example.org\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n"
    return (
        b"From: Alice <alice@example.org>\r\n"
        b"To: Bob <bob@example.net>\r\n"
        b"Subject: Accepted: planning\r\n"
        b"Message-ID: <reply-3@example.org>\r\n"
        b"MIME-Version: 1.0\r\n"
        b'Content-Type: multipart/mixed; boundary="mixed"\r\n'
        b"\r\n"
        b"--mixed\r\n"
        b'Content-Type: multipart/related; boundary="related"\r\n'
        b"\r\n"
        b"--related\r\n"
        b'Content-Type: multipart/alternative; boundary="alt"\r\n'
        b"\r\n"
        b"--alt\r\n"
        b"Content-Type: text/plain; charset=utf-8\r\n"
        b"\r\n"
        b"Alice has accepted.\r\n"
        b"--alt\r\n"
        b"Content-Type: text/html; charset=utf-8\r\n"
        b"\r\n"
        b'<p><img src="cid:logo@example.org"> Alice has accepted.</p>\r\n'
        b"--alt\r\n"
        b"Content-Type: text/calendar; charset=utf-8" + param + b"\r\n"
        b"Content-Transfer-Encoding: 7bit\r\n"
        b"\r\n" + ics +
        b"--alt--\r\n"
        b"--related\r\n"
        b"Content-Type: image/png\r\n"
        b"Content-ID: <logo@example.org>\r\n"
        b"Content-Disposition: inline\r\n"
        b"Content-Transfer-Encoding: base64\r\n"
        b"\r\n"
        b"iVBORw0KGgo=\r\n"
        b"--related--\r\n"
        b"--mixed\r\n"
        b'Content-Type: application/ics; name="event.ics"\r\n'
        b'Content-Disposition: attachment; filename="event.ics"\r\n'
        b"Content-Transfer-Encoding: base64\r\n"
        b"\r\n" + base64.b64encode(ics) + b"\r\n"
        b"--mixed--\r\n"
    ), ics


PNG_B64 = base64.b64encode(base64.b64decode(b"iVBORw0KGgo=")).decode()


class CalendarTest(RelayBodyTest):
    """A calendar answer or invitation must stay one for the recipient."""

    def test_parse_finds_the_calendar_part_with_its_method(self):
        raw, ics = calendar_mail()
        m = bridge.parse_message(raw, FakeEnvelope(raw))
        self.assertEqual(m["text"].strip(), "Alice has accepted.")
        self.assertIn("cid:logo@example.org", m["html"])
        self.assertEqual(len(m["calendar"]), 1)
        cal = m["calendar"][0]
        self.assertEqual(cal["content_type"], "text/calendar; charset=utf-8; method=REPLY")
        self.assertEqual(cal["method"], "REPLY")
        # The bytes as sent, CRLF included: iCalendar requires CRLF lines.
        self.assertEqual(base64.b64decode(cal["content_b64"]), ics)

    def test_parse_keeps_the_ics_attachment_and_the_inline_image_apart(self):
        raw, _ = calendar_mail()
        m = bridge.parse_message(raw, FakeEnvelope(raw))
        self.assertEqual([(a["filename"], a["content_type"]) for a in m["attachments"]],
                         [("event.ics", "application/ics")])
        self.assertEqual(m["inlines"], [{
            "filename": "logo@example.org",
            "content_type": "image/png",
            "content_id": "logo@example.org",
            "content_b64": PNG_B64,
        }])

    def test_method_falls_back_to_the_icalendar_property(self):
        raw, _ = calendar_mail(method=b"CANCEL", ctype_method=False)
        m = bridge.parse_message(raw, FakeEnvelope(raw))
        self.assertEqual(m["calendar"][0]["content_type"],
                         "text/calendar; charset=utf-8; method=CANCEL")

    def test_invitations_keep_their_method_too(self):
        for method in (b"REQUEST", b"CANCEL", b"COUNTER"):
            with self.subTest(method=method):
                raw, _ = calendar_mail(method=method)
                m = bridge.parse_message(raw, FakeEnvelope(raw))
                self.assertTrue(m["calendar"][0]["content_type"].endswith("method=" + method.decode()))

    def test_a_top_level_inline_calendar_part_is_not_an_attachment(self):
        # Some clients put the calendar part beside the body instead of in the
        # alternative; iter_attachments() would hand it over as a plain file.
        raw = (
            b"From: alice@example.org\r\nTo: bob@example.net\r\nSubject: invite\r\n"
            b'MIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary="b"\r\n\r\n'
            b"--b\r\nContent-Type: text/plain\r\n\r\nJoin us.\r\n"
            b"--b\r\nContent-Type: text/calendar; method=REQUEST\r\n\r\n"
            b"BEGIN:VCALENDAR\r\nMETHOD:REQUEST\r\nEND:VCALENDAR\r\n"
            b"--b--\r\n"
        )
        m = bridge.parse_message(raw, FakeEnvelope(raw))
        self.assertEqual(m["attachments"], [])
        self.assertEqual(m["calendar"][0]["content_type"],
                         "text/calendar; charset=utf-8; method=REQUEST")

    def test_plain_mail_has_no_calendar_or_inline_parts(self):
        m = bridge.parse_message(MESSAGE, FakeEnvelope(MESSAGE))
        self.assertEqual((m["calendar"], m["inlines"]), ([], []))

    def test_resend_sends_the_calendar_part_with_its_content_type(self):
        raw, ics = calendar_mail()
        body = self.body(bridge.send_resend, raw)
        cal = [a for a in body["attachments"] if a.get("content_type", "").startswith("text/calendar")]
        self.assertEqual(len(cal), 1)
        self.assertEqual(cal[0]["content_type"], "text/calendar; charset=utf-8; method=REPLY")
        self.assertEqual(base64.b64decode(cal[0]["content"]), ics)
        inline = [a for a in body["attachments"] if "content_id" in a]
        self.assertEqual([(a["content_id"], a["content_type"]) for a in inline],
                         [("logo@example.org", "image/png")])
        self.assertIn({"filename": "event.ics", "content": base64.b64encode(ics).decode()},
                      body["attachments"])

    def test_smtp2go_sends_the_calendar_mimetype_and_cid_inlines(self):
        raw, _ = calendar_mail()
        body = self.body(bridge.send_smtp2go, raw)
        self.assertIn("text/calendar; charset=utf-8; method=REPLY",
                      [a["mimetype"] for a in body["attachments"]])
        self.assertIn("application/ics", [a["mimetype"] for a in body["attachments"]])
        # SMTP2GO resolves cid:<filename>, so the file name is the Content-ID.
        self.assertEqual(body["inlines"], [
            {"filename": "logo@example.org", "fileblob": PNG_B64, "mimetype": "image/png"}])

    def test_postmark_sends_the_calendar_part_inline(self):
        raw, _ = calendar_mail(method=b"REQUEST")
        body = self.body(bridge.send_postmark, raw)
        cal = [a for a in body["Attachments"] if a["ContentType"].startswith("text/calendar")]
        self.assertEqual(len(cal), 1)
        self.assertEqual(cal[0]["ContentType"], "text/calendar; charset=utf-8; method=REQUEST")
        self.assertEqual(cal[0]["Disposition"], "inline")
        inline = [a for a in body["Attachments"] if "ContentID" in a]
        self.assertEqual([a["ContentID"] for a in inline], ["cid:logo@example.org"])

    def test_mailersend_sends_inline_images_but_cannot_carry_the_method(self):
        raw, _ = calendar_mail()
        body = self.body(bridge.send_mailersend, raw)
        self.assertIn({"content": PNG_B64, "filename": "logo@example.org",
                       "disposition": "inline", "id": "logo@example.org"}, body["attachments"])
        self.assertEqual([a["filename"] for a in body["attachments"]
                          if a["disposition"] == "attachment"], ["event.ics"])

    def test_brevo_keeps_only_the_ics_attachment(self):
        raw, _ = calendar_mail()
        body = self.body(bridge.send_brevo, raw)
        self.assertEqual([a["name"] for a in body["attachment"]], ["event.ics"])


class SigtermTest(unittest.TestCase):
    """A container runtime stops the program with SIGTERM. The outbound bridge must exit 0 within seconds, without a wrapper
    that installs a handler for it."""

    def test_sigterm_ends_the_program_cleanly(self):
        with socket.socket() as s:
            s.bind(("127.0.0.1", 0))
            port = s.getsockname()[1]
        env = dict(os.environ)
        for key in ("BREVO_API_KEY", "MAILERSEND_API_KEY", "SMTP2GO_API_KEY", "POSTMARK_API_KEY", "BRIDGE_RELAY_CHAIN"):
            env.pop(key, None)
        # One fictional key so the program starts; nothing is sent, no message ever arrives.
        env.update({
            "BRIDGE_HOST": "127.0.0.1",
            "BRIDGE_PORT": str(port),
            "RESEND_API_KEY": "fictional-key",
            "BRIDGE_MS_ROUTING_ENABLE": "false",
        })
        proc = subprocess.Popen(
            [sys.executable, os.path.join(os.path.dirname(os.path.abspath(__file__)), "bridge.py")],
            env=env, stdout=subprocess.PIPE, bufsize=0, stderr=subprocess.PIPE)
        try:
            self._wait_ready(proc)
            proc.send_signal(signal.SIGTERM)
            code = proc.wait(timeout=5)
            stderr = proc.stderr.read().decode(errors="replace")
            self.assertEqual(code, 0, f"SIGTERM must end the program with exit 0; stderr: {stderr}")
            self.assertNotIn("Traceback", stderr)
        finally:
            if proc.poll() is None:
                proc.kill()
                proc.wait()
            proc.stdout.close()
            proc.stderr.close()

    def _base_env(self, port):
        env = dict(os.environ)
        for key in ("BREVO_API_KEY", "MAILERSEND_API_KEY", "SMTP2GO_API_KEY", "POSTMARK_API_KEY", "BRIDGE_RELAY_CHAIN"):
            env.pop(key, None)
        env.update({
            "BRIDGE_HOST": "127.0.0.1",
            "BRIDGE_PORT": str(port),
            "RESEND_API_KEY": "fictional-key",
            "BRIDGE_MS_ROUTING_ENABLE": "false",
        })
        return env

    def _free_port(self):
        with socket.socket() as s:
            s.bind(("127.0.0.1", 0))
            return s.getsockname()[1]

    def _read_line_until(self, proc, marker, timeout=15):
        deadline = time.monotonic() + timeout
        line = b""
        while True:
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                self.fail(f"timed out waiting for {marker!r}")
            ready, _, _ = select.select([proc.stdout], [], [], remaining)
            if not ready:
                self.fail(f"timed out waiting for {marker!r}")
            ch = proc.stdout.read(1)
            if not ch:
                stderr = proc.stderr.read().decode(errors="replace") if proc.stderr else ""
                self.fail(f"the program exited before emitting {marker!r} (code={proc.poll()}): {stderr}")
            line += ch
            if ch == b"\n":
                if marker in line:
                    return line
                line = b""

    def _wait_ready(self, proc, timeout=15):
        return self._read_line_until(proc, b"mail-bridge listening on ", timeout=timeout)

    def _wait_listening(self, proc, port, timeout=15):
        deadline = time.monotonic() + timeout
        while True:
            self.assertIsNone(proc.poll(), "the program exited before it listened")
            try:
                with socket.create_connection(("127.0.0.1", port), timeout=5) as probe:
                    # Ended by the server's own close: a connection still open at the stop makes asyncio
                    # complain on stderr while the interpreter ends.
                    probe.recv(1024)
                    probe.sendall(b"QUIT\r\n")
                    while probe.recv(1024):
                        pass
                return
            except OSError:
                if time.monotonic() > deadline:
                    self.fail("the program never listened")
                time.sleep(0.05)

    def _wait_refused(self, port, timeout=5):
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            try:
                with socket.create_connection(("127.0.0.1", port), timeout=0.5):
                    pass
            except OSError:
                return
            time.sleep(0.05)
        self.fail("the listener kept accepting connections after stop")

    def _start_fake_provider(self, reached, release):
        lock = threading.Lock()
        count = [0]

        class Handler(http.server.BaseHTTPRequestHandler):
            def do_POST(self):
                length = int(self.headers.get("Content-Length", "0"))
                if length:
                    self.rfile.read(length)
                reached.set()
                release.wait(timeout=15)
                with lock:
                    count[0] += 1
                try:
                    self.send_response(200)
                    self.send_header("Content-Type", "application/json")
                    self.send_header("Content-Length", "2")
                    self.end_headers()
                    self.wfile.write(b"{}")
                except (BrokenPipeError, ConnectionResetError):
                    pass

            def log_message(self, format, *args):
                pass

        class Server(http.server.ThreadingHTTPServer):
            allow_reuse_address = True
            daemon_threads = True

        httpd = Server(("127.0.0.1", 0), Handler)
        port = httpd.server_address[1]
        thread = threading.Thread(target=httpd.serve_forever, daemon=True)
        thread.start()
        return httpd, f"http://127.0.0.1:{port}/send", lambda: count[0]

    def _start_bridge_with_provider(self, port, provider_url, shutdown_timeout=None):
        env = self._base_env(port)
        if shutdown_timeout is not None:
            env["BRIDGE_SHUTDOWN_TIMEOUT"] = str(shutdown_timeout)
        program = (
            "import bridge\n"
            f"PROVIDER_URL = {provider_url!r}\n"
            "async def fake_send(client, m):\n"
            "    r = await client.post(PROVIDER_URL, json=m)\n"
            "    return (r.status_code == 200, f'fake {r.status_code}')\n"
            "bridge.RELAY_REGISTRY['resend'] = (fake_send, 'fictional-key')\n"
            "bridge.main()\n"
        )
        return subprocess.Popen(
            [sys.executable, "-c", program],
            cwd=os.path.dirname(os.path.abspath(__file__)),
            env=env,
            stdout=subprocess.PIPE,
            bufsize=0,
            stderr=subprocess.PIPE,
        )

    def _read_smtp_reply(self, sock):
        buf = b""
        while True:
            chunk = sock.recv(4096)
            if not chunk:
                return buf
            buf += chunk
            lines = buf.splitlines()
            if lines and len(lines[-1]) >= 4 and lines[-1][3:4] == b" " and buf.endswith(b"\r\n"):
                return buf

    def _send_smtp_data(self, sock):
        greeting = self._read_smtp_reply(sock)
        self.assertTrue(greeting.startswith(b"220"), greeting)
        for cmd, expected in (
            (b"EHLO client.example\r\n", b"250"),
            (b"MAIL FROM:<alice@example.org>\r\n", b"250"),
            (b"RCPT TO:<bob@example.org>\r\n", b"250"),
            (b"DATA\r\n", b"354"),
        ):
            sock.sendall(cmd)
            reply = self._read_smtp_reply(sock)
            self.assertTrue(reply.startswith(expected), reply)
        sock.sendall(
            b"From: alice@example.org\r\n"
            b"To: bob@example.org\r\n"
            b"Subject: test\r\n"
            b"\r\n"
            b"hello\r\n"
            b".\r\n"
        )

    def _read_until_close(self, sock):
        chunks = []
        while True:
            try:
                chunk = sock.recv(4096)
            except (ConnectionResetError, BrokenPipeError):
                break
            if not chunk:
                break
            chunks.append(chunk)
        return b"".join(chunks)

    def test_sigterm_while_the_listener_starts_ends_the_program_cleanly(self):
        program = (
            "import os, signal, bridge\n"
            "start = bridge.Controller.start\n"
            "def interrupted(self):\n"
            "    os.kill(os.getpid(), signal.SIGTERM)\n"
            "    start(self)\n"
            "bridge.Controller.start = interrupted\n"
            "bridge.main()\n")
        port = self._free_port()
        done = subprocess.run([sys.executable, "-c", program], cwd=os.path.dirname(os.path.abspath(__file__)),
                              env=self._base_env(port), capture_output=True, text=True, timeout=20)
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertNotIn("Traceback", done.stderr)

    def test_port_taken_exits_nonzero(self):
        with socket.socket() as blocker:
            blocker.bind(("127.0.0.1", 0))
            blocker.listen(1)
            port = blocker.getsockname()[1]
            done = subprocess.run(
                [sys.executable, os.path.join(os.path.dirname(os.path.abspath(__file__)), "bridge.py")],
                env=self._base_env(port),
                capture_output=True,
                text=True,
                timeout=15,
            )
            self.assertNotEqual(done.returncode, 0)
            self.assertNotIn("mail-bridge listening on", done.stdout)

    def test_silent_open_connection_at_stop(self):
        port = self._free_port()
        proc = subprocess.Popen(
            [sys.executable, os.path.join(os.path.dirname(os.path.abspath(__file__)), "bridge.py")],
            env=self._base_env(port), stdout=subprocess.PIPE, bufsize=0, stderr=subprocess.PIPE)
        silent_raw = None
        silent_greeted = None
        try:
            self._wait_ready(proc)
            silent_raw = socket.create_connection(("127.0.0.1", port), timeout=5)
            silent_greeted = socket.create_connection(("127.0.0.1", port), timeout=5)
            greeting = self._read_smtp_reply(silent_greeted)
            self.assertTrue(greeting.startswith(b"220"), greeting)
            proc.send_signal(signal.SIGTERM)
            code = proc.wait(timeout=5)
            stderr = proc.stderr.read().decode(errors="replace")
            self.assertEqual(code, 0, stderr)
            self.assertNotIn("Traceback", stderr)
            self.assertNotIn("Task was destroyed", stderr)
        finally:
            for sock in (silent_raw, silent_greeted):
                if sock is not None:
                    sock.close()
            if proc.poll() is None:
                proc.kill()
                proc.wait()
            proc.stdout.close()
            proc.stderr.close()

    def test_sigterm_before_smtp_command_loop_ends_cleanly(self):
        program = (
            "import asyncio, aiosmtpd.smtp, bridge\n"
            "armed = [False]\n"
            "start = bridge.Controller.start\n"
            "def ready(self):\n"
            "    start(self)\n"
            "    armed[0] = True\n"
            "    print('READY', flush=True)\n"
            "bridge.Controller.start = ready\n"
            "orig_push = aiosmtpd.smtp.SMTP.push\n"
            "async def held_push(self, status):\n"
            "    if armed[0]:\n"
            "        armed[0] = False\n"
            "        print('IN_PUSH', flush=True)\n"
            "        await asyncio.sleep(10)\n"
            "    await orig_push(self, status)\n"
            "aiosmtpd.smtp.SMTP.push = held_push\n"
            "bridge.main()\n"
        )
        port = self._free_port()
        proc = subprocess.Popen(
            [sys.executable, "-c", program],
            cwd=os.path.dirname(os.path.abspath(__file__)),
            env=self._base_env(port),
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
        )
        client = None
        try:
            while True:
                line = proc.stdout.readline()
                self.assertTrue(line, "the program exited before it listened")
                if line.strip() == b"READY":
                    break
            client = socket.create_connection(("127.0.0.1", port), timeout=5)
            while True:
                line = proc.stdout.readline()
                self.assertTrue(line, "the program exited before greeting")
                if line.strip() == b"IN_PUSH":
                    break
            proc.send_signal(signal.SIGTERM)
            code = proc.wait(timeout=3)
            stderr = proc.stderr.read().decode(errors="replace")
            self.assertEqual(code, 0, stderr)
            self.assertNotIn("Traceback", stderr)
        finally:
            if client is not None:
                client.close()
            if proc.poll() is None:
                proc.kill()
                proc.wait()
            proc.stdout.close()
            proc.stderr.close()

    def test_stop_during_data_finishes_delivery_and_replies_250(self):
        reached = threading.Event()
        release = threading.Event()
        httpd, url, get_count = self._start_fake_provider(reached, release)
        port = self._free_port()
        proc = self._start_bridge_with_provider(port, url)
        sock = None
        try:
            self._wait_ready(proc)
            sock = socket.create_connection(("127.0.0.1", port), timeout=5)
            self._send_smtp_data(sock)
            self.assertTrue(reached.wait(timeout=5), "fake provider was not reached")
            proc.send_signal(signal.SIGTERM)
            self._wait_refused(port, timeout=3)
            release.set()
            reply = self._read_smtp_reply(sock)
            self.assertTrue(reply.startswith(b"250"), reply)
            self.assertEqual(get_count(), 1)
            code = proc.wait(timeout=5)
            stderr = proc.stderr.read().decode(errors="replace")
            self.assertEqual(code, 0, stderr)
            self.assertNotIn("Traceback", stderr)
        finally:
            release.set()
            if sock is not None:
                sock.close()
            if proc.poll() is None:
                proc.kill()
                proc.wait()
            proc.stdout.close()
            proc.stderr.close()
            httpd.shutdown()
            httpd.server_close()

    def test_stop_during_data_slower_than_limit_cuts_without_250(self):
        reached = threading.Event()
        release = threading.Event()
        httpd, url, _get_count = self._start_fake_provider(reached, release)
        port = self._free_port()
        proc = self._start_bridge_with_provider(port, url, shutdown_timeout=0.5)
        sock = None
        try:
            self._wait_ready(proc)
            sock = socket.create_connection(("127.0.0.1", port), timeout=5)
            self._send_smtp_data(sock)
            self.assertTrue(reached.wait(timeout=5), "fake provider was not reached")
            t0 = time.monotonic()
            proc.send_signal(signal.SIGTERM)
            code = proc.wait(timeout=5)
            elapsed = time.monotonic() - t0
            reply = self._read_until_close(sock)
            self.assertNotIn(b"250", reply)
            self.assertEqual(reply, b"")
            stderr = proc.stderr.read().decode(errors="replace")
            self.assertNotEqual(code, 0, stderr)
            self.assertGreaterEqual(elapsed, 0.35)
            self.assertLess(elapsed, 1.5)
            self.assertNotIn("Traceback", stderr)
        finally:
            release.set()
            if sock is not None:
                sock.close()
            if proc.poll() is None:
                proc.kill()
                proc.wait()
            proc.stdout.close()
            proc.stderr.close()
            httpd.shutdown()
            httpd.server_close()

    def test_second_signal_ends_at_once(self):
        for second in (signal.SIGTERM, signal.SIGINT):
            with self.subTest(second=second):
                reached = threading.Event()
                release = threading.Event()
                httpd, url, _get_count = self._start_fake_provider(reached, release)
                port = self._free_port()
                proc = self._start_bridge_with_provider(port, url, shutdown_timeout=10.0)
                sock = None
                try:
                    self._wait_ready(proc)
                    sock = socket.create_connection(("127.0.0.1", port), timeout=5)
                    self._send_smtp_data(sock)
                    self.assertTrue(reached.wait(timeout=5), "fake provider was not reached")
                    proc.send_signal(signal.SIGTERM)
                    self._wait_refused(port, timeout=3)
                    self.assertIsNone(proc.poll(), "first signal ended the program before draining")
                    t0 = time.monotonic()
                    proc.send_signal(second)
                    code = proc.wait(timeout=2)
                    self.assertLess(time.monotonic() - t0, 2.0)
                    self.assertNotEqual(code, 0)
                    reply = self._read_until_close(sock)
                    self.assertNotIn(b"250", reply)
                finally:
                    release.set()
                    if sock is not None:
                        sock.close()
                    if proc.poll() is None:
                        proc.kill()
                        proc.wait()
                    proc.stdout.close()
                    proc.stderr.close()
                    httpd.shutdown()
                    httpd.server_close()

    def test_shutdown_timeout_exceeds_http_timeout_and_is_configurable(self):
        self.assertGreater(bridge.SHUTDOWN_TIMEOUT, bridge.HTTP_TIMEOUT)
        env = self._base_env(self._free_port())
        env["BRIDGE_SHUTDOWN_TIMEOUT"] = "42.5"
        done = subprocess.run(
            [sys.executable, "-c", "import bridge; print(bridge.SHUTDOWN_TIMEOUT)"],
            cwd=os.path.dirname(os.path.abspath(__file__)),
            env=env,
            capture_output=True,
            text=True,
            timeout=15,
        )
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertEqual(done.stdout.strip(), "42.5")

    def test_shutdown_deadline_bounds_hung_teardown(self):
        port = self._free_port()
        env = self._base_env(port)
        env["BRIDGE_SHUTDOWN_TIMEOUT"] = "0.5"
        program = (
            "import asyncio, bridge\n"
            "orig_start = bridge.Controller.start\n"
            "async def stubborn():\n"
            "    while True:\n"
            "        try:\n"
            "            await asyncio.sleep(60)\n"
            "        except asyncio.CancelledError:\n"
            "            pass\n"
            "def start_with_stubborn(self):\n"
            "    orig_start(self)\n"
            "    self.loop.call_soon_threadsafe(self.loop.create_task, stubborn())\n"
            "bridge.Controller.start = start_with_stubborn\n"
            "bridge.main()\n"
        )
        proc = subprocess.Popen(
            [sys.executable, "-c", program],
            cwd=os.path.dirname(os.path.abspath(__file__)),
            env=env,
            stdout=subprocess.PIPE,
            bufsize=0,
            stderr=subprocess.PIPE,
        )
        try:
            self._wait_ready(proc)
            t0 = time.monotonic()
            proc.send_signal(signal.SIGTERM)
            code = proc.wait(timeout=3)
            elapsed = time.monotonic() - t0
            stderr = proc.stderr.read().decode(errors="replace")
            self.assertNotEqual(code, 0, stderr)
            self.assertGreaterEqual(elapsed, 0.35)
            self.assertLess(elapsed, 1.5)
            self.assertNotIn("Traceback", stderr)
        finally:
            if proc.poll() is None:
                proc.kill()
                proc.wait()
            proc.stdout.close()
            proc.stderr.close()

    def test_stop_during_dns_starts_no_provider_call_and_defers(self):
        reached = threading.Event()
        release = threading.Event()
        release.set()
        httpd, url, get_count = self._start_fake_provider(reached, release)
        port = self._free_port()
        env = self._base_env(port)
        env["BRIDGE_MS_ROUTING_ENABLE"] = "true"
        env["BRIDGE_MS_ROUTING_RELAY"] = "resend"
        program = (
            "import asyncio, sys, bridge\n"
            f"PROVIDER_URL = {url!r}\n"
            "async def fake_send(client, m):\n"
            "    r = await client.post(PROVIDER_URL, json=m)\n"
            "    return (r.status_code == 200, f'fake {r.status_code}')\n"
            "async def slow_dns(rcpts):\n"
            "    print('IN_DNS', flush=True)\n"
            "    await asyncio.to_thread(sys.stdin.readline)\n"
            "    return False\n"
            "bridge.RELAY_REGISTRY['resend'] = (fake_send, 'fictional-key')\n"
            "bridge.any_recipient_microsoft = slow_dns\n"
            "bridge.main()\n"
        )
        proc = subprocess.Popen(
            [sys.executable, "-c", program],
            cwd=os.path.dirname(os.path.abspath(__file__)),
            env=env,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            bufsize=0,
            stderr=subprocess.PIPE,
        )
        sock = None
        try:
            self._wait_ready(proc)
            sock = socket.create_connection(("127.0.0.1", port), timeout=5)
            self._send_smtp_data(sock)
            self._read_line_until(proc, b"IN_DNS", timeout=5)
            proc.send_signal(signal.SIGTERM)
            self._wait_refused(port, timeout=3)
            proc.stdin.write(b"go\n")
            proc.stdin.flush()
            reply = self._read_smtp_reply(sock)
            self.assertTrue(reply.startswith(b"4"), reply)
            self.assertEqual(get_count(), 0)
            code = proc.wait(timeout=5)
            stderr = proc.stderr.read().decode(errors="replace")
            self.assertEqual(code, 0, stderr)
            self.assertNotIn("Traceback", stderr)
        finally:
            if sock is not None:
                sock.close()
            if proc.poll() is None:
                proc.kill()
                proc.wait()
            proc.stdin.close()
            proc.stdout.close()
            proc.stderr.close()
            httpd.shutdown()
            httpd.server_close()

    def test_stop_during_nat64_dns_starts_no_provider_call_and_defers(self):
        reached = threading.Event()
        release = threading.Event()
        release.set()
        httpd, url, get_count = self._start_fake_provider(reached, release)
        port = self._free_port()
        program = (
            "import asyncio, sys, bridge\n"
            f"PROVIDER_URL = {url!r}\n"
            "async def fake_send(client, m):\n"
            "    print('IN_NAT64', flush=True)\n"
            "    await asyncio.to_thread(sys.stdin.readline)\n"
            "    r = await client.post(PROVIDER_URL, json=m)\n"
            "    return (r.status_code == 200, f'fake {r.status_code}')\n"
            "bridge.RELAY_REGISTRY['resend'] = (fake_send, 'fictional-key')\n"
            "bridge.main()\n"
        )
        proc = subprocess.Popen(
            [sys.executable, "-c", program],
            cwd=os.path.dirname(os.path.abspath(__file__)),
            env=self._base_env(port),
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            bufsize=0,
            stderr=subprocess.PIPE,
        )
        sock = None
        try:
            self._wait_ready(proc)
            sock = socket.create_connection(("127.0.0.1", port), timeout=5)
            self._send_smtp_data(sock)
            self._read_line_until(proc, b"IN_NAT64", timeout=5)
            proc.send_signal(signal.SIGTERM)
            self._wait_refused(port, timeout=3)
            proc.stdin.write(b"go\n")
            proc.stdin.flush()
            reply = self._read_smtp_reply(sock)
            self.assertTrue(reply.startswith(b"4"), reply)
            self.assertEqual(get_count(), 0)
            code = proc.wait(timeout=5)
            stderr = proc.stderr.read().decode(errors="replace")
            self.assertEqual(code, 0, stderr)
            self.assertNotIn("Traceback", stderr)
        finally:
            if sock is not None:
                sock.close()
            if proc.poll() is None:
                proc.kill()
                proc.wait()
            proc.stdin.close()
            proc.stdout.close()
            proc.stderr.close()
            httpd.shutdown()
            httpd.server_close()

    def _start_status_provider(self, status_code, reached=None, release=None):
        lock = threading.Lock()
        count = [0]

        class Handler(http.server.BaseHTTPRequestHandler):
            def do_POST(self):
                length = int(self.headers.get("Content-Length", "0"))
                if length:
                    self.rfile.read(length)
                if reached is not None:
                    reached.set()
                if release is not None:
                    release.wait(timeout=15)
                with lock:
                    count[0] += 1
                try:
                    self.send_response(status_code)
                    self.send_header("Content-Type", "application/json")
                    self.send_header("Content-Length", "2")
                    self.end_headers()
                    self.wfile.write(b"{}")
                except (BrokenPipeError, ConnectionResetError):
                    pass

            def log_message(self, format, *args):
                pass

        class Server(http.server.ThreadingHTTPServer):
            allow_reuse_address = True
            daemon_threads = True

        httpd = Server(("127.0.0.1", 0), Handler)
        port = httpd.server_address[1]
        threading.Thread(target=httpd.serve_forever, daemon=True).start()
        return httpd, f"http://127.0.0.1:{port}/send", lambda: count[0]

    def test_stop_during_failover_starts_no_next_provider_call_and_defers(self):
        reached1 = threading.Event()
        release1 = threading.Event()
        httpd1, url1, count1 = self._start_status_provider(500, reached=reached1, release=release1)
        httpd2, url2, count2 = self._start_status_provider(200)
        port = self._free_port()
        env = self._base_env(port)
        env["BREVO_API_KEY"] = "fictional-key-1"
        env["BRIDGE_RELAY_CHAIN"] = "brevo,resend"
        program = (
            "import bridge\n"
            f"URL1 = {url1!r}\n"
            f"URL2 = {url2!r}\n"
            "async def first_send(client, m):\n"
            "    r = await client.post(URL1, json=m)\n"
            "    return (r.status_code == 200, f'first {r.status_code}')\n"
            "async def second_send(client, m):\n"
            "    r = await client.post(URL2, json=m)\n"
            "    return (r.status_code == 200, f'second {r.status_code}')\n"
            "bridge.RELAY_REGISTRY['brevo'] = (first_send, 'fictional-key-1')\n"
            "bridge.RELAY_REGISTRY['resend'] = (second_send, 'fictional-key-2')\n"
            "bridge.main()\n"
        )
        proc = subprocess.Popen(
            [sys.executable, "-c", program],
            cwd=os.path.dirname(os.path.abspath(__file__)),
            env=env,
            stdout=subprocess.PIPE,
            bufsize=0,
            stderr=subprocess.PIPE,
        )
        sock = None
        try:
            self._wait_ready(proc)
            sock = socket.create_connection(("127.0.0.1", port), timeout=5)
            self._send_smtp_data(sock)
            self.assertTrue(reached1.wait(timeout=5), "first provider was not reached")
            proc.send_signal(signal.SIGTERM)
            self._wait_refused(port, timeout=3)
            release1.set()
            reply = self._read_smtp_reply(sock)
            self.assertEqual(count1(), 1)
            self.assertEqual(count2(), 0)
            self.assertTrue(reply.startswith(b"4"), reply)
            code = proc.wait(timeout=5)
            stderr = proc.stderr.read().decode(errors="replace")
            self.assertEqual(code, 0, stderr)
            self.assertNotIn("Traceback", stderr)
        finally:
            release1.set()
            if sock is not None:
                sock.close()
            if proc.poll() is None:
                proc.kill()
                proc.wait()
            proc.stdout.close()
            proc.stderr.close()
            httpd1.shutdown()
            httpd1.server_close()
            httpd2.shutdown()
            httpd2.server_close()

    def test_no_private_aiosmtpd_or_asyncio_hooks(self):
        import aiosmtpd.controller
        import aiosmtpd.smtp

        self.assertNotIn("_call_handler_hook", bridge._SMTP.__dict__)
        forbidden = (
            "_thread",
            "_cleanup",
            "_accept_connection2",
            "cr_frame",
            "f_locals",
            "_call_handler_hook",
        )
        for cls in (bridge._Controller, bridge._SMTP):
            src = inspect.getsource(cls)
            for name in forbidden:
                self.assertIsNone(
                    re.search(rf"\b{re.escape(name)}\b", src),
                    f"{cls.__name__} must not reference {name}",
                )

        controller_attrs = ("factory", "start", "stop", "server", "loop", "handler", "SMTP_kwargs")
        ctrl_probe = aiosmtpd.controller.Controller(object(), hostname="127.0.0.1", port=0)
        try:
            for attr in controller_attrs:
                self.assertTrue(hasattr(ctrl_probe, attr), f"Controller missing public attribute {attr}")
        finally:
            ctrl_probe.loop.close()
        for attr in ("connection_made", "connection_lost", "smtp_DATA"):
            self.assertTrue(hasattr(aiosmtpd.smtp.SMTP, attr), f"SMTP missing public attribute {attr}")

    def test_signal_during_imports_ends_cleanly(self):
        bridge_path = os.path.join(os.path.dirname(os.path.abspath(__file__)), "bridge.py")
        for sig in (signal.SIGTERM, signal.SIGINT):
            with self.subTest(sig=sig):
                with tempfile.TemporaryDirectory() as tmpdir:
                    sitecustomize = os.path.join(tmpdir, "sitecustomize.py")
                    with open(sitecustomize, "w", encoding="utf-8") as fh:
                        fh.write(
                            "import os, signal, sys\n"
                            "class _SignalOnHttpx:\n"
                            "    fired = False\n"
                            "    def find_spec(self, fullname, path, target=None):\n"
                            "        if fullname == 'httpx' and not self.fired:\n"
                            "            self.fired = True\n"
                            f"            os.kill(os.getpid(), {int(sig)})\n"
                            "        return None\n"
                            "sys.meta_path.insert(0, _SignalOnHttpx())\n"
                        )
                    env = self._base_env(self._free_port())
                    prev_pythonpath = env.get("PYTHONPATH", "")
                    env["PYTHONPATH"] = f"{tmpdir}:{prev_pythonpath}" if prev_pythonpath else tmpdir
                    done = subprocess.run(
                        [sys.executable, bridge_path],
                        env=env,
                        capture_output=True,
                        text=True,
                        timeout=15,
                    )
                    self.assertEqual(done.returncode, 0, f"sig={sig} rc={done.returncode} stderr={done.stderr}")
                    self.assertNotIn("Traceback", done.stderr)

    def test_stop_during_parse_starts_no_provider_call_and_defers(self):
        reached = threading.Event()
        release = threading.Event()
        release.set()
        httpd, url, get_count = self._start_fake_provider(reached, release)
        port = self._free_port()
        program = (
            "import sys, bridge\n"
            f"PROVIDER_URL = {url!r}\n"
            "async def fake_send(client, m):\n"
            "    r = await client.post(PROVIDER_URL, json=m)\n"
            "    return (r.status_code == 200, f'fake {r.status_code}')\n"
            "orig_parse = bridge.parse_message\n"
            "def slow_parse(raw, envelope):\n"
            "    print('IN_PARSE', flush=True)\n"
            "    sys.stdin.readline()\n"
            "    return orig_parse(raw, envelope)\n"
            "orig_stop = bridge._Controller.stop\n"
            "def traced_stop(self, no_assert=False):\n"
            "    print('IN_STOP', flush=True)\n"
            "    return orig_stop(self, no_assert=no_assert)\n"
            "bridge.RELAY_REGISTRY['resend'] = (fake_send, 'fictional-key')\n"
            "bridge.parse_message = slow_parse\n"
            "bridge._Controller.stop = traced_stop\n"
            "bridge.main()\n"
        )
        proc = subprocess.Popen(
            [sys.executable, "-c", program],
            cwd=os.path.dirname(os.path.abspath(__file__)),
            env=self._base_env(port),
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            bufsize=0,
            stderr=subprocess.PIPE,
        )
        sock = None
        try:
            self._wait_ready(proc)
            sock = socket.create_connection(("127.0.0.1", port), timeout=5)
            self._send_smtp_data(sock)
            self._read_line_until(proc, b"IN_PARSE", timeout=5)
            proc.send_signal(signal.SIGTERM)
            self._read_line_until(proc, b"IN_STOP", timeout=5)
            proc.stdin.write(b"go\n")
            proc.stdin.flush()
            reply = self._read_smtp_reply(sock)
            self.assertTrue(reply.startswith(b"4"), reply)
            self.assertEqual(get_count(), 0)
            code = proc.wait(timeout=5)
            stderr = proc.stderr.read().decode(errors="replace")
            self.assertEqual(code, 0, stderr)
            self.assertNotIn("Traceback", stderr)
        finally:
            if sock is not None:
                sock.close()
            if proc.poll() is None:
                proc.kill()
                proc.wait()
            proc.stdin.close()
            proc.stdout.close()
            proc.stderr.close()
            httpd.shutdown()
            httpd.server_close()

    def test_stop_during_httpx_dns_starts_no_provider_call_and_defers(self):
        reached = threading.Event()
        release = threading.Event()
        release.set()
        httpd, url, get_count = self._start_fake_provider(reached, release)
        url = url.replace("127.0.0.1", "provider.example", 1)
        port = self._free_port()
        program = (
            "import socket, sys, bridge\n"
            f"PROVIDER_URL = {url!r}\n"
            "orig_gai = socket.getaddrinfo\n"
            "def slow_gai(host, port_arg, *a, **kw):\n"
            "    if host in ('provider.example', b'provider.example'):\n"
            "        print('IN_HTTPX_DNS', flush=True)\n"
            "        sys.stdin.readline()\n"
            "        return orig_gai('127.0.0.1', port_arg, *a, **kw)\n"
            "    return orig_gai(host, port_arg, *a, **kw)\n"
            "socket.getaddrinfo = slow_gai\n"
            "async def fake_send(client, m):\n"
            "    r = await client.post(PROVIDER_URL, json=m)\n"
            "    return (r.status_code == 200, f'fake {r.status_code}')\n"
            "bridge.RELAY_REGISTRY['resend'] = (fake_send, 'fictional-key')\n"
            "bridge.main()\n"
        )
        proc = subprocess.Popen(
            [sys.executable, "-c", program],
            cwd=os.path.dirname(os.path.abspath(__file__)),
            env=self._base_env(port),
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            bufsize=0,
            stderr=subprocess.PIPE,
        )
        sock = None
        try:
            self._wait_ready(proc)
            sock = socket.create_connection(("127.0.0.1", port), timeout=5)
            self._send_smtp_data(sock)
            self._read_line_until(proc, b"IN_HTTPX_DNS", timeout=5)
            proc.send_signal(signal.SIGTERM)
            self._wait_refused(port, timeout=3)
            proc.stdin.write(b"go\n")
            proc.stdin.flush()
            reply = self._read_smtp_reply(sock)
            self.assertTrue(reply.startswith(b"4"), reply)
            self.assertEqual(get_count(), 0)
            code = proc.wait(timeout=5)
            stderr = proc.stderr.read().decode(errors="replace")
            self.assertEqual(code, 0, stderr)
            self.assertNotIn("Traceback", stderr)
        finally:
            if sock is not None:
                sock.close()
            if proc.poll() is None:
                proc.kill()
                proc.wait()
            proc.stdin.close()
            proc.stdout.close()
            proc.stderr.close()
            httpd.shutdown()
            httpd.server_close()

    def test_provider_call_has_one_total_timeout_across_phases(self):
        class SlowHandler(http.server.BaseHTTPRequestHandler):
            def do_POST(self):
                length = int(self.headers.get("Content-Length", "0"))
                if length:
                    self.rfile.read(length)
                time.sleep(0.35)
                try:
                    self.send_response(200)
                    self.send_header("Content-Type", "application/json")
                    self.send_header("Content-Length", "2")
                    self.end_headers()
                    self.wfile.write(b"{}")
                except (BrokenPipeError, ConnectionResetError):
                    pass

            def log_message(self, format, *args):
                pass

        class Server(http.server.ThreadingHTTPServer):
            allow_reuse_address = True
            daemon_threads = True

        httpd = Server(("127.0.0.1", 0), SlowHandler)
        provider_port = httpd.server_address[1]
        threading.Thread(target=httpd.serve_forever, daemon=True).start()
        url = f"http://provider.example:{provider_port}/send"
        port = self._free_port()
        env = self._base_env(port)
        env["BRIDGE_HTTP_TIMEOUT"] = "0.5"
        env["BRIDGE_SHUTDOWN_TIMEOUT"] = "2.0"
        program = (
            "import socket, time, bridge\n"
            f"PROVIDER_URL = {url!r}\n"
            "orig_gai = socket.getaddrinfo\n"
            "def slow_gai(host, port_arg, *a, **kw):\n"
            "    if host in ('provider.example', b'provider.example'):\n"
            "        time.sleep(0.35)\n"
            "        return orig_gai('127.0.0.1', port_arg, *a, **kw)\n"
            "    return orig_gai(host, port_arg, *a, **kw)\n"
            "socket.getaddrinfo = slow_gai\n"
            "async def fake_send(client, m):\n"
            "    r = await client.post(PROVIDER_URL, json=m)\n"
            "    return (r.status_code == 200, f'fake {r.status_code}')\n"
            "bridge.RELAY_REGISTRY['resend'] = (fake_send, 'fictional-key')\n"
            "bridge.main()\n"
        )
        proc = subprocess.Popen(
            [sys.executable, "-c", program],
            cwd=os.path.dirname(os.path.abspath(__file__)),
            env=env,
            stdout=subprocess.PIPE,
            bufsize=0,
            stderr=subprocess.PIPE,
        )
        sock = None
        try:
            self._wait_ready(proc)
            sock = socket.create_connection(("127.0.0.1", port), timeout=5)
            self._send_smtp_data(sock)
            reply = self._read_smtp_reply(sock)
            self.assertTrue(reply.startswith(b"451"), reply)
            proc.send_signal(signal.SIGTERM)
            code = proc.wait(timeout=5)
            stderr = proc.stderr.read().decode(errors="replace")
            self.assertEqual(code, 0, stderr)
            self.assertNotIn("Traceback", stderr)
        finally:
            if sock is not None:
                sock.close()
            if proc.poll() is None:
                proc.kill()
                proc.wait()
            proc.stdout.close()
            proc.stderr.close()
            httpd.shutdown()
            httpd.server_close()

    def test_a_slow_answer_body_does_not_send_the_mail_again(self):
        calls = []

        class SlowHandler(http.server.BaseHTTPRequestHandler):
            def do_POST(self):
                length = int(self.headers.get("Content-Length", "0"))
                if length:
                    self.rfile.read(length)
                calls.append(1)
                time.sleep(0.3)
                try:
                    self.send_response(200)
                    self.send_header("Content-Type", "application/json")
                    self.send_header("Content-Length", "2")
                    self.end_headers()
                    self.wfile.flush()
                    time.sleep(0.4)
                    self.wfile.write(b"{}")
                except (BrokenPipeError, ConnectionResetError):
                    pass

            def log_message(self, format, *args):
                pass

        class Server(http.server.ThreadingHTTPServer):
            allow_reuse_address = True
            daemon_threads = True

        httpd = Server(("127.0.0.1", 0), SlowHandler)
        provider_port = httpd.server_address[1]
        threading.Thread(target=httpd.serve_forever, daemon=True).start()
        url = f"http://provider.example:{provider_port}/send"
        port = self._free_port()
        env = self._base_env(port)
        env["BRIDGE_HTTP_TIMEOUT"] = "0.5"
        env["BRIDGE_SHUTDOWN_TIMEOUT"] = "2.0"
        program = (
            "import socket, time, bridge\n"
            f"PROVIDER_URL = {url!r}\n"
            "orig_gai = socket.getaddrinfo\n"
            "def slow_gai(host, port_arg, *a, **kw):\n"
            "    if host in ('provider.example', b'provider.example'):\n"
            "        return orig_gai('127.0.0.1', port_arg, *a, **kw)\n"
            "    return orig_gai(host, port_arg, *a, **kw)\n"
            "socket.getaddrinfo = slow_gai\n"
            "async def fake_send(client, m):\n"
            "    r = await client.post(PROVIDER_URL, json=m)\n"
            "    return (r.status_code == 200, f'fake {r.status_code}')\n"
            "bridge.RELAY_REGISTRY['resend'] = (fake_send, 'fictional-key')\n"
            "bridge.main()\n"
        )
        proc = subprocess.Popen(
            [sys.executable, "-c", program],
            cwd=os.path.dirname(os.path.abspath(__file__)),
            env=env,
            stdout=subprocess.PIPE,
            bufsize=0,
            stderr=subprocess.PIPE,
        )
        sock = None
        try:
            self._wait_ready(proc)
            sock = socket.create_connection(("127.0.0.1", port), timeout=5)
            self._send_smtp_data(sock)
            reply = self._read_smtp_reply(sock)
            self.assertTrue(reply.startswith(b"250"), reply)
            self.assertEqual(len(calls), 1)
            proc.send_signal(signal.SIGTERM)
            code = proc.wait(timeout=5)
            stderr = proc.stderr.read().decode(errors="replace")
            self.assertEqual(code, 0, stderr)
            self.assertNotIn("Traceback", stderr)
        finally:
            if sock is not None:
                sock.close()
            if proc.poll() is None:
                proc.kill()
                proc.wait()
            proc.stdout.close()
            proc.stderr.close()
            httpd.shutdown()
            httpd.server_close()

    def test_socket_accepted_just_before_close_ends_cleanly(self):
        port = self._free_port()
        program = (
            "import os, signal, bridge\n"
            "orig_start = bridge.Controller.start\n"
            "def patched_start(self):\n"
            "    orig_start(self)\n"
            "    def install():\n"
            "        sock = self.server._sockets[0]\n"
            "        orig_accept = self.loop._accept_connection\n"
            "        def wrapped(*a, **kw):\n"
            "            orig_accept(*a, **kw)\n"
            "            self.server.close()\n"
            "            os.kill(os.getpid(), signal.SIGTERM)\n"
            "        self.loop._remove_reader(sock.fileno())\n"
            "        self.loop._add_reader(sock.fileno(), wrapped, self.factory, sock, None, self.server, 100, None, None)\n"
            "    self.loop.call_soon_threadsafe(install)\n"
            "bridge.Controller.start = patched_start\n"
            "bridge.main()\n"
        )
        proc = subprocess.Popen(
            [sys.executable, "-W", "always", "-c", program],
            cwd=os.path.dirname(os.path.abspath(__file__)),
            env=self._base_env(port),
            stdout=subprocess.PIPE,
            bufsize=0,
            stderr=subprocess.PIPE,
        )
        client = None
        try:
            self._wait_ready(proc)
            client = socket.create_connection(("127.0.0.1", port), timeout=5)
            code = proc.wait(timeout=5)
            stderr = proc.stderr.read().decode(errors="replace")
            self.assertEqual(code, 0, stderr)
            self.assertNotIn("Traceback", stderr)
            self.assertNotIn("AssertionError", stderr)
            self.assertNotIn("_detach", stderr)
            self.assertNotIn("ResourceWarning", stderr)
        finally:
            if client is not None:
                client.close()
            if proc.poll() is None:
                proc.kill()
                proc.wait()
            proc.stdout.close()
            proc.stderr.close()

    def test_a_stdout_that_is_full_from_the_start_does_not_outlive_a_stop(self):
        port = self._free_port()
        env = self._base_env(port)
        env["BRIDGE_SHUTDOWN_TIMEOUT"] = "0.5"
        r_fd, w_fd = os.pipe()
        os.set_blocking(w_fd, False)
        for filler in (b"x" * 65536, b"x"):
            try:
                while True:
                    os.write(w_fd, filler)
            except BlockingIOError:
                pass
        os.set_blocking(w_fd, True)
        proc = subprocess.Popen(
            [sys.executable, os.path.join(os.path.dirname(os.path.abspath(__file__)), "bridge.py")],
            env=env,
            stdout=w_fd,
            stderr=subprocess.DEVNULL,
        )
        os.close(w_fd)
        try:
            until = time.monotonic() + 15
            while True:
                try:
                    socket.create_connection(("127.0.0.1", port), timeout=1).close()
                    break
                except OSError:
                    self.assertLess(time.monotonic(), until, "the bridge never listened")
                    time.sleep(0.05)
            time.sleep(0.2)  # now it hangs in the line that says it listens
            proc.send_signal(signal.SIGTERM)
            self.assertEqual(proc.wait(timeout=5), 1)
        finally:
            if proc.poll() is None:
                proc.kill()
                proc.wait()
            os.close(r_fd)

    def test_full_stdout_pipe_still_arms_deadline_and_second_signal(self):
        cases = (
            ("deadline", "0.5", 3.0, False),
            ("second_signal", "10.0", 2.0, True),
        )
        for label, shutdown_timeout, wait_timeout, send_second in cases:
            with self.subTest(case=label):
                port = self._free_port()
                env = self._base_env(port)
                env["BRIDGE_SHUTDOWN_TIMEOUT"] = shutdown_timeout
                r_fd, w_fd = os.pipe()
                proc = None
                try:
                    proc = subprocess.Popen(
                        [sys.executable, os.path.join(os.path.dirname(os.path.abspath(__file__)), "bridge.py")],
                        env=env,
                        stdout=w_fd,
                        stderr=subprocess.PIPE,
                    )
                    deadline = time.monotonic() + 15
                    buf = b""
                    while b"mail-bridge listening on " not in buf:
                        remaining = deadline - time.monotonic()
                        if remaining <= 0:
                            self.fail("timed out waiting for ready line")
                        ready, _, _ = select.select([r_fd], [], [], remaining)
                        if not ready:
                            self.fail("timed out waiting for ready line")
                        chunk = os.read(r_fd, 4096)
                        if not chunk:
                            self.fail(f"exited early code={proc.poll()}")
                        buf += chunk
                    os.set_blocking(w_fd, False)
                    filler = b"x" * 65536
                    while True:
                        try:
                            os.write(w_fd, filler)
                        except BlockingIOError:
                            break
                    while True:
                        try:
                            os.write(w_fd, b"x")
                        except BlockingIOError:
                            break
                    os.set_blocking(w_fd, True)
                    os.close(w_fd)
                    w_fd = -1
                    t0 = time.monotonic()
                    proc.send_signal(signal.SIGTERM)
                    if send_second:
                        time.sleep(0.15)
                        proc.send_signal(signal.SIGTERM)
                    code = proc.wait(timeout=wait_timeout)
                    elapsed = time.monotonic() - t0
                    self.assertNotEqual(code, 0)
                    if send_second:
                        self.assertLess(elapsed, 1.5)
                    else:
                        self.assertGreaterEqual(elapsed, 0.35)
                        self.assertLess(elapsed, 1.5)
                finally:
                    if proc is not None:
                        if proc.poll() is None:
                            proc.kill()
                            proc.wait()
                        proc.stderr.close()
                    if w_fd != -1:
                        os.close(w_fd)
                    os.close(r_fd)

    def test_stalled_getaddrinfo_bounded_at_interpreter_exit(self):
        port = self._free_port()
        env = self._base_env(port)
        env["BRIDGE_HTTP_TIMEOUT"] = "0.2"
        env["BRIDGE_SHUTDOWN_TIMEOUT"] = "0.6"
        program = (
            "import socket, time, bridge\n"
            "orig_gai = socket.getaddrinfo\n"
            "def stalled_gai(host, port_arg, *a, **kw):\n"
            "    if host in ('stalled.example', b'stalled.example'):\n"
            "        print('IN_STALLED_GAI', flush=True)\n"
            "        time.sleep(60)\n"
            "    return orig_gai(host, port_arg, *a, **kw)\n"
            "socket.getaddrinfo = stalled_gai\n"
            "async def fake_send(client, m):\n"
            "    r = await client.post('http://stalled.example:80/send', json=m)\n"
            "    return (r.status_code == 200, f'fake {r.status_code}')\n"
            "bridge.RELAY_REGISTRY['resend'] = (fake_send, 'fictional-key')\n"
            "bridge.main()\n"
        )
        proc = subprocess.Popen(
            [sys.executable, "-c", program],
            cwd=os.path.dirname(os.path.abspath(__file__)),
            env=env,
            stdout=subprocess.PIPE,
            bufsize=0,
            stderr=subprocess.PIPE,
        )
        sock = None
        try:
            self._wait_ready(proc)
            sock = socket.create_connection(("127.0.0.1", port), timeout=5)
            self._send_smtp_data(sock)
            self._read_line_until(proc, b"IN_STALLED_GAI", timeout=5)
            t0 = time.monotonic()
            proc.send_signal(signal.SIGTERM)
            code = proc.wait(timeout=3)
            elapsed = time.monotonic() - t0
            stderr = proc.stderr.read().decode(errors="replace")
            self.assertNotEqual(code, 0, stderr)
            self.assertGreaterEqual(elapsed, 0.4)
            self.assertLess(elapsed, 2.0)
            self.assertNotIn("Traceback", stderr)
        finally:
            if sock is not None:
                sock.close()
            if proc.poll() is None:
                proc.kill()
                proc.wait()
            proc.stdout.close()
            proc.stderr.close()


if __name__ == "__main__":
    unittest.main(verbosity=2)
