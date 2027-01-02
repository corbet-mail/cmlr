# cmlr

<!-- ccid:security:begin (rendered by ccid render; do not edit by hand) -->
**Security and dependencies:** watched by Renovate (with OSV vulnerability alerts); an update is merged only when its tests pass. See the [security policy](SECURITY.md).
<!-- ccid:security:end -->

Two small mail glue daemons for a self-hosted mail server:

- `cmlr-outbound-bridge`: SMTP in, HTTP provider API out, with an ordered failover chain (Brevo, Resend, MailerSend,
  SMTP2GO, Postmark).
- `cmlr-inbound-bridge`: HTTP in, LMTP to the local mail server.

Neither keeps a queue: a message stays with the sender until the next hop has answered for it.

A mail that arrives twice is better than one that never arrives. After an answer that is unclear (late, cut off, not
what the provider's documentation calls success) the outbound bridge asks the next provider, although the first may
have accepted the message. Only a clear success counts, recipient by recipient.

Each is here twice while deployments switch: the Rust programs (`src/outbound/`, `src/inbound/`), which take the same
settings, and the Python programs they replace (`outbound-bridge/`, `inbound-bridge/`).

Sending outbound mail through a pool of HTTP providers is a deliberate choice, not a workaround for a host that cannot
reach SMTP. Even when a server could deliver over SMTP itself, routing through the pool keeps the server's own address
hidden (providers send from theirs and messages are rebuilt for their HTTP APIs without `Received` lines), avoids
depending on a single provider by trying an ordered chain on refusal or failure, lets particular receivers use the
provider that reaches them best, and allows adding a provider without the mail server knowing.

## Example

```
cargo build --release
INBOUND_BRIDGE_SECRET=example-token target/release/cmlr-inbound-bridge &

printf 'From: a@example.org\r\nSubject: hello\r\n\r\nhi\r\n' | curl -i --data-binary @- \
  -H 'Authorization: Bearer example-token' -H 'X-Mail-From: a@example.org' -H 'X-Rcpt-To: b@example.org' \
  http://127.0.0.1:2526/
```

With a mail server's LMTP listener on port 24 (`LMTP_HOST`, `LMTP_PORT`) the answer is `200`; without one it is `421`,
and the sender offers the message again.

The outbound bridge needs the key of at least one provider, for example `RESEND_API_KEY`, and then takes mail on
`127.0.0.1:2525` from loopback only.

## Settings

Environment variables, listed in [docs/settings.md](docs/settings.md).

## Deployment and releases

Deployed through [nixmail](https://git.corbet.ch/corbet-nix/nixmail), which owns the NixOS modules. It consumes the
Python programs of this repository as a flake input (`nix build .#outbound-bridge`); their history was extracted from
that repository.

A pushed version tag publishes one static x86_64 Linux binary of each Rust program with `SHA256SUMS`
(`scripts/release.sh`). The binaries read the system's certificate authorities; in an image without the usual files, set
`SSL_CERT_FILE`.

## Tests

```
cargo test                                   # against fake providers and a fake mail server
CMLR_STALWART=/path/to/stalwart CMLR_STALWART_CLI=/path/to/stalwart-cli cargo test   # also a real, throwaway one
cargo test -- --ignored                      # the five-minute session limit
```

With `CMLR_PYTHON` naming a Python that has `httpx` and `aiosmtpd`, the cases run against the Python programs too and
both must answer alike where no difference is named; [docs/cases.md](docs/cases.md) says where each case of the Python programs' own tests is in
Rust, and [docs/differences.md](docs/differences.md) where the answers are not the same. The Python programs' own
tests and their Nix packages: `nix flake check`.

A test that needs a variable which is not set prints `SKIPPED` and passes.

Licence: `LGPL-3.0-only WITH LGPL-3.0-linking-exception`; see `LICENSE`.
