use std::sync::LazyLock;

use secret_redact::Redactor;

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
/// `[REDACTED:rule-id]`
pub fn redact(text: &str) -> Redacted {
    static REDACTOR: LazyLock<Redactor> = LazyLock::new(|| {
        Redactor::standard()
            .with_rule("brain-token", r"\b(brain_[0-9a-f]{64})\b")
            .expect("the brain token pattern compiles")
    });
    let out = REDACTOR.redact(text);
    Redacted {
        rules: out.rules().into_iter().map(str::to_string).collect(),
        text: out.text,
    }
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
