//! Recursive descent for §4.8. Parse the entire condition (including references
//! on both sides of every operator) before short-circuiting at evaluation time.

use std::{borrow::Cow, collections::BTreeMap};

use strata_types::{Code, StrataError};

use crate::{Result, VariableRef};

/// A parsed condition borrowing the variable names in the original source.
#[derive(Debug)]
pub struct When<'a> {
    expr: Expr<'a>,
    references: Vec<VariableRef<'a>>,
}

impl<'a> When<'a> {
    /// Parse §4.8 syntax. Comparisons form a primary, so `!a == b` means
    /// `!(a == b)`. Parentheses can nest up to 64 levels.
    pub fn parse(source: &'a str) -> Result<Self> {
        let mut parser = Parser {
            rest: source,
            len: source.len(),
            references: Vec::new(),
        };
        let expr = parser.expr(0)?;
        if !parser.rest.is_empty() {
            return Err(parser.error("unexpected token"));
        }
        Ok(Self {
            expr,
            references: parser.references,
        })
    }

    /// All occurrences in source order, independent of the variable values.
    pub fn references(&self) -> &[VariableRef<'a>] {
        &self.references
    }

    /// Evaluate left-to-right with short-circuiting. Only the empty string,
    /// `false` and `0` are false; a missing binding is an error, not false.
    pub fn evaluate(&self, vars: &BTreeMap<String, String>) -> Result<bool> {
        self.expr.evaluate(vars)
    }
}

#[derive(Debug)]
enum Expr<'a> {
    Or(Vec<Self>),
    And(Vec<Self>),
    Not(Box<Self>),
    Compare(Operand<'a>, Comparison, Operand<'a>),
    Truth(Operand<'a>),
}

#[derive(Debug)]
enum Comparison {
    Equal,
    NotEqual,
}

#[derive(Debug)]
enum Operand<'a> {
    Variable(VariableRef<'a>),
    Literal(String),
}

impl Operand<'_> {
    fn value<'a>(&'a self, vars: &'a BTreeMap<String, String>) -> Result<Cow<'a, str>> {
        match self {
            Self::Variable(reference) => reference.resolve(vars),
            Self::Literal(s) => Ok(Cow::Borrowed(s)),
        }
    }
}

impl Expr<'_> {
    fn evaluate(&self, vars: &BTreeMap<String, String>) -> Result<bool> {
        match self {
            Self::Or(terms) => {
                for term in terms {
                    if term.evaluate(vars)? {
                        return Ok(true);
                    }
                }
                Ok(false)
            }
            Self::And(terms) => {
                for term in terms {
                    if !term.evaluate(vars)? {
                        return Ok(false);
                    }
                }
                Ok(true)
            }
            Self::Not(expr) => Ok(!expr.evaluate(vars)?),
            Self::Compare(left, op, right) => {
                let equal = left.value(vars)? == right.value(vars)?;
                Ok(match op {
                    Comparison::Equal => equal,
                    Comparison::NotEqual => !equal,
                })
            }
            Self::Truth(operand) => {
                Ok(!matches!(operand.value(vars)?.as_ref(), "" | "false" | "0"))
            }
        }
    }
}

struct Parser<'a> {
    rest: &'a str,
    len: usize,
    references: Vec<VariableRef<'a>>,
}

impl<'a> Parser<'a> {
    fn error(&self, message: &str) -> StrataError {
        let offset = self.len - self.rest.len();
        StrataError::new(
            Code::InvalidInput,
            format!("invalid when at byte {offset}: {message}"),
        )
    }

    fn take(&mut self, token: &str) -> bool {
        self.rest = self.rest.trim_start();
        if let Some(rest) = self.rest.strip_prefix(token) {
            self.rest = rest;
            true
        } else {
            false
        }
    }

    fn expr(&mut self, depth: usize) -> Result<Expr<'a>> {
        // Only parentheses recurse. Keep flat chains and repeated `!` off the stack.
        if depth > 64 {
            return Err(self.error("too many nested parentheses"));
        }
        let first = self.and(depth)?;
        if !self.take("||") {
            return Ok(first);
        }
        let mut terms = vec![first];
        loop {
            terms.push(self.and(depth)?);
            if !self.take("||") {
                return Ok(Expr::Or(terms));
            }
        }
    }

    fn and(&mut self, depth: usize) -> Result<Expr<'a>> {
        let first = self.unary(depth)?;
        if !self.take("&&") {
            return Ok(first);
        }
        let mut terms = vec![first];
        loop {
            terms.push(self.unary(depth)?);
            if !self.take("&&") {
                return Ok(Expr::And(terms));
            }
        }
    }

    fn unary(&mut self, depth: usize) -> Result<Expr<'a>> {
        let mut negate = false;
        while self.take("!") {
            negate = !negate;
        }
        let primary = if self.take("(") {
            let expr = self.expr(depth + 1)?;
            if !self.take(")") {
                return Err(self.error("expected ')'"));
            }
            expr
        } else {
            let left = self.operand()?;
            if self.take("==") {
                Expr::Compare(left, Comparison::Equal, self.operand()?)
            } else if self.take("!=") {
                Expr::Compare(left, Comparison::NotEqual, self.operand()?)
            } else {
                Expr::Truth(left)
            }
        };
        Ok(if negate {
            Expr::Not(Box::new(primary))
        } else {
            primary
        })
    }

    fn operand(&mut self) -> Result<Operand<'a>> {
        self.rest = self.rest.trim_start();
        if let Some(quote @ ('\'' | '"')) = self.rest.chars().next() {
            return self.string(quote).map(Operand::Literal);
        }
        // Integers participate in string comparisons, so preserve their spelling.
        let digits = self.rest.strip_prefix('-').unwrap_or(self.rest);
        let rest = digits.trim_start_matches(|c: char| c.is_ascii_digit());
        if rest.len() != digits.len() {
            let number = &self.rest[..self.rest.len() - rest.len()];
            self.rest = rest;
            return Ok(Operand::Literal(number.to_owned()));
        }
        let (reference, rest) =
            VariableRef::prefix(self.rest).ok_or_else(|| self.error("expected operand"))?;
        self.rest = rest;
        self.references.push(reference);
        Ok(Operand::Variable(reference))
    }

    fn string(&mut self, quote: char) -> Result<String> {
        let mut value = String::new();
        let mut chars = self.rest[1..].chars();
        while let Some(ch) = chars.next() {
            if ch == quote {
                self.rest = chars.as_str();
                return Ok(value);
            }
            if ch == '\\' {
                value.push(match chars.next() {
                    Some(c @ ('\'' | '"' | '\\')) => c,
                    Some('n') => '\n',
                    Some('t') => '\t',
                    Some('r') => '\r',
                    _ => return Err(self.error("invalid string escape")),
                });
            } else {
                value.push(ch);
            }
        }
        Err(self.error("unterminated string"))
    }
}
