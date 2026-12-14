//! Direct use of the NVIDIA encoder (NVENC) from the driver's DLL.
//! Struct layouts come from `nvenc_layout.rs`, generated from NVIDIA's own header.

use crate::nvenc_layout::*;
use std::ffi::{c_char, c_void, CStr};
use windows::core::{s, w, GUID};
use windows::Win32::Foundation::{FreeLibrary, HMODULE};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};

/// A zeroed, 8-byte-aligned API struct addressed by byte offsets.
struct Blob(Vec<u64>);

impl Blob {
    fn new(size: usize, version: u32) -> Self {
        let mut b = Blob(vec![0u64; size.div_ceil(8)]);
        b.set32(0, version);
        b
    }
    fn ptr(&mut self) -> *mut c_void {
        self.0.as_mut_ptr() as *mut c_void
    }
    fn bytes(&mut self) -> *mut u8 {
        self.0.as_mut_ptr() as *mut u8
    }
    fn set32(&mut self, off: usize, v: u32) {
        unsafe { (self.bytes().add(off) as *mut u32).write_unaligned(v) }
    }
    fn get32(&mut self, off: usize) -> u32 {
        unsafe { (self.bytes().add(off) as *const u32).read_unaligned() }
    }
    fn set64(&mut self, off: usize, v: u64) {
        unsafe { (self.bytes().add(off) as *mut u64).write_unaligned(v) }
    }
    fn set_ptr(&mut self, off: usize, p: *mut c_void) {
        unsafe { (self.bytes().add(off) as *mut *mut c_void).write_unaligned(p) }
    }
    fn get_ptr(&mut self, off: usize) -> *mut c_void {
        unsafe { (self.bytes().add(off) as *const *mut c_void).read_unaligned() }
    }
    fn set_guid(&mut self, off: usize, g: &[u8; 16]) {
        unsafe { std::ptr::copy_nonoverlapping(g.as_ptr(), self.bytes().add(off), 16) }
    }
    fn bit(&mut self, field: (usize, u32)) {
        let v = self.get32(field.0) | field.1;
        self.set32(field.0, v);
    }
    fn zero_keep_version(&mut self) {
        let v = self.get32(0);
        self.0.fill(0);
        self.set32(0, v);
    }
}

type Status = i32;
type FnParams = unsafe extern "system" fn(*mut c_void, *mut c_void) -> Status;
type FnOpen = unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> Status;
type FnPreset = unsafe extern "system" fn(*mut c_void, GUID, GUID, u32, *mut c_void) -> Status;
type FnDestroy = unsafe extern "system" fn(*mut c_void) -> Status;
type FnLastError = unsafe extern "system" fn(*mut c_void) -> *const c_char;

fn guid(b: &[u8; 16]) -> GUID {
    unsafe { std::mem::transmute_copy(b) }
}

pub struct Encoder {
    lib: HMODULE,
    functions: Blob,
    enc: *mut c_void,
    cfg: Blob,
    init: Blob,
    pic: Blob,
    registered: *mut c_void,
    bitstream: *mut c_void,
    width: u32,
    height: u32,
    fps: u32,
    bitrate_kbps: u32,
    frame_no: u64,
}

impl Encoder {
    unsafe fn f<T: Copy>(&mut self, off: usize) -> T {
        (self.functions.bytes().add(off) as *const T).read_unaligned()
    }

    fn last_error(&mut self) -> String {
        unsafe {
            if self.enc.is_null() {
                return String::new();
            }
            let f: Option<FnLastError> = self.f(FN_LAST_ERROR);
            match f {
                Some(f) => {
                    let p = f(self.enc);
                    if p.is_null() { String::new() } else { CStr::from_ptr(p).to_string_lossy().into_owned() }
                }
                None => String::new(),
            }
        }
    }

    fn check(&mut self, status: Status, what: &str) -> Result<(), String> {
        if status == 0 {
            Ok(())
        } else {
            Err(format!("NVIDIA encoder: {what} failed ({status}) {}", self.last_error()))
        }
    }

    fn apply_bitrate(&mut self, kbps: u32) {
        self.bitrate_kbps = kbps;
        let bps = kbps * 1000;
        self.cfg.set32(CFG_RC_MODE, RC_CBR);
        self.cfg.set32(CFG_RC_AVG_BITRATE, bps);
        self.cfg.set32(CFG_RC_MAX_BITRATE, bps);
        // One-frame buffer: every frame is about the same size, so there are no latency spikes.
        self.cfg.set32(CFG_RC_VBV_SIZE, bps / self.fps);
        self.cfg.set32(CFG_RC_VBV_INITIAL, bps / self.fps);
    }

    /// `codec`: 0 = H.264, 1 = HEVC, 2 = AV1. `device` is the ID3D11Device, `texture` the BGRA input texture.
    pub fn new(device: *mut c_void, texture: *mut c_void, width: u32, height: u32, fps: u32, bitrate_kbps: u32, codec: u8, hdr: bool) -> Result<Self, String> {
        unsafe {
            let lib = LoadLibraryW(w!("nvEncodeAPI64.dll")).map_err(|_| "NVIDIA encoder DLL not found (driver missing?)".to_string())?;
            let mut e = Encoder {
                lib,
                functions: Blob::new(NV_ENCODE_API_FUNCTION_LIST_SIZE, FUNCTION_LIST_VER),
                enc: std::ptr::null_mut(),
                cfg: Blob::new(NV_ENC_CONFIG_SIZE, CONFIG_VER),
                init: Blob::new(NV_ENC_INITIALIZE_PARAMS_SIZE, INIT_VER),
                pic: Blob::new(NV_ENC_PIC_PARAMS_SIZE, PIC_VER),
                registered: std::ptr::null_mut(),
                bitstream: std::ptr::null_mut(),
                width,
                height,
                fps,
                bitrate_kbps,
                frame_no: 0,
            };

            let max_ver = GetProcAddress(lib, s!("NvEncodeAPIGetMaxSupportedVersion")).ok_or("NVIDIA encoder DLL is incomplete")?;
            let max_ver: unsafe extern "system" fn(*mut u32) -> Status = std::mem::transmute(max_ver);
            let mut ver = 0u32;
            max_ver(&mut ver);
            if ver < API_VERSION_FOR_DRIVER_CHECK {
                return Err("The NVIDIA driver is too old for this encoder API".into());
            }
            let create = GetProcAddress(lib, s!("NvEncodeAPICreateInstance")).ok_or("NVIDIA encoder DLL is incomplete")?;
            let create: unsafe extern "system" fn(*mut c_void) -> Status = std::mem::transmute(create);
            let st = create(e.functions.ptr());
            e.check(st, "CreateInstance")?;

            let mut sp = Blob::new(NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS_SIZE, SESSION_VER);
            sp.set32(SESSION_DEVICE_TYPE, DEVICE_TYPE_DIRECTX);
            sp.set_ptr(SESSION_DEVICE, device);
            sp.set32(SESSION_API_VERSION, API_VERSION);
            let open: FnOpen = e.f(FN_OPEN_SESSION_EX);
            let mut enc = std::ptr::null_mut();
            let st = open(sp.ptr(), &mut enc);
            if st != 0 {
                return Err(format!("NVIDIA encoder: could not open a session ({st})"));
            }
            e.enc = enc;

            let (codec_guid, profile) = match codec {
                2 => (CODEC_AV1, PROFILE_AV1_MAIN),
                1 if hdr => (CODEC_HEVC, PROFILE_HEVC_MAIN10),
                1 => (CODEC_HEVC, PROFILE_HEVC_MAIN),
                _ => (CODEC_H264, PROFILE_H264_HIGH),
            };

            let mut preset = Blob::new(NV_ENC_PRESET_CONFIG_SIZE, PRESET_CONFIG_VER);
            preset.set32(PRESET_CFG, CONFIG_VER);
            let get_preset: FnPreset = e.f(FN_GET_PRESET_CONFIG_EX);
            let st = get_preset(e.enc, guid(&codec_guid), guid(&PRESET_P3), TUNING_ULTRA_LOW_LATENCY, preset.ptr());
            e.check(st, "GetEncodePresetConfig")?;
            std::ptr::copy_nonoverlapping(preset.bytes().add(PRESET_CFG), e.cfg.bytes(), NV_ENC_CONFIG_SIZE);

            e.cfg.set32(0, CONFIG_VER);
            e.cfg.set_guid(CFG_PROFILE_GUID, &profile);
            e.cfg.set32(CFG_GOP_LENGTH, INFINITE_GOP); // keyframes only when a client asks for one
            e.cfg.set32(CFG_FRAME_INTERVAL_P, 1); // no B-frames
            e.cfg.bit(CFG_RC_ENABLE_AQ);
            e.cfg.bit(CFG_RC_ZERO_REORDER);
            e.apply_bitrate(bitrate_kbps);

            // Colour description, limited range: BT.709 normally; BT.2020 with the PQ curve (HDR10) for HDR.
            let (primaries, transfer, matrix) = if hdr { (9, 16, 9) } else { (1, 1, 1) };
            let vui = |cfg: &mut Blob, base: usize| {
                cfg.set32(base + VUI_SIGNAL_PRESENT, 1);
                cfg.set32(base + VUI_FULL_RANGE, 0);
                cfg.set32(base + VUI_COLOUR_PRESENT, 1);
                cfg.set32(base + VUI_PRIMARIES, primaries);
                cfg.set32(base + VUI_TRANSFER, transfer);
                cfg.set32(base + VUI_MATRIX, matrix);
            };
            // A three-bit field holding "bit depth minus 8": 2 means 10-bit.
            let ten_bit = |cfg: &mut Blob, lsb: (usize, u32)| cfg.bit((lsb.0, lsb.1 << 1));
            match codec {
                2 => {
                    e.cfg.set32(CFG_AV1_IDR_PERIOD, INFINITE_GOP);
                    e.cfg.bit(CFG_AV1_REPEAT_SEQ_HDR);
                    e.cfg.bit(CFG_AV1_CHROMA_420);
                    e.cfg.set32(CFG_AV1_COLOR_PRIMARIES, primaries);
                    e.cfg.set32(CFG_AV1_TRANSFER, transfer);
                    e.cfg.set32(CFG_AV1_MATRIX, matrix);
                    if hdr {
                        ten_bit(&mut e.cfg, CFG_AV1_BITDEPTH_M8_LSB);
                        ten_bit(&mut e.cfg, CFG_AV1_INPUT_BITDEPTH_M8_LSB);
                    }
                    e.cfg.set32(CFG_AV1_COLOR_RANGE, 0);
                }
                1 => {
                    e.cfg.set32(CFG_HEVC_IDR_PERIOD, INFINITE_GOP);
                    e.cfg.bit(CFG_HEVC_REPEAT_SPSPPS);
                    e.cfg.bit(CFG_HEVC_CHROMA_420);
                    vui(&mut e.cfg, CFG_HEVC_VUI);
                    if hdr {
                        ten_bit(&mut e.cfg, CFG_HEVC_BITDEPTH_M8_LSB);
                    }
                }
                _ => {
                    e.cfg.set32(CFG_H264_IDR_PERIOD, INFINITE_GOP);
                    e.cfg.bit(CFG_H264_REPEAT_SPSPPS);
                    e.cfg.set32(CFG_H264_CHROMA, 1);
                    vui(&mut e.cfg, CFG_H264_VUI);
                    // Tells the decoder there is no frame reordering, so it shows each frame at once.
                    e.cfg.set32(CFG_H264_VUI + VUI_BITSTREAM_RESTRICTION, 1);
                }
            }

            e.init.set_guid(INIT_ENCODE_GUID, &codec_guid);
            e.init.set_guid(INIT_PRESET_GUID, &PRESET_P3);
            e.init.set32(INIT_TUNING, TUNING_ULTRA_LOW_LATENCY);
            e.init.set32(INIT_WIDTH, width);
            e.init.set32(INIT_HEIGHT, height);
            e.init.set32(INIT_DAR_WIDTH, width);
            e.init.set32(INIT_DAR_HEIGHT, height);
            e.init.set32(INIT_FPS_NUM, fps);
            e.init.set32(INIT_FPS_DEN, 1);
            e.init.set32(INIT_ASYNC, 0);
            e.init.set32(INIT_PTD, 1);
            let cfg_ptr = e.cfg.ptr();
            e.init.set_ptr(INIT_ENCODE_CONFIG, cfg_ptr);
            let initialize: FnParams = e.f(FN_INITIALIZE);
            let st = initialize(e.enc, e.init.ptr());
            e.check(st, "InitializeEncoder")?;

            let mut bb = Blob::new(NV_ENC_CREATE_BITSTREAM_BUFFER_SIZE, BITSTREAM_VER);
            let create_bs: FnParams = e.f(FN_CREATE_BITSTREAM);
            let st = create_bs(e.enc, bb.ptr());
            e.check(st, "CreateBitstreamBuffer")?;
            e.bitstream = bb.get_ptr(BITSTREAM_BUFFER);

            let mut rr = Blob::new(NV_ENC_REGISTER_RESOURCE_SIZE, REGISTER_VER);
            rr.set32(REG_TYPE, RESOURCE_TYPE_DIRECTX);
            rr.set_ptr(REG_RESOURCE, texture);
            rr.set32(REG_WIDTH, width);
            rr.set32(REG_HEIGHT, height);
            rr.set32(REG_FORMAT, if hdr { BUFFER_FORMAT_ABGR10 } else { BUFFER_FORMAT_ARGB });
            rr.set32(REG_USAGE, USAGE_INPUT_IMAGE);
            let register: FnParams = e.f(FN_REGISTER);
            let st = register(e.enc, rr.ptr());
            e.check(st, "RegisterResource")?;
            e.registered = rr.get_ptr(REG_REGISTERED);
            Ok(e)
        }
    }

    pub fn set_bitrate(&mut self, kbps: u32) {
        if kbps == self.bitrate_kbps {
            return;
        }
        self.apply_bitrate(kbps);
        unsafe {
            let mut rc = Blob::new(NV_ENC_RECONFIGURE_PARAMS_SIZE, RECONFIGURE_VER);
            std::ptr::copy_nonoverlapping(self.init.bytes(), rc.bytes().add(RECONFIGURE_INIT), NV_ENC_INITIALIZE_PARAMS_SIZE);
            let reconfigure: FnParams = self.f(FN_RECONFIGURE);
            reconfigure(self.enc, rc.ptr());
        }
    }

    /// Encodes the current contents of the input texture and hands the compressed frame to `out(data, is_keyframe)`.
    pub fn encode(&mut self, force_key: bool, out: &mut dyn FnMut(&[u8], bool)) -> Result<(), String> {
        unsafe {
            let mut mp = Blob::new(NV_ENC_MAP_INPUT_RESOURCE_SIZE, MAP_VER);
            mp.set_ptr(MAP_REGISTERED, self.registered);
            let map: FnParams = self.f(FN_MAP);
            let st = map(self.enc, mp.ptr());
            self.check(st, "MapInputResource")?;
            let mapped = mp.get_ptr(MAP_MAPPED);

            self.pic.zero_keep_version();
            self.pic.set32(PIC_WIDTH, self.width);
            self.pic.set32(PIC_HEIGHT, self.height);
            self.pic.set32(PIC_PITCH, self.width);
            self.pic.set_ptr(PIC_INPUT, mapped);
            self.pic.set32(PIC_FORMAT, mp.get32(MAP_FORMAT));
            self.pic.set_ptr(PIC_OUTPUT, self.bitstream);
            self.pic.set32(PIC_STRUCT, PIC_STRUCT_FRAME);
            self.pic.set64(PIC_TIMESTAMP, self.frame_no);
            self.pic.set32(PIC_FLAGS, if force_key { PIC_FLAG_FORCE_IDR } else { 0 });
            self.frame_no += 1;

            let encode: FnParams = self.f(FN_ENCODE);
            let st = encode(self.enc, self.pic.ptr());
            let mut result = self.check(st, "EncodePicture");
            if result.is_ok() {
                let mut lb = Blob::new(NV_ENC_LOCK_BITSTREAM_SIZE, LOCK_VER);
                lb.set_ptr(LOCK_OUTPUT, self.bitstream);
                let lock: FnParams = self.f(FN_LOCK);
                let st = lock(self.enc, lb.ptr());
                result = self.check(st, "LockBitstream");
                if result.is_ok() {
                    let data = std::slice::from_raw_parts(lb.get_ptr(LOCK_PTR) as *const u8, lb.get32(LOCK_SIZE) as usize);
                    out(data, lb.get32(LOCK_PIC_TYPE) == PIC_TYPE_IDR);
                    let unlock: FnParams = self.f(FN_UNLOCK);
                    unlock(self.enc, self.bitstream);
                }
            }
            let unmap: FnParams = self.f(FN_UNMAP);
            unmap(self.enc, mapped);
            result
        }
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        unsafe {
            if !self.enc.is_null() {
                if !self.registered.is_null() {
                    let f: FnParams = self.f(FN_UNREGISTER);
                    f(self.enc, self.registered);
                }
                if !self.bitstream.is_null() {
                    let f: FnParams = self.f(FN_DESTROY_BITSTREAM);
                    f(self.enc, self.bitstream);
                }
                let f: FnDestroy = self.f(FN_DESTROY);
                f(self.enc);
            }
            let _ = FreeLibrary(self.lib);
        }
    }
}
