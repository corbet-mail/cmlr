# cmlr

Two small mail glue daemons for a self-hosted mail server:

- `outbound-bridge/`: SMTP in, HTTP provider API out, with an ordered failover chain (Python; httpx, aiosmtpd).
- `inbound-bridge/`: HTTP in, LMTP to the local mail server (Python, stdlib only).

Sending outbound mail through a pool of HTTP providers is a deliberate choice, not a workaround
for a host that cannot reach SMTP. Even when a server could deliver over SMTP itself, routing
through the pool keeps the server's own address hidden (providers send from theirs and messages
are rebuilt for their HTTP APIs without `Received` lines), avoids depending on a single provider
by trying an ordered chain on refusal or failure, lets particular receivers use the provider
that reaches them best, and allows adding a provider without the mail server knowing.

Each directory has its own offline unit tests (`test_bridge.py`).

Deployed through [nixmail-corbet-ch](https://forge.corbet.ch/corbet-nix/nixmail-corbet-ch),
which owns the NixOS modules and consumes this repo as a flake input. The history of both
directories was extracted from that repository.

Licence: `LGPL-3.0-only WITH LGPL-3.0-linking-exception`; see `LICENSE`.

```
nix flake check   # runs both unit suites
nix build .#outbound-bridge
```
