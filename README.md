# cmlr

Two small mail glue daemons for a self-hosted mail server on an IPv6-only host:

- `outbound-bridge/`: SMTP in, HTTP provider API out, with an ordered failover chain (Python; httpx, aiosmtpd).
- `inbound-bridge/`: HTTP in, LMTP to the local mail server (Python, stdlib only).

Each directory has its own offline unit tests (`test_bridge.py`).

Deployed through [nixmail-corbet-ch](https://forge.corbet.ch/corbet-nix/nixmail-corbet-ch),
which owns the NixOS modules and consumes this repo as a flake input. The history of both
directories was extracted from that repository.

Licence: MIT (see `LICENSE`).

```
nix flake check   # runs both unit suites
nix build .#outbound-bridge
```
