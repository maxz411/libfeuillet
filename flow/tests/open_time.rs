//! How long a whole book takes to lay out, as Feuillet does when it opens
//! one. Run with `cargo test --release --test open_time -- --ignored
//! --nocapture`.

mod common;

use std::time::Instant;

use common::*;
use feuillet_page::LayoutOptions;

#[test]
#[ignore = "a measurement, not a check"]
fn a_thousand_page_book() {
    // 50 chapters of 120 paragraphs of about 110 words: some 660,000 words.
    let chapters: Vec<_> = (0..50)
        .map(|chapter| {
            let mut nodes = vec![heading(&format!("Chapter {chapter}"), 0)];
            nodes.extend(
                (0..120)
                    .map(|i| paragraph(&words(100 + i % 20, chapter * 131 + i), i as u32 * 900)),
            );
            nodes
        })
        .collect();
    let options = LayoutOptions::default();
    let book = book(chapters);
    let start = Instant::now();
    let source = lay_out(book, &options);
    let elapsed = start.elapsed();
    let pages = source.page_count();
    let start = Instant::now();
    for page in 0..pages {
        std::hint::black_box(source.page_size(page));
    }
    let sizes = start.elapsed();
    let start = Instant::now();
    let drawing = source.drawing(pages / 2);
    let text = source.text(pages / 2);
    let one_page = start.elapsed();
    let start = Instant::now();
    let bigger = source
        .relaid(&LayoutOptions {
            font_size: 16.,
            ..options
        })
        .unwrap();
    let relaid = start.elapsed();
    eprintln!(
        "{pages} pages in {elapsed:?} ({:.0} pages/s); page sizes {sizes:?}; one page's drawing and text {one_page:?} ({} ops, {} lines); relaid at 16pt: {} pages in {relaid:?}",
        pages as f64 / elapsed.as_secs_f64(),
        drawing.ops.len(),
        text.lines.len(),
        bigger.page_count(),
    );
    assert!(pages > 900);
}
