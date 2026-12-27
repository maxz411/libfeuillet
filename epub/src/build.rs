//! A parsed content document and its cascade, turned into the styled tree.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use feuillet_flow::tree::{Body, Display, Element, Image, Node, Style, Text, WhiteSpace};
use html5ever::ns;

use crate::Book;
use crate::cascade::Cascade;
use crate::css::{self, Computed, Display as Disp};
use crate::dom::{self, Data, Dom, Id};

pub struct Builder<'a> {
    pub dom: &'a Dom,
    pub cascade: &'a Cascade<'a>,
    pub book: &'a Book,
    /// The document's path in the archive.
    pub path: &'a str,
    styles: HashMap<String, Arc<Style>>,
    ids: HashSet<Arc<str>>,
    counters: Vec<Counter>,
    /// How many elements deep the node being built is.
    depth: usize,
}

/// How deep elements nest in the tree built; the text of deeper ones joins
/// the element at this depth, so laying out never recurses further.
const MAX_DEPTH: usize = 64;

/// A list's item numbering.
struct Counter {
    next: i64,
    step: i64,
}

/// Elements whose content is never shown: scripts, form controls and
/// embedded media without a fallback this tree can show.
const DROPPED: &[&str] = &[
    "script", "style", "head", "template", "input", "button", "select", "textarea", "option",
    "datalist", "output", "progress", "meter", "object", "embed", "iframe", "canvas", "audio",
    "applet", "frame", "frameset", "map", "source", "track", "noembed",
];

impl<'a> Builder<'a> {
    pub fn new(dom: &'a Dom, cascade: &'a Cascade<'a>, book: &'a Book, path: &'a str) -> Self {
        Self {
            dom,
            cascade,
            book,
            path,
            styles: HashMap::new(),
            ids: HashSet::new(),
            counters: vec![Counter { next: 1, step: 1 }],
            depth: 0,
        }
    }

    /// The section's nodes: the `body` element (its `html` parent's styles
    /// inherited), or what the document has in place of one.
    pub fn build(mut self) -> Vec<Node> {
        let root = Computed::initial(self.book.language.clone());
        let mut out = Vec::new();
        let Some(html) = self.dom.find(Dom::ROOT, "html") else {
            return out;
        };
        let html_style = self.compute(html, &root);
        if html_style.display == Disp::None {
            return out;
        }
        for &child in &self.dom.nodes[html].children {
            if self.dom.element(child).is_some_and(|e| e.local() == "head") {
                continue;
            }
            self.node(child, &html_style, &mut out);
        }
        prune_white_space(&mut out);
        out
    }

    fn compute(&self, id: Id, parent: &Computed) -> Computed {
        let e = self.dom.element(id).expect("an element");
        let hints = self.hints(id, e);
        let hints = css::declarations(&hints);
        let inline = css::declarations(e.attr("style").unwrap_or(""));
        let declarations = self.cascade.declarations(self.dom, id, &hints, &inline);
        let mut c = Computed::compute(parent, declarations.iter().copied());
        if let Some(lang) = e.attr("lang") {
            let lang = lang.trim();
            c.style.language = (!lang.is_empty()).then(|| lang.into());
        }
        c
    }

    /// Presentational attributes as declarations.
    fn hints(&self, id: Id, e: &dom::Element) -> String {
        let mut out = String::new();
        let local = e.local();
        let size = |value: &str| {
            let value = value.trim();
            if value.ends_with('%') {
                Some(value.to_string())
            } else if value.parse::<f32>().is_ok() {
                Some(format!("{value}px"))
            } else {
                css::length(value, 16.).map(|_| value.to_string())
            }
        };
        if matches!(local, "img" | "svg" | "table" | "td" | "th" | "video") {
            if let Some(w) = e.attr("width").and_then(size) {
                out += &format!("width:{w};");
            }
            if matches!(local, "img" | "svg" | "video")
                && let Some(h) = e.attr("height").and_then(size)
            {
                out += &format!("height:{h};");
            }
        }
        if let Some(align) = e.attr("align")
            && matches!(
                local,
                "p" | "div"
                    | "h1"
                    | "h2"
                    | "h3"
                    | "h4"
                    | "h5"
                    | "h6"
                    | "td"
                    | "th"
                    | "tr"
                    | "caption"
            )
        {
            let align = align.trim().to_ascii_lowercase();
            if matches!(align.as_str(), "left" | "right" | "center" | "justify") {
                out += &format!("text-align:{align};");
            }
        }
        if let Some(valign) = e.attr("valign")
            && matches!(local, "td" | "th" | "tr" | "thead" | "tbody" | "tfoot")
        {
            let valign = valign.trim().to_ascii_lowercase();
            if matches!(valign.as_str(), "top" | "middle" | "bottom" | "baseline") {
                out += &format!("vertical-align:{valign};");
            }
        }
        if let Some(color) = e.attr("bgcolor") {
            out += &format!("background-color:{color};");
        }
        if let Some(dir) = e.attr("dir") {
            let dir = dir.trim().to_ascii_lowercase();
            if dir == "rtl" || dir == "ltr" {
                out += &format!("direction:{dir};");
            }
        }
        if local == "font" {
            if let Some(color) = e.attr("color") {
                out += &format!("color:{color};");
            }
            if let Some(face) = e.attr("face") {
                out += &format!("font-family:{face};");
            }
        }
        if matches!(local, "ol" | "ul" | "li")
            && let Some(kind) = e.attr("type")
        {
            let style = match kind.trim() {
                "1" => "decimal",
                "a" => "lower-alpha",
                "A" => "upper-alpha",
                "i" => "lower-roman",
                "I" => "upper-roman",
                k => match k.to_ascii_lowercase().as_str() {
                    "disc" => "disc",
                    "circle" => "circle",
                    "square" => "square",
                    _ => "",
                },
            };
            if !style.is_empty() {
                out += &format!("list-style-type:{style};");
            }
        }
        if local == "table"
            && let Some(border) = e.attr("border").and_then(|b| b.trim().parse::<f32>().ok())
            && border > 0.
        {
            out += &format!("border:{border}px solid;");
        }
        if matches!(local, "td" | "th") {
            if e.attr("nowrap").is_some() {
                out += "white-space:nowrap;";
            }
            let mut at = self.dom.nodes[id].parent;
            while let Some(p) = at {
                if let Some(table) = self.dom.element(p).filter(|t| t.local() == "table") {
                    if table
                        .attr("border")
                        .and_then(|b| b.trim().parse::<f32>().ok())
                        .is_some_and(|b| b > 0.)
                    {
                        out += "border:1px solid;";
                    }
                    if let Some(padding) = table
                        .attr("cellpadding")
                        .and_then(|p| p.trim().parse::<f32>().ok())
                    {
                        out += &format!("padding:{padding}px;");
                    }
                    break;
                }
                at = self.dom.nodes[p].parent;
            }
        }
        out
    }

    fn intern(&mut self, style: &Style) -> Arc<Style> {
        let key = format!("{style:?}");
        self.styles
            .entry(key)
            .or_insert_with(|| Arc::new(style.clone()))
            .clone()
    }

    fn node(&mut self, id: Id, parent: &Computed, out: &mut Vec<Node>) {
        match &self.dom.nodes[id].data {
            Data::Text(t) => out.push(Node::Text(Text {
                text: t.text.clone(),
                source: t.start..t.end,
            })),
            Data::Element(_) => self.element(id, parent, out),
            _ => {}
        }
    }

    fn element(&mut self, id: Id, parent: &Computed, out: &mut Vec<Node>) {
        if self.depth >= MAX_DEPTH {
            self.flat_text(id, out);
            return;
        }
        self.depth += 1;
        self.element_within_depth(id, parent, out);
        self.depth -= 1;
    }

    /// The text under an element nested too deep, without its elements.
    fn flat_text(&self, id: Id, out: &mut Vec<Node>) {
        for node in self.dom.descendants(id) {
            let Data::Text(t) = &self.dom.nodes[node].data else {
                continue;
            };
            let shown = self.dom.nodes[node]
                .parent
                .and_then(|parent| self.dom.element(parent))
                .is_none_or(|e| !DROPPED.contains(&e.local()));
            if shown {
                out.push(Node::Text(Text {
                    text: t.text.clone(),
                    source: t.start..t.end,
                }));
            }
        }
    }

    fn element_within_depth(&mut self, id: Id, parent: &Computed, out: &mut Vec<Node>) {
        let e = self.dom.element(id).expect("an element");
        let local = e.local();
        if e.name.ns == ns!(svg) {
            if local == "svg" {
                self.svg(id, parent, out);
            }
            return;
        }
        if e.name.ns == ns!(mathml) {
            if local == "math" {
                self.math(id, parent, out);
            }
            return;
        }
        if DROPPED.contains(&local) {
            return;
        }
        if local == "br" {
            out.push(Node::Break);
            return;
        }
        let c = self.compute(id, parent);
        self.styled(id, &c, out);
    }

    /// Builds an element whose style is computed.
    fn styled(&mut self, id: Id, c: &Computed, out: &mut Vec<Node>) {
        let e = self.dom.element(id).expect("an element");
        match c.display {
            Disp::None => return,
            Disp::Contents => {
                self.children(id, c, out);
                return;
            }
            Disp::Table => {
                self.table(id, c, out);
                return;
            }
            _ => {}
        }
        match e.local() {
            "img" => {
                let alt = e.attr("alt").unwrap_or("").to_string();
                return self.image(id, c, e.attr("src"), alt, out);
            }
            "video" => {
                return self.image(id, c, e.attr("poster"), String::new(), out);
            }
            _ => {}
        }
        let display = self.display(id, c);
        let mut kids = Vec::new();
        self.children(id, c, &mut kids);
        let node = self.make(id, display, c, Body::Children(kids));
        out.push(node);
    }

    fn display(&mut self, id: Id, c: &Computed) -> Display {
        match c.display {
            Disp::Inline => Display::Inline,
            Disp::ListItem => {
                let value = self
                    .dom
                    .element(id)
                    .and_then(|e| e.attr("value"))
                    .and_then(|v| v.trim().parse::<i64>().ok());
                let counter = self.counters.last_mut().expect("a counter");
                let n = value.unwrap_or(counter.next);
                counter.next = n.saturating_add(counter.step);
                Display::ListItem(css::marker(c.list_style, n))
            }
            _ => Display::Block,
        }
    }

    fn make(&mut self, id: Id, display: Display, c: &Computed, body: Body) -> Node {
        let e = self.dom.element(id).expect("an element");
        let anchor = e
            .attr("id")
            .or_else(|| (e.local() == "a").then(|| e.attr("name")).flatten())
            .map(str::trim)
            .filter(|a| !a.is_empty())
            .map(Arc::<str>::from)
            .filter(|a| self.ids.insert(a.clone()));
        let link = (e.local() == "a")
            .then(|| e.attr("href"))
            .flatten()
            .and_then(|href| self.book.link(self.path, href));
        Node::Element(Element {
            display,
            style: self.intern(&c.style),
            body,
            id: anchor,
            link,
            source: e.source,
        })
    }

    fn children(&mut self, id: Id, c: &Computed, out: &mut Vec<Node>) {
        let list = self
            .dom
            .element(id)
            .is_some_and(|e| matches!(e.local(), "ol" | "ul" | "menu" | "dir"));
        if list {
            self.counters.push(self.counter(id));
        }
        // A closed `<details>` shows only its `<summary>`.
        let closed = self
            .dom
            .element(id)
            .is_some_and(|e| e.local() == "details" && e.attr("open").is_none());
        let mut kids = Vec::new();
        for &child in &self.dom.nodes[id].children {
            if closed
                && self
                    .dom
                    .element(child)
                    .is_none_or(|e| e.local() != "summary")
            {
                continue;
            }
            self.node(child, c, &mut kids);
        }
        if list {
            self.counters.pop();
        }
        if c.display != Disp::Inline
            && matches!(c.style.white_space, WhiteSpace::Normal | WhiteSpace::NoWrap)
        {
            prune_white_space(&mut kids);
        }
        out.extend(kids);
    }

    fn counter(&self, id: Id) -> Counter {
        let e = self.dom.element(id).expect("an element");
        if e.local() != "ol" {
            return Counter { next: 1, step: 1 };
        }
        let start = e.attr("start").and_then(|s| s.trim().parse::<i64>().ok());
        if e.attr("reversed").is_some() {
            let items = self.dom.nodes[id]
                .children
                .iter()
                .filter(|&&c| self.dom.element(c).is_some_and(|e| e.local() == "li"))
                .count() as i64;
            Counter {
                next: start.unwrap_or(items),
                step: -1,
            }
        } else {
            Counter {
                next: start.unwrap_or(1),
                step: 1,
            }
        }
    }

    fn image(&mut self, id: Id, c: &Computed, src: Option<&str>, alt: String, out: &mut Vec<Node>) {
        let source = src.and_then(|src| self.book.image_source(self.path, src));
        let at = self.dom.element(id).map_or(0, |e| e.source);
        match source {
            Some(source) => {
                let display = if c.display == Disp::Inline {
                    Display::Inline
                } else {
                    Display::Block
                };
                let node = self.make(id, display, c, Body::Image(Image { source, alt }));
                out.push(node);
            }
            None if !alt.trim().is_empty() => out.push(Node::Text(Text {
                text: alt,
                source: at..at,
            })),
            None => {}
        }
    }

    /// An `<svg>` that only wraps one `<image>` is that image; other SVG is
    /// dropped.
    fn svg(&mut self, id: Id, parent: &Computed, out: &mut Vec<Node>) {
        let Some(image) = svg_image(self.dom, id) else {
            return;
        };
        let c = self.compute(id, parent);
        if c.display == Disp::None {
            return;
        }
        let href = self.dom.element(image).and_then(|e| e.attr("href"));
        let title = self
            .dom
            .find(id, "title")
            .map(|t| self.dom.text_content(t))
            .unwrap_or_default();
        self.image(id, &c, href, title.trim().to_string(), out);
    }

    /// MathML shows as its `alttext`, or else its text.
    fn math(&mut self, id: Id, parent: &Computed, out: &mut Vec<Node>) {
        let mut c = self.compute(id, parent);
        if c.display == Disp::None {
            return;
        }
        let e = self.dom.element(id).expect("an element");
        if e.attr("display").is_some_and(|d| d == "block") && c.display == Disp::Inline {
            c.display = Disp::Block;
            c.style.text_align = feuillet_flow::tree::TextAlign::Center;
        }
        let text = match e.attr("alttext") {
            Some(alt) if !alt.trim().is_empty() => alt.trim().to_string(),
            _ => collapse(&self.dom.text_content(id)),
        };
        if text.is_empty() {
            return;
        }
        let display = self.display(id, &c);
        let at = e.source;
        let node = self.make(
            id,
            display,
            &c,
            Body::Children(vec![Node::Text(Text {
                text,
                source: at..at,
            })]),
        );
        out.push(node);
    }

    fn table(&mut self, id: Id, c: &Computed, out: &mut Vec<Node>) {
        let mut parts = Parts::default();
        self.rows(id, c, false, &mut parts);
        let mut rows = parts.rows;
        span_rest(&mut rows);
        rows.extend(parts.footer);
        out.extend(parts.before);
        let node = self.make(
            id,
            Display::Table {
                collapse: c.border_collapse,
            },
            c,
            Body::Children(rows),
        );
        out.push(node);
        out.extend(parts.after);
    }

    /// The rows of a table or row group, with captions and footers set
    /// aside.
    fn rows(&mut self, id: Id, c: &Computed, header: bool, parts: &mut Parts) {
        let mut stray = Vec::new();
        for &child in &self.dom.nodes[id].children {
            let Some(e) = self.dom.element(child) else {
                if let Data::Text(t) = &self.dom.nodes[child].data
                    && !is_white(&t.text)
                {
                    self.node(child, c, &mut stray);
                }
                continue;
            };
            if !e.is_html() || DROPPED.contains(&e.local()) {
                self.node(child, c, &mut stray);
                continue;
            }
            let cc = self.compute(child, c);
            match cc.display {
                Disp::None => {}
                Disp::Contents => self.rows(child, &cc, header, parts),
                Disp::RowGroup | Disp::HeaderGroup | Disp::FooterGroup => {
                    self.flush_row(id, c, header, &mut stray, &mut parts.rows);
                    let mut group = Parts::default();
                    self.rows(
                        child,
                        &cc,
                        header || cc.display == Disp::HeaderGroup,
                        &mut group,
                    );
                    span_rest(&mut group.rows);
                    if cc.display == Disp::FooterGroup {
                        parts.footer.extend(group.rows);
                    } else {
                        parts.rows.extend(group.rows);
                    }
                    parts.footer.extend(group.footer);
                    parts.before.extend(group.before);
                    parts.after.extend(group.after);
                }
                Disp::Row => {
                    self.flush_row(id, c, header, &mut stray, &mut parts.rows);
                    let row = self.row(child, &cc, header);
                    parts.rows.push(row);
                }
                Disp::Caption => {
                    let mut caption = Vec::new();
                    self.styled(child, &cc, &mut caption);
                    if cc.caption_bottom {
                        parts.after.extend(caption);
                    } else {
                        parts.before.extend(caption);
                    }
                }
                Disp::Cell => {
                    let cell = self.cell(child, &cc);
                    stray.push(cell);
                }
                _ => self.styled(child, &cc, &mut stray),
            }
        }
        self.flush_row(id, c, header, &mut stray, &mut parts.rows);
    }

    /// Wraps content found outside a row in an anonymous row.
    fn flush_row(
        &mut self,
        id: Id,
        c: &Computed,
        header: bool,
        stray: &mut Vec<Node>,
        rows: &mut Vec<Node>,
    ) {
        if stray.is_empty() {
            return;
        }
        let row_style = Computed::compute(c, std::iter::empty());
        let cells = self.wrap_cells(id, &row_style, std::mem::take(stray));
        let row = self.anonymous(id, Display::TableRow { header }, &row_style, cells);
        rows.push(row);
    }

    fn row(&mut self, id: Id, c: &Computed, header: bool) -> Node {
        let mut cells = Vec::new();
        for &child in &self.dom.nodes[id].children {
            match self.dom.element(child) {
                Some(e) if e.is_html() && !DROPPED.contains(&e.local()) => {
                    let cc = self.compute(child, c);
                    match cc.display {
                        Disp::None => {}
                        Disp::Cell => cells.push(self.cell(child, &cc)),
                        _ => self.styled(child, &cc, &mut cells),
                    }
                }
                Some(_) => self.node(child, c, &mut cells),
                None => {
                    if let Data::Text(t) = &self.dom.nodes[child].data
                        && !is_white(&t.text)
                    {
                        self.node(child, c, &mut cells);
                    }
                }
            }
        }
        let cells = self.wrap_cells(id, c, cells);
        self.make(id, Display::TableRow { header }, c, Body::Children(cells))
    }

    /// Puts runs of what isn't a cell into anonymous cells.
    fn wrap_cells(&mut self, id: Id, c: &Computed, nodes: Vec<Node>) -> Vec<Node> {
        let mut out = Vec::new();
        let mut run = Vec::new();
        let cell_style = Computed::compute(c, std::iter::empty());
        for node in nodes {
            let is_cell =
                matches!(&node, Node::Element(e) if matches!(e.display, Display::TableCell { .. }));
            if is_cell {
                if !run.is_empty() {
                    let cell = self.anonymous(
                        id,
                        Display::TableCell {
                            columns: 1,
                            rows: 1,
                        },
                        &cell_style,
                        std::mem::take(&mut run),
                    );
                    out.push(cell);
                }
                out.push(node);
            } else {
                run.push(node);
            }
        }
        if !run.is_empty() {
            let cell = self.anonymous(
                id,
                Display::TableCell {
                    columns: 1,
                    rows: 1,
                },
                &cell_style,
                run,
            );
            out.push(cell);
        }
        out
    }

    /// A cell; [`span_rest`] sets the rows of one with `rowspan="0"`.
    fn cell(&mut self, id: Id, c: &Computed) -> Node {
        let e = self.dom.element(id).expect("an element");
        let span = |name, least| {
            e.attr(name)
                .and_then(|v| v.trim().parse::<u32>().ok())
                .map_or(1, |v| v.clamp(least, 1000) as u16)
        };
        let display = Display::TableCell {
            columns: span("colspan", 1),
            rows: span("rowspan", 0),
        };
        let mut kids = Vec::new();
        self.children(id, c, &mut kids);
        self.make(id, display, c, Body::Children(kids))
    }

    fn anonymous(&mut self, near: Id, display: Display, c: &Computed, kids: Vec<Node>) -> Node {
        Node::Element(Element {
            display,
            style: self.intern(&c.style),
            body: Body::Children(kids),
            id: None,
            link: None,
            source: self.dom.element(near).map_or(0, |e| e.source),
        })
    }
}

#[derive(Default)]
struct Parts {
    rows: Vec<Node>,
    footer: Vec<Node>,
    before: Vec<Node>,
    after: Vec<Node>,
}

/// Makes the cells with `rowspan="0"` in a row group's rows reach its last.
fn span_rest(group: &mut [Node]) {
    let count = group.len();
    for (index, row) in group.iter_mut().enumerate() {
        let Node::Element(Element {
            body: Body::Children(cells),
            ..
        }) = row
        else {
            continue;
        };
        for cell in cells {
            if let Node::Element(Element {
                display: Display::TableCell { rows, .. },
                ..
            }) = cell
                && *rows == 0
            {
                *rows = u16::try_from(count - index).unwrap_or(u16::MAX);
            }
        }
    }
}

/// The `<image>` an `<svg>` wraps, if that is all it draws besides
/// rectangles: covers often lay the picture over a backdrop `<rect>`.
pub fn svg_image(dom: &Dom, svg: Id) -> Option<Id> {
    let mut image = None;
    for id in dom.descendants(svg).skip(1) {
        let Some(e) = dom.element(id) else { continue };
        match e.local() {
            "image" if image.is_none() => image = Some(id),
            "g" | "title" | "desc" | "defs" | "metadata" | "style" | "rect" => {}
            _ => return None,
        }
    }
    image
}

fn is_white(text: &str) -> bool {
    text.bytes()
        .all(|b| matches!(b, b' ' | b'\t' | b'\n' | b'\r' | b'\x0c'))
}

pub(crate) fn collapse(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn is_block(node: &Node) -> bool {
    matches!(node, Node::Element(e) if e.display != Display::Inline)
}

/// Drops white space that CSS would collapse away: runs next to a block or
/// at the start or end of a block container.
fn prune_white_space(nodes: &mut Vec<Node>) {
    let keep: Vec<bool> = (0..nodes.len())
        .map(|i| {
            let Node::Text(t) = &nodes[i] else {
                return true;
            };
            if !is_white(&t.text) {
                return true;
            }
            let before = i.checked_sub(1).map(|j| &nodes[j]);
            let after = nodes.get(i + 1);
            !(before.is_none_or(is_block) || after.is_none_or(is_block))
        })
        .collect();
    let mut keep = keep.into_iter();
    nodes.retain(|_| keep.next().unwrap_or(true));
}
