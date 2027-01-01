//! The arithmetic decoding engine of CABAC (ITU-T H.264 9.3.3.2), which HEVC shares unchanged.
//! A context is one byte: `pStateIdx << 1 | valMPS`.
//!
//! The engine keeps codIOffset in the top bits of a 64-bit window with `count` bits read ahead
//! below it, so a renormalisation only lowers `count` and the bytes come in five at a time.

/// rangeTabLPS of table 9-44, by pStateIdx and qCodIRangeIdx.
const RANGE_LPS: [[u8; 4]; 64] = [
    [128, 176, 208, 240],
    [128, 167, 197, 227],
    [128, 158, 187, 216],
    [123, 150, 178, 205],
    [116, 142, 169, 195],
    [111, 135, 160, 185],
    [105, 128, 152, 175],
    [100, 122, 144, 166],
    [95, 116, 137, 158],
    [90, 110, 130, 150],
    [85, 104, 123, 142],
    [81, 99, 117, 135],
    [77, 94, 111, 128],
    [73, 89, 105, 122],
    [69, 85, 100, 116],
    [66, 80, 95, 110],
    [62, 76, 90, 104],
    [59, 72, 86, 99],
    [56, 69, 81, 94],
    [53, 65, 77, 89],
    [51, 62, 73, 85],
    [48, 59, 69, 80],
    [46, 56, 66, 76],
    [43, 53, 63, 72],
    [41, 50, 59, 69],
    [39, 48, 56, 65],
    [37, 45, 54, 62],
    [35, 43, 51, 59],
    [33, 41, 48, 56],
    [32, 39, 46, 53],
    [30, 37, 43, 50],
    [29, 35, 41, 48],
    [27, 33, 39, 45],
    [26, 31, 37, 43],
    [24, 30, 35, 41],
    [23, 28, 33, 39],
    [22, 27, 32, 37],
    [21, 26, 30, 35],
    [20, 24, 29, 33],
    [19, 23, 27, 31],
    [18, 22, 26, 30],
    [17, 21, 25, 28],
    [16, 20, 23, 27],
    [15, 19, 22, 25],
    [14, 18, 21, 24],
    [14, 17, 20, 23],
    [13, 16, 19, 22],
    [12, 15, 18, 21],
    [12, 14, 17, 20],
    [11, 14, 16, 19],
    [11, 13, 15, 18],
    [10, 12, 15, 17],
    [10, 12, 14, 16],
    [9, 11, 13, 15],
    [9, 11, 12, 14],
    [8, 10, 12, 14],
    [8, 9, 11, 13],
    [7, 9, 11, 12],
    [7, 9, 10, 12],
    [7, 8, 10, 11],
    [6, 8, 9, 11],
    [6, 7, 9, 10],
    [6, 7, 8, 9],
    [2, 2, 2, 2],
];

/// transIdxLPS of table 9-45.
const TRANS_LPS: [u8; 64] = [
    0, 0, 1, 2, 2, 4, 4, 5, 6, 7, 8, 9, 9, 11, 11, 12, 13, 13, 15, 15, 16, 16, 18, 18, 19, 19, 21,
    21, 22, 22, 23, 24, 24, 25, 26, 26, 27, 27, 28, 29, 29, 30, 30, 30, 31, 32, 32, 33, 33, 33, 34,
    34, 35, 35, 35, 36, 36, 36, 37, 37, 37, 38, 38, 63,
];

/// The context byte after a most probable symbol, by context byte.
const NEXT_MPS: [u8; 128] = {
    let mut next = [0u8; 128];
    let mut s = 0;
    while s < 128 {
        let state = s >> 1;
        next[s] = (if state < 62 { state + 1 } else { state } << 1 | (s & 1)) as u8;
        s += 1;
    }
    next
};

/// The context byte after a least probable symbol, by context byte.
const NEXT_LPS: [u8; 128] = {
    let mut next = [0u8; 128];
    let mut s = 0;
    while s < 128 {
        let state = s >> 1;
        // in state 0 the least probable symbol becomes the most probable one
        let mps = if state == 0 { (s & 1) ^ 1 } else { s & 1 };
        next[s] = ((TRANS_LPS[state] as usize) << 1 | mps) as u8;
        s += 1;
    }
    next
};

/// `2^34 / codIRange`, rounded up, to divide by a range with one multiplication. Exact for every
/// dividend below 2^25: the rounding adds less than `dividend * range / 2^34 < 1` to the dividend.
const RECIPROCAL: [u32; 512] = {
    let mut table = [0u32; 512];
    let mut range = 256;
    while range < 512 {
        table[range] = ((1u64 << 34) / range as u64 + 1) as u32;
        range += 1;
    }
    table
};

/// The most bypass bins `peek_bypass` gives at once.
pub const PEEKED: u32 = 16;

/// All a decision needs by context byte: the four entries of rangeTabLPS in the low bytes, then
/// the context after a most and after a least probable symbol.
const STEP: [u64; 128] = {
    let mut table = [0u64; 128];
    let mut s = 0;
    while s < 128 {
        let lps = RANGE_LPS[s >> 1];
        table[s] = u32::from_le_bytes(lps) as u64
            | (NEXT_MPS[s] as u64) << 32
            | (NEXT_LPS[s] as u64) << 40;
        s += 1;
    }
    table
};

/// The context byte for a preCtxState of 9.3.1.1, which the caller has clipped to 1..=126.
pub fn context(pre: i32) -> u8 {
    if pre <= 63 {
        ((63 - pre) << 1) as u8
    } else {
        ((pre - 64) << 1 | 1) as u8
    }
}

#[derive(Clone, Copy)]
pub struct Cabac<'a> {
    data: &'a [u8],
    /// The next byte to load; past the end of `data` zeros come in.
    next: usize,
    /// codIOffset above `count` bits read ahead.
    value: u64,
    count: i32,
    range: u32,
}

impl<'a> Cabac<'a> {
    /// The engine initialised at byte `start` of `data` (9.3.1.2).
    pub fn new(data: &'a [u8], start: usize) -> Self {
        let mut engine = Cabac {
            data,
            next: start,
            value: 0,
            count: -9,
            range: 510,
        };
        while engine.count < 48 {
            engine.value = engine.value << 8 | u64::from(engine.byte());
            engine.count += 8;
        }
        engine
    }

    fn byte(&mut self) -> u8 {
        let byte = self.data.get(self.next).copied().unwrap_or(0);
        self.next += 1;
        byte
    }

    #[inline(always)]
    fn refill(&mut self) {
        if self.count < 16 {
            self.load();
        }
    }

    fn load(&mut self) {
        let bytes = ((55 - self.count) >> 3) as usize;
        match self.data.get(self.next..self.next + 8) {
            Some(eight) => {
                let word = u64::from_be_bytes(eight.try_into().unwrap());
                self.value = self.value << (8 * bytes) | word >> (64 - 8 * bytes);
                self.next += bytes;
            }
            None => {
                for _ in 0..bytes {
                    self.value = self.value << 8 | u64::from(self.byte());
                }
            }
        }
        self.count += 8 * bytes as i32;
    }

    pub fn data(&self) -> &'a [u8] {
        self.data
    }

    /// The bits consumed from the start of `data`: the last one is the last bit in codIOffset.
    pub fn position(&self) -> usize {
        (self.next * 8).wrapping_sub(self.count as usize)
    }

    /// DecodeDecision (9.3.3.2.1).
    #[inline(always)]
    pub fn decision(&mut self, context: &mut u8) -> u32 {
        let s = usize::from(*context & 0x7F);
        let step = STEP[s];
        let lps = (step >> ((self.range >> 3) & 24)) as u32 & 0xFF;
        self.range -= lps;
        let scaled = u64::from(self.range) << self.count;
        let bin;
        if self.value < scaled {
            bin = (s & 1) as u32;
            *context = (step >> 32) as u8;
            let shift = i32::from(self.range < 256);
            self.range <<= shift;
            self.count -= shift;
        } else {
            self.value -= scaled;
            bin = (s & 1) as u32 ^ 1;
            *context = (step >> 40) as u8;
            let shift = lps.leading_zeros() - 23;
            self.range = lps << shift;
            self.count -= shift as i32;
        }
        self.refill();
        bin
    }

    /// `decision` without a branch: slower where the bin is easy to foresee, faster where it is not
    /// and the caller does not branch on it either.
    #[inline(always)]
    pub fn decision_unforeseen(&mut self, context: &mut u8) -> u32 {
        let s = u32::from(*context & 0x7F);
        let step = STEP[s as usize];
        let lps = (step >> ((self.range >> 3) & 24)) as u32 & 0xFF;
        let mps = self.range - lps;
        let scaled = u64::from(mps) << self.count;
        // all ones for the least probable symbol
        let least = u64::from(self.value >= scaled).wrapping_neg();
        self.value -= scaled & least;
        let range = mps ^ ((mps ^ lps) & least as u32);
        *context = (step >> 32 >> (least & 8)) as u8;
        let shift = range.leading_zeros() - 23;
        self.range = range << shift;
        self.count -= shift as i32;
        self.refill();
        (s ^ least as u32) & 1
    }

    /// DecodeBypass (9.3.3.2.3).
    #[inline(always)]
    pub fn bypass(&mut self) -> u32 {
        self.count -= 1;
        let scaled = u64::from(self.range) << self.count;
        // without a branch: half of these bins are signs, which nothing foresees
        let bin = u64::from(self.value >= scaled);
        self.value -= scaled & bin.wrapping_neg();
        self.refill();
        bin as u32
    }

    /// The next 16 bypass bins without consuming them, the first one on top. codIRange stays the
    /// same through bypass bins, so they are the quotient of the offset by it.
    #[inline(always)]
    pub fn peek_bypass(&self) -> u32 {
        let dividend = self.value >> (self.count - PEEKED as i32);
        let reciprocal = u64::from(RECIPROCAL[(self.range & 511) as usize]);
        // an offset not below the range, which only a broken slice starts with, reads as ones
        (dividend.saturating_mul(reciprocal) >> 34).min(0xFFFF) as u32
    }

    /// Consumes the first `count` of the `bins` that `peek_bypass` gave.
    #[inline(always)]
    pub fn skip_bypass(&mut self, bins: u32, count: u32) {
        self.count -= count as i32;
        let taken = u64::from(bins >> (PEEKED - count)) * u64::from(self.range);
        self.value -= taken << self.count;
        self.refill();
    }

    /// `count` bypass bins as a number, the first one on top; at most 32.
    #[inline(always)]
    pub fn bypass_bits(&mut self, count: u32) -> u32 {
        let mut value = 0;
        let mut left = count;
        while left > 0 {
            let taken = left.min(PEEKED);
            let bins = self.peek_bypass();
            self.skip_bypass(bins, taken);
            value = (u64::from(value) << taken) as u32 | bins >> (PEEKED - taken);
            left -= taken;
        }
        value
    }

    /// DecodeTerminate (9.3.3.2.2). After a 1 the engine stops; `position` then names the bit
    /// that ends the arithmetic code.
    pub fn terminate(&mut self) -> u32 {
        self.range -= 2;
        let scaled = u64::from(self.range) << self.count;
        if self.value >= scaled {
            return 1;
        }
        if self.range < 256 {
            self.range <<= 1;
            self.count -= 1;
            self.refill();
        }
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The encoder of 9.3.4, to make streams whose bins are known.
    struct Encoder {
        low: u32,
        range: u32,
        outstanding: u32,
        first: bool,
        bits: Vec<bool>,
    }

    impl Encoder {
        fn new() -> Self {
            Encoder {
                low: 0,
                range: 510,
                outstanding: 0,
                first: true,
                bits: Vec::new(),
            }
        }

        fn put(&mut self, bit: bool) {
            if self.first {
                self.first = false;
            } else {
                self.bits.push(bit);
            }
            for _ in 0..self.outstanding {
                self.bits.push(!bit);
            }
            self.outstanding = 0;
        }

        fn renorm(&mut self) {
            while self.range < 256 {
                if self.low < 256 {
                    self.put(false);
                } else if self.low >= 512 {
                    self.low -= 512;
                    self.put(true);
                } else {
                    self.low -= 256;
                    self.outstanding += 1;
                }
                self.range <<= 1;
                self.low <<= 1;
            }
        }

        fn decision(&mut self, context: &mut u8, bin: u32) {
            let s = *context as usize;
            let lps = u32::from(RANGE_LPS[s >> 1][((self.range >> 6) & 3) as usize]);
            self.range -= lps;
            if bin != (s & 1) as u32 {
                self.low += self.range;
                self.range = lps;
                *context = NEXT_LPS[s];
            } else {
                *context = NEXT_MPS[s];
            }
            self.renorm();
        }

        fn bypass(&mut self, bin: u32) {
            self.low <<= 1;
            if bin == 1 {
                self.low += self.range;
            }
            if self.low >= 1024 {
                self.put(true);
                self.low -= 1024;
            } else if self.low < 512 {
                self.put(false);
            } else {
                self.low -= 512;
                self.outstanding += 1;
            }
        }

        fn terminate(&mut self, bin: u32) {
            self.range -= 2;
            if bin == 1 {
                self.low += self.range;
                // EncodeFlush
                self.range = 2;
                self.renorm();
                self.put((self.low >> 9) & 1 == 1);
                let last = ((self.low >> 7) & 3) | 1;
                self.bits.push(last & 2 == 2);
                self.bits.push(last & 1 == 1);
            } else {
                self.renorm();
            }
        }

        fn bytes(&self) -> Vec<u8> {
            let mut bytes = vec![0u8; self.bits.len().div_ceil(8)];
            for (i, &bit) in self.bits.iter().enumerate() {
                if bit {
                    bytes[i / 8] |= 0x80 >> (i % 8);
                }
            }
            bytes
        }
    }

    /// A fixed pseudo-random sequence, so the test is the same on every run.
    fn noise(seed: &mut u64) -> u32 {
        *seed = seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (*seed >> 33) as u32
    }

    #[test]
    fn what_the_encoder_of_the_standard_writes_decodes_to_the_same_bins() {
        let mut seed = 7;
        let mut encoder = Encoder::new();
        let mut contexts = [context(40), context(70), context(5), context(126)];
        let mut script = Vec::new();
        for _ in 0..20_000 {
            let kind = noise(&mut seed) % 10;
            let which = (noise(&mut seed) % 4) as usize;
            // skewed bins, so the states wander far from the middle
            let bin = u32::from(noise(&mut seed) % 100 < [90, 10, 50, 97][which]);
            match kind {
                0 => encoder.bypass(bin),
                1 => encoder.terminate(0),
                _ => encoder.decision(&mut contexts[which], bin),
            }
            script.push((kind, which, bin));
        }
        encoder.terminate(1);
        let stream = encoder.bytes();
        let end = encoder.bits.len();

        let mut contexts = [context(40), context(70), context(5), context(126)];
        let mut decoder = Cabac::new(&stream, 0);
        for (step, &(kind, which, bin)) in script.iter().enumerate() {
            let got = match kind {
                0 => decoder.bypass(),
                1 => decoder.terminate(),
                _ => decoder.decision(&mut contexts[which]),
            };
            let want = if kind == 1 { 0 } else { bin };
            assert_eq!(got, want, "bin {step}");
        }
        assert_eq!(decoder.terminate(), 1);
        // the last bit the engine took is the last one the encoder wrote, the stop bit
        assert_eq!(decoder.position(), end);
        assert!(encoder.bits[end - 1]);
    }

    #[test]
    fn a_decision_without_a_branch_reads_the_same_bins() {
        let mut seed = 11;
        let stream: Vec<u8> = (0..4000).map(|_| noise(&mut seed) as u8).collect();
        let (mut plain, mut other) = (Cabac::new(&stream, 0), Cabac::new(&stream, 0));
        let mut contexts = [[context(40), context(70), context(5), context(126)]; 2];
        while plain.position() < stream.len() * 8 {
            let which = (noise(&mut seed) % 4) as usize;
            let want = plain.decision(&mut contexts[0][which]);
            assert_eq!(other.decision_unforeseen(&mut contexts[1][which]), want);
            assert_eq!(contexts[0], contexts[1]);
            assert_eq!(other.position(), plain.position());
        }
    }

    #[test]
    fn bypass_bins_read_at_once_are_those_read_one_by_one() {
        let mut seed = 13;
        // an offset of 511, which no whole slice starts with, and ones a slice may start with
        for start in [0xFF, 0x00, 0x5A, 0xFE] {
            let mut stream = vec![start; 2];
            stream.extend((0..4000).map(|_| noise(&mut seed) as u8));
            let (mut single, mut batch) = (Cabac::new(&stream, 0), Cabac::new(&stream, 0));
            let mut contexts = [context(60); 2];
            let rounds = if start == 0xFF { 1 } else { 1500 };
            for _ in 0..rounds {
                let count = noise(&mut seed) % 33;
                let want = (0..count).fold(0, |value, _| value << 1 | single.bypass());
                assert_eq!(batch.bypass_bits(count), want, "{count} bins");
                assert_eq!(batch.position(), single.position());
                // changes the range the next bins are divided by
                let bin = single.decision(&mut contexts[0]);
                assert_eq!(batch.decision(&mut contexts[1]), bin);
            }
        }
    }

    #[test]
    fn contexts_start_where_the_standard_puts_them() {
        assert_eq!(context(1), 62 << 1);
        assert_eq!(context(63), 0);
        assert_eq!(context(64), 1);
        assert_eq!(context(126), 62 << 1 | 1);
    }

    #[test]
    fn state_zero_swaps_the_most_probable_symbol() {
        assert_eq!(NEXT_LPS[0], 1);
        assert_eq!(NEXT_LPS[1], 0);
        assert_eq!(NEXT_MPS[62 << 1], 62 << 1);
        assert_eq!(NEXT_MPS[63 << 1 | 1], 63 << 1 | 1);
    }
}
