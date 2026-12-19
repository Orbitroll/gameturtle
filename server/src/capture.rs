//! Captures ONE window (the game) with Windows.Graphics.Capture and feeds it to the NVIDIA encoder
//! without the picture ever leaving the graphics card. Nothing else on the desktop is captured.

use crate::nvenc::Encoder;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};
use windows::core::{IInspectable, Interface};
use windows::Foundation::TypedEventHandler;
use windows::Graphics::Capture::{Direct3D11CaptureFramePool, GraphicsCaptureItem};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Win32::Foundation::{HMODULE, HWND};
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIAdapter1, IDXGIDevice, IDXGIFactory1};
use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};
use windows::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_HIGHEST};
use windows::Win32::System::WinRT::Direct3D11::{CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::UI::WindowsAndMessaging::IsWindow;

/// Live controls shared with the session.
pub struct Ctl {
    pub stop: AtomicBool,
    pub idr: AtomicBool,
    pub bitrate_kbps: AtomicU32,
    /// The picture is made smaller when the game window is taller than this many lines (a slow connection).
    pub max_height: AtomicU32,
}

/// The size the picture is sent at: the window's own size, or smaller with the same shape when it is over the limit.
fn output_size(width: u32, height: u32, limit: u32) -> (u32, u32) {
    if limit < 240 || height <= limit {
        return (width, height);
    }
    let h = limit & !1;
    let w = (((width as u64 * h as u64 + height as u64 / 2) / height as u64) as u32 + 1) & !1;
    (w.max(64), h)
}

pub trait VideoSink: Send {
    /// The picture is `width` x `height`; the game window itself is `window` (bigger when the picture was made smaller).
    fn format(&mut self, width: u32, height: u32, hdr: bool, window: (u32, u32));
    fn frame(&mut self, data: &[u8], key: bool, capture_ms: f64, encode_us: u32);
    /// Asked before each picture is encoded: false leaves this one out (the connection is behind, or fewer are wanted).
    fn ready(&mut self) -> bool {
        true
    }
    fn log(&mut self, msg: &str);
}

enum Outcome {
    Resized,
    Stopped,
}

fn err<E: std::fmt::Display>(what: &'static str) -> impl Fn(E) -> String {
    move |e| format!("{what}: {e}")
}

/// A Direct3D device on the NVIDIA card, so captured frames are already where the encoder needs them.
fn nvidia_device() -> Result<(ID3D11Device, ID3D11DeviceContext), String> {
    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1().map_err(err("DXGI"))?;
        let mut chosen: Option<IDXGIAdapter1> = None;
        let mut i = 0;
        while let Ok(adapter) = factory.EnumAdapters1(i) {
            if let Ok(desc) = adapter.GetDesc1() {
                if desc.VendorId == 0x10DE {
                    chosen = Some(adapter);
                    break;
                }
            }
            i += 1;
        }
        let adapter = chosen.ok_or("No NVIDIA graphics card found")?;
        let mut device = None;
        let mut context = None;
        D3D11CreateDevice(
            &adapter,
            D3D_DRIVER_TYPE_UNKNOWN,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            Some(&[D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0]),
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )
        .map_err(err("Direct3D device"))?;
        let (device, context) = (device.unwrap(), context.unwrap());
        if let Ok(mt) = context.cast::<ID3D11Multithread>() {
            let _ = mt.SetMultithreadProtected(true);
        }
        if let Ok(dxgi) = device.cast::<IDXGIDevice>() {
            let _ = dxgi.SetGPUThreadPriority(7); // keep capture responsive when the game loads the GPU
        }
        Ok((device, context))
    }
}

fn run_once(hwnd: isize, codec: u8, fps: u32, want_hdr: bool, ctl: &Ctl, sink: &mut dyn VideoSink) -> Result<Outcome, String> {
    unsafe {
        let (device, context) = nvidia_device()?;
        let dxgi: IDXGIDevice = device.cast().map_err(err("DXGI device"))?;
        let winrt_device: IDirect3DDevice =
            CreateDirect3D11DeviceFromDXGIDevice(&dxgi).and_then(|d| d.cast()).map_err(err("WinRT device"))?;

        let interop = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>().map_err(err("capture factory"))?;
        let item: GraphicsCaptureItem = interop.CreateForWindow(HWND(hwnd as *mut c_void)).map_err(err("cannot capture the game window"))?;
        let size = item.Size().map_err(err("window size"))?;
        let (width, height) = ((size.Width as u32) & !1, (size.Height as u32) & !1);
        if width < 64 || height < 64 {
            return Err("the game window is too small to stream (is it minimised?)".into());
        }
        let limit = ctl.max_height.load(Ordering::Relaxed);
        let (out_w, out_h) = output_size(width, height, limit);
        let resized = (out_w, out_h) != (width, height);

        // On an HDR display, capture the full brightness range and convert it ourselves; otherwise plain 8-bit.
        let hdr_white = crate::hdr::sdr_white_nits();
        // True HDR goes out only when asked for, the display is in HDR mode and the format can carry it (not H.264).
        let hdr_out = want_hdr && hdr_white.is_some() && codec != 0;
        let pixel_format = if hdr_white.is_some() { DirectXPixelFormat::R16G16B16A16Float } else { DirectXPixelFormat::B8G8R8A8UIntNormalized };
        let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(&winrt_device, pixel_format, 2, size)
            .map_err(err("frame pool"))?;
        let (tx, rx) = mpsc::channel::<()>();
        pool.FrameArrived(&TypedEventHandler::<Direct3D11CaptureFramePool, IInspectable>::new(move |_, _| {
            let _ = tx.send(());
            Ok(())
        }))
        .map_err(err("frame event"))?;
        let session = pool.CreateCaptureSession(&item).map_err(err("capture session"))?;
        let _ = session.SetIsCursorCaptureEnabled(false); // the browser draws the cursor itself
        let _ = session.SetIsBorderRequired(false); // no yellow capture border (Windows 11)
        session.StartCapture().map_err(err("start capture"))?;

        let desc = D3D11_TEXTURE2D_DESC {
            Width: out_w,
            Height: out_h,
            MipLevels: 1,
            ArraySize: 1,
            Format: if hdr_out { windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R10G10B10A2_UNORM } else { DXGI_FORMAT_B8G8R8A8_UNORM },
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut enc_tex: Option<ID3D11Texture2D> = None;
        device.CreateTexture2D(&desc, None, Some(&mut enc_tex)).map_err(err("encoder texture"))?;
        let enc_tex = enc_tex.unwrap();

        if let Some(nits) = hdr_white {
            if hdr_out {
                sink.log("the display is in HDR mode: sending true HDR (10-bit, HDR10)");
            } else {
                sink.log(&format!("the display is in HDR mode (SDR brightness {nits:.0} nits): converting the picture to normal brightness"));
            }
        }
        let converter = if hdr_white.is_some() || resized {
            Some(crate::hdr::Converter::new(&device, &enc_tex, out_w, out_h, hdr_white, hdr_out, resized)?)
        } else {
            None
        };

        let mut encoder = Encoder::new(device.as_raw(), enc_tex.as_raw(), out_w, out_h, fps, ctl.bitrate_kbps.load(Ordering::Relaxed), codec, hdr_out)?;
        sink.log(&format!(
            "streaming the game window: {out_w}x{out_h} @ {fps} fps, {}{}",
            match codec { 2 => "AV1", 1 => "HEVC", _ => "H.264" },
            if resized { format!(" (made smaller from {width}x{height} for the connection)") } else { String::new() }
        ));
        sink.format(out_w, out_h, hdr_out, (width, height));
        ctl.idr.store(true, Ordering::Relaxed);

        let interval = Duration::from_micros(1_000_000 / fps as u64);
        let mut next_allowed = Instant::now();
        let mut have_image = false;
        // A picture that is not changing (a menu, a launcher window) is still sent again several times a second:
        // some decoders only show a frame once the next one arrives, and the browser can tell the stream is alive.
        let repeat_after = Duration::from_millis(100);
        let mut last_sent = Instant::now();
        let src_box = D3D11_BOX { left: 0, top: 0, front: 0, right: width, bottom: height, back: 1 };

        let result = loop {
            if ctl.stop.load(Ordering::Relaxed) {
                break Ok(Outcome::Stopped);
            }
            if output_size(width, height, ctl.max_height.load(Ordering::Relaxed)) != (out_w, out_h) {
                break Ok(Outcome::Resized); // the connection changed: restart at the new picture size
            }
            let signalled = rx.recv_timeout(Duration::from_millis(50)).is_ok();
            let now = Instant::now();
            if now < next_allowed {
                std::thread::sleep(next_allowed - now);
            }
            while rx.try_recv().is_ok() {}

            // Take the newest frame the window has produced; older ones are skipped.
            let mut newest = None;
            while let Ok(f) = pool.TryGetNextFrame() {
                if let Some(old) = newest.replace(f) {
                    let _ = windows::Graphics::Capture::Direct3D11CaptureFrame::Close(&old);
                }
            }
            let started = Instant::now();
            let capture_ms = crate::now_ms();
            if let Some(frame) = newest {
                let content = frame.ContentSize().map_err(err("frame size"))?;
                if content.Width != size.Width || content.Height != size.Height {
                    let _ = frame.Close();
                    break Ok(Outcome::Resized);
                }
                let texture: ID3D11Texture2D = frame
                    .Surface()
                    .and_then(|s| s.cast::<IDirect3DDxgiInterfaceAccess>())
                    .and_then(|a| a.GetInterface())
                    .map_err(err("frame texture"))?;
                match &converter {
                    Some(c) => c.convert(&device, &context, &texture)?,
                    None => context.CopySubresourceRegion(&enc_tex, 0, 0, 0, 0, &texture, 0, Some(&src_box)),
                }
                let _ = frame.Close();
                have_image = true;
            } else if !(have_image && (ctl.idr.load(Ordering::Relaxed) || last_sent.elapsed() >= repeat_after)) {
                if !signalled && !IsWindow(HWND(hwnd as *mut c_void)).as_bool() {
                    break Ok(Outcome::Stopped); // the game closed
                }
                continue; // picture unchanged, sent recently, and nobody needs a keyframe
            }

            if !sink.ready() {
                continue; // not encoded at all, so the next picture still builds on the last one that was sent
            }
            last_sent = Instant::now();
            encoder.set_bitrate(ctl.bitrate_kbps.load(Ordering::Relaxed));
            let force_key = ctl.idr.swap(false, Ordering::Relaxed);
            let mut failed = None;
            if let Err(e) = encoder.encode(force_key, &mut |data, key| {
                sink.frame(data, key, capture_ms, started.elapsed().as_micros() as u32);
            }) {
                failed = Some(e);
            }
            if let Some(e) = failed {
                break Err(e);
            }
            next_allowed = started + interval - Duration::from_micros(500);
        };
        let _ = session.Close();
        let _ = pool.Close();
        result
    }
}

/// Runs until `ctl.stop` is set or the window disappears. Restarts itself when the window changes size.
pub fn run_video(hwnd: isize, codec: u8, fps: u32, want_hdr: bool, ctl: Arc<Ctl>, mut sink: Box<dyn VideoSink>) {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
    }
    let mut failures = 0;
    while !ctl.stop.load(Ordering::Relaxed) {
        match run_once(hwnd, codec, fps, want_hdr, &ctl, sink.as_mut()) {
            Ok(Outcome::Stopped) => break,
            Ok(Outcome::Resized) => failures = 0,
            Err(e) => {
                sink.log(&format!("video: {e}"));
                failures += 1;
                if !unsafe { IsWindow(HWND(hwnd as *mut c_void)).as_bool() } || failures > 20 {
                    break;
                }
                std::thread::sleep(Duration::from_millis(700));
            }
        }
    }
}
