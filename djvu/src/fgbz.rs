//! `FGbz` foreground color palette and per-JB2-blit color index chunk.
//!
//! Implemented from the LizardTech DjVu v3 Reference (§8.3.10).

use crate::bzz::decode_bzz;
use crate::error::{Error, Result};

/// Decoded `FGbz` foreground color palette.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FgPalette {
    /// Palette colors in RGB order.
    pub colors: Vec<[u8; 3]>,
    /// Optional per-blit palette index (one entry per JB2 blit in rendering order).
    /// When `None`, every foreground pixel uses `colors[0]` (or black if empty).
    pub blit_color_indices: Option<Vec<u16>>,
}

impl FgPalette {
    /// Returns the RGB color for a given JB2 blit index.
    #[inline]
    pub fn color_for_blit(&self, blit_index: usize) -> [u8; 3] {
        self.colors
            .get(self.blit_color_index(blit_index))
            .copied()
            .unwrap_or([0, 0, 0])
    }

    /// The palette index of the colour of blit `blit_index`.
    pub(crate) fn blit_color_index(&self, blit_index: usize) -> usize {
        match &self.blit_color_indices {
            Some(indices) => indices.get(blit_index).copied().unwrap_or(0) as usize,
            None => 0,
        }
    }
}

/// Parses an `FGbz` chunk payload.
pub(crate) fn parse_fgbz(data: &[u8], max_bzz_output: usize) -> Result<FgPalette> {
    if data.len() < 3 {
        return Err(Error::InvalidPalette(
            "FGbz chunk shorter than 3 bytes".into(),
        ));
    }
    let version_byte = data[0];
    let has_indices = (version_byte & 0x80) != 0;
    let version = version_byte & 0x7F;
    if version != 0 {
        return Err(Error::InvalidPalette(format!(
            "unsupported FGbz version {version}"
        )));
    }
    let palette_size = u16::from_be_bytes([data[1], data[2]]) as usize;
    let palette_bytes = palette_size
        .checked_mul(3)
        .ok_or_else(|| Error::InvalidPalette("palette size overflow".into()))?;
    let palette_end = 3usize
        .checked_add(palette_bytes)
        .ok_or_else(|| Error::InvalidPalette("palette offset overflow".into()))?;
    if palette_end > data.len() {
        return Err(Error::InvalidPalette(
            "truncated FGbz palette entries".into(),
        ));
    }

    let mut colors = Vec::with_capacity(palette_size);
    for chunk in data[3..palette_end].as_chunks::<3>().0 {
        // Spec §8.3.10: palette entries are stored in BGR order.
        colors.push([chunk[2], chunk[1], chunk[0]]);
    }

    let blit_color_indices = if has_indices {
        if palette_end + 3 > data.len() {
            return Err(Error::InvalidPalette("truncated FGbz index count".into()));
        }
        let n_blits = ((data[palette_end] as usize) << 16)
            | ((data[palette_end + 1] as usize) << 8)
            | (data[palette_end + 2] as usize);
        let needed_bytes = n_blits
            .checked_mul(2)
            .ok_or_else(|| Error::InvalidPalette("FGbz index table overflow".into()))?;
        if needed_bytes > max_bzz_output {
            return Err(Error::LimitExceeded("FGbz index table size"));
        }
        let raw = decode_bzz(&data[palette_end + 3..], max_bzz_output)?;
        if raw.len() < needed_bytes {
            return Err(Error::InvalidPalette(format!(
                "FGbz BZZ stream decoded {} bytes, expected at least {}",
                raw.len(),
                needed_bytes
            )));
        }
        let mut indices = Vec::with_capacity(n_blits);
        for pair in raw[..needed_bytes].as_chunks::<2>().0 {
            indices.push(u16::from_be_bytes([pair[0], pair[1]]));
        }
        Some(indices)
    } else {
        None
    };

    Ok(FgPalette {
        colors,
        blit_color_indices,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bzz::encode_bzz;

    #[test]
    fn parse_fgbz_solid_and_indexed() {
        // Solid red (BGR = 0, 0, 255)
        let solid = [0x00, 0x00, 0x01, 0x00, 0x00, 0xFF];
        let pal = parse_fgbz(&solid, 1024).unwrap();
        assert_eq!(pal.colors, vec![[255, 0, 0]]);
        assert_eq!(pal.color_for_blit(42), [255, 0, 0]);

        // Indexed: 2 colors, 3 blits [1, 0, 1]
        let mut raw = vec![0x80, 0x00, 0x02, 0xFF, 0x00, 0x00, 0x00, 0xFF, 0x00];
        raw.extend_from_slice(&[0x00, 0x00, 0x03]);
        let idx_bytes = [0, 1, 0, 0, 0, 1];
        raw.extend_from_slice(&encode_bzz(&idx_bytes));
        let pal = parse_fgbz(&raw, 1024).unwrap();
        assert_eq!(pal.colors, vec![[0, 0, 255], [0, 255, 0]]);
        assert_eq!(pal.color_for_blit(0), [0, 255, 0]);
        assert_eq!(pal.color_for_blit(1), [0, 0, 255]);
        assert_eq!(pal.color_for_blit(2), [0, 255, 0]);
    }
}
