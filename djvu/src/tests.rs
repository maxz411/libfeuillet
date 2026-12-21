//! Clean-room end-to-end integration tests and deterministic hostile-input fuzz tests.
//!
//! Every fixture is synthesized in-memory directly from the public DjVu v3 Reference
//! specification using our test-only ZP/BZZ/JB2/IW44/IFF builders.

use crate::fixtures::*;
use crate::{
    Document, Error, FgLayer, Limits, LinkArea, PageInfo, RenderRegion, Rotation, TextZoneKind,
    reduced_size, render_region,
};

// ============================================================================
// End-to-end integration tests
// ============================================================================

#[test]
fn single_page_djvu_jb2_text_and_links() {
    // 64x48 page at 300 dpi with:
    // - Record 1 (direct lib+img): 4x4 solid square at bottom-left (8, 36) -> top-left (8, 8..12)
    // - Record 7 (matched copy of #0): at bottom-left (24, 36) -> top-left (24, 8..12)
    // - Record 4 (matched refinement of #0 into 4x4 hollow box): at bottom-left (40, 36) -> top-left (40, 8..12)
    // - Record 3 (non-lib symbol): 2x2 dot at bottom-left (8, 8) -> top-left (8, 38..40)
    // - Record 9 (comment)
    let solid4 = vec![1u8; 16];
    let hollow4 = vec![1, 1, 1, 1, 1, 0, 0, 1, 1, 0, 0, 1, 1, 1, 1, 1];
    let dot2 = vec![1u8; 4];

    let sjbz = build_sjbz(
        64,
        48,
        0,
        &[
            SyntheticBlit::Comment(b"clean-room test".to_vec()),
            SyntheticBlit::DirectLibImg {
                w: 4,
                h: 4,
                px: solid4.clone(),
                x: 8,
                y_bot: 36,
            },
            SyntheticBlit::MatchedCopy {
                match_idx: 0,
                x: 24,
                y_bot: 36,
            },
            SyntheticBlit::MatchedRefine {
                match_idx: 0,
                ref_w: 4,
                ref_h: 4,
                ref_px: solid4,
                w: 4,
                h: 4,
                px: hollow4,
                x: 40,
                y_bot: 36,
            },
            SyntheticBlit::DirectImgOnly {
                w: 2,
                h: 2,
                px: dot2,
                x: 8,
                y_bot: 8,
            },
        ],
    );

    let anta = chunk(
        b"ANTa",
        br##"(background #FFFFFF) (maparea "#1" "Page one" (rect 10 20 15 10))"##,
    );
    let txta = build_txt_chunk(false, 64, 48);

    let file = att_djvu(&form(
        b"DJVU",
        &[
            info_chunk(64, 48, 300, 22, Rotation::Rot0),
            sjbz,
            txta,
            anta,
        ],
    ));

    let doc = Document::open(file.as_slice()).unwrap();
    assert_eq!(doc.page_count(), 1);
    assert!(doc.outline().unwrap().is_none());
    let info = doc.page_info(0).unwrap();
    assert_eq!(info.display_size(), (64, 48));
    assert_eq!(info.dpi, 300);

    let page = doc.page(0).unwrap();
    let img = page.render(1).unwrap();
    assert_eq!((img.width, img.height), (64, 48));

    let px = |x: u32, y: u32| -> [u8; 4] {
        let i = ((y * img.width + x) * 4) as usize;
        [
            img.data[i],
            img.data[i + 1],
            img.data[i + 2],
            img.data[i + 3],
        ]
    };
    // Background pixel is white
    assert_eq!(px(0, 0), [255, 255, 255, 255]);
    // Record 1: top-left (8..12, 8..12) is black
    assert_eq!(px(9, 9), [0, 0, 0, 255]);
    assert_eq!(px(7, 9), [255, 255, 255, 255]);
    // Record 7 (copy): top-left (24..28, 8..12) is black
    assert_eq!(px(25, 9), [0, 0, 0, 255]);
    // Record 4 (hollow refinement): border (40, 8) is black, interior (41, 9) is white!
    assert_eq!(px(40, 8), [0, 0, 0, 255]);
    assert_eq!(px(41, 9), [255, 255, 255, 255]);
    // Record 3 (non-lib): bottom-left (8, 8) h=2 -> top-left y = 48 - (8 + 2) = 38
    assert_eq!(px(8, 38), [0, 0, 0, 255]);
    assert_eq!(px(9, 39), [0, 0, 0, 255]);

    // Verify hidden text coordinates (bottom-up y=50? Wait: page_h=48, let's check TXTa with valid y)
    let text = page.text().unwrap().unwrap();
    assert_eq!(text.text, "Hello world");
    let words = text.words();
    assert_eq!(words.len(), 2);
    assert_eq!(words[0].text, "Hello");
    assert_eq!(words[1].text, "world");
    assert_eq!(words[0].rect.x, 10);
    assert_eq!(words[1].rect.x, 50);

    // Verify links
    let links = page.links().unwrap();
    assert_eq!(links.len(), 1);
    assert_eq!(links[0].page_index, Some(0));
    // DjVu rect (10, 20, w=15, h=10) in bottom-up 48px -> top-left y = 48 - (20 + 10) = 18
    assert_eq!(
        links[0].area,
        LinkArea::Rect(crate::Rect::new(10, 18, 15, 10))
    );
}

#[test]
fn bundled_djvm_lazy_open_shared_djbz_navm_and_incl() {
    let solid4 = vec![1u8; 16];
    let dict_form = form(
        b"DJVI",
        &[
            build_djbz(&[(4, 4, solid4)]),
            chunk(
                b"ANTz",
                &encode_bzz(br##"(maparea "#2" "Shared jump" (rect 0 0 10 10))"##),
            ),
        ],
    );

    let p0_sjbz = build_sjbz(
        32,
        32,
        1,
        &[SyntheticBlit::MatchedCopy {
            match_idx: 0,
            x: 4,
            y_bot: 20,
        }],
    );
    let p0_form = form(
        b"DJVU",
        &[
            info_chunk(32, 32, 300, 22, Rotation::Rot0),
            chunk(b"INCL", b"shared.djbz"),
            p0_sjbz,
            build_txt_chunk(true, 32, 32),
        ],
    );

    // Page 1 has intentionally corrupted Sjbz to prove Document::open NEVER decodes pixels!
    let p1_form = form(
        b"DJVU",
        &[
            info_chunk(32, 32, 300, 22, Rotation::Rot0),
            chunk(b"INCL", b"shared.djbz"),
            chunk(b"Sjbz", &[0xFF, 0x00, 0xAB]),
        ],
    );

    let navm = build_navm(&[(1, "Part I", "#1"), (0, "Chapter 2", "#p2.djvu")]);

    let file = build_bundled_djvm(
        &[
            ("shared.djbz", false, dict_form),
            ("p1.djvu", true, p0_form),
            ("p2.djvu", true, p1_form),
        ],
        Some(navm),
    );

    // Document::open must succeed lazily without touching page 1's bad Sjbz.
    let doc = Document::open(file.as_slice()).unwrap();
    assert_eq!(doc.page_count(), 2);

    // Outline resolves both `#1` and `#p2.djvu`.
    let outline = doc.outline().unwrap().unwrap();
    assert_eq!(outline.len(), 1);
    assert_eq!(outline[0].title, "Part I");
    assert_eq!(outline[0].page_index, Some(0));
    assert_eq!(outline[0].children.len(), 1);
    assert_eq!(outline[0].children[0].title, "Chapter 2");
    assert_eq!(outline[0].children[0].page_index, Some(1));

    // Page 0 renders shared dictionary glyph at top-left (4..8, 8..12).
    let p0 = doc.page(0).unwrap();
    let img = p0.render(1).unwrap();
    let i = ((9 * 32 + 5) * 4) as usize;
    assert_eq!(&img.data[i..i + 4], &[0, 0, 0, 255]);

    // Page 0 inherits shared ANTz link via INCL.
    let links = p0.links().unwrap();
    assert_eq!(links.len(), 1);
    assert_eq!(links[0].page_index, Some(1));

    // Page 0 TXTz decodes cleanly.
    let txt = p0.text().unwrap().unwrap();
    assert_eq!(txt.text, "Hello world");

    // Thread-safety (`Send + Sync`) check: decode on multiple threads simultaneously.
    std::thread::scope(|s| {
        for _ in 0..4 {
            s.spawn(|| {
                let layers = doc.page(0).unwrap().decode_layers().unwrap();
                let rendered = layers.render(2).unwrap();
                assert_eq!((rendered.width, rendered.height), (16, 16));
            });
        }
    });
}

#[test]
fn progressive_color_and_grayscale_iw44_and_fgbz_compositing() {
    // 1. Progressive color BG44 (2 chunks: bright warm cream) + FG44 (dark blue) + Sjbz mask
    let bg_chunks = build_dc_iw44_chunks(
        b"BG44",
        32,
        32,
        false,
        Some(false), // Y = +96 -> ~224 (+ refinement -> ~240)
        Some(false), // Cb > 0
        Some(true),  // Cr < 0
        Some(true),  // 2nd progressive chunk refines Y upward!
    );
    let fg_chunks = build_dc_iw44_chunks(
        b"FG44",
        32,
        32,
        false,
        Some(true), // Y = -96 -> ~32 (dark)
        None,
        Some(false), // Cr = +96 -> reddish foreground!
        None,
    );
    let solid8 = vec![1u8; 64];
    let sjbz = build_sjbz(
        64,
        64,
        0,
        &[SyntheticBlit::DirectLibImg {
            w: 8,
            h: 8,
            px: solid8,
            x: 8,
            y_bot: 48,
        }],
    );

    let mut page_chunks = vec![info_chunk(64, 64, 300, 22, Rotation::Rot0), sjbz];
    page_chunks.extend(bg_chunks);
    page_chunks.extend(fg_chunks);

    let file = att_djvu(&form(b"DJVU", &page_chunks));
    let doc = Document::open(file.as_slice()).unwrap();
    let page = doc.page(0).unwrap();

    // Decode layers individually (caller-managed LRU pattern) and composite via free `render_region`.
    let mask = page.decode_mask().unwrap().unwrap();
    let bg = page.decode_background().unwrap().unwrap();
    let fg = page.decode_foreground().unwrap();
    assert!(bg.is_color());
    assert!(mask.approx_memory_bytes() > 0);
    assert!(bg.approx_memory_bytes() > 0);
    assert!(matches!(fg, FgLayer::Iw44(_)));

    let info = page.info();
    let (w, h) = reduced_size(info, 1).unwrap();
    let mut full = vec![0u8; (w * h * 4) as usize];
    render_region(
        info,
        Some(&mask),
        Some(&bg),
        &fg,
        RenderRegion::new(0, 0, w, h),
        1,
        &mut full,
    )
    .unwrap();

    // Background pixel (0, 0) should be bright (Y > 180)
    assert!(
        full[0] > 150 || full[1] > 180 || full[2] > 200,
        "bg pixel too dark: {:?}",
        &full[0..4]
    );
    // Foreground masked pixel at top-left (10, 10) should be reddish (R > G + 40)
    let fi = ((10 * 64 + 10) * 4) as usize;
    assert!(
        full[fi] > full[fi + 1] + 40,
        "fg pixel not reddish: {:?}",
        &full[fi..fi + 4]
    );

    // Check reduced-resolution rendering across all valid reductions 1..=12 + tile stitching!
    for red in [1u32, 2, 3, 4, 6, 8, 12] {
        let (rw, rh) = reduced_size(info, red).unwrap();
        let mut whole = vec![0u8; (rw * rh * 4) as usize];
        render_region(
            info,
            Some(&mask),
            Some(&bg),
            &fg,
            RenderRegion::new(0, 0, rw, rh),
            red,
            &mut whole,
        )
        .unwrap();

        let half_w = (rw / 2).max(1);
        let half_h = (rh / 2).max(1);
        let region = RenderRegion::new(rw - half_w, rh - half_h, half_w, half_h);
        let mut tile = vec![0u8; (half_w * half_h * 4) as usize];
        render_region(info, Some(&mask), Some(&bg), &fg, region, red, &mut tile).unwrap();

        for ty in 0..half_h {
            for tx in 0..half_w {
                let wi = (((region.y + ty) * rw + (region.x + tx)) * 4) as usize;
                let ti = ((ty * half_w + tx) * 4) as usize;
                for c in 0..4 {
                    assert!(
                        whole[wi + c].abs_diff(tile[ti + c]) <= 1,
                        "tile mismatch at red={red} ({tx},{ty}) ch={c}: whole={} tile={}",
                        whole[wi + c],
                        tile[ti + c]
                    );
                }
            }
        }
    }

    // 2. Grayscale IW44 (standalone FORM:BM44): verify bright vs dark polarity!
    let bright_gray = att_djvu(&form(
        b"BM44",
        &build_dc_iw44_chunks(b"BM44", 32, 32, true, Some(false), None, None, None),
    ));
    let dark_gray = att_djvu(&form(
        b"BM44",
        &build_dc_iw44_chunks(b"BM44", 32, 32, true, Some(true), None, None, None),
    ));
    let bright_doc = Document::open(bright_gray.as_slice()).unwrap();
    let bright_bg = bright_doc
        .page(0)
        .unwrap()
        .decode_background()
        .unwrap()
        .unwrap();
    assert!(!bright_bg.is_color());
    let bright_img = bright_doc.page(0).unwrap().render(1).unwrap();
    let dark_img = Document::open(dark_gray.as_slice())
        .unwrap()
        .page(0)
        .unwrap()
        .render(1)
        .unwrap();
    assert!(
        bright_img.data[0] > 200,
        "bright grayscale should be >200, got {}",
        bright_img.data[0]
    );
    assert!(
        dark_img.data[0] < 60,
        "dark grayscale should be <60, got {}",
        dark_img.data[0]
    );
    assert_eq!(bright_img.data[0], bright_img.data[1]);
    assert_eq!(bright_img.data[1], bright_img.data[2]);

    // 3. Multi-color indexed FGbz palette (red blit #0, green blit #1)
    let sq = vec![1u8; 16];
    let fgbz_sjbz = build_sjbz(
        32,
        32,
        0,
        &[
            SyntheticBlit::DirectLibImg {
                w: 4,
                h: 4,
                px: sq,
                x: 4,
                y_bot: 20,
            },
            SyntheticBlit::MatchedCopy {
                match_idx: 0,
                x: 16,
                y_bot: 20,
            },
        ],
    );
    let fgbz = build_fgbz(&[[220, 20, 20], [20, 200, 30]], Some(&[0, 1]));
    let fgbz_file = att_djvu(&form(
        b"DJVU",
        &[info_chunk(32, 32, 300, 22, Rotation::Rot0), fgbz_sjbz, fgbz],
    ));
    let fgbz_doc = Document::open(fgbz_file.as_slice()).unwrap();
    let fgbz_img = fgbz_doc.page(0).unwrap().render(1).unwrap();
    let p_red = ((9 * 32 + 5) * 4) as usize;
    let p_grn = ((9 * 32 + 17) * 4) as usize;
    assert_eq!(&fgbz_img.data[p_red..p_red + 4], &[220, 20, 20, 255]);
    assert_eq!(&fgbz_img.data[p_grn..p_grn + 4], &[20, 200, 30, 255]);
    // Also check reduction = 2 anti-aliased indexed FGbz path
    let fgbz_r2 = fgbz_doc.page(0).unwrap().render(2).unwrap();
    assert_eq!((fgbz_r2.width, fgbz_r2.height), (16, 16));
    let p_red2 = ((4 * 16 + 2) * 4) as usize;
    assert_eq!(&fgbz_r2.data[p_red2..p_red2 + 3], &[220, 20, 20]);
}

#[test]
fn all_four_rotations_pixels_tiles_text_and_links() {
    // Raw page: 40x20. Place a 4x4 black square at raw top-left (4..8, 2..6),
    // which in bottom-left raw coords is x=4, y_bot = 20 - 6 = 14.
    let sq = vec![1u8; 16];
    let sjbz = build_sjbz(
        40,
        20,
        0,
        &[SyntheticBlit::DirectLibImg {
            w: 4,
            h: 4,
            px: sq,
            x: 4,
            y_bot: 14,
        }],
    );

    // TXTa zone for the exact same raw bottom-left box (4, 14, w=4, h=4) — TXTa is unrotated (§8.3.5).
    let mut txta_raw = Vec::new();
    let word = b"X";
    txta_raw.extend_from_slice(&[0, 0, 1]);
    txta_raw.extend_from_slice(word);
    txta_raw.push(1);
    // Page zone (0, 0, 40, 20), 1 child
    txta_raw.push(1);
    for v in [0i32, 0, 40, 20, 0] {
        txta_raw.extend_from_slice(&((v + 0x8000) as u16).to_be_bytes());
    }
    txta_raw.extend_from_slice(&[0, 0, 1, 0, 0, 1]);
    // Word zone: first child of Page stacks downward from parent's upper-left (0, 20),
    // so dy = 2 gives top-left y = 2 (raw bottom-left y = 20 - (2 + 4) = 14).
    txta_raw.push(6);
    for v in [4i32, 2, 4, 4, 0] {
        txta_raw.extend_from_slice(&((v + 0x8000) as u16).to_be_bytes());
    }
    txta_raw.extend_from_slice(&[0, 0, 1, 0, 0, 0]);
    let txta = chunk(b"TXTa", &txta_raw);

    // Expected display (w, h) and display top-left (x, y) of the 4x4 square for each rotation:
    // Raw top-left square covers rx in [4..8), ry in [2..6) inside W=40, H=20.
    let cases = [
        (Rotation::Rot0, (40, 20), (4, 2)),
        // 90° CW: dx = H - 1 - ry -> [14..18), dy = rx -> [4..8)
        (Rotation::Rot90Cw, (20, 40), (14, 4)),
        // 180°: dx = W - 1 - rx -> [32..36), dy = H - 1 - ry -> [14..18)
        (Rotation::Rot180, (40, 20), (32, 14)),
        // 90° CCW: dx = ry -> [2..6), dy = W - 1 - rx -> [32..36)
        (Rotation::Rot90Ccw, (20, 40), (2, 32)),
    ];

    for (rot, (exp_w, exp_h), (exp_x, exp_y)) in cases {
        // ANTa maparea uses rotated bottom-left coordinates (§8.3.4.2.3).
        let bl_y = exp_h - (exp_y + 4);
        let anta = chunk(
            b"ANTa",
            format!("(maparea \"#1\" \"\" (rect {exp_x} {bl_y} 4 4))").as_bytes(),
        );
        let file = att_djvu(&form(
            b"DJVU",
            &[
                info_chunk(40, 20, 300, 22, rot),
                sjbz.clone(),
                txta.clone(),
                anta,
            ],
        ));
        let doc = Document::open(file.as_slice()).unwrap();
        let info = doc.page_info(0).unwrap();
        assert_eq!(
            info.display_size(),
            (exp_w, exp_h),
            "size mismatch for {rot:?}"
        );

        let page = doc.page(0).unwrap();
        let full = page.render(1).unwrap();
        assert_eq!((full.width, full.height), (exp_w, exp_h));

        // Verify the exact rotated 4x4 black square!
        let mut black_count = 0usize;
        for y in 0..exp_h {
            for x in 0..exp_w {
                let i = ((y * exp_w + x) * 4) as usize;
                let is_black = full.data[i] == 0;
                let in_box = x >= exp_x && x < exp_x + 4 && y >= exp_y && y < exp_y + 4;
                assert_eq!(is_black, in_box, "pixel ({x},{y}) wrong for {rot:?}");
                if is_black {
                    black_count += 1;
                }
            }
        }
        assert_eq!(black_count, 16);

        // Verify TXTa word box rotated to the exact same display box!
        let txt = page.text().unwrap().unwrap();
        assert_eq!(
            txt.words()[0].rect,
            crate::Rect::new(exp_x as i32, exp_y as i32, 4, 4),
            "text rect mismatch for {rot:?}"
        );

        // Verify ANTa link rectangle matches the exact display box!
        let links = page.links().unwrap();
        assert_eq!(
            links[0].area,
            LinkArea::Rect(crate::Rect::new(exp_x as i32, exp_y as i32, 4, 4)),
            "link rect mismatch for {rot:?}"
        );

        // Verify tile render_region matches full render bit-for-bit at reduction=2!
        let full2 = page.render(2).unwrap();
        let tile_region = RenderRegion::new(2, 2, full2.width - 4, full2.height - 4);
        let mut tile = vec![0u8; (tile_region.width * tile_region.height * 4) as usize];
        page.decode_layers()
            .unwrap()
            .render_region(tile_region, 2, &mut tile)
            .unwrap();
        for ty in 0..tile_region.height {
            for tx in 0..tile_region.width {
                let fi = (((tile_region.y + ty) * full2.width + (tile_region.x + tx)) * 4) as usize;
                let ti = ((ty * tile_region.width + tx) * 4) as usize;
                assert_eq!(
                    &full2.data[fi..fi + 4],
                    &tile[ti..ti + 4],
                    "tile mismatch for {rot:?}"
                );
            }
        }
    }
}

#[test]
fn error_paths_and_limits() {
    // 1. Indirect DIRM (bit 7 = 0) returns UnsupportedIndirectDocument
    let dirm_indirect = chunk(b"DIRM", &[0x01, 0x00, 0x01, 0x00, 0x00, 0x00]);
    let indirect_file = att_djvu(&form(b"DJVM", &[dirm_indirect]));
    assert!(matches!(
        Document::open(indirect_file.as_slice()),
        Err(Error::UnsupportedIndirectDocument)
    ));

    // 2. Legacy unsupported chunks (Smmr, BGjp, FGjp)
    for bad_id in [b"Smmr", b"BGjp", b"FGjp"] {
        let f = att_djvu(&form(
            b"DJVU",
            &[
                info_chunk(16, 16, 300, 22, Rotation::Rot0),
                chunk(bad_id, &[1, 2, 3, 4]),
            ],
        ));
        let doc = Document::open(f.as_slice()).unwrap();
        let page = doc.page(0).unwrap();
        let layer = match bad_id {
            b"Smmr" => page.decode_mask().map(|_| ()),
            b"BGjp" => page.decode_background().map(|_| ()),
            _ => page.decode_foreground().map(|_| ()),
        };
        assert!(
            matches!(layer, Err(Error::UnsupportedFormat(_))),
            "expected UnsupportedFormat for {:?}",
            String::from_utf8_lossy(bad_id)
        );
    }

    // 3. Cyclic INCL returns InvalidInclude (never infinite recursion)
    let a = form(b"DJVI", &[chunk(b"INCL", b"b.djbz")]);
    let b = form(b"DJVI", &[chunk(b"INCL", b"a.djbz")]);
    let p = form(
        b"DJVU",
        &[
            info_chunk(16, 16, 300, 22, Rotation::Rot0),
            chunk(b"INCL", b"a.djbz"),
        ],
    );
    let cyc = build_bundled_djvm(
        &[
            ("a.djbz", false, a),
            ("b.djbz", false, b),
            ("p.djvu", true, p),
        ],
        None,
    );
    let doc = Document::open(cyc.as_slice()).unwrap();
    assert!(matches!(
        doc.page(0).unwrap().decode_layers(),
        Err(Error::InvalidInclude(_))
    ));

    // 4. Limits enforcement (max_page_pixels)
    let f = att_djvu(&form(
        b"DJVU",
        &[info_chunk(1000, 1000, 300, 22, Rotation::Rot0)],
    ));
    let tight = Limits {
        max_page_pixels: 500_000,
        ..Limits::default()
    };
    assert!(matches!(
        Document::open_with_limits(f.as_slice(), tight),
        Err(Error::LimitExceeded(_))
    ));

    // 5. Invalid reduction & buffer too small
    let info = PageInfo {
        width: 32,
        height: 32,
        dpi: 300,
        gamma: 2.2,
        rotation: Rotation::Rot0,
        version: (0, 24),
    };
    assert!(matches!(
        reduced_size(info, 0),
        Err(Error::InvalidRenderRequest(_))
    ));
    assert!(matches!(
        reduced_size(info, 13),
        Err(Error::InvalidRenderRequest(_))
    ));
    let mut small = [0u8; 4];
    assert!(matches!(
        render_region(
            info,
            None,
            None,
            &FgLayer::SolidBlack,
            RenderRegion::new(0, 0, 4, 4),
            1,
            &mut small
        ),
        Err(Error::InvalidRenderRequest(_))
    ));
}

// ============================================================================
// Deterministic hostile-input / fuzz test suite (no panics, bounded memory)
// ============================================================================

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
    fn usize(&mut self, bound: usize) -> usize {
        if bound == 0 {
            0
        } else {
            (self.next() as usize) % bound
        }
    }
    fn byte(&mut self) -> u8 {
        self.next() as u8
    }
}

fn exercise_hostile_bytes(bytes: &[u8]) {
    let limits = Limits {
        max_page_pixels: 256 * 256,
        max_bzz_output: 64 * 1024,
        max_jb2_symbols: 1024,
        max_jb2_blits: 2048,
        max_incl_depth: 8,
        max_outline_entries: 256,
        max_text_zones: 1024,
        max_layer_bytes: 1 << 20,
        max_shared_dict_bytes: 1 << 20,
    };
    let Ok(doc) = Document::open_with_limits(bytes, limits) else {
        return;
    };
    let _ = doc.outline();
    for i in 0..doc.page_count().min(4) {
        let Ok(page) = doc.page(i) else {
            continue;
        };
        let _ = page.text();
        let _ = page.links();
        let _ = page.annotations();
        if let Ok(layers) = page.decode_layers() {
            let _ = layers.approx_memory_bytes();
            let _ = layers.render(1);
            let _ = layers.render(4);
        }
    }
}

#[test]
fn fuzz_hostile_inputs_never_panic() {
    let mut rng = Rng(0xDEAD_BEEF_CAFE_BABEu64);

    // Seed corpus: valid bundled DJVM with Djbz, Sjbz, BG44, FGbz, TXTz, ANTz, NAVM
    let sq = vec![1u8; 16];
    let dict = form(b"DJVI", &[build_djbz(&[(4, 4, sq.clone())])]);
    let mut p0_chunks = vec![
        info_chunk(32, 32, 300, 22, Rotation::Rot0),
        chunk(b"INCL", b"d.djbz"),
        build_sjbz(
            32,
            32,
            1,
            &[SyntheticBlit::MatchedCopy {
                match_idx: 0,
                x: 2,
                y_bot: 2,
            }],
        ),
        build_fgbz(&[[10, 20, 30], [40, 50, 60]], Some(&[1])),
        build_txt_chunk(true, 32, 32),
        chunk(
            b"ANTz",
            &encode_bzz(br##"(maparea "#1" "hi" (poly 0 0 10 0 10 10))"##),
        ),
    ];
    p0_chunks.extend(build_dc_iw44_chunks(
        b"BG44",
        32,
        32,
        false,
        Some(false),
        None,
        None,
        None,
    ));
    let seed = build_bundled_djvm(
        &[
            ("d.djbz", false, dict),
            ("p0.djvu", true, form(b"DJVU", &p0_chunks)),
        ],
        Some(build_navm(&[(0, "Top", "#1")])),
    );

    // 1. Mutated valid bundled DJVM (500 iterations: flips, truncations, bogus lengths)
    for _ in 0..500 {
        let mut buf = seed.clone();
        let mutations = 1 + rng.usize(6);
        for _ in 0..mutations {
            if buf.is_empty() {
                break;
            }
            match rng.usize(4) {
                0 => {
                    let pos = rng.usize(buf.len());
                    buf[pos] ^= 1 << rng.usize(8);
                }
                1 => {
                    let pos = rng.usize(buf.len());
                    buf[pos] = rng.byte();
                }
                2 => {
                    let new_len = rng.usize(buf.len());
                    buf.truncate(new_len);
                }
                _ => {
                    let pos = rng.usize(buf.len().saturating_sub(4).max(1));
                    if pos + 4 <= buf.len() {
                        let nasty: u32 = match rng.usize(3) {
                            0 => 0,
                            1 => u32::MAX,
                            _ => 0x7FFF_FFFF,
                        };
                        buf[pos..pos + 4].copy_from_slice(&nasty.to_be_bytes());
                    }
                }
            }
        }
        exercise_hostile_bytes(&buf);
    }

    // 2. Random adversarial payloads directly inside valid Sjbz, BG44, FGbz, TXTz, ANTz, NAVM
    for iter in 0..600 {
        let payload_len = rng.usize(128);
        let mut payload = vec![0u8; payload_len];
        for b in &mut payload {
            *b = rng.byte();
        }
        let target_id: &[u8; 4] = match iter % 6 {
            0 => b"Sjbz",
            1 => b"BG44",
            2 => b"FGbz",
            3 => b"TXTz",
            4 => b"ANTz",
            _ => b"TXTa",
        };
        let f = att_djvu(&form(
            b"DJVU",
            &[
                info_chunk(32, 32, 300, 22, Rotation::Rot0),
                chunk(target_id, &payload),
            ],
        ));
        exercise_hostile_bytes(&f);
    }

    // 3. Deeply nested S-expressions in ANTa and huge zone counts in TXTa
    let deep_sexpr = "(".repeat(2000) + "maparea" + &")".repeat(2000);
    let deep_anta = att_djvu(&form(
        b"DJVU",
        &[
            info_chunk(32, 32, 300, 22, Rotation::Rot0),
            chunk(b"ANTa", deep_sexpr.as_bytes()),
        ],
    ));
    exercise_hostile_bytes(&deep_anta);

    // 4. Completely random garbage buffers (200 iterations)
    for _ in 0..200 {
        let len = rng.usize(256);
        let buf: Vec<u8> = (0..len).map(|_| rng.byte()).collect();
        exercise_hostile_bytes(&buf);
    }

    // Check TextZoneKind variants exported cleanly
    assert_ne!(TextZoneKind::Page, TextZoneKind::Word);
}

// ============================================================================
// File-supplied sizes, counts, offsets and coordinates
// ============================================================================

/// A shared component `id` holding `chunks`, for [`build_bundled_djvm`].
fn shared(id: &str, chunks: &[Vec<u8>]) -> (String, Vec<u8>) {
    (id.to_string(), form(b"DJVI", chunks))
}

fn bundle(components: Vec<(String, bool, Vec<u8>)>) -> Vec<u8> {
    let parts: Vec<(&str, bool, Vec<u8>)> = components
        .iter()
        .map(|(id, page, f)| (id.as_str(), *page, f.clone()))
        .collect();
    build_bundled_djvm(&parts, None)
}

/// A 32x32 page that includes `incl` and draws glyph `glyph` of a `dict_len`-glyph
/// shared dictionary at (4, 4).
fn page_drawing_shared(incl: &str, dict_len: usize, glyph: usize) -> Vec<u8> {
    form(
        b"DJVU",
        &[
            info_chunk(32, 32, 300, 22, Rotation::Rot0),
            chunk(b"INCL", incl.as_bytes()),
            build_sjbz(
                32,
                32,
                dict_len,
                &[SyntheticBlit::MatchedCopy {
                    match_idx: glyph,
                    x: 4,
                    y_bot: 24,
                }],
            ),
        ],
    )
}

#[test]
fn a_component_included_twice_at_every_level_is_read_once() {
    // s0 includes s1 twice, s1 includes s2 twice, ...: 2^15 paths to the last one.
    let levels = 15;
    let mut components = Vec::new();
    for k in 0..levels {
        let (id, f) = if k + 1 < levels {
            let next = format!("s{}", k + 1);
            shared(
                &format!("s{k}"),
                &[
                    chunk(b"INCL", next.as_bytes()),
                    chunk(b"INCL", next.as_bytes()),
                ],
            )
        } else {
            shared(
                &format!("s{k}"),
                &[
                    build_djbz(&[(4, 4, vec![1; 16])]),
                    chunk(b"ANTa", br##"(maparea "#1" "" (rect 0 0 4 4))"##),
                ],
            )
        };
        components.push((id, false, f));
    }
    components.push(("p".into(), true, page_drawing_shared("s0", 1, 0)));
    let doc = Document::open(bundle(components)).unwrap();
    let page = doc.page(0).unwrap();
    assert_eq!(page.links().unwrap().len(), 1);
    assert!(page.decode_mask().unwrap().is_some());
}

#[test]
fn include_depth_errors_do_not_depend_on_render_order() {
    // s0 -> s1 -> ... -> s16 is one component deeper than the limit; s5 onwards is not.
    let depth = Limits::default().max_incl_depth + 1;
    let components = || {
        let mut components = Vec::new();
        for k in 0..depth {
            let chunks = if k + 1 < depth {
                vec![chunk(b"INCL", format!("s{}", k + 1).as_bytes())]
            } else {
                vec![build_djbz(&[(4, 4, vec![1; 16])])]
            };
            let (id, f) = shared(&format!("s{k}"), &chunks);
            components.push((id, false, f));
        }
        components.push(("deep".into(), true, page_drawing_shared("s0", 1, 0)));
        components.push(("shallow".into(), true, page_drawing_shared("s5", 1, 0)));
        bundle(components)
    };
    for order in [[0, 1], [1, 0]] {
        let doc = Document::open(components()).unwrap();
        for index in order {
            let mask = doc.page(index).unwrap().decode_mask();
            if index == 0 {
                assert!(
                    matches!(mask, Err(Error::LimitExceeded(_))),
                    "{order:?}: {mask:?}"
                );
            } else {
                assert!(mask.unwrap().is_some(), "{order:?}");
            }
        }
    }
}

#[test]
fn overlapping_directory_components_are_rejected() {
    let page = || form(b"DJVU", &[info_chunk(8, 8, 300, 22, Rotation::Rot0)]);
    let mut file = build_bundled_djvm(&[("a", true, page()), ("b", true, page())], None);
    // Offsets follow "AT&T", the FORM header, "DJVM", the DIRM header, its flags
    // and its count: point the second component at the first.
    let at = 4 + 8 + 4 + 8 + 1 + 2;
    let first: [u8; 4] = file[at..at + 4].try_into().unwrap();
    file[at + 4..at + 8].copy_from_slice(&first);
    assert!(matches!(
        Document::open(file),
        Err(Error::InvalidDirectory(_))
    ));
}

/// A zone record: kind, dx, dy, w, h, text offset, text length, children.
type ZoneRecord = (u8, i32, i32, i32, i32, i32, u32, u32);

/// A `TXTa` of `text` whose zones are `zones`, in file order.
fn txta(text: &str, zones: &[ZoneRecord]) -> Vec<u8> {
    let three = |v: u32| [(v >> 16) as u8, (v >> 8) as u8, v as u8];
    let mut raw = three(text.len() as u32).to_vec();
    raw.extend_from_slice(text.as_bytes());
    raw.push(1);
    for &(kind, dx, dy, w, h, off, len, children) in zones {
        raw.push(kind);
        for v in [dx, dy, w, h, off] {
            raw.extend_from_slice(&((v + 0x8000) as u16).to_be_bytes());
        }
        raw.extend_from_slice(&three(len));
        raw.extend_from_slice(&three(children));
    }
    chunk(b"TXTa", &raw)
}

fn page_with_text(rotation: Rotation, txt: Vec<u8>) -> Vec<u8> {
    att_djvu(&form(
        b"DJVU",
        &[info_chunk(100, 100, 300, 22, rotation), txt],
    ))
}

#[test]
fn text_zones_cannot_point_back_into_earlier_text() {
    let text = "a".repeat(1000);
    let words = 2000;
    let mut zones = vec![
        (1, 0, 0, 100, 100, 0, 1000, 1),
        (5, 0, 0, 100, 10, 0, 1000, words),
    ];
    // Every word claims the whole text again, from 1000 bytes back.
    zones.extend((0..words).map(|_| (6u8, 0, 0, 1, 1, -1000, 1000, 0)));
    let doc = Document::open(page_with_text(Rotation::Rot0, txta(&text, &zones))).unwrap();
    let page_text = doc.page(0).unwrap().text().unwrap().unwrap();
    let line = &page_text.root.as_ref().unwrap().children[0];
    let mut end = line.text_range.start;
    for word in &line.children {
        assert!(word.text_range.start >= end && word.text_range.end <= line.text_range.end);
        end = word.text_range.end;
    }
}

#[test]
fn text_coordinates_that_saturate_do_not_overflow() {
    // Each word moves 32767 right and 32768 down from the last: the boxes run off
    // both ends of `i32`.
    let words = 70_000;
    let mut zones = vec![
        (1, 0, 0, 100, 100, 0, 1, 1),
        (5, 0, 0, 100, 10, 0, 1, words),
    ];
    zones.extend((0..words).map(|_| (6u8, 32767, -32768, 32767, 32767, 0, 0, 0)));
    for rotation in [
        Rotation::Rot0,
        Rotation::Rot90Cw,
        Rotation::Rot180,
        Rotation::Rot90Ccw,
    ] {
        let doc = Document::open(page_with_text(rotation, txta("a", &zones))).unwrap();
        assert!(doc.page(0).unwrap().text().unwrap().is_some());
    }
}

/// A page of `info` size whose `Sjbz` canvas is `canvas` and draws `blits`.
fn jb2_page(info: u16, canvas: usize, blits: &[SyntheticBlit]) -> Vec<u8> {
    att_djvu(&form(
        b"DJVU",
        &[
            info_chunk(info, info, 300, 22, Rotation::Rot0),
            build_sjbz(canvas, canvas, 0, blits),
        ],
    ))
}

#[test]
fn distinct_shapes_may_cover_the_page_many_times() {
    // A dozen strokes across the whole page, each its own shape: twelve page areas of
    // rectangles, all of them drawn.
    let n = 1024;
    let strokes: Vec<_> = (0..12)
        .map(|k| {
            let mut px = vec![0; n * n];
            for i in 0..n {
                px[i * n + (i + k) % n] = 1;
            }
            SyntheticBlit::DirectImgOnly {
                w: n,
                h: n,
                px,
                x: 0,
                y_bot: 0,
            }
        })
        .collect();
    let doc = Document::open(jb2_page(1024, 1024, &strokes)).unwrap();
    assert!(doc.page(0).unwrap().decode_mask().unwrap().is_some());
}

#[test]
fn copies_of_a_symbol_are_bounded_on_the_canvas_drawn() {
    // A 1024x1024 page may take copies covering 16 times its 2^20 pixels. Its `Sjbz`
    // canvas is far smaller, but copies are drawn, and charged, on the whole page: these
    // have their top left at the page's.
    let copies = |n| {
        let mut blits = vec![SyntheticBlit::DirectLibImg {
            w: 1024,
            h: 1024,
            px: vec![1; 1024 * 1024],
            x: 0,
            y_bot: 16 - 1024,
        }];
        blits.extend((0..n).map(|_| SyntheticBlit::MatchedCopy {
            match_idx: 0,
            x: 0,
            y_bot: 16 - 1024,
        }));
        blits
    };
    let doc = Document::open(jb2_page(1024, 16, &copies(15))).unwrap();
    let mask = doc.page(0).unwrap().decode_mask();
    assert!(mask.is_ok(), "{mask:?}");
    let doc = Document::open(jb2_page(1024, 16, &copies(17))).unwrap();
    assert!(matches!(
        doc.page(0).unwrap().decode_mask(),
        Err(Error::LimitExceeded(_))
    ));
}

#[test]
fn jb2_positions_walking_past_i32_stay_in_range() {
    // Each new line starts 262000 rows below the last, past `i32::MIN` after 8200.
    let mut blits = vec![SyntheticBlit::DirectLibImg {
        w: 4,
        h: 4,
        px: vec![1; 16],
        x: 0,
        y_bot: 0,
    }];
    blits.extend((1..9000).map(|k: i32| SyntheticBlit::MatchedCopy {
        match_idx: 0,
        x: 0,
        y_bot: k.wrapping_mul(-262_000),
    }));
    let doc = Document::open(att_djvu(&form(
        b"DJVU",
        &[
            info_chunk(32, 32, 300, 22, Rotation::Rot0),
            build_sjbz(32, 32, 0, &blits),
        ],
    )))
    .unwrap();
    let page = doc.page(0).unwrap();
    assert!(page.decode_mask().unwrap().is_some());
    page.render(1).unwrap();
}

#[test]
fn a_child_dictionary_inherits_only_the_prefix_it_declares() {
    let solid = |n: usize| vec![1u8; n * n];
    // The parent has a 4x4 and a 2x2 glyph; the child keeps the first and adds a 1x1.
    let parent = shared(
        "parent",
        &[build_djbz(&[(4, 4, solid(4)), (2, 2, solid(2))])],
    );
    let child = shared(
        "child",
        &[
            chunk(b"INCL", b"parent"),
            build_child_djbz(1, &[(1, 1, solid(1))]),
        ],
    );
    let file = bundle(vec![
        (parent.0, false, parent.1),
        (child.0, false, child.1),
        ("p".into(), true, page_drawing_shared("child", 2, 1)),
    ]);
    let img = Document::open(file)
        .unwrap()
        .page(0)
        .unwrap()
        .render(1)
        .unwrap();
    let ink = |x: usize, y: usize| img.data[(y * 32 + x) * 4] == 0;
    // Glyph 1 is the child's own 1x1, not the parent's 2x2, with its top left at (4, 4).
    assert!(ink(4, 4));
    assert!(!ink(5, 4) && !ink(4, 5) && !ink(5, 5));
}

#[test]
fn image_memory_is_charged_as_it_is_allocated() {
    // A 10000x10000 map coding one coefficient per block takes some 28 MB, though a
    // dense image that size could take 225 MB.
    let mut chunks = vec![info_chunk(10_000, 10_000, 300, 22, Rotation::Rot0)];
    chunks.extend(build_dc_iw44_chunks(
        b"BG44",
        10_000,
        10_000,
        true,
        Some(false),
        None,
        None,
        None,
    ));
    let file = att_djvu(&form(b"DJVU", &chunks));
    let limits = |mb: u64| Limits {
        max_layer_bytes: mb << 20,
        ..Limits::default()
    };
    let doc = Document::open_with_limits(file.clone(), limits(64)).unwrap();
    assert!(
        doc.page(0)
            .unwrap()
            .decode_layers()
            .unwrap()
            .background
            .is_some()
    );
    // Every way to the background is held to the limit.
    let doc = Document::open_with_limits(file, limits(16)).unwrap();
    let page = doc.page(0).unwrap();
    assert!(matches!(
        page.decode_background(),
        Err(Error::LimitExceeded(_))
    ));
    assert!(matches!(page.decode_layers(), Err(Error::LimitExceeded(_))));
}

#[test]
fn image_layers_share_one_memory_budget() {
    let page = |mask: bool| {
        let mut chunks = vec![info_chunk(640, 640, 300, 22, Rotation::Rot0)];
        if mask {
            chunks.push(build_sjbz(640, 640, 0, &[]));
        }
        for id in [b"BG44", b"FG44"] {
            chunks.extend(build_dc_iw44_chunks(
                id, 640, 640, false, None, None, None, None,
            ));
        }
        att_djvu(&form(b"DJVU", &chunks))
    };
    // Each layer's block tables take 20 * 20 * 3 * 256 = 307200 bytes.
    let limits = Limits {
        max_layer_bytes: 400_000,
        ..Limits::default()
    };
    let doc = Document::open_with_limits(page(true), limits).unwrap();
    let with_mask = doc.page(0).unwrap();
    assert!(with_mask.decode_background().is_ok());
    assert!(with_mask.decode_foreground().is_ok());
    assert!(matches!(
        with_mask.decode_layers(),
        Err(Error::LimitExceeded(_))
    ));
    // Without a mask the foreground never shows, so it isn't decoded or counted.
    let doc = Document::open_with_limits(page(false), limits).unwrap();
    let layers = doc.page(0).unwrap().decode_layers().unwrap();
    assert!(matches!(layers.foreground, FgLayer::SolidBlack));
}

#[test]
fn bookmarks_to_unknown_pages_resolve_to_nothing() {
    let page = || form(b"DJVU", &[info_chunk(8, 8, 300, 22, Rotation::Rot0)]);
    let navm = build_navm(&[(0, "Gone", "#missing.djvu"), (0, "Here", "#b")]);
    let file = build_bundled_djvm(&[("a", true, page()), ("b", true, page())], Some(navm));
    let outline = Document::open(file).unwrap().outline().unwrap().unwrap();
    assert_eq!(outline[0].page_index, None);
    assert_eq!(outline[1].page_index, Some(1));
}

#[test]
fn child_dictionaries_share_what_they_inherit() {
    let big = |k: usize| {
        (
            256,
            256,
            (0..256 * 256)
                .map(|i| u8::from((i + k).is_multiple_of(3)))
                .collect(),
        )
    };
    let parent = shared("parent", &[build_djbz(&[big(0), big(1), big(2), big(3)])]);
    let child = shared(
        "child",
        &[
            chunk(b"INCL", b"parent"),
            build_child_djbz(4, &[(2, 2, vec![1; 4])]),
        ],
    );
    // A page with its own dictionary on top of the child's.
    let page = form(
        b"DJVU",
        &[
            info_chunk(32, 32, 300, 22, Rotation::Rot0),
            chunk(b"INCL", b"child"),
            build_child_djbz(5, &[big(4)]),
            build_sjbz(
                32,
                32,
                6,
                &[SyntheticBlit::MatchedCopy {
                    match_idx: 4,
                    x: 4,
                    y_bot: 24,
                }],
            ),
        ],
    );
    let doc = Document::open(bundle(vec![
        (parent.0, false, parent.1),
        (child.0, false, child.1),
        ("p".into(), true, page),
    ]))
    .unwrap();
    // Four 256x256 shapes take 32 KiB; the child holds only its own 2x2 one.
    let parent = doc.shared_dict(0).unwrap().unwrap();
    let child = doc.shared_dict(1).unwrap().unwrap();
    assert!(parent.own_bytes() >= 4 * 8192);
    assert!(child.own_bytes() < 64, "{}", child.own_bytes());
    assert_eq!(child.len(), 5);
    // The page's mask counts the dictionary only it holds, not the shared ones.
    let mask = doc.page(0).unwrap().decode_mask().unwrap().unwrap();
    let bytes = mask.approx_memory_bytes();
    assert!((8192..2 * 8192).contains(&bytes), "{bytes}");
}

#[test]
fn a_page_has_at_most_one_dictionary_of_its_own() {
    let djbz = || build_djbz(&[(4, 4, vec![1; 16])]);
    let doc = Document::open(att_djvu(&form(
        b"DJVU",
        &[
            info_chunk(32, 32, 300, 22, Rotation::Rot0),
            djbz(),
            djbz(),
            build_sjbz(32, 32, 1, &[]),
        ],
    )))
    .unwrap();
    assert!(matches!(
        doc.page(0).unwrap().decode_mask(),
        Err(Error::InvalidJb2(_))
    ));
}

#[test]
fn shared_dictionaries_no_page_uses_make_way_for_new_ones() {
    // Two shared dictionaries of four 256x256 shapes, over 32 KiB each, and room for one.
    let big = |k: usize| {
        let px = (0..256 * 256)
            .map(|i| u8::from((i + k).is_multiple_of(3)))
            .collect();
        (256, 256, px)
    };
    let file = bundle(vec![
        (
            "d0".into(),
            false,
            form(b"DJVI", &[build_djbz(&[big(0), big(1), big(2), big(0)])]),
        ),
        (
            "d1".into(),
            false,
            form(b"DJVI", &[build_djbz(&[big(1), big(2), big(0), big(1)])]),
        ),
        ("a".into(), true, page_drawing_shared("d0", 4, 0)),
        ("b".into(), true, page_drawing_shared("d1", 4, 0)),
    ]);
    let limits = Limits {
        max_shared_dict_bytes: 40_000,
        ..Limits::default()
    };
    let doc = Document::open_with_limits(file, limits).unwrap();
    let mask = |page: usize| doc.page(page).unwrap().decode_mask().unwrap().unwrap();
    drop(mask(0));
    let one = doc.shared_dict_bytes();
    assert!(one > 32_768);
    // Nothing uses the first any more: it goes, and the second takes its place.
    let held = mask(1);
    assert_eq!(doc.shared_dict_bytes(), one);
    // The second is in use, so it stays though both are now past the budget.
    let again = mask(0);
    assert_eq!(doc.shared_dict_bytes(), 2 * one);
    let ink = |m: &crate::Jb2Mask| {
        m.rasterize_region_bits(0, 0, 32, 32)
            .1
            .iter()
            .any(|&w| w != 0)
    };
    assert!(ink(&held) && ink(&again));
}

#[test]
fn layers_may_come_from_included_components() {
    let background = build_dc_iw44_chunks(b"BG44", 32, 32, true, Some(true), None, None, None);
    let looping = form(b"DJVI", &[chunk(b"INCL", b"loop")]);
    let file = bundle(vec![
        ("bg".into(), false, form(b"DJVI", &background)),
        ("loop".into(), false, looping),
        (
            "p".into(),
            true,
            form(
                b"DJVU",
                &[
                    info_chunk(32, 32, 300, 22, Rotation::Rot0),
                    chunk(b"INCL", b"bg"),
                ],
            ),
        ),
        (
            "q".into(),
            true,
            form(
                b"DJVU",
                &[
                    info_chunk(32, 32, 300, 22, Rotation::Rot0),
                    chunk(b"INCL", b"loop"),
                ],
            ),
        ),
    ]);
    let doc = Document::open(file).unwrap();
    let page = doc.page(0).unwrap();
    assert!(page.has_image().unwrap());
    // The included dark background, not white paper.
    let img = page.render(1).unwrap();
    assert!(img.data[0] < 128);
    // A component including itself is an error, not a hang.
    assert!(matches!(
        doc.page(1).unwrap().decode_background(),
        Err(Error::InvalidInclude(_))
    ));
}
