//! Messages several test programs send.

pub const MESSAGE: &[u8] = b"From: Sender <s@example.com>\r\nTo: Recipient <r@example.net>\r\nSubject: test\r\n\r\nbody\r\n";

pub const REPLY: &[u8] = b"From: Alice <alice@example.org>\r\n\
To: Bob <bob@example.net>\r\n\
Subject: Re: planning\r\n\
Message-ID: <reply-2@example.org>\r\n\
In-Reply-To: <msg-1@example.net>\r\n\
References: <msg-0@example.net>\r\n <msg-1@example.net>\r\n\
\r\nSounds good.\r\n";

/// A message from Alice with these header lines.
pub fn addressed(headers: &[&str]) -> Vec<u8> {
    let mut out = "From: Alice <alice@example.org>\r\n".to_string();
    for header in headers {
        out.push_str(header);
        out.push_str("\r\n");
    }
    out.push_str("Subject: hi\r\n\r\nhi\r\n");
    out.into_bytes()
}

/// The shape of a calendar mail as a mail server sends it: mixed[related[alternative[plain, html, calendar], inline
/// image], the .ics file]. Returned with the calendar's bytes.
pub fn calendar_mail(method: &str, method_in_type: bool) -> (Vec<u8>, Vec<u8>) {
    let ics = format!(
        "BEGIN:VCALENDAR\r\nMETHOD:{method}\r\nBEGIN:VEVENT\r\nUID:ev-1@example.org\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n"
    );
    let parameter = if method_in_type {
        format!("; method={method}")
    } else {
        String::new()
    };
    let encoded = cmlr::mime::decode::encode_base64(ics.as_bytes());
    let raw = format!(
        "From: Alice <alice@example.org>\r\n\
To: Bob <bob@example.net>\r\n\
Subject: Accepted: planning\r\n\
Message-ID: <reply-3@example.org>\r\n\
MIME-Version: 1.0\r\n\
Content-Type: multipart/mixed; boundary=\"mixed\"\r\n\r\n\
--mixed\r\nContent-Type: multipart/related; boundary=\"related\"\r\n\r\n\
--related\r\nContent-Type: multipart/alternative; boundary=\"alt\"\r\n\r\n\
--alt\r\nContent-Type: text/plain; charset=utf-8\r\n\r\nAlice has accepted.\r\n\
--alt\r\nContent-Type: text/html; charset=utf-8\r\n\r\n<p><img src=\"cid:logo@example.org\"> Alice has accepted.</p>\r\n\
--alt\r\nContent-Type: text/calendar; charset=utf-8{parameter}\r\nContent-Transfer-Encoding: 7bit\r\n\r\n{ics}\
--alt--\r\n\
--related\r\nContent-Type: image/png\r\nContent-ID: <logo@example.org>\r\nContent-Disposition: inline\r\n\
Content-Transfer-Encoding: base64\r\n\r\niVBORw0KGgo=\r\n\
--related--\r\n\
--mixed\r\nContent-Type: application/ics; name=\"event.ics\"\r\n\
Content-Disposition: attachment; filename=\"event.ics\"\r\nContent-Transfer-Encoding: base64\r\n\r\n{encoded}\r\n\
--mixed--\r\n"
    );
    (raw.into_bytes(), ics.into_bytes())
}
