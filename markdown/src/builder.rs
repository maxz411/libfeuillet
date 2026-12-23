//! Walks pulldown-cmark's events and builds the styled tree as it goes: a
//! stack of open elements, each closed into its parent by its end event.

use std::collections::HashMap;
use std::collections::HashSet;
use std::ops::Range;
use std::sync::Arc;

use feuillet_flow::Heading;
use feuillet_flow::tree::{
    Body, Display, Element, Image, Length, Marker, Math, Node, Section, Style, Target, Text,
    TextAlign, VerticalAlign,
};
use feuillet_page::Resources;
use pulldown_cmark::{Alignment, BlockQuoteKind, Event, LinkType, Options, Parser, Tag, TagEnd};

use crate::html::{self, Token, Tokenizer};
use crate::style::{self, Sheet};

/// What the parse produced.
pub struct Built {
    pub section: Section,
    pub title: Option<String>,
    pub contents: Vec<Heading>,
    pub images: HashMap<Arc<str>, Arc<[u8]>>,
}

pub fn build(source: &str, resources: Option<&dyn Resources>) -> Built {
    let options = Options::ENABLE_TABLES
        | Options::ENABLE_FOOTNOTES
        | Options::ENABLE_STRIKETHROUGH
        | Options::ENABLE_TASKLISTS
        | Options::ENABLE_MATH
        | Options::ENABLE_GFM
        | Options::ENABLE_YAML_STYLE_METADATA_BLOCKS;
    let mut builder = Builder::new(resources);
    for (event, range) in Parser::new_ext(source, options).into_offset_iter() {
        builder.event(source, event, range);
    }
    builder.finish()
}

enum Kind {
    Body,
    Markdown,
    Heading {
        level: u8,
        text: String,
    },
    List {
        next: Option<u64>,
    },
    Table {
        aligns: Vec<TextAlign>,
    },
    Row {
        column: usize,
    },
    CodeBlock,
    Footnote {
        label: String,
    },
    /// An element opened by a raw HTML tag, closed by its end tag or by the
    /// end of the Markdown element around it.
    Html {
        tag: String,
        header: bool,
    },
}

struct Frame {
    kind: Kind,
    display: Display,
    style: Arc<Style>,
    id: Option<Arc<str>>,
    link: Option<Target>,
    source: u32,
    children: Vec<Node>,
    /// Opened past [`MAX_DEPTH`]: its children join its parent's.
    flat: bool,
    /// A table's captions, laid out before it.
    captions: Vec<Node>,
}

/// How deep elements nest in the tree built, so laying out never recurses
/// further; content nested deeper joins the element at this depth.
const MAX_DEPTH: usize = 64;

impl Frame {
    fn new(kind: Kind, display: Display, style: Arc<Style>, source: u32) -> Self {
        Self {
            kind,
            display,
            style,
            id: None,
            link: None,
            source,
            children: Vec::new(),
            flat: false,
            captions: Vec::new(),
        }
    }
}

struct FootnoteRefs {
    number: usize,
    id: Arc<str>,
    first_reference: Arc<str>,
    references: usize,
}

struct FootnoteBody {
    source: u32,
    style: Arc<Style>,
    children: Vec<Node>,
}

struct ImageCapture {
    destination: String,
    alt: String,
    source: u32,
    depth: usize,
}

struct Builder<'a> {
    resources: Option<&'a dyn Resources>,
    sheet: Sheet,
    stack: Vec<Frame>,
    ids: HashSet<Arc<str>>,
    headings: Vec<(u8, Heading)>,
    first_heading: Option<String>,
    front_matter: Option<String>,
    footnote_refs: HashMap<String, FootnoteRefs>,
    footnote_order: Vec<String>,
    footnote_bodies: HashMap<String, FootnoteBody>,
    image: Option<ImageCapture>,
    in_metadata: bool,
    tokenizer: Tokenizer,
    /// The bytes each path read through `resources` gave, by path.
    read: HashMap<String, Option<Arc<[u8]>>>,
    images: HashMap<Arc<str>, Arc<[u8]>>,
}

impl<'a> Builder<'a> {
    fn new(resources: Option<&'a dyn Resources>) -> Self {
        let mut sheet = Sheet::new();
        let body = Frame::new(Kind::Body, Display::Block, sheet.body(), 0);
        Self {
            resources,
            sheet,
            stack: vec![body],
            ids: HashSet::new(),
            headings: Vec::new(),
            first_heading: None,
            front_matter: None,
            footnote_refs: HashMap::new(),
            footnote_order: Vec::new(),
            footnote_bodies: HashMap::new(),
            image: None,
            in_metadata: false,
            tokenizer: Tokenizer::default(),
            read: HashMap::new(),
            images: HashMap::new(),
        }
    }

    fn top(&mut self) -> &mut Frame {
        self.stack.last_mut().expect("the body is never closed")
    }

    fn style(&self) -> Arc<Style> {
        self.stack.last().expect("the body").style.clone()
    }

    fn push(&mut self, kind: Kind, display: Display, style: Arc<Style>, source: u32) {
        let mut frame = Frame::new(kind, display, style, source);
        // Frames above a flat one are flat too, so this counts the others.
        frame.flat = self.stack.len() >= MAX_DEPTH;
        self.stack.push(frame);
    }

    fn push_node(&mut self, node: Node) {
        self.top().children.push(node);
    }

    fn event(&mut self, source: &str, event: Event<'_>, range: Range<usize>) {
        let start = range.start as u32;
        if let Some(image) = &mut self.image {
            match event {
                Event::Start(_) => image.depth += 1,
                Event::End(TagEnd::Image) if image.depth == 0 => {
                    let image = self.image.take().expect("capturing");
                    let node = self.image_node(&image.destination, image.alt, image.source, None);
                    self.push_node(node);
                }
                Event::End(_) => image.depth -= 1,
                Event::Text(text) | Event::Code(text) | Event::InlineMath(text) => {
                    image.alt.push_str(&text)
                }
                Event::SoftBreak | Event::HardBreak => image.alt.push(' '),
                _ => {}
            }
            return;
        }
        if self.in_metadata {
            match event {
                Event::End(TagEnd::MetadataBlock(_)) => self.in_metadata = false,
                Event::Text(text) => self
                    .front_matter
                    .get_or_insert_with(String::new)
                    .push_str(&text),
                _ => {}
            }
            return;
        }
        match event {
            Event::Start(tag) => self.start(tag, start),
            Event::End(tag) => self.end(tag),
            Event::Text(text) => self.text(source, &text, range),
            Event::Code(text) => {
                let style = self.sheet.code(&self.style());
                self.push(Kind::Markdown, Display::Inline, style, start);
                self.text(source, &text, range);
                self.close();
            }
            Event::InlineMath(tex) => {
                self.heading_text(&tex);
                let style = self.sheet.plain(&self.style());
                self.math(tex.into_string(), false, Display::Inline, style, start);
            }
            Event::DisplayMath(tex) => {
                self.heading_text(&tex);
                let style = self.sheet.display_math(&self.style());
                self.math(tex.into_string(), true, Display::Block, style, start);
            }
            Event::Html(raw) | Event::InlineHtml(raw) => {
                for token in self.tokenizer.feed(&raw, start, range.end as u32) {
                    self.html(token);
                }
            }
            Event::FootnoteReference(label) => self.footnote_reference(&label, range),
            Event::SoftBreak => {
                self.heading_text(" ");
                self.push_text("\n".into(), range);
            }
            Event::HardBreak => {
                self.heading_text(" ");
                self.push_node(Node::Break);
            }
            Event::Rule => {
                let style = self.sheet.rule(&self.style());
                self.push(Kind::Markdown, Display::Block, style, start);
                self.close();
            }
            Event::TaskListMarker(checked) => {
                if let Some(item) = self
                    .stack
                    .iter_mut()
                    .rev()
                    .find(|frame| matches!(frame.display, Display::ListItem(_)))
                {
                    item.display = Display::ListItem(Marker::Task { checked });
                }
            }
        }
    }

    fn start(&mut self, tag: Tag<'_>, start: u32) {
        let parent = self.style();
        match tag {
            Tag::Paragraph => {
                let style = self.sheet.paragraph(&parent);
                self.push(Kind::Markdown, Display::Block, style, start);
            }
            Tag::Heading { level, .. } => {
                let level = level as u8;
                let style = self.sheet.heading(&parent, level);
                self.push(
                    Kind::Heading {
                        level,
                        text: String::new(),
                    },
                    Display::Block,
                    style,
                    start,
                );
            }
            Tag::BlockQuote(kind) => {
                let style = self.sheet.quote(&parent, kind);
                self.push(Kind::Markdown, Display::Block, style.clone(), start);
                if let Some(kind) = kind {
                    self.alert_title(&style, kind, start);
                }
            }
            Tag::CodeBlock(_) => {
                let style = self.sheet.code_block(&parent);
                self.push(Kind::CodeBlock, Display::Block, style, start);
            }
            Tag::List(first) => {
                let nested = self
                    .stack
                    .iter()
                    .any(|frame| matches!(frame.kind, Kind::List { .. }));
                let style = self.sheet.list(&parent, nested);
                self.push(Kind::List { next: first }, Display::Block, style, start);
            }
            Tag::Item => {
                let depth = self
                    .stack
                    .iter()
                    .filter(|frame| matches!(frame.kind, Kind::List { .. }))
                    .count();
                let marker = match &mut self.top().kind {
                    Kind::List { next: Some(number) } => {
                        let marker = Marker::Text(format!("{number}.").into());
                        *number += 1;
                        marker
                    }
                    _ => match depth {
                        0 | 1 => Marker::Disc,
                        2 => Marker::Circle,
                        _ => Marker::Square,
                    },
                };
                let style = self.sheet.item(&parent);
                self.push(Kind::Markdown, Display::ListItem(marker), style, start);
            }
            Tag::FootnoteDefinition(label) => {
                let style = self.sheet.footnotes(&self.stack[0].style.clone());
                let style = self.sheet.plain(&style);
                self.push(
                    Kind::Footnote {
                        label: label.to_lowercase(),
                    },
                    Display::Block,
                    style,
                    start,
                );
            }
            Tag::Table(aligns) => {
                let aligns = aligns
                    .into_iter()
                    .map(|align| match align {
                        Alignment::None => TextAlign::Start,
                        Alignment::Left => TextAlign::Left,
                        Alignment::Center => TextAlign::Center,
                        Alignment::Right => TextAlign::Right,
                    })
                    .collect();
                let style = self.sheet.table(&parent);
                self.push(
                    Kind::Table { aligns },
                    Display::Table { collapse: true },
                    style,
                    start,
                );
            }
            Tag::TableHead | Tag::TableRow => {
                let header = matches!(tag, Tag::TableHead);
                let style = self.sheet.row(&parent);
                self.push(
                    Kind::Row { column: 0 },
                    Display::TableRow { header },
                    style,
                    start,
                );
            }
            Tag::TableCell => {
                let (column, header) = match self.stack.last_mut() {
                    Some(Frame {
                        kind: Kind::Row { column },
                        display: Display::TableRow { header },
                        ..
                    }) => {
                        *column += 1;
                        (*column - 1, *header)
                    }
                    _ => (0, false),
                };
                let align = self
                    .stack
                    .iter()
                    .rev()
                    .find_map(|frame| match &frame.kind {
                        Kind::Table { aligns } => aligns.get(column).copied(),
                        _ => None,
                    })
                    .unwrap_or(TextAlign::Start);
                let style = self.sheet.cell(&parent, header, align);
                self.push(
                    Kind::Markdown,
                    Display::TableCell {
                        columns: 1,
                        rows: 1,
                    },
                    style,
                    start,
                );
            }
            Tag::Emphasis => {
                let style = self.sheet.emphasis(&parent);
                self.inline(style, start);
            }
            Tag::Strong => {
                let style = self.sheet.strong(&parent);
                self.inline(style, start);
            }
            Tag::Strikethrough => {
                let style = self.sheet.strikethrough(&parent);
                self.inline(style, start);
            }
            Tag::Superscript | Tag::Subscript => {
                let align = if matches!(tag, Tag::Superscript) {
                    VerticalAlign::Super
                } else {
                    VerticalAlign::Sub
                };
                let style = self.sheet.shifted(&parent, align);
                self.inline(style, start);
            }
            Tag::Link {
                link_type,
                dest_url,
                ..
            } => {
                let destination = if link_type == LinkType::Email {
                    format!("mailto:{dest_url}")
                } else {
                    dest_url.into_string()
                };
                let style = self.sheet.link(&parent);
                self.inline(style, start);
                self.top().link = Some(target(&destination));
            }
            Tag::Image { dest_url, .. } => {
                self.image = Some(ImageCapture {
                    destination: dest_url.into_string(),
                    alt: String::new(),
                    source: start,
                    depth: 0,
                });
            }
            Tag::MetadataBlock(_) => self.in_metadata = true,
            // HTML blocks open nothing: their tags do.
            Tag::HtmlBlock => {}
            Tag::DefinitionList | Tag::DefinitionListTitle | Tag::DefinitionListDefinition => {
                let style = self.sheet.paragraph(&parent);
                self.push(Kind::Markdown, Display::Block, style, start);
            }
        }
    }

    fn inline(&mut self, style: Arc<Style>, start: u32) {
        self.push(Kind::Markdown, Display::Inline, style, start);
    }

    fn end(&mut self, tag: TagEnd) {
        match tag {
            TagEnd::HtmlBlock | TagEnd::Image | TagEnd::MetadataBlock(_) => {}
            _ => {
                while matches!(self.top().kind, Kind::Html { .. }) {
                    self.close();
                }
                self.close();
            }
        }
    }

    /// Closes the top element into its parent.
    fn close(&mut self) {
        if self.stack.len() == 1 {
            return;
        }
        let mut frame = self.stack.pop().expect("more than the body");
        let caption = matches!(&frame.kind, Kind::Html { tag, .. } if tag == "caption");
        match frame.kind {
            Kind::Heading { level, text } => {
                let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
                let id = self.unique(&slug(&text));
                if level == 1 && self.first_heading.is_none() && !text.is_empty() {
                    self.first_heading = Some(text.clone());
                }
                self.headings.push((
                    level,
                    Heading {
                        title: text,
                        target: Some(Target::Internal {
                            section: 0,
                            id: Some(id.clone()),
                        }),
                        children: Vec::new(),
                    },
                ));
                frame.id = Some(id);
            }
            Kind::CodeBlock => {
                if let Some(Node::Text(last)) = frame.children.last_mut()
                    && last.text.ends_with('\n')
                {
                    last.text.pop();
                    last.source.end = last.source.end.saturating_sub(1).max(last.source.start);
                }
            }
            Kind::Footnote { label } => {
                self.footnote_bodies.entry(label).or_insert(FootnoteBody {
                    source: frame.source,
                    style: frame.style,
                    children: frame.children,
                });
                return;
            }
            Kind::Html { header: true, .. } => frame.display = Display::TableRow { header: true },
            _ => {}
        }
        if frame.flat {
            self.top().children.extend(frame.children);
            self.top().children.extend(frame.captions);
            return;
        }
        let captions = std::mem::take(&mut frame.captions);
        let element = Element {
            display: frame.display,
            style: frame.style,
            body: Body::Children(frame.children),
            id: frame.id,
            link: frame.link,
            source: frame.source,
        };
        // A caption goes beside its table, before it, as in the EPUB tree.
        if caption && matches!(self.top().display, Display::Table { .. }) {
            self.top().captions.push(Node::Element(element));
            return;
        }
        for node in captions {
            self.push_node(node);
        }
        self.push_node(Node::Element(element));
    }

    fn heading_text(&mut self, text: &str) {
        if let Some(Kind::Heading { text: heading, .. }) = self
            .stack
            .iter_mut()
            .rev()
            .map(|frame| &mut frame.kind)
            .find(|kind| matches!(kind, Kind::Heading { .. }))
        {
            heading.push_str(text);
        }
    }

    fn text(&mut self, source: &str, text: &str, range: Range<usize>) {
        if text.is_empty() {
            return;
        }
        self.heading_text(text);
        // The text's own bytes within the event's range, which for a code
        // span also covers the backticks.
        let range = source
            .get(range.clone())
            .and_then(|written| written.find(text))
            .map(|at| range.start + at..range.start + at + text.len())
            .unwrap_or(range);
        self.push_text(text.to_owned(), range);
    }

    fn push_text(&mut self, text: String, range: Range<usize>) {
        self.push_node(Node::Text(Text {
            text,
            source: range.start as u32..range.end as u32,
        }));
    }

    fn math(&mut self, tex: String, display: bool, kind: Display, style: Arc<Style>, start: u32) {
        self.push_node(Node::Element(Element {
            display: kind,
            style,
            body: Body::Math(Math { tex, display }),
            id: None,
            link: None,
            source: start,
        }));
    }

    fn alert_title(&mut self, quote: &Style, kind: BlockQuoteKind, start: u32) {
        let style = self.sheet.alert_title(quote, kind);
        self.push_node(Node::Element(Element {
            display: Display::Block,
            style,
            body: Body::Children(vec![Node::Text(Text {
                text: style::alert_title(kind).into(),
                source: start..start,
            })]),
            id: None,
            link: None,
            source: start,
        }));
    }

    /// An image element, reading a local image through the host on first
    /// use. Its `source` key is the destination as written.
    fn image_node(
        &mut self,
        destination: &str,
        alt: String,
        start: u32,
        size: Option<(Length, Length)>,
    ) -> Node {
        let key: Arc<str> = destination.into();
        if let Some(path) = local_path(destination) {
            let bytes = match self.read.get(&path) {
                Some(bytes) => bytes.clone(),
                None => {
                    let bytes = self
                        .resources
                        .and_then(|resources| resources.read(&path))
                        .map(Arc::from);
                    self.read.insert(path, bytes.clone());
                    bytes
                }
            };
            if let Some(bytes) = bytes {
                self.images.insert(key.clone(), bytes);
            }
        }
        let parent = self.style();
        let style = match size {
            Some((width, height)) => self.sheet.sized(&parent, width, height),
            None => self.sheet.plain(&parent),
        };
        Node::Element(Element {
            display: Display::Inline,
            style,
            body: Body::Image(Image { source: key, alt }),
            id: None,
            link: None,
            source: start,
        })
    }

    fn footnote_reference(&mut self, label: &str, range: Range<usize>) {
        let label = label.to_lowercase();
        if !self.footnote_refs.contains_key(&label) {
            let id = self.unique(&format!("fn-{label}"));
            let first_reference = self.unique(&format!("fnref-{label}"));
            self.footnote_order.push(label.clone());
            self.footnote_refs.insert(
                label.clone(),
                FootnoteRefs {
                    number: self.footnote_order.len(),
                    id,
                    first_reference,
                    references: 0,
                },
            );
        }
        let refs = self.footnote_refs.get_mut(&label).expect("just added");
        refs.references += 1;
        let (number, target_id, references, first) = (
            refs.number,
            refs.id.clone(),
            refs.references,
            refs.first_reference.clone(),
        );
        let id = if references == 1 {
            first
        } else {
            self.unique(&format!("fnref-{label}-{references}"))
        };
        let style = self.sheet.footnote_reference(&self.style());
        self.push_node(Node::Element(Element {
            display: Display::Inline,
            style,
            body: Body::Children(vec![Node::Text(Text {
                text: number.to_string(),
                source: range.start as u32..range.end as u32,
            })]),
            id: Some(id),
            link: Some(Target::Internal {
                section: 0,
                id: Some(target_id),
            }),
            source: range.start as u32,
        }));
    }

    /// An id not used yet in the file: `base`, else `base-1`, `base-2`…
    fn unique(&mut self, base: &str) -> Arc<str> {
        let mut candidate = base.to_owned();
        let mut n = 0;
        while self.ids.contains(candidate.as_str()) {
            n += 1;
            candidate = format!("{base}-{n}");
        }
        let id: Arc<str> = candidate.into();
        self.ids.insert(id.clone());
        id
    }

    /// An HTML `id` as written, unless another element already has it.
    fn claim(&mut self, id: &str) -> Option<Arc<str>> {
        if id.is_empty() || self.ids.contains(id) {
            return None;
        }
        let id: Arc<str> = id.into();
        self.ids.insert(id.clone());
        Some(id)
    }

    fn html(&mut self, token: Token) {
        match token {
            Token::Text { text, start, end } => {
                let top = self.stack.last().expect("the body");
                let opens_block = match top.children.last() {
                    None => true,
                    Some(Node::Element(element)) => element.display != Display::Inline,
                    Some(_) => false,
                };
                let tabular = matches!(
                    top.display,
                    Display::Table { .. } | Display::TableRow { .. }
                );
                if text.trim().is_empty() && (opens_block || tabular) {
                    return;
                }
                self.heading_text(&text);
                self.push_text(text, start as usize..end as usize);
            }
            Token::Start(tag) => self.html_start(tag),
            Token::End { name, .. } => self.html_end(&name),
        }
    }

    fn html_start(&mut self, tag: html::Tag) {
        let parent = self.style();
        let start = tag.start;
        let (display, style) = match tag.name.as_str() {
            "br" => {
                self.push_node(Node::Break);
                return;
            }
            "img" => {
                let Some(destination) = tag.attribute("src") else {
                    return;
                };
                let size = (
                    pixels(tag.attribute("width")),
                    pixels(tag.attribute("height")),
                );
                let alt = tag.attribute("alt").unwrap_or_default().to_owned();
                let node = self.image_node(destination, alt, start, Some(size));
                self.push_node(node);
                return;
            }
            "hr" => {
                let style = self.sheet.rule(&parent);
                self.push(Kind::Markdown, Display::Block, style, start);
                self.close();
                return;
            }
            "b" | "strong" => (Display::Inline, self.sheet.strong(&parent)),
            "i" | "em" | "cite" | "var" | "dfn" => (Display::Inline, self.sheet.emphasis(&parent)),
            "u" | "ins" => (Display::Inline, self.sheet.underline(&parent)),
            "s" | "strike" | "del" => (Display::Inline, self.sheet.strikethrough(&parent)),
            "mark" => (Display::Inline, self.sheet.mark(&parent)),
            "small" => (Display::Inline, self.sheet.small(&parent)),
            "code" | "tt" | "samp" => (Display::Inline, self.sheet.code(&parent)),
            "kbd" => (Display::Inline, self.sheet.kbd(&parent)),
            "sub" => (
                Display::Inline,
                self.sheet.shifted(&parent, VerticalAlign::Sub),
            ),
            "sup" => (
                Display::Inline,
                self.sheet.shifted(&parent, VerticalAlign::Super),
            ),
            "a" => {
                let style = match tag.attribute("href") {
                    Some(_) => self.sheet.link(&parent),
                    None => self.sheet.plain(&parent),
                };
                (Display::Inline, style)
            }
            "span" => (Display::Inline, self.sheet.plain(&parent)),
            "p" => (Display::Block, self.sheet.paragraph(&parent)),
            "div" | "center" => (Display::Block, self.sheet.plain(&parent)),
            "details" => (Display::Block, self.sheet.details(&parent)),
            "summary" => (Display::Block, self.sheet.summary(&parent)),
            "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                let level = tag.name.as_bytes()[1] - b'0';
                (Display::Block, self.sheet.heading(&parent, level))
            }
            "table" => (Display::Table { collapse: true }, self.sheet.table(&parent)),
            "caption" => {
                let plain = self.sheet.plain(&parent);
                (
                    Display::Block,
                    self.sheet.aligned(&plain, TextAlign::Center),
                )
            }
            "tr" => (Display::TableRow { header: false }, self.sheet.row(&parent)),
            "td" | "th" => {
                let header = tag.name == "th";
                if header
                    && let Some(Frame {
                        kind: Kind::Html { tag, header },
                        ..
                    }) = self.stack.last_mut()
                    && tag == "tr"
                {
                    *header = true;
                }
                let span = |name| {
                    tag.attribute(name)
                        .and_then(|value| value.trim().parse::<u16>().ok())
                        .unwrap_or(1)
                        .max(1)
                };
                (
                    Display::TableCell {
                        columns: span("colspan"),
                        rows: span("rowspan"),
                    },
                    self.sheet.cell(&parent, header, TextAlign::Start),
                )
            }
            _ => return,
        };
        let align = match tag
            .attribute("align")
            .map(str::to_ascii_lowercase)
            .as_deref()
        {
            Some("center") => Some(TextAlign::Center),
            Some("right") => Some(TextAlign::Right),
            Some("left") => Some(TextAlign::Left),
            Some("justify") => Some(TextAlign::Justify),
            _ if tag.name == "center" => Some(TextAlign::Center),
            _ => None,
        };
        let style = match align {
            Some(align) if display != Display::Inline => self.sheet.aligned(&style, align),
            _ => style,
        };
        self.push(
            Kind::Html {
                tag: tag.name.clone(),
                header: false,
            },
            display,
            style,
            start,
        );
        let id = tag.attribute("id").or_else(|| match tag.name.as_str() {
            "a" => tag.attribute("name"),
            _ => None,
        });
        let id = id.and_then(|id| self.claim(id));
        self.top().id = id;
        if tag.name == "a"
            && let Some(href) = tag.attribute("href")
        {
            self.top().link = Some(target(href));
        }
        if tag.self_closing {
            self.close();
        }
    }

    /// Closes the nearest open element this end tag names, if no Markdown
    /// element is open inside it.
    fn html_end(&mut self, name: &str) {
        let mut depth = 0;
        for frame in self.stack.iter().rev() {
            match &frame.kind {
                Kind::Html { tag, .. } if tag == name => {
                    for _ in 0..=depth {
                        self.close();
                    }
                    return;
                }
                Kind::Html { .. } => depth += 1,
                _ => return,
            }
        }
    }

    fn finish(mut self) -> Built {
        while self.stack.len() > 1 {
            self.close();
        }
        self.append_footnotes();
        let body = self.stack.pop().expect("the body");
        let section = Section {
            nodes: vec![Node::Element(Element {
                display: body.display,
                style: body.style,
                body: Body::Children(body.children),
                id: None,
                link: None,
                source: 0,
            })],
            page: None,
        };
        let title = self
            .front_matter
            .as_deref()
            .and_then(front_matter_title)
            .or(self.first_heading);
        Built {
            section,
            title,
            contents: outline(self.headings),
            images: self.images,
        }
    }

    /// The footnotes that were referenced, in order of first reference, as
    /// a numbered list under a rule, each with a link back to its first
    /// reference.
    fn append_footnotes(&mut self) {
        let mut items = Vec::new();
        for label in std::mem::take(&mut self.footnote_order) {
            let (Some(refs), Some(body)) = (
                self.footnote_refs.get(&label),
                self.footnote_bodies.remove(&label),
            ) else {
                continue;
            };
            let mut children = body.children;
            let back = Node::Element(Element {
                display: Display::Inline,
                style: self.sheet.link(&body.style),
                body: Body::Children(vec![Node::Text(Text {
                    text: "\u{a0}↩".into(),
                    source: body.source..body.source,
                })]),
                id: None,
                link: Some(Target::Internal {
                    section: 0,
                    id: Some(refs.first_reference.clone()),
                }),
                source: body.source,
            });
            match children.last_mut() {
                Some(Node::Element(Element {
                    display: Display::Block,
                    body: Body::Children(last),
                    ..
                })) => last.push(back),
                _ => children.push(back),
            }
            items.push(Node::Element(Element {
                display: Display::ListItem(Marker::Text(format!("{}.", refs.number).into())),
                style: self.sheet.item(&body.style),
                body: Body::Children(children),
                id: Some(refs.id.clone()),
                link: None,
                source: body.source,
            }));
        }
        if items.is_empty() {
            return;
        }
        // The earliest, so the list shows as out of the source's order when
        // any note in it is.
        let first = items.iter().filter_map(|item| match item {
            Node::Element(element) => Some(element.source.max(1)),
            _ => None,
        });
        let first = first.min().unwrap_or(0);
        let footnotes = self.sheet.footnotes(&self.stack[0].style.clone());
        let list = self.sheet.list(&footnotes, true);
        let list = Node::Element(Element {
            display: Display::Block,
            style: list,
            body: Body::Children(items),
            id: None,
            link: None,
            source: first,
        });
        self.push_node(Node::Element(Element {
            display: Display::Block,
            style: footnotes,
            body: Body::Children(vec![list]),
            id: None,
            link: None,
            source: first,
        }));
    }
}

/// Where a link goes: `#fragment` to an element of this file, anything else
/// to the host as written.
fn target(destination: &str) -> Target {
    match destination.strip_prefix('#') {
        Some(fragment) => Target::Internal {
            section: 0,
            id: (!fragment.is_empty()).then(|| html::percent_decode(fragment).into()),
        },
        None => Target::External(destination.into()),
    }
}

/// The path to read a local image at, or `None` for one with a scheme, an
/// absolute path or a drive, which isn't fetched.
fn local_path(destination: &str) -> Option<String> {
    let end = destination.find(['?', '#']).unwrap_or(destination.len());
    // Checked once decoded: `%2F` is a slash to the host.
    let path = html::percent_decode(&destination[..end]);
    if path.is_empty() || path.starts_with(['/', '\\']) {
        return None;
    }
    if let Some(colon) = path.find(':') {
        // A scheme, or a drive letter.
        let scheme = &path[..colon];
        let is_scheme = scheme
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic())
            && scheme
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'));
        if is_scheme {
            return None;
        }
    }
    Some(path)
}

/// An HTML `width` or `height`: pixels, or a percentage.
fn pixels(value: Option<&str>) -> Length {
    let Some(value) = value.map(str::trim) else {
        return Length::Auto;
    };
    if let Some(percent) = value.strip_suffix('%') {
        return percent
            .trim()
            .parse()
            .map(Length::Percent)
            .unwrap_or(Length::Auto);
    }
    value
        .trim_end_matches("px")
        .parse::<f32>()
        .ok()
        .filter(|value| value.is_finite() && *value > 0.)
        .map(Length::Px)
        .unwrap_or(Length::Auto)
}

/// GitHub's heading anchor: lowercased, punctuation dropped, spaces to
/// hyphens.
pub fn slug(text: &str) -> String {
    text.trim()
        .to_lowercase()
        .chars()
        .filter_map(|c| match c {
            ' ' => Some('-'),
            '-' | '_' => Some(c),
            c if c.is_alphanumeric() => Some(c),
            _ => None,
        })
        .collect()
}

/// `title:` from a YAML front matter block, unquoted.
fn front_matter_title(yaml: &str) -> Option<String> {
    yaml.lines().find_map(|line| {
        let value = line.strip_prefix("title:")?.trim();
        let value = value
            .strip_prefix('"')
            .and_then(|v| v.strip_suffix('"'))
            .or_else(|| value.strip_prefix('\'').and_then(|v| v.strip_suffix('\'')))
            .unwrap_or(value)
            .trim();
        (!value.is_empty()).then(|| value.to_owned())
    })
}

/// Nests the headings by level.
fn outline(flat: Vec<(u8, Heading)>) -> Vec<Heading> {
    fn attach(roots: &mut Vec<Heading>, stack: &mut [(u8, Heading)], done: Heading) {
        match stack.last_mut() {
            Some((_, parent)) => parent.children.push(done),
            None => roots.push(done),
        }
    }
    let mut roots = Vec::new();
    let mut stack: Vec<(u8, Heading)> = Vec::new();
    for (level, heading) in flat {
        while stack.last().is_some_and(|(open, _)| *open >= level) {
            let (_, done) = stack.pop().expect("checked");
            attach(&mut roots, &mut stack, done);
        }
        stack.push((level, heading));
    }
    while let Some((_, done)) = stack.pop() {
        attach(&mut roots, &mut stack, done);
    }
    roots
}
