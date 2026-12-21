//! Unusual input gives bounded results, and what is drawn, found and
//! located agrees.

mod common;

use std::sync::Arc;

use common::*;
use feuillet_flow::tree::{
    Body, Break, Display, Element, Length, Math, Node, Style, Target, TextAlign,
};
use feuillet_page::{Location, Op};

fn cell(columns: u16, rows: u16, children: Vec<Node>) -> Node {
    element(
        Display::TableCell { columns, rows },
        Arc::new(Style::default()),
        children,
    )
}

fn row(cells: Vec<Node>) -> Node {
    element(
        Display::TableRow { header: false },
        Arc::new(Style::default()),
        cells,
    )
}

fn table(rows: Vec<Node>) -> Node {
    element(
        Display::Table { collapse: true },
        Arc::new(Style::default()),
        rows,
    )
}

/// Each picture drawn on a page and the rectangle it fills.
fn pictures(source: &dyn feuillet_page::Source, page: usize) -> Vec<feuillet_page::kurbo::Rect> {
    source
        .drawing(page)
        .ops
        .into_iter()
        .filter_map(|op| match op {
            Op::Image(image) => {
                let (w, h) = image.raster.size();
                Some(
                    image
                        .transform
                        .transform_rect_bbox(feuillet_page::kurbo::Rect::new(
                            0.,
                            0.,
                            f64::from(w),
                            f64::from(h),
                        )),
                )
            }
            _ => None,
        })
        .collect()
}

#[test]
fn a_huge_top_margin_leaves_no_run_of_blank_pages() {
    let spaced = element(
        Display::Block,
        style(|s| s.margin[0] = Length::Px(1e7)),
        vec![text("after the gap", 0)],
    );
    let source = lay_out(book(vec![vec![spaced]]), &options());
    assert_eq!(source.page_count(), 1);
    assert_eq!(lines(&source.text(0)), ["after the gap"]);
}

#[test]
fn a_wide_spanning_row_over_many_rows_stays_small() {
    let wide = row((0..60)
        .map(|_| cell(u16::MAX, 1, vec![text("w", 0)]))
        .collect());
    let mut rows = vec![wide];
    rows.extend((0..3000).map(|i| row(vec![cell(1, 1, vec![text("r", i)])])));
    let source = lay_out(book(vec![vec![table(rows)]]), &options());
    assert!(source.page_count() > 10);
}

#[test]
fn a_cell_spanning_rows_splits_at_a_page_break() {
    let mut rows = vec![row(vec![
        cell(1, 80, vec![text(&words(200, 2), 0)]),
        cell(1, 1, vec![text("side_0", 5000)]),
    ])];
    rows.extend((1..80).map(|i| {
        row(vec![cell(
            1,
            1,
            vec![text(&format!("side_{i}"), 5000 + i * 10)],
        )])
    }));
    let source = lay_out(book(vec![vec![table(rows)]]), &options());
    assert!(source.page_count() >= 2);
    let mut spanned = Vec::new();
    for page in 0..source.page_count() {
        for line in &source.text(page).lines {
            assert!(
                line.bounds.y0 >= 19.5 && line.bounds.y1 <= 380.5,
                "page {page}: {:?}",
                line.bounds
            );
            if !line.text.starts_with("side_") {
                spanned.push(line.text.clone());
            }
        }
    }
    assert_eq!(spanned.join(" "), words(200, 2));
}

#[test]
fn a_line_pulled_up_by_a_negative_margin_keeps_the_line_above_in_the_page() {
    let pulled = element(
        Display::Block,
        style(|s| s.margin[0] = Length::Px(-60.)),
        vec![text("pulled", 900)],
    );
    let source = lay_out(
        book(vec![vec![paragraph(&words(40, 1), 0), pulled]]),
        &options(),
    );
    let text = lines(&source.text(0)).join(" ");
    assert_eq!(text, words(40, 1) + " pulled");
}

#[test]
fn block_links_and_linked_block_pictures_can_be_clicked() {
    let target = Target::External("https://example.com".into());
    let block_link = Node::Element(Element {
        display: Display::Block,
        style: Arc::new(Style::default()),
        body: Body::Children(vec![text("a block link", 0)]),
        id: None,
        link: Some(target.clone()),
        source: 0,
    });
    let around_picture = Node::Element(Element {
        display: Display::Inline,
        style: Arc::new(Style::default()),
        body: Body::Children(vec![image("a.png", "", Display::Block, 20)]),
        id: None,
        link: Some(target),
        source: 20,
    });
    let mut book = book(vec![vec![block_link, block(vec![around_picture])]]);
    book.resources.insert("a.png".into(), png(40, 40).into());
    let source = lay_out(book, &options());
    let links = source.links(0);
    assert_eq!(links.len(), 2, "{links:?}");
    let line = &source.text(0).lines[0];
    assert!(links[0].rect.overlaps(line.bounds));
    let picture = pictures(&*source, 0)[0];
    assert!((links[1].rect.area() - picture.area()).abs() < 0.01);
}

#[test]
fn a_block_picture_with_a_percentage_width_is_that_wide_and_centred() {
    let picture = Node::Element(Element {
        display: Display::Block,
        style: style(|s| {
            s.width = Length::Percent(50.);
            s.margin[1] = Length::Auto;
            s.margin[3] = Length::Auto;
        }),
        body: Body::Image(feuillet_flow::tree::Image {
            source: "a.png".into(),
            alt: String::new(),
        }),
        id: None,
        link: None,
        source: 0,
    });
    let mut book = book(vec![vec![picture]]);
    book.resources.insert("a.png".into(), png(1000, 500).into());
    let source = lay_out(book, &options());
    let rect = pictures(&*source, 0)[0];
    assert!((rect.width() - 130.).abs() < 0.01, "{rect:?}");
    assert!((rect.x0 - 85.).abs() < 0.01, "{rect:?}");
}

#[test]
fn locating_in_a_table_finds_the_highest_line_of_any_cell() {
    // The short cell sits in the middle of its row, below the long cell's
    // first line.
    let source = lay_out(
        book(vec![vec![table(vec![row(vec![
            cell(1, 1, vec![text("short", 0)]),
            cell(1, 1, vec![text(&words(60, 3), 100)]),
        ])])]]),
        &options(),
    );
    assert_eq!(
        source.locate(0, 20.),
        Location {
            section: 0,
            offset: 100
        }
    );
}

#[test]
fn a_fixed_layout_page_locates_how_far_down_it() {
    let mut book = book(vec![vec![image("page.png", "", Display::Block, 0)]]);
    book.sections[0].page = Some((600., 800.));
    book.resources
        .insert("page.png".into(), png(600, 800).into());
    let source = lay_out(book, &options());
    let halfway = source.locate(0, 300.);
    assert_eq!(halfway.offset, 32768);
    let back = source.resolve(halfway);
    assert_eq!(back.page, 0);
    assert!((back.point.unwrap().y - 300.).abs() < 0.01);
}

#[test]
fn a_formula_shown_as_its_source_can_be_located() {
    let formula = Node::Element(Element {
        display: Display::Block,
        style: style(|s| s.text_align = TextAlign::Center),
        body: Body::Math(Math {
            // Unbalanced: no math engine accepts it.
            tex: "\\frac{1}{".into(),
            display: true,
        }),
        id: None,
        link: None,
        source: 77,
    });
    let source = lay_out(book(vec![vec![formula]]), &options());
    assert_eq!(
        source.locate(0, 0.),
        Location {
            section: 0,
            offset: 77
        }
    );
}

#[test]
fn an_empty_anchor_before_a_page_break_lands_on_the_same_page_laid_out_either_way() {
    let anchor = Node::Element(Element {
        display: Display::Inline,
        style: Arc::new(Style::default()),
        body: Body::Children(Vec::new()),
        id: Some("mark".into()),
        link: None,
        source: 0,
    });
    // Stretches split before a block every 48 nodes or so: the anchor ends
    // the first and the page break starts the second.
    let mut nodes: Vec<Node> = (0..47)
        .map(|i| paragraph(&words(5, i), i as u32 * 100))
        .collect();
    nodes.push(anchor);
    nodes.push(element(
        Display::Block,
        style(|s| s.break_before = Break::Page),
        vec![text("new page", 9000)],
    ));
    nodes.extend((0..100).map(|i| paragraph(&words(5, i), 10_000 + i as u32 * 100)));
    let link = |nodes: Vec<Node>| {
        let mut nodes = nodes;
        nodes.insert(
            0,
            block(vec![link(
                "to the mark",
                0,
                Target::Internal {
                    section: 0,
                    id: Some("mark".into()),
                },
            )]),
        );
        nodes
    };
    // A border (too thin to see) keeps the content from being split.
    let bordered = style(|s| {
        s.border[0] = feuillet_flow::tree::Border {
            width: 0.01,
            color: [0, 0, 0, 0],
        }
    });
    let whole = lay_out(
        book(vec![vec![element(
            Display::Block,
            bordered,
            link(nodes.clone()),
        )]]),
        &options(),
    );
    let split = lay_out(
        book(vec![vec![block(vec![block(link(nodes))])]]),
        &options(),
    );
    let goes = |source: &dyn feuillet_page::Source| match &source.links(0)[0].action {
        feuillet_page::Action::GoTo(destination) => destination.page,
        other => panic!("{other:?}"),
    };
    assert_eq!(goes(&*whole), goes(&*split));
}
