//! Compare the very first frame of a gesture with a cold rendering of that view.
//! Include an odd viewport, fractional zooms, band boundaries and a page transition.
use feuillet::{
    CpuViewer, Document, Viewer, Viewport,
    kurbo::{Point, Vec2},
    wgpu,
};

#[test]
fn password_protected_document() {
    let bytes = include_bytes!("locked.pdf");
    for result in [
        Document::new(bytes.to_vec()),
        Document::new_with_password(bytes.to_vec(), "wrong"),
    ] {
        assert!(matches!(
            result,
            Err(feuillet::LoadPdfError::Decryption(
                feuillet::DecryptionError::PasswordProtected
            ))
        ));
    }
    let document = Document::new_with_password(bytes.to_vec(), "reader").unwrap();
    assert_eq!(document.page_count(), 1);
    assert_eq!(document.text_lines(0)[0].text, "Unlocked");
    let image = document
        .snapshot(0, document.page_size(0).to_rect(), 100)
        .unwrap();
    assert_eq!(&image.pixels[..4], &[255, 0, 0, 255]);
}

fn document() -> Document {
    let mut page = String::from("0.22 0.4 0.6 rg 12 13 590 780 re f 1 g ");
    for i in 0..54 {
        page.push_str(&format!(
            "BT /F 11.7 Tf 24 {}.3 Td (Hinted type, row {i}.) Tj ET\n",
            i * 14 + 24
        ));
    }
    page.push_str("1 0 0 RG 0.4 w 0 7 m 90 320 12 628 345 743 c S");
    pdf(&page, &page)
}

fn from_content(page: &str) -> Document {
    pdf(page, "")
}

fn pdf(page: &str, next: &str) -> Document {
    with_font(page, next, "/BaseFont /Helvetica")
}

fn with_font(page: &str, next: &str, font: &str) -> Document {
    let mut pdf = "%PDF-1.7\n".to_string();
    let form = "/M gs 0 0 1 rg 0 0 128 128 re f";
    let objects=[
        "<< /Type /Catalog /Pages 2 0 R >>".into(),
        "<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 /MediaBox [0 0 612 812] /Resources << /XObject << /X 7 0 R >> /ExtGState << /M << /BM /Multiply >> >> /Font << /F 6 0 R >> >> >>".into(),
        "<< /Type /Page /Parent 2 0 R /Contents 5 0 R >>".into(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 405 812] /Contents 8 0 R >>".into(),
        format!("<< /Length {} >>\nstream\n{page}\nendstream",page.len()),
        format!("<< /Type /Font /Subtype /Type1 {font} >>"),
        format!("<< /Type /XObject /Subtype /Form /BBox [0 0 50.5 128] /Resources << /ExtGState << /M << /BM /Multiply >> >> >> /Length {} >>\nstream\n{form}\nendstream",form.len()),
        format!("<< /Length {} >>\nstream\n{next}\nendstream",next.len()),
    ];
    let mut xref = "xref\n0 9\n0000000000 65535 f \n".to_string();
    for (i, object) in objects.iter().enumerate() {
        xref.push_str(&format!("{:010} 00000 n \n", pdf.len()));
        pdf.push_str(&format!("{} 0 obj\n{object}\nendobj\n", i + 1));
    }
    pdf.push_str(&format!(
        "{xref}trailer\n<< /Size 9 /Root 1 0 R >>\nstartxref\n{}\n%%EOF\n",
        pdf.len()
    ));
    Document::new(pdf.into_bytes()).unwrap()
}

const MOTION: &[(f64, f64)] = &[
    (1.37, 39.),
    (1.37, 130.),
    (1.37, 77.),
    (1.37, -19.),
    (1.37, 575.),
    (1.37, 129.),
    (1.37, -57.),
    (2.613, 0.),
    (1.001, 0.),
    (1.37, 0.),
];
fn step<V>(viewer: &mut Viewport<V>, (zoom, scroll): (f64, f64)) {
    viewer.zoom_to(zoom, Point::ZERO);
    viewer.scroll_by(Vec2::new(0., scroll));
}

fn compare<V>(
    mut viewer: Viewport<V>,
    mut reference: Viewport<V>,
    mut open: impl FnMut(&mut Viewport<V>),
    mut render: impl FnMut(&mut Viewport<V>) -> Vec<u8>,
) {
    viewer.resize(711, 513);
    reference.resize(711, 513);
    for (i, &motion) in MOTION.iter().enumerate() {
        step(&mut viewer, motion);
        let moving = render(&mut viewer);
        assert!(viewer.is_final());
        assert!(
            moving
                .as_chunks::<4>()
                .0
                .iter()
                .any(|p| p[2] > 130 && p[0] < 80)
        );
        open(&mut reference);
        reference.zoom_to(1., Point::ZERO);
        for &m in &MOTION[..=i] {
            step(&mut reference, m);
        }
        let fresh = render(&mut reference);
        let differences = moving.iter().zip(&fresh).filter(|(a, b)| a != b).count();
        assert_eq!(differences, 0, "at step {i} after {motion:?}");
    }
}

#[test]
fn software_clips() {
    let mut v = CpuViewer::new(from_content(CLIP));
    v.resize(128, 128);
    check_clip(v.render().unwrap());
    v.open(from_content(RECT));
    check_rect(v.render().unwrap());
    v.open(from_content(NESTED));
    check_nested(v.render().unwrap());
}

// Both clips end in column 50. The child trims the top and bottom.
const NESTED: &str = "q 0 684 50.5 128 re W n 0 694 50.5 108 re W n 0 g 0 684 128 128 re f Q";
fn check_nested(pixels: &[u8]) {
    let pixel = |y: usize| pixels[(128 * y + 50) * 4];
    assert_eq!(pixel(0), 255);
    assert!(pixel(64).abs_diff(128) <= 1);
}

const RECT: &str =
    "q 10.5 700.5 50 100 re W n 0 g 0 684 128 128 re f 1 0 0 rg 0 684 128 128 re f Q";

fn check_rect(pixels: &[u8]) {
    for (i, pixel) in pixels.as_chunks::<4>().0.iter().enumerate() {
        let (x, y) = (i % 128, i / 128);
        let x_coverage = match x {
            10 | 60 => 0.5,
            11..60 => 1.,
            _ => 0.,
        };
        let y_coverage = match y {
            11 | 111 => 0.5,
            12..111 => 1.,
            _ => 0.,
        };
        let paper = (255. * (1. - x_coverage * y_coverage)) as u8;
        assert!(
            pixel[0] == 255 && pixel[1].abs_diff(paper) <= 1 && pixel[1] == pixel[2],
            "{x} {y} {pixel:?}"
        );
    }
}

// The top half of the 612x812 page has a triangular clip. A black fill sits
// underneath a red one, so even a partially covered edge must have no black.
const CLIP: &str =
    "q 0 812 m 128 812 l 0 684 l h W n 0 g 0 684 128 128 re f 1 0 0 rg 0 684 128 128 re f Q";
const BLEND: &str =
    "1 0 0 rg 0 684 128 128 re f q 0 684 50.5 128 re W n /M gs 0 0 1 rg 0 684 128 128 re f Q";

const FORM: &str = "1 0 0 rg 0 684 128 128 re f q 1 0 0 1 0 684 cm /X Do Q";
const EMPTY: &str = "/M gs 0 812 m 128 812 l h 0 684 m 128 684 l h W n 0 g 0 684 128 128 re f";

#[test]
fn page_gap_after_full_renderer() {
    let mut v = CpuViewer::new(from_content(BLEND));
    v.resize(128, 512);
    v.zoom_to(16., Point::ZERO);
    let bottom = 812. * 16.;
    v.scroll_by(Vec2::new(2000., bottom - 320.));
    v.render().unwrap();
    v.scroll_by(Vec2::new(0., 320.));
    let pixels = v.render().unwrap();
    assert_eq!(&pixels[192 * 128 * 4..][..4], &[255; 4]);
    assert!(
        pixels[..192 * 128 * 4]
            .as_chunks::<4>()
            .0
            .iter()
            .all(|p| *p == [82, 82, 82, 255])
    );
}

fn check_clip(pixels: &[u8]) {
    let pixel = |x: usize| &pixels[(128 * 25 + x) * 4..][..4];
    assert_eq!(pixel(10), &[255, 0, 0, 255]);
    assert_eq!(pixel(112), &[255, 255, 255, 255]);
    let edge = pixel(102);
    assert!(
        edge[0] == 255 && edge[1].abs_diff(128) < 3 && edge[1] == edge[2],
        "{edge:?}"
    );
}

#[test]
fn software_blend() {
    let mut v = CpuViewer::new(from_content(BLEND));
    v.resize(128, 128);
    check_blend(v.render().unwrap());
}

fn check_blend(pixels: &[u8]) {
    let pixel = |x: usize| &pixels[(128 * 25 + x) * 4..][..4];
    assert_eq!(pixel(49), &[0, 0, 0, 255]);
    assert_eq!(pixel(51), &[255, 0, 0, 255]);
    assert!(pixel(50)[0].abs_diff(128) < 3, "{:?}", pixel(50));
}

#[test]
fn small_zoom_steps_keep_the_same_anchor() {
    let frame = |steps: u32| {
        let mut v = CpuViewer::new(document());
        v.resize(200, 200);
        for i in 1..=steps {
            v.zoom_to(1. + f64::from(i) / f64::from(steps), Point::new(100., 100.));
        }
        v.render().unwrap().to_vec()
    };
    assert!(frame(1) == frame(1000));
}

#[test]
fn software_frames() {
    compare(
        CpuViewer::new(document()),
        CpuViewer::new(document()),
        |v| v.open(document()),
        |v| v.render().unwrap().to_vec(),
    );
}

#[test]
#[ignore = "requires a GPU"]
fn gpu_frames() {
    let adapter = pollster::block_on(wgpu::Instance::default().request_adapter(
        &wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::LowPower,
            ..Default::default()
        },
    ))
    .unwrap();
    let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
        required_limits: adapter.limits(),
        ..Default::default()
    }))
    .unwrap();
    let render = |v: &mut Viewer| -> Vec<u8> {
        let texture = v.render(&device, &queue).unwrap();
        let stride = (texture.width() * 4).next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
        let buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: u64::from(stride) * u64::from(texture.height()),
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let mut encoder = device.create_command_encoder(&Default::default());
        encoder.copy_texture_to_buffer(
            texture.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: &buffer,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(stride),
                    rows_per_image: None,
                },
            },
            texture.size(),
        );
        queue.submit([encoder.finish()]);
        buffer
            .slice(..)
            .map_async(wgpu::MapMode::Read, |r| r.unwrap());
        device.poll(wgpu::PollType::wait_indefinitely()).unwrap();
        let pixels = buffer.slice(..).get_mapped_range().unwrap();
        pixels
            .chunks(stride as usize)
            .flat_map(|row| &row[..texture.width() as usize * 4])
            .copied()
            .collect()
    };
    let mut v = Viewer::new(&device, from_content(CLIP)).unwrap();
    v.resize(128, 128);
    check_clip(&render(&mut v));
    v.open(from_content(RECT));
    check_rect(&render(&mut v));
    v.open(from_content(NESTED));
    check_nested(&render(&mut v));
    v.open(from_content(BLEND));
    check_blend(&render(&mut v));
    v.open(from_content(FORM));
    check_blend(&render(&mut v));
    // The blue source must multiply against red even beside a diagonal clip.
    for clip in ["", "0 684 110 110 re W n"] {
        v.open(from_content(&format!("1 0 0 rg 0 684 128 128 re f q {clip} 0 812 m 128 812 l 0 684 l h W n /M gs 0 0 1 rg 0 684 128 128 re f Q")));
        let frame = render(&mut v);
        let pixel = |x: usize| &frame[(128 * 25 + x) * 4..][..4];
        assert_eq!(pixel(101), &[0, 0, 0, 255]);
        assert!(pixel(102)[0].abs_diff(128) <= 2 && pixel(102)[2] == 0);
        assert_eq!(pixel(103), &[255, 0, 0, 255]);
    }
    // A shared antialiased clip must not darken every time black overprints black.
    let mut clipped = |count| {
        let fills = "0 684 128 128 re f ".repeat(count);
        v.open(from_content(&format!(
            "q 0 812 m 128 812 l 0 684 l h W n /M gs 0 g {fills} Q"
        )));
        render(&mut v)
    };
    let one = clipped(1);
    let two = clipped(2);
    let edge = (128 * 25 + 102) * 4;
    assert!(one[edge].abs_diff(128) <= 2);
    assert_eq!(one[edge], two[edge]);
    assert!(one == two);
    v.open(from_content(
        "q 0 812 m 128 812 l 0 684 l h W n 0 g 0 684 128 128 re f /M gs 0 684 128 128 re f Q",
    ));
    let mixed = render(&mut v);
    assert_eq!(one[edge], mixed[edge]);
    assert!(one == mixed);
    // A prior Normal draw in the same clip need not cover the blend's backdrop.
    v.open(from_content(
        "1 0 0 rg 0 684 128 128 re f q 0 812 m 128 812 l 0 684 l h W n 0 g 0 684 2 2 re f /M gs 0 0 1 rg 0 684 128 128 re f Q",
    ));
    let inside = (128 * 40 + 40) * 4;
    assert_eq!(&render(&mut v)[inside..][..4], &[0, 0, 0, 255]);
    v.open(from_content(EMPTY));
    assert!(render(&mut v).iter().all(|&x| x == 255));
    v.open(document());
    compare(
        v,
        Viewer::new(&device, document()).unwrap(),
        |v| v.open(document()),
        render,
    );
}

#[test]
fn snapshot_uses_page_local_coordinates() {
    use feuillet::kurbo::Rect;
    let doc = pdf("", "1 0 0 rg 0 762 50 50 re f");
    let area = Rect::new(0., 0., 100., 50.);
    let image = doc.snapshot(1, area, 200).unwrap();
    assert_eq!((image.width, image.height), (200, 100));
    assert_eq!(&image.pixels[40..44], &[255, 0, 0, 255]);
    assert_eq!(&image.pixels[640..644], &[255; 4]);
    let crop = doc.snapshot(1, Rect::new(50., 0., 100., 50.), 100).unwrap();
    assert!(crop.pixels.iter().all(|&v| v == 255));
    assert!(doc.snapshot(2, area, 100).is_none());
    assert!(doc.snapshot(1, Rect::ZERO, 100).is_none());
}

#[test]
fn text_layer_tracks_painted_and_invisible_runs() {
    let doc = from_content(
        "BT /F 20 Tf 40 700 Td [(A) -280 (line)] TJ 2 Tr 0 -30 Td (Outlined) Tj 3 Tr 0 1 -1 0 300 240 Tm (Scan) Tj ET",
    );
    let lines = doc.text_lines(0);
    assert_eq!(
        lines
            .iter()
            .map(|line| line.text.as_str())
            .collect::<Vec<_>>(),
        ["A line", "Outlined", "Scan"]
    );
    assert_eq!(lines[0].glyphs.len(), 5);
    assert_eq!(lines[0].glyphs[1].bytes, 2..3);
    assert!(lines[0].glyphs[0].bounds.contains((41., 110.)));
    assert!(lines[0].bounds.contains((41., 110.)));
    assert!(lines[1].bounds.contains((42., 139.)));
    assert!(lines[2].bounds.contains((292., 568.)));
    assert!(lines[2].bounds.height() > lines[2].bounds.width());
    assert!(lines[2].glyphs[0].bounds.y0 > lines[2].glyphs[1].bounds.y0);
    assert!(doc.text_lines(1).is_empty());
}

#[test]
fn selectable_glyphs_preserve_utf8_offsets_and_spacing() {
    let doc = with_font(
        r"BT /F 18 Tf 40 700 Td (caf\351 au lait) Tj ET",
        "",
        "/BaseFont /Helvetica /Encoding /WinAnsiEncoding",
    );
    let lines = doc.text_lines(0);
    let line = &lines[0];
    let glyphs = &line.glyphs;
    assert_eq!(&line.text[glyphs[3].bytes.clone()], "é");
    assert_eq!(
        &line.text[glyphs[3].bytes.start..glyphs[5].bytes.end],
        "é au"
    );
    assert!(glyphs[3].bounds.x1 < glyphs[4].bounds.x0);
    assert_eq!(glyphs.last().unwrap().bytes.end, line.text.len());
}

#[test]
fn text_spacing_and_raised_glyphs() {
    let doc = from_content(
        "BT /F 10 Tf 2 Tc 40 700 Td (Heading with spaces) Tj 0 Tc 0 -30 Td (The word) Tj /F 6 Tf 3.3 Ts (1) Tj /F 10 Tf 0 Ts ( continues.) Tj 0 -30 Td 140 Tz (Wide text) Tj 0 -30 Td 200 Tz (W) Tj (ide) Tj 0 -30 Td 100 Tz [(x) -300 (=) -300 (y)] TJ 0 -30 Td 2 Tc (Heading) Tj 0 -30 Td 200 Tz (Wi) Tj (de) Tj ET",
    );
    let lines = doc.text_lines(0);
    assert_eq!(
        lines
            .iter()
            .map(|line| line.text.as_str())
            .collect::<Vec<_>>(),
        [
            "Heading with spaces",
            "The word1 continues.",
            "Wide text",
            "Wide",
            "x = y",
            "Heading",
            "Wide"
        ]
    );
    let substituted = with_font(
        "BT /F 10 Tf 40 700 Td [(AAA) -230 (AAA)] TJ ET",
        "",
        "/BaseFont /Substitute /FirstChar 65 /LastChar 65 /Widths [900] /Encoding /WinAnsiEncoding",
    );
    let lines = substituted.text_lines(0);
    assert_eq!(lines[0].text, "AAA AAA");
    assert!(
        (lines[0].bounds.width() - 56.3).abs() < 0.1,
        "{:?}",
        lines[0]
    );
}

#[test]
fn detect_images_on_pages_with_text() {
    let doc = from_content(
        "BT /F 20 Tf 40 700 Td (Title) Tj ET q 612 0 0 812 -306 0 cm BI /W 1 /H 1 /CS /RGB /BPC 8 ID abc EI Q",
    );
    let layer = doc.text_layer(0);
    assert_eq!(layer.lines[0].text, "Title");
    assert!((layer.image_fraction - 0.5).abs() < 1e-6);
    assert_eq!(doc.text_layer(1).image_fraction, 0.);
}

#[test]
fn duplicate_printing_keeps_one_copy_of_the_text() {
    let doc = from_content(
        "BT /F 20 Tf 40 700 Td (Book) Tj 0.35 0 Td (Book) Tj ( is open) Tj 0 -40 Td (A) Tj 0.35 0 Td (A) Tj (A) Tj ET",
    );
    let lines = doc.text_lines(0);
    assert_eq!(
        lines.iter().map(|l| l.text.as_str()).collect::<Vec<_>>(),
        ["Book is open", "AA"]
    );
    assert_eq!(lines[0].glyphs.len(), 10);
}

#[test]
fn clipped_runs_do_not_connect_unrelated_spans() {
    let doc = from_content(
        "BT /F 20 Tf 40 700 Td (Left) Tj 1 0 0 1 900 700 Tm (Clipped) Tj 1 0 0 1 74 700 Tm (Right) Tj ET",
    );
    let lines = doc.text_lines(0);
    assert_eq!(
        lines.iter().map(|l| l.text.as_str()).collect::<Vec<_>>(),
        ["Left", "Right"]
    );
}

#[test]
fn unmapped_glyph_does_not_split_a_line() {
    let doc = with_font(
        r"BT /F 16 Tf 40 700 Td (left\201right) Tj ET",
        "",
        "/BaseFont /Helvetica /Encoding << /Type /Encoding /BaseEncoding /WinAnsiEncoding /Differences [129 /unknownSymbol] >>",
    );
    let lines = doc.text_lines(0);
    assert_eq!(
        lines.iter().map(|l| l.text.as_str()).collect::<Vec<_>>(),
        ["left right"]
    );
}

#[test]
fn hidden_annotations_are_left_out() {
    use feuillet::kurbo::Rect;
    let square = |color: &str| {
        let content = format!("{color} rg 0 0 10 10 re f");
        format!(
            "<< /Type /XObject /Subtype /Form /BBox [0 0 10 10] /Length {} >>\nstream\n{content}\nendstream",
            content.len()
        )
    };
    let objects = [
        "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 /MediaBox [0 0 200 100] >>".into(),
        "<< /Type /Page /Parent 2 0 R /Annots [4 0 R 6 0 R] >>".into(),
        "<< /Type /Annot /Subtype /Square /Rect [0 50 50 100] /AP << /N 5 0 R >> >>".into(),
        square("1 0 0"),
        "<< /Type /Annot /Subtype /Square /Rect [100 50 150 100] /AP << /N 7 0 R >> >>".into(),
        square("0 0 1"),
    ];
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
    let mut doc = Document::new(pdf.into_bytes()).unwrap();
    let pixel = |doc: &Document, x: usize| {
        let image = doc.snapshot(0, Rect::new(0., 0., 200., 100.), 200).unwrap();
        image.pixels[(10 * 200 + x) * 4..][..4].to_vec()
    };
    assert_eq!(
        (pixel(&doc, 25), pixel(&doc, 125)),
        (vec![255, 0, 0, 255], vec![0, 0, 255, 255])
    );
    doc.hide_annotations([(4, 0)]);
    assert_eq!(
        (pixel(&doc, 25), pixel(&doc, 125)),
        (vec![255; 4], vec![0, 0, 255, 255])
    );
    doc.hide_annotations([]);
    assert_eq!(pixel(&doc, 25), vec![255, 0, 0, 255]);
}
