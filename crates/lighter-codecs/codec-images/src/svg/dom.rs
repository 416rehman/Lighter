//! A small mutable XML tree built from `roxmltree`, borrowing names and unescaped values from
//! the source text, so optimization passes can rewrite it and the writer can serialize it with
//! the original prefixes.

use std::borrow::Cow;

use lighter_plugin_sdk::CodecError;
use roxmltree as xml;

pub(crate) const SVG_NS: &str = "http://www.w3.org/2000/svg";
pub(crate) const XLINK_NS: &str = "http://www.w3.org/1999/xlink";
pub(crate) const XML_NS: &str = "http://www.w3.org/XML/1998/namespace";

/// Deepest element nesting accepted. Passes recurse per level, so this bounds stack use.
pub(crate) const MAX_DEPTH: usize = 256;
/// Most XML nodes parsed from one document.
pub(crate) const MAX_NODES: u32 = 4_000_000;

/// Namespaces of editors that store private data in SVG files. Their elements and attributes
/// never affect rendering.
const EDITOR_NAMESPACES: &[&str] = &[
    "http://www.inkscape.org/namespaces/inkscape",
    "http://sodipodi.sourceforge.net/DTD/sodipodi-0.dtd",
    "http://inkscape.sourceforge.net/DTD/sodipodi-0.dtd",
    "http://ns.adobe.com/AdobeIllustrator/10.0/",
    "http://ns.adobe.com/AdobeSVGViewerExtensions/3.0/",
    "http://ns.adobe.com/Extensibility/1.0/",
    "http://ns.adobe.com/Flows/1.0/",
    "http://ns.adobe.com/ImageReplacement/1.0/",
    "http://ns.adobe.com/GenericCustomNamespace/1.0/",
    "http://ns.adobe.com/XPath/1.0/",
    "http://ns.adobe.com/Graphs/1.0/",
    "http://ns.adobe.com/Variables/1.0/",
    "http://ns.adobe.com/SaveForWeb/1.0/",
    "http://ns.adobe.com/xap/1.0/",
    "http://ns.adobe.com/xap/1.0/mm/",
    "http://ns.adobe.com/xap/1.0/sType/ResourceRef#",
    "http://www.bohemiancoding.com/sketch/ns",
    "http://www.serif.com/",
    "https://www.figma.com/figma/ns",
    "http://www.figma.com/figma/ns",
    "http://taptrix.com/vectorillustrator/svg_extensions",
    "http://www.vector.evaxdesign.sk",
    "adobe:ns:meta/",
    "http://krita.org/namespaces/svg/krita",
    "https://boxy-svg.com",
    "https://vectornator.io",
    "http://www.vectornator.io",
    "http://www.corel.com/coreldraw/odm/2003",
    "http://schemas.microsoft.com/visio/2003/SVGExtensions/",
    "http://www.designer.io/gravit",
    "http://www.gravit.io/",
    "http://purl.org/dc/elements/1.1/",
    "http://purl.org/dc/terms/",
    "http://creativecommons.org/ns#",
    "http://web.resource.org/cc/",
    "http://www.w3.org/1999/02/22-rdf-syntax-ns#",
];

/// The namespaces the optimizer distinguishes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Ns {
    /// No namespace (ordinary SVG attributes).
    None,
    Svg,
    XLink,
    Xml,
    /// Editor-private or metadata vocabularies (Inkscape, Illustrator, RDF, Dublin Core, ...).
    Editor,
    Other,
}

impl Ns {
    fn classify(uri: Option<&str>) -> Ns {
        match uri {
            None => Ns::None,
            Some(SVG_NS) => Ns::Svg,
            Some(XLINK_NS) => Ns::XLink,
            Some(XML_NS) => Ns::Xml,
            Some(u) if EDITOR_NAMESPACES.contains(&u) => Ns::Editor,
            Some(_) => Ns::Other,
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct Document<'a> {
    /// Comments and processing instructions before the root element.
    pub prolog: Vec<Node<'a>>,
    pub root: Element<'a>,
    /// Comments and processing instructions after the root element.
    pub epilog: Vec<Node<'a>>,
    /// The root `<svg>` has no namespace (an inline-HTML snippet saved as a file). Unprefixed
    /// elements are then treated as SVG, and renders inject the namespace.
    pub implicit_svg_ns: bool,
}

#[derive(Debug, Clone)]
pub(crate) enum Node<'a> {
    Element(Element<'a>),
    Text(Cow<'a, str>),
    Comment(Cow<'a, str>),
    Pi { target: &'a str, value: Option<&'a str> },
}

impl<'a> Node<'a> {
    pub(crate) fn as_element(&self) -> Option<&Element<'a>> {
        match self {
            Node::Element(e) => Some(e),
            _ => None,
        }
    }

    pub(crate) fn as_element_mut(&mut self) -> Option<&mut Element<'a>> {
        match self {
            Node::Element(e) => Some(e),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct NsDecl<'a> {
    pub prefix: Option<&'a str>,
    pub uri: Cow<'a, str>,
}

#[derive(Debug, Clone)]
pub(crate) struct Attr<'a> {
    pub prefix: Option<&'a str>,
    pub name: &'a str,
    pub ns: Ns,
    pub value: Cow<'a, str>,
}

impl Attr<'_> {
    /// An unprefixed attribute with this local name.
    pub(crate) fn is(&self, name: &str) -> bool {
        self.ns == Ns::None && self.name == name
    }
}

#[derive(Debug, Clone)]
pub(crate) struct Element<'a> {
    pub prefix: Option<&'a str>,
    pub name: &'a str,
    pub ns: Ns,
    pub ns_decls: Vec<NsDecl<'a>>,
    pub attrs: Vec<Attr<'a>>,
    pub children: Vec<Node<'a>>,
}

impl<'a> Element<'a> {
    /// An SVG element with this local name.
    pub(crate) fn is(&self, name: &str) -> bool {
        self.ns == Ns::Svg && self.name == name
    }

    pub(crate) fn is_any(&self, names: &[&str]) -> bool {
        self.ns == Ns::Svg && names.contains(&self.name)
    }

    /// Value of an unprefixed attribute.
    pub(crate) fn attr(&self, name: &str) -> Option<&str> {
        self.attrs.iter().find(|a| a.is(name)).map(|a| a.value.as_ref())
    }

    pub(crate) fn has_attr(&self, name: &str) -> bool {
        self.attrs.iter().any(|a| a.is(name))
    }

    /// Sets an unprefixed attribute, keeping its position when it exists.
    pub(crate) fn set_attr(&mut self, name: &'a str, value: impl Into<Cow<'a, str>>) {
        let value = value.into();
        match self.attrs.iter_mut().find(|a| a.is(name)) {
            Some(a) => a.value = value,
            None => self.attrs.push(Attr { prefix: None, name, ns: Ns::None, value }),
        }
    }

    pub(crate) fn remove_attr(&mut self, name: &str) -> Option<Cow<'a, str>> {
        let i = self.attrs.iter().position(|a| a.is(name))?;
        Some(self.attrs.remove(i).value)
    }

    /// `href` or `xlink:href`.
    pub(crate) fn href(&self) -> Option<&str> {
        self.attrs
            .iter()
            .find(|a| (a.ns == Ns::XLink || a.ns == Ns::None) && a.name == "href")
            .map(|a| a.value.as_ref())
    }

    pub(crate) fn elements(&self) -> impl Iterator<Item = &Element<'a>> {
        self.children.iter().filter_map(Node::as_element)
    }

    pub(crate) fn elements_mut(&mut self) -> impl Iterator<Item = &mut Element<'a>> {
        self.children.iter_mut().filter_map(Node::as_element_mut)
    }

    /// True when the element has text that is not only whitespace.
    pub(crate) fn has_significant_text(&self) -> bool {
        self.children.iter().any(|n| matches!(n, Node::Text(t) if !is_xml_whitespace(t)))
    }

    /// Visits this element and all descendant elements.
    pub(crate) fn walk<'s>(&'s self, f: &mut impl FnMut(&'s Element<'a>)) {
        f(self);
        for child in self.elements() {
            child.walk(f);
        }
    }

    /// True when `pred` holds for this element or any descendant.
    pub(crate) fn any(&self, pred: &impl Fn(&Element<'a>) -> bool) -> bool {
        pred(self) || self.elements().any(|c| c.any(pred))
    }
}

pub(crate) fn is_xml_whitespace(s: &str) -> bool {
    s.bytes().all(|b| matches!(b, b' ' | b'\t' | b'\n' | b'\r'))
}

/// Parses `text` into a [`Document`]. `text` must already be checked by
/// [`super::entities::check`] so DTD entity expansion is bounded.
pub(crate) fn parse(text: &str) -> Result<Document<'_>, CodecError> {
    let options = xml::ParsingOptions { allow_dtd: true, nodes_limit: MAX_NODES, ..Default::default() };
    let doc = xml::Document::parse_with_options(text, options).map_err(|e| match e {
        xml::Error::NodesLimitReached => CodecError::LimitExceeded(format!("SVG has more than {MAX_NODES} XML nodes")),
        xml::Error::EntityReferenceLoop(pos) => {
            CodecError::LimitExceeded(format!("recursive or exponential entity references at {pos}"))
        }
        other => CodecError::Corrupt(format!("malformed XML: {other}")),
    })?;
    let root = doc.root_element();
    if root.tag_name().name() != "svg" {
        return Err(CodecError::Unsupported(format!("the root element is <{}>, not <svg>", root.tag_name().name())));
    }
    let implicit_svg_ns = match root.tag_name().namespace() {
        Some(SVG_NS) => false,
        None => true,
        Some(other) => {
            return Err(CodecError::Unsupported(format!(
                "the root <svg> element is in namespace {other}, not {SVG_NS}"
            )));
        }
    };
    let builder = Builder { text, implicit_svg_ns };
    let mut prolog = Vec::new();
    let mut epilog = Vec::new();
    let mut seen_root = false;
    let mut built_root = None;
    for node in doc.root().children() {
        if node.is_element() {
            built_root = Some(builder.element(node, 1)?);
            seen_root = true;
            continue;
        }
        if let Some(n) = builder.misc(node) {
            if seen_root { epilog.push(n) } else { prolog.push(n) }
        }
    }
    let root = built_root.ok_or_else(|| CodecError::Corrupt("document has no root element".into()))?;
    Ok(Document { prolog, root, epilog, implicit_svg_ns })
}

struct Builder<'a> {
    text: &'a str,
    implicit_svg_ns: bool,
}

impl<'a> Builder<'a> {
    fn misc(&self, node: xml::Node<'_, 'a>) -> Option<Node<'a>> {
        match node.node_type() {
            xml::NodeType::Comment => node.text_storage().map(|s| Node::Comment(storage(s))),
            xml::NodeType::PI => node.pi().map(|pi| Node::Pi { target: pi.target, value: pi.value }),
            xml::NodeType::Text => node.text_storage().map(|s| Node::Text(storage(s))),
            _ => None,
        }
    }

    fn element(&self, node: xml::Node<'_, 'a>, depth: usize) -> Result<Element<'a>, CodecError> {
        if depth > MAX_DEPTH {
            return Err(CodecError::LimitExceeded(format!("elements are nested deeper than {MAX_DEPTH} levels")));
        }
        let tag = node.tag_name();
        let mut ns = Ns::classify(tag.namespace());
        if ns == Ns::None && self.implicit_svg_ns {
            ns = Ns::Svg;
        }
        let prefix = self.element_prefix(node);

        let parent_ns: Vec<(Option<&str>, &str)> = node
            .parent()
            .filter(xml::Node::is_element)
            .map(|p| p.namespaces().map(|n| (n.name(), n.uri())).collect())
            .unwrap_or_default();
        let ns_decls = node
            .namespaces()
            .filter(|n| n.name() != Some("xml") && !parent_ns.contains(&(n.name(), n.uri())))
            .map(|n| NsDecl { prefix: n.name(), uri: Cow::Owned(n.uri().to_owned()) })
            .collect();

        let attrs = node
            .attributes()
            .map(|a| Attr {
                prefix: self.attr_prefix(node, &a),
                name: a.name(),
                ns: Ns::classify(a.namespace()),
                value: storage(a.value_storage()),
            })
            .collect();

        let mut children = Vec::new();
        for child in node.children() {
            if child.is_element() {
                children.push(Node::Element(self.element(child, depth + 1)?));
            } else if let Some(n) = self.misc(child) {
                children.push(n);
            }
        }
        Ok(Element { prefix, name: tag.name(), ns, ns_decls, attrs, children })
    }

    /// The prefix as written in the source, falling back to an in-scope prefix for the element's
    /// namespace when the element came from an entity expansion.
    fn element_prefix(&self, node: xml::Node<'_, 'a>) -> Option<&'a str> {
        let local = node.tag_name().name();
        let written = self.text.get(node.range().start..).and_then(|rest| {
            let rest = rest.strip_prefix('<')?;
            let end = rest.find(|c: char| c.is_whitespace() || c == '/' || c == '>')?;
            Some(&rest[..end])
        });
        match written.map(|q| q.split_once(':')) {
            Some(Some((p, l))) if l == local => Some(p),
            Some(None) if written == Some(local) => None,
            _ => node.tag_name().namespace().and_then(|uri| node.lookup_prefix(uri)),
        }
    }

    fn attr_prefix(&self, node: xml::Node<'_, 'a>, attr: &xml::Attribute<'_, 'a>) -> Option<&'a str> {
        let written = self.text.get(attr.range_qname());
        match written.map(|q| q.split_once(':')) {
            Some(Some((p, l))) if l == attr.name() => Some(p),
            Some(None) if written == Some(attr.name()) => None,
            _ => attr.namespace().and_then(|uri| node.lookup_prefix(uri)),
        }
    }
}

fn storage<'a>(s: &xml::StringStorage<'a>) -> Cow<'a, str> {
    match s {
        xml::StringStorage::Borrowed(b) => Cow::Borrowed(b),
        xml::StringStorage::Owned(o) => Cow::Owned(o.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_prefixes_and_declarations() {
        let src = r##"<?xml version="1.0"?><!-- c --><svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink" xmlns:inkscape="http://www.inkscape.org/namespaces/inkscape"><g inkscape:label="L"><use xlink:href="#a"/></g></svg>"##;
        let doc = parse(src).unwrap();
        assert_eq!(doc.prolog.len(), 1);
        assert_eq!(doc.root.ns_decls.len(), 3);
        let g = doc.root.elements().next().unwrap();
        assert!(g.is("g"));
        assert_eq!(g.attrs[0].prefix, Some("inkscape"));
        assert_eq!(g.attrs[0].ns, Ns::Editor);
        let u = g.elements().next().unwrap();
        assert_eq!(u.href(), Some("#a"));
        assert_eq!(u.attrs[0].prefix, Some("xlink"));
    }

    #[test]
    fn rejects_non_svg_roots_and_deep_nesting() {
        assert!(matches!(parse("<html/>"), Err(CodecError::Unsupported(_))));
        assert!(matches!(parse("<svg"), Err(CodecError::Corrupt(_))));
        let deep = format!("<svg xmlns='{SVG_NS}'>{}{}</svg>", "<g>".repeat(400), "</g>".repeat(400));
        assert!(matches!(parse(&deep), Err(CodecError::LimitExceeded(_))));
        let doc = parse("<svg><rect/></svg>").unwrap();
        assert!(doc.implicit_svg_ns);
        assert!(doc.root.elements().next().unwrap().is("rect"));
    }
}
