//! A document's pages for a printer.

use std::io::Write;

use flate2::Compression;
use flate2::write::ZlibEncoder;

use crate::kurbo::Rect;
use crate::{Document, PixelFormat, RenderTarget, Renderer, Snapshot};

/// Pixels to an inch of a page that goes into a PDF as a picture.
const RESOLUTION: f64 = 300.;
/// The longest side of one. Pages larger than A1 are reduced to it.
const LONGEST: f64 = 10_000.;
/// The sides of a tile: as wide as a region is ever drawn, and low, as a page
/// is held in memory a row of them at a time.
const TILE: [u32; 2] = [4096, 1024];

/// A part of a page, `x` and `y` pixels from its top left.
pub struct Tile {
    pub x: u32,
    pub y: u32,
    pub picture: Snapshot,
}

impl Document {
    /// A PDF of `pages`, in that order, for a printer: with the displayed
    /// layer, without the annotations that are only for the screen, and never
    /// encrypted. A PDF's pages stay as sharp as they are, those of other
    /// formats become pictures. `None` if there is no such page.
    ///
    /// Whether the file may be printed ([`Document::may_print`]) is up to the
    /// host to honour.
    pub fn to_print(&self, pages: &[usize]) -> Option<Vec<u8>> {
        match self.pdf() {
            Some(pdf) => hayro_write::pages_to_print(&pdf.pdf, pages).ok(),
            None => {
                let exist = pages.iter().all(|&page| page < self.page_count());
                exist.then(|| pictures(&self.renderer(), pages))
            }
        }
    }
}

impl Renderer {
    /// How many pixels a page is at `scale` pixels to a point.
    pub fn pixel_size(&self, page: usize, scale: f64) -> (u32, u32) {
        let size = self.page_size(page);
        // Whole pixels only, so that no tile reaches past the page.
        let whole = |length: f64| ((length * scale + 1e-6) as u32).max(1);
        (whole(size.width), whole(size.height))
    }

    /// A page drawn at `scale` pixels to a point, however large that makes it,
    /// in rows of tiles drawn one at a time. For a printer that takes pixels,
    /// draw the pages of what [`Document::to_print`] gives.
    pub fn tiles(&self, page: usize, scale: f64) -> impl Iterator<Item = Tile> {
        let (width, height) = self.pixel_size(page, scale);
        let starts = |length: u32, side: u32| (0..length).step_by(side as usize);
        starts(height, TILE[1])
            .flat_map(move |y| starts(width, TILE[0]).map(move |x| (x, y)))
            .filter_map(move |(x, y)| {
                let (right, bottom) = ((x + TILE[0]).min(width), (y + TILE[1]).min(height));
                let at = |pixel: u32| f64::from(pixel) / scale;
                let region = Rect::new(at(x), at(y), at(right), at(bottom))
                    .intersect(self.page_size(page).to_rect());
                let edge = (right - x).max(bottom - y) as u16;
                let (width, height) = self.snapshot_dimensions(page, region, edge)?;
                let stride = usize::from(width) * 4;
                let mut pixels = vec![0; stride * usize::from(height)];
                let mut target = RenderTarget {
                    pixels: &mut pixels,
                    stride,
                    format: PixelFormat::Rgba8,
                };
                self.render_into(page, region, edge, &mut target, None)
                    .ok()?;
                let picture = Snapshot {
                    width,
                    height,
                    pixels,
                };
                Some(Tile { x, y, picture })
            })
    }
}

/// A PDF of a picture of each of `pages`.
fn pictures(renderer: &Renderer, pages: &[usize]) -> Vec<u8> {
    let count = pages.len();
    let mut out = b"%PDF-1.7\n%\xe2\xe3\xcf\xd3\n".to_vec();
    let mut offsets = Vec::new();
    let mut object = |out: &mut Vec<u8>, dict: String, stream: Option<&[u8]>| {
        offsets.push(out.len());
        let _ = writeln!(out, "{} 0 obj", offsets.len());
        match stream {
            None => out.extend_from_slice(format!("<< {dict} >>").as_bytes()),
            Some(stream) => {
                let _ = writeln!(out, "<< {dict} /Length {} >>\nstream", stream.len());
                out.extend_from_slice(stream);
                out.extend_from_slice(b"\nendstream");
            }
        }
        out.extend_from_slice(b"\nendobj\n");
    };
    object(&mut out, "/Type /Catalog /Pages 2 0 R".into(), None);
    let kids: Vec<_> = (0..count).map(|i| format!("{} 0 R", 3 + i * 3)).collect();
    let kids = kids.join(" ");
    let tree = format!("/Type /Pages /Count {count} /Kids [{kids}]");
    object(&mut out, tree, None);
    for (i, &page) in pages.iter().enumerate() {
        let size = renderer.page_size(page);
        let (width, height) = (size.width, size.height);
        let (content, image) = (4 + i * 3, 5 + i * 3);
        let dict = format!(
            "/Type /Page /Parent 2 0 R /MediaBox [0 0 {width} {height}] /Contents {content} 0 R /Resources << /XObject << /X {image} 0 R >> >>"
        );
        object(&mut out, dict, None);
        let draw = format!("{width} 0 0 {height} 0 0 cm /X Do");
        object(&mut out, String::new(), Some(draw.as_bytes()));
        let (dict, data) = picture(renderer, page);
        let dict = format!("/Type /XObject /Subtype /Image {dict}");
        object(&mut out, dict, Some(&data));
    }
    let table = out.len();
    let size = offsets.len() + 1;
    let _ = write!(out, "xref\n0 {size}\n0000000000 65535 f\r\n");
    for at in &offsets {
        let _ = write!(out, "{at:010} 00000 n\r\n");
    }
    let _ = write!(
        out,
        "trailer\n<< /Size {size} /Root 1 0 R >>\nstartxref\n{table}\n%%EOF\n"
    );
    out
}

/// A page's picture as an image's entries and data, in grays where it has no
/// colour, so black prints with black ink alone.
fn picture(renderer: &Renderer, page: usize) -> (String, Vec<u8>) {
    let size = renderer.page_size(page);
    let scale = (RESOLUTION / 72.).min(LONGEST / size.width.max(size.height));
    let (width, height) = renderer.pixel_size(page, scale);
    let row = width as usize * 3;
    let new = || ZlibEncoder::new(Vec::new(), Compression::fast());
    // Whether it has colour is only known at its end, so it is written as both.
    let (mut color, mut gray) = (new(), Some(new()));
    let mut tiles = renderer.tiles(page, scale).peekable();
    for top in (0..height).step_by(TILE[1] as usize) {
        let mut samples = vec![255; row * TILE[1].min(height - top) as usize];
        while let Some(Tile { x, picture, .. }) = tiles.next_if(|tile| tile.y == top) {
            let from = picture.pixels.chunks_exact(usize::from(picture.width) * 4);
            for (to, from) in samples.chunks_exact_mut(row).zip(from) {
                let to = to[x as usize * 3..].as_chunks_mut::<3>().0;
                for (to, from) in to.iter_mut().zip(from.as_chunks::<4>().0) {
                    to.copy_from_slice(&from[..3]);
                }
            }
        }
        // Writing to memory doesn't fail.
        let _ = color.write_all(&samples);
        let pixels = samples.as_chunks::<3>().0;
        gray = gray.filter(|_| pixels.iter().all(|[r, g, b]| r == g && g == b));
        if let Some(gray) = &mut gray {
            let samples: Vec<u8> = pixels.iter().map(|pixel| pixel[0]).collect();
            let _ = gray.write_all(&samples);
        }
    }
    let space = if gray.is_some() {
        "DeviceGray"
    } else {
        "DeviceRGB"
    };
    let data = gray.unwrap_or(color).finish().unwrap_or_default();
    let dict = format!(
        "/Width {width} /Height {height} /ColorSpace /{space} /BitsPerComponent 8 /Filter /FlateDecode"
    );
    (dict, data)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_pdf::build_test_pdf;
    use crate::{Annotation, Edit, Kind, kurbo::Point};

    #[test]
    fn prints_what_is_displayed() {
        let page = "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 200] >>";
        let mut doc = Document::new(build_test_pdf(&[
            "<< /Type /Catalog /Pages 2 0 R >>",
            "<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >>",
            page,
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 200] /Rotate 90 >>",
        ]))
        .unwrap();
        let line = [Point::new(20., 50.), Point::new(180., 50.)];
        let mut ink = Annotation::new(Kind::Ink, [1., 0., 0.]);
        (ink.ink, ink.width) = (vec![line.to_vec()], 20.);
        let edit = Edit::Add {
            page: 1,
            annotation: ink,
        };
        doc.set_layer(&[edit]).unwrap();

        let look = |doc: &Document, page| {
            let region = doc.page_size(page).to_rect();
            let shot = doc.snapshot(page, region, 200).unwrap();
            let at = |x: usize, y: usize| {
                let pixel = (y * usize::from(shot.width) + x) * 4;
                shot.pixels[pixel..pixel + 3].to_vec()
            };
            (shot.width, shot.height, at(100, 50), at(100, 20))
        };
        let want = (200, 100, vec![255, 0, 0], vec![255; 3]);
        assert_eq!(look(&doc, 1), want);
        for printed in [doc.to_print(&[1]).unwrap(), pictures(&doc.renderer(), &[1])] {
            let printed = Document::new(printed).unwrap();
            assert_eq!(printed.page_count(), 1);
            assert_eq!(look(&printed, 0), want);
        }
        let all = Document::new(doc.to_print(&[0, 1]).unwrap()).unwrap();
        assert_eq!((all.page_count(), look(&all, 1)), (2, want));
        assert!(doc.to_print(&[2]).is_none());
    }
}
