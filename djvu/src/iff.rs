//! IFF85 (`AT&TFORM`) container parser, `DIRM` directory, and `INFO` page header.
//!
//! Implemented from the LizardTech DjVu v3 Reference (§7, §8).

use crate::bzz::decode_bzz;
use crate::error::{Error, Result};

/// Page display rotation encoded in the `INFO` chunk's flags byte.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Rotation {
    /// 0° (upright).
    #[default]
    Rot0,
    /// 90° clockwise.
    Rot90Cw,
    /// 180° (upside down).
    Rot180,
    /// 90° counter-clockwise (270° clockwise).
    Rot90Ccw,
}

impl Rotation {
    /// Returns the rotation angle in clockwise degrees (0, 90, 180, or 270).
    #[inline]
    pub fn degrees_cw(self) -> u16 {
        match self {
            Rotation::Rot0 => 0,
            Rotation::Rot90Cw => 90,
            Rotation::Rot180 => 180,
            Rotation::Rot90Ccw => 270,
        }
    }

    /// Returns whether width and height are swapped after applying this rotation.
    #[inline]
    pub fn swaps_axes(self) -> bool {
        matches!(self, Rotation::Rot90Cw | Rotation::Rot90Ccw)
    }

    fn from_flags(flags: u8) -> Self {
        match flags & 0x07 {
            1 => Rotation::Rot0,
            6 => Rotation::Rot90Ccw,
            2 => Rotation::Rot180,
            5 => Rotation::Rot90Cw,
            _ => Rotation::Rot0,
        }
    }
}

/// Metadata for a single DjVu page from its `INFO` chunk.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PageInfo {
    /// Raw (unrotated) page width in pixels.
    pub width: u32,
    /// Raw (unrotated) page height in pixels.
    pub height: u32,
    /// Spatial resolution in dots per inch (typically 300 or 600).
    pub dpi: u16,
    /// Intended display gamma (typically 2.2).
    pub gamma: f32,
    /// Page rotation specified in `INFO`.
    pub rotation: Rotation,
    /// Encoder version `(major, minor)`.
    pub version: (u8, u8),
}

impl PageInfo {
    /// Returns the `(width, height)` in pixels after applying `self.rotation`.
    #[inline]
    pub fn display_size(&self) -> (u32, u32) {
        if self.rotation.swaps_axes() {
            (self.height, self.width)
        } else {
            (self.width, self.height)
        }
    }

    /// Returns the display size in typographic points (`72 pt = 1 inch`).
    #[inline]
    pub fn size_in_points(&self) -> (f32, f32) {
        let (w, h) = self.display_size();
        let dpi = if self.dpi == 0 {
            300.0
        } else {
            self.dpi as f32
        };
        (w as f32 * 72.0 / dpi, h as f32 * 72.0 / dpi)
    }
}

/// A parsed IFF85 chunk borrowed from the input byte slice.
#[derive(Debug, Clone, Copy)]
pub(crate) struct RawChunk<'a> {
    pub id: [u8; 4],
    /// Payload bytes. For `FORM` chunks this excludes the 4-byte secondary form ID.
    pub data: &'a [u8],
}

/// Parses the top-level DjVu `AT&T` + `FORM` wrapper.
pub(crate) fn parse_root_form(input: &[u8]) -> Result<([u8; 4], &[u8])> {
    if input.len() < 16 {
        return Err(Error::InvalidHeader);
    }
    if &input[0..4] != b"AT&T" || &input[4..8] != b"FORM" {
        return Err(Error::InvalidHeader);
    }
    let len = u32::from_be_bytes([input[8], input[9], input[10], input[11]]) as usize;
    if len < 4 {
        return Err(Error::InvalidContainer(
            "FORM chunk shorter than 4 bytes".into(),
        ));
    }
    let end = 12usize
        .checked_add(len)
        .ok_or_else(|| Error::InvalidContainer("FORM chunk length overflow".into()))?;
    if end > input.len() {
        return Err(Error::UnexpectedEof);
    }
    let form_type = [input[12], input[13], input[14], input[15]];
    Ok((form_type, &input[16..end]))
}

/// Parses a standalone `FORM` chunk starting at `offset` within `file`.
pub(crate) fn parse_form_at(file: &[u8], offset: usize) -> Result<([u8; 4], &[u8])> {
    if offset.checked_add(12).is_none_or(|end| end > file.len()) {
        return Err(Error::UnexpectedEof);
    }
    if &file[offset..offset + 4] != b"FORM" {
        return Err(Error::InvalidContainer(format!(
            "expected FORM at offset {offset}"
        )));
    }
    let len = u32::from_be_bytes([
        file[offset + 4],
        file[offset + 5],
        file[offset + 6],
        file[offset + 7],
    ]) as usize;
    if len < 4 {
        return Err(Error::InvalidContainer(
            "component FORM shorter than 4 bytes".into(),
        ));
    }
    let end = offset
        .checked_add(8)
        .and_then(|v| v.checked_add(len))
        .ok_or_else(|| Error::InvalidContainer("component FORM length overflow".into()))?;
    if end > file.len() {
        return Err(Error::UnexpectedEof);
    }
    let form_type = [
        file[offset + 8],
        file[offset + 9],
        file[offset + 10],
        file[offset + 11],
    ];
    Ok((form_type, &file[offset + 12..end]))
}

/// Iterator over sequential IFF85 chunks inside a `FORM` payload.
pub(crate) struct ChunkIter<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> ChunkIter<'a> {
    pub fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }
}

impl<'a> Iterator for ChunkIter<'a> {
    type Item = Result<RawChunk<'a>>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.pos >= self.buf.len() {
            return None;
        }
        // Tolerate a single trailing pad byte at the end of a FORM.
        if self.buf.len() - self.pos == 1 && self.buf[self.pos] == 0 {
            self.pos = self.buf.len();
            return None;
        }
        if self.buf.len() - self.pos < 8 {
            self.pos = self.buf.len();
            return Some(Err(Error::UnexpectedEof));
        }
        let id = [
            self.buf[self.pos],
            self.buf[self.pos + 1],
            self.buf[self.pos + 2],
            self.buf[self.pos + 3],
        ];
        let len = u32::from_be_bytes([
            self.buf[self.pos + 4],
            self.buf[self.pos + 5],
            self.buf[self.pos + 6],
            self.buf[self.pos + 7],
        ]) as usize;
        let data_start = self.pos + 8;
        let Some(data_end) = data_start.checked_add(len) else {
            self.pos = self.buf.len();
            return Some(Err(Error::InvalidContainer("chunk length overflow".into())));
        };
        if data_end > self.buf.len() {
            self.pos = self.buf.len();
            return Some(Err(Error::UnexpectedEof));
        }
        // Even-byte alignment padding per EA IFF 85.
        let padded_end = data_end.saturating_add(len & 1).min(self.buf.len());
        self.pos = padded_end;

        if &id == b"FORM" {
            if len < 4 {
                return Some(Err(Error::InvalidContainer(
                    "nested FORM shorter than 4 bytes".into(),
                )));
            }
            Some(Ok(RawChunk {
                id,
                data: &self.buf[data_start + 4..data_end],
            }))
        } else {
            Some(Ok(RawChunk {
                id,
                data: &self.buf[data_start..data_end],
            }))
        }
    }
}

/// Parses an `INFO` chunk payload into `PageInfo`.
pub(crate) fn parse_info(data: &[u8]) -> Result<PageInfo> {
    if data.len() < 4 {
        return Err(Error::InvalidInfo("INFO chunk shorter than 4 bytes".into()));
    }
    let width = u16::from_be_bytes([data[0], data[1]]) as u32;
    let height = u16::from_be_bytes([data[2], data[3]]) as u32;
    if width == 0 || height == 0 {
        return Err(Error::InvalidInfo(format!(
            "invalid page dimensions {width}x{height}"
        )));
    }
    let minor = *data.get(4).unwrap_or(&24);
    let major = *data.get(5).unwrap_or(&0);
    let dpi = if data.len() >= 8 {
        let d = u16::from_le_bytes([data[6], data[7]]);
        if d == 0 { 300 } else { d }
    } else {
        300
    };
    let gamma_raw = *data.get(8).unwrap_or(&22);
    let gamma = if gamma_raw == 0 {
        2.2
    } else {
        gamma_raw as f32 / 10.0
    };
    let flags = *data.get(9).unwrap_or(&1);
    let rotation = Rotation::from_flags(flags);

    Ok(PageInfo {
        width,
        height,
        dpi,
        gamma,
        rotation,
        version: (major, minor),
    })
}

/// Kind of component file in a `DIRM` directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ComponentKind {
    Included,
    Page,
    Thumbnails,
    SharedAnno,
}

/// One entry in a bundled `DIRM` directory.
#[derive(Debug, Clone)]
pub(crate) struct DirEntry {
    pub id: String,
    pub name: Option<String>,
    pub title: Option<String>,
    pub offset: usize,
    pub kind: ComponentKind,
}

/// Parses a `DIRM` chunk payload. Rejects indirect multi-file documents.
pub(crate) fn parse_dirm(data: &[u8], max_bzz_output: usize) -> Result<Vec<DirEntry>> {
    if data.len() < 3 {
        return Err(Error::InvalidDirectory("DIRM shorter than 3 bytes".into()));
    }
    let flags_ver = data[0];
    let is_bundled = (flags_ver & 0x80) != 0;
    if !is_bundled {
        return Err(Error::UnsupportedIndirectDocument);
    }
    let version = flags_ver & 0x7F;
    if version > 1 {
        return Err(Error::InvalidDirectory(format!(
            "unsupported DIRM version {version}"
        )));
    }
    let nfiles = u16::from_be_bytes([data[1], data[2]]) as usize;
    let offsets_end = 3usize
        .checked_add(nfiles.saturating_mul(4))
        .ok_or_else(|| Error::InvalidDirectory("DIRM offset table overflow".into()))?;
    if offsets_end > data.len() {
        return Err(Error::InvalidDirectory(
            "truncated DIRM offset table".into(),
        ));
    }

    let mut offsets = Vec::with_capacity(nfiles);
    for i in 0..nfiles {
        let base = 3 + i * 4;
        let off = u32::from_be_bytes([data[base], data[base + 1], data[base + 2], data[base + 3]])
            as usize;
        offsets.push(off);
    }

    let decoded = decode_bzz(&data[offsets_end..], max_bzz_output)?;
    let meta_len = nfiles
        .checked_mul(4)
        .ok_or_else(|| Error::InvalidDirectory("DIRM metadata overflow".into()))?;
    if decoded.len() < meta_len {
        return Err(Error::InvalidDirectory(
            "truncated BZZ-decoded DIRM metadata".into(),
        ));
    }

    let flags_slice = &decoded[nfiles * 3..nfiles * 4];
    let mut str_pos = nfiles * 4;

    let read_zstr = |pos: &mut usize| -> Result<String> {
        let start = *pos;
        let rel_end = decoded[start..]
            .iter()
            .position(|&b| b == 0)
            .ok_or_else(|| Error::InvalidDirectory("unterminated string in DIRM".into()))?;
        let s = String::from_utf8_lossy(&decoded[start..start + rel_end]).into_owned();
        *pos = start + rel_end + 1;
        Ok(s)
    };

    let mut entries = Vec::with_capacity(nfiles);
    for i in 0..nfiles {
        let flag = flags_slice[i];
        let has_name = (flag & 0x80) != 0;
        let has_title = (flag & 0x40) != 0;
        let kind = match flag & 0x3F {
            0 => ComponentKind::Included,
            1 => ComponentKind::Page,
            2 => ComponentKind::Thumbnails,
            3 => ComponentKind::SharedAnno,
            other => {
                return Err(Error::InvalidDirectory(format!(
                    "unknown DIRM component type {other}"
                )));
            }
        };
        let id = read_zstr(&mut str_pos)?;
        let name = if has_name {
            Some(read_zstr(&mut str_pos)?)
        } else {
            None
        };
        let title = if has_title {
            Some(read_zstr(&mut str_pos)?)
        } else {
            None
        };
        entries.push(DirEntry {
            id,
            name,
            title,
            offset: offsets[i],
            kind,
        });
    }

    Ok(entries)
}
