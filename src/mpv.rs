use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

#[cfg(windows)]
use std::os::windows::io::AsRawHandle;
#[cfg(windows)]
use std::os::windows::process::CommandExt;

use serde_json::{json, Value};

use crate::downloader::{find_existing_mpv, find_existing_ytdlp};
use crate::models::{PlayerStatus, Track, VideoMode};
use crate::ytdlp::ResolvedStream;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[cfg(windows)]
extern "system" {
    fn PeekNamedPipe(
        h_named_pipe: *mut std::ffi::c_void,
        lp_buffer: *mut std::ffi::c_void,
        n_buffer_size: u32,
        lp_bytes_read: *mut u32,
        lp_total_bytes_avail: *mut u32,
        lp_bytes_left_this_message: *mut u32,
    ) -> i32;

    fn EnumWindows(
        lp_enum_func: extern "system" fn(isize, isize) -> i32,
        l_param: isize,
    ) -> i32;
    fn GetWindowThreadProcessId(hwnd: isize, lpdw_process_id: *mut u32) -> u32;
    fn IsWindowVisible(hwnd: isize) -> i32;
    fn GetCurrentProcessId() -> u32;
    fn GetWindowLongW(hwnd: isize, n_index: i32) -> i32;
    fn GetModuleHandleW(lp_module_name: *const u16) -> isize;
    fn DefWindowProcW(hwnd: isize, msg: u32, wparam: usize, lparam: isize) -> isize;
    fn RegisterClassW(lp_wnd_class: *const WndClassW) -> u16;
    fn CreateWindowExW(
        dw_ex_style: u32,
        lp_class_name: *const u16,
        lp_window_name: *const u16,
        dw_style: u32,
        x: i32,
        y: i32,
        n_width: i32,
        n_height: i32,
        hwnd_parent: isize,
        hmenu: isize,
        hinstance: isize,
        lp_param: *mut std::ffi::c_void,
    ) -> isize;
    fn DestroyWindow(hwnd: isize) -> i32;
    fn MoveWindow(hwnd: isize, x: i32, y: i32, n_width: i32, n_height: i32, b_repaint: i32) -> i32;
    fn ShowWindow(hwnd: isize, n_cmd_show: i32) -> i32;
    fn CreateSolidBrush(color: u32) -> isize;
}

#[cfg(windows)]
#[repr(C)]
struct WndClassW {
    style: u32,
    lpfn_wnd_proc: extern "system" fn(isize, u32, usize, isize) -> isize,
    cb_cls_extra: i32,
    cb_wnd_extra: i32,
    h_instance: isize,
    h_icon: isize,
    h_cursor: isize,
    hbr_background: isize,
    lpsz_menu_name: *const u16,
    lpsz_class_name: *const u16,
}

#[cfg(windows)]
const GWL_EXSTYLE: i32 = -20;
#[cfg(windows)]
const WS_EX_TOOLWINDOW: i32 = 0x0000_0080;
#[cfg(windows)]
const WS_CHILD: u32 = 0x4000_0000;
#[cfg(windows)]
const WS_CLIPSIBLINGS: u32 = 0x0400_0000;
#[cfg(windows)]
const WS_CLIPCHILDREN: u32 = 0x0200_0000;
#[cfg(windows)]
const SW_HIDE: i32 = 0;
#[cfg(windows)]
const SW_SHOWNA: i32 = 8;

/// Finds the current process's main visible top-level Win32 window `HWND`.
pub fn find_app_hwnd() -> Option<isize> {
    #[cfg(windows)]
    {
        struct SearchState {
            pid: u32,
            found: isize,
        }
        extern "system" fn enum_proc(hwnd: isize, lparam: isize) -> i32 {
            let state = unsafe { &mut *(lparam as *mut SearchState) };
            let mut win_pid: u32 = 0;
            unsafe {
                GetWindowThreadProcessId(hwnd, &mut win_pid);
            }
            if win_pid != state.pid {
                return 1;
            }
            if unsafe { IsWindowVisible(hwnd) } == 0 {
                return 1;
            }
            let ex_style = unsafe { GetWindowLongW(hwnd, GWL_EXSTYLE) };
            if (ex_style & WS_EX_TOOLWINDOW) != 0 {
                return 1;
            }
            state.found = hwnd;
            0
        }

        let mut state = SearchState {
            pid: unsafe { GetCurrentProcessId() },
            found: 0,
        };
        unsafe {
            EnumWindows(enum_proc, (&mut state as *mut SearchState) as isize);
        }
        if state.found != 0 {
            Some(state.found)
        } else {
            None
        }
    }
    #[cfg(not(windows))]
    {
        None
    }
}

/// Native Win32 child window host for embedding `mpv.exe --wid=<hwnd>` inside Kuro.
pub struct EmbedHost {
    hwnd: isize,
    last_bounds: Option<(i32, i32, i32, i32, bool)>,
}

#[cfg(windows)]
extern "system" fn host_wnd_proc(hwnd: isize, msg: u32, wparam: usize, lparam: isize) -> isize {
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

#[cfg(windows)]
fn to_wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

impl EmbedHost {
    pub fn new(parent_hwnd: isize) -> Result<Self, String> {
        #[cfg(windows)]
        {
            static CLASS_REG: std::sync::OnceLock<Result<(), String>> = std::sync::OnceLock::new();
            let class_name = to_wide_null("KuroVideoHost");
            let reg = CLASS_REG.get_or_init(|| {
                let h_instance = unsafe { GetModuleHandleW(std::ptr::null()) };
                // Pure OLED #000000 background brush.
                let brush = unsafe { CreateSolidBrush(0x0000_0000) };
                let wc = WndClassW {
                    style: 0,
                    lpfn_wnd_proc: host_wnd_proc,
                    cb_cls_extra: 0,
                    cb_wnd_extra: 0,
                    h_instance,
                    h_icon: 0,
                    h_cursor: 0,
                    hbr_background: brush,
                    lpsz_menu_name: std::ptr::null(),
                    lpsz_class_name: class_name.as_ptr(),
                };
                let atom = unsafe { RegisterClassW(&wc) };
                if atom == 0 {
                    Err("Failed to register KuroVideoHost window class".to_string())
                } else {
                    Ok(())
                }
            });
            if let Err(e) = reg {
                return Err(e.clone());
            }

            let h_instance = unsafe { GetModuleHandleW(std::ptr::null()) };
            let title = to_wide_null("");
            let hwnd = unsafe {
                CreateWindowExW(
                    0,
                    class_name.as_ptr(),
                    title.as_ptr(),
                    WS_CHILD | WS_CLIPSIBLINGS | WS_CLIPCHILDREN,
                    0,
                    0,
                    1,
                    1,
                    parent_hwnd,
                    0,
                    h_instance,
                    std::ptr::null_mut(),
                )
            };
            if hwnd == 0 {
                return Err("Failed to create KuroVideoHost child window".to_string());
            }
            Ok(Self {
                hwnd,
                last_bounds: None,
            })
        }
        #[cfg(not(windows))]
        {
            let _ = parent_hwnd;
            Err("Embedded video host is only supported on Windows".to_string())
        }
    }

    pub fn hwnd(&self) -> isize {
        self.hwnd
    }

    /// Updates child HWND geometry and visibility only when changed.
    pub fn set_bounds(&mut self, x: i32, y: i32, w: i32, h: i32, visible: bool) {
        let clamped_w = w.max(1);
        let clamped_h = h.max(1);
        let next = (x, y, clamped_w, clamped_h, visible);
        if self.last_bounds == Some(next) {
            return;
        }
        self.last_bounds = Some(next);

        #[cfg(windows)]
        unsafe {
            MoveWindow(self.hwnd, x, y, clamped_w, clamped_h, 1);
            ShowWindow(self.hwnd, if visible { SW_SHOWNA } else { SW_HIDE });
        }
    }
}

impl Drop for EmbedHost {
    fn drop(&mut self) {
        #[cfg(windows)]
        if self.hwnd != 0 {
            unsafe {
                DestroyWindow(self.hwnd);
            }
            self.hwnd = 0;
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AudioFxPreset {
    #[default]
    Normal,
    SlowedReverb,
    Nightcore,
    BassBoost,
    LoFi,
    Custom,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AudioFxConfig {
    pub preset: AudioFxPreset,
    pub speed: f64,
    pub tape_pitch: bool,
    pub reverb: bool,
    pub bass_db: f32,
    pub lofi_filter: bool,
}

impl Default for AudioFxConfig {
    fn default() -> Self {
        Self::normal()
    }
}

impl AudioFxConfig {
    pub fn normal() -> Self {
        Self {
            preset: AudioFxPreset::Normal,
            speed: 1.0,
            tape_pitch: false,
            reverb: false,
            bass_db: 0.0,
            lofi_filter: false,
        }
    }

    pub fn slowed_reverb() -> Self {
        Self {
            preset: AudioFxPreset::SlowedReverb,
            speed: 0.85,
            tape_pitch: true,
            reverb: true,
            bass_db: 1.5,
            lofi_filter: false,
        }
    }

    pub fn nightcore() -> Self {
        Self {
            preset: AudioFxPreset::Nightcore,
            speed: 1.20,
            tape_pitch: true,
            reverb: false,
            bass_db: 0.0,
            lofi_filter: false,
        }
    }

    pub fn bass_boost() -> Self {
        Self {
            preset: AudioFxPreset::BassBoost,
            speed: 1.0,
            tape_pitch: false,
            reverb: false,
            bass_db: 7.0,
            lofi_filter: false,
        }
    }

    pub fn lofi() -> Self {
        Self {
            preset: AudioFxPreset::LoFi,
            speed: 0.95,
            tape_pitch: true,
            reverb: true,
            bass_db: 1.0,
            lofi_filter: true,
        }
    }

    pub fn from_preset(preset: AudioFxPreset) -> Self {
        match preset {
            AudioFxPreset::Normal => Self::normal(),
            AudioFxPreset::SlowedReverb => Self::slowed_reverb(),
            AudioFxPreset::Nightcore => Self::nightcore(),
            AudioFxPreset::BassBoost => Self::bass_boost(),
            AudioFxPreset::LoFi => Self::lofi(),
            AudioFxPreset::Custom => Self::normal(),
        }
    }

    pub fn is_active(&self) -> bool {
        (self.speed - 1.0).abs() > 0.005
            || self.tape_pitch
            || self.reverb
            || self.bass_db > 0.2
            || self.lofi_filter
    }

    pub fn label(&self) -> &'static str {
        match self.preset {
            AudioFxPreset::Normal => "NORMAL",
            AudioFxPreset::SlowedReverb => "SLOWED",
            AudioFxPreset::Nightcore => "NIGHTCORE",
            AudioFxPreset::BassBoost => "BASS",
            AudioFxPreset::LoFi => "LO-FI",
            AudioFxPreset::Custom => "CUSTOM",
        }
    }

    /// Builds the `lavfi=[...]` audio filter string for `mpv`, or `""` when dry/clean.
    pub fn build_af_filters(&self) -> Vec<String> {
        let mut chain: Vec<String> = Vec::new();
        let bass = self.bass_db.clamp(0.0, 10.0);
        if bass > 0.2 {
            chain.push(format!("bass=g={bass:.1}:f=95:w=0.6"));
        }
        if self.lofi_filter {
            chain.push("highpass=f=150,lowpass=f=5000".to_string());
        }
        if self.reverb {
            // Cascaded 4x3 prime-delay multi-tap diffusion (12+ reflections) for a lush, smooth hall reverb
            // with gain-staged taps to avoid internal saturation before alimiter.
            chain.push(
                "aecho=0.85:0.60:29|47|73|109:0.28|0.22|0.17|0.12,aecho=0.85:0.68:37|67|113:0.22|0.16|0.11"
                    .to_string(),
            );
            if !self.lofi_filter {
                chain.push("lowpass=f=10500".to_string());
            }
            chain.push("volume=1.25".to_string());
        }
        chain
    }

    pub fn build_af_string(&self) -> String {
        let mut chain = self.build_af_filters();
        if chain.is_empty() {
            return String::new();
        }
        let bass = self.bass_db.clamp(0.0, 10.0);
        if bass > 0.2 || self.reverb {
            chain.push("alimiter=limit=0.95".to_string());
        }
        format!("lavfi=[{}]", chain.join(","))
    }
}

pub struct MpvController {
    child: Option<Child>,
    pipe: Option<File>,
    pipe_name: String,
    read_buf: Vec<u8>,
    next_request_id: u64,
    status: PlayerStatus,
    audio_fx: AudioFxConfig,
    loudness_normalize: bool,
    spawned_video_mode: VideoMode,
    embed_wid: Option<isize>,
    spawned_embed_wid: Option<isize>,
    desired_proxy: Option<String>,
    spawned_proxy: Option<String>,
    expecting_load: bool,
    pending_seek: Option<f64>,
    last_poll_query: Instant,
    last_audio_info_query: Instant,
}

impl Default for MpvController {
    fn default() -> Self {
        Self::new()
    }
}

impl MpvController {
    pub fn new() -> Self {
        let pid = std::process::id();
        Self {
            child: None,
            pipe: None,
            pipe_name: format!(r"\\.\pipe\yt-lite-mpv-{pid}"),
            read_buf: Vec::with_capacity(4096),
            next_request_id: 100,
            status: PlayerStatus::default(),
            audio_fx: AudioFxConfig::normal(),
            loudness_normalize: true,
            spawned_video_mode: VideoMode::Off,
            embed_wid: None,
            spawned_embed_wid: None,
            desired_proxy: None,
            spawned_proxy: None,
            expecting_load: false,
            pending_seek: None,
            last_poll_query: Instant::now(),
            last_audio_info_query: Instant::now() - Duration::from_secs(5),
        }
    }

    pub fn audio_fx(&self) -> &AudioFxConfig {
        &self.audio_fx
    }

    fn build_combined_af(&self) -> String {
        let mut chain = Vec::new();
        if self.loudness_normalize {
            // Gentle dynamic loudness leveling: lifts quiet tracks smoothly & tames loud peaks.
            chain.push("dynaudnorm=f=250:g=17:p=0.90:m=5.0:r=0.85:s=12.0".to_string());
        }
        let fx_filters = self.audio_fx.build_af_filters();
        let needs_limiter = self.audio_fx.bass_db.clamp(0.0, 10.0) > 0.2 || self.audio_fx.reverb;
        chain.extend(fx_filters);
        if chain.is_empty() {
            return String::new();
        }
        if needs_limiter || self.loudness_normalize {
            chain.push("alimiter=limit=0.95".to_string());
        }
        format!("lavfi=[{}]", chain.join(","))
    }

    pub fn set_loudness_normalize(&mut self, enabled: bool) {
        if self.loudness_normalize == enabled {
            return;
        }
        self.loudness_normalize = enabled;
        if self.is_running() {
            let af = self.build_combined_af();
            let _ = self.send_command(json!(["set_property", "af", af]));
        }
    }

    /// Updates live Audio FX settings for both the currently running `mpv` (over IPC)
    /// and every future `mpv` spawn in this session. Zero extra RAM.
    pub fn set_audio_fx(&mut self, mut fx: AudioFxConfig) {
        fx.speed = fx.speed.clamp(0.65, 1.50);
        fx.bass_db = fx.bass_db.clamp(0.0, 10.0);
        if self.audio_fx == fx {
            return;
        }
        self.audio_fx = fx;
        if self.is_running() {
            let pitch_corr = !self.audio_fx.tape_pitch;
            let speed = self.audio_fx.speed;
            let af = self.build_combined_af();
            let _ = self.send_command(json!(["set_property", "audio-pitch-correction", pitch_corr]));
            let _ = self.send_command(json!(["set_property", "speed", speed]));
            let _ = self.send_command(json!(["set_property", "af", af]));
        }
    }

    /// Sets the Win32 child `HWND` used for `VideoMode::Embedded`.
    pub fn set_embed_wid(&mut self, wid: Option<isize>) {
        self.embed_wid = wid;
    }

    /// Configures the proxy used by `mpv.exe`. If currently running with a different proxy,
    /// cleanly shuts it down so the next track spawns with the updated proxy settings.
    pub fn set_proxy(&mut self, proxy: Option<String>) {
        let normalized = proxy.and_then(|s| {
            let t = s.trim().to_string();
            if t.is_empty() {
                None
            } else {
                Some(t)
            }
        });
        self.desired_proxy = normalized;
        if self.is_running() && self.spawned_proxy != self.desired_proxy {
            self.shutdown();
        }
    }

    pub fn is_running(&self) -> bool {
        self.child.is_some() && self.pipe.is_some()
    }

    pub fn status(&self) -> &PlayerStatus {
        &self.status
    }

    #[allow(dead_code)]
    pub fn ensure_started(&mut self) -> Result<(), String> {
        self.ensure_started_for_mode(self.status.video_mode)
    }

    fn ensure_started_for_mode(&mut self, video_mode: VideoMode) -> Result<(), String> {
        if video_mode == VideoMode::Embedded && self.embed_wid.is_none() {
            return Err("Embedded video host window is not ready.".to_string());
        }

        // Check if existing child died unexpectedly.
        if let Some(child) = self.child.as_mut() {
            if let Ok(Some(_)) = child.try_wait() {
                self.pipe = None;
                self.child = None;
                self.read_buf.clear();
                self.spawned_video_mode = VideoMode::Off;
                self.spawned_embed_wid = None;
                self.spawned_proxy = None;
            }
        }

        let wid_changed =
            video_mode == VideoMode::Embedded && self.spawned_embed_wid != self.embed_wid;

        // Restart cleanly when switching video mode, embed HWND, or proxy.
        if self.child.is_some() && self.pipe.is_some() {
            if self.spawned_video_mode == video_mode
                && self.spawned_proxy == self.desired_proxy
                && !wid_changed
            {
                return Ok(());
            }
            self.shutdown();
        }

        let mpv_exe = find_existing_mpv()
            .ok_or_else(|| "mpv.exe not found in bin/. Download tools first.".to_string())?;

        let (cache_secs, max_bytes, back_bytes) = if video_mode == VideoMode::Off {
            ("30", "8MiB", "2MiB")
        } else {
            ("60", "16MiB", "4MiB")
        };

        let mut cmd = Command::new(&mpv_exe);
        cmd.arg("--idle=yes")
            .arg("--no-terminal")
            .arg("--no-config")
            .arg("--no-osd-bar")
            .arg("--no-ytdl")
            .arg("--hwdec=auto-safe")
            .arg("--cache=yes")
            .arg(format!("--cache-secs={cache_secs}"))
            .arg("--demuxer-readahead-secs=30")
            .arg("--cache-pause-initial=no")
            .arg("--cache-pause-wait=0.25")
            .arg(format!("--demuxer-max-bytes={max_bytes}"))
            .arg(format!("--demuxer-max-back-bytes={back_bytes}"))
            .arg("--stream-lavf-o=reconnect=1,reconnect_streamed=1,reconnect_delay_max=5,reconnect_on_network_error=1")
            .arg("--curl-http-version=1.1")
            .arg("--curl-connect-timeout=20")
            .arg("--curl-max-retries=5")
            .arg("--curl-buffer-size=1048576")
            .arg("--network-timeout=25")
            .arg(format!("--volume={}", self.status.volume))
            .arg(format!("--speed={:.3}", self.audio_fx.speed))
            .arg(format!(
                "--audio-pitch-correction={}",
                if self.audio_fx.tape_pitch { "no" } else { "yes" }
            ))
            .arg(format!("--input-ipc-server={}", self.pipe_name))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());

        let af_str = self.build_combined_af();
        if !af_str.is_empty() {
            cmd.arg(format!("--af={af_str}"));
        }

        match video_mode {
            VideoMode::Off => {
                cmd.arg("--force-window=no")
                    .arg("--vid=no")
                    .arg("--no-osc")
                    .arg("--audio-display=no");
            }
            VideoMode::Embedded => {
                let wid = self.embed_wid.unwrap_or(0);
                cmd.arg(format!("--wid={wid}"))
                    .arg("--vid=auto")
                    .arg("--no-osc")
                    .arg("--no-input-default-bindings")
                    .arg("--input-vo-keyboard=no")
                    .arg("--keep-open=no")
                    .arg("--background-color=#000000")
                    .arg("--vo=gpu");
            }
            VideoMode::PopOut => {
                cmd.arg("--force-window=yes")
                    .arg("--vid=auto")
                    .arg("--osc=yes")
                    .arg("--keep-open=no")
                    .arg("--geometry=640x360")
                    .arg("--autofit=640x360")
                    .arg("--title=Kuro");
            }
        }

        // Prepend bin/ to PATH so mpv reliably resolves any sibling DLLs.
        if let Some(bin) = find_existing_ytdlp()
            .and_then(|p| p.parent().map(|d| d.to_path_buf()))
            .or_else(|| mpv_exe.parent().map(|d| d.to_path_buf()))
        {
            let mut new_path = bin.as_os_str().to_os_string();
            if let Some(old_path) = std::env::var_os("PATH") {
                new_path.push(";");
                new_path.push(old_path);
            }
            cmd.env("PATH", new_path);
        }

        if let Some(ref p) = self.desired_proxy {
            cmd.env("HTTP_PROXY", p)
                .env("HTTPS_PROXY", p)
                .env("ALL_PROXY", p)
                .env("http_proxy", p)
                .env("https_proxy", p)
                .env("all_proxy", p);
            if p.starts_with("http://") || p.starts_with("https://") {
                cmd.arg(format!("--http-proxy={p}"));
            }
        }

        #[cfg(windows)]
        cmd.creation_flags(CREATE_NO_WINDOW);

        let mut child = cmd
            .spawn()
            .map_err(|e| format!("Failed to launch mpv.exe: {e}"))?;

        // Wait up to 4s for mpv to create the named pipe.
        let deadline = Instant::now() + Duration::from_secs(4);
        let mut connected_pipe = None;
        while Instant::now() < deadline {
            if let Ok(Some(exit)) = child.try_wait() {
                return Err(format!("mpv.exe exited early ({exit})"));
            }
            match OpenOptions::new()
                .read(true)
                .write(true)
                .open(&self.pipe_name)
            {
                Ok(f) => {
                    connected_pipe = Some(f);
                    break;
                }
                Err(_) => thread::sleep(Duration::from_millis(50)),
            }
        }

        let Some(pipe) = connected_pipe else {
            let _ = child.kill();
            let _ = child.wait();
            return Err("Timed out waiting for mpv IPC pipe".to_string());
        };

        self.child = Some(child);
        self.pipe = Some(pipe);
        self.spawned_video_mode = video_mode;
        self.spawned_embed_wid = if video_mode == VideoMode::Embedded {
            self.embed_wid
        } else {
            None
        };
        self.spawned_proxy = self.desired_proxy.clone();
        self.read_buf.clear();

        // Register property observers for lightweight push updates.
        let _ = self.send_command(json!(["observe_property", 1, "time-pos"]));
        let _ = self.send_command(json!(["observe_property", 2, "duration"]));
        let _ = self.send_command(json!(["observe_property", 3, "pause"]));
        let _ = self.send_command(json!(["observe_property", 4, "eof-reached"]));
        let _ = self.send_command(json!(["observe_property", 5, "idle-active"]));
        let _ = self.send_command(json!(["observe_property", 6, "paused-for-cache"]));
        let _ = self.send_command(json!(["observe_property", 7, "demuxer-cache-time"]));
        let _ = self.send_command(json!(["observe_property", 8, "cache-buffering-state"]));

        Ok(())
    }

    /// Loads a track using direct stream URL(s) already resolved by `ytdlp::resolve_stream`.
    /// Cleanly restarts `mpv.exe` if switching between `Off`, `Embedded`, and `PopOut` modes.
    pub fn load_resolved_track(
        &mut self,
        track: Track,
        stream: ResolvedStream,
        video_mode: VideoMode,
        start_pos: Option<f64>,
        keep_paused: bool,
    ) -> Result<(), String> {
        self.status.video_mode = video_mode;
        self.status.video_enabled = video_mode != VideoMode::Off;
        self.ensure_started_for_mode(video_mode)?;

        // Flush any stale IPC events from the previous track before loading the new one.
        self.drain_ipc();

        self.status.error = None;
        self.status.track_ended = false;
        self.status.video_window_closed = false;
        self.status.buffering = false;
        self.status.buffered_until = 0.0;
        self.status.cache_buffering_state = None;
        self.clear_audio_info();
        self.last_audio_info_query = Instant::now() - Duration::from_secs(5);
        self.status.position = start_pos.unwrap_or(0.0).max(0.0);
        self.status.duration = track.duration_secs as f64;
        self.status.playing = true;
        self.status.paused = keep_paused;
        self.expecting_load = true;
        self.pending_seek = start_pos.filter(|&p| p > 1.0);

        let title = track.title.clone();
        self.status.current_track = Some(track);

        // Always reset audio-files before loadfile so split audio never races or leaks between tracks.
        if let Some(audio_url) = stream.audio_url {
            let _ = self.send_command(json!(["set_property", "audio-files", [audio_url]]));
        } else {
            let _ = self.send_command(json!(["set_property", "audio-files", []]));
        }

        let _ = self.send_command(json!(["set_property", "force-media-title", title]));
        let _ = self.send_command(json!([
            "set_property",
            "vid",
            if video_mode != VideoMode::Off {
                "auto"
            } else {
                "no"
            }
        ]));
        let _ = self.send_command(json!(["set_property", "pause", keep_paused]));
        self.send_command(json!(["loadfile", stream.primary_url, "replace"]))?;

        Ok(())
    }

    pub fn toggle_pause(&mut self) -> Result<(), String> {
        if !self.is_running() {
            return Ok(());
        }
        self.send_command(json!(["cycle", "pause"]))
    }

    pub fn set_volume(&mut self, volume: u8) -> Result<(), String> {
        let clamped = volume.min(100);
        self.status.volume = clamped;
        if self.is_running() {
            self.send_command(json!(["set_property", "volume", clamped]))?;
        }
        Ok(())
    }

    pub fn seek(&mut self, secs: f64) -> Result<(), String> {
        let target = secs.max(0.0);
        if !self.is_running() {
            return Ok(());
        }
        self.status.position = target;
        self.send_command(json!(["seek", target, "absolute"]))
    }

    /// Updates the desired video mode. If switching to `VideoMode::Off` while running
    /// in `Embedded` or `PopOut`, cleanly shuts down `mpv.exe` to free video RAM immediately.
    pub fn set_video_mode(&mut self, mode: VideoMode) -> Result<(), String> {
        self.status.video_mode = mode;
        self.status.video_enabled = mode != VideoMode::Off;
        if mode == VideoMode::Off
            && self.spawned_video_mode != VideoMode::Off
            && self.is_running()
        {
            self.shutdown();
            return Ok(());
        }
        if self.is_running() && self.spawned_video_mode == mode {
            self.send_command(json!([
                "set_property",
                "vid",
                if mode != VideoMode::Off { "auto" } else { "no" }
            ]))?;
        }
        Ok(())
    }

    /// Stops audio immediately while a new stream resolves without clearing `video_mode`.
    pub fn silence_for_switch(&mut self) {
        self.expecting_load = true;
        self.pending_seek = None;
        self.status.buffering = false;
        self.status.buffered_until = 0.0;
        self.status.cache_buffering_state = None;
        self.clear_audio_info();
        self.status.track_ended = false;
        self.status.video_window_closed = false;
        if self.is_running() {
            let _ = self.send_command(json!(["stop"]));
        }
    }

    pub fn stop(&mut self) -> Result<(), String> {
        self.expecting_load = false;
        self.pending_seek = None;
        self.status.playing = false;
        self.status.paused = false;
        self.status.buffering = false;
        self.status.position = 0.0;
        self.status.duration = 0.0;
        self.status.buffered_until = 0.0;
        self.status.cache_buffering_state = None;
        self.clear_audio_info();
        self.status.current_track = None;
        self.status.track_ended = false;
        self.status.video_window_closed = false;
        if self.is_running() {
            self.send_command(json!(["stop"]))?;
        }
        Ok(())
    }

    pub fn poll_status(&mut self) -> PlayerStatus {
        self.status.track_ended = false;
        self.status.video_window_closed = false;

        // Check if mpv exited unexpectedly (or user closed the pop-out video window).
        if let Some(child) = self.child.as_mut() {
            match child.try_wait() {
                Ok(Some(code)) => {
                    let was_mode = self.spawned_video_mode;
                    self.child = None;
                    self.pipe = None;
                    self.read_buf.clear();
                    self.spawned_video_mode = VideoMode::Off;
                    self.spawned_embed_wid = None;
                    self.spawned_proxy = None;
                    self.expecting_load = false;
                    self.pending_seek = None;
                    self.status.playing = false;
                    self.status.paused = false;
                    self.status.buffering = false;
                    self.status.buffered_until = 0.0;
                    self.status.cache_buffering_state = None;
                    self.clear_audio_info();
                    if code.success() {
                        // Clean exit (e.g. user closed the popped-out mpv video window).
                        self.status.video_mode = VideoMode::Off;
                        self.status.video_enabled = false;
                        if was_mode == VideoMode::PopOut {
                            self.status.video_window_closed = true;
                        }
                    } else {
                        self.status.error = Some(format!("mpv exited ({code})"));
                    }
                }
                Ok(None) => {}
                Err(_) => {}
            }
        }

        if self.pipe.is_some() {
            self.drain_ipc();

            // Refresh time-pos every 200ms while playing so the seek bar glides smoothly.
            if self.status.playing
                && !self.status.paused
                && self.last_poll_query.elapsed() >= Duration::from_millis(200)
            {
                self.last_poll_query = Instant::now();
                let _ = self.send_command_with_id(json!(["get_property", "time-pos"]), 10);
                let _ = self.send_command_with_id(json!(["get_property", "duration"]), 11);
                let _ =
                    self.send_command_with_id(json!(["get_property", "demuxer-cache-time"]), 12);
            }

            // Refresh audio codec/bitrate/sample-rate/channels every ~1.6s (zero overhead).
            if self.status.playing
                && (!self.status.paused || self.status.audio_codec.is_none())
                && self.last_audio_info_query.elapsed() >= Duration::from_millis(1600)
            {
                self.query_audio_info();
            }
        }

        self.status.clone()
    }

    fn clear_audio_info(&mut self) {
        self.status.audio_codec = None;
        self.status.audio_bitrate_kbps = None;
        self.status.audio_sample_rate_hz = None;
        self.status.audio_channels = None;
    }

    fn query_audio_info(&mut self) {
        self.last_audio_info_query = Instant::now();
        let _ = self.send_command_with_id(json!(["get_property", "audio-codec-name"]), 20);
        let _ = self.send_command_with_id(json!(["get_property", "audio-bitrate"]), 21);
        let _ = self.send_command_with_id(json!(["get_property", "audio-params/samplerate"]), 22);
        let _ =
            self.send_command_with_id(json!(["get_property", "audio-params/channel-count"]), 23);
    }

    pub fn shutdown(&mut self) {
        if let Some(mut pipe) = self.pipe.take() {
            let _ = pipe.write_all(b"{\"command\":[\"quit\"]}\n");
            let _ = pipe.flush();
        }
        if let Some(mut child) = self.child.take() {
            let deadline = Instant::now() + Duration::from_millis(400);
            while Instant::now() < deadline {
                if let Ok(Some(_)) = child.try_wait() {
                    break;
                }
                thread::sleep(Duration::from_millis(25));
            }
            if child.try_wait().ok().flatten().is_none() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
        self.spawned_video_mode = VideoMode::Off;
        self.spawned_embed_wid = None;
        self.spawned_proxy = None;
        self.expecting_load = false;
        self.pending_seek = None;
        self.status.buffering = false;
        self.status.buffered_until = 0.0;
        self.status.cache_buffering_state = None;
        self.clear_audio_info();
        self.read_buf.clear();
    }

    fn send_command(&mut self, command: Value) -> Result<(), String> {
        let id = self.next_request_id;
        self.next_request_id = self.next_request_id.wrapping_add(1).max(100);
        self.send_command_with_id(command, id)
    }

    fn send_command_with_id(&mut self, command: Value, request_id: u64) -> Result<(), String> {
        let Some(pipe) = self.pipe.as_mut() else {
            return Err("mpv IPC pipe is not connected".to_string());
        };
        let mut msg = serde_json::to_string(&json!({
            "command": command,
            "request_id": request_id,
        }))
        .map_err(|e| format!("Failed to serialize IPC command: {e}"))?;
        msg.push('\n');

        if let Err(e) = pipe.write_all(msg.as_bytes()).and_then(|_| pipe.flush()) {
            self.pipe = None;
            return Err(format!("mpv IPC write failed: {e}"));
        }
        Ok(())
    }

    fn drain_ipc(&mut self) {
        let Some(pipe) = self.pipe.as_mut() else {
            return;
        };

        #[cfg(windows)]
        {
            for _ in 0..8 {
                let mut avail: u32 = 0;
                let ok = unsafe {
                    PeekNamedPipe(
                        pipe.as_raw_handle() as *mut _,
                        std::ptr::null_mut(),
                        0,
                        std::ptr::null_mut(),
                        &mut avail,
                        std::ptr::null_mut(),
                    )
                };
                if ok == 0 || avail == 0 {
                    break;
                }
                let to_read = (avail as usize).min(64 * 1024);
                let mut chunk = vec![0u8; to_read];
                match pipe.read(&mut chunk) {
                    Ok(n) if n > 0 => {
                        self.read_buf.extend_from_slice(&chunk[..n]);
                    }
                    _ => break,
                }
            }
        }

        #[cfg(not(windows))]
        {
            let _ = pipe;
            return;
        }

        // Process all complete newline-delimited JSON messages.
        let mut lines = Vec::new();
        while let Some(pos) = self.read_buf.iter().position(|&b| b == b'\n') {
            let raw: Vec<u8> = self.read_buf.drain(..=pos).collect();
            if let Ok(text) = std::str::from_utf8(&raw) {
                let trimmed = text.trim();
                if !trimmed.is_empty() {
                    lines.push(trimmed.to_string());
                }
            }
        }

        for line in lines {
            if let Ok(msg) = serde_json::from_str::<Value>(&line) {
                self.handle_ipc_message(&msg);
            }
        }
    }

    fn handle_ipc_message(&mut self, msg: &Value) {
        if let Some(event) = msg.get("event").and_then(|e| e.as_str()) {
            match event {
                "property-change" => {
                    let name = msg.get("name").and_then(|n| n.as_str()).unwrap_or("");
                    let data = msg.get("data");
                    match name {
                        "time-pos" => {
                            if let Some(v) = data.and_then(|d| d.as_f64()) {
                                self.status.position = v.max(0.0);
                            }
                        }
                        "duration" => {
                            if let Some(v) = data.and_then(|d| d.as_f64()) {
                                if v > 0.0 {
                                    self.status.duration = v;
                                }
                            }
                        }
                        "pause" => {
                            if let Some(p) = data.and_then(|d| d.as_bool()) {
                                self.status.paused = p;
                            }
                        }
                        "paused-for-cache" => {
                            if let Some(b) = data.and_then(|d| d.as_bool()) {
                                self.status.buffering = b;
                            }
                        }
                        "demuxer-cache-time" => {
                            if let Some(v) = data.and_then(|d| d.as_f64()) {
                                self.status.buffered_until = v.max(0.0);
                            }
                        }
                        "cache-buffering-state" => {
                            self.status.cache_buffering_state =
                                data.and_then(|d| d.as_f64()).map(|v| v.clamp(0.0, 100.0));
                        }
                        "idle-active" => {
                            if let Some(idle) = data.and_then(|d| d.as_bool()) {
                                if idle && !self.expecting_load {
                                    self.status.playing = false;
                                    self.status.buffering = false;
                                    self.status.buffered_until = 0.0;
                                    self.status.cache_buffering_state = None;
                                    self.clear_audio_info();
                                }
                            }
                        }
                        _ => {}
                    }
                }
                "start-file" => {
                    self.expecting_load = false;
                    self.status.playing = true;
                    self.status.error = None;
                }
                "file-loaded" => {
                    self.status.playing = true;
                    self.status.error = None;
                    if let Some(pos) = self.pending_seek.take() {
                        let _ = self.send_command(json!(["seek", pos, "absolute"]));
                    }
                    self.query_audio_info();
                }
                "end-file" => {
                    // Ignore stale end-file events emitted while replacing the previous track.
                    if self.expecting_load {
                        return;
                    }
                    let reason = msg.get("reason").and_then(|r| r.as_str()).unwrap_or("");
                    match reason {
                        "eof" => {
                            self.status.playing = false;
                            self.status.buffering = false;
                            self.status.buffered_until = 0.0;
                            self.status.cache_buffering_state = None;
                            self.clear_audio_info();
                            self.status.track_ended = true;
                        }
                        "error" => {
                            let ferr = msg
                                .get("file_error")
                                .and_then(|e| e.as_str())
                                .unwrap_or("playback error");
                            self.status.playing = false;
                            self.status.buffering = false;
                            self.status.buffered_until = 0.0;
                            self.status.cache_buffering_state = None;
                            self.clear_audio_info();
                            self.status.error = Some(format!("Stream playback error: {ferr}"));
                        }
                        _ => {}
                    }
                }
                _ => {}
            }
            return;
        }

        // Handle direct poll replies:
        // 10 = time-pos, 11 = duration, 12 = demuxer-cache-time,
        // 20 = audio-codec-name, 21 = audio-bitrate,
        // 22 = audio-params/samplerate, 23 = audio-params/channel-count.
        if let Some(req_id) = msg.get("request_id").and_then(|r| r.as_u64()) {
            if msg.get("error").and_then(|e| e.as_str()) == Some("success") {
                match req_id {
                    10 => {
                        if let Some(v) = msg.get("data").and_then(|d| d.as_f64()) {
                            self.status.position = v.max(0.0);
                        }
                    }
                    11 => {
                        if let Some(v) = msg.get("data").and_then(|d| d.as_f64()) {
                            if v > 0.0 {
                                self.status.duration = v;
                            }
                        }
                    }
                    12 => {
                        if let Some(v) = msg.get("data").and_then(|d| d.as_f64()) {
                            self.status.buffered_until = v.max(0.0);
                        }
                    }
                    20 => {
                        if let Some(s) = msg.get("data").and_then(|d| d.as_str()) {
                            let clean = s.trim();
                            if !clean.is_empty() {
                                self.status.audio_codec = Some(clean.to_ascii_lowercase());
                            }
                        }
                    }
                    21 => {
                        if let Some(bps) = msg.get("data").and_then(|d| d.as_f64()) {
                            if bps > 0.0 {
                                self.status.audio_bitrate_kbps =
                                    Some((bps / 1000.0).round() as u32);
                            }
                        }
                    }
                    22 => {
                        if let Some(hz) = msg.get("data").and_then(|d| d.as_f64()) {
                            if hz > 0.0 {
                                self.status.audio_sample_rate_hz = Some(hz.round() as u32);
                            }
                        }
                    }
                    23 => {
                        if let Some(ch) = msg.get("data").and_then(|d| d.as_f64()) {
                            if ch > 0.0 {
                                self.status.audio_channels = Some(ch.round() as u32);
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
    }
}

impl Drop for MpvController {
    fn drop(&mut self) {
        self.shutdown();
    }
}
