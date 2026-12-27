//! Lays real pages out and checks what a reader would see.

mod common;

use std::sync::Arc;

use common::*;
use feuillet_flow::tree::{Break, Display, Length, Marker, Node, Style, Target, WhiteSpace};
use feuillet_page::kurbo::Vec2;
use feuillet_page::{Action, LayoutOptions, Location, Op, Source};

#[test]
fn a_paragraph_wraps_inside_the_margins() {
    let source = lay_out(book(vec![vec![paragraph(&words(60, 0), 0)]]), &options());
    assert_eq!(source.page_count(), 1);
    let layer = source.text(0);
    assert!(layer.lines.len() > 3, "{:?}", lines(&layer));
    let mut previous_bottom = 0.;
    for line in &layer.lines {
        assert!(line.bounds.x0 >= 20. - 0.01, "{:?}", line.bounds);
        assert!(line.bounds.x1 <= 280. + 0.01, "{:?}", line.bounds);
        assert!(line.bounds.y0 >= previous_bottom - 0.01);
        previous_bottom = line.bounds.y1;
        assert!(!line.text.starts_with(' ') && !line.text.ends_with(' '));
        assert!(!line.text.contains("  "));
    }
    // The first line starts at the top left of the text area.
    let first = &layer.lines[0];
    assert!((first.bounds.x0 - 20.).abs() < 0.5, "{:?}", first.bounds);
    assert!(
        first.bounds.y0 >= 20. && first.bounds.y0 < 26.,
        "{:?}",
        first.bounds
    );
    // Every word is there once, in order.
    let joined = lines(&layer).join(" ");
    assert_eq!(joined, words(60, 0));
}

#[test]
fn glyph_boxes_come_from_the_layout() {
    let source = lay_out(book(vec![vec![paragraph("Hello world", 0)]]), &options());
    let layer = source.text(0);
    let line = &layer.lines[0];
    assert_eq!(line.text, "Hello world");
    // One box per character except the space, touching and in order.
    assert_eq!(line.glyphs.len(), 10);
    for pair in line.glyphs.windows(2) {
        assert!(pair[0].bounds.x1 <= pair[1].bounds.x0 + 0.01);
        assert_eq!(pair[0].bounds.y0, pair[1].bounds.y0);
    }
    assert_eq!(&line.text[line.glyphs[5].bytes.clone()], "w");
    // There is a gap where the space is.
    assert!(line.glyphs[5].bounds.x0 - line.glyphs[4].bounds.x1 > 1.);
    // The glyphs drawn sit where the text layer says.
    let drawing = source.drawing(0);
    let runs: Vec<_> = drawing
        .ops
        .iter()
        .filter_map(|op| match op {
            Op::Glyphs(run) => Some(run),
            _ => None,
        })
        .collect();
    assert_eq!(runs.len(), 1);
    let run = runs[0];
    assert_eq!(run.glyphs.len(), 11);
    let origin = run.transform.translation();
    let first_x = origin.x + f64::from(run.glyphs[0].x);
    let w_x = origin.x + f64::from(run.glyphs[6].x);
    assert!((first_x - line.glyphs[0].bounds.x0).abs() < 0.01);
    assert!((w_x - line.glyphs[5].bounds.x0).abs() < 0.01);
    assert!((run.size - 12.).abs() < 0.001);
}

#[test]
fn white_space_collapses_across_elements() {
    let source = lay_out(
        book(vec![vec![block(vec![
            text("  one   two\n\tthree ", 0),
            element(
                Display::Inline,
                style(|s| s.font_weight = 700),
                vec![text(" four  ", 20)],
            ),
            text(" five  ", 30),
        ])]]),
        &options(),
    );
    assert_eq!(lines(&source.text(0)), ["one two three four five"]);
}

#[test]
fn preformatted_text_keeps_its_lines_and_wraps_when_asked() {
    let pre = style(|s| s.white_space = WhiteSpace::Pre);
    let wrap = style(|s| s.white_space = WhiteSpace::PreWrap);
    let long = "x".repeat(10) + " " + &words(40, 1);
    let source = lay_out(
        book(vec![vec![
            element(Display::Block, pre, vec![text("a  b\n  c\n", 0)]),
            element(Display::Block, wrap, vec![text(&long, 100)]),
        ]]),
        &options(),
    );
    let lines = lines(&source.text(0));
    assert_eq!(lines[0], "a b");
    assert_eq!(lines[1], "c");
    assert!(lines.len() > 4, "{lines:?}");
}

#[test]
fn line_breaks_and_text_transform() {
    let upper = style(|s| s.text_transform = feuillet_flow::tree::TextTransform::Uppercase);
    let source = lay_out(
        book(vec![vec![block(vec![
            text("first", 0),
            feuillet_flow::tree::Node::Break,
            text(" second", 6),
            feuillet_flow::tree::Node::Break,
            element(Display::Inline, upper, vec![text("loud", 20)]),
        ])]]),
        &options(),
    );
    assert_eq!(lines(&source.text(0)), ["first", "second", "LOUD"]);
}

#[test]
fn long_text_fills_pages() {
    let paragraphs: Vec<_> = (0..12)
        .map(|i| paragraph(&words(90, i), i as u32 * 1000))
        .collect();
    let source = lay_out(book(vec![paragraphs]), &options());
    assert!(source.page_count() > 2);
    for page in 0..source.page_count() {
        let layer = source.text(page);
        for line in &layer.lines {
            assert!(
                line.bounds.y1 <= 380. + 0.5,
                "page {page} {:?}",
                line.bounds
            );
            assert!(line.bounds.y0 >= 19.5);
        }
    }
    // The text reads through in order across pages.
    let expected: Vec<_> = (0..12).map(|i| words(90, i)).collect();
    assert_eq!(all_text(&*source).replace(" | ", " "), expected.join(" "));
}

#[test]
fn a_page_break_leaves_two_lines_of_a_paragraph_on_each_side() {
    let block_of = |count: usize| {
        let line = |_| [text("a line", 0), feuillet_flow::tree::Node::Break];
        let mut nodes: Vec<_> = (0..count).flat_map(line).collect();
        nodes.pop();
        block(nodes)
    };
    let page_lines = |blocks| -> Vec<usize> {
        let source = lay_out(book(vec![blocks]), &options());
        (0..source.page_count())
            .map(|page| source.text(page).lines.len())
            .collect()
    };
    let full = page_lines(vec![block_of(60)])[0];
    // One line too many for a page would leave a widow.
    assert_eq!(page_lines(vec![block_of(full + 1)]), [full - 1, 2]);
    // Room for one line of the second block would leave an orphan.
    let blocks = vec![block_of(full - 1), block_of(5)];
    assert_eq!(page_lines(blocks), [full - 1, 5]);
}

#[test]
fn each_section_starts_a_new_page_and_breaks_are_honoured() {
    let breaking = style(|s| s.break_before = Break::Page);
    let source = lay_out(
        book(vec![
            vec![paragraph("one", 0)],
            vec![
                paragraph("two", 0),
                element(Display::Block, breaking, vec![text("three", 10)]),
            ],
        ]),
        &options(),
    );
    assert_eq!(all_text(&*source), "one | two | three");
}

#[test]
fn a_section_with_nothing_to_show_takes_no_page() {
    let source = lay_out(
        book(vec![
            vec![],
            vec![paragraph("one", 0)],
            vec![text("  ", 0)],
            vec![paragraph("two", 0)],
            vec![],
        ]),
        &options(),
    );
    assert_eq!(all_text(&*source), "one | two");
    // Locations in an empty section go to the next page shown.
    let at = |section| source.resolve(Location { section, offset: 0 }).page;
    assert_eq!([at(0), at(1), at(2), at(3), at(4)], [0, 0, 1, 1, 1]);
    // A book of nothing still has its page.
    assert_eq!(
        lay_out(book(vec![vec![], vec![]]), &options()).page_count(),
        1
    );
}

#[test]
fn text_inside_a_superscript_stays_raised() {
    use feuillet_flow::tree::VerticalAlign;
    let raised = style(|s| {
        s.vertical_align = VerticalAlign::Super;
        s.font_size = 12.;
    });
    let inner = element(
        Display::Inline,
        style(|s| s.font_size = 12.),
        vec![text("er", 1)],
    );
    let source = lay_out(
        book(vec![vec![block(vec![
            text("1", 0),
            element(Display::Inline, raised, vec![inner]),
            text(" trimestre", 3),
        ])]]),
        &options(),
    );
    // The drawn baselines, run by run: "1", "er", " trimestre".
    let baselines: Vec<(usize, f32)> = source
        .drawing(0)
        .ops
        .iter()
        .filter_map(|op| match op {
            Op::Glyphs(run) => Some((run.glyphs.len(), run.glyphs[0].y)),
            _ => None,
        })
        .collect();
    let [(1, one), (2, er), (_, rest)] = baselines[..] else {
        panic!("{baselines:?}");
    };
    assert!(er < one - 2., "{baselines:?}");
    assert_eq!(one, rest);
}

#[test]
fn the_body_background_fills_every_page() {
    let body = element(
        Display::Block,
        style(|s| s.background = Some([245, 245, 245, 255])),
        vec![paragraph(&words(400, 1), 0)],
    );
    let source = lay_out(book(vec![vec![body]]), &options());
    assert!(source.page_count() > 1);
    for page in 0..source.page_count() {
        let rects: Vec<_> = source
            .drawing(page)
            .ops
            .into_iter()
            .filter_map(|op| match op {
                Op::Rect { rect, .. } => Some(rect),
                _ => None,
            })
            .collect();
        // One rectangle, the whole page; the body's box paints none.
        assert_eq!(rects.len(), 1, "page {page}");
        assert_eq!((rects[0].width(), rects[0].height()), (300., 400.));
    }
}

#[test]
fn a_heading_stays_with_the_next_block() {
    // Fill the first page nearly to the bottom, then a heading.
    let filler: Vec<_> = (0..3)
        .map(|i| paragraph(&words(70, i), i as u32 * 1000))
        .collect();
    let mut nodes = filler;
    nodes.push(heading("Chapter heading", 5000));
    nodes.push(paragraph(&words(80, 9), 6000));
    let source = lay_out(book(vec![nodes]), &options());
    for page in 0..source.page_count() {
        let lines = lines(&source.text(page));
        if lines.last().is_some_and(|line| line.contains("Chapter")) {
            panic!("the heading ends page {page}");
        }
    }
    let page = (0..source.page_count())
        .find(|&page| {
            lines(&source.text(page))
                .iter()
                .any(|l| l == "Chapter heading")
        })
        .expect("the heading is shown");
    let lines = lines(&source.text(page));
    let at = lines.iter().position(|l| l == "Chapter heading").unwrap();
    assert!(lines.len() >= at + 3, "{lines:?}");
}

#[test]
fn margins_collapse_and_drop_at_a_page_top() {
    let spaced = |at| {
        element(
            Display::Block,
            style(|s| {
                s.margin[0] = Length::Px(20.);
                s.margin[2] = Length::Px(30.);
            }),
            vec![text("line", at)],
        )
    };
    let source = lay_out(book(vec![vec![spaced(0), spaced(10)]]), &options());
    let layer = source.text(0);
    let gap = layer.lines[1].bounds.y0 - layer.lines[0].bounds.y1;
    // 30px collapses with 20px: 30px, which at 12pt text is 22.5pt.
    let line_gap = layer.lines[0].bounds.y0 - 20.;
    assert!((gap - 22.5).abs() < 1.5, "gap {gap}, first top {line_gap}");
    // The section's first margin is kept: 20px is 15pt.
    assert!(line_gap > 14., "{line_gap}");
}

#[test]
fn lists_hang_markers_before_the_first_line() {
    let item = |marker, words: &str, at| {
        element(
            Display::ListItem(marker),
            style(|s| s.margin[3] = Length::Px(0.)),
            vec![text(words, at)],
        )
    };
    let list = element(
        Display::Block,
        style(|s| s.padding[3] = Length::Px(40.)),
        vec![
            item(Marker::Disc, "apples", 0),
            item(Marker::Text("2.".into()), "pears", 10),
            item(Marker::Task { checked: true }, "plums", 20),
        ],
    );
    let source = lay_out(book(vec![vec![list]]), &options());
    let layer = source.text(0);
    // Markers aren't text; the items' text starts after the padding.
    assert_eq!(lines(&layer), ["apples", "pears", "plums"]);
    for line in &layer.lines {
        assert!((line.bounds.x0 - 50.).abs() < 0.5, "{:?}", line.bounds);
    }
    let drawing = source.drawing(0);
    // The disc and the checkbox are paths left of the text; "2." is glyphs.
    let paths: Vec<_> = drawing
        .ops
        .iter()
        .filter_map(|op| match op {
            Op::Path(path) => Some(path.path.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(paths.len(), 3, "disc, box and tick");
    for path in &paths {
        let bounds = feuillet_page::kurbo::Shape::bounding_box(path);
        assert!(bounds.x1 < 50. && bounds.x0 > 20., "{bounds:?}");
    }
    let glyph_runs = drawing
        .ops
        .iter()
        .filter(|op| matches!(op, Op::Glyphs(_)))
        .count();
    assert_eq!(glyph_runs, 4);
}

#[test]
fn links_are_clickable_per_line() {
    let source = lay_out(
        book(vec![
            vec![block(vec![
                text("See ", 0),
                link(
                    "the second section",
                    4,
                    Target::Internal {
                        section: 1,
                        id: Some("there".into()),
                    },
                ),
                text(" or ", 30),
                link(
                    "the web",
                    34,
                    Target::External("https://example.com".into()),
                ),
            ])],
            vec![
                paragraph(&words(200, 3), 0),
                with_id(paragraph("Target", 2000), "there"),
            ],
        ]),
        &options(),
    );
    let links = source.links(0);
    assert_eq!(links.len(), 2);
    let Action::GoTo(destination) = &links[0].action else {
        panic!("{:?}", links[0].action);
    };
    let target_page = destination.page;
    assert!(target_page >= 1);
    let point = destination.point.expect("a point");
    let layer = source.text(target_page);
    let target_line = layer
        .lines
        .iter()
        .find(|line| line.text == "Target")
        .expect("the target is on the page the link leads to");
    assert!(
        (target_line.bounds.y0 - point.y).abs() < 3.,
        "{point:?} {:?}",
        target_line.bounds
    );
    assert_eq!(links[1].action, Action::Open("https://example.com".into()));
    // The link covers its words.
    let first_line = &source.text(0).lines[0];
    let see_end = first_line.glyphs[2].bounds.x1;
    assert!(links[0].rect.x0 >= see_end);
}

#[test]
fn a_tables_last_border_stays_on_its_page() {
    let border = feuillet_flow::tree::Border {
        width: 4.,
        color: [0, 0, 0, 255],
    };
    let cell = element(
        Display::TableCell {
            columns: 1,
            rows: 1,
        },
        style(|s| s.border = [border; 4]),
        vec![text("cell", 0)],
    );
    let row = element(
        Display::TableRow { header: false },
        Arc::new(Style::default()),
        vec![cell],
    );
    let table = element(
        Display::Table { collapse: true },
        Arc::new(Style::default()),
        vec![row],
    );
    let next = element(
        Display::Block,
        style(|s| s.break_before = Break::Page),
        vec![text("next", 10)],
    );
    let source = lay_out(book(vec![vec![table, next]]), &options());
    let borders = |page: usize| {
        let ops = source.drawing(page).ops;
        ops.iter()
            .filter_map(|op| match op {
                Op::Rect { rect, .. } => Some(*rect),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(source.page_count(), 2);
    assert_eq!((borders(0).len(), borders(1).len()), (4, 0));
    // The bottom one is where the row put it, not pulled up over its text.
    let bottom = borders(0).iter().map(|rect| rect.y1).fold(0., f64::max);
    let line = source.text(0).lines[0].bounds;
    assert!(bottom - 3. >= line.y1 - 0.01, "{bottom} {line:?}");
}

#[test]
fn a_table_breaks_between_rows_across_pages() {
    let cell = |words: &str, at| {
        element(
            Display::TableCell {
                columns: 1,
                rows: 1,
            },
            style(|s| {
                s.padding = [Length::Px(2.); 4];
                s.border = [feuillet_flow::tree::Border {
                    width: 1.,
                    color: [0, 0, 0, 255],
                }; 4];
            }),
            vec![text(words, at)],
        )
    };
    let row = |i: u32, header: bool| {
        element(
            Display::TableRow { header },
            Arc::new(Style::default()),
            vec![
                cell(&format!("row_{i}"), i * 100),
                cell(&words(8 + (i as usize % 5) * 6, i as usize), i * 100 + 10),
            ],
        )
    };
    let mut rows = vec![row(0, true)];
    rows.extend((1..40).map(|i| row(i, false)));
    let table = element(
        Display::Table { collapse: true },
        Arc::new(Style::default()),
        rows,
    );
    let source = lay_out(book(vec![vec![table]]), &options());
    assert!(source.page_count() >= 3, "{}", source.page_count());
    let mut seen = Vec::new();
    for page in 0..source.page_count() {
        let layer = source.text(page);
        let labels: Vec<String> = layer
            .lines
            .iter()
            .filter(|line| line.text.starts_with("row_"))
            .map(|line| line.text.clone())
            .collect();
        // A row never splits: its label's page has all its lines.
        for line in &layer.lines {
            assert!(
                line.bounds.y1 <= 380.5 && line.bounds.y0 >= 19.5,
                "{:?}",
                line.bounds
            );
        }
        seen.extend(labels);
    }
    let expected: Vec<String> = (0..40).map(|i| format!("row_{i}")).collect();
    assert_eq!(seen, expected);
    // The first column is narrower than the second, which has more text.
    let layer = source.text(0);
    let label = layer.lines.iter().find(|l| l.text == "row_1").unwrap();
    let text = layer
        .lines
        .iter()
        .find(|l| {
            l.bounds.y0 < label.bounds.y1 && l.bounds.y1 > label.bounds.y0 && l.text != "row_1"
        })
        .unwrap();
    assert!(label.bounds.x1 < text.bounds.x0);
    assert!(text.bounds.x0 < 120., "{:?}", text.bounds);
    // Borders are drawn as rectangles.
    let rects = source
        .drawing(0)
        .ops
        .iter()
        .filter(|op| matches!(op, Op::Rect { .. }))
        .count();
    assert!(rects > 10);
}

#[test]
fn cells_sit_in_their_row_as_their_alignment_says() {
    use feuillet_flow::tree::CellAlign;
    let cell = |words: &str, at, align, size: f32| {
        element(
            Display::TableCell {
                columns: 1,
                rows: 1,
            },
            style(|s| {
                s.cell_align = align;
                s.font_size = size;
            }),
            vec![text(words, at)],
        )
    };
    let row = element(
        Display::TableRow { header: false },
        Arc::new(Style::default()),
        vec![
            cell(&words(30, 3), 0, CellAlign::Top, 16.),
            cell("top", 40, CellAlign::Top, 16.),
            cell("middle", 50, CellAlign::Middle, 16.),
            cell("bottom", 60, CellAlign::Bottom, 16.),
            cell("big", 70, CellAlign::Baseline, 32.),
            cell("base", 80, CellAlign::Baseline, 16.),
        ],
    );
    let table = element(
        Display::Table { collapse: false },
        Arc::new(Style::default()),
        vec![row],
    );
    let source = lay_out(book(vec![vec![table]]), &options());
    let layer = source.text(0);
    let line = |text: &str| layer.lines.iter().find(|l| l.text == text).unwrap().bounds;
    let first = layer.lines.first().unwrap().bounds;
    let last = layer
        .lines
        .iter()
        .rfind(|l| l.bounds.x0 < first.x1)
        .unwrap()
        .bounds;
    assert!(
        last.y0 > first.y0 + 30.,
        "the first cell is tallest: {first:?} {last:?}"
    );
    let (top, middle, bottom) = (line("top"), line("middle"), line("bottom"));
    assert!((top.y0 - first.y0).abs() < 0.5, "{top:?}");
    assert!((bottom.y1 - last.y1).abs() < 0.5, "{bottom:?}");
    let centre = (first.y0 + last.y1) / 2.;
    assert!(
        ((middle.y0 + middle.y1) / 2. - centre).abs() < 1.,
        "{middle:?}"
    );
    // Baselines line up: the small text's bottom sits near the big one's.
    let (big, base) = (line("big"), line("base"));
    assert!(
        base.y1 < big.y1 && big.y1 - base.y1 < 4.,
        "{big:?} {base:?}"
    );
}

#[test]
fn laying_out_reads_only_image_headers() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    /// A book that counts whole reads and serves headers on their own.
    struct Counting(Book, AtomicUsize);
    impl feuillet_flow::Content for Counting {
        fn format(&self) -> feuillet_page::Format {
            self.0.format()
        }
        fn section_count(&self) -> usize {
            self.0.section_count()
        }
        fn section(&self, index: usize) -> Arc<feuillet_flow::tree::Section> {
            self.0.section(index)
        }
        fn resource(&self, source: &str) -> Option<Arc<[u8]>> {
            self.1.fetch_add(1, Ordering::Relaxed);
            self.0.resource(source)
        }
        fn resource_prefix(&self, source: &str, len: usize) -> Option<Arc<[u8]>> {
            let bytes = self.0.resource(source)?;
            Some(bytes[..len.min(bytes.len())].into())
        }
    }
    let mut book = book(vec![vec![image("a.png", "A", Display::Block, 0)]]);
    book.resources.insert("a.png".into(), png(64, 32).into());
    let content = Arc::new(Counting(book, AtomicUsize::new(0)));
    let source = feuillet_flow::layout(content.clone(), &options(), &[font()]).unwrap();
    let reads = || content.1.load(Ordering::Relaxed);
    assert_eq!(reads(), 0, "laying out read a whole picture");
    let draw = |source: &dyn feuillet_page::Source| {
        for op in source.drawing(0).ops {
            if let Op::Image(image) = op {
                let region = feuillet_page::PixelRect {
                    x: 0,
                    y: 0,
                    width: 64,
                    height: 32,
                };
                assert_eq!(
                    image.raster.render(region, 1, &mut Vec::new()),
                    Some((64, 32))
                );
                return;
            }
        }
        panic!("no picture drawn");
    };
    draw(&*source);
    assert_eq!(reads(), 1);
    // A relayout finds the decoded pixels again.
    let bigger = feuillet_page::LayoutOptions {
        font_size: 16.,
        ..options()
    };
    draw(&*source.relaid(&bigger).unwrap());
    assert_eq!(reads(), 1);
}

#[test]
fn images_scale_to_fit_and_never_split() {
    let mut book = book(vec![vec![
        paragraph(&words(120, 1), 0),
        image("big.png", "A big picture", Display::Block, 900),
        image("small.png", "small", Display::Block, 950),
        image("missing.png", "Not here", Display::Block, 990),
    ]]);
    book.resources
        .insert("big.png".into(), png(2000, 1000).into());
    book.resources
        .insert("small.png".into(), png(40, 20).into());
    let source = lay_out(book, &options());
    let mut images = Vec::new();
    for page in 0..source.page_count() {
        for op in source.drawing(page).ops {
            if let Op::Image(image) = op {
                let rect = image
                    .transform
                    .transform_rect_bbox(feuillet_page::kurbo::Rect::new(
                        0.,
                        0.,
                        f64::from(image.raster.size().0),
                        f64::from(image.raster.size().1),
                    ));
                images.push((page, rect));
            }
        }
    }
    assert_eq!(images.len(), 2);
    let (_, big) = images[0];
    assert!((big.width() - 260.).abs() < 0.01, "{big:?}");
    assert!((big.height() - 130.).abs() < 0.01);
    assert!(big.y0 >= 20. && big.y1 <= 380.);
    // The small one is its natural size: 40px at 12pt text is 30pt.
    let (_, small) = images[1];
    assert!((small.width() - 30.).abs() < 0.01, "{small:?}");
    // Its alt text is its selectable text; the missing one shows its alt.
    let text = all_text(&*source);
    assert!(text.contains("A big picture"));
    assert!(text.contains("Not here"));
    // Pixels decode when drawn, at the reduction asked for.
    let raster = (0..source.page_count())
        .flat_map(|page| source.drawing(page).ops)
        .find_map(|op| match op {
            Op::Image(image) if image.raster.size() == (40, 20) => Some(image.raster),
            _ => None,
        })
        .expect("the small image");
    let mut out = Vec::new();
    let region = feuillet_page::PixelRect {
        x: 0,
        y: 0,
        width: 40,
        height: 20,
    };
    let (raster_w, raster_h) = raster.render(region, 2, &mut out).expect("decodes");
    assert_eq!((raster_w, raster_h), (20, 10));
    assert_eq!(out.len(), 20 * 10 * 4);
    assert_eq!(&out[..4], &[200, 200, 200, 200]);
}

#[test]
fn locations_survive_a_relayout_at_another_text_size() {
    let paragraphs: Vec<_> = (0..30)
        .map(|i| paragraph(&words(60, i), i as u32 * 1000))
        .collect();
    let source = lay_out(book(vec![paragraphs]), &options());
    let bigger = source
        .relaid(&feuillet_page::LayoutOptions {
            font_size: 20.,
            ..options()
        })
        .expect("reflows");
    assert!(bigger.page_count() > source.page_count());
    assert_eq!(bigger.layout().unwrap().font_size, 20.);
    // The line at the top of page 3 is still at the top of what we resolve to.
    let page = 3;
    let top_line = source.text(page).lines[0].text.clone();
    let location = source.locate(page, 0.);
    let there = bigger.resolve(location);
    let layer = bigger.text(there.page);
    let point = there.point.unwrap();
    let line = layer
        .lines
        .iter()
        .find(|line| (line.bounds.y0 - point.y).abs() < 3.)
        .expect("a line at the point");
    // That line holds the first word of the old top line.
    let first_word = top_line.split(' ').next().unwrap();
    assert!(
        line.text.contains(first_word),
        "{} vs {}",
        line.text,
        top_line
    );
    // And it round-trips within the same layout.
    let back = source.resolve(location);
    assert_eq!(back.page, page);
    // Past the end: the end of the last page.
    let end = source.resolve(Location {
        section: 9,
        offset: 0,
    });
    assert_eq!(end.page, source.page_count() - 1);
}

#[test]
fn the_outline_resolves_to_pages() {
    let mut book = book(vec![
        vec![paragraph("Intro", 0)],
        vec![
            with_id(heading("Part two", 0), "two"),
            paragraph("body", 20),
        ],
    ]);
    book.contents = vec![
        feuillet_flow::Heading {
            title: " Intro ".into(),
            target: Some(Target::Internal {
                section: 0,
                id: None,
            }),
            children: vec![],
        },
        feuillet_flow::Heading {
            title: "Part two".into(),
            target: Some(Target::Internal {
                section: 1,
                id: Some("two".into()),
            }),
            children: vec![],
        },
    ];
    let source = lay_out(book, &options());
    let outline = source.outline();
    assert_eq!(outline.len(), 2);
    assert_eq!(outline[0].title, "Intro");
    assert_eq!(outline[0].destination.unwrap().page, 0);
    assert_eq!(outline[1].destination.unwrap().page, 1);
}

#[test]
fn an_empty_document_is_one_blank_page() {
    let source = lay_out(book(vec![vec![]]), &options());
    assert_eq!(source.page_count(), 1);
    assert!(source.text(0).lines.is_empty());
    assert_eq!(source.locate(0, 100.), Location::default());
    assert_eq!(source.resolve(Location::default()).page, 0);
}

#[test]
fn a_fixed_layout_page_keeps_its_size() {
    let mut book = book(vec![vec![image("cover.png", "", Display::Block, 0)]]);
    book.sections[0].page = Some((600., 800.));
    book.resources
        .insert("cover.png".into(), png(600, 800).into());
    let source = lay_out(book, &options());
    assert_eq!(source.page_count(), 1);
    assert_eq!(
        source.page_size(0),
        feuillet_page::kurbo::Size::new(450., 600.)
    );
    assert!(source.layout().is_none());
    assert!(source.relaid(&options()).is_none());
    assert!(source.text(0).image_fraction > 0.99);
}

#[test]
fn a_long_section_laid_out_in_stretches_matches_one_laid_out_whole() {
    let nodes: Vec<_> = (0..300)
        .map(|i| {
            let mut node = paragraph(&words(20 + i % 30, i), i as u32 * 400);
            if i % 37 == 0 {
                node = heading(&format!("Part {i}"), i as u32 * 400);
            }
            node
        })
        .collect();
    // A block with a border (too thin to see) holding everything is laid
    // out in one go; plain wrappers are seen through and their content
    // split. (A background wouldn't do: the page's canvas takes it.)
    let bordered = style(|s| {
        s.border[0] = feuillet_flow::tree::Border {
            width: 0.01,
            color: [0, 0, 0, 0],
        }
    });
    let whole = lay_out(
        book(vec![vec![element(Display::Block, bordered, nodes.clone())]]),
        &options(),
    );
    let split = lay_out(book(vec![vec![block(vec![block(nodes)])]]), &options());
    assert_eq!(whole.page_count(), split.page_count());
    for page in 0..whole.page_count() {
        let a = whole.text(page);
        let b = split.text(page);
        assert_eq!(lines(&a), lines(&b), "page {page}");
        for (a, b) in a.lines.iter().zip(&b.lines) {
            assert!((a.bounds.y0 - b.bounds.y0).abs() < 0.01, "page {page}");
        }
    }
}

#[test]
fn synthetic_text_is_shown_but_never_located() {
    let synthetic = feuillet_flow::tree::Node::Text(feuillet_flow::tree::Text {
        text: "Note".into(),
        source: 40..40,
    });
    let source = lay_out(
        book(vec![vec![
            block(vec![synthetic]),
            paragraph("real words", 50),
        ]]),
        &options(),
    );
    assert_eq!(lines(&source.text(0)), ["Note", "real words"]);
    // Asking above everything gives the first real text, not the note.
    assert_eq!(
        source.locate(0, 0.),
        Location {
            section: 0,
            offset: 50
        }
    );
}

#[test]
fn an_inline_image_sits_on_the_baseline_with_its_alt_as_text() {
    let mut book = book(vec![vec![block(vec![
        text("before ", 0),
        image("dot.png", "dot", Display::Inline, 7),
        text(" after", 8),
    ])]]);
    book.resources.insert("dot.png".into(), png(16, 16).into());
    let source = lay_out(book, &options());
    let layer = source.text(0);
    assert_eq!(lines(&layer), ["before dot after"]);
    let line = &layer.lines[0];
    let image = source
        .drawing(0)
        .ops
        .into_iter()
        .find_map(|op| match op {
            Op::Image(image) => Some(image.transform.translation()),
            _ => None,
        })
        .unwrap();
    let dot = &line.glyphs[6];
    assert_eq!(&line.text[dot.bytes.clone()], "dot");
    assert!((dot.bounds.x0 - image.x).abs() < 0.01);
    // 16px is 12pt: its bottom on the baseline, inside the line.
    assert!(image.y + 12. <= line.bounds.y1 + 0.01);
}

#[cfg(feature = "math")]
#[test]
fn formulas_are_laid_out_with_their_source_as_text() {
    use feuillet_flow::tree::{Body, Element, Math, Node};
    let math = |tex: &str, display: bool| {
        Node::Element(Element {
            display: if display {
                Display::Block
            } else {
                Display::Inline
            },
            style: style(|s| {
                if display {
                    s.text_align = feuillet_flow::tree::TextAlign::Center
                }
            }),
            body: Body::Math(Math {
                tex: tex.into(),
                display,
            }),
            id: None,
            link: None,
            source: 0,
        })
    };
    let source = lay_out(
        book(vec![vec![
            block(vec![text("so ", 0), math("x^2", false), text(" holds", 10)]),
            math(r"\frac{a}{b}", true),
            block(vec![math(r"\foo{x}", false)]),
        ]]),
        &options(),
    );
    let layer = source.text(0);
    assert_eq!(lines(&layer), ["so x^2 holds", r"\frac{a}{b}", r"\foo{x}"]);
    // The formula is one glyph; the display one is centred.
    assert_eq!(layer.lines[0].glyphs.len(), 2 + 1 + 5);
    let display = &layer.lines[1].bounds;
    assert!(
        ((display.x0 + display.x1) / 2. - 150.).abs() < 1.,
        "{display:?}"
    );
    // Its fraction bar is a rule.
    assert!(
        source
            .drawing(0)
            .ops
            .iter()
            .any(|op| matches!(op, Op::Rect { .. }))
    );
    // Formulas are set in KaTeX's faces; a command RaTeX doesn't know shows
    // its source in the text's (here monospace falls back to the host font).
    let text_font = common::font();
    let runs: Vec<_> = source
        .drawing(0)
        .ops
        .into_iter()
        .filter_map(|op| match op {
            Op::Glyphs(run) => Some(*run),
            _ => None,
        })
        .collect();
    let in_text_font =
        |run: &&feuillet_page::GlyphRun| run.font.data.data() == text_font.data.data();
    assert!(runs.iter().filter(|run| !in_text_font(run)).count() >= 3);
    let fallback: usize = runs
        .iter()
        .filter(in_text_font)
        .map(|run| run.glyphs.len())
        .sum();
    assert_eq!(fallback, "so  holds".len() + r"\foo{x}".len());
}

#[test]
fn a_continuous_layout_cuts_each_section_into_pieces_that_tile_it() {
    let breaking = style(|s| s.break_before = Break::Page);
    let mut first: Vec<_> = (0..12)
        .map(|i| paragraph(&words(90, i), i as u32 * 1000))
        .collect();
    first.push(element(
        Display::Block,
        breaking,
        vec![text("broken", 20000)],
    ));
    let body = element(
        Display::Block,
        style(|s| s.background = Some([245, 245, 245, 255])),
        first,
    );
    let continuous = feuillet_page::LayoutOptions {
        continuous: true,
        ..options()
    };
    let paged = lay_out(
        book(vec![vec![body.clone()], vec![paragraph("two", 0)]]),
        &options(),
    );
    let source = paged.relaid(&continuous).expect("reflows");
    assert!(source.layout().unwrap().continuous);
    let pages = source.page_count();
    assert!(pages > 3);
    // The second section is one piece with both margins; the forced break
    // doesn't cut the first.
    let last = source.page_size(pages - 1);
    assert_eq!(source.text(pages - 1).lines[0].text, "two");
    assert!(last.height < 100., "{last:?}");
    let text = all_text(&*source);
    assert!(!text.contains("| broken"), "{text}");
    // Every piece of the first section is the page's width and as tall as
    // its share of the column; only the first has the top margin and only
    // the last the bottom one, and the body's background fills each whole.
    let mut column = 0.;
    for page in 0..pages - 1 {
        let size = source.page_size(page);
        assert_eq!(size.width, 300.);
        let layer = source.text(page);
        let top = layer.lines[0].bounds.y0;
        let bottom = layer.lines.last().unwrap().bounds.y1;
        if page == 0 {
            assert!(top >= 19.5, "{top}");
        } else {
            assert!(top < 2., "page {page} starts at {top}");
        }
        if page == pages - 2 {
            assert!(size.height - bottom >= 19.5, "{size:?} {bottom}");
        } else {
            // The space after the last line (a paragraph's bottom margin at
            // most) carries into the next piece.
            assert!(size.height - bottom < 17., "page {page} {size:?} {bottom}");
        }
        let drawing = source.drawing(page);
        let Op::Rect { rect, .. } = &drawing.ops[0] else {
            panic!("no background");
        };
        assert!(rect.y0 <= 0. && rect.y1 >= size.height);
        // A piece draws what overhangs a cut from the line above it.
        if page > 0 {
            assert!(drawing.ops.iter().any(|op| matches!(
                op, Op::Glyphs(run) if run.transform.translation().y + f64::from(run.glyphs[0].y) < 0.
            )));
        }
        column += size.height;
    }
    let paged_height = (0..paged.page_count() - 2)
        .map(|page| paged.page_size(page).height)
        .sum::<f64>();
    assert!(column < paged_height, "{column} vs {paged_height}");
    // Places round-trip through the pieces.
    for page in 0..pages {
        let there = source.resolve(source.locate(page, 30.));
        assert_eq!(there.page, page);
    }
}

/// Whether pages counted from a place's own show the same in two layouts.
fn same_parts(
    whole: &dyn Source,
    near: &dyn Source,
    place: Location,
    pages: std::ops::Range<usize>,
) {
    let (there, here) = (whole.resolve(place), near.resolve(place));
    for page in pages {
        let (a, b) = (whole.parts(there.page + page), near.parts(here.page + page));
        assert!(a.len() > 5 && a.len() == b.len(), "{} {}", a.len(), b.len());
        for (a, b) in a.iter().zip(&b) {
            assert_eq!(a.key, b.key);
            let off = (a.bounds.origin() - b.bounds.origin()).hypot()
                + (a.bounds.size() - b.bounds.size()).to_vec2().hypot();
            assert!(off < 1e-3, "{a:?} {b:?}");
        }
    }
}

/// Zooming lays the text out near one place at size after size.
#[test]
fn laying_out_near_a_place_at_many_sizes_matches_the_whole() {
    let item = |i: usize, at: u32| {
        let mut item = block(vec![
            paragraph(&words(12, i), at),
            paragraph(&words(30, i + 1), at + 500),
        ]);
        if let Node::Element(element) = &mut item {
            element.display = Display::ListItem(Marker::Text(format!("{i}. ").into()));
            element.source = at;
        }
        item
    };
    let list = |at: u32| -> Node {
        let mut list = block((0..20).map(|i| item(i, at + i as u32 * 1000)).collect());
        if let Node::Element(element) = &mut list {
            element.source = at;
        }
        list
    };
    let nodes = (0..5)
        .flat_map(|i| {
            [
                paragraph(&words(200, i), i as u32 * 30_000),
                list(i as u32 * 30_000 + 5_000),
            ]
        })
        .collect();
    let source = lay_out(book(vec![nodes]), &options());
    for offset in [0, 36_500, 60_300, 98_000] {
        let place = Location { section: 0, offset };
        for font_size in [9., 12.5, 16., 11.] {
            for continuous in [false, true] {
                let options = LayoutOptions {
                    font_size,
                    continuous,
                    start: (!continuous).then_some(place),
                    ..options()
                };
                let whole = source.relaid(&options).unwrap();
                let height = options.page.height;
                let near = source
                    .relaid_near(&options, place, 100., 2. * height)
                    .unwrap();
                if !continuous {
                    same_parts(&*whole, &*near, place, 0..2);
                    continue;
                }
                // The pieces differ, but not where words are from the place. A
                // line across two pieces is on both.
                let column = |source: &dyn Source| -> std::collections::HashMap<_, _> {
                    let mut y = 0.;
                    let mut words = std::collections::HashMap::new();
                    for page in 0..source.page_count() {
                        for part in source.parts(page) {
                            words.insert(part.key, part.bounds + Vec2::new(0., y));
                        }
                        y += source.page_size(page).height;
                    }
                    let at = source.resolve(place);
                    let above: f64 = (0..at.page).map(|page| source.page_size(page).height).sum();
                    let origin = above + at.point.unwrap().y;
                    words.retain(|_, rect| {
                        *rect = *rect - Vec2::new(0., origin);
                        rect.y0 > if offset == 0 { -1. } else { -99. } && rect.y1 < 2. * height - 1.
                    });
                    words
                };
                let (a, b) = (column(&*whole), column(&*near));
                assert!(
                    a.len() > 50 && a.len() == b.len(),
                    "{} {}",
                    a.len(),
                    b.len()
                );
                for (key, a) in &a {
                    assert!((a.origin() - b[key].origin()).hypot() < 1e-3);
                }
            }
        }
    }
}

#[test]
fn a_page_starts_where_asked_and_laying_out_near_it_matches() {
    let section = |at: u32| -> Vec<_> {
        (0..30)
            .map(|i| paragraph(&words(40, i), at + i as u32 * 1000))
            .collect()
    };
    let source = lay_out(book(vec![section(0), section(0), section(0)]), &options());
    // The line a third of the way down a page of the second section.
    let page = (0..source.page_count())
        .find(|&page| source.locate(page, 0.).section == 1)
        .unwrap()
        + 2;
    let start = source.locate(page, 130.);
    let options = feuillet_page::LayoutOptions {
        font_size: 10.,
        start: Some(start),
        ..options()
    };
    let whole = source.relaid(&options).unwrap();
    let near = source
        .relaid_near(&options, start, 0., 2. * options.page.height)
        .unwrap();
    let (there, here) = (whole.resolve(start), near.resolve(start));
    assert!(there.point.unwrap().y < 21., "{there:?}");
    same_parts(&*whole, &*near, start, 0..2);
    assert!(near.page_count() < 5 && whole.page_count() > 9);
    // A word keeps its key in another layout.
    let keys: Vec<_> = (0..source.page_count())
        .flat_map(|page| source.parts(page))
        .map(|part| part.key)
        .collect();
    assert!(
        near.parts(here.page)
            .iter()
            .all(|part| keys.contains(&part.key))
    );
}

#[test]
fn laying_out_near_a_place_fills_its_pages_whatever_comes_after() {
    // A page of margin above the second page's first paragraph, which the page
    // leaves out.
    let mut nodes: Vec<_> = (0..80)
        .map(|i| paragraph(&words(40, i), 1 + i as u32 * 1000))
        .collect();
    let options = LayoutOptions {
        start: Some(Location {
            section: 0,
            offset: 20_001,
        }),
        ..options()
    };
    let place = options.start.unwrap();
    let plain = lay_out(book(vec![nodes.clone()]), &options);
    let page = plain.resolve(place).page + 1;
    let next = plain.locate(page, 0.).offset as usize / 1000;
    let mut style = Style::default();
    style.margin[0] = Length::Px(options.page.height as f32 * 3.);
    let Node::Element(element) = &mut nodes[next] else {
        unreachable!()
    };
    element.style = Arc::new(style);
    // A footnote, which the source has before the place.
    let mut noted = nodes.clone();
    noted.push(paragraph(&words(40, 3), 500));
    for nodes in [nodes, noted] {
        let whole = lay_out(book(vec![nodes]), &options);
        let near = whole
            .relaid_near(&options, place, 0., 2. * options.page.height)
            .unwrap();
        same_parts(&*whole, &*near, place, 0..2);
    }
}

#[test]
fn laying_out_near_a_place_goes_as_far_as_asked() {
    let section = |count: usize| -> Vec<_> {
        (0..count)
            .map(|i| paragraph(&words(40, i), 1 + i as u32 * 1000))
            .collect()
    };
    let source = lay_out(book(vec![section(40), section(1), section(1)]), &options());
    // Without a page to start at the place, it is on the page it always is.
    let place = Location {
        section: 0,
        offset: 30_001,
    };
    let options = LayoutOptions {
        font_size: 11.,
        ..options()
    };
    let whole = source.relaid(&options).unwrap();
    let near = source.relaid_near(&options, place, 0., 10.).unwrap();
    let points = [&whole, &near].map(|source| source.resolve(place).point.unwrap());
    assert!((points[0] - points[1]).hypot() < 1e-3, "{points:?}");
    // Whole pages, as far as asked, though a margin is left out between two.
    let mut nodes = section(40);
    let page = whole.resolve(place).page;
    let next = whole.locate(page + 1, 0.).offset as usize / 1000;
    let mut style = Style::default();
    style.margin[0] = Length::Px(options.page.height as f32 * 3.);
    let Node::Element(element) = &mut nodes[next] else {
        unreachable!()
    };
    element.style = Arc::new(style);
    let spaced = lay_out(book(vec![nodes]), &options);
    let below = 2. * options.page.height - points[0].y;
    let near = spaced.relaid_near(&options, place, 0., below).unwrap();
    same_parts(&*spaced, &*near, place, 0..2);
    // A column reaches into the next sections, past their margins.
    let options = LayoutOptions {
        continuous: true,
        ..options
    };
    let place = Location {
        section: 1,
        offset: 1,
    };
    for below in 1..200 {
        let below = f64::from(below);
        let near = source.relaid_near(&options, place, 0., below).unwrap();
        let at = near.resolve(place);
        let height: f64 = (at.page..near.page_count())
            .map(|page| near.page_size(page).height)
            .sum();
        let ends = near.page_count() - at.page > 1;
        assert!(ends || height - at.point.unwrap().y >= below, "{below}");
    }
}

#[test]
fn laying_out_near_a_fixed_cover_shows_what_follows() {
    let mut book = book(vec![
        vec![image("cover.png", "", Display::Block, 0)],
        (0..9)
            .map(|i| paragraph(&words(40, i), 1 + i as u32 * 1000))
            .collect(),
    ]);
    book.sections[0].page = Some((600., 800.));
    book.resources
        .insert("cover.png".into(), png(600, 800).into());
    let source = lay_out(book, &options());
    // The cover is taller than the two pages asked for.
    let page = options().page;
    let near = source.relaid_near(&options(), Location::default(), 0., page.height * 1.5);
    assert!(near.unwrap().page_count() > 1);
    // The last of it with the chapter after it, in a column.
    let foot = Location {
        section: 0,
        offset: 65_000,
    };
    let continuous = LayoutOptions {
        continuous: true,
        ..options()
    };
    let near = source.relaid_near(&continuous, foot, 0., 30.);
    assert!(near.unwrap().page_count() > 1);
}
