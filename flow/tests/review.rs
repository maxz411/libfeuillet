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
fn a_picture_with_a_percentage_width_leaves_its_table_s_other_columns_room() {
    let half = |display: &Display| {
        Node::Element(Element {
            display: display.clone(),
            style: style(|s| s.width = Length::Percent(50.)),
            body: Body::Image(feuillet_flow::tree::Image {
                source: "a.png".into(),
                alt: String::new(),
            }),
            id: None,
            link: None,
            source: 0,
        })
    };
    for display in [Display::Inline, Display::Block] {
        let mut book = book(vec![vec![table(vec![row(vec![
            cell(1, 1, vec![half(&display)]),
            cell(1, 1, vec![half(&display)]),
            cell(1, 1, vec![text("beside", 100)]),
        ])])]]);
        book.resources.insert("a.png".into(), png(1000, 100).into());
        let source = lay_out(book, &options());
        let [first, second] = pictures(&*source, 0)[..] else {
            panic!("two pictures");
        };
        let layer = source.text(0);
        let line = layer.lines.iter().find(|line| line.text == "beside");
        let beside = line.expect("the text on one line").bounds;
        // Each picture fills half of its column, and the text has the rest.
        let column = second.x0 - first.x0;
        assert!((first.width() - column / 2.).abs() < 0.5, "{first:?}");
        assert!((second.width() - column / 2.).abs() < 0.5, "{second:?}");
        assert!((beside.x0 - (second.x0 + column)).abs() < 0.5, "{beside:?}");
        assert!(column > 80. && beside.x1 <= 280.5, "{column} {beside:?}");
    }
}

#[test]
fn a_table_of_empty_cells_is_as_wide_as_it_says() {
    let blank = || {
        let style = style(|s| {
            s.background = Some([255, 0, 0, 255]);
            s.padding[0] = Length::Px(8.);
        });
        let display = Display::TableCell {
            columns: 1,
            rows: 1,
        };
        element(display, style, Vec::new())
    };
    let table = element(
        Display::Table { collapse: false },
        style(|s| s.width = Length::Percent(50.)),
        vec![row(vec![blank(), blank()])],
    );
    let source = lay_out(book(vec![vec![table]]), &options());
    let widths: Vec<f64> = source
        .drawing(0)
        .ops
        .into_iter()
        .filter_map(|op| match op {
            Op::Rect { rect, .. } => Some(rect.width()),
            _ => None,
        })
        .collect();
    assert_eq!(widths, [65., 65.]);
}

/// Lays out a table of a cell of `nodes` and one that says "beside", and
/// where the second one's column is: its text is whole, on one line.
fn beside(indent: Length, nodes: Vec<Node>) -> (Arc<dyn feuillet_page::Source>, f64) {
    let measured = element(
        Display::TableCell {
            columns: 1,
            rows: 1,
        },
        style(|s| s.text_indent = indent),
        nodes,
    );
    let mut book = book(vec![vec![table(vec![row(vec![
        measured,
        cell(1, 1, vec![text("beside", 100)]),
    ])])]]);
    book.resources
        .insert("wide.png".into(), png(1000, 50).into());
    book.resources
        .insert("small.png".into(), png(100, 50).into());
    let source = lay_out(book, &options());
    let layer = source.text(0);
    let line = layer.lines.iter().find(|line| line.text == "beside");
    let bounds = line.expect("the text on one line").bounds;
    assert!(bounds.x1 <= 280.5, "{bounds:?}");
    (source, bounds.x0)
}

fn picture(source: &str, display: Display, f: impl FnOnce(&mut Style)) -> Node {
    let mut node = image(source, "", display, 0);
    if let Node::Element(element) = &mut node {
        element.style = style(f);
    }
    node
}

#[test]
fn an_indented_cell_is_wider_by_its_indent_once() {
    let words = || vec![text("indented", 0)];
    let (_, plain) = beside(Length::Px(0.), words());
    // 20 pixels, and 5% of the table's 260 points at most.
    for (indent, wider) in [(Length::Px(20.), 15.), (Length::Percent(5.), 13.)] {
        let (source, x) = beside(indent, words());
        assert!((x - plain - wider).abs() < 0.5, "{x} after {plain}");
        assert!(lines(&source.text(0)).contains(&"indented".into()));
    }
}

#[test]
fn a_picture_at_most_as_wide_as_its_column_shrinks_with_it() {
    for display in [Display::Inline, Display::Block] {
        let full = |s: &mut Style| s.max_width = Length::Percent(100.);
        let (source, x) = beside(Length::Px(0.), vec![picture("wide.png", display, full)]);
        let rect = pictures(&*source, 0)[0];
        assert!(rect.width() > 200., "{rect:?}");
        assert!((rect.x1 - x).abs() < 0.5, "{rect:?} {x}");
    }
}

#[test]
fn a_block_picture_reserves_no_more_than_its_max_width() {
    let capped = |s: &mut Style| {
        s.width = Length::Px(1000.);
        s.max_width = Length::Px(40.);
    };
    let (source, x) = beside(
        Length::Px(0.),
        vec![picture("wide.png", Display::Block, capped)],
    );
    assert!((pictures(&*source, 0)[0].width() - 30.).abs() < 0.01);
    assert!((x - 50.).abs() < 0.5, "{x}");
}

#[test]
fn pictures_around_a_block_take_the_width_of_one() {
    let small = || picture("small.png", Display::Inline, |_| ());
    let (source, x) = beside(
        Length::Px(0.),
        vec![small(), block(vec![text("between", 0)]), small()],
    );
    assert_eq!(pictures(&*source, 0).len(), 2);
    assert!((x - 95.).abs() < 0.5, "{x}");
}

#[test]
fn a_nested_table_has_room_for_its_columns() {
    let words = |a: &str, b: &str| {
        row(vec![
            cell(1, 1, vec![text(a, 0)]),
            cell(1, 1, vec![text(b, 50)]),
        ])
    };
    let nested = table(vec![words("lanterns", "a"), words("a", "carried")]);
    let (source, _) = beside(Length::Px(0.), vec![nested]);
    let lines = lines(&source.text(0));
    assert!(lines.contains(&"lanterns".into()), "{lines:?}");
    assert!(lines.contains(&"carried".into()), "{lines:?}");
}

#[test]
fn a_block_picture_that_can_t_be_shown_has_room_for_its_alt_text() {
    let missing = image("missing.png", "a lantern", Display::Block, 0);
    let (source, _) = beside(Length::Px(0.), vec![missing]);
    let lines = lines(&source.text(0));
    assert!(lines.contains(&"a lantern".into()), "{lines:?}");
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

#[test]
fn a_row_taller_than_a_page_breaks_between_lines() {
    let source = lay_out(
        book(vec![vec![table(vec![row(vec![
            cell(1, 1, vec![text(&words(900, 4), 0)]),
            cell(1, 1, vec![text("side", 9000)]),
        ])])]]),
        &options(),
    );
    assert!(source.page_count() >= 2);
    let mut text = Vec::new();
    for page in 0..source.page_count() {
        let clip = source.drawing(page).ops.iter().find_map(|op| match op {
            Op::PushClip(rect) => Some(*rect),
            _ => None,
        });
        for line in &source.text(page).lines {
            // Each line whole on one page, inside what the page shows.
            assert!(line.bounds.y0 >= 19.5, "page {page}: {:?}", line.bounds);
            if let Some(clip) = clip {
                assert!(
                    line.bounds.y1 <= clip.y1 + 0.5,
                    "page {page}: {:?}",
                    line.bounds
                );
            }
            if line.text != "side" {
                text.push(line.text.clone());
            }
        }
    }
    assert_eq!(text.join(" "), words(900, 4));
}

#[cfg(feature = "math")]
#[test]
fn a_formula_written_over_two_lines_is_one_line_of_text() {
    let formula = Node::Element(Element {
        display: Display::Block,
        style: Arc::new(Style::default()),
        body: Body::Math(Math {
            tex: "a +\n  b".into(),
            display: true,
        }),
        id: None,
        link: None,
        source: 0,
    });
    let source = lay_out(book(vec![vec![formula]]), &options());
    assert_eq!(lines(&source.text(0)), ["a + b"]);
}

/// A long section with the wrappers that must not be split wrongly: a link
/// around everything, a right-to-left box with a left padding, and an empty
/// anchor before a padded paragraph at a stretch's edge.
fn long_section() -> Book {
    let mut nodes: Vec<Node> = (0..47)
        .map(|i| paragraph(&words(9, i), i as u32 * 100))
        .collect();
    nodes.push(Node::Element(Element {
        display: Display::Inline,
        style: Arc::new(Style::default()),
        body: Body::Children(Vec::new()),
        id: Some("mark".into()),
        link: None,
        source: 4700,
    }));
    nodes.push(element(
        Display::Block,
        style(|s| s.padding[0] = Length::Px(10.)),
        vec![text("padded", 4800)],
    ));
    nodes.extend((0..150).map(|i| paragraph(&words(9, i + 1), 5000 + i as u32 * 100)));
    let rtl = element(
        Display::Block,
        style(|s| {
            s.direction = feuillet_flow::tree::Direction::Rtl;
            s.padding[3] = Length::Px(30.);
        }),
        nodes,
    );
    let linked = Node::Element(Element {
        display: Display::Block,
        style: Arc::new(Style::default()),
        body: Body::Children(vec![rtl]),
        id: None,
        link: Some(Target::Internal {
            section: 0,
            id: Some("mark".into()),
        }),
        source: 0,
    });
    book(vec![vec![linked]])
}

/// What a page draws, as text to compare.
fn drawn(source: &dyn feuillet_page::Source, page: usize) -> Vec<String> {
    source
        .drawing(page)
        .ops
        .iter()
        .map(|op| match op {
            Op::Glyphs(run) => format!(
                "glyphs {:?} {} {:?} {:?}",
                run.transform.as_coeffs(),
                run.size,
                run.color,
                run.glyphs
            ),
            Op::Rect { rect, color } => format!("rect {rect:?} {color:?}"),
            Op::Path(path) => format!("path {:?} {:?}", path.transform.as_coeffs(), path.color),
            Op::Image(image) => format!("image {:?}", image.transform.as_coeffs()),
            Op::PushClip(rect) => format!("clip {rect:?}"),
            Op::PopClip => "pop".into(),
        })
        .collect()
}

#[test]
fn a_long_section_lays_out_the_same_on_one_thread_and_many() {
    let on = |threads: usize| {
        rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .build()
            .unwrap()
            .install(|| lay_out(long_section(), &options()))
    };
    let one = on(1);
    let many = on(8);
    assert_eq!(one.page_count(), many.page_count());
    assert!(one.page_count() > 5);
    for page in 0..one.page_count() {
        assert_eq!(
            format!("{:?}", one.text(page)),
            format!("{:?}", many.text(page)),
            "page {page}"
        );
        assert_eq!(one.links(page), many.links(page), "page {page}");
        assert_eq!(drawn(&*one, page), drawn(&*many, page), "page {page}");
        for y in [0., 100., 250., 399.] {
            let at = one.locate(page, y);
            assert_eq!(at, many.locate(page, y));
            assert_eq!(one.resolve(at), many.resolve(at));
        }
    }
    // The link around everything is on every page.
    for page in 0..one.page_count() {
        assert!(!one.links(page).is_empty(), "page {page}");
    }
    // The left padding moves the text right, whatever the direction.
    // (30px at 12pt text is 22.5pt.)
    let line = &one.text(0).lines[0];
    assert!((line.bounds.x0 - 42.5).abs() < 0.01, "{:?}", line.bounds);
}

fn spaced_cell(line_height: feuillet_flow::tree::LineHeight, children: Vec<Node>) -> Node {
    element(
        Display::TableCell {
            columns: 1,
            rows: 1,
        },
        style(|s| s.line_height = line_height),
        children,
    )
}

#[test]
fn a_tall_row_with_leading_locates_each_page_on_itself() {
    use feuillet_flow::tree::LineHeight;
    for factor in [1.5, 2.] {
        let source = lay_out(
            book(vec![vec![table(vec![row(vec![spaced_cell(
                LineHeight::Factor(factor),
                vec![text(&words(1200, 6), 0)],
            )])])]]),
            &options(),
        );
        assert!(source.page_count() >= 3);
        // Each line's own place (its first byte) opens the page it is on.
        let all = words(1200, 6);
        let mut cursor = 0;
        for page in 0..source.page_count() {
            for line in &source.text(page).lines {
                let at = cursor + all[cursor..].find(&line.text).expect("in order");
                cursor = at + line.text.len();
                let place = Location {
                    section: 0,
                    offset: at as u32,
                };
                assert_eq!(
                    source.resolve(place).page,
                    page,
                    "line-height {factor}: {}",
                    line.text
                );
            }
        }
    }
}

#[test]
fn a_tall_row_is_cut_at_the_lowest_place_no_item_crosses() {
    use feuillet_flow::tree::LineHeight;
    // A picture 300pt tall, then one scaled to the page's height, in a
    // padded middle-aligned cell beside long text: each fits a page, so it
    // is never cut.
    for picture_height in [400, 2000] {
        let picture = element(
            Display::TableCell {
                columns: 1,
                rows: 1,
            },
            style(|s| s.padding[0] = Length::Px(8.)),
            vec![image("tall.png", "", Display::Block, 0)],
        );
        let mut with_picture = book(vec![vec![table(vec![row(vec![
            picture,
            cell(1, 1, vec![text(&words(1500, 7), 100)]),
        ])])]]);
        with_picture
            .resources
            .insert("tall.png".into(), png(100, picture_height).into());
        let source = lay_out(with_picture, &options());
        let drawn: Vec<usize> = (0..source.page_count())
            .filter(|&page| !pictures(&*source, page).is_empty())
            .collect();
        assert_eq!(drawn.len(), 1, "the picture is drawn once: {drawn:?}");
        let rect = pictures(&*source, drawn[0])[0];
        assert!(rect.y0 >= 19.5 && rect.y1 <= 380.5, "{rect:?}");
        let full = |page: usize| {
            let layer = source.text(page);
            layer.lines.last().map_or(0., |line| line.bounds.y1)
        };
        assert!(full(0) > 300., "the first page is filled: {}", full(0));
    }

    // Two cells whose lines rarely line up: where no place is free of lines
    // the cut goes through them, and each line's text is on one page, so
    // each cell's text is there once, in order. (Breaking each cell at its
    // own line needs cells paginated apart.)
    let source = lay_out(
        book(vec![vec![table(vec![row(vec![
            spaced_cell(LineHeight::Normal, vec![text(&words(900, 8), 0)]),
            spaced_cell(LineHeight::Px(17.3), vec![text(&words(900, 9), 10_000)]),
        ])])]]),
        &options(),
    );
    let (mut left, mut right) = (Vec::new(), Vec::new());
    for page in 0..source.page_count() {
        for line in &source.text(page).lines {
            if line.bounds.x0 < 100. {
                left.push(line.text.clone());
            } else {
                right.push(line.text.clone());
            }
        }
    }
    assert_eq!(left.join(" "), words(900, 8));
    assert_eq!(right.join(" "), words(900, 9));
}

#[test]
fn a_list_item_starting_with_a_break_keeps_its_marker() {
    let item = element(
        Display::ListItem(feuillet_flow::tree::Marker::Disc),
        Arc::new(Style::default()),
        vec![Node::Break, text("after the break", 0)],
    );
    let list = element(
        Display::Block,
        style(|s| s.padding[3] = Length::Px(40.)),
        vec![item],
    );
    let source = lay_out(book(vec![vec![list]]), &options());
    let discs = source
        .drawing(0)
        .ops
        .iter()
        .filter(|op| matches!(op, Op::Path(_)))
        .count();
    assert_eq!(discs, 1);
}

/// Text set in a family the book doesn't have falls back to the one it
/// embeds, with no host or system fonts.
#[test]
fn falls_back_to_the_embedded_family() {
    let mut book = book(vec![vec![paragraph("Some words", 0)]]);
    book.fonts.push(feuillet_flow::FontFace {
        family: "Embedded".into(),
        weight: None,
        italic: None,
        data: font(),
    });
    let source = feuillet_flow::layout(Arc::new(book), &options(), &[]).unwrap();
    let drawn =
        source.drawing(0).ops.iter().any(
            |op| matches!(op, Op::Glyphs(run) if run.glyphs.iter().any(|glyph| glyph.id != 0)),
        );
    assert!(drawn);
}
