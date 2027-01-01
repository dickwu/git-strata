//! Output cleanup for captured values, ported from auto-push's
//! `sanitize::clean_text`. Tools emit ANSI escape sequences, carriage returns
//! and stray control characters; none of those belong in a variable that is
//! later interpolated into a command.

/// Strip ANSI sequences, then turn CRLF and lone CR into LF and drop every
/// other control character except newline and tab. Does not trim.
pub fn clean_text(text: &str) -> String {
    normalize_control_chars(&strip_ansi_sequences(text))
}

/// CSI (`ESC [ … final`), OSC (`ESC ] … BEL` or `ESC ] … ESC \`), charset
/// designators (`ESC ( X`, `ESC ) X`) and every other two-character `ESC X`.
fn strip_ansi_sequences(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch != '\u{1b}' {
            out.push(ch);
            continue;
        }
        match chars.peek() {
            // Parameter and intermediate bytes are 0x20–0x3F, the final byte 0x40–0x7E.
            Some('[') => {
                chars.next();
                for c in chars.by_ref() {
                    if ('\u{40}'..='\u{7e}').contains(&c) {
                        break;
                    }
                }
            }
            Some(']') => {
                chars.next();
                while let Some(c) = chars.next() {
                    if c == '\u{07}' {
                        break;
                    }
                    if c == '\u{1b}' {
                        if chars.peek() == Some(&'\\') {
                            chars.next();
                        }
                        break;
                    }
                }
            }
            Some('(' | ')') => {
                chars.next();
                chars.next();
            }
            Some(_) => {
                chars.next();
            }
            None => {}
        }
    }
    out
}

fn normalize_control_chars(text: &str) -> String {
    text.replace("\r\n", "\n")
        .replace('\r', "\n")
        .chars()
        .filter(|c| *c == '\n' || *c == '\t' || !c.is_control())
        .collect()
}
