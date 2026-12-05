//! Strict hyperlink validation (`url 2.5.7`) for rendered email bodies.
//!
//! Only `http://`, `https://` (with non-empty host), and `mailto:` are accepted.
//! All other schemes (`file:`, `javascript:`, `data:`, UNC paths, control chars) are rejected.

use url::Url;

/// Validated `mailto:` target ready for an internal composer effect.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MailtoTarget {
    pub to: Vec<String>,
    pub cc: Vec<String>,
    pub bcc: Vec<String>,
    pub subject: Option<String>,
    pub body: Option<String>,
}

/// Safe hyperlink classification returned by [`validate_hyperlink`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ValidatedLink {
    /// Validated `http://` or `https://` URL with non-empty host and zero control characters.
    ExternalHttp(String),
    /// Validated `mailto:` target to route into the internal composer effect.
    Mailto(MailtoTarget),
}

/// Validates a raw hyperlink string from an email body.
///
/// Returns `None` for any disallowed scheme (`file:`, `javascript:`, `data:`, etc.),
/// Windows UNC paths (`\\server\share`), control characters, or malformed URLs.
pub fn validate_hyperlink(raw: &str) -> Option<ValidatedLink> {
    if contains_control_chars(raw) {
        return None;
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.starts_with("\\\\") || trimmed.starts_with("//") {
        return None;
    }

    let parsed = Url::parse(trimmed).ok()?;
    match parsed.scheme() {
        "http" | "https" => {
            let host = parsed.host_str()?;
            if host.is_empty() || contains_control_chars(parsed.as_str()) {
                return None;
            }
            Some(ValidatedLink::ExternalHttp(parsed.into()))
        }
        "mailto" => parse_mailto(&parsed).map(ValidatedLink::Mailto),
        _ => None,
    }
}

fn contains_control_chars(s: &str) -> bool {
    s.chars().any(char::is_control)
}

fn parse_mailto(url: &Url) -> Option<MailtoTarget> {
    let mut to = Vec::new();
    let mut cc = Vec::new();
    let mut bcc = Vec::new();
    let mut subject: Option<String> = None;
    let mut body: Option<String> = None;

    let decoded_path = percent_decode_utf8(url.path())?;
    push_recipients(&decoded_path, &mut to)?;

    if let Some(query) = url.query() {
        for pair in query.split('&') {
            if pair.is_empty() {
                continue;
            }
            let (raw_key, raw_val) = pair.split_once('=').unwrap_or((pair, ""));
            let key = percent_decode_utf8(raw_key)?;
            let value = percent_decode_utf8(raw_val)?;
            let key_lower = key.to_ascii_lowercase();
            let val = value.as_str();
            match key_lower.as_str() {
                "to" => push_recipients(val, &mut to)?,
                "cc" => push_recipients(val, &mut cc)?,
                "bcc" => push_recipients(val, &mut bcc)?,
                "subject" => {
                    let cleaned = sanitize_single_line(val);
                    if !cleaned.is_empty() {
                        subject = Some(cleaned);
                    }
                }
                "body" => {
                    let cleaned = sanitize_multiline(val);
                    if !cleaned.is_empty() {
                        body = Some(cleaned);
                    }
                }
                _ => {}
            }
        }
    }

    if to.is_empty() && cc.is_empty() && bcc.is_empty() && subject.is_none() && body.is_none() {
        return None;
    }

    Some(MailtoTarget {
        to,
        cc,
        bcc,
        subject,
        body,
    })
}

fn push_recipients(raw_list: &str, out: &mut Vec<String>) -> Option<()> {
    for part in raw_list.split(',') {
        let addr = part.trim();
        if addr.is_empty() {
            continue;
        }
        if contains_control_chars(addr)
            || addr.chars().any(char::is_whitespace)
            || !is_plausible_email(addr)
        {
            return None;
        }
        if !out.iter().any(|existing| existing.eq_ignore_ascii_case(addr)) {
            out.push(addr.to_owned());
        }
    }
    Some(())
}

fn is_plausible_email(addr: &str) -> bool {
    let Some((local, domain)) = addr.split_once('@') else {
        return false;
    };
    !local.is_empty() && !domain.is_empty() && !domain.contains('@')
}

fn sanitize_single_line(s: &str) -> String {
    s.chars()
        .filter(|c| !c.is_control())
        .collect::<String>()
        .trim()
        .to_owned()
}

fn sanitize_multiline(s: &str) -> String {
    s.chars()
        .filter(|c| !c.is_control() || matches!(c, '\n' | '\r' | '\t'))
        .collect()
}

fn percent_decode_utf8(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = hex_val(bytes[i + 1])?;
            let lo = hex_val(bytes[i + 2])?;
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_http_and_https_with_host() {
        assert_eq!(
            validate_hyperlink("https://example.com/a?b=1"),
            Some(ValidatedLink::ExternalHttp(
                "https://example.com/a?b=1".to_owned()
            ))
        );
        assert_eq!(
            validate_hyperlink("  http://example.org/path  "),
            Some(ValidatedLink::ExternalHttp(
                "http://example.org/path".to_owned()
            ))
        );
    }

    #[test]
    fn accepts_and_parses_mailto() {
        let link = validate_hyperlink(
            "mailto:alice@example.com,bob@example.com?subject=Hello%20World&cc=carol@example.com&body=Line1%0ALine2",
        );
        assert_eq!(
            link,
            Some(ValidatedLink::Mailto(MailtoTarget {
                to: vec![
                    "alice@example.com".to_owned(),
                    "bob@example.com".to_owned()
                ],
                cc: vec!["carol@example.com".to_owned()],
                bcc: Vec::new(),
                subject: Some("Hello World".to_owned()),
                body: Some("Line1\nLine2".to_owned()),
            }))
        );

        // RFC 6068 preserves literal `+` in query parameters (e.g. plus-addressed emails).
        let plus_link = validate_hyperlink(
            "mailto:?to=alice+tag@example.com&subject=C++%20Guide&body=1+1%3D2",
        );
        assert_eq!(
            plus_link,
            Some(ValidatedLink::Mailto(MailtoTarget {
                to: vec!["alice+tag@example.com".to_owned()],
                cc: Vec::new(),
                bcc: Vec::new(),
                subject: Some("C++ Guide".to_owned()),
                body: Some("1+1=2".to_owned()),
            }))
        );

        // Percent-encoded CRLF in subject is stripped; percent-encoded control chars in recipients reject.
        let crlf_subject = validate_hyperlink(
            "mailto:alice@example.com?subject=Hi%0D%0ABcc:evil@example.com",
        );
        assert_eq!(
            crlf_subject,
            Some(ValidatedLink::Mailto(MailtoTarget {
                to: vec!["alice@example.com".to_owned()],
                cc: Vec::new(),
                bcc: Vec::new(),
                subject: Some("HiBcc:evil@example.com".to_owned()),
                body: None,
            }))
        );
        assert_eq!(validate_hyperlink("mailto:alice%0A@example.com"), None);
        assert_eq!(validate_hyperlink("mailto:alice%00@example.com"), None);
    }

    #[test]
    fn rejects_dangerous_schemes_unc_and_control_chars() {
        let rejected = [
            "",
            "   ",
            "javascript:alert(1)",
            "JAVASCRIPT:alert(1)",
            "file:///C:/Windows/win.ini",
            "data:text/html,<script>alert(1)</script>",
            "vbscript:msgbox(1)",
            r"\\server\share\a.exe",
            "//server/share/a.exe",
            "https://example.com/a\r\nInjected",
            "https://example.com/\0null",
            "http://",
            "https:///",
            "https://:80/no-host",
            "mailto:",
            "mailto:not-an-email",
            "ftp://example.com/file",
        ];
        for raw in rejected {
            assert_eq!(
                validate_hyperlink(raw),
                None,
                "expected link to be rejected: {raw:?}"
            );
        }
    }
}
