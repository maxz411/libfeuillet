//! Benchmark AppendArena + hayro Pdf::new across 1 MB, 50 MB, and 1 GB base PDFs.
//! cargo run --release --example arena_bench

use std::io::Write as _;
use std::time::{Duration, Instant};

use feuillet::AppendArena;
use hayro_interpret::hayro_syntax::Pdf;

const ITERATIONS: usize = 100;
const BASELINE_ITERATIONS: usize = 5;

struct SyntheticPdf {
    bytes: Vec<u8>,
    base_xref_offset: usize,
}

/// Synthesizes a valid 1-page PDF padded with one large stream to reach `target_bytes`.
fn make_synthetic_pdf(target_bytes: usize) -> SyntheticPdf {
    // Reserve slightly above target so we avoid reallocating during construction.
    let mut out = Vec::with_capacity(target_bytes + 4096);
    out.extend_from_slice(b"%PDF-1.4\n%\xE2\xE3\xCF\xD3\n");

    let off1 = out.len();
    out.extend_from_slice(b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n");

    let off2 = out.len();
    out.extend_from_slice(b"2 0 obj\n<< /Type /Pages /Kids [3 0 R] /Count 1 >>\nendobj\n");

    let off3 = out.len();
    out.extend_from_slice(
        b"3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents 4 0 R >>\nendobj\n",
    );

    let off4 = out.len();
    let base_stream = b"0 0 m 100 100 l S\n";
    let _ = write!(
        out,
        "4 0 obj\n<< /Length {} >>\nstream\n",
        base_stream.len()
    );
    out.extend_from_slice(base_stream);
    out.extend_from_slice(b"endstream\nendobj\n");

    // Object 5: large opaque stream to pad the PDF to `target_bytes`.
    let off5 = out.len();
    let overhead_estimate = 512;
    let pad_len = target_bytes.saturating_sub(out.len() + overhead_estimate);
    let _ = write!(out, "5 0 obj\n<< /Length {pad_len} >>\nstream\n");
    // Fill with non-zero bytes so the OS actually backs the pages in RAM.
    let new_len = out.len() + pad_len;
    out.resize(new_len, b'P');
    out.extend_from_slice(b"\nendstream\nendobj\n");

    let base_xref_offset = out.len();
    let _ = write!(
        out,
        "xref\n\
         0 6\n\
         0000000000 65535 f \n\
         {off1:010} 00000 n \n\
         {off2:010} 00000 n \n\
         {off3:010} 00000 n \n\
         {off4:010} 00000 n \n\
         {off5:010} 00000 n \n\
         trailer\n\
         << /Size 6 /Root 1 0 R >>\n\
         startxref\n\
         {base_xref_offset}\n\
         %%EOF\n"
    );

    SyntheticPdf {
        bytes: out,
        base_xref_offset,
    }
}

/// Builds a tiny classic incremental update superseding page 3 and content stream 4
/// at absolute byte offset `offset`, pointing `/Prev` directly at `base_xref_offset`.
fn build_incremental_update(offset: usize, base_xref_offset: usize, step: usize) -> Vec<u8> {
    let mut update = Vec::with_capacity(512);

    let obj3_off = offset + update.len();
    let width = 612 + (step % 100);
    let _ = write!(
        update,
        "3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 {width} 792] /Contents 4 0 R >>\nendobj\n"
    );

    let obj4_off = offset + update.len();
    let content = format!("q 1 0 0 RG 2 w 10 10 m {} {} l S Q\n", 20 + step, 30 + step);
    let _ = write!(
        update,
        "4 0 obj\n<< /Length {} >>\nstream\n{content}endstream\nendobj\n",
        content.len()
    );

    let xref_off = offset + update.len();
    let _ = write!(
        update,
        "xref\n\
         3 2\n\
         {obj3_off:010} 00000 n \n\
         {obj4_off:010} 00000 n \n\
         trailer\n\
         << /Size 6 /Root 1 0 R /Prev {base_xref_offset} >>\n\
         startxref\n\
         {xref_off}\n\
         %%EOF\n"
    );

    update
}

fn format_us(d: Duration) -> String {
    let us = d.as_secs_f64() * 1e6;
    if us >= 1000.0 {
        format!("{:.3} ms", us / 1000.0)
    } else {
        format!("{us:.1} µs")
    }
}

fn percentile(sorted: &[Duration], pct: f64) -> Duration {
    let idx = (((sorted.len() - 1) as f64) * pct).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

fn bench_size(label: &str, target_bytes: usize) {
    let synth = make_synthetic_pdf(target_bytes);
    let actual_bytes = synth.bytes.len();
    let base_xref = synth.base_xref_offset;

    // Baseline: clone the full base Vec on every edit + Pdf::new.
    let mut baseline_totals = Vec::with_capacity(BASELINE_ITERATIONS);
    for step in 0..BASELINE_ITERATIONS {
        let t0 = Instant::now();
        let mut copy = synth.bytes.clone();
        let update = build_incremental_update(copy.len(), base_xref, step);
        copy.extend_from_slice(&update);
        let pdf = Pdf::new(copy).expect("baseline PDF should parse");
        assert_eq!(
            pdf.pages()[0].render_dimensions().0,
            (612 + (step % 100)) as f32
        );
        baseline_totals.push(t0.elapsed());
    }
    baseline_totals.sort();

    // Arena: move `synth.bytes` into AppendArena once (4 MiB tail).
    let mut arena = AppendArena::new(synth.bytes);
    let initial_ptr = arena.base().as_ptr();

    // Warm up once.
    let warmup_view = arena.append_with(|off| build_incremental_update(off, base_xref, 0));
    let _ = Pdf::new(warmup_view).expect("warmup PDF should parse");

    // Mode 1: Drop previous Pdf before next edit (tail reuses from base_len every time).
    let mut append_times = Vec::with_capacity(ITERATIONS);
    let mut parse_times = Vec::with_capacity(ITERATIONS);
    let mut total_times = Vec::with_capacity(ITERATIONS);

    for step in 1..=ITERATIONS {
        let t0 = Instant::now();
        let view = arena.append_with(|off| build_incremental_update(off, base_xref, step));
        let t1 = Instant::now();
        let pdf = Pdf::new(view).expect("arena PDF should parse");
        let t2 = Instant::now();

        assert_eq!(pdf.pages().len(), 1);
        assert_eq!(
            pdf.pages()[0].render_dimensions().0,
            (612 + (step % 100)) as f32
        );
        drop(pdf);

        append_times.push(t1 - t0);
        parse_times.push(t2 - t1);
        total_times.push(t2 - t0);
    }
    assert_eq!(
        arena.base().as_ptr(),
        initial_ptr,
        "reuse mode should never copy the base"
    );

    // Mode 2: Keep previous Pdf alive while creating the next one (simulating swap
    // or concurrent background render).
    let mut overlap_totals = Vec::with_capacity(ITERATIONS);
    let mut prev_pdf: Option<Pdf> = None;
    for step in 1..=ITERATIONS {
        let t0 = Instant::now();
        let view = arena.append_with(|off| build_incremental_update(off, base_xref, step));
        let pdf = Pdf::new(view).expect("overlapping arena PDF should parse");
        let elapsed = t0.elapsed();

        assert_eq!(
            pdf.pages()[0].render_dimensions().0,
            (612 + (step % 100)) as f32
        );
        if let Some(old) = prev_pdf.replace(pdf) {
            let prev_step = step - 1;
            assert_eq!(
                old.pages()[0].render_dimensions().0,
                (612 + (prev_step % 100)) as f32
            );
        }
        overlap_totals.push(elapsed);
    }
    drop(prev_pdf);
    assert_eq!(
        arena.base().as_ptr(),
        initial_ptr,
        "100 tiny overlapping updates should fit in the 4 MiB tail without copying"
    );

    append_times.sort();
    parse_times.sort();
    total_times.sort();
    overlap_totals.sort();

    println!(
        "{label} ({:.2} MiB, {} updates):",
        actual_bytes as f64 / (1024.0 * 1024.0),
        ITERATIONS
    );
    println!(
        "  naive copy+Pdf::new : median {:>9}  (p99 {:>9})",
        format_us(percentile(&baseline_totals, 0.50)),
        format_us(percentile(&baseline_totals, 0.99)),
    );
    println!(
        "  arena append        : median {:>9}  (p99 {:>9})",
        format_us(percentile(&append_times, 0.50)),
        format_us(percentile(&append_times, 0.99)),
    );
    println!(
        "  hayro Pdf::new      : median {:>9}  (p99 {:>9})",
        format_us(percentile(&parse_times, 0.50)),
        format_us(percentile(&parse_times, 0.99)),
    );
    println!(
        "  arena total (reuse) : median {:>9}  (p99 {:>9})",
        format_us(percentile(&total_times, 0.50)),
        format_us(percentile(&total_times, 0.99)),
    );
    println!(
        "  arena total (overlap): median {:>9}  (p99 {:>9})",
        format_us(percentile(&overlap_totals, 0.50)),
        format_us(percentile(&overlap_totals, 0.99)),
    );
}

fn main() {
    bench_size("1 MB", 1024 * 1024);
    bench_size("50 MB", 50 * 1024 * 1024);
    bench_size("1 GB", 1024 * 1024 * 1024);
}
