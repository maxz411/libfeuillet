//! Builds styled trees by hand and lays them out with the test font.

#![allow(dead_code)]

use std::collections::HashMap;
use std::sync::Arc;

use feuillet_flow::tree::{
    Body, Break, Display, Element, Image, Length, Node, Section, Style, Target, Text,
};
use feuillet_flow::{Content, FontFace, Heading};
use feuillet_page::kurbo::Size;
use feuillet_page::peniko::{Blob, FontData};
use feuillet_page::{Format, LayoutOptions, Margins, Source, TextLayer};

pub fn font() -> FontData {
    let bytes: &[u8] = include_bytes!("../fonts/Tuffy.ttf");
    FontData::new(Blob::new(Arc::new(bytes)), 0)
}

pub struct Book {
    pub sections: Vec<Section>,
    pub resources: HashMap<String, Arc<[u8]>>,
    pub contents: Vec<Heading>,
    pub fonts: Vec<FontFace>,
}

impl Content for Book {
    fn format(&self) -> Format {
        Format::Epub
    }
    fn section_count(&self) -> usize {
        self.sections.len()
    }
    fn section(&self, index: usize) -> Arc<Section> {
        Arc::new(self.sections[index].clone())
    }
    fn resource(&self, source: &str) -> Option<Arc<[u8]>> {
        self.resources.get(source).cloned()
    }
    fn contents(&self) -> Vec<Heading> {
        self.contents.clone()
    }
    fn fonts(&self) -> Vec<FontFace> {
        self.fonts.clone()
    }
}

pub fn book(sections: Vec<Vec<Node>>) -> Book {
    Book {
        sections: sections
            .into_iter()
            .map(|nodes| Section { nodes, page: None })
            .collect(),
        resources: HashMap::new(),
        contents: Vec::new(),
        fonts: Vec::new(),
    }
}

/// A small page: 300 by 400 points, 20 point margins, 12 point text.
pub fn options() -> LayoutOptions {
    LayoutOptions {
        page: Size::new(300., 400.),
        margins: Margins {
            top: 20.,
            right: 20.,
            bottom: 20.,
            left: 20.,
        },
        font_size: 12.,
        continuous: false,
        start: None,
    }
}

pub fn lay_out(book: Book, options: &LayoutOptions) -> Arc<dyn Source> {
    feuillet_flow::layout(Arc::new(book), options, &[font()]).unwrap()
}

/// Text starting at source offset `at`.
pub fn text(text: &str, at: u32) -> Node {
    Node::Text(Text {
        text: text.to_string(),
        source: at..at + text.len() as u32,
    })
}

pub fn style(f: impl FnOnce(&mut Style)) -> Arc<Style> {
    let mut style = Style::default();
    f(&mut style);
    Arc::new(style)
}

pub fn element(display: Display, style: Arc<Style>, children: Vec<Node>) -> Node {
    Node::Element(Element {
        display,
        style,
        body: Body::Children(children),
        id: None,
        link: None,
        source: 0,
    })
}

pub fn block(children: Vec<Node>) -> Node {
    element(Display::Block, Arc::new(Style::default()), children)
}

pub fn paragraph(words: &str, at: u32) -> Node {
    element(
        Display::Block,
        style(|s| s.margin[2] = Length::Px(16.)),
        vec![text(words, at)],
    )
}

pub fn heading(words: &str, at: u32) -> Node {
    element(
        Display::Block,
        style(|s| {
            s.font_size = 24.;
            s.font_weight = 700;
            s.break_after = Break::Avoid;
            s.margin[2] = Length::Px(8.);
        }),
        vec![text(words, at)],
    )
}

pub fn with_id(mut node: Node, id: &str) -> Node {
    if let Node::Element(element) = &mut node {
        element.id = Some(id.into());
    }
    node
}

pub fn link(words: &str, at: u32, target: Target) -> Node {
    Node::Element(Element {
        display: Display::Inline,
        style: style(|s| s.underline = true),
        body: Body::Children(vec![text(words, at)]),
        id: None,
        link: Some(target),
        source: at,
    })
}

pub fn image(source: &str, alt: &str, display: Display, at: u32) -> Node {
    Node::Element(Element {
        display,
        style: Arc::new(Style::default()),
        body: Body::Image(Image {
            source: source.into(),
            alt: alt.to_string(),
        }),
        id: None,
        link: None,
        source: at,
    })
}

/// Each line of a page's text layer.
pub fn lines(layer: &TextLayer) -> Vec<String> {
    layer.lines.iter().map(|line| line.text.clone()).collect()
}

/// All the page texts joined, pages separated by `|`.
pub fn all_text(source: &dyn Source) -> String {
    (0..source.page_count())
        .map(|page| lines(&source.text(page)).join(" "))
        .collect::<Vec<_>>()
        .join(" | ")
}

/// Generated prose: `count` words from a fixed vocabulary.
pub fn words(count: usize, seed: usize) -> String {
    const VOCABULARY: [&str; 16] = [
        "the", "river", "carried", "quiet", "lanterns", "past", "a", "mill", "where", "nobody",
        "had", "worked", "for", "years", "and", "still",
    ];
    (0..count)
        .map(|i| VOCABULARY[(i * 7 + seed * 3 + i / 5) % VOCABULARY.len()])
        .collect::<Vec<_>>()
        .join(" ")
}

/// A PNG `width` by `height` pixels of one color.
pub fn png(width: u32, height: u32) -> Vec<u8> {
    let mut out = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut out, width, height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().unwrap();
        let data = vec![200u8; (width * height * 4) as usize];
        writer.write_image_data(&data).unwrap();
    }
    out
}
