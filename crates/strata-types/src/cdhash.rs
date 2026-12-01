//! Parse `codesign` display output. This module does no I/O.

/// Lowercase hex CDHash from `codesign -dv` output (usually on stderr).
pub fn parse_cdhash(codesign_display: &str) -> Option<String> {
    for line in codesign_display.lines() {
        let Some(value) = line.trim().strip_prefix("CDHash=") else {
            continue;
        };
        let value = value.trim();
        if !value.is_empty() && value.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Some(value.to_ascii_lowercase());
        }
    }
    None
}

/// True when a `codesign -d -r-` designated requirement pins this identifier
/// to a certificate (stable across rebuilds) rather than a cdhash.
pub fn requirement_pins_certificate(designated: &str, identifier: &str) -> bool {
    let text = designated_requirement(designated);
    let id = format!("identifier \"{identifier}\"");
    if !text.contains(&id) {
        return false;
    }
    let has_cert =
        text.contains("certificate root = H\"") || text.contains("certificate leaf = H\"");
    has_cert && !ad_hoc_cdhash_only(&text)
}

fn designated_requirement(text: &str) -> String {
    let mut body = String::new();
    for line in text.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("designated =>") {
            if !body.is_empty() {
                body.push(' ');
            }
            body.push_str(rest.trim());
        } else if !body.is_empty() {
            body.push(' ');
            body.push_str(line);
        } else if line.contains("identifier ") {
            body.push_str(line);
        }
    }
    body
}

fn ad_hoc_cdhash_only(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.contains("cdhash h\"") && !lower.contains("certificate ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_cdhash_reads_the_display_line() {
        let text = "Identifier=io.github.dickwu.git-strata.daemon\nCDHash=BF3CF246ABCDEF\nFormat=Mach-O thin (arm64)\n";
        assert_eq!(parse_cdhash(text).as_deref(), Some("bf3cf246abcdef"));
        assert_eq!(parse_cdhash("no hash here"), None);
    }

    #[test]
    fn a_self_signed_requirement_pins_the_certificate() {
        let designated = r#"designated => identifier "io.github.dickwu.git-strata.daemon" and certificate root = H"ABCDEF""#;
        assert!(requirement_pins_certificate(
            designated,
            "io.github.dickwu.git-strata.daemon"
        ));
        assert!(!requirement_pins_certificate(
            designated,
            "io.github.dickwu.git-strata"
        ));
    }

    #[test]
    fn an_ad_hoc_cdhash_requirement_is_not_stable() {
        let designated = r#"designated => cdhash H"BF3CF246""#;
        assert!(!requirement_pins_certificate(
            designated,
            "io.github.dickwu.git-strata.daemon"
        ));
    }
}
