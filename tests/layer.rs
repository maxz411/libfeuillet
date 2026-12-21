//! Annotation edits drawn over the opened PDF, saved as an incremental update.
use feuillet::{
    Annotation, CpuViewer, Document, Edit, EditError, Hit, Kind, ObjectIdentifier, flags,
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
fn encrypted_files_take_edits_and_save_encrypted() {
    let bytes = include_bytes!("locked.pdf");
    let mut doc = Document::new_with_password(bytes.to_vec(), "reader").unwrap();
    assert_eq!(doc.edit_error(), None);
    assert!(doc.may_annotate());
    assert!(!doc.encryption().unwrap().owner());
    assert!(document().encryption().is_none());
    let note = Annotation {
        rect: Rect::new(10., 10., 30., 30.),
        contents: "Café".into(),
        ..Annotation::new(Kind::Text, [1., 1., 0.])
    };
    let add = [Edit::Add {
        page: 0,
        annotation: note,
    }];
    let area = doc.page_size(0).to_rect();
    let before = doc.snapshot(0, area, 100).unwrap().pixels;
    doc.set_layer(&add).unwrap();
    assert_ne!(doc.snapshot(0, area, 100).unwrap().pixels, before);

    let saved = doc.save(&add, 0).unwrap();
    assert!(!saved[bytes.len()..].windows(3).any(|w| w == b"Caf"));
    assert!(Document::new(saved.clone()).is_err());
    let reopened = Document::new_with_password(saved, "reader").unwrap();
    let found = reopened.annotations(0);
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].annotation.contents, "Café");
}

#[test]
fn permissions_say_whether_annotating_is_allowed() {
    let bytes = include_bytes!("no_annotating.pdf");
    let doc = Document::new(bytes.to_vec()).unwrap();
    assert!(!doc.may_annotate());
    assert_eq!(doc.encryption().unwrap().permissions() & 1 << 5, 0);
    assert_eq!(doc.edit_error(), None);
    let owner = Document::new_with_password(bytes.to_vec(), "owner").unwrap();
    assert!(owner.may_annotate());
}

fn markup(kind: Kind, top: f64) -> Annotation {
    Annotation {
        quads: vec![[
            Point::new(20., top),
            Point::new(80., top),
            Point::new(20., top + 20.),
            Point::new(80., top + 20.),
        ]],
        ..Annotation::new(kind, [1., 0., 0.])
    }
}

fn note(left: f64, top: f64) -> Annotation {
    Annotation {
        rect: Rect::new(left, top, left + 20., top + 20.),
        ..Annotation::new(Kind::Text, [1., 1., 0.])
    }
}

/// The hits at `(x, y)` within `reach`.
fn hits(doc: &Document, page: usize, (x, y): (f64, f64), reach: f64) -> Vec<Hit> {
    doc.hit_tester().hits(page, Point::new(x, y), reach)
}

fn only(hits: &[Hit]) -> (Kind, Option<ObjectIdentifier>, Option<usize>) {
    assert_eq!(hits.len(), 1, "{hits:?}");
    (hits[0].kind, hits[0].object, hits[0].edit)
}

#[test]
fn hits_measure_each_kind_as_drawn() {
    let mut doc = document();
    let hidden = Annotation {
        flags: flags::HIDDEN,
        ..note(150., 150.)
    };
    let add = |annotation| Edit::Add {
        page: 0,
        annotation,
    };
    doc.set_layer(&[
        add(highlight()),
        add(markup(Kind::Underline, 50.)),
        add(markup(Kind::StrikeOut, 80.)),
        add(ink(
            [1., 0., 0.],
            Point::new(20., 150.),
            Point::new(80., 150.),
        )),
        add(note(150., 10.)),
        add(ink(
            [1., 0., 0.],
            Point::new(100., 75.),
            Point::new(150., 75.),
        )),
        add(hidden),
    ])
    .unwrap();

    assert_eq!(
        only(&hits(&doc, 0, (50., 30.), 0.)),
        (Kind::Highlight, None, Some(0))
    );
    // An underline's line sits 0.84 of the way down its quad, a strike-out's 0.58.
    assert_eq!(
        only(&hits(&doc, 0, (50., 66.8), 0.)),
        (Kind::Underline, None, Some(1))
    );
    assert!(hits(&doc, 0, (50., 60.), 0.).is_empty());
    assert_eq!(
        only(&hits(&doc, 0, (50., 91.6), 0.)),
        (Kind::StrikeOut, None, Some(2))
    );
    // The ink is 6 wide, so 10 points off its line is 7 from its edge.
    let near = hits(&doc, 0, (50., 160.), 10.);
    assert_eq!(only(&near), (Kind::Ink, None, Some(3)));
    assert!((near[0].distance - 7.).abs() < 0.01);
    assert!(hits(&doc, 0, (50., 160.), 5.).is_empty());
    assert_eq!(
        only(&hits(&doc, 0, (160., 20.), 0.)),
        (Kind::Text, None, Some(4))
    );
    // The added stroke is drawn over the file's ink, so it comes first.
    let both = hits(&doc, 0, (125., 75.), 0.);
    assert_eq!(
        both.iter().map(|h| (h.object, h.edit)).collect::<Vec<_>>(),
        [(None, Some(5)), (Some(FILE_INK), None)]
    );
    assert!(hits(&doc, 0, (160., 160.), 0.).is_empty());
    assert!(hits(&doc, 2, (0., 0.), 100.).is_empty());
}

#[test]
fn hits_on_a_rotated_page_are_in_displayed_points() {
    let mut doc = document();
    doc.set_layer(&[Edit::Add {
        page: 1,
        annotation: ink([1., 0., 0.], Point::new(10., 20.), Point::new(60., 120.)),
    }])
    .unwrap();
    assert_eq!(only(&hits(&doc, 1, (35., 70.), 0.)).0, Kind::Ink);
    // 10 points to the right is 10 · 100 / √(50² + 100²) off the line.
    let side = hits(&doc, 1, (45., 70.), 10.);
    let expected = 1000. / 12_500_f64.sqrt() - 3.;
    assert!((side[0].distance - expected).abs() < 0.01, "{side:?}");
}

#[test]
fn hits_follow_replaced_and_removed_file_annotations() {
    let mut doc = document();
    assert_eq!(
        only(&hits(&doc, 0, (125., 75.), 0.)),
        (Kind::Ink, Some(FILE_INK), None)
    );

    doc.set_layer(&[
        Edit::Add {
            page: 0,
            annotation: highlight(),
        },
        Edit::Replace {
            page: 0,
            object: FILE_INK,
            annotation: ink([0., 1., 0.], Point::new(20., 150.), Point::new(80., 150.)),
        },
    ])
    .unwrap();
    assert!(hits(&doc, 0, (125., 75.), 0.).is_empty());
    assert_eq!(
        only(&hits(&doc, 0, (50., 150.), 0.)),
        (Kind::Ink, Some(FILE_INK), Some(1))
    );

    doc.set_layer(&[Edit::Remove {
        page: 0,
        object: FILE_INK,
    }])
    .unwrap();
    assert!(hits(&doc, 0, (125., 75.), 0.).is_empty());
    assert!(hits(&doc, 0, (50., 150.), 0.).is_empty());
}

#[test]
fn hits_say_whether_the_point_is_in_the_marked_area() {
    let mut doc = document();
    doc.set_layer(&[Edit::Add {
        page: 0,
        annotation: markup(Kind::Underline, 50.),
    }])
    .unwrap();
    // On the word, 10 points above its line at y = 66.8.
    let word = hits(&doc, 0, (50., 56.8), 12.);
    assert_eq!(word.len(), 1);
    assert!(word[0].inside && word[0].distance > 9.);
    // As near the line, but below the quad.
    let below = hits(&doc, 0, (50., 72.), 12.);
    assert!(!below[0].inside);
    // Ink marks no area, even on its line.
    assert!(!hits(&doc, 0, (125., 75.), 0.)[0].inside);
}

#[test]
fn a_hit_tester_keeps_what_was_displayed_and_crosses_threads() {
    fn shared<T: Send + Sync + 'static>(_: &T) {}
    let mut doc = document();
    let before = doc.hit_tester();
    shared(&before);
    doc.set_layer(&[Edit::Remove {
        page: 0,
        object: FILE_INK,
    }])
    .unwrap();
    let after = doc.hit_tester();
    let at = Point::new(125., 75.);
    let found = std::thread::spawn(move || before.hits(0, at, 0.).len())
        .join()
        .unwrap();
    assert_eq!((found, after.hits(0, at, 0.).len()), (1, 0));
}

#[test]
fn hits_leave_out_what_the_renderer_leaves_out() {
    let mut doc = document();
    let unseen = Annotation {
        flags: flags::NO_VIEW,
        ..note(10., 150.)
    };
    doc.set_layer(&[Edit::Add {
        page: 0,
        annotation: unseen,
    }])
    .unwrap();
    assert!(hits(&doc, 0, (20., 160.), 0.).is_empty());
}

#[test]
fn a_layer_that_does_not_apply_changes_nothing() {
    let mut doc = document();
    let add = Edit::Add {
        page: 0,
        annotation: note(10., 150.),
    };
    doc.set_layer(std::slice::from_ref(&add)).unwrap();
    let area = doc.page_size(0).to_rect();
    let shown = doc.snapshot(0, area, 100).unwrap().pixels;
    let missing = Edit::Remove {
        page: 0,
        object: ObjectIdentifier::new(99, 0),
    };
    assert!(matches!(
        doc.set_layer(&[add, missing]),
        Err(EditError::NotOnPage { .. })
    ));
    assert_eq!(
        only(&hits(&doc, 0, (20., 160.), 0.)),
        (Kind::Text, None, Some(0))
    );
    assert_eq!(doc.snapshot(0, area, 100).unwrap().pixels, shown);
}

#[test]
fn hits_leave_out_file_annotations_the_renderer_does_not_draw() {
    // A highlight with quads but no appearance draws nothing.
    let objects = [
        "<< /Type /Catalog /Pages 2 0 R >>",
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Annots [4 0 R] >>",
        "<< /Type /Annot /Subtype /Highlight /Rect [20 120 100 140] /F 4 /QuadPoints [20 140 100 140 20 120 100 120] >>",
    ];
    let mut pdf = "%PDF-1.7\n".to_string();
    let mut xref = "xref\n0 5\n0000000000 65535 f \n".to_string();
    for (i, object) in objects.iter().enumerate() {
        xref.push_str(&format!("{:010} 00000 n \n", pdf.len()));
        pdf.push_str(&format!("{} 0 obj\n{object}\nendobj\n", i + 1));
    }
    pdf.push_str(&format!(
        "{xref}trailer\n<< /Size 5 /Root 1 0 R >>\nstartxref\n{}\n%%EOF\n",
        pdf.len()
    ));
    let mut doc = Document::new(pdf.into_bytes()).unwrap();
    let found = doc.annotations(0);
    assert_eq!(found.len(), 1);
    assert!(!found[0].has_appearance);
    assert!(hits(&doc, 0, (60., 70.), 0.).is_empty());
    // Once the layer draws it, it can be hit.
    doc.set_layer(&[Edit::Replace {
        page: 0,
        object: found[0].object,
        annotation: found[0].annotation.clone(),
    }])
    .unwrap();
    assert_eq!(
        only(&hits(&doc, 0, (60., 70.), 0.)),
        (Kind::Highlight, Some(found[0].object), Some(0))
    );
}

#[test]
fn annotations_two_pages_list_are_left_out_and_left_alone() {
    // Both pages list one note and one highlight, each with an appearance.
    let square = "1 1 0 rg 0 0 20 20 re f";
    let objects = [
        "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
        "<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >>".into(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Annots [5 0 R 6 0 R] >>".into(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Annots [5 0 R 6 0 R] >>".into(),
        "<< /Type /Annot /Subtype /Text /Rect [10 170 30 190] /F 4 /Contents (Shared) /AP << /N 7 0 R >> >>".into(),
        "<< /Type /Annot /Subtype /Highlight /Rect [20 120 100 140] /F 4 /QuadPoints [20 140 100 140 20 120 100 120] /AP << /N 7 0 R >> >>".into(),
        format!("<< /Type /XObject /Subtype /Form /BBox [0 0 20 20] /Length {} >>\nstream\n{square}\nendstream", square.len()),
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
    let original = pdf.into_bytes();
    let mut doc = Document::new(original.clone()).unwrap();
    for page in 0..2 {
        assert!(doc.annotations(page).is_empty());
        // From the top left: the note at (20, 20), the highlight at (60, 70).
        assert!(hits(&doc, page, (20., 20.), 0.).is_empty());
        assert!(hits(&doc, page, (60., 70.), 0.).is_empty());
    }
    let strokes: Vec<_> = (0..2)
        .map(|page| Edit::Add {
            page,
            annotation: ink([1., 0., 0.], Point::new(20., 150.), Point::new(80., 150.)),
        })
        .collect();
    doc.set_layer(&strokes).unwrap();
    // The shared ones still draw, with their own appearance.
    assert_eq!(at(&pixels(&doc, 0), 200, (20, 20)), [255, 255, 0, 255]);
    let saved = doc.save(&strokes, 0).unwrap();
    let update = &saved[original.len()..];
    let redefined = |n: u32| {
        let head = format!("\n{n} 0 obj");
        update.windows(head.len()).any(|w| w == head.as_bytes())
    };
    assert!(!redefined(5) && !redefined(6) && !redefined(7));
    let reopened = Document::new(saved).unwrap();
    for page in 0..2 {
        let found = reopened.annotations(page);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].annotation.kind, Kind::Ink);
        assert_eq!(
            at(&pixels(&reopened, page), 200, (20, 20)),
            [255, 255, 0, 255]
        );
    }
}

/// A PDF of `objects`, numbered from 1, with a classic cross-reference
/// table whose entry for each object `entry` may override.
fn build(objects: &[String], entry: impl Fn(usize) -> Option<&'static str>) -> Vec<u8> {
    let mut pdf = "%PDF-1.7\n".to_string();
    let mut xref = format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1);
    for (i, object) in objects.iter().enumerate() {
        match entry(i + 1) {
            Some(line) => xref.push_str(line),
            None => xref.push_str(&format!("{:010} 00000 n \n", pdf.len())),
        }
        pdf.push_str(&format!("{} 0 obj\n{object}\nendobj\n", i + 1));
    }
    pdf.push_str(&format!(
        "{xref}trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{}\n%%EOF\n",
        objects.len() + 1,
        pdf.len()
    ));
    pdf.into_bytes()
}

/// A note over the user-space rectangle at `x`, `y`, drawn by `form`.
fn file_note(x: u32, y: u32, form: usize) -> String {
    format!(
        "<< /Type /Annot /Subtype /Text /Rect [{x} {y} {} {}] /F 4 /AP << /N {form} 0 R >> >>",
        x + 20,
        y + 20
    )
}

fn form() -> String {
    let square = "0 0 1 rg 0 0 20 20 re f";
    format!(
        "<< /Type /XObject /Subtype /Form /BBox [0 0 20 20] /Length {} >>\nstream\n{square}\nendstream",
        square.len()
    )
}

#[test]
fn a_repair_only_an_edit_needs_changes_nothing_displayed() {
    // Page 0 lists notes 5 and 6, but the cross-reference table marks 6
    // free: hayro shows only 5. The catalog's metadata stream takes its
    // /Length from object 8, whose offset leads nowhere. Only writing reads
    // the metadata, and reading it has hayro rebuild the table, which
    // finds 6.
    let objects = [
        "<< /Type /Catalog /Pages 2 0 R /Metadata 7 0 R >>".to_string(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".into(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Annots [5 0 R 6 0 R] >>".into(),
        form(),
        file_note(20, 150, 4),
        file_note(120, 150, 4),
        "<< /Type /Metadata /Length 8 0 R >>\nstream\n<x/>\nendstream".into(),
        "4".into(),
    ];
    let bytes = build(&objects, |i| match i {
        6 => Some("0000000000 00001 f \n"),
        8 => Some("0000000003 00000 n \n"),
        _ => None,
    });
    let mut doc = Document::new(bytes).unwrap();
    let shown = pixels(&doc, 0);
    let add = [Edit::Add {
        page: 0,
        annotation: note(100., 100.),
    }];
    assert_eq!(doc.set_layer(&add), Err(EditError::Damaged));
    assert!(hits(&doc, 0, (130., 40.), 0.).is_empty());
    assert_eq!(
        only(&hits(&doc, 0, (30., 40.), 0.)),
        (Kind::Text, Some(ObjectIdentifier::new(5, 0)), None)
    );
    assert_eq!(pixels(&doc, 0), shown);
    assert_eq!(doc.edit_error(), Some(EditError::Damaged));
    assert_eq!(doc.save(&add, 0), Err(EditError::Damaged));
}

#[test]
fn a_file_repaired_to_display_it_takes_no_more_edits() {
    // Page 1's content has an offset that leads nowhere: drawing it has
    // hayro rebuild its reading of the file, which editing never needs to.
    let objects = [
        "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
        "<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >>".into(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] >>".into(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Contents 5 0 R >>".into(),
        "<< /Length 0 >>\nstream\n\nendstream".into(),
    ];
    let bytes = build(&objects, |i| (i == 5).then_some("0000000003 00000 n \n"));
    let mut doc = Document::new(bytes).unwrap();
    let add = [Edit::Add {
        page: 0,
        annotation: note(100., 100.),
    }];
    // `check` already refuses a file that refers to an entry leading nowhere;
    // either way, once drawing has repaired it, nothing edits it.
    let _ = doc.set_layer(&add);
    pixels(&doc, 1);
    assert_eq!(doc.edit_error(), Some(EditError::Damaged));
    assert_eq!(doc.set_layer(&add), Err(EditError::Damaged));
    assert_eq!(doc.save(&add, 0), Err(EditError::Damaged));
}

#[test]
fn a_replaced_annotation_listed_twice_moves_everywhere() {
    let objects = [
        "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".into(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Annots [4 0 R 4 0 R] >>".into(),
        file_note(20, 150, 5),
        form(),
    ];
    let mut doc = Document::new(build(&objects, |_| None)).unwrap();
    let object = ObjectIdentifier::new(4, 0);
    assert_eq!(hits(&doc, 0, (30., 40.), 0.).len(), 2);
    doc.set_layer(&[Edit::Replace {
        page: 0,
        object,
        annotation: note(100., 100.),
    }])
    .unwrap();
    assert!(hits(&doc, 0, (30., 40.), 0.).is_empty());
    let moved = hits(&doc, 0, (110., 110.), 0.);
    assert_eq!(moved.len(), 2);
    assert!(
        moved
            .iter()
            .all(|h| h.object == Some(object) && h.edit == Some(0))
    );
}

#[test]
fn a_layer_that_does_not_verify_changes_nothing() {
    // Page 1 starts at x = 2^29, where an f32 steps by 64: a note there
    // writes, but its appearance reads back zero wide, so the renderer
    // wouldn't draw it.
    let objects = [
        "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
        "<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >>".into(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] >>".into(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [536870912 0 536871112 200] >>".into(),
    ];
    let bytes = build(&objects, |_| None);
    let mut doc = Document::new(bytes.clone()).unwrap();
    let add = |page| Edit::Add {
        page,
        annotation: note(10., 150.),
    };
    doc.set_layer(&[add(0)]).unwrap();
    let area = doc.page_size(0).to_rect();
    let shown = doc.snapshot(0, area, 100).unwrap().pixels;

    // The writer writes this layer; reading it back is what refuses it.
    let source = hayro_interpret::hayro_syntax::Pdf::new(bytes).unwrap();
    let editable = hayro_edit::check(&source).unwrap();
    let layer = hayro_edit::Layer {
        edits: vec![
            add(0),
            Edit::Add {
                page: 1,
                annotation: Annotation {
                    rect: Rect::new(536_870_922., 10., 536_870_942., 30.),
                    ..note(0., 0.)
                },
            },
        ],
    };
    let len = source.data().as_ref().len();
    assert!(layer.write(&source, &editable, len, None).is_ok());
    assert_eq!(doc.set_layer(&[add(0), add(1)]), Err(EditError::Damaged));
    assert_eq!(doc.save(&[add(1)], 0), Err(EditError::Damaged));

    assert_eq!(
        only(&hits(&doc, 0, (20., 160.), 0.)),
        (Kind::Text, None, Some(0))
    );
    assert_eq!(doc.snapshot(0, area, 100).unwrap().pixels, shown);
    // Only that layer was refused.
    assert_eq!(doc.edit_error(), None);
}

/// `pages` 200 × 200 pages, the first listing note 5, whose table entry
/// misses it. Its appearance is object 11, which only the body has: reading
/// the note has hayro rebuild the table and find both.
fn missed_note(pages: usize) -> Vec<u8> {
    let kids: Vec<String> = (0..pages).map(|i| format!("{} 0 R", [3, 4][i])).collect();
    let objects = [
        "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
        format!(
            "<< /Type /Pages /Kids [{}] /Count {pages} >>",
            kids.join(" ")
        ),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Annots [5 0 R] >>".into(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] >>".into(),
        file_note(20, 150, 11),
        "<< >>".into(),
        "<< >>".into(),
        "<< >>".into(),
        "<< >>".into(),
        "<< >>".into(),
    ];
    let mut bytes = build(&objects, |i| (i == 5).then_some("0000000003 00000 n \n"));
    bytes.extend_from_slice(format!("11 0 obj\n{}\nendobj\n", form()).as_bytes());
    bytes
}

#[test]
fn a_layer_that_reads_back_only_by_repair_is_refused() {
    // Nothing displayed yet: drawing or hit-testing page 0 would have hayro
    // repair the opened file before any edit.
    let mut doc = Document::new(missed_note(1)).unwrap();
    let add = [Edit::Add {
        page: 0,
        annotation: note(100., 100.),
    }];
    assert_eq!(doc.set_layer(&add), Err(EditError::Damaged));
    assert_eq!(doc.save(&add, 0), Err(EditError::Damaged));
    let fresh = Document::new(missed_note(1)).unwrap();
    assert_eq!(pixels(&doc, 0), pixels(&fresh, 0));
    assert_eq!(
        hits(&doc, 0, (30., 40.), 0.),
        hits(&fresh, 0, (30., 40.), 0.)
    );
}

#[test]
fn a_layer_repaired_to_draw_it_takes_no_more_edits() {
    let mut doc = Document::new(missed_note(2)).unwrap();
    let add = [Edit::Add {
        page: 1,
        annotation: note(100., 100.),
    }];
    // Refused outright, or shown until drawing page 0 needs a repair.
    let _ = doc.set_layer(&add);
    pixels(&doc, 0);
    assert_eq!(doc.edit_error(), Some(EditError::Damaged));
    assert_eq!(doc.save(&add, 0), Err(EditError::Damaged));
}
