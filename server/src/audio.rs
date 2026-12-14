//! Captures the sound of ONE process tree (the game) with WASAPI process loopback.
//! Other programs' audio (chat apps, browsers, notifications) is never captured.

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;
use windows::core::{implement, w, IUnknown, Interface, HRESULT, PROPVARIANT};
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};

pub const SAMPLE_RATE: u32 = 48000;

#[implement(IActivateAudioInterfaceCompletionHandler)]
struct Done(Arc<(Mutex<bool>, Condvar)>);

impl IActivateAudioInterfaceCompletionHandler_Impl for Done_Impl {
    fn ActivateCompleted(&self, _op: Option<&IActivateAudioInterfaceAsyncOperation>) -> windows::core::Result<()> {
        *self.0 .0.lock().unwrap() = true;
        self.0 .1.notify_all();
        Ok(())
    }
}

/// Same memory layout as a PROPVARIANT holding a BLOB.
#[repr(C)]
struct BlobVariant {
    vt: u16,
    reserved: [u16; 3],
    size: u32,
    _pad: u32,
    data: *const c_void,
}

fn open(pid: u32) -> Result<(IAudioClient, IAudioCaptureClient), String> {
    unsafe {
        let params = AUDIOCLIENT_ACTIVATION_PARAMS {
            ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
            Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
                ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                    TargetProcessId: pid,
                    ProcessLoopbackMode: PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE,
                },
            },
        };
        let variant = BlobVariant {
            vt: 65, // VT_BLOB
            reserved: [0; 3],
            size: std::mem::size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>() as u32,
            _pad: 0,
            data: &params as *const _ as *const c_void,
        };
        let signal = Arc::new((Mutex::new(false), Condvar::new()));
        let handler: IActivateAudioInterfaceCompletionHandler = Done(signal.clone()).into();
        let op = ActivateAudioInterfaceAsync(
            w!("VAD\\Process_Loopback"),
            &IAudioClient::IID,
            Some(&variant as *const _ as *const PROPVARIANT),
            &handler,
        )
        .map_err(|e| format!("activate: {e}"))?;

        let (lock, cv) = &*signal;
        let (done, _) = cv.wait_timeout_while(lock.lock().unwrap(), Duration::from_secs(5), |d| !*d).unwrap();
        if !*done {
            return Err("activation timed out".into());
        }
        drop(done);

        let mut hr = HRESULT(0);
        let mut unknown: Option<IUnknown> = None;
        op.GetActivateResult(&mut hr, &mut unknown).map_err(|e| format!("result: {e}"))?;
        hr.ok().map_err(|e| format!("activation: {e}"))?;
        let client: IAudioClient = unknown.ok_or("no audio client")?.cast().map_err(|e| format!("client: {e}"))?;

        let format = WAVEFORMATEX {
            wFormatTag: 1, // PCM
            nChannels: 2,
            nSamplesPerSec: SAMPLE_RATE,
            nAvgBytesPerSec: SAMPLE_RATE * 4,
            nBlockAlign: 4,
            wBitsPerSample: 16,
            cbSize: 0,
        };
        client
            .Initialize(AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_LOOPBACK, 2_000_000, 0, &format, None)
            .map_err(|e| format!("initialize: {e}"))?;
        let capture: IAudioCaptureClient = client.GetService().map_err(|e| format!("capture service: {e}"))?;
        client.Start().map_err(|e| format!("start: {e}"))?;
        Ok((client, capture))
    }
}

/// Delivers 16-bit stereo PCM at 48 kHz to `sink` until `stop` is set.
pub fn run_audio(pid: u32, stop: Arc<AtomicBool>, mut sink: Box<dyn FnMut(&[u8]) + Send>, log: Box<dyn Fn(&str) + Send>) {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
    let (client, capture) = match open(pid) {
        Ok(x) => x,
        Err(e) => {
            log(&format!("game audio unavailable: {e}"));
            return;
        }
    };
    let mut silence = Vec::new();
    'outer: while !stop.load(Ordering::Relaxed) {
        std::thread::sleep(Duration::from_millis(4));
        unsafe {
            loop {
                match capture.GetNextPacketSize() {
                    Ok(0) => break,
                    Ok(_) => {}
                    Err(_) => break 'outer,
                }
                let mut data = std::ptr::null_mut();
                let (mut frames, mut flags) = (0u32, 0u32);
                if capture.GetBuffer(&mut data, &mut frames, &mut flags, None, None).is_err() {
                    break 'outer;
                }
                let bytes = frames as usize * 4;
                if frames > 0 {
                    if flags & 0x2 != 0 || data.is_null() {
                        silence.clear();
                        silence.resize(bytes, 0u8);
                        sink(&silence);
                    } else {
                        sink(std::slice::from_raw_parts(data, bytes));
                    }
                }
                let _ = capture.ReleaseBuffer(frames);
            }
        }
    }
    unsafe {
        let _ = client.Stop();
    }
}
