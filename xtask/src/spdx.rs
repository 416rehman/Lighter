//! SPDX licence expressions (`MIT OR Apache-2.0`, `(MIT OR Apache-2.0) AND Unicode-3.0`,
//! `Apache-2.0 WITH LLVM-exception`), including the legacy `MIT/Apache-2.0` form crates still use.

use anyhow::{Result, bail};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Expr {
    License(String),
    With(String, String),
    And(Vec<Expr>),
    Or(Vec<Expr>),
}

impl Expr {
    pub fn parse(text: &str) -> Result<Expr> {
        let tokens = tokenize(text)?;
        let mut parser = Parser { tokens, pos: 0 };
        let expr = parser.or()?;
        if parser.pos != parser.tokens.len() {
            bail!("unexpected {:?} in licence expression {text:?}", parser.tokens[parser.pos]);
        }
        Ok(expr)
    }

    /// True when some choice the expression offers uses only licences `allowed` accepts:
    /// `OR` needs one branch, `AND` needs all, `WITH` is judged by its licence.
    pub fn allows(&self, allowed: &dyn Fn(&str) -> bool) -> bool {
        match self {
            Expr::License(id) | Expr::With(id, _) => allowed(id),
            Expr::And(items) => items.iter().all(|e| e.allows(allowed)),
            Expr::Or(items) => items.iter().any(|e| e.allows(allowed)),
        }
    }

    /// One way to comply: the licences of the first `OR` branch whose licences all pass `ok`
    /// (every licence of an `AND`), or `None` when no choice works.
    pub fn choose(&self, ok: &dyn Fn(&str) -> bool) -> Option<Vec<String>> {
        match self {
            Expr::License(id) | Expr::With(id, _) => ok(id).then(|| vec![id.clone()]),
            Expr::And(items) => {
                let mut out: Vec<String> = Vec::new();
                for item in items {
                    for id in item.choose(ok)? {
                        if !out.contains(&id) {
                            out.push(id);
                        }
                    }
                }
                Some(out)
            }
            Expr::Or(items) => items.iter().find_map(|e| e.choose(ok)),
        }
    }

    /// Every licence identifier mentioned, in order, without duplicates.
    pub fn licenses(&self) -> Vec<String> {
        let mut out = Vec::new();
        self.collect(&mut out);
        out
    }

    fn collect(&self, out: &mut Vec<String>) {
        match self {
            Expr::License(id) | Expr::With(id, _) => {
                if !out.contains(id) {
                    out.push(id.clone());
                }
            }
            Expr::And(items) | Expr::Or(items) => items.iter().for_each(|e| e.collect(out)),
        }
    }
}

impl std::fmt::Display for Expr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        fn join(f: &mut std::fmt::Formatter<'_>, items: &[Expr], op: &str, parent_and: bool) -> std::fmt::Result {
            if parent_and {
                f.write_str("(")?;
            }
            for (i, e) in items.iter().enumerate() {
                if i > 0 {
                    write!(f, " {op} ")?;
                }
                match e {
                    Expr::Or(inner) if op == "AND" => join(f, inner, "OR", true)?,
                    _ => write!(f, "{e}")?,
                }
            }
            if parent_and {
                f.write_str(")")?;
            }
            Ok(())
        }
        match self {
            Expr::License(id) => f.write_str(id),
            Expr::With(id, exception) => write!(f, "{id} WITH {exception}"),
            Expr::And(items) => join(f, items, "AND", false),
            Expr::Or(items) => join(f, items, "OR", false),
        }
    }
}

/// GNU copyleft licences (GPL, AGPL, LGPL in every version and `-only`/`-or-later`/`+` form),
/// which must not reach the MIT/Apache executables.
pub fn is_gnu_copyleft(id: &str) -> bool {
    let id = id.to_ascii_uppercase();
    ["GPL-", "AGPL-", "LGPL-"].iter().any(|p| id.starts_with(p)) || matches!(id.as_str(), "GPL" | "LGPL" | "AGPL")
}

/// Licences that forbid combining their code into a GPL-3.0-or-later program
/// (lighter-worker-gpl): the GPL versions 1 and 2 without "or any later version".
pub fn conflicts_with_gpl3(id: &str) -> bool {
    matches!(id.to_ascii_uppercase().as_str(), "GPL-1.0" | "GPL-1.0-ONLY" | "GPL-2.0" | "GPL-2.0-ONLY")
}

/// The licence text family of an identifier: `GPL-3.0-or-later` → `GPL-3.0`.
pub fn base_license(id: &str) -> &str {
    id.trim_end_matches('+').trim_end_matches("-or-later").trim_end_matches("-only")
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Token {
    Id(String),
    And,
    Or,
    With,
    Open,
    Close,
}

fn tokenize(text: &str) -> Result<Vec<Token>> {
    let mut tokens = Vec::new();
    let mut chars = text.chars().peekable();
    while let Some(&c) = chars.peek() {
        match c {
            c if c.is_whitespace() => {
                chars.next();
            }
            '(' => {
                chars.next();
                tokens.push(Token::Open);
            }
            ')' => {
                chars.next();
                tokens.push(Token::Close);
            }
            // Legacy crates.io form: `MIT/Apache-2.0` means `MIT OR Apache-2.0`.
            '/' => {
                chars.next();
                tokens.push(Token::Or);
            }
            c if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '+' | ':') => {
                let mut word = String::new();
                while let Some(&c) = chars.peek() {
                    if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '+' | ':') {
                        word.push(c);
                        chars.next();
                    } else {
                        break;
                    }
                }
                tokens.push(match word.to_ascii_uppercase().as_str() {
                    "AND" => Token::And,
                    "OR" => Token::Or,
                    "WITH" => Token::With,
                    _ => Token::Id(word),
                });
            }
            other => bail!("unexpected {other:?} in licence expression {text:?}"),
        }
    }
    if tokens.is_empty() {
        bail!("empty licence expression");
    }
    Ok(tokens)
}

struct Parser {
    tokens: Vec<Token>,
    pos: usize,
}

impl Parser {
    fn peek(&self) -> Option<&Token> {
        self.tokens.get(self.pos)
    }

    fn or(&mut self) -> Result<Expr> {
        let mut items = vec![self.and()?];
        while self.peek() == Some(&Token::Or) {
            self.pos += 1;
            items.push(self.and()?);
        }
        Ok(if items.len() == 1 { items.remove(0) } else { Expr::Or(items) })
    }

    fn and(&mut self) -> Result<Expr> {
        let mut items = vec![self.with()?];
        while self.peek() == Some(&Token::And) {
            self.pos += 1;
            items.push(self.with()?);
        }
        Ok(if items.len() == 1 { items.remove(0) } else { Expr::And(items) })
    }

    fn with(&mut self) -> Result<Expr> {
        let atom = self.atom()?;
        if self.peek() == Some(&Token::With) {
            self.pos += 1;
            let Expr::License(id) = atom else { bail!("WITH must follow a licence identifier") };
            match self.tokens.get(self.pos).cloned() {
                Some(Token::Id(exception)) => {
                    self.pos += 1;
                    return Ok(Expr::With(id, exception));
                }
                _ => bail!("WITH must be followed by an exception identifier"),
            }
        }
        Ok(atom)
    }

    fn atom(&mut self) -> Result<Expr> {
        match self.tokens.get(self.pos).cloned() {
            Some(Token::Id(id)) => {
                self.pos += 1;
                Ok(Expr::License(id))
            }
            Some(Token::Open) => {
                self.pos += 1;
                let inner = self.or()?;
                if self.peek() != Some(&Token::Close) {
                    bail!("missing ')' in licence expression");
                }
                self.pos += 1;
                Ok(inner)
            }
            other => bail!("expected a licence identifier, found {other:?}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn not_gpl(id: &str) -> bool {
        !is_gnu_copyleft(id)
    }

    #[test]
    fn parses_common_crate_licences() {
        let e = Expr::parse("(MIT OR Apache-2.0) AND Unicode-3.0").unwrap();
        assert_eq!(e.licenses(), ["MIT", "Apache-2.0", "Unicode-3.0"]);
        assert_eq!(e.to_string(), "(MIT OR Apache-2.0) AND Unicode-3.0");
        assert_eq!(Expr::parse("MIT/Apache-2.0").unwrap(), Expr::parse("MIT OR Apache-2.0").unwrap());
        assert_eq!(
            Expr::parse("Apache-2.0 WITH LLVM-exception").unwrap(),
            Expr::With("Apache-2.0".into(), "LLVM-exception".into())
        );
        assert_eq!(Expr::parse("mit or apache-2.0").unwrap().licenses(), ["mit", "apache-2.0"]);
        assert!(Expr::parse("").is_err());
        assert!(Expr::parse("MIT OR").is_err());
        assert!(Expr::parse("(MIT").is_err());
        assert!(Expr::parse("MIT ; rm").is_err());
    }

    #[test]
    fn copyleft_rules_follow_the_operators() {
        assert!(Expr::parse("MIT OR GPL-3.0-or-later").unwrap().allows(&not_gpl));
        assert!(!Expr::parse("MIT AND GPL-3.0-or-later").unwrap().allows(&not_gpl));
        assert!(!Expr::parse("GPL-3.0-only").unwrap().allows(&not_gpl));
        assert!(!Expr::parse("LGPL-2.1-or-later").unwrap().allows(&not_gpl));
        assert!(!Expr::parse("AGPL-3.0").unwrap().allows(&not_gpl));
        assert!(!Expr::parse("GPL-2.0+").unwrap().allows(&not_gpl));
        assert!(!Expr::parse("GPL-2.0 WITH Classpath-exception-2.0").unwrap().allows(&not_gpl));
        assert!(Expr::parse("(LGPL-2.1 OR MIT) AND BSD-3-Clause").unwrap().allows(&not_gpl));
        assert!(Expr::parse("MPL-2.0").unwrap().allows(&not_gpl));
    }

    #[test]
    fn gpl3_compatibility_follows_the_operators() {
        let fits = |id: &str| !conflicts_with_gpl3(id);
        assert!(!Expr::parse("GPL-2.0-only").unwrap().allows(&fits));
        assert!(!Expr::parse("GPL-2.0").unwrap().allows(&fits));
        assert!(Expr::parse("GPL-2.0-or-later").unwrap().allows(&fits));
        assert!(Expr::parse("GPL-2.0+").unwrap().allows(&fits));
        assert!(Expr::parse("BSD-3-Clause OR GPL-2.0-only").unwrap().allows(&fits));
        assert!(Expr::parse("LGPL-2.1-only AND Apache-2.0").unwrap().allows(&fits));
        assert!(!Expr::parse("MIT AND GPL-2.0-only").unwrap().allows(&fits));
    }

    #[test]
    fn choose_takes_the_first_workable_branch() {
        let e = Expr::parse("(LGPL-3.0-or-later OR GPL-2.0-or-later) AND BSD-3-Clause").unwrap();
        let ok = |id: &str| id != "LGPL-3.0-or-later";
        assert_eq!(e.choose(&ok).unwrap(), ["GPL-2.0-or-later", "BSD-3-Clause"]);
        assert_eq!(e.choose(&|_: &str| true).unwrap(), ["LGPL-3.0-or-later", "BSD-3-Clause"]);
        assert!(e.choose(&|id: &str| id.starts_with("GPL")).is_none());
    }

    #[test]
    fn base_licence_drops_version_qualifiers() {
        assert_eq!(base_license("GPL-3.0-or-later"), "GPL-3.0");
        assert_eq!(base_license("LGPL-2.1-only"), "LGPL-2.1");
        assert_eq!(base_license("GPL-2.0+"), "GPL-2.0");
        assert_eq!(base_license("MIT"), "MIT");
    }
}
