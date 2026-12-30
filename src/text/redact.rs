use std::sync::LazyLock;

use secret_redact::{Finding, Redactor};

use crate::text::frontmatter;

/// A scan of one string. `rules` is one id per match, in order
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Redacted {
    pub text: String,
    pub rules: Vec<String>,
}

impl Redacted {
    pub fn count(&self) -> usize {
        self.rules.len()
    }

    pub fn payload(&self, path: &str) -> String {
        event_payload(path, &self.rules)
    }
}

pub fn event_payload(path: &str, rules: &[String]) -> String {
    serde_json::json!({
        "path": path,
        "count": rules.len(),
        "rules": rules,
    })
    .to_string()
}

/// The standard rules of `secret-redact` and the brain token, replacing each secret with
/// `[REDACTED:rule-id]`. The fields of a frontmatter block stay, so a note is read as it was written
pub fn redact(text: &str) -> Redacted {
    static REDACTOR: LazyLock<Redactor> = LazyLock::new(|| {
        Redactor::standard()
            .with_rule("brain-token", r"\b(brain_[0-9a-f]{64})\b")
            .expect("the brain token pattern compiles")
    });
    let found = REDACTOR.scan(text);
    let header = text.len() - frontmatter::body(text).len();
    let mut out = text.to_string();
    for finding in found.iter().rev() {
        out.replace_range(finding.start..finding.end, &cut(text, header, finding));
    }
    Redacted {
        rules: found.iter().map(|one| one.rule.to_string()).collect(),
        text: out,
    }
}

/**
 * What replaces one secret. The private key rule takes any text between its two markers, so a match
 * that opens in the first `header` bytes can hold other fields and the closing fence. Without them
 * the block would end at a later line, and text of the body would be read as fields
 **/
fn cut(text: &str, header: usize, finding: &Finding) -> String {
    let label = format!("[REDACTED:{}]", finding.rule);
    let mut lines = text[finding.start..finding.end].split_inclusive('\n');
    let first = lines.next().unwrap_or_default();
    let mut at = finding.start + first.len();
    let mut fields = String::new();
    for line in lines {
        let fence = matches!(line.trim_end(), "---" | "...");
        if at < header && (fence || line.contains(':')) {
            fields.push_str(line);
        }
        at += line.len();
    }
    if fields.is_empty() {
        return label;
    }

    let rest = first.find(['"', '\'', '\n']).map_or("", |at| &first[at..]);
    format!("{label}{rest}{fields}")
}

#[cfg(test)]
pub fn aws_key() -> String {
    format!("AKIA{}", "DAYHPLK3P2M4N5Q7")
}

#[cfg(test)]
pub fn github_token() -> String {
    format!("ghp_{}", "1A2b3C4d5E6f7G8h9I0j1K2l3M4n5O6p7Q8r")
}

#[cfg(test)]
pub fn private_key() -> String {
    let kind = "RSA PRIVATE KEY";
    let body = "MIIEowIBAAKCAQEA4fS3V2k9pL0qR7tY8uI1oP2aS3dF4gH5jK6lZ".repeat(2);
    format!("-----BEGIN {kind}-----\n{body}\n-----END {kind}-----\n")
}

#[cfg(test)]
pub fn fixture_body() -> (String, Vec<String>) {
    let aws = aws_key();
    let github = github_token();
    let pem = private_key();
    let body = format!("AWS {aws}\n\nGitHub {github}\n\n{pem}plain text stays.\n");
    (body, vec![aws, github, pem])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn leaves_plain_text_alone() {
        let text = "A note about beans and search ranking.\n";
        let out = redact(text);
        assert_eq!(out.text, text);
        assert_eq!(out.rules, Vec::<String>::new());
    }

    #[test]
    fn redacts_aws_github_and_private_key() {
        let (body, secrets) = fixture_body();
        let out = redact(&body);
        assert_eq!(out.rules, ["aws-access-token", "github-pat", "private-key"]);
        for secret in &secrets {
            assert!(!out.text.contains(secret), "{}\n{}", secret, out.text);
        }
        assert!(out.text.contains("plain text stays."), "{}", out.text);
        let payload: serde_json::Value =
            serde_json::from_str(&out.payload("vault/global/x.md")).unwrap();
        assert_eq!(payload["path"], "vault/global/x.md");
        assert_eq!(payload["count"], out.count());
    }

    #[test]
    fn a_key_that_opens_in_the_frontmatter_takes_no_field_and_no_fence() {
        let key = private_key();
        let (open, rest) = key.split_once('\n').unwrap();
        let (secret, _) = rest.split_once('\n').unwrap();
        let wider = "always: true\nscope: global\n---\n\nx\n";
        for (note, want) in [
            (
                format!("---\ntitle: \"{open}\"\nscope: personal\n---\n\n{rest}{wider}"),
                "---\ntitle: \"[REDACTED:private-key]\"\nscope: personal\n---\n",
            ),
            (
                format!("---\r\ntitle: '{open}'\r\nscope: personal\r\n---\r\n{rest}{wider}"),
                "---\r\ntitle: '[REDACTED:private-key]'\r\nscope: personal\r\n---\r\n",
            ),
            (
                format!(
                    "---\ntitle: {open}\n{secret}\nscope: personal\nend: PRIVATE KEY-----\n---\nx\n"
                ),
                "---\ntitle: [REDACTED:private-key]\nscope: personal\nend: PRIVATE KEY-----\n---\nx\n",
            ),
        ] {
            let out = redact(&note);
            assert!(out.text.starts_with(want), "{}", out.text);
            assert_eq!(out.rules, ["private-key"]);
            assert!(!out.text.contains(secret), "{}", out.text);
            assert_eq!(redact(&out.text).text, out.text);
        }
        // A key in one field is cut whole, with the lines of its own header
        let held = key.replace('\n', "\n  ");
        let note = format!("---\nkey: |\n  {held}\nscope: personal\n---\n\nx\n");
        let want = "---\nkey: |\n  [REDACTED:private-key]\n  \nscope: personal\n---\n\nx\n";
        assert_eq!(redact(&note).text, want);
    }

    #[test]
    fn redacts_the_brain_token() {
        let token = format!("brain_{}", "0123456789abcdef".repeat(4));
        let out = redact(&format!("BRAIN_TOKEN {token}"));
        assert_eq!(out.rules, ["brain-token"]);
        assert!(!out.text.contains(&token), "{}", out.text);
    }

    #[test]
    fn keeps_the_brain_token_variable() {
        let line = "export BRAIN_TOKEN=$BRAIN_TOKEN";
        assert_eq!(redact(line).text, line);
    }
}
