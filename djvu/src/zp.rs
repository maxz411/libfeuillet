//! Z'-Coder (ZP-Coder) adaptive binary arithmetic decoder.
//!
//! Implemented from the LizardTech DjVu v3 Reference (Appendix 3) and
//! Bottou, Howard & Bengio (1998), "The Z-Coder Adaptive Binary Coder".

/// Probability adaptation state entry from DjVu v3 Reference Table 9.
#[derive(Clone, Copy)]
struct ZpState {
    /// Interval reduction Δ_k on MPS.
    delta: u16,
    /// Adaptation threshold θ_k on MPS renormalization.
    theta: u16,
    /// Next state μ_k on MPS adaptation.
    mu: u8,
    /// Next state λ_k on LPS.
    lam: u8,
}

const fn s(delta: u16, theta: u16, mu: u8, lam: u8) -> ZpState {
    ZpState {
        delta,
        theta,
        mu,
        lam,
    }
}

/// 251-state probability adaptation table (DjVu v3 Reference, Appendix 3, Table 9).
static ZP_TABLE: [ZpState; 251] = [
    s(0x8000, 0x0000, 84, 145),  // 0
    s(0x8000, 0x0000, 3, 4),     // 1
    s(0x8000, 0x0000, 4, 3),     // 2
    s(0x6BBD, 0x10A5, 5, 1),     // 3
    s(0x6BBD, 0x10A5, 6, 2),     // 4
    s(0x5D45, 0x1F28, 7, 3),     // 5
    s(0x5D45, 0x1F28, 8, 4),     // 6
    s(0x51B9, 0x2BD3, 9, 5),     // 7
    s(0x51B9, 0x2BD3, 10, 6),    // 8
    s(0x4813, 0x36E3, 11, 7),    // 9
    s(0x4813, 0x36E3, 12, 8),    // 10
    s(0x3FD5, 0x408C, 13, 9),    // 11
    s(0x3FD5, 0x408C, 14, 10),   // 12
    s(0x38B1, 0x48FD, 15, 11),   // 13
    s(0x38B1, 0x48FD, 16, 12),   // 14
    s(0x3275, 0x505D, 17, 13),   // 15
    s(0x3275, 0x505D, 18, 14),   // 16
    s(0x2CFD, 0x56D0, 19, 15),   // 17
    s(0x2CFD, 0x56D0, 20, 16),   // 18
    s(0x2825, 0x5C71, 21, 17),   // 19
    s(0x2825, 0x5C71, 22, 18),   // 20
    s(0x23AB, 0x615B, 23, 19),   // 21
    s(0x23AB, 0x615B, 24, 20),   // 22
    s(0x1F87, 0x65A5, 25, 21),   // 23
    s(0x1F87, 0x65A5, 26, 22),   // 24
    s(0x1BBB, 0x6962, 27, 23),   // 25
    s(0x1BBB, 0x6962, 28, 24),   // 26
    s(0x1845, 0x6CA2, 29, 25),   // 27
    s(0x1845, 0x6CA2, 30, 26),   // 28
    s(0x1523, 0x6F74, 31, 27),   // 29
    s(0x1523, 0x6F74, 32, 28),   // 30
    s(0x1253, 0x71E6, 33, 29),   // 31
    s(0x1253, 0x71E6, 34, 30),   // 32
    s(0x0FCF, 0x7404, 35, 31),   // 33
    s(0x0FCF, 0x7404, 36, 32),   // 34
    s(0x0D95, 0x75D6, 37, 33),   // 35
    s(0x0D95, 0x75D6, 38, 34),   // 36
    s(0x0B9D, 0x7768, 39, 35),   // 37
    s(0x0B9D, 0x7768, 40, 36),   // 38
    s(0x09E3, 0x78C2, 41, 37),   // 39
    s(0x09E3, 0x78C2, 42, 38),   // 40
    s(0x0861, 0x79EA, 43, 39),   // 41
    s(0x0861, 0x79EA, 44, 40),   // 42
    s(0x0711, 0x7AE7, 45, 41),   // 43
    s(0x0711, 0x7AE7, 46, 42),   // 44
    s(0x05F1, 0x7BBE, 47, 43),   // 45
    s(0x05F1, 0x7BBE, 48, 44),   // 46
    s(0x04F9, 0x7C75, 49, 45),   // 47
    s(0x04F9, 0x7C75, 50, 46),   // 48
    s(0x0425, 0x7D0F, 51, 47),   // 49
    s(0x0425, 0x7D0F, 52, 48),   // 50
    s(0x0371, 0x7D91, 53, 49),   // 51
    s(0x0371, 0x7D91, 54, 50),   // 52
    s(0x02D9, 0x7DFE, 55, 51),   // 53
    s(0x02D9, 0x7DFE, 56, 52),   // 54
    s(0x0259, 0x7E5A, 57, 53),   // 55
    s(0x0259, 0x7E5A, 58, 54),   // 56
    s(0x01ED, 0x7EA6, 59, 55),   // 57
    s(0x01ED, 0x7EA6, 60, 56),   // 58
    s(0x0193, 0x7EE6, 61, 57),   // 59
    s(0x0193, 0x7EE6, 62, 58),   // 60
    s(0x0149, 0x7F1A, 63, 59),   // 61
    s(0x0149, 0x7F1A, 64, 60),   // 62
    s(0x010B, 0x7F45, 65, 61),   // 63
    s(0x010B, 0x7F45, 66, 62),   // 64
    s(0x00D5, 0x7F6B, 67, 63),   // 65
    s(0x00D5, 0x7F6B, 68, 64),   // 66
    s(0x00A5, 0x7F8D, 69, 65),   // 67
    s(0x00A5, 0x7F8D, 70, 66),   // 68
    s(0x007B, 0x7FAA, 71, 67),   // 69
    s(0x007B, 0x7FAA, 72, 68),   // 70
    s(0x0057, 0x7FC3, 73, 69),   // 71
    s(0x0057, 0x7FC3, 74, 70),   // 72
    s(0x003B, 0x7FD7, 75, 71),   // 73
    s(0x003B, 0x7FD7, 76, 72),   // 74
    s(0x0023, 0x7FE7, 77, 73),   // 75
    s(0x0023, 0x7FE7, 78, 74),   // 76
    s(0x0013, 0x7FF2, 79, 75),   // 77
    s(0x0013, 0x7FF2, 80, 76),   // 78
    s(0x0007, 0x7FFA, 81, 77),   // 79
    s(0x0007, 0x7FFA, 82, 78),   // 80
    s(0x0001, 0x7FFF, 81, 79),   // 81
    s(0x0001, 0x7FFF, 82, 80),   // 82
    s(0x5695, 0x0000, 9, 85),    // 83
    s(0x24EE, 0x0000, 86, 226),  // 84
    s(0x8000, 0x0000, 5, 6),     // 85
    s(0x0D30, 0x0000, 88, 176),  // 86
    s(0x481A, 0x0000, 89, 143),  // 87
    s(0x0481, 0x0000, 90, 138),  // 88
    s(0x3579, 0x0000, 91, 141),  // 89
    s(0x017A, 0x0000, 92, 112),  // 90
    s(0x24EF, 0x0000, 93, 135),  // 91
    s(0x007B, 0x0000, 94, 104),  // 92
    s(0x1978, 0x0000, 95, 133),  // 93
    s(0x0028, 0x0000, 96, 100),  // 94
    s(0x10CA, 0x0000, 97, 129),  // 95
    s(0x000D, 0x0000, 82, 98),   // 96
    s(0x0B5D, 0x0000, 99, 127),  // 97
    s(0x0034, 0x0000, 76, 72),   // 98
    s(0x078A, 0x0000, 101, 125), // 99
    s(0x00A0, 0x0000, 70, 102),  // 100
    s(0x050F, 0x0000, 103, 123), // 101
    s(0x0117, 0x0000, 66, 60),   // 102
    s(0x0358, 0x0000, 105, 121), // 103
    s(0x01EA, 0x0000, 106, 110), // 104
    s(0x0234, 0x0000, 107, 119), // 105
    s(0x0144, 0x0000, 66, 108),  // 106
    s(0x0173, 0x0000, 109, 117), // 107
    s(0x0234, 0x0000, 60, 54),   // 108
    s(0x00F5, 0x0000, 111, 115), // 109
    s(0x0353, 0x0000, 56, 48),   // 110
    s(0x00A1, 0x0000, 69, 113),  // 111
    s(0x05C5, 0x0000, 114, 134), // 112
    s(0x011A, 0x0000, 65, 59),   // 113
    s(0x03CF, 0x0000, 116, 132), // 114
    s(0x01AA, 0x0000, 61, 55),   // 115
    s(0x0285, 0x0000, 118, 130), // 116
    s(0x0286, 0x0000, 57, 51),   // 117
    s(0x01AB, 0x0000, 120, 128), // 118
    s(0x03D3, 0x0000, 53, 47),   // 119
    s(0x011A, 0x0000, 122, 126), // 120
    s(0x05C5, 0x0000, 49, 41),   // 121
    s(0x00BA, 0x0000, 124, 62),  // 122
    s(0x08AD, 0x0000, 43, 37),   // 123
    s(0x007A, 0x0000, 72, 66),   // 124
    s(0x0CCC, 0x0000, 39, 31),   // 125
    s(0x01EB, 0x0000, 60, 54),   // 126
    s(0x1302, 0x0000, 33, 25),   // 127
    s(0x02E6, 0x0000, 56, 50),   // 128
    s(0x1B81, 0x0000, 29, 131),  // 129
    s(0x045E, 0x0000, 52, 46),   // 130
    s(0x24EF, 0x0000, 23, 17),   // 131
    s(0x0690, 0x0000, 48, 40),   // 132
    s(0x2865, 0x0000, 23, 15),   // 133
    s(0x09DE, 0x0000, 42, 136),  // 134
    s(0x3987, 0x0000, 137, 7),   // 135
    s(0x0DC8, 0x0000, 38, 32),   // 136
    s(0x2C99, 0x0000, 21, 139),  // 137
    s(0x10CA, 0x0000, 140, 172), // 138
    s(0x3B5F, 0x0000, 15, 9),    // 139
    s(0x0B5D, 0x0000, 142, 170), // 140
    s(0x5695, 0x0000, 9, 85),    // 141
    s(0x078A, 0x0000, 144, 168), // 142
    s(0x8000, 0x0000, 141, 248), // 143
    s(0x050F, 0x0000, 146, 166), // 144
    s(0x24EE, 0x0000, 147, 247), // 145
    s(0x0358, 0x0000, 148, 164), // 146
    s(0x0D30, 0x0000, 149, 197), // 147
    s(0x0234, 0x0000, 150, 162), // 148
    s(0x0481, 0x0000, 151, 95),  // 149
    s(0x0173, 0x0000, 152, 160), // 150
    s(0x017A, 0x0000, 153, 173), // 151
    s(0x00F5, 0x0000, 154, 158), // 152
    s(0x007B, 0x0000, 155, 165), // 153
    s(0x00A1, 0x0000, 70, 156),  // 154
    s(0x0028, 0x0000, 157, 161), // 155
    s(0x011A, 0x0000, 66, 60),   // 156
    s(0x000D, 0x0000, 81, 159),  // 157
    s(0x01AA, 0x0000, 62, 56),   // 158
    s(0x0034, 0x0000, 75, 71),   // 159
    s(0x0286, 0x0000, 58, 52),   // 160
    s(0x00A0, 0x0000, 69, 163),  // 161
    s(0x03D3, 0x0000, 54, 48),   // 162
    s(0x0117, 0x0000, 65, 59),   // 163
    s(0x05C5, 0x0000, 50, 42),   // 164
    s(0x01EA, 0x0000, 167, 171), // 165
    s(0x08AD, 0x0000, 44, 38),   // 166
    s(0x0144, 0x0000, 65, 169),  // 167
    s(0x0CCC, 0x0000, 40, 32),   // 168
    s(0x0234, 0x0000, 59, 53),   // 169
    s(0x1302, 0x0000, 34, 26),   // 170
    s(0x0353, 0x0000, 55, 47),   // 171
    s(0x1B81, 0x0000, 30, 174),  // 172
    s(0x05C5, 0x0000, 175, 193), // 173
    s(0x24EF, 0x0000, 24, 18),   // 174
    s(0x03CF, 0x0000, 177, 191), // 175
    s(0x2B74, 0x0000, 178, 222), // 176
    s(0x0285, 0x0000, 179, 189), // 177
    s(0x201D, 0x0000, 180, 218), // 178
    s(0x01AB, 0x0000, 181, 187), // 179
    s(0x1715, 0x0000, 182, 216), // 180
    s(0x011A, 0x0000, 183, 185), // 181
    s(0x0FB7, 0x0000, 184, 214), // 182
    s(0x00BA, 0x0000, 69, 61),   // 183
    s(0x0A67, 0x0000, 186, 212), // 184
    s(0x01EB, 0x0000, 59, 53),   // 185
    s(0x06E7, 0x0000, 188, 210), // 186
    s(0x02E6, 0x0000, 55, 49),   // 187
    s(0x0496, 0x0000, 190, 208), // 188
    s(0x045E, 0x0000, 51, 45),   // 189
    s(0x030D, 0x0000, 192, 206), // 190
    s(0x0690, 0x0000, 47, 39),   // 191
    s(0x0206, 0x0000, 194, 204), // 192
    s(0x09DE, 0x0000, 41, 195),  // 193
    s(0x0155, 0x0000, 196, 202), // 194
    s(0x0DC8, 0x0000, 37, 31),   // 195
    s(0x00E1, 0x0000, 198, 200), // 196
    s(0x2B74, 0x0000, 199, 243), // 197
    s(0x0094, 0x0000, 72, 64),   // 198
    s(0x201D, 0x0000, 201, 239), // 199
    s(0x0188, 0x0000, 62, 56),   // 200
    s(0x1715, 0x0000, 203, 237), // 201
    s(0x0252, 0x0000, 58, 52),   // 202
    s(0x0FB7, 0x0000, 205, 235), // 203
    s(0x0383, 0x0000, 54, 48),   // 204
    s(0x0A67, 0x0000, 207, 233), // 205
    s(0x0547, 0x0000, 50, 44),   // 206
    s(0x06E7, 0x0000, 209, 231), // 207
    s(0x07E2, 0x0000, 46, 38),   // 208
    s(0x0496, 0x0000, 211, 229), // 209
    s(0x0BC0, 0x0000, 40, 34),   // 210
    s(0x030D, 0x0000, 213, 227), // 211
    s(0x1178, 0x0000, 36, 28),   // 212
    s(0x0206, 0x0000, 215, 225), // 213
    s(0x19DA, 0x0000, 30, 22),   // 214
    s(0x0155, 0x0000, 217, 223), // 215
    s(0x24EF, 0x0000, 26, 16),   // 216
    s(0x00E1, 0x0000, 219, 221), // 217
    s(0x320E, 0x0000, 20, 220),  // 218
    s(0x0094, 0x0000, 71, 63),   // 219
    s(0x432A, 0x0000, 14, 8),    // 220
    s(0x0188, 0x0000, 61, 55),   // 221
    s(0x447D, 0x0000, 14, 224),  // 222
    s(0x0252, 0x0000, 57, 51),   // 223
    s(0x5ECE, 0x0000, 8, 2),     // 224
    s(0x0383, 0x0000, 53, 47),   // 225
    s(0x8000, 0x0000, 228, 87),  // 226
    s(0x0547, 0x0000, 49, 43),   // 227
    s(0x481A, 0x0000, 230, 246), // 228
    s(0x07E2, 0x0000, 45, 37),   // 229
    s(0x3579, 0x0000, 232, 244), // 230
    s(0x0BC0, 0x0000, 39, 33),   // 231
    s(0x24EF, 0x0000, 234, 238), // 232
    s(0x1178, 0x0000, 35, 27),   // 233
    s(0x1978, 0x0000, 138, 236), // 234
    s(0x19DA, 0x0000, 29, 21),   // 235
    s(0x2865, 0x0000, 24, 16),   // 236
    s(0x24EF, 0x0000, 25, 15),   // 237
    s(0x3987, 0x0000, 240, 8),   // 238
    s(0x320E, 0x0000, 19, 241),  // 239
    s(0x2C99, 0x0000, 22, 242),  // 240
    s(0x432A, 0x0000, 13, 7),    // 241
    s(0x3B5F, 0x0000, 16, 10),   // 242
    s(0x447D, 0x0000, 13, 245),  // 243
    s(0x5695, 0x0000, 10, 2),    // 244
    s(0x5ECE, 0x0000, 7, 1),     // 245
    s(0x8000, 0x0000, 244, 83),  // 246
    s(0x8000, 0x0000, 249, 250), // 247
    s(0x5695, 0x0000, 10, 2),    // 248
    s(0x481A, 0x0000, 89, 143),  // 249
    s(0x481A, 0x0000, 230, 246), // 250
];

/// Adaptive binary arithmetic decoder for DjVu's Z'-Coder.
pub struct ZpDecoder<'a> {
    data: &'a [u8],
    pos: usize,
    overrun: usize,
    a: u32,
    c: u32,
    fence: u32,
    bitbuf: u32,
    bitcnt: u32,
}

impl<'a> ZpDecoder<'a> {
    /// Creates a new Z'-Coder decoder reading from `data`.
    pub fn new(data: &'a [u8]) -> Self {
        let mut dec = Self {
            data,
            pos: 0,
            overrun: 0,
            a: 0,
            c: 0,
            fence: 0,
            bitbuf: 0,
            bitcnt: 0,
        };
        let b0 = dec.next_byte() as u32;
        let b1 = dec.next_byte() as u32;
        dec.c = (b0 << 8) | b1;
        dec.fence = dec.c.min(0x7FFF);
        dec
    }

    /// Returns whether the decoder has read well past the end of input (runaway guard).
    #[inline]
    pub fn is_exhausted(&self) -> bool {
        self.overrun > 16
    }

    /// Returns the number of bytes read from the input slice (clamped to `data.len()`).
    #[inline]
    #[allow(dead_code)]
    pub fn bytes_consumed(&self) -> usize {
        self.pos
    }

    #[inline(always)]
    fn next_byte(&mut self) -> u8 {
        if let Some(&b) = self.data.get(self.pos) {
            self.pos += 1;
            b
        } else {
            // Spec §12.1: bits past end of chunk are assumed to be 1.
            self.overrun = self.overrun.saturating_add(1);
            0xFF
        }
    }

    #[inline(always)]
    fn next_bit(&mut self) -> u32 {
        if self.bitcnt == 0 {
            self.bitbuf = self.next_byte() as u32;
            self.bitcnt = 8;
        }
        self.bitcnt -= 1;
        (self.bitbuf >> self.bitcnt) & 1
    }

    #[inline(always)]
    fn renormalize(&mut self) {
        while self.a >= 0x8000 {
            self.a = (self.a << 1) - 0x10000;
            self.c = (self.c << 1) - 0x10000 + self.next_bit();
        }
        self.fence = self.c.min(0x7FFF);
    }

    /// Decodes a single context-modeled bit (0 or 1), updating `ctx`.
    #[inline(always)]
    pub fn decode(&mut self, ctx: &mut u8) -> u8 {
        let k = *ctx as usize;
        // All transitions in ZP_TABLE remain in 0..251, but clamp defensively if ever needed.
        let st = ZP_TABLE[k];
        let z = self.a + st.delta as u32;
        if z <= self.fence {
            self.a = z;
            return (k & 1) as u8;
        }
        self.decode_slow(ctx, z)
    }

    #[cold]
    #[inline(never)]
    fn decode_slow(&mut self, ctx: &mut u8, mut z: u32) -> u8 {
        let k = *ctx as usize;
        let st = ZP_TABLE[k];
        let d = 0x6000 + ((z + self.a) >> 2);
        if z > d {
            z = d;
        }
        let bit = if self.c >= z {
            if z >= 0x8000 && self.a >= st.theta as u32 {
                *ctx = st.mu;
            }
            self.a = z;
            (k & 1) as u8
        } else {
            self.a = self.a + 0x10000 - z;
            self.c = self.c + 0x10000 - z;
            *ctx = st.lam;
            1 - (k & 1) as u8
        };
        self.renormalize();
        bit
    }

    /// Decodes a single equiprobable bit in pass-through mode (no context).
    #[inline(always)]
    pub fn decode_passthrough(&mut self) -> u8 {
        let z = 0x8000 + ((self.a + self.a + self.a) >> 3);
        let bit = if self.c >= z {
            self.a = z;
            0
        } else {
            self.a = self.a + 0x10000 - z;
            self.c = self.c + 0x10000 - z;
            1
        };
        self.renormalize();
        bit
    }
}

/// Exact arbitrary-precision Z'-Coder encoder for test fixture generation.
/// Maintains exact [lo, hi) dyadic bounds so encoding is guaranteed to be the
/// exact mathematical inverse of `ZpDecoder` without subtle carry edge cases.
#[cfg(any(test, feature = "fixtures"))]
pub(crate) struct ExactZpEncoder {
    a: u32,
    lo: u64,
    bits_out: Vec<u8>,
    pending_ones: usize,
    has_lead: bool,
    lead_bit: u8,
}

#[cfg(any(test, feature = "fixtures"))]
impl ExactZpEncoder {
    pub fn new() -> Self {
        Self {
            a: 0,
            lo: 0,
            bits_out: Vec::new(),
            pending_ones: 0,
            has_lead: false,
            lead_bit: 0,
        }
    }

    fn push_bit_with_carry(&mut self, carry: bool, bit: u8) {
        if carry {
            // Add 1 to the already-buffered bits: flip lead_bit (must be 0) to 1 and all pending 1s to 0.
            debug_assert!(self.has_lead);
            self.bits_out.push(self.lead_bit + 1);
            for _ in 0..self.pending_ones {
                self.bits_out.push(0);
            }
            self.pending_ones = 0;
            self.lead_bit = bit;
            return;
        }
        if !self.has_lead {
            self.has_lead = true;
            self.lead_bit = bit;
        } else if bit == 1 {
            self.pending_ones += 1;
        } else {
            self.bits_out.push(self.lead_bit);
            for _ in 0..self.pending_ones {
                self.bits_out.push(1);
            }
            self.pending_ones = 0;
            self.lead_bit = 0;
        }
    }

    fn renorm(&mut self) {
        // Invariant: decoder interval is [A, 0x10000) scaled into [lo, lo + (0x10000 - A)).
        // Actually in ZpDecoder:
        //   MPS: A' = Z, C' = C           => subinterval is [Z, 0x10000) => lo' = lo + (Z - A)
        //   LPS: A' = A + (0x10000 - Z), C' = C + (0x10000 - Z)
        //        => subinterval [A, Z) shifted up by (0x10000 - Z), width Z - A => lo' = lo
        //   Renorm (while A >= 0x8000):
        //     A' = 2A - 0x10000, C' = 2C - 0x10000 + next_bit
        //     Notice C = lo + A (Wait: when C >= A, C - A is the offset inside [0, 0x10000 - A)!).
        //     In renorm: C' - A' = 2(C - A) + next_bit!
        //     And C = 0x10000 * (emitted prefix) + lo_rem + A!
        //     Wait: at renorm, `lo` is the exact lower bound of `C` in [0, 0x10000), wait:
        //     If C starts at `lo + A` (where `lo` in [0, 0x10000 - A)):
        //       Wait: on MPS: `C >= Z` => `lo_new = lo + (Z - A)`, since `C = (lo + A) = (lo + Z - A) + A_old`?
        //       Let's check directly: let `C_real = prefix + (lo + A) * 2^(-16 - emitted)`.
        //       When MPS: `A_new = Z`, `C` unchanged => `lo_new = lo` (WAIT: `lo_new + A_new = lo + Z`!
        //         Wait: `C` is unchanged, so `C_low` moves UP from `A` to `Z`!
        //         If `lo` stores `C_min` (with `A <= C_min < 0x10000`):
        //           Initially `A = 0, C_min = 0, C_max = 0x10000`.
        //           MPS: `C_min` increases by `Z - A` (`C_min += Z - A`), `A = Z`.
        //           LPS: `C_min` unchanged, `A = A + 0x10000 - Z`, wait: in decoder `C' = C + (0x10000 - Z)`,
        //                so `C_min' = C_min + (0x10000 - Z)`? NO! `C_min` is the ACTUAL code stream value!
        //                In decoder: `C_actual` is shifted: `C_new = C + 0x10000 - Z`, so
        //                if `C` was in `[C_base, C_base + Z - A)`, then `C_new` is in `[C_base + 0x10000 - Z, C_base + 0x10000 - A)`.
        //                Wait: `C_base` starts at `A`!
        //                Let `base = 0` represent `C - A` (the offset of `C` above `A`, in `[0, 0x10000 - A)`).
        //                Check MPS: `C >= Z` <=> `C - A >= Z - A`. New `C' - A' = C - Z = (C - A) - (Z - A)`!
        //                  So `C - A` is in `[Z - A, 0x10000 - A)` -> `lo` increases by `Z - A`!
        //                Check LPS: `C < Z` <=> `C - A < Z - A`. New `C' - A' = (C + 0x10000 - Z) - (A + 0x10000 - Z) = C - A`!
        //                  So `C - A` is in `[0, Z - A)` -> `lo` is UNCHANGED!
        //                Check Renorm (`A >= 0x8000`):
        //                  `C' - A' = (2C - 0x10000 + bit) - (2A - 0x10000) = 2(C - A) + bit`!
        //                  SO `lo` SIMPLY SHIFTS LEFT BY 1, EMITTING BIT 15 (WITH CARRY FROM BIT 16)!!
        while self.a >= 0x8000 {
            let carry = (self.lo >> 16) != 0;
            let bit = ((self.lo >> 15) & 1) as u8;
            self.push_bit_with_carry(carry, bit);
            self.lo = (self.lo & 0x7FFF) << 1;
            self.a = (self.a << 1) - 0x10000;
        }
    }

    pub fn encode(&mut self, bit: u8, ctx: &mut u8) {
        let k = *ctx as usize;
        let st = ZP_TABLE[k];
        let mut z = self.a + st.delta as u32;
        if z >= 0x8000 || (bit & 1) != (k & 1) as u8 {
            let d = 0x6000 + ((z + self.a) >> 2);
            if z > d {
                z = d;
            }
        }
        if (bit & 1) == (k & 1) as u8 {
            self.lo += (z - self.a) as u64;
            if z >= 0x8000 && self.a >= st.theta as u32 {
                *ctx = st.mu;
            }
            self.a = z;
        } else {
            *ctx = st.lam;
            self.a = self.a + 0x10000 - z;
        }
        self.renorm();
    }

    pub fn encode_passthrough(&mut self, bit: u8) {
        let z = 0x8000 + ((self.a + self.a + self.a) >> 3);
        if (bit & 1) == 0 {
            self.lo += (z - self.a) as u64;
            self.a = z;
        } else {
            self.a = self.a + 0x10000 - z;
        }
        self.renorm();
    }

    pub fn finish(mut self) -> Vec<u8> {
        // Choose a point strictly inside [lo, lo + (0x10000 - a)):
        // Adding 0x8000 - (a / 2) is guaranteed < 0x10000 - a since a < 0x8000.
        // Even simpler: flush 16 bits of `lo + ((0x10000 - a) >> 1)`!
        self.lo += ((0x10000 - self.a) >> 1) as u64;
        for _ in 0..16 {
            let carry = (self.lo >> 16) != 0;
            let bit = ((self.lo >> 15) & 1) as u8;
            self.push_bit_with_carry(carry, bit);
            self.lo = (self.lo & 0x7FFF) << 1;
        }
        if self.has_lead {
            self.bits_out.push(self.lead_bit);
            for _ in 0..self.pending_ones {
                self.bits_out.push(1);
            }
        }
        let mut bytes = Vec::with_capacity(self.bits_out.len().div_ceil(8));
        for chunk in self.bits_out.chunks(8) {
            let mut b = 0u8;
            for (i, &bit) in chunk.iter().enumerate() {
                b |= (bit & 1) << (7 - i);
            }
            // Pad trailing bits with 1s (matching ZpDecoder EOF convention).
            if chunk.len() < 8 {
                b |= (1u8 << (8 - chunk.len())) - 1;
            }
            bytes.push(b);
        }
        bytes
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zp_roundtrip_passthrough_and_contexts() {
        let mut enc = ExactZpEncoder::new();
        let mut ectx = [0u8; 8];
        let mut expected = Vec::new();
        let mut state: u32 = 0x1234_5678;
        for i in 0..4000 {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let mode = i % 5;
            let bit = match mode {
                0 => ((state >> 24) & 1) as u8,
                1 => u8::from((state >> 16).is_multiple_of(10)),
                2 => u8::from(!(state >> 16).is_multiple_of(10)),
                3 => u8::from((state >> 16).is_multiple_of(50)),
                _ => ((state >> 20) & 1) as u8,
            };
            expected.push((mode, bit));
            if mode == 4 {
                enc.encode_passthrough(bit);
            } else {
                enc.encode(bit, &mut ectx[mode]);
            }
        }
        let bytes = enc.finish();
        let mut dec = ZpDecoder::new(&bytes);
        let mut dctx = [0u8; 8];
        for (idx, (mode, want)) in expected.into_iter().enumerate() {
            let got = if mode == 4 {
                dec.decode_passthrough()
            } else {
                dec.decode(&mut dctx[mode])
            };
            assert_eq!(got, want, "mismatch at symbol {idx}");
        }
    }
}
