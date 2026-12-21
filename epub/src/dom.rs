//! Content documents parsed leniently into a small arena, with the byte
//! offsets [`feuillet_flow::tree`] needs for locations.
//!
//! html5ever gives no source positions, so the input is fed to its tokenizer
//! in pieces split before every `<` and `&` and after every `>`: whatever the
//! tree builder creates while a piece is being fed came from that piece.
//!
//! The files are XHTML read as HTML, so a self-closing tag of an element that
//! isn't void (`<a id="x"/>`, `<script src="…"/>`, `<div/>`) is closed right
//! away instead of swallowing what follows.

use std::borrow::Cow;
use std::cell::{Cell, RefCell};

use html5ever::tendril::StrTendril;
use html5ever::tokenizer::{
    BufferQueue, EndTag, StartTag, Tag, TagToken, Token, TokenSink, TokenSinkResult, Tokenizer,
    TokenizerOpts,
};
use html5ever::tree_builder::{
    ElementFlags, NodeOrText, QuirksMode, TreeBuilder, TreeBuilderOpts, TreeSink,
};
use html5ever::{Attribute, QualName, TokenizerResult, local_name, ns};

pub type Id = usize;

pub struct Dom {
    pub nodes: Vec<Node>,
}

pub struct Node {
    pub parent: Option<Id>,
    pub children: Vec<Id>,
    pub data: Data,
}

pub enum Data {
    Document,
    Element(Element),
    Text(Text),
    Other,
}

pub struct Element {
    pub name: QualName,
    /// Local names (an `xlink:href` is `href`) and values, in source order.
    pub attrs: Vec<(String, String)>,
    /// Offset of the opening tag's `<`.
    pub source: u32,
}

pub struct Text {
    pub text: String,
    pub start: u32,
    pub end: u32,
}

impl Element {
    pub fn attr(&self, name: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    /// The local name, lowercase as html5ever leaves HTML and SVG names
    /// except SVG's camel-cased ones.
    pub fn local(&self) -> &str {
        &self.name.local
    }

    pub fn is_html(&self) -> bool {
        self.name.ns == ns!(html)
    }
}

impl Dom {
    pub const ROOT: Id = 0;

    pub fn element(&self, id: Id) -> Option<&Element> {
        match &self.nodes[id].data {
            Data::Element(element) => Some(element),
            _ => None,
        }
    }

    /// The first element named `name` in document order under `from`.
    pub fn find(&self, from: Id, name: &str) -> Option<Id> {
        let mut stack = vec![from];
        while let Some(id) = stack.pop() {
            if self.element(id).is_some_and(|e| e.local() == name) {
                return Some(id);
            }
            stack.extend(self.nodes[id].children.iter().rev());
        }
        None
    }

    /// Every node under `from` (itself included) in document order.
    pub fn descendants(&self, from: Id) -> impl Iterator<Item = Id> + '_ {
        let mut stack = vec![from];
        std::iter::from_fn(move || {
            let id = stack.pop()?;
            stack.extend(self.nodes[id].children.iter().rev());
            Some(id)
        })
    }

    /// The concatenated text under `from`.
    pub fn text_content(&self, from: Id) -> String {
        let mut text = String::new();
        for id in self.descendants(from) {
            if let Data::Text(t) = &self.nodes[id].data {
                text.push_str(&t.text);
            }
        }
        text
    }
}

/// Decodes a content document's bytes: UTF-8 (lossily), or UTF-16 with a
/// byte order mark. Returns the text and the offset of its first byte in the
/// file, past a UTF-8 byte order mark. Source offsets, and so locations,
/// count bytes of this UTF-8 text: the file's own bytes when it is UTF-8,
/// but not a UTF-16 file's.
pub fn decode(bytes: &[u8]) -> (Cow<'_, str>, u32) {
    if let Some(rest) = bytes.strip_prefix(b"\xEF\xBB\xBF") {
        return (String::from_utf8_lossy(rest), 3);
    }
    let utf16 = |big: bool| {
        let units = bytes[2..].as_chunks::<2>().0.iter().map(|&pair| {
            if big {
                u16::from_be_bytes(pair)
            } else {
                u16::from_le_bytes(pair)
            }
        });
        Cow::Owned(
            char::decode_utf16(units)
                .map(|c| c.unwrap_or('\u{FFFD}'))
                .collect(),
        )
    };
    if bytes.starts_with(b"\xFF\xFE") {
        return (utf16(false), 0);
    }
    if bytes.starts_with(b"\xFE\xFF") {
        return (utf16(true), 0);
    }
    (String::from_utf8_lossy(bytes), 0)
}

/// Parses a document. `base` is the offset in the file of `text`'s first
/// byte.
pub fn parse(text: &str, base: u32) -> Dom {
    let sink = Sink {
        nodes: RefCell::new(vec![Node {
            parent: None,
            children: Vec::new(),
            data: Data::Document,
        }]),
        tag_start: Cell::new(base),
        piece: Cell::new((base, base)),
        reference: Cell::new(None),
    };
    let builder = TreeBuilder::new(
        sink,
        TreeBuilderOpts {
            // No scripts run, so `<noscript>` holds markup to show.
            scripting_enabled: false,
            ..TreeBuilderOpts::default()
        },
    );
    let tokenizer = Tokenizer::new(
        Xhtml(builder),
        TokenizerOpts {
            // `decode` took the byte order mark off; the tokenizer would
            // take a U+FEFF off the start of every piece.
            discard_bom: false,
            ..TokenizerOpts::default()
        },
    );
    let queue = BufferQueue::default();
    let bytes = text.as_bytes();
    let mut start = 0;
    let feed = |start: usize, end: usize| {
        let sink = &tokenizer.sink.0.sink;
        let at = |n: usize| base.saturating_add(n.min(u32::MAX as usize) as u32);
        sink.piece.set((at(start), at(end)));
        match bytes[start] {
            b'<' => sink.tag_start.set(at(start)),
            b'&' => sink.reference.set(Some(at(start))),
            _ => {}
        }
        queue.push_back(StrTendril::from_slice(&text[start..end]));
        while let TokenizerResult::Script(_) = tokenizer.feed(&queue) {}
        if bytes[end - 1] == b'>' {
            // A tag ended: a reference still pending was in an attribute.
            sink.reference.set(None);
        }
    };
    for (i, &byte) in bytes.iter().enumerate() {
        match byte {
            b'<' | b'&' if i > start => {
                feed(start, i);
                start = i;
            }
            b'>' => {
                feed(start, i + 1);
                start = i + 1;
            }
            _ => {}
        }
    }
    if start < bytes.len() {
        feed(start, bytes.len());
    }
    tokenizer.end();
    let Xhtml(builder) = tokenizer.sink;
    let mut nodes = builder.sink.nodes.into_inner();
    for node in &mut nodes {
        if let Data::Text(t) = &mut node.data {
            // The newline the parser drops after `<pre>`.
            let at = t.start.saturating_sub(base) as usize;
            let skip = match &bytes[at.min(bytes.len())..] {
                [b'\r', b'\n', ..] => 2,
                [b'\n' | b'\r', ..] => 1,
                _ => 0,
            };
            if skip > 0 && !t.text.starts_with(['\n', '\r']) {
                t.start = (t.start + skip).min(t.end);
            }
        }
    }
    Dom { nodes }
}

const VOID: &[&str] = &[
    "area", "base", "br", "col", "embed", "hr", "img", "input", "link", "meta", "source", "track",
    "wbr", "param", "keygen", "basefont", "bgsound", "frame",
];

/// Closes self-closing HTML elements, as an XML parser would.
struct Xhtml(TreeBuilder<Id, Sink>);

impl TokenSink for Xhtml {
    type Handle = Id;

    fn process_token(&self, token: Token, line: u64) -> TokenSinkResult<Id> {
        match token {
            TagToken(tag)
                if tag.kind == StartTag
                    && tag.self_closing
                    && !VOID.contains(&&*tag.name)
                    && tag.name != local_name!("svg")
                    && tag.name != local_name!("math")
                    && !self
                        .0
                        .adjusted_current_node_present_but_not_in_html_namespace() =>
            {
                let name = tag.name.clone();
                // A raw text element's start asks the tokenizer to switch
                // state; it is closed at once, so the end tag's answer stands.
                let _ = self.0.process_token(TagToken(tag), line);
                self.0.process_token(
                    TagToken(Tag {
                        kind: EndTag,
                        name,
                        self_closing: false,
                        attrs: Vec::new(),
                        had_duplicate_attributes: false,
                    }),
                    line,
                )
            }
            token => self.0.process_token(token, line),
        }
    }

    fn end(&self) {
        self.0.end();
    }

    fn adjusted_current_node_present_but_not_in_html_namespace(&self) -> bool {
        self.0
            .adjusted_current_node_present_but_not_in_html_namespace()
    }
}

struct Sink {
    nodes: RefCell<Vec<Node>>,
    /// Offset of the `<` of the tag being tokenized.
    tag_start: Cell<u32>,
    /// The piece of input being fed.
    piece: Cell<(u32, u32)>,
    /// Where a character reference starts whose character hasn't been
    /// appended yet: the tokenizer may emit it while a later piece is fed.
    reference: Cell<Option<u32>>,
}

impl Sink {
    fn push(&self, data: Data) -> Id {
        let mut nodes = self.nodes.borrow_mut();
        nodes.push(Node {
            parent: None,
            children: Vec::new(),
            data,
        });
        nodes.len() - 1
    }

    fn detach(nodes: &mut [Node], id: Id) {
        if let Some(parent) = nodes[id].parent.take() {
            nodes[parent].children.retain(|&child| child != id);
        }
    }

    /// Inserts at `index` among `parent`'s children, merging text into a
    /// text node just before.
    fn insert(&self, parent: Id, index: usize, child: NodeOrText<Id>) {
        let (piece_start, piece_end) = self.piece.get();
        let mut nodes = self.nodes.borrow_mut();
        match child {
            NodeOrText::AppendNode(id) => {
                Self::detach(&mut nodes, id);
                let index = index.min(nodes[parent].children.len());
                nodes[parent].children.insert(index, id);
                nodes[id].parent = Some(parent);
            }
            NodeOrText::AppendText(text) => {
                let piece_start = self
                    .reference
                    .take()
                    .map_or(piece_start, |r| r.min(piece_start));
                let index = index.min(nodes[parent].children.len());
                if let Some(&before) = index
                    .checked_sub(1)
                    .and_then(|i| nodes[parent].children.get(i))
                    && let Data::Text(previous) = &mut nodes[before].data
                {
                    previous.text.push_str(&text);
                    previous.end = previous.end.max(piece_end);
                    return;
                }
                nodes.push(Node {
                    parent: Some(parent),
                    children: Vec::new(),
                    data: Data::Text(Text {
                        text: text.to_string(),
                        start: piece_start,
                        end: piece_end,
                    }),
                });
                let id = nodes.len() - 1;
                let index = index.min(nodes[parent].children.len());
                nodes[parent].children.insert(index, id);
            }
        }
    }
}

pub struct Name<'a>(std::cell::Ref<'a, Vec<Node>>, Id);

impl html5ever::tree_builder::ElemName for Name<'_> {
    fn ns(&self) -> &html5ever::Namespace {
        match &self.0[self.1].data {
            Data::Element(e) => &e.name.ns,
            _ => &EMPTY.ns,
        }
    }

    fn local_name(&self) -> &html5ever::LocalName {
        match &self.0[self.1].data {
            Data::Element(e) => &e.name.local,
            _ => &EMPTY.local,
        }
    }
}

impl std::fmt::Debug for Name<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        use html5ever::tree_builder::ElemName;
        write!(f, "{}", &**self.local_name())
    }
}

static EMPTY: std::sync::LazyLock<QualName> =
    std::sync::LazyLock::new(|| QualName::new(None, ns!(), local_name!("")));

impl TreeSink for Sink {
    type Handle = Id;
    type Output = Self;
    type ElemName<'a> = Name<'a>;

    fn finish(self) -> Self {
        self
    }

    fn parse_error(&self, _msg: Cow<'static, str>) {}

    fn get_document(&self) -> Id {
        Dom::ROOT
    }

    fn elem_name<'a>(&'a self, target: &'a Id) -> Name<'a> {
        Name(self.nodes.borrow(), *target)
    }

    fn create_element(&self, name: QualName, attrs: Vec<Attribute>, _: ElementFlags) -> Id {
        let attrs = attrs
            .into_iter()
            .map(|a| (attr_name(&a), a.value.to_string()))
            .collect();
        self.push(Data::Element(Element {
            name,
            attrs,
            source: self.tag_start.get(),
        }))
    }

    fn create_comment(&self, _text: StrTendril) -> Id {
        self.push(Data::Other)
    }

    fn create_pi(&self, _target: StrTendril, _data: StrTendril) -> Id {
        self.push(Data::Other)
    }

    fn append(&self, parent: &Id, child: NodeOrText<Id>) {
        self.insert(*parent, usize::MAX, child);
    }

    fn append_based_on_parent_node(&self, element: &Id, prev: &Id, child: NodeOrText<Id>) {
        if self.nodes.borrow()[*element].parent.is_some() {
            self.append_before_sibling(element, child);
        } else {
            self.append(prev, child);
        }
    }

    fn append_doctype_to_document(&self, _: StrTendril, _: StrTendril, _: StrTendril) {}

    fn get_template_contents(&self, target: &Id) -> Id {
        *target
    }

    fn same_node(&self, x: &Id, y: &Id) -> bool {
        x == y
    }

    fn set_quirks_mode(&self, _mode: QuirksMode) {}

    fn append_before_sibling(&self, sibling: &Id, child: NodeOrText<Id>) {
        let (parent, index) = {
            let nodes = self.nodes.borrow();
            let Some(parent) = nodes[*sibling].parent else {
                return;
            };
            let index = nodes[parent]
                .children
                .iter()
                .position(|c| c == sibling)
                .unwrap_or(0);
            (parent, index)
        };
        if let NodeOrText::AppendNode(id) = &child {
            // Detaching first may shift the sibling left.
            let mut nodes = self.nodes.borrow_mut();
            Self::detach(&mut nodes, *id);
            let index = nodes[parent]
                .children
                .iter()
                .position(|c| c == sibling)
                .unwrap_or(0);
            drop(nodes);
            return self.insert(parent, index, child);
        }
        self.insert(parent, index, child);
    }

    fn add_attrs_if_missing(&self, target: &Id, attrs: Vec<Attribute>) {
        let mut nodes = self.nodes.borrow_mut();
        if let Data::Element(element) = &mut nodes[*target].data {
            for attr in attrs {
                let name = attr_name(&attr);
                if element.attr(&name).is_none() {
                    element.attrs.push((name, attr.value.to_string()));
                }
            }
        }
    }

    fn remove_from_parent(&self, target: &Id) {
        Self::detach(&mut self.nodes.borrow_mut(), *target);
    }

    fn reparent_children(&self, node: &Id, new_parent: &Id) {
        let mut nodes = self.nodes.borrow_mut();
        let children = std::mem::take(&mut nodes[*node].children);
        for &child in &children {
            nodes[child].parent = Some(*new_parent);
        }
        nodes[*new_parent].children.extend(children);
    }
}

fn attr_name(attr: &Attribute) -> String {
    let local = &*attr.name.local;
    // `xml:lang` keeps its prefix on HTML elements and loses it on foreign
    // ones; name both the same.
    match local {
        "xml:lang" => "lang".into(),
        _ if attr.name.ns == ns!(xml) && local == "lang" => "lang".into(),
        _ => local.into(),
    }
}
