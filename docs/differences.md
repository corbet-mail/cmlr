# Where the Rust programs answer differently from the Python ones

Settings, exit codes and replies are the same, and the tests compare both, except as listed here. Being the same is no
reason to keep a fault: where the Python programs lose mail, send it to the wrong place or take an answer for what it
is not, the Rust ones do better on purpose.

## Who counts as accepted (outbound)

| Case | Python | Rust |
|---|---|---|
| a provider's 2xx without what its documentation calls success (an id, a count, its error code, each of the right type) | mostly `250` | next provider |
| a provider refuses or suppresses some recipients | `250` for all, the others are lost | those alone go to the next provider; who was accepted is not sent to again |
| an answer that reports a failure without saying whose | `250` for all | counts for nobody: twice is better than never |
| the mail server offers a message again that some recipients already have | sent to everybody | only the rest is asked for, until two days after the message was last offered; kept in memory by digest, so a restart forgets it |
| Postmark's `200` "Message accepted, but delivery may be delayed.", which has no `ErrorCode` | `250` | the same: accepted |
| a hidden recipient | in `bcc` of one request | a request of their own, as its `to` |
| every recipient hidden | one of them, or the sender, is shown as `to`; the sender gets a copy that is not in the envelope | nobody is shown and nobody else gets it |
| a message with a Message-ID sent to Resend twice | twice | the same `Idempotency-Key`. Brevo documents its key for batch sends only; none is sent to it |
| a provider named twice in `BRIDGE_RELAY_CHAIN` | asked twice | once |
| an invitation or an inline picture, and a provider that cannot carry it (Brevo: both, MailerSend: invitations) | left out of the request | that provider is passed over; if none of the chain can, the part goes as a file |
| a display name with a comma, quote or bracket | written as it is | quoted |

A recipient that every provider refuses keeps the whole transaction unanswered (`451`): the mail server returns it to
the sender after its retries, although the others have the mail.

## Content

| Case | Python | Rust |
|---|---|---|
| a message that cannot be taken apart: nested deeper than 150, more than 10,000 parts or 100,000 header lines, its multipart not split by the boundary it names, or nothing found in it although it is not empty | `(no text body)`, a part lost, or deferred until the mail server gives up | attached whole as `original-message.eml`, without its `Bcc` and `Resent-Bcc` lines, and with a line that says so |
| a message whose text is empty and has no HTML, such as one with a subject alone | no body in the request, which providers refuse: deferred until the mail server gives up | a line break as the text |
| a part inside that is not split, or a text in a character set nobody knows | lost, or deferred | attached as a file, with a line that says so |
| parts the reader drops (a file inside rich text, further text parts, an only part that is no readable text) | lost | sent along as files |
| a delivery report | its first block of fields, still transfer encoded | whole and decoded |
| the sender or Reply-To is not written as `local@domain`, or the From field names more than one mailbox | any word is taken | no sender (`550`), no Reply-To |
| what is shown in To and Cc | also an address inside a quoted name | only a mailbox written as an address |
| two addresses that differ in what only full case folding joins (`ß` and `ss`) | the same | two: the one rule is lower case |
| control characters in the subject or a display name | passed on | a space |
| the rare sets of several bytes Python has and no table here does (`iso-2022-jp-1`, `-2`, `-3`, `-ext` and `-2004`, `shift_jis_2004`, `shift_jisx0213`, `euc_jis_2004`, `euc_jisx0213`, `johab`) | read | the text goes along as a file; in a header its bytes are read as UTF-8 |
| `shift_jis` bytes `81 60`; `iso-8859-9` byte `80` | U+301C; U+0080 | U+FF5E; the euro sign (the tables of the web, which stay) |
| a byte a set leaves undefined | the replacement character | the same, or the control character the web gives it under that name |

## SMTP (outbound)

| Case | Python | Rust |
|---|---|---|
| `RCPT` that is not one mailbox `local@domain`, quotes around the local part only: `<Joe Doe@example.com>`, quotes or a comma in the domain, an address literal | some are accepted and rewritten | `553` |
| a message at the size limit with lines that start with a dot | `552`: the dots added for transport count | accepted |

## HTTP and LMTP (inbound)

| Case | Python | Rust |
|---|---|---|
| more than one recipient, or `X-Rcpt-To` or `X-Mail-From` given twice | delivers to several, or takes the first | `400`, nothing delivered |
| `Transfer-Encoding`, no or several `Content-Length`, a header line without a colon, folded, with a space in its name or a bare CR | read somehow | `400` |
| an LMTP reply cut short, misformed, with changing codes, or a code that does not belong to its step | partly taken as stored or refused | `421` |
| the request body is cut short | delivers what arrived | `421` |
| no room to keep the message on disk | held in memory, or the connection breaks | `421` |
| after the message is stored | waits for the answer to `QUIT` | answers at once |

## Settings refused at the start

A setting that is not what it says ends the program (exit 1) with its name: numbers are digits alone (no `_`), ports
from 1 to 65535, seconds above 0 and up to 3600, switches one of `1 true yes on 0 false no off`, sizes up to 1 GiB,
`INBOUND_BRIDGE_ALLOWED_CLIENTS` addresses, `INBOUND_BRIDGE_BACK_URL` an `http(s)` address with a secret beside it.
Python takes some of these as something else, or fails at the first mail. The NAT64 resolvers are read only when a
provider that needs them can be asked.

## Limits the Python programs do not have

| Case | Rust |
|---|---|
| outbound: the 50th recipient of one message | `452 4.5.3`; the sender offers it in another transaction |
| outbound: more than ten visible copies for MailerSend | the next provider, without asking MailerSend |
| outbound: many large messages at once | `451 4.3.2 busy` |
| more than 64 connections at once | outbound `421 4.3.2`, inbound `421` |
| outbound: a provider's answer over 256 KiB, or longer than three timeouts | as no answer: next provider |
| inbound: an idle connection, or headers, over 60 seconds; a body over 11 minutes | cut |
| inbound: an LMTP server that says more than 64 KiB, or takes more than three timeouts for one delivery | `421` |
| inbound: a message whose header section is over 2 MiB | `550` |
| inbound: HTTP headers over 256 KiB or more than 100 lines | `431` (Python refuses the hundredth line) |

## Start and connections

| Case | Python | Rust |
|---|---|---|
| outbound: no certificate authorities on the system | takes those its HTTP library brings | does not start, exit 1 |
| outbound: `SSL_CERT_FILE` and `SSL_CERT_DIR` both set | the file alone | both are read |
| outbound: `BRIDGE_HOST=::` | IPv6 connections only | IPv4 ones too, judged by their IPv4 address |
| outbound: a NAT64 resolver answers without an AAAA record | gives up (`dnspython`) | asks the next one |
| outbound: a connection to a synthesized address | through `HTTPS_PROXY` if set | direct |
| outbound: NAT64 in the packaged Python image, which has no `dnspython` | calls to SMTP2GO and Postmark fail before they are sent, and another provider takes the mail | they are sent: with the swap, mail takes another route |
| inbound: the back signal is answered with a redirect | follows it | a failure; the head of a `2xx` counts as sent |
| `--probe` | no such argument: starts the program | exits 0 or 1 |

## Routing

Python sends a domain whose MX points at Microsoft to the routing provider first, when `dnspython` is installed. Rust
knows the fixed list of Microsoft's consumer domains only.

## What is shown

- Greeting `220 <host> cmlr ESMTP`; HTTP answers carry `Server: cmlr`; providers see the user agent
  `cmlr-outbound-bridge/<version>`. Error bodies and headers of the HTTP answers differ.
- The static binaries take the host's name in the greeting from `/etc/hosts` and DNS only, so it can differ from what
  Python reports on the same machine.
- The log has no words of others: of a provider its status, of a mail server the step and the code, of the pause file
  that it is garbled, of addresses the domains. The Python outbound bridge's SMTP library logs every command, sender
  and recipient addresses included, at the default level.
- A log line that cannot be written is dropped; delivery and stopping never wait for the log.

## Exit code

A stop while a name lookup hangs, or while nobody reads the log, ends with 0; Python ends with 1.
