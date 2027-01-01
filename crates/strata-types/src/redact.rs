//! Shared credential rules for process arguments and diagnostic text.

mod clean;
pub use clean::clean_text;

/// UTF-8 byte budget shared by the producer, legacy RPC reader and flow log.
pub const CHECK_OUTPUT_TAIL: usize = 8 * 1024;

/// Apply after masking. A replacement can be longer than the original value.
pub fn bound_check_output(mut text: String) -> String {
    let start = text.ceil_char_boundary(text.len().saturating_sub(CHECK_OUTPUT_TAIL));
    text.drain(..start);
    text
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
        if hide_next && !line.trim().is_empty() {
            out.push_str("[redacted]\n");
            hide_next = false;
            continue;
        }
        let mut short = "";
        let mut rest = line;
        for part in line.split_inclusive(char::is_whitespace) {
            rest = &rest[part.len()..];
            let word = part.trim_end();
            if short.is_empty() {
                short = short_options(word);
            }
            let mask = mask_for(word, short);
            if mask.current || mask.following || mask.credential || embedded_credential(word) {
                out.push_str("[redacted]");
                // A label can be on its own line in indented output.
                hide_next = (mask.following || (mask.credential && word.ends_with([':', '='])))
                    && rest.trim().is_empty();
                break;
            }
            out.push_str(part);
        }
        out.push('\n');
    }
    if !text.ends_with('\n') {
        out.pop();
    }
    out
}
