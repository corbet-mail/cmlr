# Where the Rust programs answer differently from the Python ones

Settings, exit codes and replies are the same, and the tests compare both, except as listed here.

## Mail kept with the sender instead of answered as done

| Case | Python | Rust |
|---|---|---|
| inbound: some recipients stored, one deferred | `200`; the deferred copy is lost | `421`; the stored copies arrive again |
| inbound: an answer to the message that is no 2xx, 4xx or 5xx | `200` | `421` |
| inbound: the request body is cut short | delivers what arrived | `421` |
| outbound: MailerSend accepts but every recipient is suppressed | `250` | next provider |

## Content

| Case | Python | Rust |
|---|---|---|
| parts the reader drops or gives up on (a file inside rich text, further text parts, an only part that is no readable text, an unknown charset) | lost, or deferred until the mail server gives up | sent along as files |
| a delivery report | its first block of fields, still transfer encoded | whole and decoded |
| the rare sets of several bytes Python has and no table here does (`iso-2022-jp-1`, `-2`, `-3`, `-ext` and `-2004`, `shift_jis_2004`, `shift_jisx0213`, `euc_jis_2004`, `euc_jisx0213`, `johab`) | read | the text goes along as a file; in a header its bytes are read as UTF-8 |
| a byte a set leaves undefined | the replacement character | the same, or the control character the web gives it under that name |

## Limits the Python programs do not have

| Case | Rust |
|---|---|
| outbound: the 50th recipient of one message | `452 4.5.3`; the sender offers it in another transaction |
| outbound: more than ten hidden recipients for MailerSend | the next provider, without asking MailerSend |
| outbound: many large messages at once | `451 4.3.2 busy` |
| outbound: more than 10,000 parts or 100,000 header lines | `451 4.3.0` |
| inbound: a message whose header section is over 2 MiB | `550` |

## Start and connections

| Case | Python | Rust |
|---|---|---|
| outbound: no certificate authorities on the system | takes those its HTTP library brings | does not start, exit 1 |
| outbound: `BRIDGE_HOST=::` | IPv6 connections only | IPv4 ones too, judged by their IPv4 address |
| outbound: a NAT64 resolver answers without an AAAA record | gives up (`dnspython`) | asks the next one |

## Routing

Python sends a domain whose MX points at Microsoft to the routing provider first, when `dnspython` is installed. Rust
knows the fixed list of Microsoft's consumer domains only.

## What is shown

- Greeting `220 <host> cmlr ESMTP`; HTTP answers carry `Server: cmlr`; providers see the user agent
  `cmlr-outbound-bridge/<version>`.
- The static binaries take the host's name in the greeting from `/etc/hosts` and DNS only, so it can differ from what
  Python reports on the same machine.
- The Python outbound bridge's SMTP library logs every command, sender and recipient addresses included, at the default
  level. Rust logs domains only, and its lines for the library's events do not exist.
- Inbound: a line `refused <n> of <m> recipients` when some were refused and some stored.

## Exit code

A stop while a name lookup hangs ends with 0; Python ends with 1.
