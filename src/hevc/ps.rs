// SPDX-License-Identifier: LGPL-2.1-or-later
//
// Derived from FFmpeg 6.1.1, rewritten in Rust and changed for reel in 2026. From:
//   libavcodec/hevc_ps.c
//
// Copyright (C) 2012 - 2013 Guillaume Martres
// Copyright (C) 2012 - 2013 Mickael Raulet
// Copyright (C) 2012 - 2013 Gildas Cocherel
// Copyright (C) 2013 Vittorio Giovara

//! Video, sequence and picture parameter sets (ITU-T H.265 7.3.2.1 to 7.3.2.3), with the checks
//! and the words of ffmpeg 6.1's `hevc_ps.c`. Only what the slices need to be parsed is kept;
//! what ffmpeg only warns about in a parameter set is left unsaid, as for H.264.

use std::sync::Arc;

use crate::bitstream::Bits;

/// A short-term reference picture set: the POC deltas in ffmpeg's order, and which are used.
#[derive(Debug, PartialEq, Clone, Default)]
pub struct Rps {
    pub delta_poc: Vec<i32>,
    pub used: Vec<bool>,
}

impl Rps {
    pub fn used_count(&self) -> u32 {
        self.used.iter().filter(|&&used| used).count() as u32
    }
}

#[derive(Debug, PartialEq)]
pub struct Pcm {
    pub bit_depth: u32,
    pub bit_depth_chroma: u32,
    pub log2_min: u32,
    pub log2_max: u32,
}

#[derive(Debug, PartialEq)]
pub struct Sps {
    /// The RBSP after the NAL unit header: two SPS are the same set when these are equal.
    pub raw: Vec<u8>,
    pub id: u32,
    pub vps_id: u32,
    pub profile_idc: u32,
    /// 0 also for separate colour planes, as ffmpeg decodes those.
    pub chroma_format_idc: u32,
    pub separate_colour_plane: bool,
    pub width: u32,
    pub height: u32,
    /// The picture size after the conformance window, as ffprobe reports it.
    pub cropped: (u32, u32),
    pub bit_depth: u32,
    pub bit_depth_chroma: u32,
    pub log2_max_poc_lsb: u32,
    pub log2_min_cb: u32,
    pub log2_ctb: u32,
    pub log2_min_tb: u32,
    pub log2_max_tb: u32,
    pub max_depth_inter: u32,
    pub max_depth_intra: u32,
    pub amp: bool,
    pub sao: bool,
    pub pcm: Option<Pcm>,
    pub st_rps: Vec<Rps>,
    /// used_by_curr_pic_lt_sps_flag of every long-term picture the SPS names, when long-term
    /// pictures are present at all.
    pub long_term: Option<Vec<bool>>,
    pub temporal_mvp: bool,
    pub transform_skip_context: bool,
    pub implicit_rdpcm: bool,
    pub explicit_rdpcm: bool,
    pub persistent_rice_adaptation: bool,
    pub cabac_bypass_alignment: bool,
    pub palette_mode: bool,
    pub mv_resolution_control_idc: u32,
    pub ctb_width: u32,
    pub ctb_height: u32,
}

#[derive(Debug, PartialEq)]
pub struct Pps {
    pub id: u32,
    pub sps: Arc<Sps>,
    pub dependent_slice_segments: bool,
    pub output_flag_present: bool,
    pub num_extra_slice_header_bits: u32,
    pub sign_data_hiding: bool,
    pub cabac_init_present: bool,
    pub num_ref_idx_default: [u32; 2],
    pub init_qp_minus26: i64,
    pub transform_skip: bool,
    pub cu_qp_delta: bool,
    pub diff_cu_qp_delta_depth: u32,
    pub slice_chroma_qp_offsets_present: bool,
    pub weighted_pred: bool,
    pub weighted_bipred: bool,
    pub transquant_bypass: bool,
    pub tiles: bool,
    pub entropy_coding_sync: bool,
    pub loop_filter_across_slices: bool,
    pub deblocking_override_enabled: bool,
    pub deblocking_control_present: bool,
    pub disable_deblocking: bool,
    pub lists_modification_present: bool,
    pub slice_header_extension_present: bool,
    pub log2_max_transform_skip_size: u32,
    pub cross_component_prediction: bool,
    pub chroma_qp_offset_list: bool,
    pub diff_cu_chroma_qp_offset_depth: u32,
    pub chroma_qp_offset_list_len_minus1: u32,
    pub slice_act_qp_offsets_present: bool,
    pub curr_pic_ref: bool,
    /// CtbAddrRsToTs, CtbAddrTsToRs and TileId by tile scan address (6.5.1).
    pub rs_to_ts: Vec<u32>,
    pub ts_to_rs: Vec<u32>,
    pub tile_id: Vec<u32>,
    /// The first CTB column of the tile each CTB column lies in.
    pub column_start: Vec<u32>,
}

/// The parameter sets known at one point of the stream.
#[derive(Clone)]
pub struct ParamSets {
    pub vps: Vec<Option<Arc<[u8]>>>,
    pub sps: Vec<Option<Arc<Sps>>>,
    pub pps: Vec<Option<Arc<Pps>>>,
}

impl Default for ParamSets {
    fn default() -> Self {
        ParamSets {
            vps: vec![None; 16],
            sps: vec![None; 16],
            pps: vec![None; 64],
        }
    }
}

impl ParamSets {
    /// Parses a VPS RBSP after its NAL unit header and keeps it; what went wrong in ffmpeg's
    /// words otherwise. A new VPS of an id drops the sets that rest on the old one.
    pub fn add_vps(&mut self, bits: &mut Bits) -> Result<(), String> {
        let raw = rest(bits);
        let (id, overread) = parse_vps(bits)?;
        let id = id as usize;
        // ffmpeg keeps an overread VPS where it has none of the id; shortcut: that one it also
        // complains about, which is left unsaid here
        if let Some(said) = overread
            && self.vps[id].is_some()
        {
            return Err(said);
        }
        if self.vps[id].as_deref() != Some(&raw[..]) {
            for sps in 0..self.sps.len() {
                if self.sps[sps]
                    .as_ref()
                    .is_some_and(|s| s.vps_id as usize == id)
                {
                    self.remove_sps(sps);
                }
            }
            self.vps[id] = Some(raw.into());
        }
        Ok(())
    }

    pub fn add_sps(&mut self, bits: &mut Bits) -> Result<(), String> {
        let sps = parse_sps(bits, Some(self))?;
        let id = sps.id as usize;
        if self.sps[id].as_deref() != Some(&sps) {
            self.remove_sps(id);
            self.sps[id] = Some(Arc::new(sps));
        }
        Ok(())
    }

    pub fn add_pps(&mut self, bits: &mut Bits) -> Result<(), String> {
        let pps = parse_pps(bits, self)?;
        let id = pps.id as usize;
        self.pps[id] = Some(Arc::new(pps));
        Ok(())
    }

    fn remove_sps(&mut self, id: usize) {
        for pps in &mut self.pps {
            if pps.as_ref().is_some_and(|p| p.sps.id as usize == id) {
                *pps = None;
            }
        }
        self.sps[id] = None;
    }
}

/// The bytes from the reader's position to the end of its meaningful bits.
fn rest(bits: &Bits) -> Vec<u8> {
    let data = bits.data();
    let from = (bits.position() / 8).min(data.len());
    let to = bits.end().div_ceil(8).clamp(from, data.len());
    data[from..to].to_vec()
}

/// ceil(log2(n)) as ffmpeg's `av_ceil_log2`, 0 for n of 0 and 1.
pub fn ceil_log2(n: u32) -> u32 {
    if n <= 1 {
        0
    } else {
        32 - (n - 1).leading_zeros()
    }
}

/// The id of the VPS, and ffmpeg's complaint when it was read past its end.
fn parse_vps(bits: &mut Bits) -> Result<(u32, Option<String>), String> {
    let id = bits.bits(4);
    if bits.bits(2) != 3 {
        return Err("vps_reserved_three_2bits is not three".into());
    }
    bits.skip(6);
    let max_sub_layers = bits.bits(3) + 1;
    bits.skip(1);
    if bits.bits(16) != 0xFFFF {
        return Err("vps_reserved_ffff_16bits is not 0xffff".into());
    }
    if max_sub_layers > 7 {
        return Err(format!("vps_max_sub_layers out of range: {max_sub_layers}"));
    }
    profile_tier_level(bits, max_sub_layers)?;
    let ordering_info = bits.bit();
    let start = if ordering_info { 0 } else { max_sub_layers - 1 };
    for _ in start..max_sub_layers {
        let buffering = bits.ue().wrapping_add(1);
        bits.ue();
        bits.ue();
        if buffering > 16 || buffering == 0 {
            return Err(format!(
                "vps_max_dec_pic_buffering_minus1 out of range: {}",
                buffering.wrapping_sub(1) as i32
            ));
        }
    }
    let max_layer_id = bits.bits(6);
    let layer_sets = u64::from(bits.ue()) + 1;
    if !(1..=1024).contains(&layer_sets)
        || (layer_sets - 1) * (u64::from(max_layer_id) + 1) > bits.left().max(0) as u64
    {
        return Err("too many layer_id_included_flags".into());
    }
    bits.skip(((layer_sets - 1) * (u64::from(max_layer_id) + 1)) as usize);
    if bits.bit() {
        bits.skip(64);
        if bits.bit() {
            bits.ue();
        }
        let hrd_count = bits.ue();
        if u64::from(hrd_count) > layer_sets {
            return Err(format!(
                "vps_num_hrd_parameters {} is invalid",
                hrd_count as i32
            ));
        }
        for i in 0..hrd_count {
            bits.ue();
            let common = i == 0 || bits.bit();
            Hrd::default().parse(bits, common, max_sub_layers)?;
        }
    }
    bits.skip(1);
    let overread = (bits.left() < 0).then(|| format!("Overread VPS by {} bits", -bits.left()));
    Ok((id, overread))
}

/// profile_tier_level() of 7.3.3; the general profile_idc.
fn profile_tier_level(bits: &mut Bits, max_sub_layers: u32) -> Result<u32, String> {
    if bits.left() < 2 + 1 + 5 + 32 + 4 + 43 + 1 + 8 + if max_sub_layers > 1 { 16 } else { 0 } {
        return Err("PTL information too short".into());
    }
    bits.skip(3);
    let mut profile_idc = bits.bits(5);
    let compatible = bits.bits(32);
    if profile_idc == 0 && compatible & 0x7FFF_FFFF != 0 {
        // the first compatible profile after 0, as ffmpeg reads them in order
        profile_idc = (compatible & 0x7FFF_FFFF).leading_zeros();
    }
    // flags, constraint bits, inbld/reserved and level_idc
    bits.skip(4 + 43 + 1 + 8);
    let present: Vec<(bool, bool)> = (1..max_sub_layers)
        .map(|_| (bits.bit(), bits.bit()))
        .collect();
    if max_sub_layers > 1 {
        bits.skip(2 * (9 - max_sub_layers as usize));
    }
    for (i, (profile, level)) in present.into_iter().enumerate() {
        if profile {
            if bits.left() < 2 + 1 + 5 + 32 + 4 + 43 + 1 {
                return Err(format!("PTL information for sublayer {i} too short"));
            }
            bits.skip(88);
        }
        if level {
            if bits.left() < 8 {
                return Err(format!("Not enough data for sublayer {i} level_idc"));
            }
            bits.skip(8);
        }
    }
    Ok(profile_idc)
}

/// hrd_parameters() of E.2.2. ffmpeg keeps its flags from one sub-layer to the next, and so
/// does this reader.
#[derive(Default)]
struct Hrd {
    nal: bool,
    vcl: bool,
    sub_pic: bool,
    fixed_within_cvs: bool,
    low_delay: bool,
}

impl Hrd {
    fn parse(&mut self, bits: &mut Bits, common: bool, max_sub_layers: u32) -> Result<(), String> {
        if common {
            self.nal = bits.bit();
            self.vcl = bits.bit();
            if self.nal || self.vcl {
                self.sub_pic = bits.bit();
                if self.sub_pic {
                    bits.skip(8 + 5 + 1 + 5);
                }
                bits.skip(8);
                if self.sub_pic {
                    bits.skip(4);
                }
                bits.skip(15);
            }
        }
        for _ in 0..max_sub_layers {
            let fixed_general = bits.bit();
            if !fixed_general {
                self.fixed_within_cvs = bits.bit();
            }
            if self.fixed_within_cvs || fixed_general {
                bits.ue();
            } else {
                self.low_delay = bits.bit();
            }
            let mut cpb_count = 1;
            if !self.low_delay {
                let minus1 = bits.ue();
                if minus1 > 31 {
                    return Err(format!("nb_cpb {} invalid", minus1 as i32));
                }
                cpb_count = minus1 + 1;
            }
            for present in [self.nal, self.vcl] {
                if present {
                    for _ in 0..cpb_count {
                        bits.ue();
                        bits.ue();
                        if self.sub_pic {
                            bits.ue();
                            bits.ue();
                        }
                        bits.skip(1);
                    }
                }
            }
        }
        Ok(())
    }
}

/// SubWidthC and SubHeightC by chroma_format_idc.
const SUB_WIDTH: [u32; 4] = [1, 2, 2, 1];
const SUB_HEIGHT: [u32; 4] = [1, 2, 1, 1];

/// Parses an SPS RBSP after its NAL unit header. Without `known` the VPS it names is not looked
/// for, as when ffprobe reads a transport stream.
pub fn parse_sps(bits: &mut Bits, known: Option<&ParamSets>) -> Result<Sps, String> {
    let raw = rest(bits);
    let vps_id = bits.bits(4);
    if known.is_some_and(|sets| sets.vps[vps_id as usize].is_none()) {
        return Err(format!("VPS {vps_id} does not exist"));
    }
    let max_sub_layers = bits.bits(3) + 1;
    if max_sub_layers > 7 {
        return Err(format!("sps_max_sub_layers out of range: {max_sub_layers}"));
    }
    bits.skip(1);
    let profile_idc = profile_tier_level(bits, max_sub_layers)?;
    let id = bits.ue();
    if id >= 16 {
        return Err(format!("SPS id out of range: {}", id as i32));
    }
    let mut chroma_format_idc = bits.ue();
    if chroma_format_idc > 3 {
        return Err(format!(
            "chroma_format_idc {} is invalid",
            chroma_format_idc as i32
        ));
    }
    let separate_colour_plane = chroma_format_idc == 3 && bits.bit();
    if separate_colour_plane {
        chroma_format_idc = 0;
    }
    let (width, height) = (bits.ue(), bits.ue());
    // av_image_check_size: (w + 128) * (h + 128) < INT_MAX / 8
    if width == 0
        || height == 0
        || width > i32::MAX as u32
        || height > i32::MAX as u32
        || (u64::from(width) + 128) * (u64::from(height) + 128) >= i32::MAX as u64 / 8
    {
        return Err(format!(
            "Picture size {width}x{height} is invalid",
            width = width as i32,
            height = height as i32
        ));
    }
    let mut window = [0u64; 4];
    if bits.bit() {
        let (x, y) = (
            u64::from(SUB_WIDTH[chroma_format_idc as usize]),
            u64::from(SUB_HEIGHT[chroma_format_idc as usize]),
        );
        window = [
            u64::from(bits.ue()) * x,
            u64::from(bits.ue()) * x,
            u64::from(bits.ue()) * y,
            u64::from(bits.ue()) * y,
        ];
    }
    let bit_depth = bits.ue().saturating_add(8);
    if bit_depth > 16 {
        return Err(format!("Luma bit depth ({bit_depth}) is out of range"));
    }
    let bit_depth_chroma = bits.ue().saturating_add(8);
    if bit_depth_chroma > 16 {
        return Err(format!(
            "Chroma bit depth ({bit_depth_chroma}) is out of range"
        ));
    }
    if chroma_format_idc != 0 && bit_depth_chroma != bit_depth {
        return Err(format!(
            "Luma bit depth ({bit_depth}) is different from chroma bit depth \
             ({bit_depth_chroma}), this is unsupported."
        ));
    }
    if !matches!(bit_depth, 8 | 9 | 10 | 12) {
        return Err(format!(
            "The following bit-depths are currently specified: 8, 9, 10 and 12 bits, \
             chroma_format_idc is {chroma_format_idc}, depth is {bit_depth}"
        ));
    }
    let log2_max_poc_lsb = bits.ue().saturating_add(4);
    if log2_max_poc_lsb > 16 {
        return Err(format!(
            "log2_max_pic_order_cnt_lsb_minus4 out range: {}",
            log2_max_poc_lsb as i32 - 4
        ));
    }
    let ordering_info = bits.bit();
    let start = if ordering_info { 0 } else { max_sub_layers - 1 };
    for _ in start..max_sub_layers {
        let buffering = bits.ue().wrapping_add(1);
        let reorder = bits.ue();
        bits.ue();
        if buffering > 16 {
            return Err(format!(
                "sps_max_dec_pic_buffering_minus1 out of range: {}",
                buffering.wrapping_sub(1)
            ));
        }
        if reorder > buffering.wrapping_sub(1) && reorder > 15 {
            return Err(format!("sps_max_num_reorder_pics out of range: {reorder}"));
        }
    }
    let log2_min_cb = bits.ue().saturating_add(3);
    let diff_cb = bits.ue();
    let log2_min_tb = bits.ue().saturating_add(2);
    let diff_tb = bits.ue();
    if !(3..=30).contains(&log2_min_cb) {
        return Err(format!("Invalid value {log2_min_cb} for log2_min_cb_size"));
    }
    if diff_cb > 30 {
        return Err(format!(
            "Invalid value {diff_cb} for log2_diff_max_min_coding_block_size"
        ));
    }
    if log2_min_tb >= log2_min_cb || log2_min_tb < 2 {
        return Err("Invalid value for log2_min_tb_size".into());
    }
    if diff_tb > 30 {
        return Err(format!(
            "Invalid value {diff_tb} for log2_diff_max_min_transform_block_size"
        ));
    }
    let max_depth_inter = bits.ue();
    let max_depth_intra = bits.ue();
    if bits.bit() && bits.bit() {
        scaling_list_data(bits)?;
    }
    let amp = bits.bit();
    let sao = bits.bit();
    let pcm = if bits.bit() {
        let pcm = Pcm {
            bit_depth: bits.bits(4) + 1,
            bit_depth_chroma: bits.bits(4) + 1,
            log2_min: bits.ue().saturating_add(3),
            log2_max: 0,
        };
        let pcm = Pcm {
            log2_max: pcm.log2_min.saturating_add(bits.ue()),
            ..pcm
        };
        if pcm.bit_depth.max(pcm.bit_depth_chroma) > bit_depth {
            return Err(format!(
                "PCM bit depth ({}, {}) is greater than normal bit depth ({bit_depth})",
                pcm.bit_depth, pcm.bit_depth_chroma
            ));
        }
        bits.skip(1);
        Some(pcm)
    } else {
        None
    };
    let rps_count = bits.ue();
    if rps_count > 64 {
        return Err(format!("Too many short term RPS: {}.", rps_count as i32));
    }
    let mut st_rps: Vec<Rps> = Vec::with_capacity(rps_count as usize);
    for index in 0..rps_count as usize {
        let rps = short_term_rps(bits, &st_rps, rps_count as usize, Some(index))?;
        st_rps.push(rps);
    }
    let long_term = if bits.bit() {
        let count = bits.ue();
        if count > 32 {
            return Err(format!("Too many long term ref pics: {}.", count as i32));
        }
        Some(
            (0..count)
                .map(|_| {
                    bits.skip(log2_max_poc_lsb as usize);
                    bits.bit()
                })
                .collect(),
        )
    } else {
        None
    };
    let temporal_mvp = bits.bit();
    bits.skip(1);
    if bits.bit() {
        vui(bits, max_sub_layers);
    }
    let mut sps = Sps {
        raw,
        id,
        vps_id,
        profile_idc,
        chroma_format_idc,
        separate_colour_plane,
        width,
        height,
        cropped: (width, height),
        bit_depth,
        bit_depth_chroma,
        log2_max_poc_lsb,
        log2_min_cb,
        log2_ctb: log2_min_cb + diff_cb,
        log2_min_tb,
        log2_max_tb: log2_min_tb + diff_tb,
        max_depth_inter,
        max_depth_intra,
        amp,
        sao,
        pcm,
        st_rps,
        long_term,
        temporal_mvp,
        transform_skip_context: false,
        implicit_rdpcm: false,
        explicit_rdpcm: false,
        persistent_rice_adaptation: false,
        cabac_bypass_alignment: false,
        palette_mode: false,
        mv_resolution_control_idc: 0,
        ctb_width: 0,
        ctb_height: 0,
    };
    if bits.bit() {
        let range = bits.bit();
        let multilayer = bits.bit();
        let three_d = bits.bit();
        let scc = bits.bit();
        bits.skip(4);
        if range {
            bits.skip(1);
            sps.transform_skip_context = bits.bit();
            sps.implicit_rdpcm = bits.bit();
            sps.explicit_rdpcm = bits.bit();
            bits.skip(3);
            sps.persistent_rice_adaptation = bits.bit();
            sps.cabac_bypass_alignment = bits.bit();
        }
        if multilayer {
            bits.skip(1);
        }
        if three_d {
            bits.skip(2);
            bits.ue();
            bits.skip(4 + 3);
            bits.ue();
            bits.skip(5);
        }
        if scc {
            bits.skip(1);
            sps.palette_mode = bits.bit();
            if sps.palette_mode {
                bits.ue();
                bits.ue();
                if bits.bit() {
                    let count = u64::from(bits.ue()) + 1;
                    if count > 128 {
                        return Err(format!(
                            "sps_num_palette_predictor_initializers out of range: {}",
                            count
                        ));
                    }
                    let comps = if chroma_format_idc == 0 { 1 } else { 3 };
                    for comp in 0..comps {
                        let depth = if comp == 0 {
                            bit_depth
                        } else {
                            bit_depth_chroma
                        };
                        bits.skip(count as usize * depth as usize);
                    }
                }
            }
            sps.mv_resolution_control_idc = bits.bits(2);
            bits.skip(1);
        }
    }
    let [left, right, top, bottom] = window;
    if left + right < u64::from(width) && top + bottom < u64::from(height) {
        sps.cropped = (
            width - (left + right) as u32,
            height - (top + bottom) as u32,
        );
    }
    if sps.log2_ctb > 6 {
        return Err(format!("CTB size out of range: 2^{}", sps.log2_ctb));
    }
    if sps.log2_ctb < 4 {
        return Err(format!(
            "log2_ctb_size {} differs from the bounds of any known profile",
            sps.log2_ctb
        ));
    }
    sps.ctb_width = width.div_ceil(1 << sps.log2_ctb);
    sps.ctb_height = height.div_ceil(1 << sps.log2_ctb);
    if width % (1 << log2_min_cb) != 0 || height % (1 << log2_min_cb) != 0 {
        return Err("Invalid coded frame dimensions.".into());
    }
    if max_depth_inter > sps.log2_ctb - log2_min_tb {
        return Err(format!(
            "max_transform_hierarchy_depth_inter out of range: {}",
            max_depth_inter as i32
        ));
    }
    if max_depth_intra > sps.log2_ctb - log2_min_tb {
        return Err(format!(
            "max_transform_hierarchy_depth_intra out of range: {}",
            max_depth_intra as i32
        ));
    }
    if sps.log2_max_tb > sps.log2_ctb.min(5) {
        return Err(format!(
            "max transform block size out of range: {}",
            sps.log2_max_tb
        ));
    }
    if bits.left() < 0 {
        return Err(format!("Overread SPS by {} bits", -bits.left()));
    }
    Ok(sps)
}

/// scaling_list_data() of 7.3.4, read for its length and its two refusals.
fn scaling_list_data(bits: &mut Bits) -> Result<(), String> {
    for size in 0..4 {
        let step = if size == 3 { 3 } else { 1 };
        for matrix in (0..6).step_by(step) {
            if !bits.bit() {
                let delta = bits.ue();
                if delta != 0 && (matrix as u64) < u64::from(delta) * step as u64 {
                    return Err(format!(
                        "Invalid delta in scaling list data: {}.",
                        delta.wrapping_mul(step as u32) as i32
                    ));
                }
            } else {
                if size > 1 && !(-7..=247).contains(&bits.se()) {
                    // ffmpeg refuses the set without a word
                    return Err(String::new());
                }
                for _ in 0..(1usize << (4 + 2 * size)).min(64) {
                    bits.se();
                }
            }
        }
    }
    Ok(())
}

/// vui_parameters() of E.2.1, with ffmpeg's second try for streams that leave out the default
/// display window. Nothing in it makes ffmpeg refuse the SPS.
fn vui(bits: &mut Bits, max_sub_layers: u32) {
    if bits.bit() && bits.bits(8) == 255 {
        bits.skip(32);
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
    bits.skip(3);
    let backup = bits.position();
    let peek = bits.peek() >> 43;
    // ffmpeg takes 0x100000 here for an encoder that wrote the timing info in its place
    if !(bits.left() >= 68 && peek == 0x10_0000) && bits.bit() {
        for _ in 0..4 {
            bits.ue();
        }
    }
    let mut alternative = false;
    loop {
        if bits.bit() {
            if bits.left() < 66 && !alternative {
                bits.seek(backup);
                alternative = true;
                continue;
            }
            bits.skip(64);
            if bits.bit() {
                bits.ue();
            }
            // an HRD ffmpeg cannot read leaves the rest of the VUI as it is
            if bits.bit() && Hrd::default().parse(bits, true, max_sub_layers).is_err() {
                return;
            }
        }
        if bits.bit() {
            if bits.left() < 8 && !alternative {
                bits.seek(backup);
                alternative = true;
                continue;
            }
            bits.skip(3);
            for _ in 0..5 {
                bits.ue();
            }
        }
        if bits.left() < 1 && !alternative {
            bits.seek(backup);
            alternative = true;
            continue;
        }
        return;
    }
}

/// st_ref_pic_set() of 7.3.7 as ffmpeg's `ff_hevc_decode_short_term_rps` reads it: the set at
/// `index` of the SPS, or one in a slice header where `index` is `None`.
pub fn short_term_rps(
    bits: &mut Bits,
    sets: &[Rps],
    count: usize,
    index: Option<usize>,
) -> Result<Rps, String> {
    let predicted = index != Some(0) && count > 0 && bits.bit();
    if !predicted {
        let negative = bits.ue();
        let positive = bits.ue();
        if negative >= 16 || positive >= 16 {
            return Err("Too many refs in a short term RPS.".into());
        }
        let mut rps = Rps::default();
        for (number, sign) in [(negative, -1), (positive, 1)] {
            let mut previous = 0i32;
            for _ in 0..number {
                let delta = bits.ue().wrapping_add(1);
                if !(1..=32768).contains(&delta) {
                    return Err(format!("Invalid value of delta_poc: {}", delta as i32));
                }
                previous += sign * delta as i32;
                rps.delta_poc.push(previous);
                rps.used.push(bits.bit());
            }
        }
        return Ok(rps);
    }
    let reference = match index {
        Some(index) => &sets[index - 1],
        None => {
            let delta = bits.ue().wrapping_add(1);
            if delta as usize > count || delta == 0 {
                return Err(format!(
                    "Invalid value of delta_idx in slice header RPS: {} > {count}.",
                    delta as i32
                ));
            }
            &sets[count - delta as usize]
        }
    };
    let sign = bits.bit();
    let abs = bits.ue().wrapping_add(1);
    if abs > 32768 || abs == 0 {
        return Err(format!("Invalid value of abs_delta_rps: {}", abs as i32));
    }
    let delta_rps = if sign { -(abs as i32) } else { abs as i32 };
    let mut pairs: Vec<(i32, bool)> = Vec::new();
    for i in 0..=reference.delta_poc.len() {
        let used = bits.bit();
        if used || bits.bit() {
            let base = reference.delta_poc.get(i).copied().unwrap_or(0);
            pairs.push((delta_rps + base, used));
        }
    }
    if pairs.len() >= 32 {
        return Err(format!("Invalid num_delta_pocs: {}", pairs.len()));
    }
    // ffmpeg sorts increasing, then puts the negative ones largest first
    pairs.sort_by_key(|&(delta, _)| delta);
    let negative = pairs.iter().filter(|&&(delta, _)| delta < 0).count();
    pairs[..negative].reverse();
    Ok(Rps {
        delta_poc: pairs.iter().map(|&(delta, _)| delta).collect(),
        used: pairs.iter().map(|&(_, used)| used).collect(),
    })
}

fn parse_pps(bits: &mut Bits, known: &ParamSets) -> Result<Pps, String> {
    let id = bits.ue();
    if id >= 64 {
        return Err(format!("PPS id out of range: {}", id as i32));
    }
    let sps_id = bits.ue();
    if sps_id >= 16 {
        return Err(format!("SPS id out of range: {}", sps_id as i32));
    }
    let Some(sps) = known.sps[sps_id as usize].clone() else {
        return Err(format!("SPS {sps_id} does not exist."));
    };
    let dependent_slice_segments = bits.bit();
    let output_flag_present = bits.bit();
    let num_extra_slice_header_bits = bits.bits(3);
    let sign_data_hiding = bits.bit();
    let cabac_init_present = bits.bit();
    let num_ref_idx_default = [bits.ue().wrapping_add(1), bits.ue().wrapping_add(1)];
    if num_ref_idx_default.iter().any(|&n| n >= 16 || n == 0) {
        // ffmpeg says so but leaves its return value at 0: the PPS is dropped without an error
        return Err(format!(
            "Too many default refs in PPS: {}/{}.",
            num_ref_idx_default[0] as i32, num_ref_idx_default[1] as i32
        ));
    }
    let init_qp_minus26 = bits.se();
    let _constrained_intra = bits.bit();
    let transform_skip = bits.bit();
    let cu_qp_delta = bits.bit();
    let diff_cu_qp_delta_depth = if cu_qp_delta { bits.ue() } else { 0 };
    if diff_cu_qp_delta_depth > sps.log2_ctb - sps.log2_min_cb {
        return Err(format!(
            "diff_cu_qp_delta_depth {} is invalid",
            diff_cu_qp_delta_depth as i32
        ));
    }
    for name in ["cb", "cr"] {
        let offset = bits.se();
        if !(-12..=12).contains(&offset) {
            return Err(format!("pps_{name}_qp_offset out of range: {offset}"));
        }
    }
    let slice_chroma_qp_offsets_present = bits.bit();
    let weighted_pred = bits.bit();
    let weighted_bipred = bits.bit();
    let transquant_bypass = bits.bit();
    let tiles = bits.bit();
    let entropy_coding_sync = bits.bit();
    let mut columns = vec![sps.ctb_width];
    let mut rows = vec![sps.ctb_height];
    if tiles {
        let column_count = bits.ue();
        let row_count = bits.ue();
        if column_count >= sps.ctb_width {
            return Err(format!(
                "num_tile_columns_minus1 out of range: {}",
                column_count as i32
            ));
        }
        if row_count >= sps.ctb_height {
            return Err(format!(
                "num_tile_rows_minus1 out of range: {}",
                row_count as i32
            ));
        }
        let (column_count, row_count) = (column_count + 1, row_count + 1);
        if bits.bit() {
            columns = uniform(sps.ctb_width, column_count);
            rows = uniform(sps.ctb_height, row_count);
        } else {
            columns = explicit(bits, sps.ctb_width, column_count)
                .ok_or_else(|| "Invalid tile widths.".to_string())?;
            rows = explicit(bits, sps.ctb_height, row_count)
                .ok_or_else(|| "Invalid tile heights.".to_string())?;
        }
        bits.skip(1);
    }
    let loop_filter_across_slices = bits.bit();
    let deblocking_control_present = bits.bit();
    let (mut deblocking_override_enabled, mut disable_deblocking) = (false, false);
    if deblocking_control_present {
        deblocking_override_enabled = bits.bit();
        disable_deblocking = bits.bit();
        if !disable_deblocking {
            for name in ["beta", "tc"] {
                let offset = bits.se();
                if !(-6..=6).contains(&offset) {
                    return Err(format!("pps_{name}_offset_div2 out of range: {offset}"));
                }
            }
        }
    }
    if bits.bit() {
        scaling_list_data(bits)?;
    }
    let lists_modification_present = bits.bit();
    let merge_level = bits.ue();
    if merge_level > sps.log2_ctb {
        return Err(format!(
            "log2_parallel_merge_level_minus2 out of range: {}",
            merge_level as i32
        ));
    }
    let slice_header_extension_present = bits.bit();
    let mut pps = Pps {
        id,
        sps: sps.clone(),
        dependent_slice_segments,
        output_flag_present,
        num_extra_slice_header_bits,
        sign_data_hiding,
        cabac_init_present,
        num_ref_idx_default,
        init_qp_minus26,
        transform_skip,
        cu_qp_delta,
        diff_cu_qp_delta_depth,
        slice_chroma_qp_offsets_present,
        weighted_pred,
        weighted_bipred,
        transquant_bypass,
        tiles,
        entropy_coding_sync,
        loop_filter_across_slices,
        deblocking_override_enabled,
        deblocking_control_present,
        disable_deblocking,
        lists_modification_present,
        slice_header_extension_present,
        log2_max_transform_skip_size: 2,
        cross_component_prediction: false,
        chroma_qp_offset_list: false,
        diff_cu_chroma_qp_offset_depth: 0,
        chroma_qp_offset_list_len_minus1: 0,
        slice_act_qp_offsets_present: false,
        curr_pic_ref: false,
        rs_to_ts: Vec::new(),
        ts_to_rs: Vec::new(),
        tile_id: Vec::new(),
        column_start: Vec::new(),
    };
    if bits.bit() {
        let range = bits.bit();
        let multilayer = bits.bit();
        let three_d = bits.bit();
        let scc = bits.bit();
        bits.skip(4);
        if sps.profile_idc >= 4 && range {
            range_extension(bits, &mut pps)?;
        }
        // shortcut: the multilayer and 3D extensions are not read, so an SCC extension behind
        // one of them is missed; read them when a film in the collection carries them
        if scc && !multilayer && !three_d {
            scc_extension(bits, &mut pps)?;
        }
    }
    tile_scan(&mut pps, &columns, &rows);
    Ok(pps)
}

fn uniform(ctbs: u32, count: u32) -> Vec<u32> {
    (0..count)
        .map(|i| (i + 1) * ctbs / count - i * ctbs / count)
        .collect()
}

fn explicit(bits: &mut Bits, ctbs: u32, count: u32) -> Option<Vec<u32>> {
    let mut sizes: Vec<u32> = Vec::with_capacity(count as usize);
    let mut sum = 0u64;
    for _ in 1..count {
        let size = u64::from(bits.ue()) + 1;
        sum += size;
        sizes.push(size as u32);
    }
    if sum >= u64::from(ctbs) {
        return None;
    }
    sizes.push(ctbs - sum as u32);
    Some(sizes)
}

fn range_extension(bits: &mut Bits, pps: &mut Pps) -> Result<(), String> {
    if pps.transform_skip {
        pps.log2_max_transform_skip_size = bits.ue().saturating_add(2);
    }
    pps.cross_component_prediction = bits.bit();
    pps.chroma_qp_offset_list = bits.bit();
    if pps.chroma_qp_offset_list {
        pps.diff_cu_chroma_qp_offset_depth = bits.ue();
        pps.chroma_qp_offset_list_len_minus1 = bits.ue();
        if pps.chroma_qp_offset_list_len_minus1 > 5 {
            return Err(
                "chroma_qp_offset_list_len_minus1 shall be in the range [0, 5].".to_string(),
            );
        }
        for _ in 0..=pps.chroma_qp_offset_list_len_minus1 {
            bits.se();
            bits.se();
        }
    }
    let luma = bits.ue();
    let chroma = bits.ue();
    let sps = &pps.sps;
    if luma > sps.bit_depth.saturating_sub(10) || chroma > sps.bit_depth_chroma.saturating_sub(10) {
        // refused without a word
        return Err(String::new());
    }
    Ok(())
}

fn scc_extension(bits: &mut Bits, pps: &mut Pps) -> Result<(), String> {
    pps.curr_pic_ref = bits.bit();
    if bits.bit() {
        pps.slice_act_qp_offsets_present = bits.bit();
        let offsets = [bits.se() - 5, bits.se() - 5, bits.se() - 3];
        if offsets.iter().any(|offset| !(-11..=11).contains(offset)) {
            return Err("PpsActQpOffsetY/Cb/Cr shall be in the range of [-12, 12].".into());
        }
    }
    if bits.bit() {
        let count = bits.ue();
        if count > 0 {
            if count > 128 {
                return Err(format!(
                    "pps_num_palette_predictor_initializers out of range: {count}"
                ));
            }
            let monochrome = bits.bit();
            let luma = bits.ue().saturating_add(8);
            let sps = &pps.sps;
            let mut depths = vec![luma];
            if luma != sps.bit_depth {
                return Err(String::new());
            }
            if !monochrome {
                let chroma = bits.ue().saturating_add(8);
                if chroma != sps.bit_depth_chroma {
                    return Err(String::new());
                }
                depths.extend([chroma, chroma]);
            }
            for depth in depths {
                bits.skip(count as usize * depth as usize);
            }
        }
    }
    Ok(())
}

/// CtbAddrRsToTs and the rest of 6.5.1 for tiles of these widths and heights in CTBs.
fn tile_scan(pps: &mut Pps, columns: &[u32], rows: &[u32]) {
    let (width, height) = (pps.sps.ctb_width, pps.sps.ctb_height);
    let bounds = |sizes: &[u32]| {
        let mut bounds = vec![0u32];
        for size in sizes {
            bounds.push(bounds.last().unwrap() + size);
        }
        bounds
    };
    let (col_bd, row_bd) = (bounds(columns), bounds(rows));
    let tile_of = |bd: &[u32], at: u32| bd.iter().rposition(|&start| start <= at).unwrap();
    let count = (width * height) as usize;
    pps.rs_to_ts = vec![0; count];
    pps.ts_to_rs = vec![0; count];
    pps.tile_id = vec![0; count];
    for rs in 0..width * height {
        let (x, y) = (rs % width, rs / width);
        let (tile_x, tile_y) = (tile_of(&col_bd, x), tile_of(&row_bd, y));
        let mut ts: u32 = columns[..tile_x].iter().map(|w| w * rows[tile_y]).sum();
        ts += rows[..tile_y].iter().map(|h| width * h).sum::<u32>();
        ts += (y - row_bd[tile_y]) * columns[tile_x] + x - col_bd[tile_x];
        pps.rs_to_ts[rs as usize] = ts;
        pps.ts_to_rs[ts as usize] = rs;
        pps.tile_id[ts as usize] = (tile_y * columns.len() + tile_x) as u32;
    }
    pps.column_start = (0..width).map(|x| col_bd[tile_of(&col_bd, x)]).collect();
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::bitstream::payload_bits;
    pub use crate::bitstream::tests::Writer;

    fn read(rbsp: &[u8]) -> Bits<'_> {
        Bits::new(rbsp, payload_bits(rbsp))
    }

    /// The fields of a general profile_tier_level of Main profile, level 3.
    fn ptl(writer: &mut Writer) -> &mut Writer {
        writer
            .u(2, 0)
            .u(1, 0)
            .u(5, 1)
            .u(32, 0x6000_0000)
            .u(4, 0b1001)
            .u(43, 0)
            .u(1, 0)
            .u(8, 90)
    }

    pub fn vps() -> Vec<u8> {
        let mut w = Writer::new();
        w.u(4, 0).u(2, 3).u(6, 0).u(3, 0).u(1, 1).u(16, 0xFFFF);
        ptl(&mut w);
        w.u(1, 1).ue(4).ue(2).ue(0).u(6, 0).ue(0).u(1, 0).u(1, 0);
        w.finish()
    }

    /// A Main SPS of `width` x `height` with 16x16 CTBs, 8x8 coding blocks and 4x4 to 16x16
    /// transforms, SAO and AMP on, and one short-term RPS of one used picture before.
    pub fn sps(width: u64, height: u64) -> Vec<u8> {
        let mut w = Writer::new();
        w.u(4, 0).u(3, 0).u(1, 1);
        ptl(&mut w);
        w.ue(0).ue(1).ue(width).ue(height).u(1, 0);
        w.ue(0).ue(0).ue(4).u(1, 1).ue(4).ue(2).ue(0);
        w.ue(0).ue(1).ue(0).ue(2).ue(1).ue(1);
        w.u(1, 0).u(1, 1).u(1, 1).u(1, 0);
        w.ue(1).ue(1).ue(0).ue(0).u(1, 1);
        w.u(1, 0).u(1, 1).u(1, 0).u(1, 0).u(1, 0);
        w.finish()
    }

    /// PPS 0 on SPS 0 with cu_qp_delta, sign hiding and, as asked, transform skip, tiles of
    /// `tiles` columns and rows, and wavefronts.
    pub fn pps(transform_skip: bool, tiles: Option<(u64, u64)>, wpp: bool) -> Vec<u8> {
        let mut w = Writer::new();
        w.ue(0)
            .ue(0)
            .u(1, 0)
            .u(1, 0)
            .u(3, 0)
            .u(1, 1)
            .u(1, 0)
            .ue(0)
            .ue(0)
            .se(0);
        w.u(1, 0).u(1, u64::from(transform_skip)).u(1, 1).ue(0);
        w.se(0).se(0).u(1, 0).u(1, 0).u(1, 0).u(1, 0);
        w.u(1, u64::from(tiles.is_some())).u(1, u64::from(wpp));
        if let Some((columns, rows)) = tiles {
            w.ue(columns - 1).ue(rows - 1).u(1, 1).u(1, 1);
        }
        w.u(1, 1).u(1, 0).u(1, 0).u(1, 0).ue(0).u(1, 0).u(1, 0);
        w.finish()
    }

    pub fn sets(pps_rbsp: &[u8]) -> ParamSets {
        let mut sets = ParamSets::default();
        sets.add_vps(&mut read(&vps())).unwrap();
        sets.add_sps(&mut read(&sps(64, 48))).unwrap();
        sets.add_pps(&mut read(pps_rbsp)).unwrap();
        sets
    }

    #[test]
    fn an_sps_gives_the_coding_tree_layout() {
        let sets = sets(&pps(false, None, false));
        let sps = sets.sps[0].as_ref().unwrap();
        assert_eq!((sps.width, sps.height), (64, 48));
        assert_eq!((sps.ctb_width, sps.ctb_height), (4, 3));
        assert_eq!((sps.log2_min_cb, sps.log2_ctb), (3, 4));
        assert_eq!((sps.log2_min_tb, sps.log2_max_tb), (2, 4));
        assert_eq!(sps.st_rps[0].delta_poc, [-1]);
        assert!(sps.sao && sps.amp && sps.pcm.is_none());
    }

    #[test]
    fn an_sps_without_its_vps_or_out_of_range_is_refused_with_ffmpegs_words() {
        let mut sets = ParamSets::default();
        assert_eq!(
            sets.add_sps(&mut read(&sps(64, 48))),
            Err("VPS 0 does not exist".to_string())
        );
        sets.add_vps(&mut read(&vps())).unwrap();
        assert_eq!(
            sets.add_sps(&mut read(&sps(0, 48))),
            Err("Picture size 0x48 is invalid".to_string())
        );
        let whole = sps(64, 48);
        assert!(sets.add_sps(&mut read(&whole[..whole.len() - 3])).is_err());
        assert_eq!(
            sets.add_pps(&mut read(&pps(false, None, false))),
            Err("SPS 0 does not exist.".to_string())
        );
    }

    #[test]
    fn a_new_sps_drops_the_pps_on_the_old_one() {
        let mut sets = sets(&pps(false, None, false));
        sets.add_sps(&mut read(&sps(64, 48))).unwrap();
        assert!(sets.pps[0].is_some(), "the same SPS again keeps it");
        sets.add_sps(&mut read(&sps(64, 64))).unwrap();
        assert!(sets.pps[0].is_none());
    }

    #[test]
    fn tiles_reorder_the_coding_tree_blocks_by_tile() {
        let sets = sets(&pps(false, Some((2, 1)), false));
        let pps = sets.pps[0].as_ref().unwrap();
        // 4x3 CTBs in two tiles two CTBs wide
        assert_eq!(pps.ts_to_rs, [0, 1, 4, 5, 8, 9, 2, 3, 6, 7, 10, 11]);
        assert_eq!(pps.tile_id, [0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 1, 1]);
        assert_eq!(pps.column_start, [0, 0, 2, 2]);
        assert_eq!(pps.rs_to_ts[2], 6);
    }

    #[test]
    fn a_predicted_rps_is_ordered_as_ffmpeg_orders_it() {
        // two before and one after, predicted with delta_rps -1 using all and the new one
        let base = Rps {
            delta_poc: vec![-1, -3, 2],
            used: vec![true, true, true],
        };
        let rbsp = Writer::new().u(1, 1).u(1, 1).ue(0).u(4, 0b1111).finish();
        let rps = short_term_rps(&mut read(&rbsp), &[base], 1, Some(1)).unwrap();
        assert_eq!(rps.delta_poc, [-1, -2, -4, 1]);
        assert_eq!(rps.used_count(), 4);
    }
}
