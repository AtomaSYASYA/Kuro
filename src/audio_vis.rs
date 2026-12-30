use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

pub const VIS_BANDS: usize = 28;
const FFT_SIZE: usize = 1024;

struct SharedState {
    active: AtomicBool,
    stop: AtomicBool,
    live: AtomicBool,
    bands: Mutex<[f32; VIS_BANDS]>,
}

/// Real-time Windows WASAPI Loopback FFT audio visualizer (28 logarithmic bands).
/// Gracefully falls back to zeros if WASAPI is unavailable. Zero extra crates.
pub struct AudioVisualizer {
    state: Arc<SharedState>,
}

impl AudioVisualizer {
    pub fn start() -> Self {
        let state = Arc::new(SharedState {
            active: AtomicBool::new(false),
            stop: AtomicBool::new(false),
            live: AtomicBool::new(false),
            bands: Mutex::new([0.0; VIS_BANDS]),
        });

        let thread_state = Arc::clone(&state);
        thread::spawn(move || {
            #[cfg(windows)]
            {
                run_wasapi_loop(thread_state);
            }
            #[cfg(not(windows))]
            {
                let _ = thread_state;
            }
        });

        Self { state }
    }

    /// Pauses loopback capture (100ms sleep) when playback is paused/stopped to save CPU.
    pub fn set_active(&self, active: bool) {
        self.state.active.store(active, Ordering::Relaxed);
        if !active {
            if let Ok(mut b) = self.state.bands.lock() {
                for v in b.iter_mut() {
                    *v *= 0.80;
                    if *v < 0.005 {
                        *v = 0.0;
                    }
                }
            }
        }
    }

    pub fn bands(&self) -> [f32; VIS_BANDS] {
        self.state.bands.lock().map(|g| *g).unwrap_or([0.0; VIS_BANDS])
    }

    pub fn is_live(&self) -> bool {
        self.state.live.load(Ordering::Relaxed)
    }
}

impl Drop for AudioVisualizer {
    fn drop(&mut self) {
        self.state.stop.store(true, Ordering::Relaxed);
    }
}

#[cfg(windows)]
mod win_wasapi {
    use super::*;

    #[repr(C)]
    #[derive(Clone, Copy, PartialEq, Eq)]
    pub struct Guid {
        pub data1: u32,
        pub data2: u16,
        pub data3: u16,
        pub data4: [u8; 8],
    }

    const CLSID_MMDEVICE_ENUMERATOR: Guid = Guid {
        data1: 0xBCDE0395,
        data2: 0xE52F,
        data3: 0x467C,
        data4: [0x8E, 0x3D, 0xC4, 0x57, 0x92, 0x91, 0x69, 0x2E],
    };
    const IID_IMMDEVICE_ENUMERATOR: Guid = Guid {
        data1: 0xA95664D2,
        data2: 0x9614,
        data3: 0x4F35,
        data4: [0xA7, 0x46, 0xDE, 0x8D, 0xB6, 0x36, 0x17, 0xE6],
    };
    const IID_IAUDIO_CLIENT: Guid = Guid {
        data1: 0x1CB9AD4C,
        data2: 0xDBFA,
        data3: 0x4C32,
        data4: [0xB1, 0x78, 0xC2, 0xF5, 0x68, 0xA7, 0x03, 0xB2],
    };
    const IID_IAUDIO_CAPTURE_CLIENT: Guid = Guid {
        data1: 0xC8ADBD64,
        data2: 0xE71E,
        data3: 0x48A0,
        data4: [0xA4, 0xDE, 0x18, 0x5C, 0x39, 0x5C, 0xD3, 0x17],
    };
    const KSDATAFORMAT_SUBTYPE_IEEE_FLOAT: Guid = Guid {
        data1: 0x00000003,
        data2: 0x0000,
        data3: 0x0010,
        data4: [0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71],
    };
    const KSDATAFORMAT_SUBTYPE_PCM: Guid = Guid {
        data1: 0x00000001,
        data2: 0x0000,
        data3: 0x0010,
        data4: [0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71],
    };

    const COINIT_MULTITHREADED: u32 = 0x0;
    const CLSCTX_ALL: u32 = 23;
    const E_RENDER: u32 = 0;
    const E_CONSOLE: u32 = 0;
    const AUDCLNT_SHAREMODE_SHARED: u32 = 0;
    const AUDCLNT_STREAMFLAGS_LOOPBACK: u32 = 0x0002_0000;
    const AUDCLNT_BUFFERFLAGS_SILENT: u32 = 0x2;
    const WAVE_FORMAT_PCM: u16 = 1;
    const WAVE_FORMAT_IEEE_FLOAT: u16 = 3;
    const WAVE_FORMAT_EXTENSIBLE: u16 = 0xFFFE;

    #[repr(C, packed)]
    struct WaveFormatEx {
        format_tag: u16,
        channels: u16,
        samples_per_sec: u32,
        avg_bytes_per_sec: u32,
        block_align: u16,
        bits_per_sample: u16,
        cb_size: u16,
    }

    #[link(name = "ole32")]
    extern "system" {
        fn CoInitializeEx(pv_reserved: *mut c_void, dw_co_init: u32) -> i32;
        fn CoUninitialize();
        fn CoCreateInstance(
            rclsid: *const Guid,
            p_unk_outer: *mut c_void,
            dw_cls_context: u32,
            riid: *const Guid,
            ppv: *mut *mut c_void,
        ) -> i32;
        fn CoTaskMemFree(pv: *mut c_void);
    }

    unsafe fn vtable_fn(obj: *mut c_void, index: usize) -> *const c_void {
        let vtbl = *(obj as *const *const *const c_void);
        *vtbl.add(index)
    }

    unsafe fn com_release(obj: *mut c_void) {
        if !obj.is_null() {
            let f: extern "system" fn(*mut c_void) -> u32 = std::mem::transmute(vtable_fn(obj, 2));
            let _ = f(obj);
        }
    }

    #[derive(Clone, Copy)]
    enum SampleFmt {
        F32,
        I16,
        Unsupported,
    }

    unsafe fn detect_sample_fmt(fmt: *const WaveFormatEx) -> SampleFmt {
        let tag = (*fmt).format_tag;
        let bits = (*fmt).bits_per_sample;
        let cb = (*fmt).cb_size;
        if tag == WAVE_FORMAT_IEEE_FLOAT && bits == 32 {
            SampleFmt::F32
        } else if tag == WAVE_FORMAT_PCM && bits == 16 {
            SampleFmt::I16
        } else if tag == WAVE_FORMAT_EXTENSIBLE && cb >= 22 {
            let sub_ptr = (fmt as *const u8).add(24) as *const Guid;
            let sub = std::ptr::read_unaligned(sub_ptr);
            if sub == KSDATAFORMAT_SUBTYPE_IEEE_FLOAT && bits == 32 {
                SampleFmt::F32
            } else if sub == KSDATAFORMAT_SUBTYPE_PCM && bits == 16 {
                SampleFmt::I16
            } else {
                SampleFmt::Unsupported
            }
        } else {
            SampleFmt::Unsupported
        }
    }

    struct CaptureSession {
        enumerator: *mut c_void,
        device: *mut c_void,
        client: *mut c_void,
        capture: *mut c_void,
        channels: usize,
        sample_fmt: SampleFmt,
        sample_rate: u32,
    }

    impl CaptureSession {
        unsafe fn open() -> Option<Self> {
            let mut enumerator: *mut c_void = std::ptr::null_mut();
            let hr = CoCreateInstance(
                &CLSID_MMDEVICE_ENUMERATOR,
                std::ptr::null_mut(),
                CLSCTX_ALL,
                &IID_IMMDEVICE_ENUMERATOR,
                &mut enumerator,
            );
            if hr < 0 || enumerator.is_null() {
                return None;
            }

            let get_default: extern "system" fn(*mut c_void, u32, u32, *mut *mut c_void) -> i32 =
                std::mem::transmute(vtable_fn(enumerator, 4));
            let mut device: *mut c_void = std::ptr::null_mut();
            let hr = get_default(enumerator, E_RENDER, E_CONSOLE, &mut device);
            if hr < 0 || device.is_null() {
                com_release(enumerator);
                return None;
            }

            let activate: extern "system" fn(
                *mut c_void,
                *const Guid,
                u32,
                *mut c_void,
                *mut *mut c_void,
            ) -> i32 = std::mem::transmute(vtable_fn(device, 3));
            let mut client: *mut c_void = std::ptr::null_mut();
            let hr = activate(device, &IID_IAUDIO_CLIENT, CLSCTX_ALL, std::ptr::null_mut(), &mut client);
            if hr < 0 || client.is_null() {
                com_release(device);
                com_release(enumerator);
                return None;
            }

            let get_mix_fmt: extern "system" fn(*mut c_void, *mut *mut WaveFormatEx) -> i32 =
                std::mem::transmute(vtable_fn(client, 8));
            let mut fmt_ptr: *mut WaveFormatEx = std::ptr::null_mut();
            let hr = get_mix_fmt(client, &mut fmt_ptr);
            if hr < 0 || fmt_ptr.is_null() {
                com_release(client);
                com_release(device);
                com_release(enumerator);
                return None;
            }

            let channels = ((*fmt_ptr).channels as usize).max(1);
            let sample_rate = (*fmt_ptr).samples_per_sec.max(8000);
            let sample_fmt = detect_sample_fmt(fmt_ptr);

            if matches!(sample_fmt, SampleFmt::Unsupported) {
                CoTaskMemFree(fmt_ptr as *mut c_void);
                com_release(client);
                com_release(device);
                com_release(enumerator);
                return None;
            }

            // 100ms buffer in 100-nanosecond units.
            let hns_duration: i64 = 1_000_000;
            let initialize: extern "system" fn(
                *mut c_void,
                u32,
                u32,
                i64,
                i64,
                *const WaveFormatEx,
                *const c_void,
            ) -> i32 = std::mem::transmute(vtable_fn(client, 3));
            let hr = initialize(
                client,
                AUDCLNT_SHAREMODE_SHARED,
                AUDCLNT_STREAMFLAGS_LOOPBACK,
                hns_duration,
                0,
                fmt_ptr,
                std::ptr::null(),
            );
            CoTaskMemFree(fmt_ptr as *mut c_void);
            if hr < 0 {
                com_release(client);
                com_release(device);
                com_release(enumerator);
                return None;
            }

            let get_service: extern "system" fn(*mut c_void, *const Guid, *mut *mut c_void) -> i32 =
                std::mem::transmute(vtable_fn(client, 14));
            let mut capture: *mut c_void = std::ptr::null_mut();
            let hr = get_service(client, &IID_IAUDIO_CAPTURE_CLIENT, &mut capture);
            if hr < 0 || capture.is_null() {
                com_release(client);
                com_release(device);
                com_release(enumerator);
                return None;
            }

            let start: extern "system" fn(*mut c_void) -> i32 =
                std::mem::transmute(vtable_fn(client, 10));
            if start(client) < 0 {
                com_release(capture);
                com_release(client);
                com_release(device);
                com_release(enumerator);
                return None;
            }

            Some(Self {
                enumerator,
                device,
                client,
                capture,
                channels,
                sample_fmt,
                sample_rate,
            })
        }

        unsafe fn drain_mono(&self, ring: &mut [f32; FFT_SIZE], write_pos: &mut usize) -> bool {
            let get_next: extern "system" fn(*mut c_void, *mut u32) -> i32 =
                std::mem::transmute(vtable_fn(self.capture, 5));
            let get_buf: extern "system" fn(
                *mut c_void,
                *mut *mut u8,
                *mut u32,
                *mut u32,
                *mut u64,
                *mut u64,
            ) -> i32 = std::mem::transmute(vtable_fn(self.capture, 3));
            let rel_buf: extern "system" fn(*mut c_void, u32) -> i32 =
                std::mem::transmute(vtable_fn(self.capture, 4));

            let mut got_any = false;
            for _ in 0..8 {
                let mut packet_len: u32 = 0;
                if get_next(self.capture, &mut packet_len) < 0 || packet_len == 0 {
                    break;
                }
                let mut data_ptr: *mut u8 = std::ptr::null_mut();
                let mut num_frames: u32 = 0;
                let mut flags: u32 = 0;
                if get_buf(
                    self.capture,
                    &mut data_ptr,
                    &mut num_frames,
                    &mut flags,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                ) < 0
                {
                    break;
                }

                let frames = num_frames as usize;
                let is_silent = (flags & AUDCLNT_BUFFERFLAGS_SILENT) != 0 || data_ptr.is_null();
                if is_silent {
                    for _ in 0..frames {
                        ring[*write_pos] = 0.0;
                        *write_pos = (*write_pos + 1) % FFT_SIZE;
                    }
                } else {
                    match self.sample_fmt {
                        SampleFmt::F32 => {
                            let samples = std::slice::from_raw_parts(
                                data_ptr as *const f32,
                                frames * self.channels,
                            );
                            for f in 0..frames {
                                let base = f * self.channels;
                                let mut sum = 0.0_f32;
                                for c in 0..self.channels {
                                    sum += samples[base + c];
                                }
                                ring[*write_pos] = sum / self.channels as f32;
                                *write_pos = (*write_pos + 1) % FFT_SIZE;
                            }
                        }
                        SampleFmt::I16 => {
                            let samples = std::slice::from_raw_parts(
                                data_ptr as *const i16,
                                frames * self.channels,
                            );
                            for f in 0..frames {
                                let base = f * self.channels;
                                let mut sum = 0.0_f32;
                                for c in 0..self.channels {
                                    sum += samples[base + c] as f32 / 32768.0;
                                }
                                ring[*write_pos] = sum / self.channels as f32;
                                *write_pos = (*write_pos + 1) % FFT_SIZE;
                            }
                        }
                        SampleFmt::Unsupported => {}
                    }
                }
                got_any = true;
                let _ = rel_buf(self.capture, num_frames);
            }
            got_any
        }
    }

    impl Drop for CaptureSession {
        fn drop(&mut self) {
            unsafe {
                let stop: extern "system" fn(*mut c_void) -> i32 =
                    std::mem::transmute(vtable_fn(self.client, 11));
                let _ = stop(self.client);
                com_release(self.capture);
                com_release(self.client);
                com_release(self.device);
                com_release(self.enumerator);
            }
        }
    }

    pub fn run_loop(state: Arc<SharedState>) {
        unsafe {
            let hr = CoInitializeEx(std::ptr::null_mut(), COINIT_MULTITHREADED);
            let need_uninit = hr >= 0;

            let session = CaptureSession::open();
            let Some(session) = session else {
                state.live.store(false, Ordering::Relaxed);
                if need_uninit {
                    CoUninitialize();
                }
                return;
            };
            state.live.store(true, Ordering::Relaxed);

            let hann = build_hann_window();
            let bin_ranges = build_log_bin_ranges(session.sample_rate);
            let mut ring = [0.0_f32; FFT_SIZE];
            let mut write_pos = 0usize;
            let mut re = [0.0_f32; FFT_SIZE];
            let mut im = [0.0_f32; FFT_SIZE];
            let mut mags = [0.0_f32; FFT_SIZE / 2];
            let mut smoothed = [0.0_f32; VIS_BANDS];
            let mut band_peak = [0.03_f32; VIS_BANDS];
            let mut global_peak = 0.08_f32;

            while !state.stop.load(Ordering::Relaxed) {
                if !state.active.load(Ordering::Relaxed) {
                    // Drain stale packets gently and sleep 100ms to keep CPU ~0%.
                    let _ = session.drain_mono(&mut ring, &mut write_pos);
                    for v in &mut smoothed {
                        *v *= 0.72;
                        if *v < 0.005 {
                            *v = 0.0;
                        }
                    }
                    if let Ok(mut out) = state.bands.lock() {
                        *out = smoothed;
                    }
                    thread::sleep(Duration::from_millis(100));
                    continue;
                }

                let got = session.drain_mono(&mut ring, &mut write_pos);
                if got {
                    for i in 0..FFT_SIZE {
                        let idx = (write_pos + i) % FFT_SIZE;
                        re[i] = ring[idx] * hann[i];
                        im[i] = 0.0;
                    }
                    fft_radix2(&mut re, &mut im);
                    for k in 1..(FFT_SIZE / 2) {
                        mags[k] = (re[k] * re[k] + im[k] * im[k]).sqrt() * (2.0 / FFT_SIZE as f32);
                    }

                    let max_bin = FFT_SIZE / 2 - 1;
                    let mut raw_bands = [0.0_f32; VIS_BANDS];
                    let mut frame_max = 0.0_f32;
                    for (b, &(f0, f1)) in bin_ranges.iter().enumerate() {
                        let peak = if f1 - f0 < 1.0 {
                            let fm = (0.5 * (f0 + f1)).clamp(1.0, (max_bin - 1) as f32);
                            let k0 = fm.floor() as usize;
                            let k1 = (k0 + 1).min(max_bin);
                            let frac = fm - k0 as f32;
                            mags[k0] * (1.0 - frac) + mags[k1] * frac
                        } else {
                            let start = (f0.floor() as usize).clamp(1, max_bin);
                            let end = (f1.ceil() as usize).clamp(start, max_bin);
                            let mut p = 0.0_f32;
                            for k in start..=end {
                                if mags[k] > p {
                                    p = mags[k];
                                }
                            }
                            p
                        };
                        // Perceptual pink-noise tilt compensation so highs stay alive alongside bass.
                        let tilt = 1.0 + (b as f32 / (VIS_BANDS - 1) as f32) * 2.4;
                        let val = peak * tilt;
                        raw_bands[b] = val;
                        if val > frame_max {
                            frame_max = val;
                        }
                    }

                    // Blended per-band + global peak normalization (~60 Hz decay ≈ 4–5s window).
                    // Keeps lows, mids, and highs balanced across loud/quiet tracks without raising silence.
                    const MIN_FLOOR: f32 = 0.012;
                    if frame_max > global_peak {
                        global_peak = global_peak * 0.60 + frame_max * 0.40;
                    } else {
                        global_peak = (global_peak * 0.9965).max(MIN_FLOOR);
                    }

                    for b in 0..VIS_BANDS {
                        let val = raw_bands[b];
                        if val > band_peak[b] {
                            band_peak[b] = band_peak[b] * 0.55 + val * 0.45;
                        } else {
                            band_peak[b] = (band_peak[b] * 0.9960).max(MIN_FLOOR * 0.75);
                        }
                        let ref_ceil = (0.60 * band_peak[b] + 0.40 * global_peak).max(MIN_FLOOR);
                        let ratio = (val / ref_ceil).clamp(0.0, 1.0);
                        let gated = ((ratio - 0.10) / 0.90).clamp(0.0, 1.0);
                        let norm = gated.powf(1.45);
                        if norm > smoothed[b] {
                            smoothed[b] = smoothed[b] * 0.42 + norm * 0.58;
                        } else {
                            smoothed[b] = (smoothed[b] * 0.85).max(0.0);
                        }
                    }

                    if let Ok(mut out) = state.bands.lock() {
                        *out = smoothed;
                    }
                }

                thread::sleep(Duration::from_millis(16));
            }

            state.live.store(false, Ordering::Relaxed);
            if need_uninit {
                CoUninitialize();
            }
        }
    }
}

#[cfg(windows)]
fn run_wasapi_loop(state: Arc<SharedState>) {
    win_wasapi::run_loop(state);
}

#[cfg(windows)]
fn build_hann_window() -> [f32; FFT_SIZE] {
    let mut w = [0.0_f32; FFT_SIZE];
    let denom = (FFT_SIZE - 1) as f32;
    for (i, slot) in w.iter_mut().enumerate() {
        *slot = 0.5 * (1.0 - (2.0 * std::f32::consts::PI * i as f32 / denom).cos());
    }
    w
}

#[cfg(windows)]
fn build_log_bin_ranges(sample_rate: u32) -> [(f32, f32); VIS_BANDS] {
    let mut ranges = [(1.0_f32, 1.0_f32); VIS_BANDS];
    let min_hz = 50.0_f32;
    let max_hz = (sample_rate as f32 * 0.45).min(15_000.0).max(4_000.0);
    let bin_hz = sample_rate as f32 / FFT_SIZE as f32;
    let max_bin = (FFT_SIZE / 2 - 1) as f32;

    for (i, slot) in ranges.iter_mut().enumerate() {
        let t0 = i as f32 / VIS_BANDS as f32;
        let t1 = (i + 1) as f32 / VIS_BANDS as f32;
        let f0 = min_hz * (max_hz / min_hz).powf(t0);
        let f1 = min_hz * (max_hz / min_hz).powf(t1);
        let b0 = (f0 / bin_hz).clamp(1.0, max_bin);
        let b1 = (f1 / bin_hz).clamp(b0, max_bin);
        *slot = (b0, b1);
    }
    ranges
}

#[cfg(windows)]
fn fft_radix2(re: &mut [f32; FFT_SIZE], im: &mut [f32; FFT_SIZE]) {
    // Bit-reversal permutation.
    let mut j = 0usize;
    for i in 1..FFT_SIZE {
        let mut bit = FFT_SIZE >> 1;
        while (j & bit) != 0 {
            j ^= bit;
            bit >>= 1;
        }
        j ^= bit;
        if i < j {
            re.swap(i, j);
            im.swap(i, j);
        }
    }

    let mut len = 2usize;
    while len <= FFT_SIZE {
        let half = len / 2;
        let angle = -2.0 * std::f32::consts::PI / len as f32;
        let wlen_re = angle.cos();
        let wlen_im = angle.sin();
        let mut i = 0;
        while i < FFT_SIZE {
            let mut wr = 1.0_f32;
            let mut wi = 0.0_f32;
            for k in 0..half {
                let u_re = re[i + k];
                let u_im = im[i + k];
                let v_re = re[i + k + half] * wr - im[i + k + half] * wi;
                let v_im = re[i + k + half] * wi + im[i + k + half] * wr;
                re[i + k] = u_re + v_re;
                im[i + k] = u_im + v_im;
                re[i + k + half] = u_re - v_re;
                im[i + k + half] = u_im - v_im;
                let next_wr = wr * wlen_re - wi * wlen_im;
                wi = wr * wlen_im + wi * wlen_re;
                wr = next_wr;
            }
            i += len;
        }
        len <<= 1;
    }
}
