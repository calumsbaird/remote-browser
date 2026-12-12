//! What the hardware encoders share: colour conversion into 4:2:0 YUV, and the H.264
//! headers (SPS and PPS) written here rather than by the driver.
//!
//! Writing the headers here means every encoder's stream says the same things: BT.709
//! limited-range colour (what [`yuv420`] makes), and that pictures are never reordered,
//! so the viewer's decoder shows each one as soon as it arrives.
use crate::compositor::Frame;

/// Convert a BGRA frame into 4:2:0 YUV with BT.709 limited-range colours, `ow`×`oh` pixels
/// (both even). Pixels past the frame's edge repeat its last row and column, which costs the
/// encoder fewer bits than black does where the picture is padded to whole macroblocks.
///
/// `put_y(x, y, Y)` gets every luma sample; `put_uv(cx, cy, U, V)` every chroma pair.
pub fn yuv420(f: &Frame, ow: usize, oh: usize, mut put_y: impl FnMut(usize, usize, u8), mut put_uv: impl FnMut(usize, usize, u8, u8)) {
    let stride = f.width as usize * 4;
    let (mx, my) = (f.width as usize - 1, f.height as usize - 1);
    let px = |x: usize, y: usize| {
        let i = y.min(my) * stride + x.min(mx) * 4;
        (f.bgra[i + 2] as i32, f.bgra[i + 1] as i32, f.bgra[i] as i32)
    };
    // Fixed-point BT.709: Y = 16 + (47R + 157G + 16B) / 256, and so on.
    for y in (0..oh).step_by(2) {
        for x in (0..ow).step_by(2) {
            let (mut rs, mut gs, mut bs) = (0, 0, 0);
            for (dx, dy) in [(0, 0), (1, 0), (0, 1), (1, 1)] {
                let (r, g, b) = px(x + dx, y + dy);
                put_y(x + dx, y + dy, (((47 * r + 157 * g + 16 * b + 128) >> 8) + 16) as u8);
                (rs, gs, bs) = (rs + r, gs + g, bs + b);
            }
            let (r, g, b) = (rs / 4, gs / 4, bs / 4);
            let u = (((-26 * r - 87 * g + 112 * b + 128) >> 8) + 128) as u8;
            let v = (((112 * r - 102 * g - 10 * b + 128) >> 8) + 128) as u8;
            put_uv(x / 2, y / 2, u, v);
        }
    }
}

/// Write `ow`×`oh` pixels of `f` as NV12: a luma plane, then one plane of interleaved U and V.
pub fn nv12(f: &Frame, ow: usize, oh: usize, y: &mut [u8], y_pitch: usize, uv: &mut [u8], uv_pitch: usize) {
    yuv420(
        f,
        ow,
        oh,
        |x, row, v| y[row * y_pitch + x] = v,
        |cx, cy, u, v| {
            let i = cy * uv_pitch + cx * 2;
            uv[i] = u;
            uv[i + 1] = v;
        },
    );
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Profile {
    ConstrainedBaseline,
    Main,
    High,
}

impl Profile {
    pub fn idc(self) -> u8 {
        match self {
            Profile::ConstrainedBaseline => 66,
            Profile::Main => 77,
            Profile::High => 100,
        }
    }
    /// The constraint_set flags byte.
    fn constraints(self) -> u8 {
        match self {
            Profile::ConstrainedBaseline => 0xc0,
            Profile::Main => 0x40,
            Profile::High => 0,
        }
    }
    /// CABAC, where the profile has it.
    pub fn cabac(self) -> bool {
        self != Profile::ConstrainedBaseline
    }
    pub fn transform_8x8(self) -> bool {
        self == Profile::High
    }
}

/// The stream's fixed parameters, which both the headers and the driver's slice headers use.
#[derive(Clone, Copy, Debug)]
pub struct Params {
    pub profile: Profile,
    pub level_idc: u8,
    pub width: u32,
    pub height: u32,
    pub log2_max_frame_num: u32,
    pub log2_max_poc_lsb: u32,
}

impl Params {
    pub fn new(profile: Profile, width: u32, height: u32) -> Params {
        let mbs = width.div_ceil(16) * height.div_ceil(16);
        // 4.2 covers 1080p at 60; 5.1 covers 4K at 30. Decoders take a level above what is needed.
        let level_idc = if mbs <= 8704 { 42 } else { 51 };
        Params { profile, level_idc, width, height, log2_max_frame_num: 16, log2_max_poc_lsb: 16 }
    }
    pub fn width_mbs(&self) -> u32 {
        self.width.div_ceil(16)
    }
    pub fn height_mbs(&self) -> u32 {
        self.height.div_ceil(16)
    }
    /// Cropping, in 4:2:0 units of two pixels, from the padded size down to the picture.
    pub fn crop(&self) -> (u32, u32) {
        ((self.width_mbs() * 16 - self.width) / 2, (self.height_mbs() * 16 - self.height) / 2)
    }

    /// The sequence parameter set, start code and all.
    pub fn sps(&self) -> Vec<u8> {
        let mut b = Bits::default();
        b.u(8, self.profile.idc() as u32);
        b.u(8, self.profile.constraints() as u32);
        b.u(8, self.level_idc as u32);
        b.ue(0); // seq_parameter_set_id
        if self.profile == Profile::High {
            b.ue(1); // chroma_format_idc: 4:2:0
            b.ue(0); // bit_depth_luma_minus8
            b.ue(0); // bit_depth_chroma_minus8
            b.u(1, 0); // qpprime_y_zero_transform_bypass_flag
            b.u(1, 0); // seq_scaling_matrix_present_flag
        }
        b.ue(self.log2_max_frame_num - 4);
        b.ue(0); // pic_order_cnt_type
        b.ue(self.log2_max_poc_lsb - 4);
        b.ue(1); // max_num_ref_frames
        b.u(1, 0); // gaps_in_frame_num_value_allowed_flag
        b.ue(self.width_mbs() - 1);
        b.ue(self.height_mbs() - 1);
        b.u(1, 1); // frame_mbs_only_flag
        b.u(1, 1); // direct_8x8_inference_flag
        let (cr, cb) = self.crop();
        if cr != 0 || cb != 0 {
            b.u(1, 1);
            b.ue(0);
            b.ue(cr);
            b.ue(0);
            b.ue(cb);
        } else {
            b.u(1, 0);
        }
        b.u(1, 1); // vui_parameters_present_flag
        b.u(1, 0); // aspect_ratio_info_present_flag
        b.u(1, 0); // overscan_info_present_flag
        b.u(1, 1); // video_signal_type_present_flag
        b.u(3, 5); // video_format: unspecified
        b.u(1, 0); // video_full_range_flag: limited range
        b.u(1, 1); // colour_description_present_flag
        b.u(8, 1); // colour_primaries: BT.709
        b.u(8, 1); // transfer_characteristics: BT.709
        b.u(8, 1); // matrix_coefficients: BT.709
        b.u(1, 0); // chroma_loc_info_present_flag
        b.u(1, 0); // timing_info_present_flag
        b.u(1, 0); // nal_hrd_parameters_present_flag
        b.u(1, 0); // vcl_hrd_parameters_present_flag
        b.u(1, 0); // pic_struct_present_flag
        b.u(1, 1); // bitstream_restriction_flag
        b.u(1, 1); // motion_vectors_over_pic_boundaries_flag
        b.ue(0); // max_bytes_per_pic_denom
        b.ue(0); // max_bits_per_mb_denom
        b.ue(15); // log2_max_mv_length_horizontal
        b.ue(15); // log2_max_mv_length_vertical
        b.ue(0); // max_num_reorder_frames: show each picture at once
        b.ue(1); // max_dec_frame_buffering
        b.nal(0x67)
    }

    /// The picture parameter set, start code and all.
    pub fn pps(&self) -> Vec<u8> {
        let mut b = Bits::default();
        b.ue(0); // pic_parameter_set_id
        b.ue(0); // seq_parameter_set_id
        b.u(1, self.profile.cabac() as u32); // entropy_coding_mode_flag
        b.u(1, 0); // bottom_field_pic_order_in_frame_present_flag
        b.ue(0); // num_slice_groups_minus1
        b.ue(0); // num_ref_idx_l0_default_active_minus1
        b.ue(0); // num_ref_idx_l1_default_active_minus1
        b.u(1, 0); // weighted_pred_flag
        b.u(2, 0); // weighted_bipred_idc
        b.se(0); // pic_init_qp_minus26
        b.se(0); // pic_init_qs_minus26
        b.se(0); // chroma_qp_index_offset
        b.u(1, 1); // deblocking_filter_control_present_flag
        b.u(1, 0); // constrained_intra_pred_flag
        b.u(1, 0); // redundant_pic_cnt_present_flag
        if self.profile == Profile::High {
            b.u(1, self.profile.transform_8x8() as u32);
            b.u(1, 0); // pic_scaling_matrix_present_flag
            b.se(0); // second_chroma_qp_index_offset
        }
        b.nal(0x68)
    }
}

/// An H.264 bit writer.
#[derive(Default)]
pub struct Bits {
    bytes: Vec<u8>,
    acc: u64,
    n: u32,
}

impl Bits {
    pub fn u(&mut self, bits: u32, v: u32) {
        debug_assert!(bits <= 32);
        self.acc = (self.acc << bits) | (v as u64 & ((1u64 << bits) - 1));
        self.n += bits;
        while self.n >= 8 {
            self.n -= 8;
            self.bytes.push((self.acc >> self.n) as u8);
        }
    }

    /// Unsigned Exp-Golomb.
    pub fn ue(&mut self, v: u32) {
        let x = v as u64 + 1;
        let len = 64 - x.leading_zeros();
        self.u(len - 1, 0);
        self.u(len, x as u32);
    }

    /// Signed Exp-Golomb.
    pub fn se(&mut self, v: i32) {
        self.ue(if v > 0 { (2 * v - 1) as u32 } else { (-2 * v) as u32 });
    }

    /// End the payload (rbsp_trailing_bits) and wrap it as a NAL unit with a four-byte start
    /// code, adding emulation prevention bytes.
    pub fn nal(mut self, header: u8) -> Vec<u8> {
        self.u(1, 1);
        if self.n > 0 {
            let pad = 8 - self.n;
            self.u(pad, 0);
        }
        let mut out = vec![0, 0, 0, 1, header];
        let mut zeros = 0;
        for b in self.bytes {
            if zeros >= 2 && b <= 3 {
                out.push(3);
                zeros = 0;
            }
            out.push(b);
            zeros = if b == 0 { zeros + 1 } else { 0 };
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::video::AuSplitter;
    use std::sync::Arc;

    #[test]
    fn exp_golomb() {
        let mut b = Bits::default();
        // 1, 010, 011, 00100, then se(-1) = ue(2) = 011, se(1) = ue(1) = 010
        for v in [0, 1, 2, 3] {
            b.ue(v);
        }
        b.se(-1);
        b.se(1);
        assert_eq!(b.n, 2);
        assert_eq!(b.bytes, [0b1010_0110, 0b0100_0110]);
        assert_eq!(b.acc & 0b11, 0b10);
    }

    #[test]
    fn emulation_prevention() {
        let mut b = Bits::default();
        for byte in [0, 0, 1, 0, 0, 0, 0, 5] {
            b.u(8, byte);
        }
        assert_eq!(b.nal(0x67), [0, 0, 0, 1, 0x67, 0, 0, 3, 1, 0, 0, 3, 0, 0, 5, 0x80]);
    }

    #[test]
    fn headers_name_the_profile_and_level() {
        let p = Params::new(Profile::High, 1920, 1080);
        assert_eq!((p.width_mbs(), p.height_mbs(), p.crop()), (120, 68, (0, 4)));
        let mut s = AuSplitter::default();
        // The splitter reads the WebCodecs codec string from the SPS the viewer gets.
        let mut stream = p.sps();
        stream.extend(p.pps());
        stream.extend([0, 0, 0, 1, 0x65, 0x88, 0x80]);
        let aus = s.push(&stream).into_iter().chain(s.flush()).collect::<Vec<_>>();
        assert_eq!(aus.len(), 1);
        assert_eq!(aus[0].codec.as_deref(), Some("avc1.64002a"));
        assert_eq!(Params::new(Profile::ConstrainedBaseline, 3840, 2160).sps()[5..8], [66, 0xc0, 51]);
    }

    #[test]
    fn nv12_pads_with_the_edge() {
        // 2×2 of white over black, padded to 4×4.
        let mut bgra = vec![];
        for c in [255u8, 255, 0, 0] {
            bgra.extend([c, c, c, 255]);
        }
        let f = Frame { seq: 1, width: 2, height: 2, bgra: Arc::new(bgra) };
        let (mut y, mut uv) = (vec![0; 16], vec![0; 8]);
        nv12(&f, 4, 4, &mut y, 4, &mut uv, 4);
        assert_eq!(y, [235, 235, 235, 235, 16, 16, 16, 16, 16, 16, 16, 16, 16, 16, 16, 16]);
        assert!(uv.iter().all(|&c| c == 128));
    }
}
