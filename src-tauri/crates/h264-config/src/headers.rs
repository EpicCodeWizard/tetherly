//! Minimal H.264 header parsing. Only the few bytes we read ourselves are unescaped.

use crate::nal_scan::NAL_IDR;

/// Removes emulation-prevention bytes (00 00 03 -> 00 00). Returns bytes written.
pub fn unescape(src: &[u8], dst: &mut [u8]) -> usize {
    let mut o = 0;
    let mut zeros = 0;
    for &b in src {
        if o >= dst.len() {
            break;
        }
        if zeros >= 2 && b == 3 {
            zeros = 0;
            continue;
        }
        dst[o] = b;
        o += 1;
        zeros = if b == 0 { zeros + 1 } else { 0 };
    }
    o
}

/// Picture size from an HEVC SPS RBSP (after the NAL header); one temporal layer only, else None.
pub fn hevc_sps_size(rbsp: &[u8]) -> Option<(u32, u32)> {
    let mut r = BitReader::new(rbsp);
    r.u(4); // sps_video_parameter_set_id
    if r.u(3) != 0 {
        return None; // more than one sub-layer: profile_tier_level grows
    }
    r.u(1); // temporal_id_nesting
    // profile_tier_level(1, 0): 2+1+5 bits, 32 compat flags, 48 constraint bits, level 8 bits.
    for _ in 0..(8 + 32 + 48 + 8) / 8 {
        r.u(8);
    }
    r.ue(); // sps_seq_parameter_set_id
    let chroma = r.ue();
    if chroma == 3 {
        r.u(1);
    }
    let (mut w, mut h) = (r.ue(), r.ue());
    if r.bit() == 1 {
        let (sub_w, sub_h) = if chroma == 1 {
            (2, 2)
        } else if chroma == 2 {
            (2, 1)
        } else {
            (1, 1)
        };
        let (l, rr, t, b) = (r.ue(), r.ue(), r.ue(), r.ue());
        w = w.saturating_sub(sub_w * (l + rr));
        h = h.saturating_sub(sub_h * (t + b));
    }
    if r.overrun() || w == 0 || h == 0 {
        None
    } else {
        Some((w, h))
    }
}

pub struct BitReader<'a> {
    p: &'a [u8],
    bits: usize,
    pos: usize,
}

impl<'a> BitReader<'a> {
    pub fn new(p: &'a [u8]) -> Self {
        BitReader {
            p,
            bits: p.len() * 8,
            pos: 0,
        }
    }
    pub fn overrun(&self) -> bool {
        self.pos > self.bits
    }
    pub fn bit(&mut self) -> u32 {
        if self.pos >= self.bits {
            self.pos += 1;
            return 0;
        }
        let b = (self.p[self.pos >> 3] >> (7 - (self.pos & 7))) & 1;
        self.pos += 1;
        b as u32
    }
    pub fn u(&mut self, n: u32) -> u32 {
        let mut v = 0u32;
        for _ in 0..n {
            v = (v << 1) | self.bit();
        }
        v
    }
    pub fn ue(&mut self) -> u32 {
        let mut lz = 0;
        while self.bit() == 0 {
            lz += 1;
            if lz > 31 || self.overrun() {
                return 0;
            }
        }
        if lz == 0 {
            return 0;
        }
        ((1u32 << lz) - 1).wrapping_add(self.u(lz))
    }
    pub fn se(&mut self) -> i32 {
        let k = self.ue();
        if k & 1 != 0 {
            k.div_ceil(2) as i32
        } else {
            -((k / 2) as i32)
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Sps {
    pub valid: bool,
    pub profile_idc: u8,
    pub constraint_flags: u8,
    pub level_idc: u8,
    pub sps_id: u32,
    pub chroma_format_idc: u32,
    pub bit_depth_luma: u32,
    pub bit_depth_chroma: u32,
    pub log2_max_frame_num: u32,
    pub poc_type: u32,
    pub log2_max_poc_lsb: u32,
    pub delta_pic_order_always_zero: bool,
    pub num_ref_frames: u32,
    pub frame_mbs_only: bool,
    pub width_mbs: u32,
    pub height_map_units: u32,
    pub crop: [u32; 4],
    pub width: u32,
    pub height: u32,
    pub vui_present: bool,
    pub timing_info_present: bool,
    pub num_units_in_tick: u32,
    pub time_scale: u32,
    pub full_range: bool,
}

impl Default for Sps {
    fn default() -> Self {
        Sps {
            valid: false,
            profile_idc: 0,
            constraint_flags: 0,
            level_idc: 0,
            sps_id: 0,
            chroma_format_idc: 1,
            bit_depth_luma: 8,
            bit_depth_chroma: 8,
            log2_max_frame_num: 4,
            poc_type: 0,
            log2_max_poc_lsb: 4,
            delta_pic_order_always_zero: false,
            num_ref_frames: 0,
            frame_mbs_only: true,
            width_mbs: 0,
            height_map_units: 0,
            crop: [0; 4],
            width: 0,
            height: 0,
            vui_present: false,
            timing_info_present: false,
            num_units_in_tick: 0,
            time_scale: 0,
            full_range: false,
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Pps {
    pub valid: bool,
    pub pps_id: u32,
    pub sps_id: u32,
    pub bottom_field_pic_order_in_frame_present: bool,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct SliceHeader {
    pub valid: bool,
    pub first_mb: u32,
    pub slice_type: u32,
    pub pps_id: u32,
    pub frame_num: u32,
    pub field_pic: bool,
    pub bottom_field: bool,
    pub idr_pic_id: u32,
    pub poc_lsb: u32,
}

fn skip_scaling_list(br: &mut BitReader, size: usize) {
    let (mut last, mut next) = (8i32, 8i32);
    for _ in 0..size {
        if next != 0 {
            next = (last + br.se() + 256) % 256;
        }
        last = if next == 0 { last } else { next };
    }
}

pub fn parse_sps(rbsp: &[u8]) -> Option<Sps> {
    let mut br = BitReader::new(rbsp);
    let mut s = Sps {
        profile_idc: br.u(8) as u8,
        constraint_flags: br.u(8) as u8,
        level_idc: br.u(8) as u8,
        ..Sps::default()
    };
    s.sps_id = br.ue();
    let p = s.profile_idc;
    if matches!(
        p,
        100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135
    ) {
        s.chroma_format_idc = br.ue();
        if s.chroma_format_idc == 3 {
            br.u(1);
        }
        s.bit_depth_luma = br.ue() + 8;
        s.bit_depth_chroma = br.ue() + 8;
        br.u(1);
        if br.u(1) != 0 {
            let lists = if s.chroma_format_idc != 3 { 8 } else { 12 };
            for i in 0..lists {
                if br.u(1) != 0 {
                    skip_scaling_list(&mut br, if i < 6 { 16 } else { 64 });
                }
            }
        }
    }
    s.log2_max_frame_num = br.ue() + 4;
    s.poc_type = br.ue();
    if s.poc_type == 0 {
        s.log2_max_poc_lsb = br.ue() + 4;
    } else if s.poc_type == 1 {
        s.delta_pic_order_always_zero = br.u(1) != 0;
        br.se();
        br.se();
        let cycle = br.ue();
        if cycle > 255 {
            return None;
        }
        for _ in 0..cycle {
            br.se();
        }
    }
    s.num_ref_frames = br.ue();
    br.u(1);
    s.width_mbs = br.ue().wrapping_add(1);
    s.height_map_units = br.ue().wrapping_add(1);
    s.frame_mbs_only = br.u(1) != 0;
    if !s.frame_mbs_only {
        br.u(1);
    }
    br.u(1);
    if br.u(1) != 0 {
        s.crop = [br.ue(), br.ue(), br.ue(), br.ue()];
    }
    s.vui_present = br.u(1) != 0;
    if s.vui_present {
        if br.u(1) != 0 && br.u(8) == 255 {
            br.u(32);
        }
        if br.u(1) != 0 {
            br.u(1);
        }
        if br.u(1) != 0 {
            br.u(3);
            s.full_range = br.u(1) != 0;
            if br.u(1) != 0 {
                br.u(24);
            }
        }
        if br.u(1) != 0 {
            br.ue();
            br.ue();
        }
        s.timing_info_present = br.u(1) != 0;
        if s.timing_info_present {
            s.num_units_in_tick = br.u(32);
            s.time_scale = br.u(32);
        }
    }
    let fmo = if s.frame_mbs_only { 1 } else { 0 };
    let frame_height_mbs = (2 - fmo) * s.height_map_units;
    let (mut cx, mut cy) = (1u32, 2 - fmo);
    if s.chroma_format_idc == 1 {
        cx = 2;
        cy *= 2;
    } else if s.chroma_format_idc == 2 {
        cx = 2;
    }
    s.width = (s.width_mbs.wrapping_mul(16))
        .wrapping_sub(cx.wrapping_mul(s.crop[0].wrapping_add(s.crop[1])));
    s.height = (frame_height_mbs.wrapping_mul(16))
        .wrapping_sub(cy.wrapping_mul(s.crop[2].wrapping_add(s.crop[3])));
    s.valid = !br.overrun() && s.width > 0 && s.height > 0;
    s.valid.then_some(s)
}

pub fn parse_pps(rbsp: &[u8]) -> Option<Pps> {
    let mut br = BitReader::new(rbsp);
    let mut p = Pps {
        pps_id: br.ue(),
        sps_id: br.ue(),
        ..Pps::default()
    };
    br.u(1);
    p.bottom_field_pic_order_in_frame_present = br.u(1) != 0;
    p.valid = !br.overrun() && p.pps_id < 256 && p.sps_id < 32;
    p.valid.then_some(p)
}

/// Parses only up to pic_order_cnt_lsb.
pub fn parse_slice_header(rbsp: &[u8], nal_type: u8, sps: &Sps) -> Option<SliceHeader> {
    let mut br = BitReader::new(rbsp);
    let mut h = SliceHeader {
        first_mb: br.ue(),
        slice_type: br.ue(),
        pps_id: br.ue(),
        ..SliceHeader::default()
    };
    if sps.valid {
        h.frame_num = br.u(sps.log2_max_frame_num);
        if !sps.frame_mbs_only {
            h.field_pic = br.u(1) != 0;
            if h.field_pic {
                h.bottom_field = br.u(1) != 0;
            }
        }
        if nal_type == NAL_IDR {
            h.idr_pic_id = br.ue();
        }
        if sps.poc_type == 0 {
            h.poc_lsb = br.u(sps.log2_max_poc_lsb);
        }
    }
    h.valid = !br.overrun();
    h.valid.then_some(h)
}
