//! BZZ general-purpose Burrows-Wheeler + frequency-ranked MTF + Z'-Coder codec.
//!
//! Implemented from the LizardTech DjVu v3 Reference (Appendix 4).

use crate::error::{Error, Result};
use crate::zp::ZpDecoder;

/// Maximum BZZ block size defined by the DjVu v3 specification (4 MiB).
const MAX_BZZ_BLOCK_SIZE: usize = 4 * 1024 * 1024;
const NUM_BZZ_CONTEXTS: usize = 260;

#[inline(always)]
fn decode_raw(zp: &mut ZpDecoder<'_>, bits: u32) -> u32 {
    let mut n: u32 = 1;
    let limit = 1u32 << bits;
    while n < limit {
        n = (n << 1) | zp.decode_passthrough() as u32;
    }
    n - limit
}

#[inline(always)]
fn decode_bin(
    zp: &mut ZpDecoder<'_>,
    ctx: &mut [u8; NUM_BZZ_CONTEXTS],
    off: usize,
    bits: u32,
) -> usize {
    let mut n: usize = 1;
    let limit = 1usize << bits;
    while n < limit {
        let b = zp.decode(&mut ctx[off + n - 1]) as usize;
        n = (n << 1) | b;
    }
    n - limit
}

/// Decompresses a BZZ-encoded stream with a hard upper bound on output bytes.
pub fn decode_bzz(input: &[u8], max_output: usize) -> Result<Vec<u8>> {
    let mut zp = ZpDecoder::new(input);
    let mut ctx = [0u8; NUM_BZZ_CONTEXTS];
    let mut out = Vec::new();
    let mut data: Vec<u8> = Vec::new();
    let mut posn: Vec<u32> = Vec::new();
    let mut posc: Vec<u8> = Vec::new();

    loop {
        let blocksize = decode_raw(&mut zp, 24) as usize;
        if blocksize == 0 {
            break;
        }
        if blocksize > MAX_BZZ_BLOCK_SIZE {
            return Err(Error::InvalidBzz(format!(
                "block size {blocksize} exceeds 4 MiB limit"
            )));
        }
        let decoded_block_len = blocksize - 1;
        if out.len().saturating_add(decoded_block_len) > max_output {
            return Err(Error::LimitExceeded("BZZ output size"));
        }

        // Decode frequency decay shift: 0 -> 0, 10 -> 1, 11 -> 2.
        let fshift: u32 = if zp.decode_passthrough() != 0 {
            if zp.decode_passthrough() != 0 { 2 } else { 1 }
        } else {
            0
        };

        let mut mtf = [0u8; 256];
        for (i, slot) in mtf.iter_mut().enumerate() {
            *slot = i as u8;
        }
        let mut freq = [0u32; 4];
        let mut fadd: u32 = 4;
        let mut mtfno: usize = 3;
        let mut markerpos: Option<usize> = None;

        data.clear();
        data.resize(blocksize, 0);

        for (i, dst) in data.iter_mut().enumerate() {
            let ctxid = mtfno.min(2);
            if zp.decode(&mut ctx[ctxid]) != 0 {
                mtfno = 0;
            } else if zp.decode(&mut ctx[ctxid + 3]) != 0 {
                mtfno = 1;
            } else if zp.decode(&mut ctx[6]) != 0 {
                mtfno = 2 + decode_bin(&mut zp, &mut ctx, 7, 1);
            } else if zp.decode(&mut ctx[8]) != 0 {
                mtfno = 4 + decode_bin(&mut zp, &mut ctx, 9, 2);
            } else if zp.decode(&mut ctx[12]) != 0 {
                mtfno = 8 + decode_bin(&mut zp, &mut ctx, 13, 3);
            } else if zp.decode(&mut ctx[20]) != 0 {
                mtfno = 16 + decode_bin(&mut zp, &mut ctx, 21, 4);
            } else if zp.decode(&mut ctx[36]) != 0 {
                mtfno = 32 + decode_bin(&mut zp, &mut ctx, 37, 5);
            } else if zp.decode(&mut ctx[68]) != 0 {
                mtfno = 64 + decode_bin(&mut zp, &mut ctx, 69, 6);
            } else if zp.decode(&mut ctx[132]) != 0 {
                mtfno = 128 + decode_bin(&mut zp, &mut ctx, 133, 7);
            } else {
                mtfno = 256;
                *dst = 0;
                if markerpos.is_some() {
                    return Err(Error::InvalidBzz("duplicate EOB marker in block".into()));
                }
                markerpos = Some(i);
                continue;
            }

            let sym = mtf[mtfno];
            *dst = sym;

            // Update frequency estimator and rotate MTF array.
            fadd = fadd.wrapping_add(fadd >> fshift);
            if fadd > 0x1000_0000 {
                fadd >>= 24;
                for f in &mut freq {
                    *f >>= 24;
                }
            }
            let fc = if mtfno < 4 { fadd + freq[mtfno] } else { fadd };
            let mut k = mtfno;
            while k > 3 {
                mtf[k] = mtf[k - 1];
                k -= 1;
            }
            while k > 0 && fc >= freq[k - 1] {
                mtf[k] = mtf[k - 1];
                freq[k] = freq[k - 1];
                k -= 1;
            }
            mtf[k] = sym;
            freq[k] = fc;
        }

        let Some(markerpos) = markerpos else {
            return Err(Error::InvalidBzz("missing EOB marker in block".into()));
        };
        if blocksize == 1 {
            // Empty block (only EOB).
            continue;
        }

        // Phase 2: Inverse Burrows-Wheeler Transform.
        let mut count = [0u32; 256];
        posc.clear();
        posc.extend_from_slice(&data);
        posn.clear();
        posn.resize(blocksize, 0);

        for i in 0..blocksize {
            if i == markerpos {
                posn[i] = 0;
            } else {
                let c = posc[i] as usize;
                posn[i] = count[c];
                count[c] += 1;
            }
        }

        let mut sortedpos = [0u32; 256];
        let mut acc: u32 = 1; // index 0 is the unique EOB symbol
        for i in 0..256 {
            sortedpos[i] = acc;
            acc += count[i];
        }
        if acc as usize != blocksize {
            return Err(Error::InvalidBzz("BWT symbol count mismatch".into()));
        }

        let mut k: usize = 0;
        let mut last = blocksize - 1;
        while last > 0 {
            last -= 1;
            let c = posc[k];
            data[last] = c;
            k = sortedpos[c as usize] as usize + posn[k] as usize;
            if k >= blocksize {
                return Err(Error::InvalidBzz("corrupt BWT thread index".into()));
            }
        }
        if k != markerpos {
            return Err(Error::InvalidBzz(
                "BWT thread did not terminate at EOB".into(),
            ));
        }

        out.extend_from_slice(&data[..blocksize - 1]);

        if zp.is_exhausted() {
            // Guard against infinite loops on truncated streams where EOF 1-bits decode to 0.
            // Note: in pass-through mode, all-1 input bits decode as 0, so the next blocksize
            // read will be 0 and exit cleanly, which is valid for truncated trailing padding.
            break;
        }
    }

    Ok(out)
}

/// Minimal BZZ encoder for clean-room unit and integration tests.
#[cfg(any(test, feature = "fixtures"))]
pub fn encode_bzz(input: &[u8]) -> Vec<u8> {
    use crate::zp::ExactZpEncoder;

    fn encode_raw(enc: &mut ExactZpEncoder, val: u32, bits: u32) {
        for shift in (0..bits).rev() {
            enc.encode_passthrough(((val >> shift) & 1) as u8);
        }
    }

    fn encode_bin(
        enc: &mut ExactZpEncoder,
        ctx: &mut [u8; NUM_BZZ_CONTEXTS],
        off: usize,
        val: usize,
        bits: u32,
    ) {
        let mut n = 1usize;
        for shift in (0..bits).rev() {
            let bit = ((val >> shift) & 1) as u8;
            enc.encode(bit, &mut ctx[off + n - 1]);
            n = (n << 1) | bit as usize;
        }
    }

    let mut enc = ExactZpEncoder::new();
    let mut ctx = [0u8; NUM_BZZ_CONTEXTS];

    if !input.is_empty() {
        let blocksize = input.len() + 1;
        // Build BWT over `input` with a virtual EOB (-1) at index `input.len()`.
        let mut indices: Vec<usize> = (0..blocksize).collect();
        indices.sort_by(|&a, &b| {
            let mut i = a;
            let mut j = b;
            for _ in 0..blocksize {
                let ca: i16 = if i == input.len() {
                    -1
                } else {
                    input[i] as i16
                };
                let cb: i16 = if j == input.len() {
                    -1
                } else {
                    input[j] as i16
                };
                if ca != cb {
                    return ca.cmp(&cb);
                }
                i = (i + 1) % blocksize;
                j = (j + 1) % blocksize;
            }
            std::cmp::Ordering::Equal
        });

        encode_raw(&mut enc, blocksize as u32, 24);
        // fshift = 0 -> single passthrough bit 0
        enc.encode_passthrough(0);
        let fshift = 0u32;

        let mut mtf = [0u8; 256];
        for (i, slot) in mtf.iter_mut().enumerate() {
            *slot = i as u8;
        }
        let mut freq = [0u32; 4];
        let mut fadd = 4u32;
        let mut prev_mtfno = 3usize;

        for &rot in &indices {
            let prev_idx = if rot == 0 { blocksize - 1 } else { rot - 1 };
            let mtfno = if prev_idx == input.len() {
                256
            } else {
                let sym = input[prev_idx];
                mtf.iter().position(|&x| x == sym).unwrap()
            };

            let ctxid = prev_mtfno.min(2);
            if mtfno == 0 {
                enc.encode(1, &mut ctx[ctxid]);
            } else {
                enc.encode(0, &mut ctx[ctxid]);
                if mtfno == 1 {
                    enc.encode(1, &mut ctx[ctxid + 3]);
                } else {
                    enc.encode(0, &mut ctx[ctxid + 3]);
                    let ranges: [(usize, usize, u32, usize); 7] = [
                        (6, 7, 1, 2),
                        (8, 9, 2, 4),
                        (12, 13, 3, 8),
                        (20, 21, 4, 16),
                        (36, 37, 5, 32),
                        (68, 69, 6, 64),
                        (132, 133, 7, 128),
                    ];
                    let mut coded = false;
                    for (flag_ctx, bin_off, bits, base) in ranges {
                        if mtfno < base * 2 {
                            enc.encode(1, &mut ctx[flag_ctx]);
                            encode_bin(&mut enc, &mut ctx, bin_off, mtfno - base, bits);
                            coded = true;
                            break;
                        } else {
                            enc.encode(0, &mut ctx[flag_ctx]);
                        }
                    }
                    if !coded {
                        // EOB (256): all 9 flag bits were 0.
                    }
                }
            }
            prev_mtfno = mtfno;

            if mtfno < 256 {
                let sym = mtf[mtfno];
                fadd = fadd.wrapping_add(fadd >> fshift);
                if fadd > 0x1000_0000 {
                    fadd >>= 24;
                    for f in &mut freq {
                        *f >>= 24;
                    }
                }
                let fc = if mtfno < 4 { fadd + freq[mtfno] } else { fadd };
                let mut k = mtfno;
                while k > 3 {
                    mtf[k] = mtf[k - 1];
                    k -= 1;
                }
                while k > 0 && fc >= freq[k - 1] {
                    mtf[k] = mtf[k - 1];
                    freq[k] = freq[k - 1];
                    k -= 1;
                }
                mtf[k] = sym;
                freq[k] = fc;
            }
        }
    }

    // End-of-stream blocksize = 0.
    encode_raw(&mut enc, 0, 24);
    enc.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bzz_roundtrip_text() {
        let msg = b"(maparea \"#1\" \"Go to page 1\" (rect 10 20 100 50) (border #0000ff))\n\
                    (maparea \"https://example.org\" \"External\" (rect 10 80 120 40))\n";
        let compressed = encode_bzz(msg);
        let decoded = decode_bzz(&compressed, 1024 * 1024).unwrap();
        assert_eq!(decoded, msg);
    }

    #[test]
    fn bzz_roundtrip_empty() {
        let compressed = encode_bzz(b"");
        let decoded = decode_bzz(&compressed, 1024).unwrap();
        assert!(decoded.is_empty());
    }

    #[test]
    fn bzz_rejects_limit_exceeded() {
        let msg = vec![b'A'; 4096];
        let compressed = encode_bzz(&msg);
        let err = decode_bzz(&compressed, 1024).unwrap_err();
        assert!(matches!(err, Error::LimitExceeded(_)));
    }
}
