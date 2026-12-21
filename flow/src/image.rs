//! Pictures in books: sized from their headers when laid out, decoded when
//! drawn.

use std::collections::VecDeque;
use std::io::Cursor;
use std::sync::{Arc, Mutex};

use feuillet_page::{PixelRect, Raster};

use crate::Content;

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
    /// Reads the size of the image `source` names, or `None` if it is
    /// missing or isn't a picture this layout decodes.
    pub fn open(content: &Arc<dyn Content>, source: &Arc<str>) -> Option<Arc<Self>> {
        let bytes = content.resource(source)?;
        let (kind, width, height) = header(&bytes)?;
        if width == 0 || height == 0 {
            return None;
        }
        Some(Arc::new(Self {
            content: content.clone(),
            source: source.clone(),
            kind,
            width,
            height,
            key: hash(&bytes),
        }))
    }

    pub fn size(&self) -> (u32, u32) {
        (self.width, self.height)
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
                let mut sum = [0u32; 4];
                for y in y0..y1 {
                    let row = y as usize * stride;
                    for x in x0..x1 {
                        let at = row + x as usize * 4;
                        for (total, value) in sum.iter_mut().zip(&pixels[at..at + 4]) {
                            *total += u32::from(*value);
                        }
                    }
                }
                let count = (y1 - y0) * (x1 - x0);
                out.extend(sum.iter().map(|total| (total / count) as u8));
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

/// FNV-1a over 128 bits.
/// A 128-bit key for the encoded bytes: two lanes of folded multiplies
/// over 16 bytes at a time, much faster than a byte-at-a-time hash on
/// pictures of megabytes.
fn hash(bytes: &[u8]) -> u128 {
    const K: [u64; 4] = [
        0x243f_6a88_85a3_08d3,
        0x1319_8a2e_0370_7344,
        0xa409_3822_299f_31d0,
        0x082e_fa98_ec4e_6c89,
    ];
    fn fold(a: u64, b: u64) -> u64 {
        let product = u128::from(a) * u128::from(b);
        (product as u64) ^ (product >> 64) as u64
    }
    let word = |half: &[u8]| u64::from_le_bytes(half.try_into().expect("eight bytes"));
    let (mut a, mut b) = (K[0] ^ bytes.len() as u64, K[1]);
    let mut step = |chunk: &[u8; 16]| {
        let (x, y) = (word(&chunk[..8]), word(&chunk[8..]));
        a = fold(x ^ K[2], y ^ a);
        b = fold(y ^ K[3], x ^ b);
    };
    let (chunks, rest) = bytes.as_chunks::<16>();
    chunks.iter().for_each(&mut step);
    let mut tail = [0u8; 16];
    tail[..rest.len()].copy_from_slice(rest);
    step(&tail);
    let high = fold(a ^ K[0], b ^ K[3]);
    let low = fold(b ^ K[1], a ^ K[2]);
    (u128::from(high) << 64) | u128::from(low)
}

fn header(bytes: &[u8]) -> Option<(Kind, u32, u32)> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        let decoder = png::Decoder::new(Cursor::new(bytes));
        let reader = decoder.read_info().ok()?;
        let info = reader.info();
        Some((Kind::Png, info.width, info.height))
    } else if bytes.starts_with(&[0xFF, 0xD8]) {
        let mut decoder =
            zune_jpeg::JpegDecoder::new(zune_jpeg::zune_core::bytestream::ZCursor::new(bytes));
        decoder.decode_headers().ok()?;
        let info = decoder.info()?;
        Some((Kind::Jpeg, u32::from(info.width), u32::from(info.height)))
    } else if bytes.starts_with(b"GIF8") && bytes.len() >= 10 {
        let width = u16::from_le_bytes([bytes[6], bytes[7]]);
        let height = u16::from_le_bytes([bytes[8], bytes[9]]);
        Some((Kind::Gif, u32::from(width), u32::from(height)))
    } else if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        let decoder = image_webp::WebPDecoder::new(Cursor::new(bytes)).ok()?;
        let (width, height) = decoder.dimensions();
        Some((Kind::Webp, width, height))
    } else {
        None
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
    let frame = decoder.read_next_frame().ok()??;
    // The first frame, placed on a transparent screen.
    let mut screen = vec![0; width * height * 4];
    let (left, top) = (usize::from(frame.left), usize::from(frame.top));
    let frame_width = usize::from(frame.width);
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
