//! Minified XML serialization of a [`Document`].

use super::dom::{Document, Element, Node, SVG_NS};

/// Raw-text elements whose content is written as CDATA when that is shorter than escaping.
const RAW_TEXT: &[&str] = &["style", "script"];

pub(crate) struct WriteOptions {
    /// Adds `xmlns="http://www.w3.org/2000/svg"` to a namespace-less root (rendering only).
    pub inject_svg_ns: bool,
}

pub(crate) fn write(doc: &Document<'_>, options: &WriteOptions) -> String {
    let mut out = String::with_capacity(4096);
    for node in &doc.prolog {
        node_out(&mut out, node, Content::Text);
    }
    element(&mut out, &doc.root, options.inject_svg_ns && doc.implicit_svg_ns);
    for node in &doc.epilog {
        node_out(&mut out, node, Content::Text);
    }
    out
}

/// How character data of the current element is written.
#[derive(Clone, Copy, PartialEq)]
enum Content {
    Text,
    Style,
    Script,
}

fn node_out(out: &mut String, node: &Node<'_>, content: Content) {
    match node {
        Node::Element(e) => element(out, e, false),
        Node::Text(t) if content != Content::Text => raw(out, t, content == Content::Script),
        Node::Text(t) => text(out, t),
        Node::Comment(c) => {
            out.push_str("<!--");
            out.push_str(c);
            out.push_str("-->");
        }
        Node::Pi { target, value } => {
            out.push_str("<?");
            out.push_str(target);
            if let Some(v) = value {
                out.push(' ');
                out.push_str(v);
            }
            out.push_str("?>");
        }
    }
}

fn element(out: &mut String, e: &Element<'_>, inject_ns: bool) {
    out.push('<');
    qname(out, e.prefix, e.name);
    if inject_ns {
        out.push_str(" xmlns=\"");
        out.push_str(SVG_NS);
        out.push('"');
    }
    for d in &e.ns_decls {
        out.push_str(" xmlns");
        if let Some(p) = d.prefix {
            out.push(':');
            out.push_str(p);
        }
        out.push('=');
        attr_value(out, &d.uri);
    }
    for a in &e.attrs {
        out.push(' ');
        qname(out, a.prefix, a.name);
        out.push('=');
        attr_value(out, &a.value);
    }
    if e.children.is_empty() {
        out.push_str("/>");
        return;
    }
    out.push('>');
    let content = match e.name {
        "style" if e.is_any(RAW_TEXT) => Content::Style,
        "script" if e.is_any(RAW_TEXT) => Content::Script,
        _ => Content::Text,
    };
    for child in &e.children {
        node_out(out, child, content);
    }
    out.push_str("</");
    qname(out, e.prefix, e.name);
    out.push('>');
}

fn qname(out: &mut String, prefix: Option<&str>, name: &str) {
    if let Some(p) = prefix {
        out.push_str(p);
        out.push(':');
    }
    out.push_str(name);
}

/// Writes a quoted attribute value, choosing the quote that needs fewer escapes.
fn attr_value(out: &mut String, v: &str) {
    let quote = if v.contains('"') && !v.contains('\'') { '\'' } else { '"' };
    out.push(quote);
    for c in v.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '"' if quote == '"' => out.push_str("&quot;"),
            '\'' if quote == '\'' => out.push_str("&apos;"),
            // Literal whitespace other than space is normalized to a space by XML parsers.
            '\n' => out.push_str("&#10;"),
            '\r' => out.push_str("&#13;"),
            '\t' => out.push_str("&#9;"),
            c => out.push(c),
        }
    }
    out.push(quote);
}

fn text(out: &mut String, t: &str) {
    let mut prev = ['\0', '\0'];
    for c in t.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' if prev == [']', ']'] => out.push_str("&gt;"),
            '\r' => out.push_str("&#13;"),
            c => out.push(c),
        }
        prev = [prev[1], c];
    }
}

/// Text of `<style>`/`<script>`: CDATA when it needs escaping and CDATA is shorter. Scripts
/// always use CDATA then, so their source stays readable as written.
fn raw(out: &mut String, t: &str, script: bool) {
    let needs_escape = t.contains(['<', '&']) || t.contains("]]>") || t.contains('\r');
    if !needs_escape {
        out.push_str(t);
        return;
    }
    let escapes = t.matches(['<', '&']).count() * 4;
    let sections = 1 + t.matches("]]>").count();
    if t.contains('\r') || (!script && escapes <= sections * 12) {
        text(out, t);
        return;
    }
    out.push_str("<![CDATA[");
    out.push_str(&t.replace("]]>", "]]]]><![CDATA[>"));
    out.push_str("]]>");
}

#[cfg(test)]
mod tests {
    use super::super::dom::parse;
    use super::*;

    fn roundtrip(src: &str) -> String {
        write(&parse(src).unwrap(), &WriteOptions { inject_svg_ns: false })
    }

    #[test]
    fn minimal_serialization() {
        assert_eq!(
            roundtrip(r#"<svg xmlns="http://www.w3.org/2000/svg"><g id='a "b"'><rect width="1"></rect></g></svg>"#),
            r#"<svg xmlns="http://www.w3.org/2000/svg"><g id='a "b"'><rect width="1"/></g></svg>"#
        );
        assert_eq!(
            roundtrip("<svg><text>a &lt; b &amp;&amp; c ]]&gt;</text></svg>"),
            "<svg><text>a &lt; b &amp;&amp; c ]]&gt;</text></svg>"
        );
        assert_eq!(roundtrip("<svg><desc title='a&#10;b'/></svg>"), "<svg><desc title=\"a&#10;b\"/></svg>");
    }

    #[test]
    fn script_text_round_trips() {
        let src = "<svg><script><![CDATA[if (a < b && c) { x = ']]]]><![CDATA[>'; }]]></script></svg>";
        let out = roundtrip(src);
        let doc = parse(&out).unwrap();
        let Node::Text(t) = &doc.root.elements().next().unwrap().children[0] else { panic!() };
        assert_eq!(t, "if (a < b && c) { x = ']]>'; }");
    }
}
