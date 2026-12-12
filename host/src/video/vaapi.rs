//! H.264 encoding on an Intel or AMD GPU through VA-API.
//!
//! libva is loaded when an encoder starts, not linked, so a host built with this runs on
//! machines without libva and falls back to the software encoder there. Pictures are
//! I and P only, each P referring to the one before, so nothing waits for a later picture.
use std::ffi::{c_int, c_void, CStr};
use std::fs::File;
use std::os::fd::AsRawFd;
use std::path::Path;
use std::ptr;

use anyhow::{anyhow, bail, Context, Result};
use libloading::Library;
use tracing::info;

use super::h264::{self, Params, Profile};
use super::va_sys::*;
use super::{BITRATE, IDR_PERIOD};
use crate::compositor::Frame;

macro_rules! table {
    ($($name:ident: $sym:literal => fn($($arg:ty),*) $(-> $ret:ty)?;)*) => {
        /// The libva functions the encoder calls.
        struct Va {
            $($name: unsafe extern "C" fn($($arg),*) $(-> $ret)?,)*
            _libs: (Library, Library),
        }
        impl Va {
            fn load() -> Result<Va> {
                // SAFETY: libva's initialisers do nothing but set up the library.
                let (va, drm) = unsafe { (Library::new("libva.so.2"), Library::new("libva-drm.so.2")) };
                let (va, drm) = (va.context("loading libva")?, drm.context("loading libva-drm")?);
                // SAFETY: each symbol has the signature written for it, from va.h and va_drm.h.
                unsafe {
                    Ok(Va {
                        $($name: *va.get::<unsafe extern "C" fn($($arg),*) $(-> $ret)?>($sym)
                            .or_else(|_| drm.get($sym))
                            .with_context(|| format!("libva has no {}", String::from_utf8_lossy(&$sym[..$sym.len() - 1])))?,)*
                        _libs: (va, drm),
                    })
                }
            }
        }
    };
}

table! {
    get_display_drm: b"vaGetDisplayDRM\0" => fn(c_int) -> VADisplay;
    initialize: b"vaInitialize\0" => fn(VADisplay, *mut c_int, *mut c_int) -> VAStatus;
    terminate: b"vaTerminate\0" => fn(VADisplay) -> VAStatus;
    error_str: b"vaErrorStr\0" => fn(VAStatus) -> *const std::ffi::c_char;
    vendor: b"vaQueryVendorString\0" => fn(VADisplay) -> *const std::ffi::c_char;
    max_entrypoints: b"vaMaxNumEntrypoints\0" => fn(VADisplay) -> c_int;
    query_entrypoints: b"vaQueryConfigEntrypoints\0" => fn(VADisplay, VAProfile, *mut VAEntrypoint, *mut c_int) -> VAStatus;
    get_config_attributes: b"vaGetConfigAttributes\0" => fn(VADisplay, VAProfile, VAEntrypoint, *mut VAConfigAttrib, c_int) -> VAStatus;
    create_config: b"vaCreateConfig\0" => fn(VADisplay, VAProfile, VAEntrypoint, *mut VAConfigAttrib, c_int, *mut VAConfigID) -> VAStatus;
    destroy_config: b"vaDestroyConfig\0" => fn(VADisplay, VAConfigID) -> VAStatus;
    create_surfaces: b"vaCreateSurfaces\0" => fn(VADisplay, u32, u32, u32, *mut VASurfaceID, u32, *mut VASurfaceAttrib, u32) -> VAStatus;
    destroy_surfaces: b"vaDestroySurfaces\0" => fn(VADisplay, *mut VASurfaceID, c_int) -> VAStatus;
    create_context: b"vaCreateContext\0" => fn(VADisplay, VAConfigID, c_int, c_int, c_int, *mut VASurfaceID, c_int, *mut VAContextID) -> VAStatus;
    destroy_context: b"vaDestroyContext\0" => fn(VADisplay, VAContextID) -> VAStatus;
    create_buffer: b"vaCreateBuffer\0" => fn(VADisplay, VAContextID, VABufferType, u32, u32, *mut c_void, *mut VABufferID) -> VAStatus;
    destroy_buffer: b"vaDestroyBuffer\0" => fn(VADisplay, VABufferID) -> VAStatus;
    map_buffer: b"vaMapBuffer\0" => fn(VADisplay, VABufferID, *mut *mut c_void) -> VAStatus;
    unmap_buffer: b"vaUnmapBuffer\0" => fn(VADisplay, VABufferID) -> VAStatus;
    begin_picture: b"vaBeginPicture\0" => fn(VADisplay, VAContextID, VASurfaceID) -> VAStatus;
    render_picture: b"vaRenderPicture\0" => fn(VADisplay, VAContextID, *mut VABufferID, c_int) -> VAStatus;
    end_picture: b"vaEndPicture\0" => fn(VADisplay, VAContextID) -> VAStatus;
    sync_surface: b"vaSyncSurface\0" => fn(VADisplay, VASurfaceID) -> VAStatus;
    derive_image: b"vaDeriveImage\0" => fn(VADisplay, VASurfaceID, *mut VAImage) -> VAStatus;
    create_image: b"vaCreateImage\0" => fn(VADisplay, *mut VAImageFormat, c_int, c_int, *mut VAImage) -> VAStatus;
    put_image: b"vaPutImage\0" => fn(VADisplay, VASurfaceID, VAImageID, c_int, c_int, u32, u32, c_int, c_int, u32, u32) -> VAStatus;
    destroy_image: b"vaDestroyImage\0" => fn(VADisplay, VAImageID) -> VAStatus;
}

/// One open VA display. Everything made on it is destroyed before it is terminated.
struct Display {
    va: Va,
    dpy: VADisplay,
    _fd: File,
}

impl Display {
    fn open(node: &Path) -> Result<Display> {
        let va = Va::load()?;
        let fd = File::options().read(true).write(true).open(node).with_context(|| format!("opening {}", node.display()))?;
        // SAFETY: the fd stays open as long as the display.
        let dpy = unsafe { (va.get_display_drm)(fd.as_raw_fd()) };
        if dpy.is_null() {
            bail!("no VA display on {}", node.display());
        }
        let d = Display { va, dpy, _fd: fd };
        let (mut major, mut minor) = (0, 0);
        // SAFETY: dpy is a display from vaGetDisplayDRM.
        d.check(unsafe { (d.va.initialize)(d.dpy, &mut major, &mut minor) }, "vaInitialize")?;
        Ok(d)
    }

    fn check(&self, s: VAStatus, what: &str) -> Result<()> {
        if s == VA_STATUS_SUCCESS as VAStatus {
            return Ok(());
        }
        // SAFETY: vaErrorStr returns a static string.
        let msg = unsafe { CStr::from_ptr((self.va.error_str)(s)) }.to_string_lossy();
        Err(anyhow!("{what}: {msg}"))
    }

    fn vendor(&self) -> String {
        // SAFETY: the string belongs to the display, which outlives this call.
        let p = unsafe { (self.va.vendor)(self.dpy) };
        if p.is_null() {
            return String::new();
        }
        unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned()
    }

    fn entrypoints(&self, profile: VAProfile) -> Vec<VAEntrypoint> {
        // SAFETY: the list has room for the most entrypoints the display reports.
        unsafe {
            let mut v = vec![0; (self.va.max_entrypoints)(self.dpy).max(1) as usize];
            let mut n = 0;
            if (self.va.query_entrypoints)(self.dpy, profile, v.as_mut_ptr(), &mut n) != 0 {
                return vec![];
            }
            v.truncate(n.max(0) as usize);
            v
        }
    }

    fn attrib(&self, profile: VAProfile, ep: VAEntrypoint, t: VAConfigAttribType) -> u32 {
        let mut a = VAConfigAttrib { type_: t, value: 0 };
        // SAFETY: one attribute, as passed.
        unsafe { (self.va.get_config_attributes)(self.dpy, profile, ep, &mut a, 1) };
        a.value
    }

    /// Make a buffer holding a copy of `data`.
    fn buffer<T>(&self, ctx: VAContextID, kind: VABufferType, data: &T) -> Result<VABufferID> {
        self.bytes(ctx, kind, std::mem::size_of::<T>(), data as *const T as *mut c_void)
    }

    fn bytes(&self, ctx: VAContextID, kind: VABufferType, len: usize, data: *mut c_void) -> Result<VABufferID> {
        let mut id = VA_INVALID_ID;
        // SAFETY: data points at len bytes, which libva copies.
        self.check(unsafe { (self.va.create_buffer)(self.dpy, ctx, kind, len as u32, 1, data, &mut id) }, "vaCreateBuffer")?;
        Ok(id)
    }

    /// A misc parameter buffer: its type, then the parameters.
    fn misc<T>(&self, ctx: VAContextID, kind: VAEncMiscParameterType, data: &T) -> Result<VABufferID> {
        let mut b = kind.to_ne_bytes().to_vec();
        // SAFETY: T is a plain C struct of integers.
        b.extend_from_slice(unsafe { std::slice::from_raw_parts(data as *const T as *const u8, std::mem::size_of::<T>()) });
        self.bytes(ctx, VABufferType_VAEncMiscParameterBufferType, b.len(), b.as_mut_ptr() as *mut c_void)
    }

    /// A header written here (an SPS or PPS), for the driver to put in the stream.
    fn packed(&self, ctx: VAContextID, kind: VAEncPackedHeaderType, mut nal: Vec<u8>) -> Result<[VABufferID; 2]> {
        let p = VAEncPackedHeaderParameterBuffer { type_: kind, bit_length: nal.len() as u32 * 8, has_emulation_bytes: 1, va_reserved: [0; 4] };
        let a = self.buffer(ctx, VABufferType_VAEncPackedHeaderParameterBufferType, &p)?;
        let b = self.bytes(ctx, VABufferType_VAEncPackedHeaderDataBufferType, nal.len(), nal.as_mut_ptr() as *mut c_void)?;
        Ok([a, b])
    }
}

impl Drop for Display {
    fn drop(&mut self) {
        // SAFETY: nothing made on the display is used after this.
        unsafe { (self.va.terminate)(self.dpy) };
    }
}

/// A VA-API H.264 encoder for one picture size.
pub struct Encoder {
    d: Display,
    config: VAConfigID,
    context: VAContextID,
    /// The picture to encode.
    input: VASurfaceID,
    /// Where the encoder keeps the decoded pictures it refers to: this one and the last.
    recon: [VASurfaceID; 2],
    coded: VABufferID,
    p: Params,
    packed_headers: bool,
    rc: u32,
    /// Pictures since the last IDR.
    n: u32,
    idr_id: u16,
}

// SAFETY: the encoder is used by one thread at a time; libva displays are not tied to a thread.
unsafe impl Send for Encoder {}

impl Encoder {
    pub fn new(node: &Path, width: u32, height: u32) -> Result<Encoder> {
        let d = Display::open(node)?;
        let profiles = [
            (VAProfile_VAProfileH264High, Profile::High),
            (VAProfile_VAProfileH264Main, Profile::Main),
            (VAProfile_VAProfileH264ConstrainedBaseline, Profile::ConstrainedBaseline),
        ];
        let (va_profile, profile, ep) = profiles
            .iter()
            .find_map(|&(vp, p)| {
                let eps = d.entrypoints(vp);
                [VAEntrypoint_VAEntrypointEncSlice, VAEntrypoint_VAEntrypointEncSliceLP].into_iter().find(|e| eps.contains(e)).map(|e| (vp, p, e))
            })
            .ok_or_else(|| anyhow!("{} ({}) cannot encode H.264", node.display(), d.vendor()))?;

        let rcs = d.attrib(va_profile, ep, VAConfigAttribType_VAConfigAttribRateControl);
        let rc = [VA_RC_CBR, VA_RC_VBR].into_iter().find(|r| rcs != VA_ATTRIB_NOT_SUPPORTED && rcs & r != 0).unwrap_or(0);
        let want = VA_ENC_PACKED_HEADER_SEQUENCE | VA_ENC_PACKED_HEADER_PICTURE;
        let ph = d.attrib(va_profile, ep, VAConfigAttribType_VAConfigAttribEncPackedHeaders);
        let packed_headers = ph != VA_ATTRIB_NOT_SUPPORTED && ph & want == want;
        let mut attrs = vec![VAConfigAttrib { type_: VAConfigAttribType_VAConfigAttribRTFormat, value: VA_RT_FORMAT_YUV420 }];
        if rc != 0 {
            attrs.push(VAConfigAttrib { type_: VAConfigAttribType_VAConfigAttribRateControl, value: rc });
        }
        if packed_headers {
            attrs.push(VAConfigAttrib { type_: VAConfigAttribType_VAConfigAttribEncPackedHeaders, value: want });
        }
        let mut config = VA_INVALID_ID;
        // SAFETY: attrs is a list of attrs.len() attributes.
        d.check(unsafe { (d.va.create_config)(d.dpy, va_profile, ep, attrs.as_mut_ptr(), attrs.len() as c_int, &mut config) }, "vaCreateConfig")?;
        let mut e = Encoder {
            d,
            config,
            context: VA_INVALID_ID,
            input: VA_INVALID_SURFACE,
            recon: [VA_INVALID_SURFACE; 2],
            coded: VA_INVALID_ID,
            p: Params::new(profile, width, height),
            packed_headers,
            rc,
            n: 0,
            idr_id: 0,
        };
        e.setup().map(|()| e).inspect(|e| {
            let low_power = if ep == VAEntrypoint_VAEntrypointEncSliceLP { ", low power" } else { "" };
            info!(gpu = %node.display(), driver = %e.d.vendor(), "VA-API H.264 encoder: {profile:?}{low_power}, {width}x{height}");
        })
    }

    fn setup(&mut self) -> Result<()> {
        let d = &self.d;
        let (w, h) = (self.p.width_mbs() * 16, self.p.height_mbs() * 16);
        let mut s = [VA_INVALID_SURFACE; 3];
        // SAFETY: room for three surfaces, as asked for.
        d.check(unsafe { (d.va.create_surfaces)(d.dpy, VA_RT_FORMAT_YUV420, w, h, s.as_mut_ptr(), 3, ptr::null_mut(), 0) }, "vaCreateSurfaces")?;
        (self.input, self.recon) = (s[0], [s[1], s[2]]);
        let mut ctx = VA_INVALID_ID;
        // SAFETY: the recon surfaces are the context's render targets.
        d.check(
            unsafe { (d.va.create_context)(d.dpy, self.config, w as c_int, h as c_int, VA_PROGRESSIVE as c_int, self.recon.as_mut_ptr(), 2, &mut ctx) },
            "vaCreateContext",
        )?;
        self.context = ctx;
        // Room for a key picture of the whole frame at low compression.
        let size = (w * h * 3 / 2).max(1 << 20);
        let mut coded = VA_INVALID_ID;
        // SAFETY: no data to copy; the driver writes into it.
        d.check(unsafe { (d.va.create_buffer)(d.dpy, ctx, VABufferType_VAEncCodedBufferType, size, 1, ptr::null_mut(), &mut coded) }, "vaCreateBuffer")?;
        self.coded = coded;
        Ok(())
    }

    /// Copy a frame into the input surface as NV12.
    fn upload(&mut self, f: &Frame) -> Result<()> {
        let d = &self.d;
        let (w, h) = ((self.p.width_mbs() * 16) as usize, (self.p.height_mbs() * 16) as usize);
        // SAFETY: an image is plain data that the calls below fill in.
        let mut img: VAImage = unsafe { std::mem::zeroed() };
        img.image_id = VA_INVALID_ID;
        // Write into the surface itself where the driver allows it, else into an image put onto it.
        let derived = unsafe { (d.va.derive_image)(d.dpy, self.input, &mut img) } == 0 && img.format.fourcc == VA_FOURCC_NV12;
        if !derived {
            if img.image_id != VA_INVALID_ID {
                unsafe { (d.va.destroy_image)(d.dpy, img.image_id) };
            }
            let mut fmt: VAImageFormat = unsafe { std::mem::zeroed() };
            fmt.fourcc = VA_FOURCC_NV12;
            fmt.byte_order = 1; // VA_LSB_FIRST
            fmt.bits_per_pixel = 12;
            d.check(unsafe { (d.va.create_image)(d.dpy, &mut fmt, w as c_int, h as c_int, &mut img) }, "vaCreateImage")?;
        }
        let mut p = ptr::null_mut();
        let r = d.check(unsafe { (d.va.map_buffer)(d.dpy, img.buf, &mut p) }, "vaMapBuffer").map(|()| {
            // SAFETY: the mapped buffer is img.data_size bytes and holds both planes at their offsets.
            let all = unsafe { std::slice::from_raw_parts_mut(p as *mut u8, img.data_size as usize) };
            let (yp, uvp) = (img.pitches[0] as usize, img.pitches[1] as usize);
            let (ys, uvs) = (img.offsets[0] as usize, img.offsets[1] as usize);
            let (head, uv) = all.split_at_mut(uvs);
            h264::nv12(f, w, h, &mut head[ys..], yp, uv, uvp);
            unsafe { (d.va.unmap_buffer)(d.dpy, img.buf) };
        });
        let r = r.and_then(|()| {
            if derived {
                Ok(())
            } else {
                let s = unsafe { (d.va.put_image)(d.dpy, self.input, img.image_id, 0, 0, w as u32, h as u32, 0, 0, w as u32, h as u32) };
                d.check(s, "vaPutImage")
            }
        });
        unsafe { (d.va.destroy_image)(d.dpy, img.image_id) };
        r
    }

    /// Encode one picture. Returns its NAL units, start codes included.
    pub fn encode(&mut self, f: &Frame) -> Result<Vec<u8>> {
        if self.n >= IDR_PERIOD {
            self.n = 0;
            self.idr_id = self.idr_id.wrapping_add(1);
        }
        self.upload(f)?;
        let idr = self.n == 0;
        let mut bufs = vec![];
        let r = self.params(idr, &mut bufs).and_then(|()| self.submit(&mut bufs));
        let d = &self.d;
        for b in bufs {
            unsafe { (d.va.destroy_buffer)(d.dpy, b) };
        }
        r?;
        self.n += 1;
        self.read_coded()
    }

    fn picture(&self, k: u32) -> VAPictureH264 {
        VAPictureH264 {
            picture_id: self.recon[(k % 2) as usize],
            frame_idx: k % (1 << self.p.log2_max_frame_num),
            flags: 0,
            TopFieldOrderCnt: ((2 * k) % (1 << self.p.log2_max_poc_lsb)) as i32,
            BottomFieldOrderCnt: 0,
            va_reserved: [0; 4],
        }
    }

    fn params(&self, idr: bool, bufs: &mut Vec<VABufferID>) -> Result<()> {
        let (d, ctx, p, n) = (&self.d, self.context, &self.p, self.n);
        let invalid = VAPictureH264 { picture_id: VA_INVALID_SURFACE, frame_idx: 0, flags: VA_PICTURE_H264_INVALID, ..self.picture(0) };
        let mut prev = if idr { invalid } else { self.picture(n - 1) };
        if !idr {
            prev.flags = VA_PICTURE_H264_SHORT_TERM_REFERENCE;
        }

        if idr {
            // SAFETY: the parameter structs are plain C data; zero is a valid start for each.
            let mut seq: VAEncSequenceParameterBufferH264 = unsafe { std::mem::zeroed() };
            seq.level_idc = p.level_idc;
            seq.intra_period = IDR_PERIOD;
            seq.intra_idr_period = IDR_PERIOD;
            seq.ip_period = 1;
            seq.bits_per_second = BITRATE;
            seq.max_num_ref_frames = 1;
            seq.picture_width_in_mbs = p.width_mbs() as u16;
            seq.picture_height_in_mbs = p.height_mbs() as u16;
            unsafe {
                let s = &mut seq.seq_fields.bits;
                s.set_chroma_format_idc(1);
                s.set_frame_mbs_only_flag(1);
                s.set_direct_8x8_inference_flag(1);
                s.set_log2_max_frame_num_minus4(p.log2_max_frame_num - 4);
                s.set_pic_order_cnt_type(0);
                s.set_log2_max_pic_order_cnt_lsb_minus4(p.log2_max_poc_lsb - 4);
            }
            let (cr, cb) = p.crop();
            if cr != 0 || cb != 0 {
                seq.frame_cropping_flag = 1;
                seq.frame_crop_right_offset = cr;
                seq.frame_crop_bottom_offset = cb;
            }
            bufs.push(d.buffer(ctx, VABufferType_VAEncSequenceParameterBufferType, &seq)?);

            if self.rc != 0 {
                let mut rc: VAEncMiscParameterRateControl = unsafe { std::mem::zeroed() };
                rc.bits_per_second = BITRATE;
                rc.target_percentage = if self.rc == VA_RC_CBR { 100 } else { 80 };
                rc.window_size = 1000;
                rc.min_qp = 10;
                rc.max_qp = 42;
                bufs.push(d.misc(ctx, VAEncMiscParameterType_VAEncMiscParameterTypeRateControl, &rc)?);
                let hrd = VAEncMiscParameterHRD { initial_buffer_fullness: BITRATE / 2, buffer_size: BITRATE, va_reserved: [0; 4] };
                bufs.push(d.misc(ctx, VAEncMiscParameterType_VAEncMiscParameterTypeHRD, &hrd)?);
                let mut fr: VAEncMiscParameterFrameRate = unsafe { std::mem::zeroed() };
                fr.framerate = 60;
                bufs.push(d.misc(ctx, VAEncMiscParameterType_VAEncMiscParameterTypeFrameRate, &fr)?);
            }
            if self.packed_headers {
                bufs.extend(d.packed(ctx, VAEncPackedHeaderType_VAEncPackedHeaderSequence, p.sps())?);
                bufs.extend(d.packed(ctx, VAEncPackedHeaderType_VAEncPackedHeaderPicture, p.pps())?);
            }
        }

        let mut pic: VAEncPictureParameterBufferH264 = unsafe { std::mem::zeroed() };
        pic.CurrPic = self.picture(n);
        pic.ReferenceFrames = [invalid; 16];
        pic.ReferenceFrames[0] = prev;
        pic.coded_buf = self.coded;
        pic.frame_num = (n % (1 << p.log2_max_frame_num)) as u16;
        pic.pic_init_qp = 26;
        unsafe {
            let f = &mut pic.pic_fields.bits;
            f.set_idr_pic_flag(idr as u32);
            f.set_reference_pic_flag(1);
            f.set_entropy_coding_mode_flag(p.profile.cabac() as u32);
            f.set_transform_8x8_mode_flag(p.profile.transform_8x8() as u32);
            f.set_deblocking_filter_control_present_flag(1);
        }
        bufs.push(d.buffer(ctx, VABufferType_VAEncPictureParameterBufferType, &pic)?);

        let mut slice: VAEncSliceParameterBufferH264 = unsafe { std::mem::zeroed() };
        slice.num_macroblocks = p.width_mbs() * p.height_mbs();
        slice.macroblock_info = VA_INVALID_ID;
        slice.slice_type = if idr { 2 } else { 0 };
        slice.idr_pic_id = self.idr_id;
        slice.pic_order_cnt_lsb = pic.CurrPic.TopFieldOrderCnt as u16;
        slice.RefPicList0 = [invalid; 32];
        slice.RefPicList1 = [invalid; 32];
        if !idr {
            slice.RefPicList0[0] = prev;
        }
        bufs.push(d.buffer(ctx, VABufferType_VAEncSliceParameterBufferType, &slice)?);
        Ok(())
    }

    fn submit(&self, bufs: &mut [VABufferID]) -> Result<()> {
        let d = &self.d;
        // SAFETY: every id is a live buffer made on this context.
        unsafe {
            d.check((d.va.begin_picture)(d.dpy, self.context, self.input), "vaBeginPicture")?;
            let r = d.check((d.va.render_picture)(d.dpy, self.context, bufs.as_mut_ptr(), bufs.len() as c_int), "vaRenderPicture");
            d.check((d.va.end_picture)(d.dpy, self.context), "vaEndPicture")?;
            r?;
            d.check((d.va.sync_surface)(d.dpy, self.input), "vaSyncSurface")
        }
    }

    fn read_coded(&self) -> Result<Vec<u8>> {
        let d = &self.d;
        let mut out = vec![];
        let mut p = ptr::null_mut();
        // SAFETY: a mapped coded buffer is a list of segments, each pointing at its bytes.
        unsafe {
            d.check((d.va.map_buffer)(d.dpy, self.coded, &mut p), "vaMapBuffer")?;
            let mut seg = p as *const VACodedBufferSegment;
            let mut overflow = false;
            while !seg.is_null() {
                let s = &*seg;
                overflow |= s.status & VA_CODED_BUF_STATUS_SLICE_OVERFLOW_MASK != 0;
                out.extend_from_slice(std::slice::from_raw_parts(s.buf as *const u8, s.size as usize));
                seg = s.next as *const VACodedBufferSegment;
            }
            (d.va.unmap_buffer)(d.dpy, self.coded);
            if overflow {
                bail!("the coded picture did not fit its buffer");
            }
        }
        Ok(out)
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        let d = &self.d;
        // SAFETY: each is destroyed once, before the display is terminated.
        unsafe {
            if self.coded != VA_INVALID_ID {
                (d.va.destroy_buffer)(d.dpy, self.coded);
            }
            if self.context != VA_INVALID_ID {
                (d.va.destroy_context)(d.dpy, self.context);
            }
            let mut s = [self.input, self.recon[0], self.recon[1]];
            if s[0] != VA_INVALID_SURFACE {
                (d.va.destroy_surfaces)(d.dpy, s.as_mut_ptr(), 3);
            }
            (d.va.destroy_config)(d.dpy, self.config);
        }
    }
}
