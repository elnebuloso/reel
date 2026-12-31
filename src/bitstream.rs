// SPDX-License-Identifier: LGPL-2.1-or-later
//
// Derived from FFmpeg 6.1.1, rewritten in Rust and changed for reel in 2026. From:
//   libavcodec/h2645_parse.c, which names no authors

//! The bits of an H.264 or HEVC NAL unit: its payload without emulation prevention bytes, read
//! most significant bit first, with the Exp-Golomb codes both standards share.

/// The RBSP of a NAL unit, in `scratch` only when it held emulation prevention bytes. As in
/// ffmpeg's `ff_h2645_extract_rbsp`, a start code inside the unit ends it.
pub fn rbsp<'a>(nal: &'a [u8], scratch: &'a mut Vec<u8>) -> &'a [u8] {
    let Some(first) = escape_or_start(nal, 0) else {
        return nal;
    };
    if nal[first + 2] != 3 {
        return &nal[..first];
    }
    scratch.clear();
    let mut from = 0;
    let mut at = first;
    loop {
        // `at` is the first byte of 00 00 03 or of a start code
        if nal[at + 2] != 3 {
            scratch.extend_from_slice(&nal[from..at]);
            return scratch;
        }
        scratch.extend_from_slice(&nal[from..at + 2]);
        from = at + 3;
        match escape_or_start(nal, from) {
            Some(next) => at = next,
            None => {
                scratch.extend_from_slice(&nal[from..]);
                return scratch;
            }
        }
    }
}

/// Where the next 00 00 0x with x in 1..=3 starts, looking from `from` on.
fn escape_or_start(data: &[u8], from: usize) -> Option<usize> {
    let mut at = from;
    while at + 2 < data.len() {
        // a zero can only be the first of the pair if the byte two on is no zero itself
        if data[at + 2] > 3 {
            at += 3;
        } else if data[at] == 0 && data[at + 1] == 0 && data[at + 2] != 0 {
            return Some(at);
        } else {
            at += 1;
        }
    }
    None
}

/// The length in bits of an RBSP up to its `rbsp_stop_one_bit`, trailing zero bytes dropped as
/// ffmpeg's `get_bit_length` does; zero when no bit is set.
pub fn payload_bits(rbsp: &[u8]) -> usize {
    match rbsp.iter().rposition(|&byte| byte != 0) {
        Some(last) => last * 8 + 7 - rbsp[last].trailing_zeros() as usize,
        None => 0,
    }
}

/// Reads a byte slice bit by bit. Reading past `end` yields what is there and past the slice
/// zeros; `left` turns negative, which is how a caller notices.
pub struct Bits<'a> {
    data: &'a [u8],
    at: usize,
    end: usize,
}

impl<'a> Bits<'a> {
    /// A reader over `data` whose meaningful part ends after `end` bits.
    pub fn new(data: &'a [u8], end: usize) -> Self {
        Bits { data, at: 0, end }
    }

    pub fn data(&self) -> &'a [u8] {
        self.data
    }

    pub fn position(&self) -> usize {
        self.at
    }

    pub fn end(&self) -> usize {
        self.end
    }

    pub fn left(&self) -> isize {
        self.end as isize - self.at as isize
    }

    pub fn seek(&mut self, at: usize) {
        self.at = at;
    }

    pub fn skip(&mut self, count: usize) {
        self.at += count;
    }

    /// The next 64 bits, without consuming them.
    #[inline]
    pub fn peek(&self) -> u64 {
        let byte = self.at >> 3;
        let word = match self.data.get(byte..byte + 8) {
            Some(eight) => u64::from_be_bytes(eight.try_into().unwrap()),
            None => {
                let mut eight = [0u8; 8];
                let tail = self.data.get(byte..).unwrap_or(&[]);
                eight[..tail.len().min(8)].copy_from_slice(&tail[..tail.len().min(8)]);
                u64::from_be_bytes(eight)
            }
        };
        word << (self.at & 7)
    }

    #[inline]
    pub fn bit(&mut self) -> bool {
        let bit = self.peek() >> 63 == 1;
        self.at += 1;
        bit
    }

    /// The next `count` bits as a number, `count` at most 32.
    #[inline]
    pub fn bits(&mut self, count: u32) -> u32 {
        if count == 0 {
            return 0;
        }
        let value = (self.peek() >> (64 - count)) as u32;
        self.at += count as usize;
        value
    }

    /// ue(v). A code of 32 or more leading zeros, longer than any the standards allow, reads as
    /// `u32::MAX`, which every caller rejects as out of range.
    #[inline]
    pub fn ue(&mut self) -> u32 {
        let word = self.peek();
        let zeros = word.leading_zeros();
        if zeros >= 32 {
            self.at += 32;
            return u32::MAX;
        }
        let length = 2 * zeros + 1;
        self.at += length as usize;
        ((word >> (64 - length)) - 1) as u32
    }

    /// se(v), wide enough for every code `ue` reads.
    #[inline]
    pub fn se(&mut self) -> i64 {
        let code = i64::from(self.ue());
        if code & 1 == 1 {
            (code + 1) / 2
        } else {
            -(code / 2)
        }
    }

    /// `more_rbsp_data()`: whether anything but the stop bit is left.
    pub fn more_data(&self) -> bool {
        self.at < self.end
    }

    pub fn byte_aligned(&self) -> bool {
        self.at & 7 == 0
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// Writes syntax elements the way an encoder does, to build parameter sets in tests.
    pub struct Writer {
        bits: Vec<bool>,
    }

    impl Writer {
        pub fn new() -> Self {
            Writer { bits: Vec::new() }
        }

        pub fn u(&mut self, count: u32, value: u64) -> &mut Self {
            for i in (0..count).rev() {
                self.bits.push(value >> i & 1 == 1);
            }
            self
        }

        pub fn ue(&mut self, value: u64) -> &mut Self {
            let code = value + 1;
            let length = 64 - code.leading_zeros();
            self.u(length - 1, 0).u(length, code)
        }

        pub fn se(&mut self, value: i64) -> &mut Self {
            let code = if value > 0 { 2 * value - 1 } else { -2 * value };
            self.ue(code as u64)
        }

        /// The RBSP with its stop bit and alignment.
        pub fn finish(&mut self) -> Vec<u8> {
            self.bits.push(true);
            while !self.bits.len().is_multiple_of(8) {
                self.bits.push(false);
            }
            self.bits
                .chunks(8)
                .map(|byte| byte.iter().fold(0u8, |n, &bit| n << 1 | u8::from(bit)))
                .collect()
        }
    }

    #[test]
    fn exp_golomb_codes_read_as_the_standard_numbers_them() {
        // 1 | 010 | 011 | 00100 | 00101 | 0001000
        let data = [0b1010_0110, 0b0100_0010, 0b1000_1000, 0];
        let mut bits = Bits::new(&data, 24);
        let codes: Vec<u32> = (0..6).map(|_| bits.ue()).collect();
        assert_eq!(codes, [0, 1, 2, 3, 4, 7]);
        let mut bits = Bits::new(&data, 24);
        let signed: Vec<i64> = (0..6).map(|_| bits.se()).collect();
        assert_eq!(signed, [0, 1, -1, 2, -2, 4]);
    }

    #[test]
    fn a_code_without_end_is_out_of_every_range() {
        let mut bits = Bits::new(&[0, 0, 0, 0, 0x80], 33);
        assert_eq!(bits.ue(), u32::MAX);
    }

    #[test]
    fn reading_past_the_data_reads_zeros_and_runs_left_below_zero() {
        let mut bits = Bits::new(&[0xFF], 8);
        assert_eq!(bits.bits(12), 0xFF0);
        assert_eq!(bits.left(), -4);
    }

    #[test]
    fn emulation_prevention_bytes_are_dropped() {
        let mut scratch = Vec::new();
        let nal = [0x65, 0, 0, 3, 1, 0, 0, 3, 0, 7];
        assert_eq!(rbsp(&nal, &mut scratch), [0x65, 0, 0, 1, 0, 0, 0, 7]);
        let plain = [0x65, 1, 2, 0, 4];
        assert_eq!(rbsp(&plain, &mut scratch), plain);
    }

    #[test]
    fn a_start_code_inside_a_nal_unit_ends_it() {
        let mut scratch = Vec::new();
        assert_eq!(rbsp(&[0x41, 9, 0, 0, 1, 5], &mut scratch), [0x41, 9]);
        assert_eq!(
            rbsp(&[0x41, 0, 0, 3, 9, 0, 0, 2, 5], &mut scratch),
            [0x41, 0, 0, 9]
        );
    }

    #[test]
    fn the_payload_ends_before_the_stop_bit_and_trailing_zeros() {
        assert_eq!(payload_bits(&[0x65, 0x88, 0x80, 0, 0]), 16);
        assert_eq!(payload_bits(&[0x65, 0b1011_0100]), 13);
        assert_eq!(payload_bits(&[0, 0]), 0);
    }
}
