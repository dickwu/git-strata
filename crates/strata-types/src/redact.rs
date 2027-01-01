//! Shared credential rules for process arguments and diagnostic text.

mod clean;
pub use clean::clean_text;

/// UTF-8 byte budget shared by the producer, legacy RPC reader and flow log.
pub const CHECK_OUTPUT_TAIL: usize = 8 * 1024;

// An old daemon took the last 8192 bytes, then dropped up to three UTF-8
// continuation bytes. Reserve one character so masked output stays outside
// that ambiguous range when read back from the wire or a saved run.
const MASKED_TAIL: usize = CHECK_OUTPUT_TAIL - 4;

/// Apply after masking. A replacement can be longer than the original value.
pub fn bound_check_output(mut text: String) -> String {
    let start = text.ceil_char_boundary(text.len().saturating_sub(MASKED_TAIL));
    text.drain(..start);
    text
}

/// A legacy tail can start in a value whose label was lost. Detect this
/// before cleaning or masking another line makes the tail appear short.
pub fn received_check_output(raw: &str) -> String {
    let mut safe = diagnostic(raw);
    if raw.len() > MASKED_TAIL && (raw.len() <= CHECK_OUTPUT_TAIL || raw.contains('\u{fffd}')) {
        let end = safe.find('\n').map_or(safe.len(), |i| i + 1);
        safe.drain(..end);
    }
    bound_check_output(safe)
}

const CREDENTIALS: &[&str] = &[
    "password",
    "passwd",
    "passphrase",
    "token",
    "secret",
    "api-key",
    "api_key",
    "apikey",
    "access-key",
    "access_key",
    "private-key",
    "private_key",
    "authorization",
    "bearer",
    "cookie",
    "credential",
    "proxy-user",
];

// Userinfo, paths, queries and fragments can all contain credentials. Hide
// the whole argument even for multiple URLs or a URL embedded in an option.
pub fn private_value(arg: &str) -> bool {
    const TOKEN_PREFIXES: &[&str] = &[
        "ghp_",
        "gho_",
        "ghu_",
        "ghs_",
        "ghr_",
        "github_pat_",
        "glpat-",
        "xoxb-",
        "xoxp-",
        "sk-",
        "sk_live_",
        "AKIA",
        "ASIA",
        "AIza",
        "eyJ",
    ];
    arg.contains("://")
        || arg
            .split_once('@')
            .is_some_and(|(user, _)| user.contains(':'))
        || arg.contains("-----BEGIN ")
        || arg
            .split(|c: char| c.is_whitespace() || "=:\"',".contains(c))
            .any(|word| TOKEN_PREFIXES.iter().any(|prefix| word.starts_with(prefix)))
}

fn short_options(program: &str) -> &'static str {
    match program
        .rsplit('/')
        .next()
        .unwrap_or_default()
        .trim_start_matches('-')
    {
        "curl" => "uUbHdFx",
        "sshpass" | "mysql" | "mysqldump" | "mariadb" => "p",
        "docker" | "podman" => "pe",
        "redis-cli" => "a",
        "sh" | "bash" | "zsh" | "ksh" | "dash" | "fish" | "csh" | "tcsh" => "c",
        _ => "",
    }
}

struct Mask {
    current: bool,
    following: bool,
    credential: bool,
}

fn mask_for(arg: &str, short: &str) -> Mask {
    let lower = arg.to_ascii_lowercase();
    let option = lower
        .trim_start_matches('-')
        .split(['=', ':'])
        .next()
        .unwrap_or_default();
    let sensitive = CREDENTIALS.iter().any(|key| lower.contains(key))
        || (arg.starts_with('-')
            && matches!(
                option,
                "auth"
                    | "pass"
                    | "pwd"
                    | "user"
                    | "key"
                    | "header"
                    | "jwt"
                    | "env"
                    | "setenv"
                    | "osetenv"
                    | "oproxycommand"
            ));
    // Short options may be bundled (-su) or have an attached value (-pVALUE).
    let short_value = arg
        .strip_prefix('-')
        .filter(|s| !s.starts_with('-'))
        .and_then(|s| s.split_once(|c: char| short.contains(c)))
        .map(|(_, value)| value);
    let inline = arg.contains(['=', ':']) || arg.contains(char::is_whitespace);
    let hide = private_value(arg)
        || (!arg.starts_with('-') && arg.contains('='))
        || (sensitive && inline)
        || short_value.is_some_and(|value| !value.is_empty());
    // Even a hidden word may introduce another value, e.g. --auth Bearer VALUE.
    let hide_next = short_value == Some("")
        || matches!(lower.as_str(), "basic" | "bearer")
        || (sensitive && ((!inline && arg.starts_with('-')) || arg.ends_with(':')));
    Mask {
        current: hide,
        following: hide_next,
        credential: sensitive,
    }
}

/// Mask before serialization, including the session audit and stored notes.
pub fn redact_argv(argv: &mut [String]) {
    let Some((program, args)) = argv.split_first_mut() else {
        return;
    };
    let short = short_options(program);
    let mut hide_next = false;
    for arg in args {
        let mask = mask_for(arg, short);
        if hide_next || mask.current {
            *arg = "[redacted]".into();
        }
        hide_next = mask.following;
    }
}

fn embedded_credential(text: &str) -> bool {
    text.split(['/', '[', '(', '{', '<', '`', ';', '|']).any(private_value)
}

/// Classify quoted and escaped options as the command runner sees them.
/// Preserve the original quoting when there is nothing to hide.
pub fn check_command(line: &str) -> String {
    if line.contains(['\'', '"', '\\', '\n', '\r'])
        && let Ok(argv) = crate::config::split_command(line)
    {
        let joined = argv.join(" ").replace(['\n', '\r'], " ");
        let safe = diagnostic(&joined);
        if safe != joined {
            return safe;
        }
    }
    diagnostic(line)
}

/// Keep ordinary names such as token.ts intact. A credential embedded in a
/// path component, assignment or URL makes the whole path private.
pub fn path(input: &str) -> String {
    let labelled = input.split('/').any(|part| {
        part.split_whitespace().any(|word| {
            let mask = mask_for(word, "");
            mask.following || mask.current || (mask.credential && part != word)
        })
    });
    if labelled || input.contains(['=', '\n', '\r', '\t']) || private_value(input) || embedded_credential(input) {
        "[redacted]".into()
    } else {
        input.to_owned()
    }
}

// A source location such as src/token.ts(12,3): or password.rs:42:1 is
// not a credential label. A token in a path component still takes priority.
fn source_location(word: &str) -> bool {
    let file = match word.split_once([':', '(']) {
        Some((file, location))
            if location.starts_with(|c: char| c.is_ascii_digit())
                && location
                    .bytes()
                    .all(|b| b.is_ascii_digit() || b":,)".contains(&b)) =>
        {
            file
        }
        None if word.contains('/') => word,
        _ => return false,
    };
    !file.starts_with('-')
        && !file.contains('=')
        && file.rsplit_once('.').is_some_and(|(_, ext)| {
            !ext.is_empty()
                && ext.bytes().all(|b| b.is_ascii_alphanumeric())
                && !mask_for(ext, "").credential
        })
}

/// Unlike argv, diagnostic text has no reliable argument boundaries. Suppress
/// the rest of the line from the first sensitive word, before clipping.
pub fn diagnostic(text: &str) -> String {
    let text = clean_text(text);
    if text.contains("-----BEGIN ") || text.contains("-----END ") {
        return "[redacted]".to_owned();
    }
    let mut out = String::new();
    let mut hide_next = false;
    for line in text.lines() {
        let mut hidden = hide_next && !line.trim().is_empty();
        if hidden {
            out.push_str("[redacted]");
            hide_next = false;
        }
        let mut short = "";
        let mut rest = line;
        let mut previous = "";
        for part in line.split_inclusive(char::is_whitespace) {
            rest = &rest[part.len()..];
            let word = part.trim_end().trim_matches(['\'', '"', '`']);
            if short.is_empty() {
                short = short_options(word);
            }
            let mask = mask_for(word, short);
            let syntax = matches!(word, "=" | "==" | "===" | "!=" | "!==" | "=>")
                || (word == "token" && previous.eq_ignore_ascii_case("unexpected"))
                || (mask.credential && source_location(word));
            if embedded_credential(word)
                || (!syntax && (mask.current || mask.following || mask.credential))
            {
                if !hidden {
                    out.push_str("[redacted]");
                    hidden = true;
                }
                // Even a hidden line can introduce the next value, e.g.
                // "Authorization: Bearer" or a second standalone option.
                let suffix = rest.trim();
                let bare_label = !word.contains(['=', ':'])
                    && CREDENTIALS.iter().any(|key| word.eq_ignore_ascii_case(key));
                hide_next |= (mask.following && matches!(suffix, "" | "\\"))
                    || (mask.credential && matches!(suffix, ":" | "="))
                    || (mask.credential
                        && suffix.is_empty()
                        && (bare_label || word.ends_with([':', '='])));
            }
            if !hidden {
                out.push_str(part);
            }
            if !word.is_empty() {
                previous = word;
            }
        }
        out.push('\n');
    }
    if !text.ends_with('\n') {
        out.pop();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compiler_locations_and_operators_are_not_credentials() {
        for line in [
            "src/token.ts(12,3): error TS2322: Type 'string' is not assignable to type 'number'.",
            "src/password_reset.rs:24:9: unexpected token in expression",
            "bunx tsc --noEmit src/token.ts",
            "SyntaxError: Unexpected token '}' in JSON at position 27",
            "assertion failed: left == right",
            "  const run = () => test()",
        ] {
            assert_eq!(diagnostic(line), line);
        }
    }

    #[test]
    fn multiline_credentials_and_quoted_options_do_not_hide_the_next_diagnostic() {
        for line in [
            "Authorization: Bearer\n  first-canary",
            "DB_PASSWORD =\n  second-canary",
            "PASSWORD\n\n  plain-canary",
            "--token\n--password\n  nested-canary",
            "curl '-u' user:argument-canary",
            "\"/usr/bin/curl\" -u user:argument-canary",
            "src/token.ts:12:4: --token path-canary",
            "src/ghp_path_canary.ts:1:2: bad input",
        ] {
            let safe = diagnostic(&format!("{line}\nlast diagnostic\n"));
            assert!(!safe.contains("canary"), "{safe}");
            assert!(safe.ends_with("last diagnostic\n"), "{safe}");
            assert_eq!(diagnostic(&safe), safe);
        }
    }

    #[test]
    fn legacy_boundaries_are_classified_once_before_cleaning_and_masking() {
        for len in CHECK_OUTPUT_TAIL - 3..=CHECK_OUTPUT_TAIL {
            let suffix = "canary\n\x1b[32mcomplete line\x1b[0m\n";
            let full = "x".repeat(len - suffix.len()) + suffix;
            assert_eq!(received_check_output(&full), "complete line\n");
        }
        let expanded = "\u{fffd}".repeat(5000) + "canary\nfinal line";
        assert_eq!(received_check_output(&expanded), "final line");
        let masked = bound_check_output("汉".repeat(5000) + "last error");
        assert!(masked.ends_with("last error"));
        assert_eq!(received_check_output(&masked), masked);
    }

    #[test]
    fn check_command_uses_the_same_argument_boundaries_as_the_runner() {
        let ordinary = r#"bunx tsc --project "config path" --noEmit"#;
        assert_eq!(check_command(ordinary), ordinary);
        for line in [
            r#"curl "-u" "user:quoted-canary""#,
            r#"test --pa'ss'word split-canary"#,
            "test --auth 'value\ncontinuation-canary'",
        ] {
            assert!(!check_command(line).contains("canary"));
        }
    }
}
