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
    /// Children joined with nothing, as in a script written without spaces.
    tight: bool,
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
        tight: false,
    }
}

/// A line whose words are joined with nothing in the text.
fn tight_line(rect: (i32, i32, i32, i32), children: Vec<Zone>) -> Zone {
    Zone {
        tight: true,
        ..zone(LINE, rect, children)
    }
}

fn leaf(kind: u8, rect: (i32, i32, i32, i32), text: &'static str) -> Zone {
    Zone {
        kind,
        rect,
        text,
        children: Vec::new(),
        tight: false,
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
            _ if self.tight => "",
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
            _ if self.tight => 0,
            WORD => 0,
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

fn refusal(file: Vec<u8>) -> OpenError {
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

/// Which layers a synthetic page has; each takes another path through the compositor.
#[derive(Clone, Copy, Debug)]
enum Layers {
    /// A mask in black on white.
    Bilevel,
    /// A background, and a mask coloured blit by blit.
    Palette,
    /// A background, and a mask through a foreground image.
    Compound,
    /// A background only.
    Photo,
}

const ROTATIONS: [Rotation; 4] = [
    Rotation::Rot0,
    Rotation::Rot90Cw,
    Rotation::Rot180,
    Rotation::Rot90Ccw,
];

/// Page sizes that aren't multiples of any reduction.
const SIZES: [(i32, i32); 2] = [(203, 149), (197, 131)];

/// A `w` by `h` page with `layers`, its squares off any reduction's grid, turned by
/// `rotation`.
fn synthetic_page(layers: Layers, w: i32, h: i32, rotation: Rotation) -> Vec<u8> {
    let mut blits = Vec::new();
    let mut indices = Vec::new();
    for row in 0..(h - 12) / 19 {
        for col in 0..(w - 12) / 17 {
            blits.push(square(3 + col * 17, 5 + row * 19, h));
            indices.push(((row + col) % 3) as u16);
        }
    }
    let mut chunks = vec![info_chunk(w as u16, h as u16, 300, 22, rotation)];
    if !matches!(layers, Layers::Photo) {
        chunks.push(build_sjbz(w as usize, h as usize, 0, &blits));
    }
    if matches!(layers, Layers::Palette) {
        chunks.push(build_fgbz(
            &[[200, 0, 0], [0, 120, 0], [0, 0, 220]],
            Some(&indices),
        ));
    }
    if !matches!(layers, Layers::Bilevel) {
        let (bw, bh) = ((w as u32).div_ceil(3) as u16, (h as u32).div_ceil(3) as u16);
        chunks.extend(build_dc_iw44_chunks(
            b"BG44",
            bw,
            bh,
            false,
            Some(false),
            Some(true),
            None,
            None,
        ));
    }
    if matches!(layers, Layers::Compound) {
        let (fw, fh) = (
            (w as u32).div_ceil(12) as u16,
            (h as u32).div_ceil(12) as u16,
        );
        chunks.extend(build_dc_iw44_chunks(
            b"FG44",
            fw,
            fh,
            false,
            Some(true),
            None,
            Some(false),
            None,
        ));
    }
    att_djvu(&form(b"DJVU", &chunks))
}

fn compound_page(rotation: Rotation) -> Vec<u8> {
    synthetic_page(Layers::Palette, 203, 149, rotation)
}

const ALL_LAYERS: [Layers; 4] = [
    Layers::Bilevel,
    Layers::Palette,
    Layers::Compound,
    Layers::Photo,
];

fn whole(raster: &dyn Raster) -> PixelRect {
    let (width, height) = raster.size();
    PixelRect {
        x: 0,
        y: 0,
        width,
        height,
    }
}

#[test]
fn regions_match_the_decoders_full_page_at_every_reduction() {
    for (layers, (pw, ph), rotation) in ALL_LAYERS
        .into_iter()
        .flat_map(|l| SIZES.into_iter().map(move |s| (l, s)))
        .flat_map(|(l, s)| ROTATIONS.into_iter().map(move |r| (l, s, r)))
    {
        let file = synthetic_page(layers, pw, ph, rotation);
        let reference = feuillet_djvu::Document::open(file.as_slice()).unwrap();
        let source = open_bytes(file.clone());
        let raster = raster(&source, 0);
        let (w, h) = raster.size();
        assert_eq!((w, h), reference.page_info(0).unwrap().display_size());
        assert_eq!(raster.max_reduction(), 8);
        for reduction in [1, 2, 4, 8] {
            let full = reference.page(0).unwrap().render(reduction).unwrap();
            let whole = render(&*raster, whole(&*raster), reduction);
            assert_eq!((whole.0, whole.1), (full.width, full.height));
            assert_eq!(
                whole.2, full.data,
                "{layers:?} {rotation:?} at 1/{reduction}"
            );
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
                        assert_eq!(
                            row,
                            &full.data[at..at + row.len()],
                            "{layers:?} {rotation:?} at 1/{reduction}"
                        );
                    }
                }
            }
        }
        let (_, _, pixels) = render(&*raster, whole(&*raster), 1);
        assert!(pixels.chunks(4).all(|p| p[3] == 255));
        if matches!(layers, Layers::Palette) {
            assert!(pixels.chunks(4).any(|p| p == [200, 0, 0, 255]));
        }
    }
}

/// The `Raster` contract: output pixel `(i, j)` at a reduction is the average of the
/// full-resolution pixels from `(i * r, j * r)`, `r` each way, as far as the page goes, in
/// display space whatever the rotation.
#[test]
fn reductions_average_the_full_resolution_page() {
    for (layers, (pw, ph), rotation, gamma) in ALL_LAYERS
        .into_iter()
        .flat_map(|l| SIZES.into_iter().map(move |s| (l, s)))
        .flat_map(|(l, s)| ROTATIONS.into_iter().map(move |r| (l, s, r)))
        // A page whose gamma isn't the display's has its colours corrected.
        .flat_map(|(l, s, r)| [22, 10].into_iter().map(move |g| (l, s, r, g)))
    {
        let source = open_bytes(with_gamma(synthetic_page(layers, pw, ph, rotation), gamma));
        let raster = raster(&source, 0);
        let (w, h, full) = render(&*raster, whole(&*raster), 1);
        for r in [2, 4, 8] {
            let (rw, rh, reduced) = render(&*raster, whole(&*raster), r);
            let mut worst = 0;
            for j in 0..rh {
                for i in 0..rw {
                    for c in 0..3 {
                        let mut sum = 0;
                        let mut n = 0;
                        for y in j * r..((j + 1) * r).min(h) {
                            for x in i * r..((i + 1) * r).min(w) {
                                sum += u32::from(full[((y * w + x) * 4 + c) as usize]);
                                n += 1;
                            }
                        }
                        let expected = (sum + n / 2) / n;
                        let got = u32::from(reduced[((j * rw + i) * 4 + c) as usize]);
                        worst = worst.max(expected.abs_diff(got));
                    }
                }
            }
            assert!(
                worst <= 1,
                "{layers:?} {pw}x{ph} {rotation:?} gamma {gamma} at 1/{r}: off by {worst}"
            );
        }
    }
}

/// `file` with its page's gamma, in tenths, set to `gamma`.
fn with_gamma(mut file: Vec<u8>, gamma: u8) -> Vec<u8> {
    let info = file.windows(4).position(|w| w == b"INFO").unwrap();
    file[info + 8 + 8] = gamma;
    file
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
fn documents_that_cannot_be_read_fail_to_open_with_a_reason() {
    // An indirect document: a directory without the bundled flag.
    let indirect = att_djvu(&form(b"DJVM", &[chunk(b"DIRM", &[0x01, 0, 1, 0, 0, 0, 0])]));
    let OpenError::Unsupported(reason) = refusal(indirect) else {
        panic!()
    };
    assert!(reason.contains("indirect"), "{reason}");
    // No pages, garbage, truncation.
    assert!(matches!(
        refusal(build_bundled_djvm(&[], None)),
        OpenError::Damaged(_)
    ));
    assert!(matches!(
        refusal(b"AT&TFORM".to_vec()),
        OpenError::Damaged(_)
    ));
    let file = compound_page(Rotation::Rot0);
    for cut in [12, 30, file.len() / 2] {
        let _ = Djvu::open(Arc::from(&file[..cut]));
    }
}

/// A layer in a codec the decoder lacks is left out of its page; the rest of the page and
/// the rest of the book draw.
#[test]
fn layers_in_missing_codecs_are_left_out() {
    let (w, h) = (40, 30);
    let info = || info_chunk(w as u16, h as u16, 300, 22, Rotation::Rot0);
    let mask = || build_sjbz(w, h, 0, &[square(4, 4, h as i32)]);
    let background = || build_dc_iw44_chunks(b"BG44", 14, 10, true, Some(true), None, None, None);
    let page = |chunks: Vec<Vec<u8>>| form(b"DJVU", &chunks);
    let mut mmr_on_background = vec![info(), chunk(b"Smmr", b"MMR\0")];
    mmr_on_background.extend(background());
    let file = build_bundled_djvm(
        &[
            (
                "jpeg",
                true,
                page(vec![info(), chunk(b"BGjp", b"\xff\xd8")]),
            ),
            (
                "mask",
                true,
                page(vec![info(), mask(), chunk(b"BGjp", b"\xff\xd8")]),
            ),
            ("mmr", true, page(mmr_on_background)),
            (
                "colour",
                true,
                page(vec![info(), mask(), chunk(b"FGjp", b"\xff\xd8")]),
            ),
        ],
        None,
    );
    let source = open_bytes(file);
    assert_eq!(source.page_count(), 4);
    let pixels = |page| render(&*raster(&source, page), whole(&*raster(&source, page)), 1).2;
    let at = |pixels: &[u8], x: usize, y: usize| pixels[(y * w + x) * 4];
    // Only a JPEG background: white.
    assert!(pixels(0).iter().all(|&v| v == 255));
    assert_eq!(source.text(0).image_fraction, 1.);
    // A mask over a JPEG background: the mask on white.
    let p = pixels(1);
    assert_eq!((at(&p, 5, 5), at(&p, 20, 20)), (0, 255));
    // A fax mask over a wavelet background: the background alone.
    let p = pixels(2);
    assert!(p.chunks(4).all(|c| c[0] == p[0] && c[0] < 128));
    // A mask with JPEG colours: the mask in black.
    let p = pixels(3);
    assert_eq!((at(&p, 5, 5), at(&p, 20, 20)), (0, 255));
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
            // Warm timings are the best of five, as the machine may be busy.
            let best = |region, reduction, out: &mut Vec<u8>| {
                (0..5)
                    .map(|_| {
                        let start = Instant::now();
                        raster.render(region, reduction, out);
                        start.elapsed()
                    })
                    .min()
                    .unwrap()
            };
            let thumb_warm = best(whole, 8, &mut out);
            let tile = PixelRect {
                x: w / 4 / 8 * 8,
                y: h / 4 / 8 * 8,
                width: 512.min(w / 2),
                height: 512.min(h / 2),
            };
            let tile_time = best(tile, 1, &mut out);
            let full_time = best(whole, 1, &mut out);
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

/// A page whose text chunk holds `text` and no zones.
fn zoneless_text_page(text: &[u8]) -> Vec<u8> {
    let len = text.len() as u32;
    let mut raw = vec![(len >> 16) as u8, (len >> 8) as u8, len as u8];
    raw.extend_from_slice(text);
    att_djvu(&form(
        b"DJVU",
        &[
            info_chunk(300, 150, 300, 22, Rotation::Rot0),
            chunk(b"TXTa", &raw),
        ],
    ))
}

#[test]
fn text_without_zones_is_kept_for_search_and_copy() {
    let source = open_bytes(zoneless_text_page(b"First line\nsecond\x1f\x1fline\n\n"));
    let text = source.text(0);
    let page = Rect::from_origin_size((0., 0.), source.page_size(0));
    let lines: Vec<_> = text.lines.iter().map(|line| line.text.as_str()).collect();
    assert_eq!(lines, ["First line", "second", "line"]);
    for line in &text.lines {
        assert_eq!(line.bounds, page);
        assert_eq!(line.glyphs.len(), 1);
        assert_eq!(line.glyphs[0].bytes, 0..line.text.len());
    }
}

#[test]
fn a_pages_text_stops_at_its_limit() {
    let line = [b'x'; 1023];
    let mut text = Vec::new();
    while text.len() < MAX_PAGE_TEXT + (1 << 20) {
        text.extend_from_slice(&line);
        text.push(b'\n');
    }
    let source = open_bytes(zoneless_text_page(&text));
    let total: usize = source
        .text(0)
        .lines
        .iter()
        .map(|line| line.text.len())
        .sum();
    assert!(
        total <= MAX_PAGE_TEXT && total > MAX_PAGE_TEXT - 1024,
        "{total}"
    );
}

#[test]
fn words_are_spaced_only_where_the_text_or_the_page_is() {
    let s = SQUARE as i32;
    let word = |x, y, text| leaf(WORD, (x, y, 2 * s, s), text);
    let root = zone(
        PAGE,
        (0, 0, 160, 100),
        vec![
            // Touching words with nothing between them in the text, as in Chinese or
            // Japanese.
            tight_line(
                (10, 20, 4 * s, s),
                vec![word(10, 20, "日本"), word(10 + 2 * s, 20, "語の")],
            ),
            // Words a clear gap apart, though the text runs them together.
            tight_line(
                (10, 60, 70, s),
                vec![word(10, 60, "ab"), word(68, 60, "cd")],
            ),
            // Words the text separates.
            zone(
                LINE,
                (10, 80, 70, s),
                vec![word(10, 80, "ef"), word(24, 80, "gh")],
            ),
            // Touching words whose own text ends or starts with the space between them.
            tight_line(
                (10, 40, 6 * s, s),
                vec![
                    word(10, 40, "ij "),
                    word(10 + 2 * s, 40, "kl"),
                    word(10 + 4 * s, 40, " mn"),
                ],
            ),
        ],
    );
    let source = open_bytes(att_djvu(&form(
        b"DJVU",
        &[
            info_chunk(160, 100, 300, 22, Rotation::Rot0),
            txta(&root, 100),
        ],
    )));
    let text = source.text(0);
    let lines: Vec<_> = text.lines.iter().map(|line| line.text.as_str()).collect();
    assert_eq!(lines, ["日本語の", "ab cd", "ef gh", "ij kl mn"]);
}

/// Decodes every page of the files listed in `DJVU_SAMPLES` in order, through
/// the layer cache, and counts the pages that fail; `DJVU_FILE` picks one file
/// by its index. Run with
/// `cargo test --release --features djvu every_page -- --ignored --nocapture`.
#[test]
#[ignore]
fn real_files_every_page() {
    let Ok(list) = std::env::var("DJVU_SAMPLES") else {
        return;
    };
    let only: Option<usize> = std::env::var("DJVU_FILE").ok().and_then(|n| n.parse().ok());
    for (n, path) in list.lines().filter(|l| !l.is_empty()).enumerate() {
        if only.is_some_and(|only| only != n) {
            continue;
        }
        let source = match Djvu::open(std::fs::read(path).unwrap().into()) {
            Ok(source) => source,
            Err(error) => {
                println!("file {n}: {error}");
                continue;
            }
        };
        let (mut failed, mut including, mut own_dictionary) = (Vec::new(), 0, 0);
        for page in 0..source.page_count() {
            let ids = source.inner.doc.page(page).unwrap().chunk_ids().unwrap();
            including += usize::from(ids.contains(b"INCL"));
            own_dictionary += usize::from(ids.contains(b"Djbz"));
            if source.inner.layers(page).is_none() {
                failed.push(page);
            }
            source.text(page);
        }
        println!(
            "file {n}: {} pages, {} failed {failed:?}, {including} including, {own_dictionary} with their own dictionary",
            source.page_count(),
            failed.len()
        );
    }
}
