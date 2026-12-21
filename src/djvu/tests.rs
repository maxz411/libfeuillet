//! Through the `Source` and `Raster` traits, over synthetic files built with
//! the decoder's fixture builders.

use feuillet_djvu::Rotation;
use feuillet_djvu::fixtures::*;

use super::*;

const SQUARE: usize = 6;

/// A glyph: a solid square whose top left is at `(x, y)` in unrotated
/// top-left pixels.
fn square(x: i32, y: i32, page_h: i32) -> SyntheticBlit {
    SyntheticBlit::DirectImgOnly {
        w: SQUARE,
        h: SQUARE,
        px: vec![1; SQUARE * SQUARE],
        x,
        y_bot: page_h - y - SQUARE as i32,
    }
}

/// A text zone, its box in unrotated top-left pixels.
struct Zone {
    kind: u8,
    rect: (i32, i32, i32, i32),
    text: &'static str,
    children: Vec<Zone>,
}

const PAGE: u8 = 1;
const LINE: u8 = 5;
const WORD: u8 = 6;
const CHAR: u8 = 7;

fn zone(kind: u8, rect: (i32, i32, i32, i32), children: Vec<Zone>) -> Zone {
    Zone {
        kind,
        rect,
        text: "",
        children,
    }
}

fn leaf(kind: u8, rect: (i32, i32, i32, i32), text: &'static str) -> Zone {
    Zone {
        kind,
        rect,
        text,
        children: Vec::new(),
    }
}

impl Zone {
    /// The zone's text: a leaf's own, children's joined with a space in a
    /// line and a newline above it, characters joined with nothing.
    fn full_text(&self) -> String {
        if self.children.is_empty() {
            return self.text.to_owned();
        }
        let separator = match self.kind {
            WORD => "",
            LINE => " ",
            _ => "\n",
        };
        self.children
            .iter()
            .map(Zone::full_text)
            .collect::<Vec<_>>()
            .join(separator)
    }

    /// `(xmin, ymin, xmax, ymax)` from the bottom left.
    fn raw(&self, page_h: i32) -> (i32, i32, i32, i32) {
        let (x, y, w, h) = self.rect;
        (x, page_h - y - h, x + w, page_h - y)
    }

    fn encode(
        &self,
        page_h: i32,
        parent: Option<(i32, i32, i32, i32)>,
        prev: Option<(i32, i32, i32, i32)>,
        text_offset: i32,
        out: &mut Vec<u8>,
    ) {
        let (xmin, ymin, xmax, ymax) = self.raw(page_h);
        let (dx, dy) = match (parent, prev) {
            (_, Some(prev)) if matches!(self.kind, PAGE | 4 | LINE) => {
                (xmin - prev.0, prev.1 - ymax)
            }
            (_, Some(prev)) => (xmin - prev.2, ymin - prev.1),
            (Some(parent), None) => (xmin - parent.0, parent.3 - ymax),
            (None, None) => (xmin, ymin),
        };
        let separator = match self.kind {
            WORD => 0,
            LINE => 1,
            _ => 1,
        };
        let u16 = |v: i32| ((v + 0x8000) as u16).to_be_bytes();
        let u24 = |v: usize| [(v >> 16) as u8, (v >> 8) as u8, v as u8];
        out.push(self.kind);
        out.extend(u16(dx));
        out.extend(u16(dy));
        out.extend(u16(xmax - xmin));
        out.extend(u16(ymax - ymin));
        out.extend(u16(text_offset));
        out.extend(u24(self.full_text().len()));
        out.extend(u24(self.children.len()));
        let me = Some(self.raw(page_h));
        let mut prev = None;
        for (i, child) in self.children.iter().enumerate() {
            let offset = if i == 0 { 0 } else { separator };
            child.encode(page_h, me, prev, offset, out);
            prev = Some(child.raw(page_h));
        }
    }
}

fn txta(root: &Zone, page_h: i32) -> Vec<u8> {
    let text = root.full_text();
    let mut raw = Vec::new();
    let len = text.len();
    raw.extend([(len >> 16) as u8, (len >> 8) as u8, len as u8]);
    raw.extend(text.as_bytes());
    raw.push(1);
    root.encode(page_h, None, None, 0, &mut raw);
    chunk(b"TXTa", &raw)
}

fn open_bytes(file: Vec<u8>) -> Djvu {
    Djvu::open(Arc::from(file)).unwrap()
}

fn open_error(file: Vec<u8>) -> OpenError {
    match Djvu::open(Arc::from(file)) {
        Ok(_) => panic!("opened"),
        Err(error) => error,
    }
}

fn raster(source: &Djvu, page: usize) -> Arc<dyn Raster> {
    let list = source.drawing(page);
    assert_eq!(list.ops.len(), 1);
    match &list.ops[0] {
        Op::Image(image) => image.raster.clone(),
        _ => panic!("not an image"),
    }
}

fn render(raster: &dyn Raster, region: PixelRect, reduction: u32) -> (u32, u32, Vec<u8>) {
    let mut out = vec![7; 3];
    let (w, h) = raster.render(region, reduction, &mut out).unwrap();
    assert_eq!(out.len(), (w * h * 4) as usize);
    (w, h, out)
}

/// A 203 by 149 compound page: a background, a mask of squares in three
/// colours, turned by `rotation`.
fn compound_page(rotation: Rotation) -> Vec<u8> {
    let (w, h) = (203, 149);
    let mut blits = Vec::new();
    let mut indices = Vec::new();
    for row in 0..8 {
        for col in 0..12 {
            blits.push(square(4 + col * 16, 4 + row * 18, h));
            indices.push(((row + col) % 3) as u16);
        }
    }
    let mut chunks = vec![
        info_chunk(w as u16, h as u16, 300, 22, rotation),
        build_sjbz(w as usize, h as usize, 0, &blits),
        build_fgbz(&[[200, 0, 0], [0, 120, 0], [0, 0, 220]], Some(&indices)),
    ];
    chunks.extend(build_dc_iw44_chunks(
        b"BG44",
        68,
        50,
        false,
        Some(false),
        Some(true),
        None,
        None,
    ));
    att_djvu(&form(b"DJVU", &chunks))
}

#[test]
fn regions_match_the_decoders_full_page_at_every_reduction() {
    for rotation in [
        Rotation::Rot0,
        Rotation::Rot90Cw,
        Rotation::Rot180,
        Rotation::Rot90Ccw,
    ] {
        let file = compound_page(rotation);
        let reference = feuillet_djvu::Document::open(&file).unwrap();
        let source = open_bytes(file.clone());
        let raster = raster(&source, 0);
        let (w, h) = raster.size();
        assert_eq!((w, h), reference.page_info(0).unwrap().display_size());
        assert_eq!(raster.max_reduction(), 8);
        for reduction in [1, 2, 4, 8] {
            let full = reference.page(0).unwrap().render(reduction).unwrap();
            let whole = render(
                &*raster,
                PixelRect {
                    x: 0,
                    y: 0,
                    width: w,
                    height: h,
                },
                reduction,
            );
            assert_eq!((whole.0, whole.1), (full.width, full.height));
            assert_eq!(whole.2, full.data, "{rotation:?} at 1/{reduction}");
            // Tiles of 64 pixels, the last ones ragged.
            for ty in (0..h).step_by(64) {
                for tx in (0..w).step_by(64) {
                    let region = PixelRect {
                        x: tx,
                        y: ty,
                        width: 64.min(w - tx),
                        height: 64.min(h - ty),
                    };
                    let (tw, th, tile) = render(&*raster, region, reduction);
                    assert_eq!(tw, region.width.div_ceil(reduction));
                    assert_eq!(th, region.height.div_ceil(reduction));
                    for j in 0..th {
                        let at =
                            (((ty / reduction + j) * full.width + tx / reduction) * 4) as usize;
                        let row = &tile[(j * tw * 4) as usize..((j + 1) * tw * 4) as usize];
                        assert_eq!(row, &full.data[at..at + row.len()]);
                    }
                }
            }
        }
        // Colours came through: a red square, the background between.
        let (_, _, pixels) = render(
            &*raster,
            PixelRect {
                x: 0,
                y: 0,
                width: w,
                height: h,
            },
            1,
        );
        assert!(pixels.chunks(4).any(|p| p == [200, 0, 0, 255]));
        assert!(pixels.chunks(4).all(|p| p[3] == 255));
    }
}

#[test]
fn render_refuses_bad_requests() {
    let source = open_bytes(compound_page(Rotation::Rot0));
    let raster = raster(&source, 0);
    let mut out = Vec::new();
    let region = |x, y, width, height| PixelRect {
        x,
        y,
        width,
        height,
    };
    assert!(raster.render(region(0, 0, 10, 10), 3, &mut out).is_none());
    assert!(raster.render(region(0, 0, 10, 10), 16, &mut out).is_none());
    assert!(raster.render(region(1, 0, 10, 10), 2, &mut out).is_none());
    assert!(raster.render(region(200, 0, 10, 10), 1, &mut out).is_none());
    assert!(raster.render(region(0, 0, 0, 10), 1, &mut out).is_none());
    assert!(raster.render(region(0, 0, 203, 149), 8, &mut out).is_some());
}

#[test]
fn pages_are_sized_in_points_and_drawn_as_one_image() {
    let page = |w: u16, h: u16, dpi, rotation| {
        form(
            b"DJVU",
            &[
                info_chunk(w, h, dpi, 22, rotation),
                build_sjbz(w as usize, h as usize, 0, &[]),
            ],
        )
    };
    let file = build_bundled_djvm(
        &[
            ("a.djvu", true, page(600, 300, 300, Rotation::Rot0)),
            ("b.djvu", true, page(600, 300, 600, Rotation::Rot90Cw)),
        ],
        None,
    );
    let source = open_bytes(file);
    assert_eq!(source.format(), Format::Djvu);
    assert_eq!(source.page_count(), 2);
    assert_eq!(source.page_size(0), Size::new(144., 72.));
    assert_eq!(source.page_size(1), Size::new(36., 72.));
    let list = source.drawing(1);
    let Op::Image(image) = &list.ops[0] else {
        panic!()
    };
    assert_eq!(image.raster.size(), (300, 600));
    let corner = image.transform * feuillet_page::kurbo::Point::new(300., 600.);
    assert!((corner.x - 36.).abs() < 1e-9 && (corner.y - 72.).abs() < 1e-9);
    assert_ne!(raster(&source, 0).key(), raster(&source, 1).key());
    assert_eq!(raster(&source, 1).key(), raster(&source, 1).key());
    let other = open_bytes(compound_page(Rotation::Rot0));
    assert_ne!(raster(&source, 0).key(), raster(&other, 0).key());
    // A mask-only page has no image under its text.
    assert_eq!(source.text(0).image_fraction, 0.);
    assert_eq!(other.text(0).image_fraction, 1.);
    // Fixed-page locations.
    let location = source.locate(0, 36.);
    assert_eq!(location, Location::on_page(0, 36., 72.));
    assert_eq!(source.resolve(location).page, 0);
}

/// A 300 dpi page 160 by 100 with "ab cd" on one line (character zones)
/// and "ef" on another (word zone only), each letter a square in the mask.
fn text_page(rotation: Rotation) -> Vec<u8> {
    let (w, h) = (160, 100);
    let s = SQUARE as i32;
    let letters = [(10, 20), (20, 20), (40, 20), (50, 20)];
    let mut blits: Vec<_> = letters.iter().map(|&(x, y)| square(x, y, h)).collect();
    blits.push(square(10, 60, h));
    blits.push(square(20, 60, h));
    let char = |i: usize, text| leaf(CHAR, (letters[i].0, letters[i].1, s, s), text);
    let root = zone(
        PAGE,
        (0, 0, w, h),
        vec![
            zone(
                LINE,
                (10, 20, 46, s),
                vec![
                    zone(WORD, (10, 20, 16, s), vec![char(0, "a"), char(1, "b")]),
                    zone(WORD, (40, 20, 16, s), vec![char(2, "c"), char(3, "d")]),
                ],
            ),
            zone(
                LINE,
                (10, 60, 16, s),
                vec![leaf(WORD, (10, 60, 16, s), "ef")],
            ),
        ],
    );
    att_djvu(&form(
        b"DJVU",
        &[
            info_chunk(w as u16, h as u16, 300, 22, rotation),
            build_sjbz(w as usize, h as usize, 0, &blits),
            txta(&root, h),
        ],
    ))
}

#[test]
fn text_boxes_lie_over_their_glyphs() {
    for rotation in [
        Rotation::Rot0,
        Rotation::Rot90Cw,
        Rotation::Rot180,
        Rotation::Rot90Ccw,
    ] {
        let source = open_bytes(text_page(rotation));
        let text = source.text(0);
        let lines: Vec<_> = text.lines.iter().map(|line| line.text.as_str()).collect();
        assert_eq!(lines, ["ab cd", "ef"], "{rotation:?}");
        let first = &text.lines[0];
        let pieces: Vec<_> = first
            .glyphs
            .iter()
            .map(|g| &first.text[g.bytes.clone()])
            .collect();
        assert_eq!(pieces, ["a", "b", "c", "d"]);
        assert_eq!(text.lines[1].glyphs.len(), 1);

        let raster = raster(&source, 0);
        let (w, h) = raster.size();
        let (_, _, pixels) = render(
            &*raster,
            PixelRect {
                x: 0,
                y: 0,
                width: w,
                height: h,
            },
            1,
        );
        let scale = 300. / 72.;
        let ink = |x: f64, y: f64| {
            let at = ((y as u32 * w + x as u32) * 4) as usize;
            pixels[at] < 128
        };
        for line in &text.lines {
            for glyph in &line.glyphs {
                let b = glyph.bounds;
                // Ink inside each glyph's box, near its first corner.
                let (x, y) = (b.x0 * scale + 1.5, b.y0 * scale + 1.5);
                assert!(ink(x, y), "{rotation:?} {b:?}");
                if line.glyphs.len() > 1 {
                    let side = SQUARE as f64;
                    assert!((b.width() * scale - side).abs() < 1e-6);
                    assert!((b.height() * scale - side).abs() < 1e-6);
                }
            }
            assert!(
                line.glyphs
                    .iter()
                    .all(|g| line.bounds.contains_rect(g.bounds))
            );
        }
    }
}

#[test]
fn links_and_outline() {
    let page = |links: &[u8]| {
        form(
            b"DJVU",
            &[
                info_chunk(300, 300, 300, 22, Rotation::Rot0),
                build_sjbz(300, 300, 0, &[]),
                chunk(b"ANTa", links),
            ],
        )
    };
    let navm = build_navm(&[
        (1, "Part one", "#1"),
        (0, " Chapter ", "#p2.djvu"),
        (1, "", ""),
        (0, "Orphan", "#9"),
        (0, "Last", "#3"),
    ]);
    let file = build_bundled_djvm(
        &[
            (
                "p1.djvu",
                true,
                page(
                    br##"(maparea "#+1" "" (rect 10 10 50 20)) (maparea "https://example.com/" "" (oval 0 0 400 30)) (maparea "" "note" (text 0 0 10 10)) (maparea "#missing" "" (rect 0 0 5 5))"##,
                ),
            ),
            ("p2.djvu", true, page(b"(maparea \"#3\" \"\" (poly 10 10 40 20 20 60))")),
            ("p3.djvu", true, page(b"")),
        ],
        Some(navm),
    );
    let source = open_bytes(file);

    let links = source.links(0);
    assert_eq!(links.len(), 2);
    // DjVu rect 10 10 50 20 from the bottom left of a 300 pixel page.
    let s = 72. / 300.;
    assert_eq!(
        links[0].rect,
        Rect::new(10. * s, 270. * s, 60. * s, 290. * s)
    );
    assert_eq!(
        links[0].action,
        Action::GoTo(Destination {
            page: 1,
            point: None
        })
    );
    // Clipped to the page.
    assert_eq!(links[1].rect, Rect::new(0., 270. * s, 72., 72.));
    assert_eq!(links[1].action, Action::Open("https://example.com/".into()));
    let links = source.links(1);
    assert_eq!(
        links[0].rect,
        Rect::new(10. * s, 240. * s, 40. * s, 290. * s)
    );
    assert_eq!(
        links[0].action,
        Action::GoTo(Destination {
            page: 2,
            point: None
        })
    );
    assert!(source.links(2).is_empty());

    let to = |page| Some(Destination { page, point: None });
    let outline = source.outline();
    assert_eq!(
        outline,
        [
            OutlineEntry {
                title: "Part one".into(),
                destination: to(0),
                children: vec![OutlineEntry {
                    title: "Chapter".into(),
                    destination: to(1),
                    children: vec![],
                }],
            },
            // The untitled entry gives way to its child, whose target is missing.
            OutlineEntry {
                title: "Orphan".into(),
                destination: None,
                children: vec![],
            },
            OutlineEntry {
                title: "Last".into(),
                destination: to(2),
                children: vec![],
            },
        ]
    );
}

#[test]
fn unsupported_documents_fail_to_open_with_a_reason() {
    // An indirect document: a directory without the bundled flag.
    let indirect = att_djvu(&form(b"DJVM", &[chunk(b"DIRM", &[0x01, 0, 1, 0, 0, 0, 0])]));
    let OpenError::Damaged(reason) = open_error(indirect) else {
        panic!()
    };
    assert!(reason.contains("indirect"), "{reason}");
    // A page with a JPEG background.
    let jpeg = att_djvu(&form(
        b"DJVU",
        &[
            info_chunk(10, 10, 300, 22, Rotation::Rot0),
            chunk(b"BGjp", b"\xff\xd8"),
        ],
    ));
    let OpenError::Damaged(reason) = open_error(jpeg) else {
        panic!()
    };
    assert!(reason.contains("BGjp"), "{reason}");
    // A fax-coded mask.
    let mmr = att_djvu(&form(
        b"DJVU",
        &[
            info_chunk(10, 10, 300, 22, Rotation::Rot0),
            chunk(b"Smmr", b"MMR\0"),
        ],
    ));
    assert!(matches!(open_error(mmr), OpenError::Damaged(_)));
    // No pages, garbage, truncation.
    assert!(matches!(
        open_error(build_bundled_djvm(&[], None)),
        OpenError::Damaged(_)
    ));
    assert!(matches!(
        open_error(b"AT&TFORM".to_vec()),
        OpenError::Damaged(_)
    ));
    let file = compound_page(Rotation::Rot0);
    for cut in [12, 30, file.len() / 2] {
        let _ = Djvu::open(Arc::from(&file[..cut]));
    }
}

#[test]
fn a_page_that_fails_to_decode_draws_nothing() {
    // Its mask chunk is garbage: opening succeeds, rendering gives up.
    let file = att_djvu(&form(
        b"DJVU",
        &[
            info_chunk(40, 40, 300, 22, Rotation::Rot0),
            chunk(b"Sjbz", &[0xff; 40]),
        ],
    ));
    let source = open_bytes(file);
    let raster = raster(&source, 0);
    let mut out = Vec::new();
    let region = PixelRect {
        x: 0,
        y: 0,
        width: 40,
        height: 40,
    };
    // Whatever the decoder makes of it, never a panic, and the same answer twice.
    let first = raster.render(region, 1, &mut out);
    assert_eq!(raster.render(region, 1, &mut out), first);
    assert!(source.text(0).lines.is_empty());
}

#[test]
fn the_layer_cache_keeps_the_page_being_drawn() {
    let page = |n: u16| {
        form(
            b"DJVU",
            &[
                info_chunk(64 + n, 64, 300, 22, Rotation::Rot0),
                build_sjbz(64 + n as usize, 64, 0, &[square(4, 4, 64)]),
            ],
        )
    };
    let file = build_bundled_djvm(
        &[
            ("a", true, page(0)),
            ("b", true, page(1)),
            ("c", true, page(2)),
        ],
        None,
    );
    let source = open_bytes(file);
    let inner = &source.inner;
    for page in [0, 1, 2, 1] {
        assert!(inner.layers(page).is_some());
    }
    let order = |inner: &Inner| -> Vec<usize> {
        inner
            .cache
            .lock()
            .unwrap()
            .entries
            .iter()
            .map(|(p, _)| *p)
            .collect()
    };
    assert_eq!(order(inner), [0, 2, 1]);
    inner.evict_to(0);
    assert_eq!(order(inner), [1]);
}

/// Opens the files listed in `DJVU_SAMPLES` (separated by newlines) and
/// prints what opening, thumbnails, tiles and text cost. Run with
/// `cargo test --release --features djvu real_files -- --ignored --nocapture`.
#[test]
#[ignore]
fn real_files() {
    use std::time::Instant;
    let Ok(list) = std::env::var("DJVU_SAMPLES") else {
        return;
    };
    for (n, path) in list.lines().filter(|l| !l.is_empty()).enumerate() {
        let bytes: Arc<[u8]> = std::fs::read(path).unwrap().into();
        let start = Instant::now();
        let source = match Djvu::open(bytes.clone()) {
            Ok(source) => source,
            Err(error) => {
                println!("file {n}: {error}");
                continue;
            }
        };
        let opened = start.elapsed();
        let pages = source.page_count();
        println!(
            "file {n}: {} MB, {pages} pages, opened in {opened:?}, {} outline entries",
            bytes.len() >> 20,
            source.outline().len()
        );
        let (mut text_lines, mut glyphs, mut inked, mut links) = (0, 0, 0, 0);
        for page in [0, pages / 3, pages / 2, pages * 2 / 3, pages - 1] {
            let raster = raster(&source, page);
            let (w, h) = raster.size();
            let whole = PixelRect {
                x: 0,
                y: 0,
                width: w,
                height: h,
            };
            let mut out = Vec::new();
            let start = Instant::now();
            raster.render(whole, 8, &mut out);
            let thumb_cold = start.elapsed();
            let start = Instant::now();
            raster.render(whole, 8, &mut out);
            let thumb_warm = start.elapsed();
            let tile = PixelRect {
                x: w / 4 / 8 * 8,
                y: h / 4 / 8 * 8,
                width: 512.min(w / 2),
                height: 512.min(h / 2),
            };
            let start = Instant::now();
            raster.render(tile, 1, &mut out);
            let tile_time = start.elapsed();
            let start = Instant::now();
            raster.render(whole, 1, &mut out);
            let full_time = start.elapsed();
            let memory = source
                .inner
                .layers(page)
                .map_or(0, |l| l.approx_memory_bytes());
            let start = Instant::now();
            let text = source.text(page);
            let text_time = start.elapsed();
            let scale = 1. / points_per_pixel(source.inner.pages[page].info);
            for line in &text.lines {
                text_lines += 1;
                for glyph in &line.glyphs {
                    glyphs += 1;
                    let b = glyph.bounds.scale_from_origin(scale);
                    let has_ink = (b.y0 as u32..(b.y1 as u32).min(h)).any(|y| {
                        (b.x0 as u32..(b.x1 as u32).min(w))
                            .any(|x| out[((y * w + x) * 4) as usize] < 128)
                    });
                    inked += has_ink as usize;
                }
            }
            links += source.links(page).len();
            println!(
                "  page {page}: {w}x{h} px, layers {} KB, thumbnail 1/8 {thumb_cold:?} cold {thumb_warm:?} warm, \
                 512 tile {tile_time:?}, full page 1/1 {full_time:?}, text {text_time:?}",
                memory >> 10
            );
        }
        println!("  {text_lines} lines, {glyphs} glyphs, {inked} over ink, {links} links");
    }
}
