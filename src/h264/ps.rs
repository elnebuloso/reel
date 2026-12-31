// SPDX-License-Identifier: LGPL-2.1-or-later
//
// Derived from FFmpeg 6.1.1, rewritten in Rust and changed for reel in 2026. From:
//   libavcodec/h264_ps.c
//
// Copyright (c) 2003 Michael Niedermayer <michaelni@gmx.at>

//! Sequence and picture parameter sets (ITU-T H.264 7.3.2.1 and 7.3.2.2), with the checks and
//! the words of ffmpeg 6.1's `h264_ps.c`. Only what the slices need to be parsed is kept.

use std::sync::Arc;

use crate::bitstream::Bits;
use crate::verify::{missing_feature, request_sample};

/// The profiles whose SPS carries chroma format, bit depth and scaling lists.
const HIGH_PROFILES: [u32; 11] = [100, 110, 122, 244, 44, 83, 86, 118, 128, 138, 144];

#[derive(Debug, PartialEq)]
pub struct Sps {
    pub id: u32,
    pub profile_idc: u32,
    pub constraint_flags: u32,
    pub chroma_format_idc: u32,
    pub bit_depth_luma: u32,
    pub bit_depth_chroma: u32,
    pub log2_max_frame_num: u32,
    pub poc_type: u32,
    pub log2_max_poc_lsb: u32,
    pub delta_pic_order_always_zero: bool,
    pub mb_width: u32,
    /// FrameHeightInMbs.
    pub mb_height: u32,
    pub frame_mbs_only: bool,
    pub mb_aff: bool,
    pub direct_8x8_inference: bool,
    /// The picture size after cropping, as ffprobe reports it.
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, PartialEq)]
pub struct Pps {
    pub id: u32,
    pub sps: Arc<Sps>,
    pub cabac: bool,
    pub bottom_field_pic_order_in_frame_present: bool,
    pub num_ref_idx_default: [u32; 2],
    pub weighted_pred: bool,
    pub weighted_bipred_idc: u32,
    /// 26 + pic_init_qp_minus26 + QpBdOffsetY, as ffmpeg counts it.
    pub init_qp: i64,
    pub deblocking_filter_control_present: bool,
    pub constrained_intra_pred: bool,
    pub redundant_pic_cnt_present: bool,
    pub transform_8x8_mode: bool,
}

/// The parameter sets known at one point of the stream.
#[derive(Clone)]
pub struct ParamSets {
    pub sps: Vec<Option<Arc<Sps>>>,
    pub pps: Vec<Option<Arc<Pps>>>,
}

impl Default for ParamSets {
    fn default() -> Self {
        ParamSets {
            sps: vec![None; 32],
            pps: vec![None; 256],
        }
    }
}

impl ParamSets {
    /// Parses an SPS NAL unit after its header byte and keeps it; what went wrong in ffmpeg's
    /// words otherwise, one complaint per line.
    pub fn add_sps(&mut self, bits: &mut Bits) -> Result<(), String> {
        let sps = parse_sps(bits)?;
        let id = sps.id as usize;
        self.sps[id] = Some(Arc::new(sps));
        Ok(())
    }

    pub fn add_pps(&mut self, bits: &mut Bits) -> Result<(), String> {
        let pps = parse_pps(bits, self)?;
        let id = pps.id as usize;
        self.pps[id] = Some(Arc::new(pps));
        Ok(())
    }
}

pub fn parse_sps(bits: &mut Bits) -> Result<Sps, String> {
    let profile_idc = bits.bits(8);
    let constraint_flags = bits.bits(8) >> 2;
    let _level_idc = bits.bits(8);
    let id = bits.ue();
    if id >= 32 {
        return Err(format!("sps_id {id} out of range"));
    }
    let (mut chroma_format_idc, mut bit_depth_luma, mut bit_depth_chroma) = (1, 8, 8);
    if HIGH_PROFILES.contains(&profile_idc) {
        chroma_format_idc = bits.ue();
        if chroma_format_idc > 3 {
            return Err(request_sample(&format!(
                "chroma_format_idc {chroma_format_idc}"
            )));
        }
        if chroma_format_idc == 3 && bits.bit() {
            return Err("separate color planes are not supported".into());
        }
        bit_depth_luma = bits.ue().saturating_add(8);
        bit_depth_chroma = bits.ue().saturating_add(8);
        if bit_depth_chroma != bit_depth_luma {
            return Err(request_sample("Different chroma and luma bit depth"));
        }
        if !(8..=14).contains(&bit_depth_luma) {
            return Err(format!(
                "illegal bit depth value ({bit_depth_luma}, {bit_depth_chroma})"
            ));
        }
        let _transform_bypass = bits.bit();
        if bits.bit() {
            let lists = if chroma_format_idc == 3 { 12 } else { 8 };
            scaling_lists(bits, lists)?;
        }
    }
    let log2_max_frame_num_minus4 = bits.ue();
    if log2_max_frame_num_minus4 > 12 {
        return Err(format!(
            "log2_max_frame_num_minus4 out of range (0-12): {}",
            log2_max_frame_num_minus4 as i32
        ));
    }
    let poc_type = bits.ue();
    let mut log2_max_poc_lsb = 0;
    let mut delta_pic_order_always_zero = false;
    match poc_type {
        0 => {
            let lsb = bits.ue();
            if lsb > 12 {
                return Err(format!("log2_max_poc_lsb ({}) is out of range", lsb as i32));
            }
            log2_max_poc_lsb = lsb + 4;
        }
        1 => {
            delta_pic_order_always_zero = bits.bit();
            let non_ref = bits.ue();
            let top_to_bottom = bits.ue();
            // se(v) of 2^32 - 1 is INT32_MIN in ffmpeg
            if non_ref == u32::MAX || top_to_bottom == u32::MAX {
                return Err(
                    "offset_for_non_ref_pic or offset_for_top_to_bottom_field is out of \
                            range"
                        .into(),
                );
            }
            let cycle = bits.ue();
            if cycle >= 256 {
                return Err(format!("poc_cycle_length overflow {}", cycle as i32));
            }
            for _ in 0..cycle {
                if bits.ue() == u32::MAX {
                    return Err("offset_for_ref_frame is out of range".into());
                }
            }
        }
        2 => {}
        _ => return Err(format!("illegal POC type {}", poc_type as i32)),
    }
    let ref_frames = bits.ue();
    if ref_frames > 16 {
        return Err(format!("too many reference frames {}", ref_frames as i32));
    }
    let _gaps_in_frame_num_allowed = bits.bit();
    let mb_width = bits.ue().wrapping_add(1);
    let map_height = bits.ue().wrapping_add(1);
    let frame_mbs_only = bits.bit();
    if map_height >= i32::MAX as u32 / 2 {
        return Err("height overflow".into());
    }
    let mb_height = map_height * (2 - u32::from(frame_mbs_only));
    let mb_aff = !frame_mbs_only && bits.bit();
    let (width, height) = (u64::from(mb_width) * 16, u64::from(mb_height) * 16);
    // av_image_check_size: (w + 128) * (h + 128) < INT_MAX / 8
    if mb_width == 0 || (width + 128) * (height + 128) >= i32::MAX as u64 / 8 {
        return Err("mb_width/height overflow".into());
    }
    let direct_8x8_inference = bits.bit();
    let (mut cropped_width, mut cropped_height) = (width, height);
    if bits.bit() {
        let crop: Vec<u64> = (0..4).map(|_| u64::from(bits.ue())).collect();
        let step_x = if chroma_format_idc == 3 { 1 } else { 2 };
        let step_y = (2 - u64::from(frame_mbs_only)) << u64::from(chroma_format_idc == 1);
        let too_far = |value: u64, step: u64| value > i32::MAX as u64 / 4 / step;
        if too_far(crop[0], step_x)
            || too_far(crop[1], step_x)
            || too_far(crop[2], step_y)
            || too_far(crop[3], step_y)
            || (crop[0] + crop[1]) * step_x >= width
            || (crop[2] + crop[3]) * step_y >= height
        {
            return Err(format!(
                "crop values invalid {} {} {} {} / {width} {height}",
                crop[0] as i32, crop[1] as i32, crop[2] as i32, crop[3] as i32
            ));
        }
        cropped_width -= (crop[0] + crop[1]) * step_x;
        cropped_height -= (crop[2] + crop[3]) * step_y;
    }
    let vui = bits.bit();
    if vui {
        vui_parameters(bits)?;
    }
    if bits.left() < 0 {
        return Err(format!(
            "Overread {} by {} bits",
            if vui { "VUI" } else { "SPS" },
            -bits.left()
        ));
    }
    Ok(Sps {
        id,
        profile_idc,
        constraint_flags,
        chroma_format_idc,
        bit_depth_luma,
        bit_depth_chroma,
        log2_max_frame_num: log2_max_frame_num_minus4 + 4,
        poc_type,
        log2_max_poc_lsb,
        delta_pic_order_always_zero,
        mb_width,
        mb_height,
        frame_mbs_only,
        mb_aff,
        direct_8x8_inference,
        width: cropped_width as u32,
        height: cropped_height as u32,
    })
}

/// `scaling_list()` for `count` lists, the first six of 16 entries, the rest of 64.
fn scaling_lists(bits: &mut Bits, count: usize) -> Result<(), String> {
    for list in 0..count {
        if !bits.bit() {
            continue;
        }
        let size = if list < 6 { 16 } else { 64 };
        let mut next = 8i64;
        for _ in 0..size {
            if next != 0 {
                let delta = bits.se();
                if !(-128..=127).contains(&delta) {
                    return Err(format!("delta scale {delta} is invalid"));
                }
                next = (next + delta) & 0xFF;
            }
            if next == 0 {
                break;
            }
        }
    }
    Ok(())
}

fn vui_parameters(bits: &mut Bits) -> Result<(), String> {
    if bits.bit() {
        let idc = bits.bits(8);
        if idc == 255 {
            bits.skip(32);
        }
        // a SAR index past the table is only a warning in ffmpeg, the parse goes on
    }
    if bits.bit() {
        bits.skip(1);
    }
    if bits.bit() {
        bits.skip(4);
        if bits.bit() {
            bits.skip(24);
        }
    }
    if bits.bit() {
        bits.ue();
        bits.ue();
    }
    if bits.peek() >> 63 == 1 && bits.left() < 10 {
        // "Truncated VUI" is a warning; ffmpeg keeps the SPS
        return Ok(());
    }
    if bits.bit() {
        bits.skip(65);
    }
    let nal_hrd = bits.bit();
    if nal_hrd {
        hrd_parameters(bits)?;
    }
    let vcl_hrd = bits.bit();
    if vcl_hrd {
        hrd_parameters(bits)?;
    }
    if nal_hrd || vcl_hrd {
        bits.skip(1);
    }
    bits.skip(1);
    if bits.left() == 0 {
        return Ok(());
    }
    if bits.bit() {
        bits.skip(1);
        for _ in 0..4 {
            bits.ue();
        }
        let num_reorder_frames = bits.ue();
        bits.ue();
        if bits.left() >= 0 && num_reorder_frames > 16 {
            return Err(format!(
                "Clipping illegal num_reorder_frames {}",
                num_reorder_frames as i32
            ));
        }
    }
    Ok(())
}

fn hrd_parameters(bits: &mut Bits) -> Result<(), String> {
    let cpb_count = bits.ue().wrapping_add(1);
    if cpb_count > 32 {
        return Err(format!("cpb_count {} invalid", cpb_count as i32));
    }
    bits.skip(8);
    for _ in 0..cpb_count {
        bits.ue();
        bits.ue();
        bits.skip(1);
    }
    bits.skip(20);
    Ok(())
}

fn parse_pps(bits: &mut Bits, known: &ParamSets) -> Result<Pps, String> {
    let id = bits.ue();
    if id >= 256 {
        return Err(format!("pps_id {id} out of range"));
    }
    let sps_id = bits.ue();
    let Some(sps) = known.sps.get(sps_id as usize).cloned().flatten() else {
        return Err(format!("sps_id {sps_id} out of range"));
    };
    if sps.bit_depth_luma == 11 || sps.bit_depth_luma == 13 {
        return Err(missing_feature(&format!(
            "Unimplemented luma bit depth={}",
            sps.bit_depth_luma
        )));
    }
    let cabac = bits.bit();
    let bottom_field_pic_order_in_frame_present = bits.bit();
    if bits.ue() > 0 {
        bits.ue();
        return Err(missing_feature("FMO"));
    }
    let num_ref_idx_default = [bits.ue().wrapping_add(1), bits.ue().wrapping_add(1)];
    if num_ref_idx_default
        .iter()
        .any(|&count| count.wrapping_sub(1) > 31)
    {
        return Err("reference overflow (pps)".into());
    }
    let weighted_pred = bits.bit();
    let weighted_bipred_idc = bits.bits(2);
    let qp_bd_offset = 6 * (i64::from(sps.bit_depth_luma) - 8);
    let init_qp = bits.se() + 26 + qp_bd_offset;
    let _init_qs = bits.se();
    // ffmpeg drops a PPS with an offset out of range without a word
    if !(-12..=12).contains(&bits.se()) {
        return Err(String::new());
    }
    let deblocking_filter_control_present = bits.bit();
    let constrained_intra_pred = bits.bit();
    let redundant_pic_cnt_present = bits.bit();
    let mut transform_8x8_mode = false;
    let baseline_like = matches!(sps.profile_idc, 66 | 77 | 88) && sps.constraint_flags & 7 != 0;
    if bits.more_data() && !baseline_like {
        transform_8x8_mode = bits.bit();
        if bits.bit() {
            let lists = 6 + if !transform_8x8_mode {
                0
            } else if sps.chroma_format_idc == 3 {
                6
            } else {
                2
            };
            scaling_lists(bits, lists)?;
        }
        if !(-12..=12).contains(&bits.se()) {
            return Err(String::new());
        }
    }
    Ok(Pps {
        id,
        sps,
        cabac,
        bottom_field_pic_order_in_frame_present,
        num_ref_idx_default,
        weighted_pred,
        weighted_bipred_idc,
        init_qp,
        deblocking_filter_control_present,
        constrained_intra_pred,
        redundant_pic_cnt_present,
        transform_8x8_mode,
    })
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::bitstream::{Bits, payload_bits};

    pub use crate::bitstream::tests::Writer;

    /// A High profile 4:2:0 SPS of 20x12 macroblocks, the way x264 writes one.
    pub fn high_sps(id: u64) -> Vec<u8> {
        Writer::new()
            .u(8, 100)
            .u(8, 0)
            .u(8, 31)
            .ue(id)
            .ue(1) // chroma_format_idc
            .ue(0)
            .ue(0)
            .u(1, 0)
            .u(1, 0) // no scaling matrices
            .ue(0) // log2_max_frame_num_minus4
            .ue(0) // poc type 0
            .ue(2)
            .ue(4) // ref frames
            .u(1, 0)
            .ue(19)
            .ue(11)
            .u(1, 1) // frame_mbs_only
            .u(1, 1) // direct_8x8_inference
            .u(1, 0) // no crop
            .u(1, 0) // no VUI
            .finish()
    }

    fn read(rbsp: &[u8]) -> Bits<'_> {
        Bits::new(rbsp, payload_bits(rbsp))
    }

    #[test]
    fn an_sps_gives_the_picture_size_in_macroblocks() {
        let mut sets = ParamSets::default();
        let rbsp = high_sps(3);
        sets.add_sps(&mut read(&rbsp)).unwrap();
        let sps = sets.sps[3].as_ref().unwrap();
        assert_eq!((sps.mb_width, sps.mb_height), (20, 12));
        assert_eq!((sps.chroma_format_idc, sps.bit_depth_luma), (1, 8));
        assert!(sps.frame_mbs_only && sps.direct_8x8_inference);
        assert_eq!(sps.log2_max_frame_num, 4);
    }

    #[test]
    fn an_sps_out_of_range_is_named_like_ffmpeg_does() {
        let rbsp = Writer::new().u(24, 0x42_00_1E).ue(40).finish();
        let mut sets = ParamSets::default();
        assert_eq!(
            sets.add_sps(&mut read(&rbsp)),
            Err("sps_id 40 out of range".into())
        );
        let rbsp = Writer::new()
            .u(24, 0x42_00_1E)
            .ue(0)
            .ue(0)
            .ue(3) // poc type 3
            .finish();
        assert_eq!(
            sets.add_sps(&mut read(&rbsp)),
            Err("illegal POC type 3".into())
        );
    }

    #[test]
    fn an_sps_cut_short_is_an_overread() {
        let rbsp = high_sps(0);
        let cut = &rbsp[..6];
        let mut bits = Bits::new(cut, cut.len() * 8);
        let said = ParamSets::default().add_sps(&mut bits).unwrap_err();
        assert!(said.starts_with("Overread SPS by "), "{said}");
    }

    #[test]
    fn a_pps_takes_its_entropy_coder_and_8x8_transform() {
        let mut sets = ParamSets::default();
        sets.add_sps(&mut read(&high_sps(0))).unwrap();
        let rbsp = Writer::new()
            .ue(5)
            .ue(0)
            .u(1, 1) // CABAC
            .u(1, 0)
            .ue(0) // one slice group
            .ue(2)
            .ue(0)
            .u(1, 1)
            .u(2, 2)
            .se(-3)
            .se(0)
            .se(-2)
            .u(1, 1)
            .u(1, 0)
            .u(1, 0)
            .u(1, 1) // transform_8x8_mode_flag
            .u(1, 0)
            .se(-2)
            .finish();
        sets.add_pps(&mut read(&rbsp)).unwrap();
        let pps = sets.pps[5].as_ref().unwrap();
        assert!(pps.cabac && pps.transform_8x8_mode && pps.weighted_pred);
        assert_eq!(pps.num_ref_idx_default, [3, 1]);
        assert_eq!((pps.weighted_bipred_idc, pps.init_qp), (2, 23));
    }

    #[test]
    fn a_pps_of_an_unknown_sps_or_with_slice_groups_is_refused() {
        let mut sets = ParamSets::default();
        let orphan = Writer::new().ue(0).ue(7).finish();
        assert_eq!(
            sets.add_pps(&mut read(&orphan)),
            Err("sps_id 7 out of range".into())
        );
        sets.add_sps(&mut read(&high_sps(0))).unwrap();
        let fmo = Writer::new().ue(0).ue(0).u(2, 0).ue(1).ue(0).finish();
        assert!(
            sets.add_pps(&mut read(&fmo))
                .unwrap_err()
                .starts_with("FMO is not implemented.")
        );
    }
}
