// Gmail can keep the Sent representation when APPEND delivers that same message back to INBOX.
use crate::gmail::{MAX_TRACE_BYTES, TRACE_FIELDS, original_message_id};
use base64::{Engine, engine::general_purpose::STANDARD};
use std::collections::BTreeMap;

struct Authored<'a> {
    headers: BTreeMap<String, Vec<u8>>,
    body: &'a [u8],
}

fn transport(name: &str) -> bool {
    TRACE_FIELDS
        .iter()
        .any(|n| n.eq_ignore_ascii_case(name.as_bytes()))
        || matches!(
            name,
            "dkim-signature"
                | "x-google-dkim-signature"
                | "x-gm-message-state"
                | "x-gm-gg"
                | "x-gm-features"
                | "x-naver-esv"
                | "x-session-ip"
        )
}

fn parse(raw: &[u8]) -> Option<Authored<'_>> {
    let end = raw[..raw.len().min(MAX_TRACE_BYTES)]
        .windows(4)
        .position(|w| w == b"\r\n\r\n")?;
    let mut headers = BTreeMap::new();
    let mut previous = None;
    for line in raw[..end + 2].split_inclusive(|b| *b == b'\n') {
        let line = line.strip_suffix(b"\r\n")?;
        if line.iter().any(|b| b.is_ascii_control() && *b != b'\t') {
            return None;
        }
        if matches!(line.first(), Some(b' ' | b'\t')) {
            // Preserve folding exactly within an authored field.
            if let Some(name) = previous.as_ref()? {
                let value: &mut Vec<u8> = headers.get_mut(name)?;
                value.extend_from_slice(b"\r\n");
                value.extend_from_slice(line);
            }
            continue;
        }
        let colon = line.iter().position(|b| *b == b':')?;
        let name = std::str::from_utf8(&line[..colon])
            .ok()?
            .to_ascii_lowercase();
        if name.is_empty()
            || !name.bytes().all(|b| b.is_ascii_graphic())
            || name == "x-postnaru-operation"
        {
            return None;
        }
        previous = Some(if transport(&name) {
            None
        } else {
            if headers
                .insert(name.clone(), line[colon + 1..].trim_ascii().to_vec())
                .is_some()
            {
                return None;
            }
            Some(name)
        });
    }
    // Naver can capitalize the UTF-8 charset. Preserve all other MIME parameters, especially boundaries.
    if let Some(content_type) = headers.get_mut("content-type") {
        let mut parts = content_type.splitn_mut(2, |b| *b == b'=');
        if let (Some(prefix), Some(value)) = (parts.next(), parts.next()) {
            let mut fields = prefix.splitn(2, |b| *b == b';');
            if let (Some(media), Some(parameter)) = (fields.next(), fields.next())
                && [b"text/plain".as_slice(), b"text/html"]
                    .iter()
                    .any(|t| media.trim_ascii().eq_ignore_ascii_case(t))
                && parameter.trim_ascii().eq_ignore_ascii_case(b"charset")
                && [b"utf-8".as_slice(), br#""utf-8""#]
                    .iter()
                    .any(|v| value.trim_ascii().eq_ignore_ascii_case(v))
            {
                value.make_ascii_lowercase();
            }
        }
    }
    Some(Authored {
        headers,
        body: &raw[end + 4..],
    })
}

pub(crate) fn from_account(raw: &[u8], account: &str) -> bool {
    let Some(mail) = parse(raw) else { return false };
    let Some(from) = mail.headers.get("from") else {
        return false;
    };
    let account = account.as_bytes();
    from.eq_ignore_ascii_case(account)
        || from
            .strip_suffix(b">")
            .and_then(|v| {
                v.iter()
                    .position(|b| *b == b'<')
                    .map(|i| (&v[..i], &v[i + 1..]))
            })
            .is_some_and(|(name, address)| {
                !name.iter().any(|b| matches!(b, b'>' | b',' | b';'))
                    && address.eq_ignore_ascii_case(account)
            })
}

pub(crate) fn matches(gmail: &[u8], source: &[u8]) -> bool {
    let Some(id) = original_message_id(source) else {
        return false;
    };
    if original_message_id(gmail) != Some(id) {
        return false;
    }
    let (Some(sent), Some(delivered)) = (parse(gmail), parse(source)) else {
        return false;
    };
    if sent.headers != delivered.headers
        || !["from", "date"]
            .iter()
            .all(|n| sent.headers.get(*n).is_some_and(|v| !v.is_empty()))
        || !["to", "cc"]
            .iter()
            .any(|n| sent.headers.get(*n).is_some_and(|v| !v.is_empty()))
    {
        return false;
    }
    if sent.body == delivered.body {
        return true;
    }
    // Only plain inline text may gain one final SMTP line ending. Nested MIME and attachments stay exact.
    let get = |name| {
        sent.headers
            .get(name)
            .map(Vec::as_slice)
            .unwrap_or_default()
    };
    let content = get("content-type");
    let media = content
        .split(|b| *b == b';')
        .next()
        .unwrap_or_default()
        .trim_ascii();
    if !(media.eq_ignore_ascii_case(b"text/plain") || media.eq_ignore_ascii_case(b"text/html"))
        || !get("content-disposition").is_empty()
        || content.split(|b| *b == b';').skip(1).any(|p| {
            !p.split(|b| *b == b'=')
                .next()
                .is_some_and(|n| n.trim_ascii().eq_ignore_ascii_case(b"charset"))
        })
    {
        return false;
    }
    let encoding = get("content-transfer-encoding");
    if encoding.eq_ignore_ascii_case(b"base64") {
        let decode = |b: &[u8]| {
            STANDARD
                .decode(
                    b.iter()
                        .copied()
                        .filter(|b| !matches!(b, b'\r' | b'\n' | b' ' | b'\t'))
                        .collect::<Vec<_>>(),
                )
                .ok()
        };
        return matches!((decode(sent.body), decode(delivered.body)), (Some(a), Some(b)) if a == b || b.strip_suffix(b"\r\n") == Some(a.as_slice()));
    }
    [b"".as_slice(), b"7bit", b"8bit"]
        .iter()
        .any(|e| encoding.eq_ignore_ascii_case(e))
        && delivered.body.strip_suffix(b"\r\n") == Some(sent.body)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gmail::Message;

    fn samples(media: &str, delivered_body: &str) -> (Vec<u8>, Vec<u8>) {
        let from = "From: Sender <synthetic@gmail.com>\r\n";
        let fields = format!(
            "Message-ID: <only@example.invalid>\r\nDate: Mon, 1 Jun 2026 00:00:00 +0000\r\nTo: user@example.invalid\r\nSubject: Receipt\r\nContent-Type: {media}\r\nContent-Transfer-Encoding: base64\r\n"
        );
        (format!("{from}{fields}\r\nY2F0").into_bytes(),
         format!("DKIM-Signature: signature\r\n folded\r\nReceived: trace\r\n{fields}{from}\r\n{delivered_body}").into_bytes())
    }

    #[test]
    fn sent_delivery_accepts_reordered_headers_and_one_final_text_newline() {
        let (sent, delivered) = samples("text/plain; charset=utf-8", "Y2F0DQo=");
        assert!(matches(&sent, &delivered));
        let upper = std::str::from_utf8(&delivered)
            .unwrap()
            .replace("charset=utf-8", "charset=UTF-8");
        assert!(matches(&sent, upper.as_bytes()));
        let other_charset = upper.replace("charset=UTF-8", "charset=us-ascii");
        assert!(!matches(&sent, other_charset.as_bytes()));
        assert!(from_account(&delivered, "synthetic@gmail.com"));
        assert!(!from_account(&delivered, "someone@gmail.com"));
        let mut msg = Message {
            id: "42".into(),
            seen: false,
            sent: false,
            trash: false,
            deleted: false,
            spam: false,
            missing_label: false,
            raw: Some(sent),
        };
        assert!(!msg.matches_source(&delivered));
        msg.sent = true;
        assert!(msg.matches_source(&delivered));
    }

    #[test]
    fn meaningful_differences_and_ambiguous_headers_fail_closed() {
        for (typ, body) in [
            ("text/plain", "Y2F0DQoNCg=="),
            ("text/plain", "Q2F0DQo="),
            ("text/plain", "!"),
            ("application/octet-stream", "Y2F0DQo="),
            ("multipart/mixed; boundary=part", "Y2F0DQo="),
            ("text/plain; name = file.txt", "Y2F0DQo="),
        ] {
            let (s, d) = samples(typ, body);
            assert!(!matches(&s, &d));
        }
        let (s, d) = samples("text/plain", "Y2F0");
        for (a, b) in [
            ("only@", "other@"),
            ("user@", "else@"),
            ("Receipt", "Other"),
            ("Subject:", "X-Authored: yes\r\nSubject:"),
            ("From:", "From: duplicate\r\nFrom:"),
            ("From:", "X-PostNaru-Operation: fabricated\r\nFrom:"),
        ] {
            let changed = std::str::from_utf8(&d).unwrap().replace(a, b);
            assert!(!matches(&s, changed.as_bytes()));
        }
        let (s, d) = samples("multipart/mixed; boundary=part", "Y2F0");
        assert!(matches(&s, &d));
    }
}
