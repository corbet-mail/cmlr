# Settings

## Readiness

`cmlr-outbound-bridge --probe` and `cmlr-inbound-bridge --probe` ask the running program on its own listening address,
read from the same variables: the outbound bridge must greet as an SMTP server, the inbound bridge must answer an HTTP
request. They exit 0 or 1 within two seconds; a program that is stuck does not answer.

## Outbound bridge

| Variable | Default | Meaning |
|---|---|---|
| `BRIDGE_HOST`, `BRIDGE_PORT` | `127.0.0.1`, `2525` | SMTP listener |
| `BRIDGE_ALLOWED_CLIENTS` | empty (loopback only) | addresses or networks that may submit |
| `BRIDGE_HTTP_TIMEOUT` | `30` | seconds for connecting, for sending a request and for the answer, each |
| `BRIDGE_SHUTDOWN_TIMEOUT` | `35` | seconds a stop may take; keep it above the timeout, and the platform's grace period above it |
| `BRIDGE_MAX_MESSAGE_SIZE` | `26214400` | bytes |
| `BRIDGE_RELAY_CHAIN` | `brevo,resend,mailersend,smtp2go` | providers in the order they are tried |
| `BRIDGE_MS_ROUTING_ENABLE` | `true` | mail to Microsoft consumer domains takes the relay below first |
| `BRIDGE_MS_ROUTING_RELAY` | `postmark` | |
| `BRIDGE_NAT64_RESOLVERS` | three public ones | resolvers that synthesize addresses for providers without IPv6; set it empty to switch that off |
| `BRIDGE_LOG_LEVEL` | `INFO` | |
| `BREVO_API_KEY`, `RESEND_API_KEY`, `MAILERSEND_API_KEY`, `SMTP2GO_API_KEY`, `POSTMARK_API_KEY` | | a provider without a key is left out |
| `HTTPS_PROXY`, `NO_PROXY` | | as usual |
| `SSL_CERT_FILE`, `SSL_CERT_DIR` | the system's | the certificate authorities. The program does not start (exit 1) without any: an image needs them (`cacert`) and, unless they lie at the usual place, `SSL_CERT_FILE` naming the bundle |

A provider that answers late or breaks off may already have accepted the message; the next provider is asked all the
same, because a mail that arrives twice is better than one that does not arrive.

### Stopping

On SIGTERM or SIGINT the bridge stops listening and cuts every connection that has not sent a whole message. A message
that is in is finished: a provider already being sent to may answer, and the sender hears 250 if it accepted. No
further provider is asked; such a message is answered `421 4.3.2` and stays with the sender. The program ends with 0
when nothing is left, with 1 after `BRIDGE_SHUTDOWN_TIMEOUT`, and at once at a second signal (143 or 130). The inbound
bridge ends at once with 0: a delivery it had not answered is offered again.

### Memory

The release binaries (static, musl) give the memory of a finished message back by themselves. A build against glibc
keeps it per thread; start the outbound bridge of such a build with `MALLOC_MMAP_THRESHOLD_=131072`.

### Recipients

A provider is given as `to` and `cc` only the envelope recipients that the message's To and Cc headers name; every
other one goes into `bcc`. With only Cc recipients visible they are the `to`; with one hidden recipient alone it is the
`to`; with several hidden ones alone the sender is the `to`. One transaction takes 49 recipients and answers the
next `452 4.5.3`, so that the sender hands the rest over separately. MailerSend takes at most 10 in `cc` and in `bcc`;
beyond that the next provider is asked.

### Memory

The outbound bridge bounds how many bytes of messages are in work at once, by the size a sender announces with `SIZE`.
Messages over 1 MiB share one message at `BRIDGE_MAX_MESSAGE_SIZE` between them, in the order they came; smaller ones
have 8 MiB of their own beside that and do not wait for large ones. A message that finds no room within 30 seconds is
answered `451 4.3.2` before its data is sent, so the sender keeps it and offers it again. A sender that announces no
size is counted as it goes, and one past 1 MiB takes the whole share for large messages. With the default limit the
process stays under 150 MiB; a higher limit raises that by about three times the difference. A message of more
than 10,000 parts or 100,000 header lines is put off with `451 4.3.0`: each costs many times what it takes in the message.

## Inbound bridge

| Variable | Default | Meaning |
|---|---|---|
| `INBOUND_BRIDGE_HOST`, `INBOUND_BRIDGE_PORT` | `127.0.0.1`, `2526` | HTTP listener |
| `INBOUND_BRIDGE_SECRET` | | bearer token the sender must present; without it the bridge does not start |
| `INBOUND_BRIDGE_ALLOW_UNAUTHENTICATED` | `false` | start without a token |
| `INBOUND_BRIDGE_ALLOWED_CLIENTS` | empty (any) | addresses that may post |
| `INBOUND_BRIDGE_MAX_SIZE` | `67108864` | bytes |
| `INBOUND_BRIDGE_LMTP_TIMEOUT` | `60` | seconds per LMTP operation |
| `INBOUND_BRIDGE_PAUSE_FILE` | empty (off) | delivery runs only while this file says `false` |
| `INBOUND_BRIDGE_BACK_URL` | empty (off) | posted to when delivery resumes |
| `INBOUND_BRIDGE_LOG_LEVEL` | `INFO` | |
| `LMTP_HOST`, `LMTP_PORT`, `LMTP_LHLO_NAME` | `127.0.0.1`, `24`, the host's name | the mail server |
