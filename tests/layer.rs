//! Annotation edits drawn over the opened PDF, saved as an incremental update.
use feuillet::{
    Annotation, CpuViewer, Document, Edit, EditError, Kind, ObjectIdentifier,
    kurbo::{Point, Rect},
};

/// The file's ink annotation on page 0, drawn as a blue square over
/// (100, 50)–(150, 100) in page points.
const FILE_INK: ObjectIdentifier = ObjectIdentifier {
    obj_number: 5,
    gen_number: 0,
};

/// A blank 200 × 200 page carrying [`FILE_INK`], then a 200 × 100 page
/// rotated a quarter turn, shown 100 × 200.
fn document() -> Document {
    Document::new(bytes()).unwrap()
}

fn bytes() -> Vec<u8> {
    let square = "0 0 1 rg 100 100 50 50 re f";
    let objects = [
        "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
        "<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >>".into(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Contents 6 0 R /Annots [5 0 R] >>".into(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 100] /Rotate 90 /Contents 6 0 R >>".into(),
        "<< /Type /Annot /Subtype /Ink /Rect [100 100 150 150] /InkList [[110 110 140 140]] /C [0 0 1] /F 4 /BS << /W 4 >> /AP << /N 7 0 R >> >>".into(),
        "<< /Length 0 >>\nstream\n\nendstream".into(),
        format!("<< /Type /XObject /Subtype /Form /BBox [100 100 150 150] /Length {} >>\nstream\n{square}\nendstream", square.len()),
    ];
    let mut pdf = "%PDF-1.7\n".to_string();
    let mut xref = "xref\n0 8\n0000000000 65535 f \n".to_string();
    for (i, object) in objects.iter().enumerate() {
        xref.push_str(&format!("{:010} 00000 n \n", pdf.len()));
        pdf.push_str(&format!("{} 0 obj\n{object}\nendobj\n", i + 1));
    }
    pdf.push_str(&format!(
        "{xref}trailer\n<< /Size 8 /Root 1 0 R >>\nstartxref\n{}\n%%EOF\n",
        pdf.len()
    ));
    pdf.into_bytes()
}

fn pixels(doc: &Document, page: usize) -> Vec<u8> {
    let size = doc.page_size(page);
    let image = doc
        .snapshot(page, size.to_rect(), size.width.max(size.height) as u16)
        .unwrap();
    image.pixels
}

/// The pixel at (x, y) of a page drawn at one pixel per point.
fn at(pixels: &[u8], width: usize, (x, y): (usize, usize)) -> [u8; 4] {
    let i = (y * width + x) * 4;
    pixels[i..i + 4].try_into().unwrap()
}

fn highlight() -> Annotation {
    Annotation {
        quads: vec![[
            Point::new(20., 20.),
            Point::new(80., 20.),
            Point::new(20., 40.),
            Point::new(80., 40.),
        ]],
        ..Annotation::new(Kind::Highlight, [1., 1., 0.])
    }
}

fn ink(color: [f32; 3], from: Point, to: Point) -> Annotation {
    Annotation {
        ink: vec![vec![from, to]],
        width: 6.,
        ..Annotation::new(Kind::Ink, color)
    }
}

fn close(a: Point, b: Point) -> bool {
    a.distance(b) < 0.01
}

#[test]
fn put_annotations_and_read_them_back() {
    let mut doc = document();
    let red = ink([1., 0., 0.], Point::new(20., 150.), Point::new(80., 150.));
    let turned = ink([1., 0., 0.], Point::new(10., 20.), Point::new(60., 120.));
    let edits = [
        Edit::Add {
            page: 0,
            annotation: highlight(),
        },
        Edit::Add {
            page: 0,
            annotation: red.clone(),
        },
        Edit::Add {
            page: 1,
            annotation: turned.clone(),
        },
    ];
    doc.set_layer(&edits).unwrap();

    let page = pixels(&doc, 0);
    assert_eq!(at(&page, 200, (50, 30)), [255, 255, 102, 255]);
    assert_eq!(at(&page, 200, (50, 150)), [255, 0, 0, 255]);
    assert_eq!(at(&page, 200, (125, 75)), [0, 0, 255, 255]);
    assert_eq!(at(&pixels(&doc, 1), 100, (35, 70)), [255, 0, 0, 255]);
    // The layer is drawn, not listed: the listing is the opened file's.
    assert_eq!(doc.annotations(0).len(), 1);

    // Saving takes its own edits and leaves the displayed layer alone.
    let shown = pixels(&doc, 0);
    assert_eq!(doc.save(&[], 0).unwrap(), bytes());
    assert_eq!(pixels(&doc, 0), shown);
    let saved = doc.save(&edits, 1_700_000_000).unwrap();
    assert!(saved.starts_with(&bytes()));
    let modified = b"/M (D:20231114221320Z)";
    assert!(saved.windows(modified.len()).any(|w| w == modified));
    let reopened = Document::new(saved).unwrap();
    let found = reopened.annotations(0);
    assert_eq!(found.len(), 3);
    assert!(found[0].has_appearance && found[0].object == FILE_INK);
    let quad = found[1].annotation.quads[0];
    for (a, b) in quad.iter().zip(highlight().quads[0]) {
        assert!(close(*a, b), "{quad:?}");
    }
    for (found, put) in [(&found[2], &red), (&reopened.annotations(1)[0], &turned)] {
        let a = &found.annotation;
        assert_eq!((a.kind, a.width), (Kind::Ink, 6.));
        for (a, b) in a.ink[0].iter().zip(&put.ink[0]) {
            assert!(close(*a, *b), "{:?}", found.annotation.ink);
        }
    }
}

#[test]
fn replace_and_remove_file_annotations() {
    let mut doc = document();
    let green = ink([0., 1., 0.], Point::new(20., 150.), Point::new(80., 150.));
    let replace = [Edit::Replace {
        page: 0,
        object: FILE_INK,
        annotation: green,
    }];
    doc.set_layer(&replace).unwrap();
    let page = pixels(&doc, 0);
    assert_eq!(at(&page, 200, (125, 75)), [255; 4]);
    assert_eq!(at(&page, 200, (50, 150)), [0, 255, 0, 255]);
    let reopened = Document::new(doc.save(&replace, 0).unwrap()).unwrap();
    let found = reopened.annotations(0);
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].object, FILE_INK);
    assert_eq!(found[0].annotation.color, [0., 1., 0.]);

    let remove = [Edit::Remove {
        page: 0,
        object: FILE_INK,
    }];
    doc.set_layer(&remove).unwrap();
    assert!(pixels(&doc, 0).iter().all(|&v| v == 255));
    let reopened = Document::new(doc.save(&remove, 0).unwrap()).unwrap();
    assert!(reopened.annotations(0).is_empty());

    // An edit that doesn't apply keeps the previous layer.
    let missing = [Edit::Remove {
        page: 0,
        object: ObjectIdentifier::new(6, 0),
    }];
    assert!(matches!(
        doc.set_layer(&missing),
        Err(EditError::NotOnPage { .. })
    ));
    assert!(matches!(
        doc.save(&missing, 0),
        Err(EditError::NotOnPage { .. })
    ));
    assert!(pixels(&doc, 0).iter().all(|&v| v == 255));
}

#[test]
fn clearing_the_layer_restores_the_opened_pdf() {
    let mut doc = document();
    let original = pixels(&doc, 0);
    doc.set_layer(&[Edit::Add {
        page: 0,
        annotation: highlight(),
    }])
    .unwrap();
    assert_ne!(pixels(&doc, 0), original);
    doc.set_layer(&[]).unwrap();
    assert_eq!(pixels(&doc, 0), original);

    // A viewer drops the drawings it made without the layer.
    let mut viewer = CpuViewer::new(document());
    viewer.resize(200, 200);
    let before = viewer.render().unwrap().to_vec();
    viewer
        .set_layer(&[Edit::Remove {
            page: 0,
            object: FILE_INK,
        }])
        .unwrap();
    assert_ne!(viewer.render().unwrap(), before);
    viewer.set_layer(&[]).unwrap();
    assert_eq!(viewer.render().unwrap(), before);
}

#[test]
fn encrypted_files_refuse_edits_but_still_render() {
    let bytes = include_bytes!("locked.pdf");
    let mut doc = Document::new_with_password(bytes.to_vec(), "reader").unwrap();
    assert_eq!(doc.edit_error(), Some(EditError::Encrypted));
    assert_eq!(document().edit_error(), None);
    let note = Annotation {
        rect: Rect::new(10., 10., 30., 30.),
        ..Annotation::new(Kind::Text, [1., 1., 0.])
    };
    assert_eq!(
        doc.set_layer(&[Edit::Add {
            page: 0,
            annotation: note,
        }]),
        Err(EditError::Encrypted)
    );
    let image = doc.snapshot(0, doc.page_size(0).to_rect(), 100).unwrap();
    assert_eq!(&image.pixels[..4], &[255, 0, 0, 255]);
}
