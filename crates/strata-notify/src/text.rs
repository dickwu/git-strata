//! Text budgets apply before JSON escaping, and only to display text.

use std::iter::Peekable;
use std::str::Chars;

pub(crate) fn clean(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        if c.is_control() && strip_escape(c, &mut chars) {
            continue;
        }
        if c == ' ' || c.is_control() {
            if !out.is_empty() && !out.ends_with(' ') {
                out.push(' ');
            }
        } else if !out.is_empty() || !c.is_whitespace() {
            out.push(c);
        }
    }
    out.truncate(out.trim_end().len());
    out
}

// ANSI controls can use ESC + a selector or their single C1 equivalent.
fn strip_escape(c: char, chars: &mut Peekable<Chars<'_>>) -> bool {
    let selector = match c {
        '\x1b' => {
            while chars.next_if(|c| (' '..='/').contains(c)).is_some() {}
            let Some(next) = chars.next_if(|c| ('0'..='~').contains(c)) else {
                return false;
            };
            next
        }
        '\u{9b}' => '[',
        '\u{9d}' => ']',
        '\u{90}' | '\u{98}' | '\u{9e}' | '\u{9f}' => 'P',
        _ => return false,
    };
    match selector {
        // CSI (including SGR): parameters and intermediates, then final byte.
        '[' => {
            while chars.next_if(|c| (' '..='?').contains(c)).is_some() {}
            chars.next_if(|c| ('@'..='~').contains(c));
        }
        // OSC (including hyperlinks), DCS, SOS, PM and APC end at ST; OSC
        // also commonly ends at BEL.
        ']' | 'P' | 'X' | '^' | '_' => {
            while let Some(c) = chars.next() {
                if c == '\u{9c}'
                    || (c == '\x07' && selector == ']')
                    || (c == '\x1b' && chars.next_if_eq(&'\\').is_some())
                {
                    break;
                }
            }
        }
        _ => {}
    }
    true
}

/// Return whether the field changed. Budgets too small for the ellipsis
/// are skipped during halving; zero always removes the field.
pub(crate) fn clip(field: &mut Option<String>, budget: usize) -> bool {
    const ELLIPSIS: &str = "…";
    if budget == 0 {
        return field.take().is_some();
    }
    let Some(text) = field else { return false };
    if text.len() <= budget || budget < ELLIPSIS.len() {
        return false;
    }
    let mut end = budget - ELLIPSIS.len();
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
    text.push_str(ELLIPSIS);
    true
}
