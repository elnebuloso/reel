// SPDX-License-Identifier: LGPL-2.1-or-later
//
// Derived from FFmpeg 6.1.1, rewritten in Rust and changed for reel in 2026. From:
//   libavcodec/aacps.c
//   libavcodec/aacps_common.c
//
// Copyright (c) 2010 Alex Converse <alex.converse@gmail.com>

//! The Parametric Stereo data (`ps_data`) an SBR payload may carry for a mono core.

use std::ops::RangeInclusive;
use std::sync::OnceLock;

use super::tables::{
    ICC_FREQ, ICC_TIME, IID_FINE_FREQ, IID_FINE_TIME, IID_FREQ, IID_TIME, IPD_FREQ, IPD_TIME,
    OPD_FREQ, OPD_TIME,
};
use super::{Huffman, spent};
use crate::bitstream::Bits;

const MAX_BANDS: usize = 34;
/// Four envelopes sent and the one that is made up when they end before the frame does.
const MAX_ENVELOPES: usize = 5;
/// The time slots of a frame the borders of its envelopes are counted in.
const SLOTS: i32 = 32;

type Parameters = [[i32; MAX_BANDS]; MAX_ENVELOPES];
const NONE: Parameters = [[0; MAX_BANDS]; MAX_ENVELOPES];

struct Books {
    /// By whether the quantiser is the fine one, then by whether it is coded along time.
    iid: [[Huffman; 2]; 2],
    icc: [Huffman; 2],
    /// Inter-channel and overall phase differences.
    phases: [[Huffman; 2]; 2],
}

fn books() -> &'static Books {
    static BOOKS: OnceLock<Books> = OnceLock::new();
    let book = |codes: &[(u32, u8)]| Huffman::new(codes, |symbol| symbol as u16);
    BOOKS.get_or_init(|| Books {
        iid: [
            [book(&IID_FREQ), book(&IID_TIME)],
            [book(&IID_FINE_FREQ), book(&IID_FINE_TIME)],
        ],
        icc: [book(&ICC_FREQ), book(&ICC_TIME)],
        phases: [
            [book(&IPD_FREQ), book(&IPD_TIME)],
            [book(&OPD_FREQ), book(&OPD_TIME)],
        ],
    })
}

/// What `ps_data` leaves for the next one.
pub struct ParametricStereo {
    iid_on: bool,
    iid_bands: usize,
    iid_fine: bool,
    icc_on: bool,
    icc_bands: usize,
    phase_bands: usize,
    extended: bool,
    envelopes: usize,
    iid: Parameters,
    icc: Parameters,
}

impl Default for ParametricStereo {
    fn default() -> ParametricStereo {
        ParametricStereo {
            iid_on: false,
            iid_bands: 0,
            iid_fine: false,
            icc_on: false,
            icc_bands: 0,
            phase_bands: 0,
            extended: false,
            envelopes: 0,
            iid: NONE,
            icc: NONE,
        }
    }
}

impl ParametricStereo {
    /// Reads the `ps_data` that has `left` bits to it; how many of them it took. A violation
    /// takes all of them and drops the parameters the next frame could build on.
    pub fn read(&mut self, bits: &mut Bits, left: usize) -> (usize, Result<(), String>) {
        let start = bits.position();
        let from = spent(bits);
        let read = self.parse(bits).and_then(|()| {
            let used = spent(bits) - from;
            if used > left {
                return Err(format!(
                    "Expected to read {left} PS bits actually read {used}."
                ));
            }
            Ok(used)
        });
        match read {
            Ok(used) => (used, Ok(())),
            Err(why) => {
                bits.seek(start + left);
                self.iid = NONE;
                self.icc = NONE;
                (left, Err(why))
            }
        }
    }

    fn parse(&mut self, bits: &mut Bits) -> Result<(), String> {
        if bits.bit() {
            self.header(bits)?;
        }
        let variable = bits.bit();
        let before = self.envelopes;
        let code = bits.bits(2) as usize;
        self.envelopes = if variable {
            code + 1
        } else {
            [0, 1, 2, 4][code]
        };
        // fixed borders spread evenly to the end of the frame
        let mut border = if self.envelopes > 0 { SLOTS - 1 } else { -1 };
        if variable {
            border = -1;
            for _ in 0..self.envelopes {
                let next = bits.bits(5) as i32;
                if next < border {
                    return Err("border_position non monotone.".to_string());
                }
                border = next;
            }
        }

        // the coarse quantiser has 7 steps to either side, the fine one 15
        let steps = if self.iid_fine { 15 } else { 7 };
        if self.iid_on {
            let books = &books().iid[usize::from(self.iid_fine)];
            let (bands, envelopes) = (self.iid_bands, self.envelopes);
            let iid = &mut self.iid;
            parameters(bits, books, iid, bands, envelopes, before, -steps..=steps)
                .ok_or("illegal iid")?;
        } else {
            self.iid = NONE;
        }
        if self.icc_on {
            let books = &books().icc;
            let (bands, envelopes) = (self.icc_bands, self.envelopes);
            let icc = &mut self.icc;
            parameters(bits, books, icc, bands, envelopes, before, 0..=7).ok_or("illegal icc")?;
        } else {
            self.icc = NONE;
        }
        if self.extended {
            self.extension(bits)?;
        }

        // envelopes that end early are followed by one that repeats the last
        if border < SLOTS - 1 {
            let source = if self.envelopes > 0 {
                self.envelopes
            } else {
                before
            };
            if source > 0 {
                self.iid[self.envelopes] = self.iid[source - 1];
                self.icc[self.envelopes] = self.icc[source - 1];
            }
            let repeated = &self.iid[self.envelopes][..self.iid_bands];
            if self.iid_on && repeated.iter().any(|value| value.abs() > steps) {
                return Err("iid_par invalid".to_string());
            }
            self.envelopes += 1;
        }
        Ok(())
    }

    fn header(&mut self, bits: &mut Bits) -> Result<(), String> {
        const BANDS: [usize; 3] = [10, 20, 34];
        const PHASE_BANDS: [usize; 3] = [5, 11, 17];
        self.iid_on = bits.bit();
        if self.iid_on {
            let mode = bits.bits(3) as usize;
            if mode > 5 {
                return Err(format!("iid_mode {mode} is reserved."));
            }
            self.iid_bands = BANDS[mode % 3];
            self.iid_fine = mode > 2;
            self.phase_bands = PHASE_BANDS[mode % 3];
        }
        self.icc_on = bits.bit();
        if self.icc_on {
            let mode = bits.bits(3) as usize;
            if mode > 5 {
                return Err(format!("icc_mode {mode} is reserved."));
            }
            self.icc_bands = BANDS[mode % 3];
        }
        self.extended = bits.bit();
        Ok(())
    }

    /// `ps_extension`: the phase differences, whose values wrap around and so are never wrong.
    fn extension(&self, bits: &mut Bits) -> Result<(), String> {
        let mut size = bits.bits(4);
        if size == 15 {
            size += bits.bits(8);
        }
        let mut left = 8 * size as isize;
        while left > 7 {
            left -= 2;
            if bits.bits(2) != 0 {
                continue;
            }
            let from = spent(bits);
            if bits.bit() {
                for _ in 0..self.envelopes {
                    for books in &books().phases {
                        let book = &books[usize::from(bits.bit())];
                        for _ in 0..self.phase_bands {
                            book.read(bits);
                        }
                    }
                }
            }
            bits.skip(1);
            left -= (spent(bits) - from) as isize;
        }
        if left < 0 {
            return Err(format!("ps extension overflow {left}"));
        }
        bits.skip(left as usize);
        Ok(())
    }
}

/// The values of every envelope of a frame, each a difference to the band below or, coded along
/// time, to the same band one envelope earlier: for the first the last of the `before` envelopes
/// in the frame before. `None` once a value leaves `allowed`.
fn parameters(
    bits: &mut Bits,
    books: &[Huffman; 2],
    values: &mut Parameters,
    bands: usize,
    envelopes: usize,
    before: usize,
    allowed: RangeInclusive<i32>,
) -> Option<()> {
    // the codebooks reach from one end of the range to the other, in both directions
    let offset = allowed.end() - allowed.start();
    let mut last = before.saturating_sub(1);
    for envelope in 0..envelopes {
        let time = bits.bit();
        let book = &books[usize::from(time)];
        let earlier = values[last];
        let mut below = 0;
        for (value, earlier) in values[envelope][..bands].iter_mut().zip(earlier) {
            let base = if time { earlier } else { below };
            below = base + i32::from(book.read(bits)) - offset;
            *value = below;
            if !allowed.contains(&below) {
                return None;
            }
        }
        last = envelope;
    }
    Some(())
}
