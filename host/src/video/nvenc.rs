//! H.264 encoding on an Nvidia GPU through NVENC.
//!
//! The driver's libraries (libcuda and libnvidia-encode) are loaded when an encoder starts,
//! not linked, so the host runs where they are missing. The encoder uses NVENC API 11.1,
//! which drivers from 470 on provide. Pictures are I and P only, with no lookahead, so
//! each one comes out as soon as it goes in.
use std::ffi::{c_int, c_void, CStr};
use std::ptr;

use anyhow::{anyhow, bail, Context, Result};
use libloading::Library;
use tracing::info;

use super::h264;
use super::nvenc_sys::*;
use super::{BITRATE, IDR_PERIOD};
use crate::compositor::Frame;

type CuCtx = *mut c_void;

const fn guid(d1: u32, d2: u16, d3: u16, d4: [u8; 8]) -> GUID {
    GUID { Data1: d1, Data2: d2, Data3: d3, Data4: d4 }
}
// From nvEncodeAPI.h, where they are static constants rather than symbols.
const CODEC_H264: GUID = guid(0x6bc82762, 0x4e63, 0x4ca4, [0xaa, 0x85, 0x1e, 0x50, 0xf3, 0x21, 0xf6, 0xbf]);
const PROFILE_HIGH: GUID = guid(0xe7cbc309, 0x4f7a, 0x4b89, [0xaf, 0x2a, 0xd5, 0x37, 0xc9, 0x2b, 0xe3, 0x10]);
/// P1, the fastest preset.
const PRESET_P1: GUID = guid(0xfc0a8d3e, 0x45f8, 0x4cf8, [0x80, 0xc7, 0x29, 0x88, 0x71, 0x59, 0x0e, 0xbf]);

const fn struct_version(v: u32) -> u32 {
    NVENCAPI_VERSION | (v << 16) | (0x7 << 28)
}
const FUNCTION_LIST_VER: u32 = struct_version(2);
const OPEN_SESSION_VER: u32 = struct_version(1);
const PRESET_CONFIG_VER: u32 = struct_version(4) | (1 << 31);
const CONFIG_VER: u32 = struct_version(7) | (1 << 31);
const INITIALIZE_PARAMS_VER: u32 = struct_version(5) | (1 << 31);
const CREATE_INPUT_BUFFER_VER: u32 = struct_version(1);
const CREATE_BITSTREAM_BUFFER_VER: u32 = struct_version(1);
const LOCK_INPUT_BUFFER_VER: u32 = struct_version(1);
const LOCK_BITSTREAM_VER: u32 = struct_version(1);
const PIC_PARAMS_VER: u32 = struct_version(4) | (1 << 31);

struct Cuda {
    init: unsafe extern "C" fn(u32) -> c_int,
    device_get: unsafe extern "C" fn(*mut c_int, c_int) -> c_int,
    ctx_create: unsafe extern "C" fn(*mut CuCtx, u32, c_int) -> c_int,
    ctx_destroy: unsafe extern "C" fn(CuCtx) -> c_int,
    error_name: unsafe extern "C" fn(c_int, *mut *const std::ffi::c_char) -> c_int,
    _lib: Library,
}

impl Cuda {
    fn load() -> Result<Cuda> {
        // SAFETY: loading the driver's CUDA library runs only its own initialisers.
        let lib = unsafe { Library::new("libcuda.so.1") }.context("loading libcuda (the Nvidia driver)")?;
        // SAFETY: each symbol has the signature of the CUDA driver API function of that name.
        unsafe {
            Ok(Cuda {
                init: *lib.get(b"cuInit\0")?,
                device_get: *lib.get(b"cuDeviceGet\0")?,
                ctx_create: *lib.get(b"cuCtxCreate_v2\0")?,
                ctx_destroy: *lib.get(b"cuCtxDestroy_v2\0")?,
                error_name: *lib.get(b"cuGetErrorName\0")?,
                _lib: lib,
            })
        }
    }

    fn check(&self, r: c_int, what: &str) -> Result<()> {
        if r == 0 {
            return Ok(());
        }
        let mut name = ptr::null();
        // SAFETY: cuGetErrorName points name at a static string.
        unsafe { (self.error_name)(r, &mut name) };
        let name = if name.is_null() { format!("error {r}") } else { unsafe { CStr::from_ptr(name) }.to_string_lossy().into_owned() };
        // 803 and 804: the driver's libraries are newer than its kernel module.
        let hint = if r == 803 || r == 804 { " (the Nvidia driver was updated since boot; restarting loads the new one)" } else { "" };
        Err(anyhow!("{what}: {name}{hint}"))
    }
}

/// An NVENC H.264 encoder for one picture size.
pub struct Encoder {
    api: NV_ENCODE_API_FUNCTION_LIST,
    enc: *mut c_void,
    input: NV_ENC_INPUT_PTR,
    output: NV_ENC_OUTPUT_PTR,
    width: u32,
    height: u32,
    n: u64,
    cuda: Cuda,
    ctx: CuCtx,
    _lib: Library,
}

// SAFETY: the encoder is used by one thread at a time. NVENC calls take the session, not
// the thread's current CUDA context.
unsafe impl Send for Encoder {}

fn check(s: NVENCSTATUS, what: &str) -> Result<()> {
    if s == _NVENCSTATUS_NV_ENC_SUCCESS {
        Ok(())
    } else {
        Err(anyhow!("{what}: NVENC status {s}"))
    }
}

macro_rules! call {
    ($api:expr, $f:ident($($a:expr),*)) => {
        check(($api.$f.ok_or_else(|| anyhow!(concat!("NVENC has no ", stringify!($f))))?)($($a),*), stringify!($f))
    };
}

impl Encoder {
    pub fn new(width: u32, height: u32) -> Result<Encoder> {
        let cuda = Cuda::load()?;
        let mut ctx = ptr::null_mut();
        // SAFETY: plain CUDA driver API calls; the context is destroyed in Drop.
        unsafe {
            cuda.check((cuda.init)(0), "cuInit")?;
            let mut dev = 0;
            cuda.check((cuda.device_get)(&mut dev, 0), "cuDeviceGet")?;
            cuda.check((cuda.ctx_create)(&mut ctx, 0, dev), "cuCtxCreate")?;
        }
        // SAFETY: as above.
        let lib = match unsafe { Library::new("libnvidia-encode.so.1") } {
            Ok(l) => l,
            Err(e) => {
                unsafe { (cuda.ctx_destroy)(ctx) };
                return Err(e).context("loading libnvidia-encode");
            }
        };
        // SAFETY: zero is a valid start for the function table, which NVENC then fills in.
        let mut e = Encoder {
            api: unsafe { std::mem::zeroed() },
            enc: ptr::null_mut(),
            input: ptr::null_mut(),
            output: ptr::null_mut(),
            width,
            height,
            n: 0,
            cuda,
            ctx,
            _lib: lib,
        };
        e.open().inspect(|()| info!("NVENC H.264 encoder: High, {width}x{height}"))?;
        Ok(e)
    }

    fn open(&mut self) -> Result<()> {
        // SAFETY: the symbols have the signatures in nvEncodeAPI.h; the structs are plain C
        // data, zeroed and then given their version, as NVENC expects.
        unsafe {
            let max: libloading::Symbol<unsafe extern "C" fn(*mut u32) -> NVENCSTATUS> = self._lib.get(b"NvEncodeAPIGetMaxSupportedVersion\0")?;
            let create: libloading::Symbol<unsafe extern "C" fn(*mut NV_ENCODE_API_FUNCTION_LIST) -> NVENCSTATUS> =
                self._lib.get(b"NvEncodeAPICreateInstance\0")?;
            let mut v = 0;
            check(max(&mut v), "NvEncodeAPIGetMaxSupportedVersion")?;
            if v < (NVENCAPI_MAJOR_VERSION << 4 | NVENCAPI_MINOR_VERSION) {
                bail!("the Nvidia driver supports NVENC API {}.{}; 11.1 is needed (driver 470 or later)", v >> 4, v & 15);
            }
            self.api.version = FUNCTION_LIST_VER;
            check(create(&mut self.api), "NvEncodeAPICreateInstance")?;

            let mut open: NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS = std::mem::zeroed();
            open.version = OPEN_SESSION_VER;
            open.deviceType = _NV_ENC_DEVICE_TYPE_NV_ENC_DEVICE_TYPE_CUDA;
            open.device = self.ctx;
            open.apiVersion = NVENCAPI_VERSION;
            call!(self.api, nvEncOpenEncodeSessionEx(&mut open, &mut self.enc))?;

            let tuning = NV_ENC_TUNING_INFO_NV_ENC_TUNING_INFO_LOW_LATENCY;
            let mut preset: NV_ENC_PRESET_CONFIG = std::mem::zeroed();
            preset.version = PRESET_CONFIG_VER;
            preset.presetCfg.version = CONFIG_VER;
            call!(self.api, nvEncGetEncodePresetConfigEx(self.enc, CODEC_H264, PRESET_P1, tuning, &mut preset))?;
            let mut cfg = preset.presetCfg;
            cfg.version = CONFIG_VER;
            cfg.profileGUID = PROFILE_HIGH;
            cfg.gopLength = IDR_PERIOD;
            cfg.frameIntervalP = 1;
            let rc = &mut cfg.rcParams;
            rc.rateControlMode = _NV_ENC_PARAMS_RC_MODE_NV_ENC_PARAMS_RC_CBR;
            rc.averageBitRate = BITRATE;
            rc.maxBitRate = BITRATE;
            rc.vbvBufferSize = BITRATE;
            rc.vbvInitialDelay = BITRATE / 2;
            let h = &mut cfg.encodeCodecConfig.h264Config;
            h.idrPeriod = IDR_PERIOD;
            h.set_repeatSPSPPS(1);
            h.maxNumRefFrames = 1;
            h.entropyCodingMode = _NV_ENC_H264_ENTROPY_CODING_MODE_NV_ENC_H264_ENTROPY_CODING_MODE_CABAC;
            // The same colour and reordering as the headers the VA-API encoder writes.
            let vui = &mut h.h264VUIParameters;
            vui.videoSignalTypePresentFlag = 1;
            vui.videoFormat = 5;
            vui.videoFullRangeFlag = 0;
            vui.colourDescriptionPresentFlag = 1;
            vui.colourPrimaries = 1;
            vui.transferCharacteristics = 1;
            vui.colourMatrix = 1;
            vui.bitstreamRestrictionFlag = 1;

            let mut init: NV_ENC_INITIALIZE_PARAMS = std::mem::zeroed();
            init.version = INITIALIZE_PARAMS_VER;
            init.encodeGUID = CODEC_H264;
            init.presetGUID = PRESET_P1;
            init.tuningInfo = tuning;
            (init.encodeWidth, init.encodeHeight) = (self.width, self.height);
            (init.darWidth, init.darHeight) = (self.width, self.height);
            (init.frameRateNum, init.frameRateDen) = (60, 1);
            init.enablePTD = 1;
            init.encodeConfig = &mut cfg;
            call!(self.api, nvEncInitializeEncoder(self.enc, &mut init))?;

            let mut ib: NV_ENC_CREATE_INPUT_BUFFER = std::mem::zeroed();
            ib.version = CREATE_INPUT_BUFFER_VER;
            (ib.width, ib.height) = (self.width, self.height);
            ib.bufferFmt = _NV_ENC_BUFFER_FORMAT_NV_ENC_BUFFER_FORMAT_NV12;
            call!(self.api, nvEncCreateInputBuffer(self.enc, &mut ib))?;
            self.input = ib.inputBuffer;
            let mut ob: NV_ENC_CREATE_BITSTREAM_BUFFER = std::mem::zeroed();
            ob.version = CREATE_BITSTREAM_BUFFER_VER;
            call!(self.api, nvEncCreateBitstreamBuffer(self.enc, &mut ob))?;
            self.output = ob.bitstreamBuffer;
        }
        Ok(())
    }

    /// Encode one picture. Returns its NAL units, start codes included.
    pub fn encode(&mut self, f: &Frame) -> Result<Vec<u8>> {
        let (w, h) = (self.width as usize, self.height as usize);
        // SAFETY: the locked input buffer is pitch × (height × 3/2) bytes of NV12 until unlocked,
        // and the locked bitstream is bitstreamSizeInBytes bytes until unlocked.
        unsafe {
            let mut lock: NV_ENC_LOCK_INPUT_BUFFER = std::mem::zeroed();
            lock.version = LOCK_INPUT_BUFFER_VER;
            lock.inputBuffer = self.input;
            call!(self.api, nvEncLockInputBuffer(self.enc, &mut lock))?;
            let pitch = lock.pitch as usize;
            let all = std::slice::from_raw_parts_mut(lock.bufferDataPtr as *mut u8, pitch * h * 3 / 2);
            let (y, uv) = all.split_at_mut(pitch * h);
            h264::nv12(f, w, h, y, pitch, uv, pitch);
            call!(self.api, nvEncUnlockInputBuffer(self.enc, self.input))?;

            let mut pic: NV_ENC_PIC_PARAMS = std::mem::zeroed();
            pic.version = PIC_PARAMS_VER;
            (pic.inputWidth, pic.inputHeight, pic.inputPitch) = (self.width, self.height, pitch as u32);
            pic.inputBuffer = self.input;
            pic.outputBitstream = self.output;
            pic.bufferFmt = _NV_ENC_BUFFER_FORMAT_NV_ENC_BUFFER_FORMAT_NV12;
            pic.pictureStruct = _NV_ENC_PIC_STRUCT_NV_ENC_PIC_STRUCT_FRAME;
            pic.inputTimeStamp = self.n;
            if self.n == 0 {
                pic.encodePicFlags = _NV_ENC_PIC_FLAGS_NV_ENC_PIC_FLAG_FORCEIDR | _NV_ENC_PIC_FLAGS_NV_ENC_PIC_FLAG_OUTPUT_SPSPPS;
            }
            call!(self.api, nvEncEncodePicture(self.enc, &mut pic))?;
            self.n += 1;

            let mut bs: NV_ENC_LOCK_BITSTREAM = std::mem::zeroed();
            bs.version = LOCK_BITSTREAM_VER;
            bs.outputBitstream = self.output;
            call!(self.api, nvEncLockBitstream(self.enc, &mut bs))?;
            let out = std::slice::from_raw_parts(bs.bitstreamBufferPtr as *const u8, bs.bitstreamSizeInBytes as usize).to_vec();
            call!(self.api, nvEncUnlockBitstream(self.enc, self.output))?;
            Ok(out)
        }
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        // SAFETY: each is destroyed once, the session before the CUDA context it was opened on.
        unsafe {
            if !self.enc.is_null() {
                if let (false, Some(f)) = (self.input.is_null(), self.api.nvEncDestroyInputBuffer) {
                    f(self.enc, self.input);
                }
                if let (false, Some(f)) = (self.output.is_null(), self.api.nvEncDestroyBitstreamBuffer) {
                    f(self.enc, self.output);
                }
                if let Some(f) = self.api.nvEncDestroyEncoder {
                    f(self.enc);
                }
            }
            (self.cuda.ctx_destroy)(self.ctx);
        }
    }
}
