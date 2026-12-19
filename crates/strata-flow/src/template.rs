//! A single scanner drives both kinds of interpolation. Never rescan a value
//! as template source or use its contents to infer shell quoting state.

use std::{borrow::Cow, collections::BTreeMap, ops::Range};

use strata_types::{Code, StrataError};

use crate::{Result, VariableRef};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TemplateExpression<'a> {
    /// Byte range in the original template, including both pairs of braces.
    pub span: Range<usize>,
    pub reference: VariableRef<'a>,
}

/// Return every occurrence in source order. Patterns are delimited here,
/// not compiled, so a validator can diagnose them with step and field context.
pub fn scan_template(source: &str) -> Result<Vec<TemplateExpression<'_>>> {
    let mut expressions = Vec::new();
    let mut rest = source;
    while let Some((literal, body)) = rest.split_once("{{") {
        let start = source.len() - rest.len() + literal.len();
        let malformed = || {
            StrataError::new(
                Code::InvalidInput,
                format!("invalid template expression at byte {start}"),
            )
        };
        let (mut reference, tail) = VariableRef::prefix(body.trim_start()).ok_or_else(malformed)?;
        let mut tail = tail.trim_start();
        if let Some(pattern) = tail.strip_prefix(":/") {
            let VariableRef::Name(root) = reference else {
                return Err(malformed());
            };
            let (pattern, after) = split_pattern(pattern).ok_or_else(malformed)?;
            reference = VariableRef::Regex { root, pattern };
            tail = after.trim_start();
        }
        rest = tail.strip_prefix("}}").ok_or_else(malformed)?;
        expressions.push(TemplateExpression {
            span: start..source.len() - rest.len(),
            reference,
        });
    }
    Ok(expressions)
}

// Braces, including `}}`, are ordinary regex text. Skip escaped characters
// in pairs so an even number of backslashes still lets `/` close the pattern.
fn split_pattern(body: &str) -> Option<(&str, &str)> {
    let mut chars = body.char_indices();
    while let Some((i, ch)) = chars.next() {
        match ch {
            '\\' => {
                chars.next();
            }
            '/' => return Some((&body[..i], &body[i + 1..])),
            _ => {}
        }
    }
    None
}

/// Interpolate argv elements, working directories and environment values.
/// Values are not trimmed or shell-escaped. Capture cleanup belongs to the
/// caller, before values enter the variable map.
pub fn render_raw(source: &str, vars: &BTreeMap<String, String>) -> Result<String> {
    render(source, vars, None)
}

/// Interpolate shell commands with the four quoting contexts from §4.1.
/// This tracks ordinary shell words, not nested shells or here-documents.
/// An active backslash immediately before a substitution is rejected, since
/// it could defeat the quoting of the first character of the value.
pub fn render_shell(source: &str, vars: &BTreeMap<String, String>) -> Result<String> {
    render(source, vars, Some(Shell::Boundary))
}

/// Interpolate a step environment value (§4.3, §4.4). `{{ … }}` behaves as in
/// [`render_raw`]; `$NAME` and `${NAME}` in the literal text around it expand
/// from `lookup`, the environment the runner inherited, and an unset name
/// expands to nothing, as in `sh`. A substituted value is never expanded and
/// an expanded value is never rendered, so neither can inject the other.
pub(crate) fn render_env(
    source: &str,
    vars: &BTreeMap<String, String>,
    lookup: &dyn Fn(&str) -> Option<String>,
) -> Result<String> {
    let mut out = String::with_capacity(source.len());
    let mut offset = 0;
    for expr in scan_template(source)? {
        expand_env(&source[offset..expr.span.start], lookup, &mut out);
        out.push_str(&expr.reference.resolve(vars)?);
        offset = expr.span.end;
    }
    expand_env(&source[offset..], lookup, &mut out);
    Ok(out)
}

// A `$` not followed by a name, or a `${` without its `}`, stays literal.
fn expand_env(literal: &str, lookup: &dyn Fn(&str) -> Option<String>, out: &mut String) {
    let name_len = |s: &str| {
        let first = s
            .bytes()
            .next()
            .filter(|b| b.is_ascii_alphabetic() || *b == b'_');
        first.map_or(0, |_| {
            s.bytes()
                .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_')
                .count()
        })
    };
    let mut rest = literal;
    while let Some(at) = rest.find('$') {
        out.push_str(&rest[..at]);
        let after = &rest[at + 1..];
        let braced = after
            .strip_prefix('{')
            .and_then(|s| (name_len(s) > 0 && s[name_len(s)..].starts_with('}')).then_some(s));
        let (name, consumed) = match braced {
            Some(s) => (&s[..name_len(s)], name_len(s) + 2),
            None => (&after[..name_len(after)], name_len(after)),
        };
        if name.is_empty() {
            out.push('$');
        } else if let Some(value) = lookup(name) {
            out.push_str(&value);
        }
        rest = &after[consumed..];
    }
    out.push_str(rest);
}

/// One word of a command line for a human to paste into `sh`: as is when
/// that is safe, otherwise single-quoted. A leading `-` is safe here: the
/// word stands alone, so it cannot merge with a neighbour.
pub(crate) fn shell_quote(value: &str) -> Cow<'_, str> {
    let plain = !value.is_empty()
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_-.,:/@%+=".contains(&b));
    if plain {
        Cow::Borrowed(value)
    } else {
        Cow::Owned(single_quote(value))
    }
}

/// Always single-quoted, for `cd '<cwd>'` (§4.11).
pub(crate) fn single_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn render(
    source: &str,
    vars: &BTreeMap<String, String>,
    mut shell: Option<Shell>,
) -> Result<String> {
    let mut out = String::with_capacity(source.len());
    let mut offset = 0;
    for expr in scan_template(source)? {
        let literal = &source[offset..expr.span.start];
        out.push_str(literal);
        let value = expr.reference.resolve(vars)?;
        if let Some(state) = &mut shell {
            state.advance(literal)?;
            state.append(&value, &mut out);
        } else {
            out.push_str(&value);
        }
        offset = expr.span.end;
    }
    out.push_str(&source[offset..]);
    Ok(out)
}

#[derive(Clone, Copy)]
enum Shell {
    // `#` only introduces a comment at the start of an unquoted word.
    Boundary,
    Word,
    Single,
    Double,
    Comment,
}

impl Shell {
    fn advance(&mut self, literal: &str) -> Result<()> {
        use Shell::*;
        let mut chars = literal.chars();
        while let Some(ch) = chars.next() {
            *self = match (*self, ch) {
                (Comment, '\n') => Boundary,
                (Single, '\'') | (Double, '"') => Word,
                (Comment | Single, _) => *self,
                (_, '\\') => match chars.next() {
                    // An unmatched escape could consume our opening quote.
                    None => {
                        return Err(StrataError::new(
                            Code::InvalidInput,
                            "shell escape immediately before interpolation",
                        ));
                    }
                    Some('\n') => *self,
                    Some(_) if matches!(self, Double) => Double,
                    Some(_) => Word,
                },
                (Double, _) => Double,
                (Boundary, '#') => Comment,
                (_, '\'') => Single,
                (_, '"') => Double,
                (_, ' ' | '\t' | '\n' | ';' | '&' | '|' | '(' | ')' | '<' | '>') => Boundary,
                _ => Word,
            };
        }
        Ok(())
    }

    fn append(&mut self, value: &str, out: &mut String) {
        match self {
            Self::Boundary | Self::Word => {
                if safe_word(value) {
                    out.push_str(value);
                } else {
                    out.push('\'');
                    out.push_str(&value.replace('\'', "'\\''"));
                    out.push('\'');
                }
                *self = Self::Word;
            }
            Self::Single => out.push_str(&value.replace('\'', "'\\''")),
            Self::Double => {
                for ch in value.chars() {
                    if matches!(ch, '\\' | '"' | '$' | '`') {
                        out.push('\\');
                    }
                    out.push(ch);
                }
            }
            Self::Comment => out.push_str(&value.replace('\n', " ")),
        }
    }
}

fn safe_word(value: &str) -> bool {
    !value.is_empty()
        && !value.starts_with('-')
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_-.,:/@%+".contains(&b))
}
