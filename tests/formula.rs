const FORMULA: &str = include_str!("../Formula/brain.rb");
const RELEASE: &str = include_str!("../.github/workflows/release.yml");

const PAIRS: [(&str, &str); 3] = [
    ("MACOS_ARM", "aarch64-apple-darwin"),
    ("LINUX", "x86_64-unknown-linux-gnu"),
    ("LINUX_ARM", "aarch64-unknown-linux-gnu"),
];

fn fill(formula: &str, version: &str, base: &str, sums: &[(&str, &str)]) -> String {
    let mut text = formula.replace(
        "  version \"0.0.0\"",
        &format!("  version \"{}\"", version.trim_start_matches('v')),
    );
    for (key, target) in PAIRS {
        let sum = sums
            .iter()
            .find(|(name, _)| *name == target)
            .unwrap_or_else(|| panic!("checksum for {target}"))
            .1;
        let url = format!("{base}/brain-{target}");
        text = text.replace(&format!("URL_{key}\""), &format!("{url}\""));
        text = text.replace(&format!("SHA_{key}\""), &format!("{sum}\""));
    }
    text
}

#[test]
fn release_substitutes_each_formula_placeholder_at_the_closing_quote() {
    assert!(
        RELEASE.contains("s|URL_${key}\\\"|"),
        "URL_LINUX is a prefix of URL_LINUX_ARM, so the replacement must end at the closing quote"
    );
    assert!(
        RELEASE.contains("s|SHA_${key}\\\"|"),
        "SHA_LINUX is a prefix of SHA_LINUX_ARM, so the replacement must end at the closing quote"
    );
}

#[test]
fn filling_linux_before_linux_arm_keeps_each_asset() {
    let base = "https://example.com/v0.1.9";
    let filled = fill(
        FORMULA,
        "v0.1.9",
        base,
        &[
            ("aarch64-apple-darwin", "mac-sha"),
            ("x86_64-unknown-linux-gnu", "linux-sha"),
            ("aarch64-unknown-linux-gnu", "linux-arm-sha"),
        ],
    );
    assert!(
        filled.contains(&format!("{base}/brain-x86_64-unknown-linux-gnu")),
        "{filled}"
    );
    assert!(
        filled.contains(&format!("{base}/brain-aarch64-unknown-linux-gnu")),
        "{filled}"
    );
    assert!(filled.contains("sha256 \"linux-sha\""), "{filled}");
    assert!(filled.contains("sha256 \"linux-arm-sha\""), "{filled}");
    assert!(!filled.contains("gnu_ARM"), "{filled}");
    assert!(!filled.contains("URL_"), "{filled}");
    assert!(!filled.contains("SHA_"), "{filled}");
    assert!(!filled.contains("\"0.0.0\""), "{filled}");
}
