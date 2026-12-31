// SPDX-License-Identifier: LGPL-2.1-or-later
//
// Derived from FFmpeg 6.1.1, rewritten in Rust and changed for reel in 2026. From:
//   libavcodec/hevcdec.c
//
// Copyright (C) 2012 - 2013 Guillaume Martres
// Copyright (C) 2012 - 2013 Mickael Raulet
// Copyright (C) 2012 - 2013 Gildas Cocherel
// Copyright (C) 2012 - 2013 Wassim Hamidouche

//! The slice segment header (ITU-T H.265 7.3.6), read as ffmpeg 6.1's `hls_slice_header` reads
//! it, with its checks and words.

use std::sync::Arc;

use crate::bitstream::Bits;

use super::ps::{ParamSets, Pps, ceil_log2, short_term_rps};

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum SliceType {
    B,
    P,
    I,
}

/// What the slice data of a segment needs from its header, and where the header ends.
#[derive(Clone)]
pub struct SliceHeader {
    pub pps: Arc<Pps>,
    pub dependent: bool,
    /// slice_segment_address, and SliceAddrRs of the slice the segment belongs to.
    pub segment_address: u32,
    pub slice_address: u32,
    pub slice_type: SliceType,
    pub sao_luma: bool,
    pub sao_chroma: bool,
    pub num_ref_idx: [u32; 2],
    pub mvd_l1_zero: bool,
    pub cabac_init: bool,
    pub max_num_merge_cand: u32,
    pub slice_qp: i64,
    pub cu_chroma_qp_offset: bool,
    /// The bit after the header, where byte_alignment() starts.
    pub end: usize,
}

/// IRAP pictures are NAL unit types 16 to 23.
pub fn is_irap(kind: u32) -> bool {
    (16..=23).contains(&kind)
}

/// Reads a slice segment header after the two bytes of the NAL unit header. `previous` is the
/// header of the slice before it in the picture, which a segment that is not the first one
/// takes the PPS from and a dependent one everything else. What ffmpeg says about a broken
/// header is the error; an empty line where it says nothing. Warnings ffmpeg goes on after are
/// added to `remarks`.
pub fn parse(
    bits: &mut Bits,
    kind: u32,
    sets: &ParamSets,
    previous: Option<&SliceHeader>,
    remarks: &mut Vec<String>,
) -> Result<SliceHeader, String> {
    let first_slice_in_pic = bits.bit();
    if is_irap(kind) {
        bits.skip(1);
    }
    let pps_id = bits.ue();
    let pps = match sets.pps.get(pps_id as usize) {
        Some(Some(pps)) => pps.clone(),
        _ => return Err(format!("PPS id out of range: {}", pps_id as i32)),
    };
    if let Some(previous) = previous
        && !Arc::ptr_eq(&previous.pps, &pps)
    {
        return Err("PPS changed between slices.".into());
    }
    let sps = pps.sps.clone();
    let mut dependent = false;
    let mut segment_address = 0;
    if !first_slice_in_pic {
        if pps.dependent_slice_segments {
            dependent = bits.bit();
        }
        let count = sps.ctb_width * sps.ctb_height;
        segment_address = bits.bits(ceil_log2(count));
        if segment_address >= count {
            return Err(format!("Invalid slice segment address: {segment_address}."));
        }
    }
    let mut header = match previous {
        Some(previous) if dependent => SliceHeader {
            dependent,
            segment_address,
            ..previous.clone()
        },
        _ => independent(bits, kind, pps, segment_address, remarks)?,
    };
    if dependent && previous.is_none() {
        return Err("Independent slice segment missing.".into());
    }
    let pps = &header.pps;
    if pps.tiles || pps.entropy_coding_sync {
        let count = bits.ue();
        if i64::from(count) > bits.left() as i64 {
            return Err(format!(
                "num_entry_point_offsets {} is invalid",
                count as i32
            ));
        }
        if count > 0 {
            let length = bits.ue().wrapping_add(1);
            if !(1..=32).contains(&length) {
                return Err(format!("offset_len {} is invalid", length as i32));
            }
            for _ in 0..count {
                bits.skip(length as usize);
            }
        }
    }
    if pps.slice_header_extension_present {
        let length = bits.ue();
        if u64::from(length) * 8 > bits.left().max(0) as u64 {
            return Err("too many slice_header_extension_data_bytes".into());
        }
        bits.skip(length as usize * 8);
    }
    let qp_bd_offset = 6 * i64::from(sps.bit_depth - 8);
    if header.slice_qp > 51 || header.slice_qp < -qp_bd_offset {
        return Err(format!(
            "The slice_qp {} is outside the valid range [{}, 51].",
            header.slice_qp, -qp_bd_offset
        ));
    }
    if header.segment_address == 0 && dependent {
        return Err("Impossible slice segment.".into());
    }
    if bits.left() < 0 {
        return Err(format!("Overread slice header by {} bits", -bits.left()));
    }
    header.end = bits.position();
    Ok(header)
}

/// The part of the header only an independent slice segment carries.
fn independent(
    bits: &mut Bits,
    kind: u32,
    pps: Arc<Pps>,
    segment_address: u32,
    remarks: &mut Vec<String>,
) -> Result<SliceHeader, String> {
    let sps = pps.sps.clone();
    bits.skip(pps.num_extra_slice_header_bits as usize);
    let slice_type = match bits.ue() {
        0 => SliceType::B,
        1 => SliceType::P,
        2 => SliceType::I,
        other => return Err(format!("Unknown slice type: {}.", other as i32)),
    };
    if is_irap(kind) && slice_type != SliceType::I && !pps.curr_pic_ref {
        return Err("Inter slices in an IRAP frame.".into());
    }
    if pps.output_flag_present {
        bits.skip(1);
    }
    if sps.separate_colour_plane {
        bits.skip(2);
    }
    let mut refs = 0;
    let mut temporal_mvp = false;
    // IDR_W_RADL and IDR_N_LP carry no reference picture set
    if !matches!(kind, 19 | 20) {
        bits.skip(sps.log2_max_poc_lsb as usize);
        if !bits.bit() {
            let rps = short_term_rps(bits, &sps.st_rps, sps.st_rps.len(), None)?;
            refs += rps.used_count();
        } else {
            if sps.st_rps.is_empty() {
                return Err("No ref lists in the SPS.".into());
            }
            let index = bits.bits(ceil_log2(sps.st_rps.len() as u32)) as usize;
            refs += sps.st_rps.get(index).map_or(0, |rps| rps.used_count());
        }
        match long_term(bits, &sps) {
            Ok(used) => refs += used,
            Err(()) => remarks.push("Invalid long term RPS.".into()),
        }
        if sps.temporal_mvp {
            temporal_mvp = bits.bit();
        }
    }
    let mut sao_luma = false;
    let mut sao_chroma = false;
    if sps.sao {
        sao_luma = bits.bit();
        if sps.chroma_format_idc != 0 {
            sao_chroma = bits.bit();
        }
    }
    let mut num_ref_idx = [0, 0];
    let mut mvd_l1_zero = false;
    let mut cabac_init = false;
    let mut max_num_merge_cand = 0;
    if slice_type != SliceType::I {
        let b = slice_type == SliceType::B;
        num_ref_idx = [pps.num_ref_idx_default[0], 0];
        if b {
            num_ref_idx[1] = pps.num_ref_idx_default[1];
        }
        if bits.bit() {
            num_ref_idx[0] = bits.ue().wrapping_add(1);
            if b {
                num_ref_idx[1] = bits.ue().wrapping_add(1);
            }
        }
        if num_ref_idx[0] >= 16 || num_ref_idx[1] >= 16 {
            return Err(format!(
                "Too many refs: {}/{}.",
                num_ref_idx[0] as i32, num_ref_idx[1] as i32
            ));
        }
        if pps.curr_pic_ref {
            refs += 1;
        }
        if refs == 0 {
            return Err("Zero refs for a frame with P or B slices.".into());
        }
        if pps.lists_modification_present && refs > 1 {
            let lists = if b { 2 } else { 1 };
            for &count in &num_ref_idx[..lists] {
                if bits.bit() {
                    bits.skip(count as usize * ceil_log2(refs) as usize);
                }
            }
        }
        if b {
            mvd_l1_zero = bits.bit();
        }
        if pps.cabac_init_present {
            cabac_init = bits.bit();
        }
        if temporal_mvp {
            let list = usize::from(b && !bits.bit());
            if num_ref_idx[list] > 1 {
                let index = bits.ue();
                if index >= num_ref_idx[list] {
                    return Err(format!("Invalid collocated_ref_idx: {}.", index as i32));
                }
            }
        }
        if (pps.weighted_pred && slice_type == SliceType::P) || (pps.weighted_bipred && b) {
            pred_weight_table(
                bits,
                sps.chroma_format_idc != 0,
                &num_ref_idx[..if b { 2 } else { 1 }],
            )?;
        }
        let candidates = 5 - i64::from(bits.ue());
        if !(1..=5).contains(&candidates) {
            return Err(format!(
                "Invalid number of merging MVP candidates: {candidates}."
            ));
        }
        max_num_merge_cand = candidates as u32;
        if sps.mv_resolution_control_idc == 2 {
            bits.skip(1);
        }
    }
    let slice_qp = 26 + pps.init_qp_minus26 + bits.se();
    if pps.slice_chroma_qp_offsets_present {
        let (cb, cr) = (bits.se(), bits.se());
        if !(-12..=12).contains(&cb) || !(-12..=12).contains(&cr) {
            return Err("Invalid slice cx qp offset.".into());
        }
    }
    if pps.slice_act_qp_offsets_present {
        for _ in 0..3 {
            bits.se();
        }
    }
    let cu_chroma_qp_offset = pps.chroma_qp_offset_list && bits.bit();
    let mut disable_deblocking = false;
    if pps.deblocking_control_present {
        if pps.deblocking_override_enabled && bits.bit() {
            disable_deblocking = bits.bit();
            if !disable_deblocking {
                let (beta, tc) = (bits.se(), bits.se());
                if !(-6..=6).contains(&beta) || !(-6..=6).contains(&tc) {
                    return Err(format!("Invalid deblock filter offsets: {beta}, {tc}"));
                }
            }
        } else {
            disable_deblocking = pps.disable_deblocking;
        }
    }
    if pps.loop_filter_across_slices && (sao_luma || sao_chroma || !disable_deblocking) {
        bits.skip(1);
    }
    Ok(SliceHeader {
        pps,
        dependent: false,
        segment_address,
        slice_address: segment_address,
        slice_type,
        sao_luma,
        sao_chroma,
        num_ref_idx,
        mvd_l1_zero,
        cabac_init,
        max_num_merge_cand,
        slice_qp,
        cu_chroma_qp_offset,
        end: 0,
    })
}

/// The long-term pictures of a slice header as ffmpeg's `decode_lt_rps` reads them: how many
/// of them the picture uses, or `Err` where ffmpeg finds the counts out of range.
fn long_term(bits: &mut Bits, sps: &super::ps::Sps) -> Result<u32, ()> {
    let Some(in_sps) = &sps.long_term else {
        return Ok(0);
    };
    let from_sps = if in_sps.is_empty() { 0 } else { bits.ue() };
    let in_header = bits.ue();
    if from_sps as usize > in_sps.len() || u64::from(in_header) + u64::from(from_sps) > 32 {
        return Err(());
    }
    let mut used = 0;
    for i in 0..from_sps + in_header {
        if i < from_sps {
            let index = if in_sps.len() > 1 {
                bits.bits(ceil_log2(in_sps.len() as u32)) as usize
            } else {
                0
            };
            used += u32::from(in_sps.get(index).copied().unwrap_or(false));
        } else {
            bits.skip(sps.log2_max_poc_lsb as usize);
            used += u32::from(bits.bit());
        }
        if bits.bit() {
            bits.ue();
        }
    }
    Ok(used)
}

/// pred_weight_table() of 7.3.6.3 for the lists of `counts`, with ffmpeg's range checks.
fn pred_weight_table(bits: &mut Bits, chroma: bool, counts: &[u32]) -> Result<(), String> {
    let luma_denom = bits.ue();
    if luma_denom > 7 {
        return Err(format!(
            "luma_log2_weight_denom {} is invalid",
            luma_denom as i32
        ));
    }
    if chroma {
        let denom = i64::from(luma_denom) + bits.se();
        if !(0..=7).contains(&denom) {
            return Err(format!("chroma_log2_weight_denom {denom} is invalid"));
        }
    }
    // ffmpeg refuses a weight out of int8 or a chroma offset out of range without a word
    let silently = String::new;
    for &count in counts {
        let luma: Vec<bool> = (0..count).map(|_| bits.bit()).collect();
        let chromas: Vec<bool> = (0..count).map(|_| chroma && bits.bit()).collect();
        for (luma, chroma) in luma.into_iter().zip(chromas) {
            if luma {
                if !(-128..=127).contains(&bits.se()) {
                    return Err(silently());
                }
                bits.se();
            }
            if chroma {
                for _ in 0..2 {
                    let (weight, offset) = (bits.se(), bits.se());
                    if !(-128..=127).contains(&weight) || !(-(1 << 17)..=1 << 17).contains(&offset)
                    {
                        return Err(silently());
                    }
                }
            }
        }
    }
    Ok(())
}
