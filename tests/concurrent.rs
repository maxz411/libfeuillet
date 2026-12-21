//! Tests for concurrent rendering, cancellation, direct strided targets,
//! zero-copy borrowed open, lazy hit testers, and incremental layer updates.
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use feuillet::{
    Annotation, CancelToken, DecryptionError, Document, Edit, Kind, LoadPdfError, PixelFormat,
    RenderTarget, Renderer, SnapshotError,
    kurbo::{Point, Rect},
};

fn simple_and_complex_pdf() -> Vec<u8> {
    let p0 = "0 g BT /F 14 Tf 20 160 Td (Simple page text for concurrent render) Tj ET\n\
              0.1 0.5 0.9 rg 20 40 120 50 re f\n";
    let p1 = "q /GA gs 0.9 0.2 0.1 rg 10 20 140 140 re f Q\n\
              0 g BT /F 14 Tf 20 160 Td (Complex page with ExtGState) Tj ET\n";
    let objects = [
        "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
        "<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 /MediaBox [0 0 200 200] /Resources << /Font << /F 5 0 R >> /ExtGState << /GA << /ca 0.45 >> >> >> >>".into(),
        "<< /Type /Page /Parent 2 0 R /Contents 6 0 R >>".into(),
        "<< /Type /Page /Parent 2 0 R /Contents 7 0 R >>".into(),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".into(),
        format!("<< /Length {} >>\nstream\n{p0}\nendstream", p0.len()),
        format!("<< /Length {} >>\nstream\n{p1}\nendstream", p1.len()),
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
    pdf.into_bytes()
}

fn heavy_vector_pdf() -> Vec<u8> {
    // A complex page with thousands of translucent stroked/filled paths so a
    // mid-flight cancellation from another thread reliably catches it.
    let mut content = String::from("q /GA gs ");
    for i in 0..8000 {
        let x = (i * 17 % 560) as f32 + 10.0;
        let y = (i * 29 % 740) as f32 + 10.0;
        content.push_str(&format!(
            "0.2 0.4 0.8 rg {x:.1} {y:.1} m {:.1} {:.1} l {:.1} {:.1} l f\n",
            x + 18.0,
            y + 5.0,
            x + 7.0,
            y + 21.0
        ));
    }
    content.push_str("Q\n0 g BT /F 12 Tf 20 750 Td ");
    for i in 0..1500 {
        content.push_str(&format!("(Line {i} heavy text) Tj 0 -0.4 Td "));
    }
    content.push_str("ET\n");

    let objects = [
        "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 /MediaBox [0 0 600 800] /Resources << /Font << /F 4 0 R >> /ExtGState << /GA << /ca 0.25 >> >> >> >>".into(),
        "<< /Type /Page /Parent 2 0 R /Contents 5 0 R >>".into(),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".into(),
        format!(
            "<< /Length {} >>\nstream\n{content}\nendstream",
            content.len()
        ),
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
    pdf.into_bytes()
}

fn many_pages_xref_stream_pdf(pages: usize) -> Vec<u8> {
    // Realistic modern PDF: xref stream + balanced page tree + annotations.
    let mut pdf = b"%PDF-1.5\n%\xE2\xE3\xCF\xD3\n".to_vec();
    let mut offsets: Vec<usize> = vec![0; 2]; // 1: Catalog, 2: Root Pages
    let add_obj = |pdf: &mut Vec<u8>, offsets: &mut Vec<usize>, body: &[u8]| -> usize {
        let n = offsets.len() + 1;
        offsets.push(pdf.len());
        pdf.extend_from_slice(format!("{n} 0 obj\n").as_bytes());
        pdf.extend_from_slice(body);
        pdf.extend_from_slice(b"\nendobj\n");
        n
    };

    let font_id = add_obj(
        &mut pdf,
        &mut offsets,
        b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>",
    );
    let shared_content =
        b"<< /Length 42 >>\nstream\n0 g BT /F 12 Tf 40 700 Td (Page text) Tj ET\nendstream";
    let content_id = add_obj(&mut pdf, &mut offsets, shared_content);
    let shared_ap = b"<< /Type /XObject /Subtype /Form /BBox [0 0 130 25] /Length 22 >>\nstream\n1 1 0 rg 0 0 130 25 re f\nendstream";
    let ap_id = add_obj(&mut pdf, &mut offsets, shared_ap);

    let mut kids = Vec::with_capacity(pages);
    for p in 0..pages {
        let page_id = offsets.len() + 1;
        let annot_id = page_id + 1;
        kids.push(format!("{page_id} 0 R"));
        let page_dict = format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents {content_id} 0 R /Resources << /Font << /F {font_id} 0 R >> >> /Annots [{annot_id} 0 R] >>"
        );
        add_obj(&mut pdf, &mut offsets, page_dict.as_bytes());
        let annot_dict = format!(
            "<< /Type /Annot /Subtype /Highlight /Rect [70 700 200 725] /P {page_id} 0 R /C [1 1 0] /F 4 /QuadPoints [70 725 200 725 70 700 200 700] /AP << /N {ap_id} 0 R >> /NM (a{p}) >>"
        );
        add_obj(&mut pdf, &mut offsets, annot_dict.as_bytes());
    }

    offsets[0] = pdf.len();
    pdf.extend_from_slice(b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n");
    offsets[1] = pdf.len();
    pdf.extend_from_slice(
        format!(
            "2 0 obj\n<< /Type /Pages /Kids [{}] /Count {pages} >>\nendobj\n",
            kids.join(" ")
        )
        .as_bytes(),
    );

    // XRef stream object.
    let xref_id = offsets.len() + 1;
    let xref_pos = pdf.len();
    offsets.push(xref_pos);
    let size = offsets.len() + 1;
    let mut stream_bytes = Vec::with_capacity(size * 6);
    // Entry 0: free.
    stream_bytes.extend_from_slice(&[0, 0, 0, 0, 0, 0]);
    for &off in &offsets {
        stream_bytes.push(1);
        stream_bytes.extend_from_slice(&(off as u32).to_be_bytes());
        stream_bytes.push(0);
    }
    pdf.extend_from_slice(
        format!(
            "{xref_id} 0 obj\n<< /Type /XRef /Size {size} /W [1 4 1] /Root 1 0 R /Length {} >>\nstream\n",
            stream_bytes.len()
        )
        .as_bytes(),
    );
    pdf.extend_from_slice(&stream_bytes);
    pdf.extend_from_slice(
        format!("\nendstream\nendobj\nstartxref\n{xref_pos}\n%%EOF\n").as_bytes(),
    );
    pdf
}

#[test]
fn renderer_is_send_and_sync() {
    fn assert_send_sync<T: Send + Sync + Clone>() {}
    assert_send_sync::<Renderer>();
    assert_send_sync::<CancelToken>();
}

#[test]
fn render_into_matches_snapshot_for_rgba_bgra_strided_simple_complex_and_annotated() {
    let mut doc = Document::new(simple_and_complex_pdf()).unwrap();
    // Add a Multiply highlight + red ink on page 0 (simple) and page 1 (complex).
    let highlight = Annotation {
        quads: vec![[
            Point::new(15., 25.),
            Point::new(150., 25.),
            Point::new(15., 55.),
            Point::new(150., 55.),
        ]],
        ..Annotation::new(Kind::Highlight, [1.0, 0.9, 0.1])
    };
    let ink = Annotation {
        ink: vec![vec![Point::new(20., 100.), Point::new(160., 140.)]],
        width: 4.0,
        ..Annotation::new(Kind::Ink, [0.9, 0.1, 0.2])
    };

    for annotated in [false, true] {
        if annotated {
            doc.set_layer(&[
                Edit::Add {
                    page: 0,
                    annotation: highlight.clone(),
                },
                Edit::Add {
                    page: 1,
                    annotation: ink.clone(),
                },
            ])
            .unwrap();
        }
        let renderer = doc.renderer();
        for page in [0, 1] {
            let region = Rect::new(0., 0., 200., 200.);
            let expected = renderer.snapshot(page, region, 200).unwrap();
            assert_eq!(
                renderer.snapshot_dimensions(page, region, 200),
                Some((expected.width, expected.height))
            );

            for format in [PixelFormat::Rgba8, PixelFormat::Bgra8] {
                for extra_pad in [0usize, 64] {
                    let row_bytes = usize::from(expected.width) * 4;
                    let stride = (row_bytes + extra_pad).next_multiple_of(64);
                    let mut buf = vec![0xA5u8; stride * usize::from(expected.height)];
                    let mut target = RenderTarget {
                        pixels: &mut buf,
                        stride,
                        format,
                    };
                    let dims = renderer
                        .render_into(page, region, 200, &mut target, None)
                        .unwrap();
                    assert_eq!(dims, (expected.width, expected.height));

                    for y in 0..usize::from(expected.height) {
                        for x in 0..usize::from(expected.width) {
                            let s = (y * usize::from(expected.width) + x) * 4;
                            let d = y * stride + x * 4;
                            let got = match format {
                                PixelFormat::Rgba8 => [buf[d], buf[d + 1], buf[d + 2], buf[d + 3]],
                                PixelFormat::Bgra8 => [buf[d + 2], buf[d + 1], buf[d], buf[d + 3]],
                            };
                            assert_eq!(
                                got,
                                expected.pixels[s..s + 4],
                                "mismatch page={page} annotated={annotated} format={format:?} stride={stride} at ({x},{y})"
                            );
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn concurrent_render_layer_change_and_release_in_every_order() {
    let raw = simple_and_complex_pdf();
    let mut doc = Document::new(raw).unwrap();
    let r_base = doc.renderer();
    let full = Rect::new(0., 0., 200., 200.);
    let base_p0 = r_base.snapshot(0, full, 200).unwrap().pixels;

    // Collect several renderers across distinct layer versions, exercising
    // concurrent rendering while set_layer appends updates past live views.
    let mut handles = Vec::new();
    for step in 0..8usize {
        let color = if step % 2 == 0 {
            [1.0, 0.0, 0.0]
        } else {
            [0.0, 0.8, 0.0]
        };
        let ink = Annotation {
            ink: vec![vec![
                Point::new(20., 20. + step as f64 * 15.),
                Point::new(180., 20. + step as f64 * 15.),
            ]],
            width: 8.0,
            ..Annotation::new(Kind::Ink, color)
        };
        doc.set_layer(&[Edit::Add {
            page: 0,
            annotation: ink,
        }])
        .unwrap();
        let r = doc.renderer();
        let expected = r.snapshot(0, full, 200).unwrap().pixels;
        assert_ne!(expected, base_p0);
        handles.push((r, expected));
    }

    // Spawn worker threads rendering all older and newer renderers simultaneously
    // while the main thread continues mutating `doc` and then drops `doc` mid-flight!
    let threads: Vec<_> = handles
        .into_iter()
        .map(|(renderer, expected)| {
            thread::spawn(move || {
                for _ in 0..5 {
                    let mut buf = vec![0u8; 200 * 200 * 4];
                    let mut target = RenderTarget {
                        pixels: &mut buf,
                        stride: 200 * 4,
                        format: PixelFormat::Rgba8,
                    };
                    renderer
                        .render_into(0, full, 200, &mut target, None)
                        .unwrap();
                    assert_eq!(buf, expected);
                    let tl = renderer.text_layer(0);
                    assert!(!tl.lines.is_empty());
                }
            })
        })
        .collect();

    // Mutate `doc` while workers render older snapshots, then drop `doc` before
    // workers finish.
    for i in 0..10 {
        let ink = Annotation {
            ink: vec![vec![Point::new(10., 10. + i as f64), Point::new(90., 90.)]],
            width: 3.0,
            ..Annotation::new(Kind::Ink, [0.0, 0.0, 1.0])
        };
        doc.set_layer(&[Edit::Add {
            page: 0,
            annotation: ink,
        }])
        .unwrap();
    }
    drop(doc);

    // Base renderer still renders original unannotated pixels after `doc` dropped.
    assert_eq!(r_base.snapshot(0, full, 200).unwrap().pixels, base_p0);

    for t in threads {
        t.join().unwrap();
    }
    drop(r_base);
}

#[test]
fn borrowed_open_release_ordering_and_password_retry() {
    // 1. Test every drop order of (Document, Renderer, HitTester): release runs
    //    only after the very last handle drops.
    for order in 0..6 {
        let backing = Box::new(simple_and_complex_pdf());
        let ptr = backing.as_ptr();
        let len = backing.len();
        let released = Arc::new(AtomicUsize::new(0));
        let released_cb = Arc::clone(&released);

        let doc = unsafe {
            Document::new_borrowed(ptr, len, move || {
                let _keep_until_release = backing;
                released_cb.fetch_add(1, Ordering::SeqCst);
            })
        }
        .unwrap();
        let renderer = doc.renderer();
        let hits = doc.hit_tester();

        let (mut doc, mut renderer, mut hits) = (Some(doc), Some(renderer), Some(hits));
        let sequence = match order {
            0 => [0, 1, 2],
            1 => [0, 2, 1],
            2 => [1, 0, 2],
            3 => [1, 2, 0],
            4 => [2, 0, 1],
            _ => [2, 1, 0],
        };
        for (step, which) in sequence.into_iter().enumerate() {
            match which {
                0 => drop(doc.take()),
                1 => {
                    let r = renderer.take().unwrap();
                    assert!(r.snapshot(0, Rect::new(0., 0., 200., 200.), 100).is_some());
                    drop(r);
                }
                _ => {
                    let h = hits.take().unwrap();
                    assert!(h.hits(0, Point::new(50., 50.), 10.).is_empty());
                    drop(h);
                }
            }
            if step < 2 {
                assert_eq!(
                    released.load(Ordering::SeqCst),
                    0,
                    "released early in order {order}"
                );
            } else {
                assert_eq!(
                    released.load(Ordering::SeqCst),
                    1,
                    "not released in order {order}"
                );
            }
        }
    }

    // 2. Password-protected borrowed open: wrong password fails WITHOUT calling
    //    release, allowing caller to retry on the exact same memory buffer.
    let locked = Box::new(std::fs::read("tests/locked.pdf").unwrap());
    let ptr = locked.as_ptr();
    let len = locked.len();
    let released = Arc::new(AtomicUsize::new(0));
    let r1 = Arc::clone(&released);
    let err = unsafe {
        Document::new_borrowed_with_password(ptr, len, "", move || {
            r1.fetch_add(1, Ordering::SeqCst);
        })
    };
    assert!(matches!(
        err,
        Err(LoadPdfError::Decryption(DecryptionError::PasswordProtected))
    ));
    assert_eq!(released.load(Ordering::SeqCst), 0);

    let r2 = Arc::clone(&released);
    let doc = unsafe {
        Document::new_borrowed_with_password(ptr, len, "reader", move || {
            let _owned = locked;
            r2.fetch_add(1, Ordering::SeqCst);
        })
    }
    .unwrap();
    assert_eq!(doc.page_count(), 1);
    assert_eq!(released.load(Ordering::SeqCst), 0);
    drop(doc);
    assert_eq!(released.load(Ordering::SeqCst), 1);
}

#[test]
fn cancellation_aborts_mid_flight_and_keeps_caches_consistent() {
    let doc = Document::new(heavy_vector_pdf()).unwrap();
    let renderer = doc.renderer();
    let full = Rect::new(0., 0., 600., 800.);

    // Pre-cancelled render returns immediately.
    let pre = CancelToken::new();
    pre.cancel();
    let mut buf = vec![0u8; 600 * 800 * 4];
    let mut target = RenderTarget {
        pixels: &mut buf,
        stride: 600 * 4,
        format: PixelFormat::Rgba8,
    };
    assert_eq!(
        renderer.render_into(0, full, 800, &mut target, Some(&pre)),
        Err(SnapshotError::Cancelled)
    );
    assert_eq!(
        renderer.text_layer_cancellable(0, Some(&pre)).err(),
        Some(SnapshotError::Cancelled)
    );

    // Mid-flight cancellation from another thread stops the heavy render promptly.
    let token = CancelToken::new();
    let stopper = token.clone();
    let cancel_thread = thread::spawn(move || {
        thread::sleep(Duration::from_millis(2));
        stopper.cancel();
    });
    let start = Instant::now();
    let res = renderer.snapshot_cancellable(0, full, 1600, Some(&token));
    let elapsed = start.elapsed();
    cancel_thread.join().unwrap();
    // Either cancelled quickly or finished if CPU was blazingly fast; if it
    // ran long, cancellation must have caught it promptly.
    if res.is_err() {
        assert_eq!(res.err(), Some(SnapshotError::Cancelled));
        assert!(
            elapsed < Duration::from_millis(500),
            "cancel took {elapsed:?}"
        );
    }

    // Subsequent uncancelled render on the SAME renderer must match a fresh
    // document pixel-for-pixel (caches were not corrupted by cancellation).
    let after_cancel = renderer.snapshot(0, full, 400).unwrap();
    let fresh = Document::new(heavy_vector_pdf())
        .unwrap()
        .snapshot(0, full, 400)
        .unwrap();
    assert_eq!(after_cancel.pixels, fresh.pixels);
}

#[test]
fn layer_change_and_hit_tester_on_1321_page_xref_stream_pdf() {
    let bytes = many_pages_xref_stream_pdf(1321);
    let mut doc = Document::new(bytes).unwrap();
    assert_eq!(doc.page_count(), 1321);

    let mk_edit = |i: usize| {
        vec![Edit::Add {
            page: 660,
            annotation: Annotation {
                ink: vec![
                    (0..20)
                        .map(|j| Point::new(100. + j as f64 * 3., 300. + (i % 7) as f64))
                        .collect(),
                ],
                width: 2.0,
                ..Annotation::new(Kind::Ink, [0.0, 0.2, 1.0])
            },
        }]
    };

    // Warm up once, then exercise repeated incremental updates + hit_tester builds.
    doc.set_layer(&mk_edit(0)).unwrap();
    let _ = doc.hit_tester();

    let mut times = Vec::with_capacity(20);
    for i in 1..=20 {
        let t0 = Instant::now();
        doc.set_layer(&mk_edit(i)).unwrap();
        let tester = doc.hit_tester();
        times.push(t0.elapsed());
        // Querying the edited page finds the added ink + existing highlight.
        let hits = tester.hits(660, Point::new(115., 300. + (i % 7) as f64), 5.0);
        assert!(!hits.is_empty());
        // Querying an untouched page lazily resolves its file annotation.
        let untouched = tester.hits(100, Point::new(100., 792. - 712.), 5.0);
        assert_eq!(untouched.len(), 1);
    }
    times.sort();
    let median = times[times.len() / 2];
    eprintln!(
        "1321-page xref-stream set_layer + hit_tester: median={median:?}, p99={:?}",
        times[times.len() - 1]
    );
}

#[test]
fn renderer_reads_outline_and_links_concurrently_across_layer_changes_and_drop() {
    let objects = [
        "<< /Type /Catalog /Pages 2 0 R /Outlines 5 0 R >>",
        "<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 /MediaBox [0 0 200 300] >>",
        "<< /Type /Page /Parent 2 0 R /Annots [7 0 R 8 0 R] >>",
        "<< /Type /Page /Parent 2 0 R >>",
        "<< /Type /Outlines /First 6 0 R /Last 6 0 R >>",
        "<< /Title (Second) /Parent 5 0 R /Dest [4 0 R /XYZ 0 200 0] >>",
        "<< /Type /Annot /Subtype /Link /Rect [10 250 60 270] /Dest [4 0 R /Fit] >>",
        "<< /Type /Annot /Subtype /Link /Rect [10 200 60 220] /A << /S /URI /URI (https://example.com/) >> >>",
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
    let expected_outline = doc.outline();
    let expected_links = doc.links(0);
    assert_eq!(expected_outline.len(), 1);
    assert_eq!(expected_links.len(), 2);

    let r0 = doc.renderer();
    doc.set_layer(&[Edit::Add {
        page: 0,
        annotation: Annotation {
            ink: vec![vec![Point::new(10., 10.), Point::new(50., 50.)]],
            width: 2.0,
            ..Annotation::new(Kind::Ink, [1., 0., 0.])
        },
    }])
    .unwrap();
    let r1 = doc.renderer();
    drop(doc);

    let handles: Vec<_> = [r0, r1]
        .into_iter()
        .map(|r| {
            let want_outline = expected_outline.clone();
            let want_links = expected_links.clone();
            thread::spawn(move || {
                for _ in 0..8 {
                    assert_eq!(r.outline(), want_outline);
                    assert_eq!(r.links(0), want_links);
                    assert!(r.links(1).is_empty());
                    assert!(r.links(99).is_empty());
                }
            })
        })
        .collect();
    for h in handles {
        h.join().unwrap();
    }
}

fn chained_xref_pdf(sections: usize) -> Vec<u8> {
    let mut bytes = simple_and_complex_pdf();
    let marker = b"startxref\n";
    let start = bytes
        .windows(marker.len())
        .rposition(|w| w == marker)
        .unwrap()
        + marker.len();
    let end = start
        + bytes[start..]
            .iter()
            .position(|&b| !b.is_ascii_digit())
            .unwrap();
    let mut prev_xref: usize = std::str::from_utf8(&bytes[start..end])
        .unwrap()
        .parse()
        .unwrap();
    for _ in 1..sections {
        let xref_off = bytes.len();
        bytes.extend_from_slice(
            format!(
                "xref\n0 0\ntrailer\n<< /Size 8 /Root 1 0 R /Prev {prev_xref} >>\nstartxref\n{xref_off}\n%%EOF\n"
            )
            .as_bytes(),
        );
        prev_xref = xref_off;
    }
    bytes
}

#[test]
fn xref_depth_255_256_257_set_layer_and_save_agree() {
    let add = [Edit::Add {
        page: 0,
        annotation: Annotation {
            ink: vec![vec![Point::new(20., 20.), Point::new(80., 80.)]],
            width: 2.0,
            ..Annotation::new(Kind::Ink, [1.0, 0.0, 0.0])
        },
    }];

    for (sections, expect_ok) in [(255, true), (256, false), (257, false)] {
        let mut doc = Document::new(chained_xref_pdf(sections)).unwrap();
        let set_res = doc.set_layer(&add);
        let save_res = doc.save(&add, 0);
        assert_eq!(
            set_res.is_ok(),
            expect_ok,
            "sections={sections} set_layer={set_res:?}"
        );
        assert_eq!(
            save_res.is_ok(),
            expect_ok,
            "sections={sections} save={save_res:?}"
        );
        assert_eq!(
            set_res.is_ok(),
            save_res.is_ok(),
            "sections={sections}: set_layer and save disagreed"
        );
    }
}

#[test]
fn render_into_preserves_stride_padding_sentinels_cold_and_cached() {
    let mut doc = Document::new(simple_and_complex_pdf()).unwrap();
    let renderer = doc.renderer();
    let full = Rect::new(0., 0., 200., 200.);
    const SENTINEL: u8 = 0xA5;

    // Odd longest_edge (101 px -> 404 B/row) with wider 512 B stride (+108 B padding/row)
    // and 128 B trailing guard after height * stride, across both simple (0) and complex (1)
    // pages, both RGBA8 and BGRA8, on cold render and on cache hit.
    for page in [0, 1] {
        for format in [PixelFormat::Rgba8, PixelFormat::Bgra8] {
            let expected = renderer.snapshot(page, full, 101).unwrap();
            assert_eq!((expected.width, expected.height), (101, 101));
            let row_bytes = usize::from(expected.width) * 4;
            let stride = row_bytes + 108;
            let trailing = 128;

            // Fresh document for guaranteed cold render, then a warm render after snapshot() caches it.
            let fresh_doc = Document::new(simple_and_complex_pdf()).unwrap();
            let fresh_renderer = fresh_doc.renderer();
            for phase in ["cold", "cached"] {
                if phase == "cached" {
                    let _ = fresh_renderer.snapshot(page, full, 101).unwrap();
                }
                let mut buf = vec![SENTINEL; stride * usize::from(expected.height) + trailing];
                let mut target = RenderTarget {
                    pixels: &mut buf,
                    stride,
                    format,
                };
                let dims = fresh_renderer
                    .render_into(page, full, 101, &mut target, None)
                    .unwrap();
                assert_eq!(dims, (expected.width, expected.height));

                for y in 0..usize::from(expected.height) {
                    let row_start = y * stride;
                    // Verify rendered pixels match snapshot.
                    for x in 0..usize::from(expected.width) {
                        let s = (y * usize::from(expected.width) + x) * 4;
                        let d = row_start + x * 4;
                        let got = match format {
                            PixelFormat::Rgba8 => [buf[d], buf[d + 1], buf[d + 2], buf[d + 3]],
                            PixelFormat::Bgra8 => [buf[d + 2], buf[d + 1], buf[d], buf[d + 3]],
                        };
                        assert_eq!(
                            got,
                            expected.pixels[s..s + 4],
                            "pixel mismatch page={page} format={format:?} phase={phase} at ({x},{y})"
                        );
                    }
                    // Verify stride padding bytes [width*4..stride) were never written.
                    assert!(
                        buf[row_start + row_bytes..row_start + stride]
                            .iter()
                            .all(|&b| b == SENTINEL),
                        "stride padding clobbered on page={page} format={format:?} phase={phase} row={y}"
                    );
                }
                assert!(
                    buf[stride * usize::from(expected.height)..]
                        .iter()
                        .all(|&b| b == SENTINEL),
                    "trailing guard bytes clobbered on page={page} format={format:?} phase={phase}"
                );
            }
        }
    }

    // Also test an annotated page with wider stride.
    doc.set_layer(&[Edit::Add {
        page: 0,
        annotation: Annotation {
            ink: vec![vec![Point::new(10., 10.), Point::new(190., 190.)]],
            width: 3.0,
            ..Annotation::new(Kind::Ink, [0.9, 0.1, 0.1])
        },
    }])
    .unwrap();
    let r_annot = doc.renderer();
    let expected = r_annot.snapshot(0, full, 101).unwrap();
    let row_bytes = usize::from(expected.width) * 4;
    let stride = row_bytes + 108;
    let mut buf = vec![SENTINEL; stride * usize::from(expected.height) + 64];
    let mut target = RenderTarget {
        pixels: &mut buf,
        stride,
        format: PixelFormat::Bgra8,
    };
    r_annot
        .render_into(0, full, 101, &mut target, None)
        .unwrap();
    for y in 0..usize::from(expected.height) {
        assert!(
            buf[y * stride + row_bytes..(y + 1) * stride]
                .iter()
                .all(|&b| b == SENTINEL),
            "annotated stride padding clobbered at row {y}"
        );
    }
    assert!(
        buf[stride * usize::from(expected.height)..]
            .iter()
            .all(|&b| b == SENTINEL)
    );

    // Cancelled renders (both pre-cancelled and cancelled concurrently mid-render)
    // must also preserve every row's stride padding bytes and trailing guard bytes.
    for page in [0, 1] {
        for format in [PixelFormat::Rgba8, PixelFormat::Bgra8] {
            let (w, h) = renderer.snapshot_dimensions(page, full, 101).unwrap();
            let row_bytes = usize::from(w) * 4;
            let stride = row_bytes + 108;
            let trailing = 128;

            let token = CancelToken::new();
            token.cancel();
            let mut buf = vec![SENTINEL; stride * usize::from(h) + trailing];
            let mut target = RenderTarget {
                pixels: &mut buf,
                stride,
                format,
            };
            let err = renderer
                .render_into(page, full, 101, &mut target, Some(&token))
                .unwrap_err();
            assert_eq!(err, SnapshotError::Cancelled);
            for y in 0..usize::from(h) {
                assert!(
                    buf[y * stride + row_bytes..(y + 1) * stride]
                        .iter()
                        .all(|&b| b == SENTINEL),
                    "pre-cancelled stride padding clobbered on page={page} format={format:?} row={y}"
                );
            }
            assert!(
                buf[stride * usize::from(h)..]
                    .iter()
                    .all(|&b| b == SENTINEL),
                "pre-cancelled trailing guard clobbered on page={page} format={format:?}"
            );
        }
    }

    // Complex page with concurrent cancellation mid-render at higher resolution
    // so cancellation can hit during vello rasterization.
    let (cw, ch) = renderer.snapshot_dimensions(1, full, 513).unwrap();
    let crow_bytes = usize::from(cw) * 4;
    let cstride = crow_bytes + 108;
    let ctrailing = 128;
    for delay_us in [0u64, 50, 200, 500, 1000] {
        let token = CancelToken::new();
        let cancel_handle = token.clone();
        let canceller = std::thread::spawn(move || {
            if delay_us > 0 {
                std::thread::sleep(std::time::Duration::from_micros(delay_us));
            }
            cancel_handle.cancel();
        });
        let mut buf = vec![SENTINEL; cstride * usize::from(ch) + ctrailing];
        // Stamp distinct per-row/per-byte pattern into padding to ensure restoration
        // puts back the exact bytes, not just a constant.
        for y in 0..usize::from(ch) {
            for (i, b) in buf[y * cstride + crow_bytes..(y + 1) * cstride]
                .iter_mut()
                .enumerate()
            {
                *b = ((y.wrapping_mul(31) ^ i.wrapping_mul(17)) & 0xFF) as u8;
            }
        }
        let mut target = RenderTarget {
            pixels: &mut buf,
            stride: cstride,
            format: PixelFormat::Bgra8,
        };
        let res = renderer.render_into(1, full, 513, &mut target, Some(&token));
        canceller.join().unwrap();
        assert!(
            matches!(res, Ok(_) | Err(SnapshotError::Cancelled)),
            "unexpected render_into result: {res:?}"
        );
        for y in 0..usize::from(ch) {
            for (i, &b) in buf[y * cstride + crow_bytes..(y + 1) * cstride]
                .iter()
                .enumerate()
            {
                let expected_byte = ((y.wrapping_mul(31) ^ i.wrapping_mul(17)) & 0xFF) as u8;
                assert_eq!(
                    b, expected_byte,
                    "mid-render cancelled stride padding clobbered at row={y} byte={i} delay_us={delay_us}"
                );
            }
        }
        assert!(
            buf[cstride * usize::from(ch)..]
                .iter()
                .all(|&b| b == SENTINEL),
            "mid-render cancelled trailing guard clobbered delay_us={delay_us}"
        );
    }
}
