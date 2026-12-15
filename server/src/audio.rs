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

/// Small sound for a slow connection: half the sample rate, then 4 bits per sample (IMA ADPCM).
/// About 190 kbit/s instead of 1500. Every block carries what is needed to decode it by itself, so a lost one does no harm.
pub struct Compressor {
    predicted: [i32; 2],
    index: [i32; 2],
    /// A frame left over when a block has an odd number of frames.
    spare: Option<[i32; 2]>,
}

const STEPS: [i32; 89] = [
    7, 8, 9, 10, 11, 12, 13, 14, 16, 17, 19, 21, 23, 25, 28, 31, 34, 37, 41, 45, 50, 55, 60, 66, 73, 80, 88, 97, 107, 118, 130, 143, 157, 173, 190,
    209, 230, 253, 279, 307, 337, 371, 408, 449, 494, 544, 598, 658, 724, 796, 876, 963, 1060, 1166, 1282, 1411, 1552, 1707, 1878, 2066, 2272, 2499,
    2749, 3024, 3327, 3660, 4026, 4428, 4871, 5358, 5894, 6484, 7132, 7845, 8630, 9493, 10442, 11487, 12635, 13899, 15289, 16818, 18500, 20350,
    22385, 24623, 27086, 29794, 32767,
];
const INDEX_MOVES: [i32; 8] = [-1, -1, -1, -1, 2, 4, 6, 8];

impl Compressor {
    pub fn new() -> Self {
        Compressor { predicted: [0; 2], index: [0; 2], spare: None }
    }

    /// Takes 16-bit stereo sound at SAMPLE_RATE and returns the whole message to send (type 6).
    pub fn pack(&mut self, pcm: &[u8]) -> Vec<u8> {
        let mut frames: Vec<[i32; 2]> = Vec::with_capacity(pcm.len() / 4 + 1);
        frames.extend(self.spare.take());
        frames.extend(pcm.chunks_exact(4).map(|f| [i16::from_le_bytes([f[0], f[1]]) as i32, i16::from_le_bytes([f[2], f[3]]) as i32]));
        if frames.len() % 2 == 1 {
            self.spare = frames.pop();
        }
        let mut out = Vec::with_capacity(16 + frames.len() / 2);
        out.extend_from_slice(&[6, 2, 0, 0]);
        out.extend_from_slice(&SAMPLE_RATE.to_le_bytes());
        for ch in 0..2 {
            out.extend_from_slice(&(self.predicted[ch] as i16).to_le_bytes());
            out.extend_from_slice(&[self.index[ch] as u8, 0]);
        }
        for pair in frames.chunks_exact(2) {
            let mut byte = 0u8;
            for ch in 0..2 {
                let sample = (pair[0][ch] + pair[1][ch]) / 2;
                let step = STEPS[self.index[ch] as usize];
                let mut diff = sample - self.predicted[ch];
                let mut code = 0u8;
                if diff < 0 {
                    code = 8;
                    diff = -diff;
                }
                let mut delta = step >> 3;
                if diff >= step {
                    code |= 4;
                    diff -= step;
                    delta += step;
                }
                if diff >= step >> 1 {
                    code |= 2;
                    diff -= step >> 1;
                    delta += step >> 1;
                }
                if diff >= step >> 2 {
                    code |= 1;
                    delta += step >> 2;
                }
                self.predicted[ch] = (self.predicted[ch] + if code & 8 != 0 { -delta } else { delta }).clamp(-32768, 32767);
                self.index[ch] = (self.index[ch] + INDEX_MOVES[(code & 7) as usize]).clamp(0, 88);
                byte |= code << (4 * ch);
            }
            out.push(byte);
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Decodes a block the way the browser does (web/client.js, unpackSound), without the step back to full rate.
    fn unpack(msg: &[u8]) -> Vec<[i32; 2]> {
        let mut predicted = [i16::from_le_bytes([msg[8], msg[9]]) as i32, i16::from_le_bytes([msg[12], msg[13]]) as i32];
        let mut index = [msg[10] as i32, msg[14] as i32];
        msg[16..]
            .iter()
            .map(|byte| {
                for ch in 0..2 {
                    let code = (byte >> (4 * ch)) & 15;
                    let step = STEPS[index[ch] as usize];
                    let mut delta = step >> 3;
                    if code & 4 != 0 { delta += step; }
                    if code & 2 != 0 { delta += step >> 1; }
                    if code & 1 != 0 { delta += step >> 2; }
                    predicted[ch] = (predicted[ch] + if code & 8 != 0 { -delta } else { delta }).clamp(-32768, 32767);
                    index[ch] = (index[ch] + INDEX_MOVES[(code & 7) as usize]).clamp(0, 88);
                }
                predicted
            })
            .collect()
    }

    #[test]
    fn small_sound_follows_the_original() {
        let mut c = Compressor::new();
        let (mut signal, mut noise) = (0f64, 0f64);
        let mut t = 0usize;
        for block in 0..50 {
            // A 440 Hz tone on the left and 1 kHz on the right, in blocks of 480 frames like the real capture.
            let mut pcm = Vec::new();
            let mut wanted = Vec::new();
            for _ in 0..240 {
                let mut pair = [[0i32; 2]; 2];
                for frame in pair.iter_mut() {
                    let x = t as f64 / SAMPLE_RATE as f64 * std::f64::consts::TAU;
                    *frame = [((x * 440.0).sin() * 12000.0) as i32, ((x * 1000.0).sin() * 8000.0) as i32];
                    for v in frame.iter() { pcm.extend_from_slice(&(*v as i16).to_le_bytes()); }
                    t += 1;
                }
                wanted.push([(pair[0][0] + pair[1][0]) / 2, (pair[0][1] + pair[1][1]) / 2]);
            }
            let msg = c.pack(&pcm);
            assert_eq!(msg.len(), 16 + 240);
            let got = unpack(&msg);
            if block >= 2 {
                for (w, g) in wanted.iter().zip(&got) {
                    for ch in 0..2 {
                        signal += (w[ch] as f64).powi(2);
                        noise += ((w[ch] - g[ch]) as f64).powi(2);
                    }
                }
            }
        }
        let snr = 10.0 * (signal / noise).log10();
        assert!(snr > 20.0, "signal to noise only {snr:.1} dB");
    }
}
