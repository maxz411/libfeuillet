//! Documents from a `Source` other than a PDF, drawn, read and navigated like
//! a PDF, and a PDF's own links and outline.
use std::sync::{Arc, Mutex};

use feuillet::kurbo::{Affine, BezPath, Cap, Point, Rect, Size, Stroke, Vec2};
use feuillet::page::peniko::{Blob, Color, FontData};
use feuillet::page::{
    DisplayList, GlyphRun, ImageOp, Op, PathOp, PathPaint, PixelRect, Raster, RunGlyph, Source,
    TextGlyph, TextLayer, TextLine,
};
use feuillet::{
    Action, CpuViewer, Destination, Document, EditError, Format, LayoutOptions, Link, Location,
    OutlineEntry,
};

/// A TrueType font whose glyph 1 is a square, 500 units wide and 700 tall,
/// on 1000 units to the em.
fn square_font() -> FontData {
    fn table(tag: &[u8; 4], data: Vec<u8>) -> ([u8; 4], Vec<u8>) {
        (*tag, data)
    }
    let be16 = |v: i16| v.to_be_bytes();
    let mut head = Vec::new();
    head.extend(0x0001_0000u32.to_be_bytes()); // version
    head.extend(0x0001_0000u32.to_be_bytes()); // revision
    head.extend(0u32.to_be_bytes()); // checksum adjustment
    head.extend(0x5F0F_3CF5u32.to_be_bytes());
    head.extend(0u16.to_be_bytes()); // flags
    head.extend(1000u16.to_be_bytes()); // units per em
    head.extend([0; 16]); // created, modified
    for v in [0i16, 0, 500, 700] {
        head.extend(be16(v));
    }
    head.extend([0, 0, 0, 8, 0, 2]); // mac style, lowest ppem, direction
    head.extend(be16(0)); // short loca
    head.extend(be16(0));
    let mut maxp = Vec::new();
    maxp.extend(0x0001_0000u32.to_be_bytes());
    maxp.extend(2u16.to_be_bytes());
    maxp.extend([
        0, 4, 0, 1, 0, 0, 0, 0, 0, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    ]);
    let mut glyf = Vec::new();
    for v in [1i16, 0, 0, 500, 700, 3, 0] {
        glyf.extend(be16(v)); // one contour, bounds, last point, no instructions
    }
    glyf.extend([1, 1, 1, 1]); // on-curve points with 16-bit coordinates
    for dx in [0i16, 500, 0, -500] {
        glyf.extend(be16(dx));
    }
    for dy in [0i16, 0, 700, 0] {
        glyf.extend(be16(dy));
    }
    let mut loca = Vec::new();
    for v in [0u16, 0, (glyf.len() / 2) as u16] {
        loca.extend(v.to_be_bytes());
    }
    let mut hhea = Vec::new();
    hhea.extend(0x0001_0000u32.to_be_bytes());
    for v in [800i16, -200, 0, 600, 0, 0, 500, 1, 0, 0, 0, 0, 0, 0, 0, 0] {
        hhea.extend(be16(v));
    }
    hhea.extend(2u16.to_be_bytes());
    let mut hmtx = Vec::new();
    for v in [600i16, 0, 600, 0] {
        hmtx.extend(be16(v));
    }
    let tables = [
        table(b"glyf", glyf),
        table(b"head", head),
        table(b"hhea", hhea),
        table(b"hmtx", hmtx),
        table(b"loca", loca),
        table(b"maxp", maxp),
    ];
    let mut font = Vec::new();
    font.extend(0x0001_0000u32.to_be_bytes());
    font.extend((tables.len() as u16).to_be_bytes());
    font.extend([0; 6]);
    let mut offset = 12 + 16 * tables.len();
    let mut body = Vec::new();
    for (tag, data) in &tables {
        font.extend(tag);
        font.extend(0u32.to_be_bytes());
        font.extend((offset as u32).to_be_bytes());
        font.extend((data.len() as u32).to_be_bytes());
        let mut padded = data.clone();
        padded.resize(data.len().next_multiple_of(4), 0);
        offset += padded.len();
        body.extend(padded);
    }
    font.extend(body);
    FontData::new(Blob::new(Arc::new(font)), 0)
}

/// A picture that is red on its left half and blue on its right, and
/// records the reductions it is drawn at.
struct Halves {
    reductions: Mutex<Vec<u32>>,
}

impl Raster for Halves {
    fn size(&self) -> (u32, u32) {
        (256, 128)
    }
    fn key(&self) -> u128 {
        0x5eed
    }
    fn max_reduction(&self) -> u32 {
        4
    }
    fn render(&self, region: PixelRect, reduction: u32, out: &mut Vec<u8>) -> Option<(u32, u32)> {
        self.reductions.lock().unwrap().push(reduction);
        let (w, h) = (
            region.width.div_ceil(reduction),
            region.height.div_ceil(reduction),
        );
        out.clear();
        for _ in 0..h {
            for i in 0..w {
                let x = region.x + i * reduction;
                out.extend(if x < 128 {
                    [255, 0, 0, 255]
                } else {
                    [0, 0, 255, 255]
                });
            }
        }
        Some((w, h))
    }
}

/// Two pages, or three once the text is set above 12 points: the first draws
/// a grey band, a run of squares, a clipped green stroke; the second a
/// picture and one square.
struct Pages {
    font: FontData,
    picture: Arc<Halves>,
    options: LayoutOptions,
}

const PAGE: Size = Size::new(200., 300.);

impl Pages {
    fn run(&self, x: f32, y: f32, count: usize) -> Op {
        Op::Glyphs(Box::new(GlyphRun {
            font: self.font.clone(),
            size: 20.,
            coords: Vec::new(),
            skew: 0.,
            transform: Affine::translate((f64::from(x), f64::from(y))),
            color: Color::BLACK,
            glyphs: (0..count)
                .map(|i| RunGlyph {
                    id: 1,
                    x: i as f32 * 16.,
                    y: 0.,
                })
                .collect(),
        }))
    }
}

impl Source for Pages {
    fn format(&self) -> Format {
        Format::Markdown
    }
    fn page_count(&self) -> usize {
        if self.options.font_size > 12. { 3 } else { 2 }
    }
    fn page_size(&self, _: usize) -> Size {
        PAGE
    }
    fn drawing(&self, page: usize) -> DisplayList {
        let mut ops = Vec::new();
        if page == 0 {
            ops.push(Op::Rect {
                rect: Rect::new(0., 0., 200., 40.),
                color: Color::from_rgb8(128, 128, 128),
            });
            ops.push(self.run(20., 100., 5));
            ops.push(Op::PushClip(Rect::new(0., 150., 100., 300.)));
            let mut line = BezPath::new();
            line.move_to((20., 200.));
            line.line_to((180., 200.));
            ops.push(Op::Path(Box::new(PathOp {
                path: line,
                transform: Affine::IDENTITY,
                color: Color::from_rgb8(0, 160, 0),
                paint: PathPaint::Stroke(Stroke::new(8.)),
            })));
            ops.push(Op::PopClip);
        } else if page == 1 {
            ops.push(Op::Image(ImageOp {
                raster: self.picture.clone(),
                // Lower down in larger text.
                transform: Affine::translate((
                    0.,
                    if self.options.font_size > 12. {
                        130.
                    } else {
                        20.
                    },
                )) * Affine::scale(200. / 256.),
            }));
            ops.push(self.run(90., 250., 1));
        }
        DisplayList { ops }
    }
    fn text(&self, page: usize) -> TextLayer {
        if page != 0 {
            return TextLayer {
                lines: Vec::new(),
                image_fraction: f64::from(u8::from(page == 1)) * 0.5,
            };
        }
        let text = "ab cd".to_string();
        let glyphs = [0usize, 1, 3, 4]
            .iter()
            .map(|&i| TextGlyph {
                bytes: i..i + 1,
                bounds: Rect::new(20. + i as f64 * 12., 86., 30. + i as f64 * 12., 100.),
            })
            .collect();
        TextLayer {
            lines: vec![TextLine {
                text,
                glyphs,
                bounds: Rect::new(20., 86., 78., 100.),
            }],
            image_fraction: 0.,
        }
    }
    fn links(&self, page: usize) -> Vec<Link> {
        if page != 0 {
            return Vec::new();
        }
        vec![
            Link {
                rect: Rect::new(20., 86., 50., 100.),
                action: Action::GoTo(Destination {
                    page: 1,
                    point: Some(Point::new(0., 250.)),
                }),
            },
            Link {
                rect: Rect::new(56., 86., 78., 100.),
                action: Action::Open("notes/other.md".into()),
            },
        ]
    }
    fn outline(&self) -> Vec<OutlineEntry> {
        vec![OutlineEntry {
            title: "Picture".into(),
            destination: Some(Destination {
                page: 1,
                point: None,
            }),
            children: Vec::new(),
        }]
    }
    fn locate(&self, page: usize, y: f64) -> Location {
        // Each page holds a hundred bytes of the file, a byte for each 3
        // points, with flow's tolerance for rounding.
        Location {
            section: 0,
            offset: (page * 100) as u32 + ((y.clamp(0., 299.) + 0.01) / 3.) as u32,
        }
    }
    fn resolve(&self, location: Location) -> Destination {
        let page = (location.offset as usize / 100).min(self.page_count() - 1);
        Destination {
            page,
            point: Some(Point::new(0., f64::from(location.offset % 100) * 3.)),
        }
    }
    fn layout(&self) -> Option<LayoutOptions> {
        Some(self.options.normalized())
    }
    fn relaid(&self, options: &LayoutOptions) -> Option<Arc<dyn Source>> {
        Some(Arc::new(Pages {
            font: self.font.clone(),
            picture: self.picture.clone(),
            options: options.normalized(),
        }))
    }
}

fn document_source() -> Arc<Pages> {
    Arc::new(Pages {
        font: square_font(),
        picture: Arc::new(Halves {
            reductions: Mutex::default(),
        }),
        options: LayoutOptions::default(),
    })
}

fn document() -> (Document, Arc<Halves>) {
    let picture = Arc::new(Halves {
        reductions: Mutex::default(),
    });
    let source = Pages {
        font: square_font(),
        picture: picture.clone(),
        options: LayoutOptions::default(),
    };
    let document = Document::from_source(Arc::new(source), b"# Notes\n".as_slice().into());
    (document, picture)
}

fn pixel(pixels: &[u8], width: usize, x: usize, y: usize) -> [u8; 4] {
    pixels[(y * width + x) * 4..][..4].try_into().unwrap()
}

fn near(a: [u8; 4], b: [u8; 3]) -> bool {
    a[..3].iter().zip(b).all(|(&a, b)| a.abs_diff(b) <= 8)
}

#[test]
fn draws_glyph_runs_paths_and_clips() {
    let (document, _) = document();
    assert_eq!(document.format(), Format::Markdown);
    assert_eq!(document.page_count(), 2);
    assert_eq!(document.page_size(0), PAGE);
    // One pixel per point.
    let snap = document.snapshot(0, PAGE.to_rect(), 300).unwrap();
    assert_eq!((snap.width, snap.height), (200, 300));
    let at = |x, y| pixel(&snap.pixels, 200, x, y);
    assert!(near(at(100, 20), [128, 128, 128]), "band {:?}", at(100, 20));
    // The second square spans x 36..46 and y 86..100 (20 pt text, 700 units).
    assert!(near(at(41, 93), [0, 0, 0]), "square {:?}", at(41, 93));
    assert!(near(at(49, 93), [255, 255, 255]), "gap {:?}", at(49, 93));
    // The stroke shows only inside its clip.
    assert!(near(at(60, 200), [0, 160, 0]), "stroke {:?}", at(60, 200));
    assert!(
        near(at(140, 200), [255, 255, 255]),
        "clipped {:?}",
        at(140, 200)
    );

    // The software viewer draws what the snapshot does.
    let mut viewer = CpuViewer::new(document);
    viewer.resize(200, 300);
    viewer.zoom_to(1., Point::ZERO);
    let frame = viewer.render().unwrap().to_vec();
    assert_eq!(frame.len(), snap.pixels.len());
    let differs = frame
        .iter()
        .zip(&snap.pixels)
        .filter(|(a, b)| a.abs_diff(**b) > 40)
        .count();
    assert!(differs < 200, "{differs} channels differ");
}

/// Zoomed in, going to a point off to the side brings it into view; going
/// to one already in view moves only down.
#[test]
fn goes_to_a_destination_across() {
    let (document, _) = document();
    let mut viewer = CpuViewer::new(document);
    viewer.resize(200, 300);
    viewer.zoom_to(4., Point::ZERO);
    let green =
        |viewer: &mut CpuViewer, x| near(pixel(viewer.render().unwrap(), 200, x, 40), [0, 160, 0]);
    // The stroke runs from x 20 to the clip at 100, at y 200.
    viewer.go_to_destination(Destination {
        page: 0,
        point: Some(Point::new(60., 190.)),
    });
    assert!(green(&mut viewer, 20) && !green(&mut viewer, 180));
    viewer.go_to_destination(Destination {
        page: 0,
        point: Some(Point::new(80., 190.)),
    });
    assert!(green(&mut viewer, 20) && !green(&mut viewer, 180));
}

/// A relayout goes back to the place last gone to, even one the end of the
/// document kept out of reach.
#[test]
fn relays_out_from_the_place_gone_to() {
    let (document, _) = document();
    let mut viewer = CpuViewer::new(document);
    viewer.resize(200, 300);
    viewer.zoom_to(1., Point::ZERO);
    // Both lie past the furthest scroll, on the last page.
    let far = Location {
        section: 0,
        offset: 160,
    };
    let near = Location {
        section: 0,
        offset: 140,
    };
    viewer.go_to_location(far);
    viewer.go_to_location(near);
    assert!(viewer.relayout(&LayoutOptions {
        font_size: 16.,
        ..Default::default()
    }));
    assert_eq!(viewer.location(), near);
    // Scrolled by the user, a relayout starts from what is shown.
    viewer.scroll_by(Vec2::new(0., 30.));
    let shown = viewer.location();
    assert_ne!(shown, near);
    viewer.relayout(&LayoutOptions {
        font_size: 20.,
        ..Default::default()
    });
    assert_eq!(viewer.location(), shown);
}

#[test]
fn draws_pictures_at_the_reduction_shown() {
    let (document, picture) = document();
    let snap = document.snapshot(1, PAGE.to_rect(), 300).unwrap();
    let at = |x, y| pixel(&snap.pixels, 200, x, y);
    // The picture is 200 by 100 points from y 20: red, then blue.
    assert!(near(at(50, 70), [255, 0, 0]), "red {:?}", at(50, 70));
    assert!(near(at(150, 70), [0, 0, 255]), "blue {:?}", at(150, 70));
    assert!(
        near(at(100, 10), [255, 255, 255]),
        "paper {:?}",
        at(100, 10)
    );
    // The square drawn after it.
    assert!(near(at(95, 245), [0, 0, 0]), "square {:?}", at(95, 245));
    // 256 pixels shown in 200: full resolution.
    assert_eq!(picture.reductions.lock().unwrap().last(), Some(&1));
    // Shown 30 wide: decoded at the decoder's largest reduction.
    let thumb = document.snapshot(1, PAGE.to_rect(), 45).unwrap();
    assert_eq!((thumb.width, thumb.height), (30, 45));
    assert_eq!(picture.reductions.lock().unwrap().last(), Some(&4));
    assert!(near(pixel(&thumb.pixels, 30, 7, 10), [255, 0, 0]));

    // The software viewer draws pages with pictures in full.
    let mut viewer = CpuViewer::new(document);
    viewer.resize(200, 300);
    viewer.zoom_to(1., Point::ZERO);
    viewer.go_to(1);
    let frame = viewer.render().unwrap();
    assert!(near(pixel(frame, 200, 50, 70), [255, 0, 0]));
    assert!(near(pixel(frame, 200, 150, 70), [0, 0, 255]));

    // Laid out again, the picture moves; the decoded pieces it shares with
    // the first layout mustn't bring the old place along.
    let larger = viewer
        .document()
        .relaid(&LayoutOptions {
            font_size: 16.,
            ..Default::default()
        })
        .unwrap();
    let snap = larger.snapshot(1, PAGE.to_rect(), 300).unwrap();
    let at = |x, y| pixel(&snap.pixels, 200, x, y);
    assert!(
        near(at(50, 70), [255, 255, 255]),
        "old place {:?}",
        at(50, 70)
    );
    assert!(
        near(at(50, 180), [255, 0, 0]),
        "new place {:?}",
        at(50, 180)
    );
}

/// A single page of 200 by 100 points drawing a display list.
struct OnePage(DisplayList);

impl Source for OnePage {
    fn format(&self) -> Format {
        Format::Markdown
    }
    fn page_count(&self) -> usize {
        1
    }
    fn page_size(&self, _: usize) -> Size {
        Size::new(200., 100.)
    }
    fn drawing(&self, _: usize) -> DisplayList {
        self.0.clone()
    }
    fn text(&self, _: usize) -> TextLayer {
        TextLayer::default()
    }
    fn links(&self, _: usize) -> Vec<Link> {
        Vec::new()
    }
    fn outline(&self) -> Vec<OutlineEntry> {
        Vec::new()
    }
    fn locate(&self, _: usize, _: f64) -> Location {
        Location::default()
    }
    fn resolve(&self, _: Location) -> Destination {
        Destination {
            page: 0,
            point: None,
        }
    }
}

/// A stroke keeps a different cap at each end.
#[test]
fn caps_each_end_of_a_stroke() {
    let mut line = BezPath::new();
    line.move_to((50., 50.));
    line.line_to((150., 50.));
    let stroke = Stroke::new(20.)
        .with_start_cap(Cap::Butt)
        .with_end_cap(Cap::Square);
    let page = OnePage(DisplayList {
        ops: vec![Op::Path(Box::new(PathOp {
            path: line,
            transform: Affine::IDENTITY,
            color: Color::BLACK,
            paint: PathPaint::Stroke(stroke),
        }))],
    });
    let document = Document::from_source(Arc::new(page), Arc::from([].as_slice()));
    let snap = document
        .snapshot(0, Rect::new(0., 0., 200., 100.), 200)
        .unwrap();
    let at = |x| pixel(&snap.pixels, 200, x, 50);
    assert!(near(at(45), [255, 255, 255]), "butt {:?}", at(45));
    assert!(near(at(155), [0, 0, 0]), "square {:?}", at(155));
}

/// A thin stroke has one weight whether its page is drawn by the simple
/// renderer or, with a picture on it, the full one.
#[test]
fn strokes_thinly_alike_in_both_renderers() {
    let mut line = BezPath::new();
    line.move_to((20., 50.5));
    line.line_to((180., 50.5));
    let stroke = Op::Path(Box::new(PathOp {
        path: line,
        transform: Affine::IDENTITY,
        color: Color::BLACK,
        paint: PathPaint::Stroke(Stroke::new(0.125)),
    }));
    let picture = Op::Image(ImageOp {
        raster: Arc::new(Halves {
            reductions: Mutex::default(),
        }),
        transform: Affine::scale(0.05),
    });
    let ink = |ops: Vec<Op>| {
        let page = OnePage(DisplayList { ops });
        let document = Document::from_source(Arc::new(page), Arc::from([].as_slice()));
        let mut viewer = CpuViewer::new(document);
        viewer.resize(200, 100);
        viewer.zoom_to(1., Point::ZERO);
        let frame = viewer.render().unwrap();
        (40..60)
            .map(|y| 255 - u32::from(pixel(frame, 200, 100, y)[0]))
            .sum::<u32>()
    };
    let simple = ink(vec![stroke.clone()]);
    let full = ink(vec![picture, stroke]);
    assert!(
        simple > 100 && simple.abs_diff(full) < 40,
        "{simple} {full}"
    );
}

#[test]
fn reads_text_links_outline_and_locations_from_the_source() {
    let (document, _) = document();
    let layer = document.text_layer(0);
    assert_eq!(layer.lines.len(), 1);
    assert_eq!(layer.lines[0].text, "ab cd");
    assert_eq!(document.text_layer(1).image_fraction, 0.5);
    let links = document.links(0);
    assert_eq!(links.len(), 2);
    assert_eq!(links[1].action, Action::Open("notes/other.md".into()));
    assert!(document.links(7).is_empty());
    assert_eq!(document.outline()[0].title, "Picture");

    let location = document.locate(1, 60.);
    assert_eq!(location.offset, 120);
    let there = document.resolve(location);
    assert_eq!((there.page, there.point), (1, Some(Point::new(0., 60.))));
    assert_eq!(document.layout(), Some(LayoutOptions::default()));

    // A viewer gone to a location reads it back, at any zoom.
    let mut viewer = CpuViewer::new(Document::from_source(
        document_source(),
        b"# Notes\n".as_slice().into(),
    ));
    viewer.resize(200, 100);
    viewer.zoom_to(1.37, Point::ZERO);
    for offset in (0..100).chain(101..170) {
        let location = Location { section: 0, offset };
        viewer.go_to_location(location);
        assert_eq!(viewer.location(), location);
    }

    // Larger text: three pages, sharing the source, and the same place.
    let larger = document
        .relaid(&LayoutOptions {
            font_size: 16.,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(larger.page_count(), 3);
    assert_eq!(larger.layout().unwrap().font_size, 16.);
    assert_eq!(larger.resolve(location).page, 1);
    assert_eq!(document.page_count(), 2);
    // Markdown follows an edit between two versions of a file.
    let edited = Document::from_source(
        Arc::new(Pages {
            font: square_font(),
            picture: Arc::new(Halves {
                reductions: Mutex::default(),
            }),
            options: LayoutOptions::default(),
        }),
        b"# Notes and more\n".as_slice().into(),
    );
    let end = Location {
        section: 0,
        offset: 7,
    };
    assert_eq!(document.carry(end, &edited).offset, 16);
}

#[test]
fn takes_no_annotations() {
    let (mut document, _) = document();
    assert_eq!(document.edit_error(), Some(EditError::Unsupported));
    assert!(!document.may_annotate());
    assert!(document.encryption().is_none());
    assert!(document.annotations(0).is_empty());
    assert!(document.set_layer(&[]).is_ok());
    let edit = feuillet::Edit::Add {
        page: 0,
        annotation: feuillet::Annotation::new(feuillet::Kind::Highlight, [1., 1., 0.]),
    };
    assert_eq!(
        document.set_layer(std::slice::from_ref(&edit)),
        Err(EditError::Unsupported)
    );
    assert_eq!(document.save(&[edit], 0), Err(EditError::Unsupported));
    assert!(
        document
            .hit_tester()
            .hits(0, Point::new(30., 90.), 100.)
            .is_empty()
    );
    let mut viewer = CpuViewer::new(document);
    assert!(viewer.set_layer(&[]).is_ok());
    assert!(viewer.relayout(&LayoutOptions {
        font_size: 20.,
        ..Default::default()
    }));
    assert_eq!(viewer.page_count(), 3);
}

/// A PDF with three pages, an outline and links on its first page.
fn linked_pdf() -> Vec<u8> {
    let objects = [
        "<< /Type /Catalog /Pages 2 0 R /Outlines 6 0 R /Names << /Dests 10 0 R >> >>".to_string(),
        "<< /Type /Pages /Kids [3 0 R 4 0 R 5 0 R] /Count 3 >>".into(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 300] /Annots [11 0 R 12 0 R 13 0 R] >>"
            .into(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 300] >>".into(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 200] /Rotate 90 >>".into(),
        "<< /Type /Outlines /First 7 0 R /Last 8 0 R >>".into(),
        "<< /Title (Intro) /Parent 6 0 R /Next 8 0 R /Dest [4 0 R /XYZ 0 200 0] >>".into(),
        "<< /Title <FEFF00C9007400E9> /Parent 6 0 R /Prev 7 0 R /First 9 0 R /Last 9 0 R \
         /A << /S /GoTo /D (end) >> >>"
            .into(),
        "<< /Title (Child) /Parent 8 0 R /Dest [3 0 R /Fit] >>".into(),
        "<< /Names [(end) [5 0 R /XYZ 0 0 0]] >>".into(),
        "<< /Type /Annot /Subtype /Link /Rect [10 250 60 270] /Dest [4 0 R /FitH 100] >>".into(),
        "<< /Type /Annot /Subtype /Link /Rect [10 200 60 220] \
         /A << /S /URI /URI (https://example.com/a) >> >>"
            .into(),
        "<< /Type /Annot /Subtype /Text /Rect [10 100 30 120] >>".into(),
    ];
    pdf(&objects)
}

/// A PDF of these objects, the first its catalog.
fn pdf(objects: &[String]) -> Vec<u8> {
    let mut pdf = "%PDF-1.7\n".to_string();
    let mut xref = format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1);
    for (i, object) in objects.iter().enumerate() {
        xref.push_str(&format!("{:010} 00000 n \n", pdf.len()));
        pdf.push_str(&format!("{} 0 obj\n{object}\nendobj\n", i + 1));
    }
    pdf.push_str(&format!(
        "{xref}trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{}\n%%EOF\n",
        objects.len() + 1,
        pdf.len()
    ));
    pdf.into_bytes()
}

/// Destinations on a rotated page come out as the displayed top left of
/// what they give, and a `/D` that loops back on itself leads nowhere.
#[test]
fn reads_destinations_on_a_rotated_page() {
    let document = Document::new(pdf(&[
        "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
        "<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >>".into(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 300] /Annots [5 0 R 6 0 R 7 0 R] >>"
            .into(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 200] /Rotate 90 >>".into(),
        "<< /Type /Annot /Subtype /Link /Rect [10 250 60 270] /Dest [4 0 R /FitR 50 20 150 80] >>"
            .into(),
        "<< /Type /Annot /Subtype /Link /Rect [10 200 60 220] /Dest [4 0 R /FitV 100] >>".into(),
        "<< /Type /Annot /Subtype /Link /Rect [10 150 60 170] /A << /S /GoTo /D 8 0 R >> >>".into(),
        "<< /D 8 0 R >>".into(),
    ]))
    .unwrap();
    // The page turns a quarter clockwise: PDF y is displayed x, PDF x is
    // displayed y.
    let actions: Vec<_> = document.links(0).into_iter().map(|l| l.action).collect();
    assert_eq!(
        actions,
        [
            Action::GoTo(Destination {
                page: 1,
                point: Some(Point::new(20., 50.)),
            }),
            Action::GoTo(Destination {
                page: 1,
                point: Some(Point::new(0., 100.)),
            }),
        ]
    );
}

/// Hidden links aren't followed, and a name tree whose kids repeat is
/// searched once through.
#[test]
fn skips_hidden_links_and_repeated_name_tree_kids() {
    let mut objects = vec![
        "<< /Type /Catalog /Pages 2 0 R /Names << /Dests 8 0 R >> >>".to_string(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".into(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 300] \
         /Annots [4 0 R 5 0 R 6 0 R 7 0 R] >>"
            .into(),
        // Hidden, then NoView, then a name the tree doesn't have.
        "<< /Type /Annot /Subtype /Link /F 2 /Rect [0 0 200 300] /Dest [3 0 R /Fit] >>".into(),
        "<< /Type /Annot /Subtype /Link /F 32 /Rect [0 0 200 300] /Dest [3 0 R /Fit] >>".into(),
        "<< /Type /Annot /Subtype /Link /Rect [0 0 200 300] /Dest (missing) >>".into(),
        "<< /Type /Annot /Subtype /Link /F 4 /Rect [10 10 20 20] /Dest [3 0 R /Fit] >>".into(),
    ];
    // Thirty levels, each naming the next twice: 2^30 paths to the leaf.
    for _ in 0..30 {
        let next = objects.len() + 2;
        objects.push(format!("<< /Kids [{next} 0 R {next} 0 R] >>"));
    }
    objects.push("<< /Names [(other) [3 0 R /Fit]] >>".into());
    let document = Document::new(pdf(&objects)).unwrap();
    let links = document.links(0);
    assert_eq!(links.len(), 1);
    assert_eq!(links[0].rect, Rect::new(10., 280., 20., 290.));
}

#[test]
fn reads_a_pdfs_links_and_outline() {
    let document = Document::new(linked_pdf()).unwrap();
    let links = document.links(0);
    assert_eq!(links.len(), 2);
    assert_eq!(links[0].rect, Rect::new(10., 30., 60., 50.));
    assert_eq!(
        links[0].action,
        Action::GoTo(Destination {
            page: 1,
            point: Some(Point::new(0., 200.)),
        })
    );
    assert_eq!(
        links[1].action,
        Action::Open("https://example.com/a".into())
    );
    assert!(document.links(1).is_empty());

    let outline = document.outline();
    assert_eq!(outline.len(), 2);
    assert_eq!(outline[0].title, "Intro");
    assert_eq!(
        outline[0].destination,
        Some(Destination {
            page: 1,
            point: Some(Point::new(0., 100.)),
        })
    );
    assert_eq!(outline[1].title, "Été");
    // A named destination on the rotated page: its bottom left corner is
    // the displayed top left.
    assert_eq!(
        outline[1].destination,
        Some(Destination {
            page: 2,
            point: Some(Point::new(0., 0.)),
        })
    );
    assert_eq!(outline[1].children[0].title, "Child");
    assert_eq!(
        outline[1].children[0].destination,
        Some(Destination {
            page: 0,
            point: None,
        })
    );
}

/// An EPUB or Markdown file with text and no face to set it in fails to
/// open, rather than opening with all its text missing; one with only
/// pictures needs no face.
#[cfg(feature = "markdown")]
#[test]
fn refuses_a_reflowed_book_with_no_fonts() {
    use feuillet::{OpenError, OpenOptions};
    let options = OpenOptions {
        format: Some(Format::Markdown),
        ..Default::default()
    };
    let inked = |document: &Document| {
        let snap = document
            .snapshot(0, document.page_size(0).to_rect(), 400)
            .unwrap();
        snap.pixels.chunks(4).any(|p| p[0] < 128)
    };
    // Built into a workspace with system fonts, the layout may find them.
    match Document::open(b"# Notes\n\nText.\n".to_vec(), &options) {
        Ok(document) => assert!(inked(&document)),
        Err(error) => assert!(
            !cfg!(feature = "system-fonts") && matches!(error, OpenError::Unsupported(_)),
            "{error:?}"
        ),
    }
    let tuffy: &[u8] = include_bytes!("../flow/tests/fonts/Tuffy.ttf");
    let fonts = [FontData::new(Blob::new(Arc::new(tuffy.to_vec())), 0)];
    let options = OpenOptions {
        fonts: &fonts,
        ..options
    };
    let document = Document::open(b"# Notes\n\nText.\n".to_vec(), &options).unwrap();
    assert!(inked(&document));
    struct Picture;
    impl feuillet::page::Resources for Picture {
        fn read(&self, _: &str) -> Option<Vec<u8>> {
            let mut out = Vec::new();
            let mut encoder = png::Encoder::new(&mut out, 64, 64);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            let mut writer = encoder.write_header().unwrap();
            writer
                .write_image_data(&[40, 40, 40, 255].repeat(64 * 64))
                .unwrap();
            drop(writer);
            Some(out)
        }
    }
    let options = OpenOptions {
        fonts: &[],
        resources: Some(&Picture),
        ..options
    };
    let document = Document::open(b"![](picture.png)\n".to_vec(), &options).unwrap();
    assert!(inked(&document));
}

/// Pieces of a continuous layout stacked with no gap show what the same
/// column shows uncut, pixel for pixel.
#[cfg(feature = "markdown")]
#[test]
fn a_continuous_layouts_pieces_stack_into_the_column() {
    use feuillet::OpenOptions;
    let mut text = String::from("# Notes\n\n");
    for n in 0..30 {
        text += &format!("Paragraph {n} jumps quickly over the lazy fox, again and again.\n\n");
        text += "```\nfn code() {\n    jumping();\n}\n```\n\n| a | b |\n|---|---|\n| g | y |\n\n";
        text += "> Quoted, gladly.\n\n---\n\n";
    }
    let tuffy: &[u8] = include_bytes!("../flow/tests/fonts/Tuffy.ttf");
    let fonts = [FontData::new(Blob::new(Arc::new(tuffy.to_vec())), 0)];
    let layout = |height| LayoutOptions {
        page: Size::new(400., height),
        continuous: true,
        ..Default::default()
    };
    let options = OpenOptions {
        format: Some(Format::Markdown),
        fonts: &fonts,
        layout: layout(14400.),
        ..Default::default()
    };
    let whole = Document::open(text.into_bytes(), &options).unwrap();
    assert_eq!(whole.page_count(), 1);
    let pieces = whole.relaid(&layout(300.)).unwrap();
    assert!(pieces.page_count() > 10);
    let mut y = 0.;
    for page in 0..pieces.page_count() {
        let size = pieces.page_size(page);
        let edge = (size.width.max(size.height) * 2.) as u16;
        let piece = pieces.snapshot(page, size.to_rect(), edge).unwrap();
        let share = Rect::new(0., y, size.width, y + size.height);
        let column = whole.snapshot(0, share, edge).unwrap();
        assert_eq!((piece.width, piece.height), (column.width, column.height));
        let off = (piece.pixels.iter().zip(&column.pixels))
            .filter(|(a, b)| a.abs_diff(**b) > 8)
            .count();
        assert_eq!(off, 0, "piece {page} at {y}");
        // At a size its height doesn't fill whole pixels at, it still meets
        // the next without a seam.
        for edge in [640, 1151, 1408] {
            let snap = pieces.snapshot(page, size.to_rect(), edge).unwrap();
            let last = &snap.pixels[snap.pixels.len() - usize::from(snap.width) * 4..];
            assert_eq!(last[..4], [255; 4], "piece {page} at {edge}");
        }
        y += size.height;
    }
    assert_eq!(y, whole.page_size(0).height);

    // Pages side by side meet the same way, at their right edge.
    let paged = whole
        .relaid(&LayoutOptions {
            page: Size::new(471.7, 380.),
            ..Default::default()
        })
        .unwrap();
    for edge in [640, 1151, 1408] {
        let snap = paged
            .snapshot(0, paged.page_size(0).to_rect(), edge)
            .unwrap();
        for row in snap.pixels.chunks_exact(usize::from(snap.width) * 4) {
            assert_eq!(row[row.len() - 4..], [255; 4], "right edge at {edge}");
        }
    }

    // Nor does the viewer's backdrop show between them at any zoom.
    let mut viewer = CpuViewer::new(pieces);
    viewer.resize(160, 1600);
    for zoom in [0.4, 0.73, 1.1] {
        viewer.zoom_to(zoom, Point::ZERO);
        viewer.go_to(0);
        for _ in 0..3 {
            let pixels = viewer.render().unwrap();
            let mut margin = pixels.as_chunks::<4>().0.iter().skip(4).step_by(160);
            assert!(margin.all(|pixel| *pixel == [255; 4]), "seam at {zoom}");
            viewer.scroll_by(Vec2::new(0., 400.));
        }
    }
}

/// Notes appear in the order they are first referred to, wherever the file
/// defines them.
#[cfg(feature = "markdown")]
#[test]
fn a_markdown_note_is_found_near_itself() {
    use feuillet::OpenOptions;
    let tuffy: &[u8] = include_bytes!("../flow/tests/fonts/Tuffy.ttf");
    let fonts = [FontData::new(Blob::new(Arc::new(tuffy.to_vec())), 0)];
    let body = "Words to fill the page with. ".repeat(20);
    let body = format!("{body}\n\n").repeat(30);
    let long = "And on it goes. ".repeat(300);
    for (text, note) in [
        (
            format!("One[^b], two[^a].\n\n[^a]: Early note.\n\n{body}[^b]: Late note.\n"),
            "Early note",
        ),
        (
            format!("One[^b], two[^a].\n\n{body}[^a]: Early. {long}\n\n[^b]: Late note.\n"),
            "Late note",
        ),
    ] {
        let near = Location {
            section: 0,
            offset: text.find(note).unwrap() as u32,
        };
        let options = OpenOptions {
            format: Some(Format::Markdown),
            fonts: &fonts,
            ..Default::default()
        };
        let whole = Document::open(text.into_bytes(), &options).unwrap();
        let layout = LayoutOptions {
            continuous: true,
            ..whole.layout().unwrap()
        };
        let found = |document: Document| {
            let at = document.resolve(near);
            let layer = document.text_layer(at.page);
            format!("{layer:?}").contains(note)
        };
        assert!(found(whole.relaid(&layout).unwrap()));
        assert!(found(whole.relaid_near(&layout, near, 0., 10.).unwrap()));
    }
}
