use std::cell::RefCell;

use feuillet_flow::tree::{
    Body, Display, Element, Family, Generic, Marker, Node, Target, TextAlign, VerticalAlign,
    WhiteSpace,
};

use super::*;

fn parse(source: &str) -> Markdown {
    Markdown::parse(source.as_bytes(), None)
}

/// Every element in document order.
fn elements(nodes: &[Node]) -> Vec<&Element> {
    let mut out = Vec::new();
    for node in nodes {
        if let Node::Element(element) = node {
            out.push(element);
            if let Body::Children(children) = &element.body {
                out.extend(elements(children));
            }
        }
    }
    out
}

fn texts(nodes: &[Node]) -> Vec<&tree::Text> {
    let mut out = Vec::new();
    for node in nodes {
        match node {
            Node::Text(text) => out.push(text),
            Node::Element(Element {
                body: Body::Children(children),
                ..
            }) => out.extend(texts(children)),
            _ => {}
        }
    }
    out
}

fn plain(nodes: &[Node]) -> String {
    texts(nodes).iter().map(|text| text.text.as_str()).collect()
}

fn children(element: &Element) -> &[Node] {
    match &element.body {
        Body::Children(children) => children,
        _ => &[],
    }
}

fn by_id<'a>(section: &'a Section, id: &str) -> &'a Element {
    elements(&section.nodes)
        .into_iter()
        .find(|element| element.id.as_deref() == Some(id))
        .unwrap_or_else(|| panic!("no element #{id}"))
}

use feuillet_flow::tree;

#[test]
fn text_carries_the_bytes_it_came_from() {
    let source = "# Café *menu*\n\nSome `code` and **bold** text,\na [link](x.md) &amp; \\*stars\\*.\n\n- one\n- two\n\n```rust\nfn main() {}\n```\n";
    let markdown = parse(source);
    let section = markdown.section(0);
    for text in texts(&section.nodes) {
        let written = &source[text.source.start as usize..text.source.end as usize];
        let decoded = matches!(text.text.as_str(), "&" | "*" | "*.");
        assert!(
            written == text.text || decoded,
            "{:?} came from {written:?}",
            text.text
        );
    }
    let code = texts(&section.nodes)
        .into_iter()
        .find(|text| text.text == "code")
        .unwrap();
    assert_eq!(&source[code.source.start as usize..][..4], "code");
    let block = texts(&section.nodes)
        .into_iter()
        .find(|text| text.text.starts_with("fn main"))
        .unwrap();
    assert_eq!(block.text, "fn main() {}", "the last newline is dropped");
    for element in elements(&section.nodes) {
        assert!((element.source as usize) <= source.len());
    }
    let list = elements(&section.nodes)
        .into_iter()
        .filter(|element| matches!(element.display, Display::ListItem(_)))
        .map(|element| element.source as usize)
        .collect::<Vec<_>>();
    assert_eq!(
        list.iter()
            .map(|&at| &source[at..at + 5])
            .collect::<Vec<_>>(),
        ["- one", "- two"]
    );
}

#[test]
fn invalid_utf8_keeps_offsets() {
    let markdown = Markdown::parse(b"a\xffb \xe2\x82 c\n", None);
    let section = markdown.section(0);
    let text = &texts(&section.nodes)[0];
    assert_eq!(text.text, "a?b ?? c");
    assert_eq!(text.source, 0..8);
}

#[test]
fn headings_make_the_outline_with_github_ids() {
    let markdown = parse(
        "# Intro\n\n## Getting started!\n\n### Install `it`\n\n## Getting started\n\n# Intro\n\n#### Deep\n",
    );
    assert_eq!(markdown.title(), Some("Intro"));
    let contents = markdown.contents();
    let titles = |headings: &[Heading]| {
        headings
            .iter()
            .map(|heading| heading.title.clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(titles(&contents), ["Intro", "Intro"]);
    assert_eq!(
        titles(&contents[0].children),
        ["Getting started!", "Getting started"]
    );
    assert_eq!(titles(&contents[0].children[0].children), ["Install it"]);
    assert_eq!(titles(&contents[1].children), ["Deep"]);
    let id = |heading: &Heading| match &heading.target {
        Some(Target::Internal { section: 0, id }) => id.as_deref().unwrap().to_owned(),
        other => panic!("{other:?}"),
    };
    assert_eq!(id(&contents[0]), "intro");
    assert_eq!(id(&contents[1]), "intro-1");
    assert_eq!(id(&contents[0].children[0]), "getting-started");
    assert_eq!(id(&contents[0].children[1]), "getting-started-1");
    assert_eq!(id(&contents[0].children[0].children[0]), "install-it");

    let section = markdown.section(0);
    let heading = by_id(&section, "getting-started");
    assert_eq!(heading.style.font_size, 24.);
    assert_eq!(heading.style.break_after, tree::Break::Avoid);
    assert!(heading.style.border.iter().all(|side| side.width == 0.));
}

#[test]
fn front_matter_is_hidden_and_gives_the_title() {
    let markdown = parse("---\ntitle: \"Field notes\"\ntags: [a]\n---\n\n# Heading\n\nBody\n");
    assert_eq!(markdown.title(), Some("Field notes"));
    let section = markdown.section(0);
    assert_eq!(plain(&section.nodes), "HeadingBody");
    assert_eq!(parse("Just text\n").title(), None);
}

#[test]
fn body_is_sans_and_code_is_monospace() {
    let markdown = parse("Text `x`\n\n    indented\n");
    let section = markdown.section(0);
    let all = elements(&section.nodes);
    assert_eq!(
        *all[0].style.font_family,
        [Family::Generic(Generic::SansSerif)]
    );
    assert_eq!(all[0].style.font_size, 16.);
    let code = all
        .iter()
        .find(|element| element.display == Display::Inline)
        .unwrap();
    assert_eq!(
        *code.style.font_family,
        [Family::Generic(Generic::Monospace)]
    );
    let block = all
        .iter()
        .find(|element| element.style.white_space == WhiteSpace::PreWrap)
        .unwrap();
    assert_eq!(plain(children(block)), "indented");
    // Equal styles share one allocation.
    let paragraphs: Vec<_> = parse("a\n\nb\n")
        .section(0)
        .nodes
        .iter()
        .flat_map(|node| match node {
            Node::Element(body) => children(body).to_vec(),
            _ => Vec::new(),
        })
        .collect();
    let (Node::Element(a), Node::Element(b)) = (&paragraphs[0], &paragraphs[1]) else {
        panic!()
    };
    assert!(Arc::ptr_eq(&a.style, &b.style));
}

#[test]
fn links_are_internal_external_or_for_the_host() {
    let markdown =
        parse("[a](#Section%20two) [b](https://x.org) [c](notes/other.md#top) <me@x.org> [d](#)\n");
    let section = markdown.section(0);
    let links: Vec<_> = elements(&section.nodes)
        .into_iter()
        .filter_map(|element| element.link.clone())
        .collect();
    assert_eq!(
        links,
        [
            Target::Internal {
                section: 0,
                id: Some("Section two".into())
            },
            Target::External("https://x.org".into()),
            Target::External("notes/other.md#top".into()),
            Target::External("mailto:me@x.org".into()),
            Target::Internal {
                section: 0,
                id: None
            },
        ]
    );
}

struct Folder {
    asked: RefCell<Vec<String>>,
}

impl Resources for Folder {
    fn read(&self, path: &str) -> Option<Vec<u8>> {
        self.asked.borrow_mut().push(path.to_owned());
        (path != "missing.png").then(|| path.as_bytes().to_vec())
    }
}

#[test]
fn reads_relative_images_and_never_remote_ones() {
    let folder = Folder {
        asked: RefCell::new(Vec::new()),
    };
    let source = "![A *plot*](img/my%20plot.png?v=2) ![remote](https://x.org/a.png) \
                  ![abs](/etc/a.png) ![drive](C:/a.png) ![data](data:image/png;base64,AA) \
                  ![again](img/my%20plot.png) ![gone](missing.png) <img src=\"b.png\" width=\"40\"> \
                  ![encoded](%2Fetc%2Fa.png) ![unc](%5C%5Cserver/a.png) ![scheme](%68ttp://x.org/a.png)\n";
    let markdown = Markdown::parse(source.as_bytes(), Some(&folder));
    assert_eq!(
        *folder.asked.borrow(),
        ["img/my plot.png", "missing.png", "b.png"]
    );
    let section = markdown.section(0);
    let images: Vec<_> = elements(&section.nodes)
        .into_iter()
        .filter_map(|element| match &element.body {
            Body::Image(image) => Some((image.clone(), element.source, element.style.clone())),
            _ => None,
        })
        .collect();
    assert_eq!(images.len(), 11);
    assert_eq!(&*images[0].0.source, "img/my%20plot.png?v=2");
    assert_eq!(images[0].0.alt, "A plot");
    assert_eq!(images[0].1, 0);
    assert_eq!(
        markdown.resource("img/my%20plot.png?v=2").as_deref(),
        Some(&b"img/my plot.png"[..])
    );
    assert!(markdown.resource("img/my%20plot.png").is_some());
    assert!(markdown.resource("https://x.org/a.png").is_none());
    assert!(markdown.resource("missing.png").is_none());
    assert_eq!(images[1].0.alt, "remote");
    assert_eq!(images[7].2.width, tree::Length::Px(40.));
    assert!(markdown.resource("b.png").is_some());

    let without = parse("![x](a.png)\n");
    assert!(without.resource("a.png").is_none());
}

#[test]
fn footnotes_go_to_the_end_in_order_of_reference() {
    let source = "[^b]: Second, defined first.\n\nOne[^a] two[^b] again[^a].\n\n[^a]: First.\n[^unused]: Never shown.\n";
    let markdown = parse(source);
    let section = markdown.section(0);
    let body = match &section.nodes[0] {
        Node::Element(body) => body,
        _ => panic!(),
    };
    let Node::Element(notes) = children(body).last().unwrap() else {
        panic!()
    };
    assert!(notes.style.border[0].width > 0.);
    let Node::Element(list) = &children(notes)[0] else {
        panic!()
    };
    let items: Vec<_> = children(list)
        .iter()
        .map(|node| match node {
            Node::Element(item) => item,
            _ => panic!(),
        })
        .collect();
    assert_eq!(items.len(), 2);
    assert_eq!(
        items[0].display,
        Display::ListItem(Marker::Text("1.".into()))
    );
    assert_eq!(items[0].id.as_deref(), Some("fn-a"));
    assert_eq!(plain(children(items[0])), "First.\u{a0}↩");
    assert_eq!(plain(children(items[1])), "Second, defined first.\u{a0}↩");
    assert_eq!(
        &source[items[1].source as usize..][..4],
        "[^b]",
        "a note is located at its definition"
    );
    assert!(!plain(&section.nodes).contains("Never"));

    let reference = by_id(&section, "fnref-a");
    assert_eq!(reference.style.vertical_align, VerticalAlign::Super);
    assert_eq!(
        reference.link,
        Some(Target::Internal {
            section: 0,
            id: Some("fn-a".into())
        })
    );
    assert_eq!(plain(children(reference)), "1");
    by_id(&section, "fnref-a-2");
    let back = elements(children(items[0]))
        .into_iter()
        .find(|element| element.link.is_some())
        .unwrap();
    assert_eq!(
        back.link,
        Some(Target::Internal {
            section: 0,
            id: Some("fnref-a".into())
        })
    );
}

#[test]
fn lists_number_and_check() {
    let markdown = parse("3. three\n4. four\n\n- [x] done\n- [ ] todo\n  - nested\n");
    let section = markdown.section(0);
    let markers: Vec<_> = elements(&section.nodes)
        .into_iter()
        .filter_map(|element| match &element.display {
            Display::ListItem(marker) => Some(marker.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        markers,
        [
            Marker::Text("3.".into()),
            Marker::Text("4.".into()),
            Marker::Task { checked: true },
            Marker::Task { checked: false },
            Marker::Circle,
        ]
    );
    assert!(!plain(&section.nodes).contains('['));
}

#[test]
fn tables_have_a_header_row_and_aligned_columns() {
    let markdown = parse("| a | b | c |\n|:--|:-:|--:|\n| 1 | 2 | 3 |\n");
    let section = markdown.section(0);
    let all = elements(&section.nodes);
    let table = all
        .iter()
        .find(|element| matches!(element.display, Display::Table { .. }))
        .unwrap();
    assert_eq!(table.display, Display::Table { collapse: true });
    let rows: Vec<_> = children(table)
        .iter()
        .map(|node| match node {
            Node::Element(row) => row,
            _ => panic!(),
        })
        .collect();
    assert_eq!(rows[0].display, Display::TableRow { header: true });
    assert_eq!(rows[1].display, Display::TableRow { header: false });
    let aligns: Vec<_> = children(rows[1])
        .iter()
        .map(|node| match node {
            Node::Element(cell) => cell.style.text_align,
            _ => panic!(),
        })
        .collect();
    assert_eq!(
        aligns,
        [TextAlign::Left, TextAlign::Center, TextAlign::Right]
    );
    let Node::Element(head) = &children(rows[0])[0] else {
        panic!()
    };
    assert_eq!(head.style.font_weight, 600);
}

#[test]
fn math_is_a_formula_at_its_dollar_sign() {
    let source = "Let $x^2$ be.\n\n$$\n\\int f\n$$\n";
    let markdown = parse(source);
    let section = markdown.section(0);
    let formulas: Vec<_> = elements(&section.nodes)
        .into_iter()
        .filter_map(|element| match &element.body {
            Body::Math(math) => Some((math.clone(), element.display.clone(), element.source)),
            _ => None,
        })
        .collect();
    assert_eq!(formulas.len(), 2);
    assert_eq!(formulas[0].0.tex, "x^2");
    assert!(!formulas[0].0.display);
    assert_eq!(formulas[0].1, Display::Inline);
    assert_eq!(&source[formulas[0].2 as usize..][..1], "$");
    assert!(formulas[1].0.display);
    assert_eq!(formulas[1].0.tex.trim(), "\\int f");
    assert_eq!(formulas[1].1, Display::Block);
}

#[test]
fn raw_html_maps_known_tags_and_keeps_the_text_of_others() {
    let source = "H<sub>2</sub>O <kbd>Ctrl</kbd> <blink>old</blink> <!-- hidden --> a<br>b\n\n\
                  <details>\n<summary>More</summary>\n\nInside **md**.\n\n</details>\n\n\
                  <p align=\"center\">\n  <a href=\"https://x.org\" id=\"logo\"><b>Hi</b></a>\n</p>\n";
    let markdown = parse(source);
    let section = markdown.section(0);
    let text = plain(&section.nodes);
    assert!(text.contains("old"));
    assert!(!text.contains("hidden"));
    assert!(!text.contains('<'));
    let all = elements(&section.nodes);
    let sub = all
        .iter()
        .find(|element| element.style.vertical_align == VerticalAlign::Sub)
        .unwrap();
    assert_eq!(plain(children(sub)), "2");
    assert_eq!(&source[sub.source as usize..][..5], "<sub>");
    let logo = by_id(&section, "logo");
    assert_eq!(logo.link, Some(Target::External("https://x.org".into())));
    assert_eq!(plain(children(logo)), "Hi");
    let centered = all
        .iter()
        .find(|element| element.style.text_align == TextAlign::Center)
        .unwrap();
    assert_eq!(centered.display, Display::Block);
    let details = all
        .iter()
        .find(|element| plain(children(element)).starts_with("More"))
        .unwrap();
    assert_eq!(plain(children(details)), "MoreInside md.");
    assert!(texts(&section.nodes).iter().any(|text| text.text == "b"));
    fn has_break(nodes: &[Node]) -> bool {
        nodes.iter().any(|node| match node {
            Node::Break => true,
            Node::Element(element) => has_break(children(element)),
            _ => false,
        })
    }
    assert!(has_break(&section.nodes));
}

#[test]
fn alerts_get_a_title() {
    let markdown = parse("> [!WARNING]\n> Careful.\n\n> plain quote\n");
    let section = markdown.section(0);
    assert_eq!(plain(&section.nodes), "WarningCareful.plain quote");
}

#[test]
fn handles_an_empty_file() {
    let markdown = parse("");
    assert_eq!(markdown.section_count(), 1);
    assert_eq!(markdown.section(0).nodes.len(), 1);
    assert!(markdown.contents().is_empty());
    assert_eq!(markdown.format(), Format::Markdown);
}

#[test]
fn odd_input_never_panics() {
    let readme = include_str!("../../README.md");
    for source in [
        readme,
        "<",
        "<a href='x",
        "<div>\n\n# Héllo\n\n</div></div></p>",
        "</b> <b><i>x</b></i>",
        "> <details>\n> <summary>é</summary>\n>\n> - [ ] x\n",
        "<img\nsrc=\"a.png\"\nalt=\"é\">",
        "[^x]\n\n[^x]: <b>loop[^x]</b>",
        "&#xFFFFFFFF; &#0; &;",
        "| a |\n|---|\n| <td>x</td> |",
        "<table><tr><th>a<td colspan=0>b</table>",
        "<script>never closed",
        "<!-- never closed",
        "# \n## ?!\n## ?!",
        "$$\n$$ $ $",
    ] {
        let markdown = parse(source);
        let section = markdown.section(0);
        for text in texts(&section.nodes) {
            assert!(text.source.start <= text.source.end);
            assert!(text.source.end as usize <= source.len());
        }
    }
}

#[test]
fn deep_html_nests_no_deeper_than_the_limit() {
    let source = "<div>".repeat(20_000) + "deep words" + &"</div>".repeat(20_000) + "\n";
    let markdown = parse(&source);
    let section = markdown.section(0);
    fn depth(nodes: &[Node]) -> usize {
        nodes
            .iter()
            .map(|node| match node {
                Node::Element(element) => 1 + depth(children(element)),
                _ => 0,
            })
            .max()
            .unwrap_or(0)
    }
    assert!(depth(&section.nodes) <= 65, "{}", depth(&section.nodes));
    assert!(plain(&section.nodes).contains("deep words"));
}

#[test]
fn an_html_table_caption_goes_before_the_table() {
    let markdown = parse("<table><caption>Results</caption><tr><td>a</td></tr></table>\n");
    let section = markdown.section(0);
    let top: Vec<&Element> = elements(&section.nodes)
        .into_iter()
        .filter(|element| {
            matches!(element.display, Display::Table { .. })
                || plain(children(element)) == "Results"
        })
        .collect();
    assert_eq!(top.len(), 2);
    assert_eq!(plain(children(top[0])), "Results");
    assert_eq!(top[0].style.text_align, TextAlign::Center);
    assert!(matches!(top[1].display, Display::Table { .. }));
    assert_eq!(plain(children(top[1])), "a");
}
