//! Pictures in books: sized from their headers when laid out, decoded when
//! drawn.

use std::collections::VecDeque;
use std::io::Cursor;
use std::sync::{Arc, Mutex};

use feuillet_page::{PixelRect, Raster};

use crate::Content;

/// The most pixels a picture may have; a larger one shows its alt text.
const MAX_PIXELS: u64 = 1 << 25;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Png,
    Jpeg,
    Gif,
    Webp,
}

/// An image in a document, known by its size until it is drawn.
pub(crate) struct Image {
    content: Arc<dyn Content>,
    source: Arc<str>,
    kind: Kind,
    width: u32,
    height: u32,
    key: u128,
}

impl Image {
    /// Reads the size of the image `source` names from its header, or
    /// `None` if it is missing or isn't a picture this layout decodes.
    /// Reads no more of the file than the header needs. `document` names
    /// the document, so the decoded pixels are keyed by it and the path.
    pub fn open(content: &Arc<dyn Content>, source: &Arc<str>, document: u64) -> Option<Arc<Self>> {
        // Most headers are in the first few kilobytes; a JPEG's can follow
        // large Exif, XMP and colour-profile segments, which it skips by
        // asking for the bytes up to the next segment.
        let mut len = 4 << 10;
        let header_of = loop {
            let bytes = content.resource_prefix(source, len)?;
            match header(&bytes) {
                Header::Found(found) => break Some(found),
                Header::Needs(more) if bytes.len() >= len && more > bytes.len() => {
                    len = more + (4 << 10)
                }
                // Something unusual: look at the whole file once.
                Header::Unknown if bytes.len() == len && len != usize::MAX => len = usize::MAX,
                _ => break None,
            }
        };
        let (kind, width, height) = header_of?;
        if width == 0 || height == 0 || u64::from(width) * u64::from(height) > MAX_PIXELS {
            return None;
        }
        Some(Arc::new(Self {
            content: content.clone(),
            source: source.clone(),
            kind,
            width,
            height,
            key: key(document, source),
        }))
    }

    fn decode(&self) -> Option<Arc<Vec<u8>>> {
        if let Some(pixels) = cache_get(self.key) {
            return Some(pixels);
        }
        let bytes = self.content.resource(&self.source)?;
        let pixels = match self.kind {
            Kind::Png => decode_png(&bytes),
            Kind::Jpeg => decode_jpeg(&bytes),
            Kind::Gif => decode_gif(&bytes),
            Kind::Webp => decode_webp(&bytes),
        }?;
        if pixels.len() != self.width as usize * self.height as usize * 4 {
            return None;
        }
        let pixels = Arc::new(pixels);
        cache_put(self.key, pixels.clone());
        Some(pixels)
    }
}

impl Raster for Image {
    fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    fn key(&self) -> u128 {
        self.key
    }

    fn max_reduction(&self) -> u32 {
        8
    }

    fn render(&self, region: PixelRect, reduction: u32, out: &mut Vec<u8>) -> Option<(u32, u32)> {
        let pixels = self.decode()?;
        let reduction = reduction.max(1);
        let right = (region.x + region.width).min(self.width);
        let bottom = (region.y + region.height).min(self.height);
        if region.x >= right || region.y >= bottom {
            return None;
        }
        let width = (right - region.x).div_ceil(reduction);
        let height = (bottom - region.y).div_ceil(reduction);
        out.clear();
        out.reserve(width as usize * height as usize * 4);
        let stride = self.width as usize * 4;
        for j in 0..height {
            let y0 = region.y + j * reduction;
            let y1 = (y0 + reduction).min(bottom);
            for i in 0..width {
                let x0 = region.x + i * reduction;
                let x1 = (x0 + reduction).min(right);
                if reduction == 1 {
                    let at = y0 as usize * stride + x0 as usize * 4;
                    out.extend_from_slice(&pixels[at..at + 4]);
                    continue;
                }
                // Colors count by their alpha: a clear pixel has none.
                let mut sum = [0u32; 4];
                for y in y0..y1 {
                    let row = y as usize * stride;
                    for x in x0..x1 {
                        let at = row + x as usize * 4;
                        let alpha = u32::from(pixels[at + 3]);
                        for (total, value) in sum.iter_mut().zip(&pixels[at..at + 3]) {
                            *total += u32::from(*value) * alpha;
                        }
                        sum[3] += alpha;
                    }
                }
                let count = (y1 - y0) * (x1 - x0);
                let alpha = sum[3];
                out.extend(sum[..3].iter().map(|total| (total / alpha.max(1)) as u8));
                out.push((alpha / count) as u8);
            }
        }
        Some((width, height))
    }
}

/// Decoded pictures, most recently used last, kept under a byte budget.
static CACHE: Mutex<VecDeque<(u128, Arc<Vec<u8>>)>> = Mutex::new(VecDeque::new());
const CACHE_BYTES: usize = 192 << 20;

fn cache_get(key: u128) -> Option<Arc<Vec<u8>>> {
    let mut cache = CACHE.lock().ok()?;
    let at = cache.iter().position(|(k, _)| *k == key)?;
    let entry = cache.remove(at)?;
    let pixels = entry.1.clone();
    cache.push_back(entry);
    Some(pixels)
}

fn cache_put(key: u128, pixels: Arc<Vec<u8>>) {
    let Ok(mut cache) = CACHE.lock() else {
        return;
    };
    cache.retain(|(k, _)| *k != key);
    cache.push_back((key, pixels));
    let mut total: usize = cache.iter().map(|(_, p)| p.len()).sum();
    while total > CACHE_BYTES && cache.len() > 1 {
        if let Some((_, old)) = cache.pop_front() {
            total -= old.len();
        }
    }
}

/// A picture's cache key: its document and its path in it, which name the
/// same bytes for as long as the process runs.
fn key(document: u64, source: &str) -> u128 {
    // FNV-1a over the path, the document in the top bits.
    const PRIME: u64 = 0x0000_0100_0000_01b3;
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &byte in source.as_bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(PRIME);
    }
    (u128::from(document) << 64) | u128::from(hash)
}

/// The size of the PNG, JPEG, GIF or WebP picture `bytes` hold, from its
/// header, or `None` for anything else.
pub fn image_size(bytes: &[u8]) -> Option<(u32, u32)> {
    match header(bytes) {
        Header::Found((_, width, height)) if width > 0 && height > 0 => Some((width, height)),
        _ => None,
    }
}

/// What a file's start says about the picture.
enum Header {
    Found((Kind, u32, u32)),
    /// A JPEG whose frame header lies at or past this many bytes.
    Needs(usize),
    Unknown,
}

fn header(bytes: &[u8]) -> Header {
    if bytes.starts_with(&[0xFF, 0xD8]) {
        return jpeg_header(bytes);
    }
    let found = if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        // The first chunk is always IHDR, starting with the size.
        bytes
            .get(12..24)
            .filter(|ihdr| ihdr.starts_with(b"IHDR"))
            .map(|ihdr| {
                let width = u32::from_be_bytes([ihdr[4], ihdr[5], ihdr[6], ihdr[7]]);
                let height = u32::from_be_bytes([ihdr[8], ihdr[9], ihdr[10], ihdr[11]]);
                (Kind::Png, width, height)
            })
    } else if bytes.starts_with(b"GIF8") && bytes.len() >= 10 {
        let width = u16::from_le_bytes([bytes[6], bytes[7]]);
        let height = u16::from_le_bytes([bytes[8], bytes[9]]);
        Some((Kind::Gif, u32::from(width), u32::from(height)))
    } else if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        webp_size(bytes).map(|(width, height)| (Kind::Webp, width, height))
    } else {
        None
    };
    found.map_or(Header::Unknown, Header::Found)
}

/// A WebP's size from its first chunk, whatever chunks follow.
fn webp_size(bytes: &[u8]) -> Option<(u32, u32)> {
    let chunk = bytes.get(12..16)?;
    let le = |at: usize, len: usize| {
        bytes.get(at..at + len).map(|b| {
            b.iter()
                .rev()
                .fold(0u32, |n, &byte| n << 8 | u32::from(byte))
        })
    };
    match chunk {
        // The extended format's canvas, each side less one in 24 bits.
        b"VP8X" => Some((le(24, 3)? + 1, le(27, 3)? + 1)),
        // A lossy key frame: a start code, then 14-bit sides.
        b"VP8 " => {
            (bytes.get(23..26)? == [0x9d, 0x01, 0x2a]).then_some(())?;
            Some((le(26, 2)? & 0x3fff, le(28, 2)? & 0x3fff))
        }
        // Lossless: a signature byte, then 14-bit sides less one.
        b"VP8L" => {
            (*bytes.get(20)? == 0x2f).then_some(())?;
            let bits = le(21, 4)?;
            Some(((bits & 0x3fff) + 1, ((bits >> 14) & 0x3fff) + 1))
        }
        _ => None,
    }
}

/// Walks a JPEG's segments to its frame header, which holds its size.
fn jpeg_header(bytes: &[u8]) -> Header {
    let mut at = 2;
    loop {
        let Some(&[0xFF, marker, high, low]) = bytes.get(at..at + 4) else {
            return Header::Needs(at + 4);
        };
        let length = usize::from(u16::from_be_bytes([high, low]));
        match marker {
            // Fill bytes before a marker.
            0xFF => at += 1,
            // Start-of-frame markers, except DHT, JPG and DAC.
            0xC0..=0xCF if !matches!(marker, 0xC4 | 0xC8 | 0xCC) => {
                let Some(frame) = bytes.get(at + 4..at + 9) else {
                    return Header::Needs(at + 9);
                };
                let height = u16::from_be_bytes([frame[1], frame[2]]);
                let width = u16::from_be_bytes([frame[3], frame[4]]);
                return Header::Found((Kind::Jpeg, u32::from(width), u32::from(height)));
            }
            // Start of scan or end of image before any frame.
            0xDA | 0xD9 => return Header::Unknown,
            _ if length < 2 => return Header::Unknown,
            _ => at += 2 + length,
        }
    }
}

fn decode_png(bytes: &[u8]) -> Option<Vec<u8>> {
    let mut decoder = png::Decoder::new(Cursor::new(bytes));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info().ok()?;
    let mut buffer = vec![0; reader.output_buffer_size()?];
    let frame = reader.next_frame(&mut buffer).ok()?;
    buffer.truncate(frame.buffer_size());
    let pixels = (frame.width * frame.height) as usize;
    Some(match frame.color_type {
        png::ColorType::Rgba => buffer,
        png::ColorType::Rgb => expand(&buffer, pixels, 3, |p| [p[0], p[1], p[2], 255]),
        png::ColorType::GrayscaleAlpha => expand(&buffer, pixels, 2, |p| [p[0], p[0], p[0], p[1]]),
        png::ColorType::Grayscale => expand(&buffer, pixels, 1, |p| [p[0], p[0], p[0], 255]),
        png::ColorType::Indexed => return None,
    })
}

fn decode_jpeg(bytes: &[u8]) -> Option<Vec<u8>> {
    use zune_jpeg::zune_core::colorspace::ColorSpace;
    use zune_jpeg::zune_core::options::DecoderOptions;
    let options = DecoderOptions::default().jpeg_set_out_colorspace(ColorSpace::RGBA);
    let mut decoder = zune_jpeg::JpegDecoder::new_with_options(
        zune_jpeg::zune_core::bytestream::ZCursor::new(bytes),
        options,
    );
    decoder.decode().ok()
}

fn decode_gif(bytes: &[u8]) -> Option<Vec<u8>> {
    let mut options = gif::DecodeOptions::new();
    options.set_color_output(gif::ColorOutput::RGBA);
    let mut decoder = options.read_info(Cursor::new(bytes)).ok()?;
    let width = usize::from(decoder.width());
    let height = usize::from(decoder.height());
    // The host may give other bytes now than when the header was read.
    if (width * height) as u64 > MAX_PIXELS {
        return None;
    }
    let frame = decoder.read_next_frame().ok()??;
    // The first frame, placed on a transparent screen.
    let mut screen = vec![0; width * height * 4];
    let (left, top) = (usize::from(frame.left), usize::from(frame.top));
    let frame_width = usize::from(frame.width).max(1);
    for (row, line) in frame.buffer.chunks(frame_width * 4).enumerate() {
        let y = top + row;
        if y >= height {
            break;
        }
        for (column, pixel) in line.chunks(4).enumerate() {
            let x = left + column;
            if x < width {
                let at = (y * width + x) * 4;
                screen[at..at + 4].copy_from_slice(pixel);
            }
        }
    }
    Some(screen)
}

fn decode_webp(bytes: &[u8]) -> Option<Vec<u8>> {
    let mut decoder = image_webp::WebPDecoder::new(Cursor::new(bytes)).ok()?;
    let (width, height) = decoder.dimensions();
    let mut buffer = vec![0; decoder.output_buffer_size()?];
    decoder.read_image(&mut buffer).ok()?;
    let pixels = width as usize * height as usize;
    Some(if decoder.has_alpha() {
        buffer
    } else {
        expand(&buffer, pixels, 3, |p| [p[0], p[1], p[2], 255])
    })
}

fn expand(buffer: &[u8], pixels: usize, channels: usize, f: impl Fn(&[u8]) -> [u8; 4]) -> Vec<u8> {
    let mut out = Vec::with_capacity(pixels * 4);
    for pixel in buffer.chunks_exact(channels).take(pixels) {
        out.extend_from_slice(&f(pixel));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn webp_sizes_come_from_the_first_chunk_whatever_follows() {
        let riff = |chunk: &[u8], body: &[u8]| {
            let mut out = b"RIFF\0\0\0\0WEBP".to_vec();
            out.extend_from_slice(chunk);
            out.extend_from_slice(&(body.len() as u32).to_le_bytes());
            out.extend_from_slice(body);
            // Metadata after the image data.
            out.extend_from_slice(b"EXIF\x04\0\0\0abcd");
            out
        };
        // 640 by 480, each less one in 24 bits.
        let extended = riff(b"VP8X", &[0, 0, 0, 0, 0x7f, 0x02, 0, 0xdf, 0x01, 0]);
        let lossy = riff(
            b"VP8 ",
            &[0, 0, 0, 0x9d, 0x01, 0x2a, 0x80, 0x02, 0xe0, 0x01],
        );
        let bits: u32 = 639 | (479 << 14);
        let mut lossless_body = vec![0x2f];
        lossless_body.extend_from_slice(&bits.to_le_bytes());
        let lossless = riff(b"VP8L", &lossless_body);
        for bytes in [extended, lossy, lossless] {
            assert!(matches!(
                header(&bytes),
                Header::Found((Kind::Webp, 640, 480))
            ));
        }
    }

    #[test]
    fn a_gif_with_a_huge_screen_is_left_out() {
        struct One(Vec<u8>);
        impl Content for One {
            fn format(&self) -> feuillet_page::Format {
                feuillet_page::Format::Epub
            }
            fn section_count(&self) -> usize {
                0
            }
            fn section(&self, _: usize) -> Arc<crate::tree::Section> {
                Arc::default()
            }
            fn resource(&self, _: &str) -> Option<Arc<[u8]>> {
                Some(self.0.clone().into())
            }
        }
        // A 65535 by 65535 screen; the frame never gets read.
        let mut gif = b"GIF89a\xff\xff\xff\xff\0\0\0".to_vec();
        gif.extend_from_slice(b",\0\0\0\0\x01\0\x01\0\0\x02\x02D\x01\0;");
        let content: Arc<dyn Content> = Arc::new(One(gif));
        assert!(Image::open(&content, &"a.gif".into(), 0).is_none());
    }
}
