use serde_json::{Value, json};

use crate::resources::validate_namespace;

pub const LOG_EXCERPT_LIMIT: usize = 4;
pub const LOG_EXCERPT_BYTES: usize = 240;

#[derive(Default)]
pub struct LogEvidenceRedactor {
    in_pem: bool,
    after_credential: bool,
}

impl LogEvidenceRedactor {
    pub fn is_sensitive(&mut self, line: &str) -> bool {
        let lower = line.to_ascii_lowercase();
        let begin = lower.rfind("-----begin ");
        let end = lower.rfind("-----end ");
        let pem = self.in_pem || begin.is_some() || end.is_some();
        if begin.is_some() || end.is_some() {
            self.in_pem = begin > end;
        }
        let credential = [
            "authorization",
            "auth:",
            "auth=",
            "bearer",
            "password",
            "passwd",
            "passphrase",
            "pwd",
            "secret",
            "credential",
            "token",
            "api_key",
            "apikey",
            "api-key",
            "private_key",
            "privatekey",
            "private-key",
            "cookie",
            "access_key",
            "accesskey",
            "access-key",
        ]
        .iter()
        .any(|field| lower.contains(field));
        let message = line.split_once(' ').map_or(line, |(prefix, suffix)| {
            if prefix.contains('T') && prefix.ends_with('Z') {
                suffix
            } else {
                line
            }
        });
        let continued = self.after_credential && message.starts_with(char::is_whitespace);
        self.after_credential = continued || credential;
        pem || credential
            || continued
            || lower.contains("[line truncated]")
            || lower.contains('\\')
            || (line.contains("://") && line.contains('@'))
            || line.chars().any(|c| {
                c.is_control()
                    || matches!(c, '\u{061c}' | '\u{200b}'..='\u{200f}'
                    | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{feff}' | '\u{fffd}')
            })
            || line
                .split(|c: char| {
                    !c.is_ascii_alphanumeric() && !matches!(c, '+' | '/' | '=' | '-' | '_')
                })
                .any(|part| part.len() >= 40)
    }
}

pub struct RedactedLogExcerpt {
    sequence: usize,
    container: String,
    previous: bool,
    text: String,
}

impl RedactedLogExcerpt {
    pub fn new(
        sequence: usize,
        container: &str,
        previous: bool,
        line: &str,
        sensitive: bool,
    ) -> Option<Self> {
        validate_namespace(container).ok()?;
        let text = if sensitive || LogEvidenceRedactor::default().is_sensitive(line) {
            "[redacted]"
        } else if line.len() > LOG_EXCERPT_BYTES {
            "[omitted: line exceeds excerpt limit]"
        } else {
            line
        };
        Some(Self {
            sequence,
            container: container.into(),
            previous,
            text: text.into(),
        })
    }

    pub(super) fn entry(&self) -> (String, Value) {
        let id = format!("log-{}", self.sequence);
        let value =
            json!({"id":id,"container":self.container,"previous":self.previous,"text":self.text});
        (id, value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_credential_fields_controls_and_pem_across_lines() {
        let mut scanner = LogEvidenceRedactor::default();
        for line in [
            "Authorization: Basic sample",
            "2026-11-30T12:00:00Z   folded header contents",
            "BeArEr sample",
            r#"{"password":"sample"}"#,
            "access_key=sample",
            "api-key: sample",
            "cookie: sample",
            "bad\x1b[32m",
            "hidden\u{202e}text",
            " [line truncated]",
            "-----BEGIN PRIVATE KEY-----",
            "short encoded body",
            "-----END PRIVATE KEY-----",
            "VGhpcyBpcyBhIHN5bnRoZXRpYyBsb25nIGVuY29kZWQgc3RyaW5n",
        ] {
            let excerpt =
                RedactedLogExcerpt::new(7, "sidecar", true, line, scanner.is_sensitive(line))
                    .unwrap();
            let (id, value) = excerpt.entry();
            assert_eq!(id, "log-7");
            assert_eq!(value["text"], "[redacted]", "{line:?}");
            assert_eq!(value["container"], "sidecar");
            assert_eq!(value["previous"], true);
        }
        let safe = "2026-11-30T12:00:00Z connection failed";
        assert!(!scanner.is_sensitive(safe));
        assert_eq!(
            RedactedLogExcerpt::new(8, "main", false, safe, false)
                .unwrap()
                .entry()
                .1["text"],
            safe
        );
        assert_eq!(
            RedactedLogExcerpt::new(9, "main", false, &"🦀".repeat(61), false)
                .unwrap()
                .entry()
                .1["text"],
            "[omitted: line exceeds excerpt limit]"
        );
    }
}
