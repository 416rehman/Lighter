//! A small CSS tokenizer with a conservative minifier, the selector/property analysis the
//! optimizer needs to stay safe, `style` attribute declaration lists, and id rewriting.

use std::collections::{HashMap, HashSet};

use super::color;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Ws,
    Comment,
    Str,
    Url,
    Ident,
    Function,
    AtKeyword,
    Hash,
    Number,
    Delim(u8),
    Colon,
    Semi,
    Comma,
    LBrace,
    RBrace,
    LParen,
    RParen,
    LBracket,
    RBracket,
    Cdo,
    Cdc,
}

#[derive(Debug, Clone, Copy)]
struct Token<'a> {
    kind: Kind,
    text: &'a str,
}

fn is_name_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'-' || b >= 0x80
}

fn is_name_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_' || b >= 0x80
}

fn tokenize(s: &str) -> Vec<Token<'_>> {
    let b = s.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    // Index just past a name starting at `j` (escapes included).
    let name_end = |mut j: usize| {
        while j < b.len() {
            if is_name_byte(b[j]) {
                j += 1;
            } else if b[j] == b'\\' && j + 1 < b.len() {
                j += 2;
            } else {
                break;
            }
        }
        j
    };
    while i < b.len() {
        let start = i;
        let c = b[i];
        let kind = match c {
            b' ' | b'\t' | b'\n' | b'\r' | 0x0c => {
                while i < b.len() && matches!(b[i], b' ' | b'\t' | b'\n' | b'\r' | 0x0c) {
                    i += 1;
                }
                Kind::Ws
            }
            b'/' if b.get(i + 1) == Some(&b'*') => {
                i = s[i + 2..].find("*/").map_or(b.len(), |e| i + 2 + e + 2);
                Kind::Comment
            }
            b'"' | b'\'' => {
                i += 1;
                while i < b.len() && b[i] != c {
                    i += if b[i] == b'\\' { 2 } else { 1 };
                }
                i = (i + 1).min(b.len());
                Kind::Str
            }
            b'#' if i + 1 < b.len() && (is_name_byte(b[i + 1]) || b[i + 1] == b'\\') => {
                i = name_end(i + 1);
                Kind::Hash
            }
            b'@' if i + 1 < b.len() && (is_name_start(b[i + 1]) || b[i + 1] == b'-') => {
                i = name_end(i + 1);
                Kind::AtKeyword
            }
            b'<' if s[i..].starts_with("<!--") => {
                i += 4;
                Kind::Cdo
            }
            b'-' if s[i..].starts_with("-->") => {
                i += 3;
                Kind::Cdc
            }
            _ if starts_number(b, i) => {
                if matches!(b[i], b'+' | b'-') {
                    i += 1;
                }
                while i < b.len() && b[i].is_ascii_digit() {
                    i += 1;
                }
                if i + 1 < b.len() && b[i] == b'.' && b[i + 1].is_ascii_digit() {
                    i += 1;
                    while i < b.len() && b[i].is_ascii_digit() {
                        i += 1;
                    }
                }
                if i + 1 < b.len()
                    && matches!(b[i], b'e' | b'E')
                    && (b[i + 1].is_ascii_digit()
                        || (matches!(b[i + 1], b'+' | b'-') && b.get(i + 2).is_some_and(u8::is_ascii_digit)))
                {
                    i += 2;
                    while i < b.len() && b[i].is_ascii_digit() {
                        i += 1;
                    }
                }
                if i < b.len() && b[i] == b'%' {
                    i += 1;
                } else if i < b.len() && (is_name_start(b[i]) || b[i] == b'-') {
                    i = name_end(i);
                }
                Kind::Number
            }
            _ if is_name_start(c)
                || c == b'\\'
                || (c == b'-' && b.get(i + 1).is_some_and(|&n| is_name_start(n) || n == b'-')) =>
            {
                i = name_end(i);
                if i < b.len() && b[i] == b'(' {
                    let name = &s[start..i];
                    i += 1;
                    if name.eq_ignore_ascii_case("url") {
                        let mut j = i;
                        while j < b.len() && b[j].is_ascii_whitespace() {
                            j += 1;
                        }
                        if j < b.len() && b[j] != b'"' && b[j] != b'\'' {
                            i = s[j..].find(')').map_or(b.len(), |e| j + e + 1);
                            out.push(Token { kind: Kind::Url, text: &s[start..i] });
                            continue;
                        }
                    }
                    Kind::Function
                } else {
                    Kind::Ident
                }
            }
            _ => {
                i += 1;
                match c {
                    b':' => Kind::Colon,
                    b';' => Kind::Semi,
                    b',' => Kind::Comma,
                    b'{' => Kind::LBrace,
                    b'}' => Kind::RBrace,
                    b'(' => Kind::LParen,
                    b')' => Kind::RParen,
                    b'[' => Kind::LBracket,
                    b']' => Kind::RBracket,
                    _ => {
                        // Keep multi-byte characters whole.
                        while i < b.len() && !s.is_char_boundary(i) {
                            i += 1;
                        }
                        Kind::Delim(c)
                    }
                }
            }
        };
        out.push(Token { kind, text: &s[start..i] });
    }
    out
}

fn starts_number(b: &[u8], i: usize) -> bool {
    let at = |k: usize| b.get(k).copied().unwrap_or(0);
    match b[i] {
        b'0'..=b'9' => true,
        b'.' => at(i + 1).is_ascii_digit(),
        b'+' | b'-' => at(i + 1).is_ascii_digit() || (at(i + 1) == b'.' && at(i + 2).is_ascii_digit()),
        _ => false,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Block {
    Rules,
    Declarations,
}

const RULE_AT_RULES: &[&str] = &[
    "media",
    "supports",
    "document",
    "-moz-document",
    "layer",
    "container",
    "scope",
    "keyframes",
    "-webkit-keyframes",
    "-moz-keyframes",
    "starting-style",
];

/// Minifies a stylesheet without restructuring it: comments (except `/*!`) and redundant
/// whitespace go, the last `;` of a block goes, and 6-digit hex colors in values shrink.
pub(crate) fn minify_stylesheet(css: &str) -> String {
    minify(&tokenize(css), Block::Rules)
}

fn minify(tokens: &[Token<'_>], outer: Block) -> String {
    let mut out = String::with_capacity(tokens.iter().map(|t| t.text.len()).sum());
    let mut stack = vec![outer];
    let mut pending_space = false;
    let mut prev: Option<Kind> = None;
    // Start of the current prelude (first significant token since `{`, `}` or `;`).
    let mut prelude_first: Option<Token<'_>> = None;
    // Inside a declaration: false before the property colon, true after it.
    let mut in_value = false;
    let mut paren_depth = 0usize;

    for tok in tokens {
        let block = *stack.last().unwrap_or(&outer);
        match tok.kind {
            Kind::Ws => {
                pending_space = true;
                continue;
            }
            Kind::Comment if !tok.text.starts_with("/*!") => {
                pending_space = true;
                continue;
            }
            Kind::Cdo | Kind::Cdc => {
                pending_space = true;
                continue;
            }
            _ => {}
        }
        let decl_colon = block == Block::Declarations && tok.kind == Kind::Colon && !in_value && paren_depth == 0;
        if pending_space && needs_space(prev, tok.kind, block, paren_depth, decl_colon) {
            out.push(' ');
        }
        pending_space = false;

        match tok.kind {
            Kind::LBrace => {
                let kind = match prelude_first {
                    Some(Token { kind: Kind::AtKeyword, text }) => {
                        let name = text[1..].to_ascii_lowercase();
                        if RULE_AT_RULES.contains(&name.as_str()) { Block::Rules } else { Block::Declarations }
                    }
                    _ => Block::Declarations,
                };
                stack.push(kind);
                prelude_first = None;
                in_value = false;
                out.push('{');
            }
            Kind::RBrace => {
                if out.ends_with(';') && block == Block::Declarations {
                    out.pop();
                }
                if stack.len() > 1 {
                    stack.pop();
                }
                prelude_first = None;
                in_value = false;
                out.push('}');
            }
            Kind::Semi => {
                prelude_first = None;
                in_value = false;
                if !out.ends_with(['{', ';']) && !out.is_empty() {
                    out.push(';');
                }
            }
            Kind::Colon if decl_colon => {
                in_value = true;
                out.push(':');
            }
            Kind::Hash if block == Block::Declarations && in_value => match color::shorten(tok.text) {
                Some(short) => out.push_str(&short),
                None => out.push_str(&tok.text.to_ascii_lowercase()),
            },
            _ => {
                if matches!(tok.kind, Kind::LParen | Kind::Function) {
                    paren_depth += 1;
                } else if tok.kind == Kind::RParen {
                    paren_depth = paren_depth.saturating_sub(1);
                }
                if prelude_first.is_none() && tok.kind != Kind::Comment {
                    prelude_first = Some(*tok);
                }
                out.push_str(tok.text);
            }
        }
        prev = Some(tok.kind);
    }
    if outer == Block::Declarations && out.ends_with(';') {
        out.pop();
    }
    out
}

/// Whether whitespace between `prev` and `next` must stay.
fn needs_space(prev: Option<Kind>, next: Kind, block: Block, paren_depth: usize, decl_colon: bool) -> bool {
    use Kind::*;
    let Some(prev) = prev else { return false };
    let punctuation = |k: Kind| matches!(k, LBrace | RBrace | Semi | Comma);
    if punctuation(prev) || punctuation(next) {
        return false;
    }
    let combinator = |k: Kind| {
        matches!(k, Delim(b'>') | Delim(b'~')) || (k == Delim(b'+') && block == Block::Rules && paren_depth == 0)
    };
    if combinator(prev) || combinator(next) {
        return false;
    }
    if next == RParen || matches!(prev, LParen | Function | Colon | Delim(b'!')) || next == Delim(b'!') {
        return false;
    }
    !decl_colon
}

/// What the stylesheets of a document do, for the optimizer's safety decisions.
#[derive(Debug, Clone, Default)]
pub(crate) struct CssInfo {
    /// At least one rule exists.
    pub present: bool,
    /// The styles cannot be fully analyzed (`@import`, external sheets): be maximally careful.
    pub opaque: bool,
    /// Element names in type selectors, lowercased.
    pub type_selectors: HashSet<String>,
    pub universal: bool,
    pub id_selectors: HashSet<String>,
    /// An id selector or `url()` uses CSS escapes, so its id is not known as written.
    pub escaped_ids: bool,
    pub class_selectors: bool,
    /// Attribute names in attribute selectors, lowercased.
    pub attr_selectors: HashSet<String>,
    /// Descendant, child or sibling combinators: element structure matters.
    pub combinators: bool,
    /// Structural pseudo-classes (`:nth-child`, `:first-child`, `:empty`, ...).
    pub structural: bool,
    /// Dynamic pseudo-classes (`:hover`, `:target`, ...).
    pub dynamic: bool,
    pub properties: HashSet<String>,
    /// The values rules give each property, as written.
    pub values: HashMap<String, Vec<String>>,
    /// Ids referenced with `url(#id)` from declarations.
    pub url_refs: HashSet<String>,
    pub animations: bool,
    /// Conditional rules (`@media`, `@supports`, ...).
    pub conditional: bool,
}

impl CssInfo {
    /// True when a rule may set property `name` on some element.
    pub(crate) fn sets(&self, name: &str) -> bool {
        self.opaque || self.properties.contains(name) || self.properties.contains("all")
    }

    /// True when changing the element tree shape (wrapping, unwrapping, removing, reordering
    /// elements) could change which rules match.
    pub(crate) fn structure_sensitive(&self) -> bool {
        self.opaque || self.combinators || self.structural
    }

    /// True when rules may match elements of this type. Names compare case-insensitively: a
    /// near miss is treated as a match.
    pub(crate) fn matches_type(&self, name: &str) -> bool {
        self.opaque || self.universal || self.type_selectors.contains(&name.to_ascii_lowercase())
    }

    /// True when rules may match elements by this attribute, so its presence and exact value
    /// must stay as written.
    pub(crate) fn matches_attribute(&self, name: &str) -> bool {
        self.opaque || self.attr_selectors.contains(&name.to_ascii_lowercase())
    }

    /// Merges what another stylesheet does.
    pub(crate) fn add(&mut self, css: &str) {
        analyze(&tokenize(css), self);
    }
}

/// Shorthand properties and the longhands they set. A rule setting either side changes what the
/// other's presentation attribute does.
const SHORTHANDS: &[(&str, &[&str])] = &[
    (
        "font",
        &[
            "font-family",
            "font-size",
            "font-style",
            "font-variant",
            "font-weight",
            "font-stretch",
            "line-height",
            "font-size-adjust",
            "font-kerning",
            "font-feature-settings",
            "font-variation-settings",
            "font-optical-sizing",
        ],
    ),
    ("marker", &["marker-start", "marker-mid", "marker-end"]),
    (
        "mask",
        &[
            "mask-image",
            "mask-mode",
            "mask-repeat",
            "mask-position",
            "mask-clip",
            "mask-origin",
            "mask-size",
            "mask-composite",
        ],
    ),
    (
        "text-decoration",
        &["text-decoration-line", "text-decoration-color", "text-decoration-style", "text-decoration-thickness"],
    ),
    ("overflow", &["overflow-x", "overflow-y"]),
    ("white-space", &["white-space-collapse", "text-wrap", "text-wrap-mode"]),
    (
        "font-variant",
        &["font-variant-ligatures", "font-variant-caps", "font-variant-numeric", "font-variant-east-asian"],
    ),
];

/// Pseudo-classes whose arguments are selectors (`:nth-child(2n of rect)` included).
const SELECTOR_FUNCTIONS: &[&str] = &[
    "is",
    "where",
    "not",
    "has",
    "matches",
    "-webkit-any",
    "-moz-any",
    "nth-child",
    "nth-last-child",
    "host",
    "host-context",
];

const STRUCTURAL: &[&str] = &[
    "first-child",
    "last-child",
    "only-child",
    "nth-child",
    "nth-last-child",
    "first-of-type",
    "last-of-type",
    "only-of-type",
    "nth-of-type",
    "nth-last-of-type",
    "empty",
    "root",
    "has",
];

fn analyze(tokens: &[Token<'_>], info: &mut CssInfo) {
    let sig: Vec<&Token<'_>> =
        tokens.iter().filter(|t| !matches!(t.kind, Kind::Comment | Kind::Cdo | Kind::Cdc)).collect();
    // (block kind, inside @keyframes)
    let mut stack = vec![(Block::Rules, false)];
    let mut prelude: Vec<&Token<'_>> = Vec::new();
    let mut i = 0;
    while i < sig.len() {
        let tok = sig[i];
        let (block, in_keyframes) = *stack.last().unwrap_or(&(Block::Rules, false));
        match tok.kind {
            Kind::LBrace => {
                let at = prelude.iter().find(|t| t.kind != Kind::Ws).filter(|t| t.kind == Kind::AtKeyword);
                let entry = match at {
                    Some(t) => {
                        let name = t.text[1..].to_ascii_lowercase();
                        let keyframes = name.ends_with("keyframes");
                        if keyframes {
                            info.animations = true;
                        }
                        if matches!(name.as_str(), "media" | "supports" | "container" | "document" | "-moz-document") {
                            info.conditional = true;
                        }
                        let kind =
                            if RULE_AT_RULES.contains(&name.as_str()) { Block::Rules } else { Block::Declarations };
                        (kind, keyframes)
                    }
                    None => {
                        if !in_keyframes {
                            selectors(&prelude, info);
                        }
                        (Block::Declarations, false)
                    }
                };
                info.present = true;
                stack.push(entry);
                prelude.clear();
            }
            Kind::RBrace => {
                if block == Block::Declarations {
                    declaration(&prelude, info);
                }
                if stack.len() > 1 {
                    stack.pop();
                }
                prelude.clear();
            }
            Kind::Semi => {
                if block == Block::Declarations {
                    declaration(&prelude, info);
                } else if let Some(t) = prelude.iter().find(|t| t.kind == Kind::AtKeyword) {
                    let name = t.text[1..].to_ascii_lowercase();
                    if name == "import" {
                        info.opaque = true;
                    }
                }
                prelude.clear();
            }
            _ => prelude.push(tok),
        }
        i += 1;
    }
    if !prelude.is_empty() && stack.last().is_some_and(|(b, _)| *b == Block::Declarations) {
        declaration(&prelude, info);
    }
}

fn declaration(tokens: &[&Token<'_>], info: &mut CssInfo) {
    let mut iter = tokens.iter().filter(|t| t.kind != Kind::Ws);
    let Some(name) = iter.next() else { return };
    if name.kind != Kind::Ident {
        return;
    }
    let prop = name.text.to_ascii_lowercase();
    if prop.starts_with("animation") || prop.starts_with("transition") {
        info.animations = true;
    }
    for id in url_ids(tokens) {
        info.escaped_ids |= id.contains('\\');
        info.url_refs.insert(id);
    }
    let value: String = tokens
        .iter()
        .skip_while(|t| t.kind != Kind::Colon)
        .skip(1)
        .filter(|t| t.kind != Kind::Comment)
        .map(|t| t.text)
        .collect();
    info.values.entry(prop.clone()).or_default().push(value.trim().to_owned());
    for (short, longs) in SHORTHANDS {
        if prop == *short {
            info.properties.extend(longs.iter().map(|l| (*l).to_owned()));
        } else if longs.contains(&prop.as_str()) {
            info.properties.insert((*short).to_owned());
        }
    }
    info.properties.insert(prop);
}

/// Ids referenced as `url(#id)` / `url("#id")` in tokens.
fn url_ids(tokens: &[&Token<'_>]) -> Vec<String> {
    let mut out = Vec::new();
    for (i, t) in tokens.iter().enumerate() {
        match t.kind {
            Kind::Url => {
                if let Some(id) = url_fragment(t.text) {
                    out.push(id.to_owned());
                }
            }
            Kind::Function if t.text.eq_ignore_ascii_case("url(") => {
                if let Some(s) = tokens[i + 1..].iter().find(|t| t.kind != Kind::Ws).filter(|t| t.kind == Kind::Str) {
                    let inner = &s.text[1..s.text.len().saturating_sub(1).max(1)];
                    if let Some(id) = inner.strip_prefix('#') {
                        out.push(id.to_owned());
                    }
                }
            }
            _ => {}
        }
    }
    out
}

/// `url( #id )` → `id`.
fn url_fragment(url_token: &str) -> Option<&str> {
    let inner = url_token.get(4..url_token.len().saturating_sub(1))?.trim();
    inner.strip_prefix('#')
}

fn selectors(prelude: &[&Token<'_>], info: &mut CssInfo) {
    let mut at_compound_start = true;
    let mut i = 0;
    let mut bracket = 0usize;
    // Per open parenthesis: whether it holds selectors (`:is(`) rather than arguments (`:lang(`).
    let mut parens: Vec<bool> = Vec::new();
    let next_significant = |i: usize| prelude[i..].iter().find(|t| t.kind != Kind::Ws);
    while i < prelude.len() {
        let t = prelude[i];
        let in_selectors = parens.last().is_none_or(|s| *s);
        match t.kind {
            Kind::LBracket => {
                bracket += 1;
                // `[name]`, `[ns|name]`: both idents are recorded.
                let mut j = i + 1;
                while let Some(tok) = prelude.get(j).filter(|t| !matches!(t.kind, Kind::RBracket | Kind::Delim(b'='))) {
                    if tok.kind == Kind::Ident {
                        info.attr_selectors.insert(tok.text.to_ascii_lowercase());
                    }
                    j += 1;
                }
            }
            Kind::RBracket => bracket = bracket.saturating_sub(1),
            _ if bracket > 0 => {}
            Kind::Function | Kind::LParen => {
                parens.push(false);
                at_compound_start = false;
            }
            Kind::RParen => {
                parens.pop();
                at_compound_start = false;
            }
            Kind::Ws => {
                let next = next_significant(i + 1);
                let prev = prelude[..i].iter().rev().find(|t| t.kind != Kind::Ws);
                let is_separator = |k: Option<&&Token<'_>>| {
                    k.is_none_or(|t| {
                        matches!(t.kind, Kind::Comma | Kind::Delim(b'>' | b'+' | b'~') | Kind::LParen | Kind::Function)
                    })
                };
                let closes = next.is_some_and(|t| t.kind == Kind::RParen);
                if in_selectors && !closes && !is_separator(next) && !is_separator(prev) {
                    info.combinators = true;
                }
                at_compound_start = true;
            }
            Kind::Delim(b'>' | b'+' | b'~') => {
                if in_selectors {
                    info.combinators = true;
                }
                at_compound_start = true;
            }
            Kind::Comma => at_compound_start = true,
            // `ns|type`: the type follows.
            Kind::Delim(b'|') => at_compound_start = true,
            Kind::Hash => {
                info.escaped_ids |= t.text.contains('\\');
                info.id_selectors.insert(t.text[1..].to_owned());
                at_compound_start = false;
            }
            Kind::Delim(b'.') => {
                info.class_selectors = true;
                at_compound_start = false;
                i += 1;
            }
            Kind::Delim(b'*') => {
                info.universal = true;
                at_compound_start = false;
            }
            Kind::Delim(b'&') => at_compound_start = false,
            Kind::Colon => {
                let mut j = i + 1;
                if prelude.get(j).is_some_and(|t| t.kind == Kind::Colon) {
                    j += 1;
                }
                at_compound_start = false;
                if let Some(p) = prelude.get(j) {
                    let name = p.text.trim_end_matches('(').to_ascii_lowercase();
                    if STRUCTURAL.contains(&name.as_str()) {
                        info.structural = true;
                    } else if !matches!(name.as_str(), "not" | "is" | "where" | "lang" | "dir") {
                        info.dynamic = true;
                    }
                    if p.kind == Kind::Function {
                        let holds_selectors = SELECTOR_FUNCTIONS.contains(&name.as_str());
                        parens.push(holds_selectors);
                        at_compound_start = holds_selectors;
                    }
                    i = j;
                }
            }
            Kind::Ident if at_compound_start && in_selectors => {
                info.type_selectors.insert(t.text.to_ascii_lowercase());
                at_compound_start = false;
            }
            _ => at_compound_start = false,
        }
        i += 1;
    }
}

/// Rewrites ids in a stylesheet: `#old` in selectors and `url(#old)` anywhere.
pub(crate) fn rewrite_stylesheet_ids(css: &str, map: &HashMap<String, String>) -> String {
    rewrite_ids(css, map, Block::Rules)
}

/// Rewrites `url(#old)` references in a declaration list or attribute value.
pub(crate) fn rewrite_declaration_ids(css: &str, map: &HashMap<String, String>) -> String {
    rewrite_ids(css, map, Block::Declarations)
}

fn rewrite_ids(css: &str, map: &HashMap<String, String>, outer: Block) -> String {
    let tokens = tokenize(css);
    let mut out = String::with_capacity(css.len());
    let mut depth_decl = outer == Block::Declarations;
    let mut stack = vec![outer];
    let mut prelude_at = false;
    let mut after_url_fn = false;
    for tok in &tokens {
        match tok.kind {
            Kind::LBrace => {
                let kind = if prelude_at { Block::Rules } else { Block::Declarations };
                stack.push(kind);
                depth_decl = kind == Block::Declarations;
                prelude_at = false;
                out.push('{');
            }
            Kind::RBrace => {
                if stack.len() > 1 {
                    stack.pop();
                }
                depth_decl = *stack.last().unwrap_or(&outer) == Block::Declarations;
                out.push('}');
            }
            Kind::AtKeyword => {
                let name = tok.text[1..].to_ascii_lowercase();
                prelude_at = RULE_AT_RULES.contains(&name.as_str());
                out.push_str(tok.text);
            }
            Kind::Hash if !depth_decl => match map.get(&tok.text[1..]) {
                Some(new) => {
                    out.push('#');
                    out.push_str(new);
                }
                None => out.push_str(tok.text),
            },
            Kind::Url => match url_fragment(tok.text).and_then(|id| map.get(id)) {
                Some(new) => {
                    out.push_str("url(#");
                    out.push_str(new);
                    out.push(')');
                }
                None => out.push_str(tok.text),
            },
            Kind::Str if after_url_fn => {
                let q = &tok.text[..1];
                let inner = tok.text.get(1..tok.text.len().saturating_sub(1)).unwrap_or("");
                match inner.strip_prefix('#').and_then(|id| map.get(id)) {
                    Some(new) => {
                        out.push_str(q);
                        out.push('#');
                        out.push_str(new);
                        out.push_str(q);
                    }
                    None => out.push_str(tok.text),
                }
            }
            _ => out.push_str(tok.text),
        }
        if tok.kind != Kind::Ws {
            after_url_fn = tok.kind == Kind::Function && tok.text.eq_ignore_ascii_case("url(");
        }
    }
    out
}

/// Ids referenced with `url(#id)` in an attribute value or declaration list.
pub(crate) fn value_url_ids(value: &str) -> Vec<String> {
    if !value.contains("url") && !value.contains("URL") {
        return Vec::new();
    }
    let tokens = tokenize(value);
    let refs: Vec<&Token<'_>> = tokens.iter().collect();
    url_ids(&refs)
}

/// One `name: value` of a declaration list.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Declaration {
    /// Lowercase property name.
    pub name: String,
    /// Minified value without `!important`.
    pub value: String,
    pub important: bool,
}

/// Parses a `style` attribute. Returns `None` when any part is not a well-formed declaration,
/// so callers leave such values untouched.
pub(crate) fn parse_declarations(s: &str) -> Option<Vec<Declaration>> {
    let tokens = tokenize(s);
    let mut out = Vec::new();
    let mut depth = 0usize;
    let mut start = 0;
    for (i, t) in tokens.iter().enumerate() {
        match t.kind {
            Kind::LParen | Kind::Function | Kind::LBracket => depth += 1,
            Kind::RParen | Kind::RBracket => depth = depth.saturating_sub(1),
            Kind::LBrace | Kind::RBrace => return None,
            Kind::Semi if depth == 0 => {
                if let Some(d) = one_declaration(&tokens[start..i])? {
                    out.push(d);
                }
                start = i + 1;
            }
            _ => {}
        }
    }
    if let Some(d) = one_declaration(&tokens[start..])? {
        out.push(d);
    }
    Some(out)
}

/// `Some(None)` for an empty part, `None` for a malformed one.
fn one_declaration(tokens: &[Token<'_>]) -> Option<Option<Declaration>> {
    let sig: Vec<&Token<'_>> = tokens.iter().filter(|t| !matches!(t.kind, Kind::Ws | Kind::Comment)).collect();
    if sig.is_empty() {
        return Some(None);
    }
    if sig.len() < 2 || sig[0].kind != Kind::Ident || sig[1].kind != Kind::Colon {
        return None;
    }
    let colon = tokens.iter().position(|t| t.kind == Kind::Colon)?;
    let mut value_tokens: Vec<Token<'_>> = tokens[colon + 1..].to_vec();
    let mut important = false;
    let sig_value: Vec<usize> = value_tokens
        .iter()
        .enumerate()
        .filter(|(_, t)| !matches!(t.kind, Kind::Ws | Kind::Comment))
        .map(|(i, _)| i)
        .collect();
    if sig_value.len() >= 2 {
        let (a, b) = (sig_value[sig_value.len() - 2], sig_value[sig_value.len() - 1]);
        if value_tokens[a].kind == Kind::Delim(b'!')
            && value_tokens[b].kind == Kind::Ident
            && value_tokens[b].text.eq_ignore_ascii_case("important")
        {
            important = true;
            value_tokens.truncate(a);
        }
    }
    let mut value = String::new();
    let mut pending = false;
    for t in &value_tokens {
        match t.kind {
            Kind::Ws | Kind::Comment => pending = true,
            _ => {
                if pending
                    && !value.is_empty()
                    && !value.ends_with([',', '('])
                    && t.kind != Kind::Comma
                    && t.kind != Kind::RParen
                {
                    value.push(' ');
                }
                pending = false;
                if t.kind == Kind::Hash {
                    match color::shorten(t.text) {
                        Some(short) => value.push_str(&short),
                        None => value.push_str(&t.text.to_ascii_lowercase()),
                    }
                } else {
                    value.push_str(t.text);
                }
            }
        }
    }
    if value.is_empty() {
        return None;
    }
    Some(Some(Declaration { name: sig[0].text.to_ascii_lowercase(), value, important }))
}

/// Serializes declarations as `a:b;c:d!important`.
pub(crate) fn write_declarations(decls: &[Declaration]) -> String {
    let mut out = String::new();
    for (i, d) in decls.iter().enumerate() {
        if i > 0 {
            out.push(';');
        }
        out.push_str(&d.name);
        out.push(':');
        out.push_str(&d.value);
        if d.important {
            out.push_str("!important");
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn minifies_conservatively() {
        let css = "/* c */ .a , .b > path:hover { fill : #FF0000 ; stroke-width : 2px ; }\n\
                   @media (min-width: 100px) and (max-width:200px) { g .c { fill: url( #grad ) } }\n\
                   /*! keep */ text { font: 12px/1.5 \"Open Sans\", sans-serif; width: calc(1px + 2px) }";
        let out = minify_stylesheet(css);
        assert_eq!(
            out,
            ".a,.b>path:hover{fill:red;stroke-width:2px}@media (min-width:100px) and (max-width:200px){g .c{fill:url( #grad )}}/*! keep */ text{font:12px/1.5 \"Open Sans\",sans-serif;width:calc(1px + 2px)}"
        );
    }

    #[test]
    fn selector_whitespace_is_significant() {
        assert_eq!(minify_stylesheet("a :hover{x:y}"), "a :hover{x:y}");
        assert_eq!(minify_stylesheet("a/**/b{x:y}"), "a b{x:y}");
        assert_eq!(minify_stylesheet("a + b{x:y}"), "a+b{x:y}");
    }

    #[test]
    fn analysis() {
        let mut info = CssInfo::default();
        info.add("#logo, .cls rect:first-child { fill: url(#g1) } path{stroke:red} [data-x=\"1\"]{opacity:.5} @keyframes k { from { opacity: 0 } }");
        assert!(info.present);
        assert!(info.id_selectors.contains("logo"));
        assert!(info.type_selectors.contains("rect"));
        assert!(info.type_selectors.contains("path"));
        assert!(!info.type_selectors.contains("from"));
        assert!(info.attr_selectors.contains("data-x"));
        assert!(info.combinators && info.structural && info.class_selectors && info.animations);
        assert!(info.url_refs.contains("g1"));
        assert!(info.sets("fill") && info.sets("opacity") && !info.sets("stroke-width"));
        let mut simple = CssInfo::default();
        simple.add(".a{fill:red}");
        assert!(!simple.structure_sensitive());
        let mut imported = CssInfo::default();
        imported.add("@import url(x.css);");
        assert!(imported.opaque);
    }

    #[test]
    fn selector_details() {
        let mut info = CssInfo::default();
        info.add(":is(linearGradient, g circle) stop{x:y} :not(ellipse){x:y} svg|polygon{x:y} :nth-child(2n + 1 of line){x:y}");
        for t in ["lineargradient", "g", "circle", "stop", "ellipse", "svg", "polygon", "line"] {
            assert!(info.type_selectors.contains(t), "{t} missing from {:?}", info.type_selectors);
        }
        assert!(info.matches_type("linearGradient") && !info.matches_type("rect"));
        assert!(info.combinators);
        let mut args = CssInfo::default();
        args.add("rect:lang(en){x:y} path:nth-of-type(2n + 1){x:y}");
        assert!(!args.combinators && !args.type_selectors.contains("en"));
        let mut attrs = CssInfo::default();
        attrs.add("[fill=red]{x:y} [xlink|href^='#a']{x:y}");
        assert!(attrs.matches_attribute("fill") && attrs.matches_attribute("href") && !attrs.matches_attribute("red"));
        let mut escaped = CssInfo::default();
        escaped.add("#a\\:b{x:y}");
        assert!(escaped.escaped_ids);
        let mut shorthand = CssInfo::default();
        shorthand.add("text{font:12px serif} path{mask-image:none}");
        assert!(shorthand.sets("font-size") && shorthand.sets("font-family") && shorthand.sets("mask"));
        assert!(!shorthand.sets("marker-end"));
    }

    #[test]
    fn declarations() {
        let d =
            parse_declarations(" fill : #FFFFFF ; stroke:url( #a ) ;font-family: 'A B', serif !important;").unwrap();
        assert_eq!(d.len(), 3);
        assert_eq!(d[0], Declaration { name: "fill".into(), value: "#fff".into(), important: false });
        assert_eq!(d[2].value, "'A B',serif");
        assert!(d[2].important);
        assert_eq!(write_declarations(&d), "fill:#fff;stroke:url( #a );font-family:'A B',serif!important");
        assert!(parse_declarations("fill").is_none());
        assert!(parse_declarations("a{b:c}").is_none());
        assert_eq!(parse_declarations("").unwrap(), vec![]);
    }

    #[test]
    fn id_rewriting() {
        let map: HashMap<String, String> = [("grad".into(), "a".into()), ("logo".into(), "b".into())].into();
        assert_eq!(
            rewrite_stylesheet_ids("#logo{fill:url(#grad)}rect{fill:url(\"#grad\");color:#abc}", &map),
            "#b{fill:url(#a)}rect{fill:url(\"#a\");color:#abc}"
        );
        assert_eq!(rewrite_declaration_ids("fill:url( #grad )", &map), "fill:url(#a)");
        assert_eq!(value_url_ids("url(#x) none"), vec!["x".to_owned()]);
        assert_eq!(value_url_ids("url('#y')"), vec!["y".to_owned()]);
    }
}
