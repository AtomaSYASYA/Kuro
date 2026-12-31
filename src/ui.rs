use std::collections::{HashMap, HashSet, VecDeque};
use std::f32::consts::{PI, TAU};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use eframe::egui::{
    self, pos2, vec2, Align, Align2, Button, Color32, CornerRadius, CursorIcon, FontData,
    FontDefinitions, FontFamily, FontId, Frame, Id, Key, Layout, Margin, Rect, RichText,
    ScrollArea, Sense, Stroke, StrokeKind, TextEdit, Ui, Vec2,
};

use crate::audio_vis::AudioVisualizer;
use crate::downloader::{self, ToolPaths};
use crate::icons::{CarbonIcon, CarbonIcons};
use crate::models::{
    format_time, DownloadProgress, Library, MediaSource, PlayerStatus, PlaylistSearchResult,
    ProfileSearchResult, RepeatMode, SearchSource, Track, VideoMode,
};
use crate::mpv::{self, AudioFxConfig, AudioFxPreset, EmbedHost, MpvController};
use crate::storage;
use crate::thumbnails::ThumbnailCache;
use crate::ytdlp::{self, ForYouFeed, ForYouMix, ResolvedStream};

const RAIL_WIDTH: f32 = 64.0;
const DOCK_HEIGHT: f32 = 84.0;
const OLED_BLACK: Color32 = Color32::BLACK;
const NOTHING_RED: Color32 = Color32::from_rgb(215, 25, 33);
const HAIRLINE: Color32 = Color32::from_rgb(31, 31, 31);
const HAIRLINE_ACTIVE: Color32 = Color32::from_rgb(51, 51, 51);

#[cfg(windows)]
extern "system" {
    fn GetCurrentProcess() -> *mut std::ffi::c_void;
    fn SetProcessWorkingSetSize(
        h_process: *mut std::ffi::c_void,
        dw_minimum_working_set_size: usize,
        dw_maximum_working_set_size: usize,
    ) -> i32;
}

fn trim_working_set() {
    #[cfg(windows)]
    unsafe {
        let h = GetCurrentProcess();
        let _ = SetProcessWorkingSetSize(h, usize::MAX, usize::MAX);
    }
}

// ---- Dynamic Material You Dark Palette ----

#[derive(Debug, Clone, Copy, PartialEq)]
struct M3Palette {
    surface: Color32,
    surface_low: Color32,
    surface_container: Color32,
    surface_high: Color32,
    surface_highest: Color32,
    outline: Color32,
    outline_variant: Color32,
    primary: Color32,
    on_primary: Color32,
    primary_container: Color32,
    on_primary_container: Color32,
    secondary_container: Color32,
    on_secondary_container: Color32,
    on_surface: Color32,
    on_surface_variant: Color32,
    text_dim: Color32,
    active_row: Color32,
    error: Color32,
    error_container: Color32,
    error_soft_bg: Color32,
    on_error_container: Color32,
    success: Color32,
    success_container: Color32,
}

const THEME_PRESETS: &[(&str, &str, [u8; 3], bool)] = &[
    ("nothing", "Nothing Red", [215, 25, 33], false),
    ("mono", "Mono", [245, 245, 245], true),
    ("amber", "Amber", [255, 106, 0], false),
    ("phosphor", "Phosphor", [34, 197, 94], false),
];

fn normalize_preset(preset: &str) -> &str {
    match preset {
        "custom" => "custom",
        "mono" => "mono",
        "amber" => "amber",
        "phosphor" => "phosphor",
        "adaptive" => "adaptive",
        // Migrate all legacy presets (amethyst, rose, mint, peach, dynamic, ruby, ice, champagne, silver) to Nothing Red
        _ => "nothing",
    }
}

impl M3Palette {
    fn for_library(preset: &str, custom_accent: [u8; 3]) -> Self {
        Self::for_library_with_cover(preset, custom_accent, None)
    }

    fn for_library_with_cover(
        preset: &str,
        custom_accent: [u8; 3],
        adaptive_cover: Option<Color32>,
    ) -> Self {
        let key = normalize_preset(preset);
        if key == "custom" {
            return Self::from_seed(custom_accent, false);
        }
        if key == "adaptive" {
            let cover = adaptive_cover.unwrap_or(Color32::from_rgb(195, 200, 212));
            return Self::for_adaptive(cover);
        }
        if let Some(&(_, _, seed, mono)) = THEME_PRESETS.iter().find(|(k, _, _, _)| *k == key) {
            Self::from_seed(seed, mono)
        } else {
            Self::from_seed([215, 25, 33], false)
        }
    }

    /// Adaptive theme: strictly keeps the MONO OLED environment intact and only gently shifts
    /// the accent color toward the currently playing cover art.
    fn for_adaptive(cover: Color32) -> Self {
        let cr = cover.r() as f32 / 255.0;
        let cg = cover.g() as f32 / 255.0;
        let cb = cover.b() as f32 / 255.0;
        let max_c = cr.max(cg).max(cb).max(0.001);
        let boost = (0.88 / max_c).clamp(1.0, 2.2);
        let bright = Color32::from_rgb(
            (cr * boost * 255.0).round().clamp(0.0, 255.0) as u8,
            (cg * boost * 255.0).round().clamp(0.0, 255.0) as u8,
            (cb * boost * 255.0).round().clamp(0.0, 255.0) as u8,
        );
        let primary = lerp_c(Color32::from_rgb(245, 245, 245), bright, 0.42);
        let mut base = Self::from_seed([245, 245, 245], true);
        base.primary = primary;
        base.on_primary = Color32::BLACK;
        base.on_primary_container = primary;
        base
    }

    fn from_seed(seed: [u8; 3], monochrome: bool) -> Self {
        let primary = if monochrome {
            Color32::from_rgb(245, 245, 245)
        } else {
            col(seed)
        };
        let lum = (primary.r() as f32 * 0.299
            + primary.g() as f32 * 0.587
            + primary.b() as f32 * 0.114)
            / 255.0;
        let on_primary = if lum > 0.55 {
            Color32::BLACK
        } else {
            Color32::from_rgb(245, 245, 245)
        };

        Self {
            surface: OLED_BLACK,
            surface_low: Color32::from_rgb(6, 6, 6),
            surface_container: Color32::from_rgb(12, 12, 12),
            surface_high: Color32::from_rgb(18, 18, 18),
            surface_highest: Color32::from_rgb(22, 22, 22),
            outline: HAIRLINE_ACTIVE,
            outline_variant: HAIRLINE,
            primary,
            on_primary,
            primary_container: Color32::from_rgb(22, 22, 22),
            on_primary_container: primary,
            secondary_container: Color32::from_rgb(18, 18, 18),
            on_secondary_container: Color32::from_rgb(245, 245, 245),
            on_surface: Color32::from_rgb(245, 245, 245),
            on_surface_variant: Color32::from_rgb(122, 122, 122),
            text_dim: Color32::from_rgb(74, 74, 74),
            active_row: Color32::from_rgb(12, 12, 12),
            error: NOTHING_RED,
            error_container: Color32::from_rgb(31, 11, 12),
            error_soft_bg: Color32::from_rgb(22, 8, 9),
            on_error_container: Color32::from_rgb(245, 245, 245),
            success: Color32::from_rgb(34, 197, 94),
            success_container: Color32::from_rgb(11, 26, 16),
        }
    }

    fn lerp(a: Self, b: Self, t: f32) -> Self {
        Self {
            surface: lerp_c(a.surface, b.surface, t),
            surface_low: lerp_c(a.surface_low, b.surface, t),
            surface_container: lerp_c(a.surface_container, b.surface, t),
            surface_high: lerp_c(a.surface_high, b.surface, t),
            surface_highest: lerp_c(a.surface_highest, b.surface, t),
            outline: lerp_c(a.outline, b.outline, t),
            outline_variant: lerp_c(a.outline_variant, b.outline, t),
            primary: lerp_c(a.primary, b.primary, t),
            on_primary: lerp_c(a.on_primary, b.on_primary, t),
            primary_container: lerp_c(a.primary_container, b.primary_container, t),
            on_primary_container: lerp_c(a.on_primary_container, b.on_primary_container, t),
            secondary_container: lerp_c(a.secondary_container, b.secondary_container, t),
            on_secondary_container: lerp_c(a.on_secondary_container, b.on_secondary_container, t),
            on_surface: lerp_c(a.on_surface, b.on_surface, t),
            on_surface_variant: lerp_c(a.on_surface_variant, b.on_surface_variant, t),
            text_dim: lerp_c(a.text_dim, b.text_dim, t),
            active_row: lerp_c(a.active_row, b.active_row, t),
            error: lerp_c(a.error, b.error, t),
            error_container: lerp_c(a.error_container, b.error_container, t),
            error_soft_bg: lerp_c(a.error_soft_bg, b.error_soft_bg, t),
            on_error_container: lerp_c(a.on_error_container, b.on_error_container, t),
            success: lerp_c(a.success, b.success, t),
            success_container: lerp_c(a.success_container, b.success_container, t),
        }
    }

    fn approx_eq(&self, other: &Self) -> bool {
        self == other
    }
}

fn col(rgb: [u8; 3]) -> Color32 {
    Color32::from_rgb(rgb[0], rgb[1], rgb[2])
}

fn lerp_c(a: Color32, b: Color32, t: f32) -> Color32 {
    let f = |x: u8, y: u8| -> u8 {
        let v = x as f32 + (y as f32 - x as f32) * t;
        v.round().clamp(0.0, 255.0) as u8
    };
    Color32::from_rgba_premultiplied(
        f(a.r(), b.r()),
        f(a.g(), b.g()),
        f(a.b(), b.b()),
        f(a.a(), b.a()),
    )
}

// ---- App Types ----

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ForYouFilter {
    All,
    Discovery,
    Short,
    Long,
    Fresh,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NavView {
    ForYou,
    Search,
    Queue,
    Favorites,
    Downloads,
    Playlists,
    Profiles,
    Settings,
    Playlist(usize),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DiscoverMode {
    Tracks,
    Playlists,
    Profiles,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProfileSubTab {
    Tracks,
    Playlists,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SettingsTab {
    Audio,
    Appearance,
    Accounts,
    Sync,
    Network,
    Other,
}

#[derive(Debug, Clone)]
struct OpenedProfile {
    meta: ProfileSearchResult,
    tracks: Vec<Track>,
    playlists: Vec<PlaylistSearchResult>,
    sub_tab: ProfileSubTab,
    loading: bool,
    error: Option<String>,
}

#[derive(Debug, Clone)]
struct OpenedRemotePlaylist {
    meta: PlaylistSearchResult,
    tracks: Vec<Track>,
    loading: bool,
    loading_more: bool,
    exhausted: bool,
    next_start_1based: usize,
    error: Option<String>,
}

struct SearchOutcome {
    gen: u64,
    was_url: bool,
    query: String,
    result: Result<Vec<Track>, String>,
}

struct ResolveOutcome {
    gen: u64,
    track: Track,
    video_mode: VideoMode,
    start_pos: Option<f64>,
    keep_paused: bool,
    is_retry: bool,
    result: Result<ResolvedStream, String>,
}

enum DownloadEvent {
    Progress(DownloadProgress),
    Finished(Result<ToolPaths, String>),
}

enum DenoInstallEvent {
    Progress(DownloadProgress),
    Finished(Result<PathBuf, String>),
}

enum YtDlpUpdateEvent {
    Checked {
        current: Option<String>,
        latest: Result<String, String>,
        auto_update: bool,
    },
    Updated(Result<String, String>),
}

enum KuroUpdateEvent {
    Checked {
        latest: Result<String, String>,
        silent: bool,
    },
    ReadyToRestart,
    Failed(String),
}

enum TrackDownloadEvent {
    Progress(String, f32),
    Finished(Track, Result<PathBuf, String>),
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum TrackDownloadState {
    None,
    Queued,
    Downloading(f32),
    Downloaded,
}

#[derive(Debug, Clone)]
enum ConfirmDelete {
    DownloadedTrack { id: String, title: String },
    Playlist { index: usize, name: String },
    ClearQueue { count: usize },
}

#[derive(Clone)]
enum TrackRowAction {
    Play(Track),
    StartRadio(Track),
    Enqueue(Track),
    ToggleFavorite(Track),
    Dislike(Track),
    AddToPlaylist(Track),
    Download(Track),
    MoveUp,
    MoveDown,
    Remove,
}

#[derive(Clone, Copy)]
enum M3BtnStyle {
    Filled,
    Tonal,
    ErrorTonal,
    Text,
}

pub struct KuroApp {
    mpv: MpvController,
    embed_host: Option<EmbedHost>,
    library: Library,
    thumbnails: ThumbnailCache,
    _icons: CarbonIcons,
    thumb_appear: HashMap<String, f64>,
    has_bold_font: bool,

    // Dynamic theme & animations
    pal: M3Palette,
    target_pal: M3Palette,
    pal_morph_from: M3Palette,
    pal_morph_start: f64,
    pal_morphing: bool,
    view_anim_start: f64,
    last_visuals_applied: Option<M3Palette>,

    // Search / URL input
    search_query: String,
    last_search_label: String,
    search_results: Vec<Track>,
    search_gen: u64,
    is_searching: bool,
    search_rx: Option<Receiver<SearchOutcome>>,
    discover_mode: DiscoverMode,
    playlist_results: Vec<PlaylistSearchResult>,
    last_playlist_query: String,
    playlist_search_gen: u64,
    is_searching_playlists: bool,
    playlist_search_rx: Option<Receiver<(u64, String, Result<Vec<PlaylistSearchResult>, String>)>>,
    profile_results: Vec<ProfileSearchResult>,
    last_profile_query: String,
    profile_search_gen: u64,
    is_searching_profiles: bool,
    profile_search_rx: Option<Receiver<(u64, String, Result<Vec<ProfileSearchResult>, String>)>>,
    opened_profile: Option<OpenedProfile>,
    profile_load_gen: u64,
    profile_load_rx:
        Option<Receiver<(u64, Result<(Vec<Track>, Vec<PlaylistSearchResult>), String>)>>,
    opened_remote_playlist: Option<OpenedRemotePlaylist>,
    remote_pl_gen: u64,
    remote_pl_rx: Option<Receiver<(u64, Result<(Vec<Track>, Option<u32>), String>)>>,
    remote_pl_more_gen: u64,
    remote_pl_more_rx:
        Option<Receiver<(u64, String, usize, Result<(Vec<Track>, Option<u32>), String>)>>,
    play_context_remote_url: Option<String>,
    play_context_remote_next_start: usize,
    play_context_remote_total: Option<u32>,
    play_context_remote_exhausted: bool,
    play_context_loading_more: bool,
    play_context_play_on_load: bool,
    is_loading_more: bool,
    load_more_gen: u64,
    load_more_rx: Option<Receiver<(u64, bool, Result<Vec<Track>, String>)>>,
    focus_search_next: bool,

    // For You personal recommendations
    for_you_feed: ForYouFeed,
    for_you_gen: u64,
    is_fetching_for_you: bool,
    for_you_error: Option<String>,
    for_you_rx: Option<Receiver<(u64, Result<ForYouFeed, String>)>>,
    for_you_page: usize,
    for_you_loading_more: bool,
    for_you_more_gen: u64,
    for_you_more_rx: Option<Receiver<(u64, Result<Vec<Track>, String>)>>,
    selected_for_you_mix: Option<usize>,
    for_you_filter: ForYouFilter,

    // Stream URL resolution & video state
    resolve_gen: u64,
    is_resolving: bool,
    resolve_rx: Option<Receiver<ResolveOutcome>>,
    pending_track: Option<Track>,
    pending_video_mode: VideoMode,
    pending_start_pos: Option<f64>,
    last_good_position: f64,
    retried_current: bool,
    last_error_track: Option<(Track, VideoMode)>,
    video_mode: VideoMode,
    video_expanded: bool,

    // Queue & playback
    queue: Vec<Track>,
    current_queue_index: Option<usize>,
    play_context: Vec<Track>,
    play_context_index: Option<usize>,
    play_context_name: Option<String>,
    context_shuffle_history: Vec<usize>,
    shuffle_history: Vec<usize>,
    play_history: Vec<Track>,
    current_from_autoplay: bool,
    track_completed_recorded: bool,
    rng_state: u64,

    // Autoplay / Radio Wave
    autoplay_history: VecDeque<String>,
    autoplay_history_titles: VecDeque<String>,
    autoplay_pool: VecDeque<Track>,
    autoplay_seed_id: Option<String>,
    radio_seed_track: Option<Track>,
    radio_seed_title: Option<String>,
    autoplay_gen: u64,
    is_fetching_autoplay: bool,
    play_autoplay_when_ready: bool,
    autoplay_rx: Option<Receiver<(u64, Result<Vec<Track>, String>)>>,

    player_status: PlayerStatus,
    volume: u8,
    pre_mute_volume: u8,
    fade_in_start: Option<f64>,
    last_faded_vol: Option<u8>,
    last_prefetched_key: Option<(String, bool)>,
    is_seeking: bool,
    seek_draft: f64,
    last_mpv_error: Option<String>,
    volume_dirty: bool,

    // Navigation & library UI + 120Hz clamped-dt animation state
    nav_view: NavView,
    now_playing_open: bool,
    last_frame_instant: Instant,
    np_anim_p: f32,
    np_t: f32,
    fx_drawer_open: bool,
    fx_drawer_p: f32,
    fx_drawer_t: f32,
    fx_toggle_clicked_this_frame: bool,
    view_anim_p: f32,
    src_slide_x: f32,
    fy_filter_slide: f32,
    bg_parallax_x: f32,
    bg_parallax_y: f32,
    bg_phase: f32,
    bg_bass: f32,
    rail_bar_y: Option<f32>,
    rail_bar_target_y: f32,
    wf_track_id: String,
    wf_bars: [f32; 72],
    wf_target: [f32; 72],
    audio_fx: AudioFxConfig,
    np_corner_tint: Color32,
    adaptive_seed: Option<Color32>,
    np_fullscreen_mode: bool,
    visualizer: AudioVisualizer,
    vis_bars: [f32; 28],
    vis_peaks: [f32; 28],
    vis_last_t: f64,
    last_trim_time: f64,
    creating_playlist: bool,
    focus_new_playlist: bool,
    focus_proxy_next: bool,
    new_playlist_name: String,
    picker_track: Option<Track>,
    picker_new_playlist: String,
    pending_delete: Option<ConfirmDelete>,

    // Status & first-run downloader
    status_text: String,
    error_text: Option<String>,
    detected_proxy: Option<String>,
    proxy_source: &'static str,
    tools_ready: bool,
    is_downloading: bool,
    download_progress: Option<DownloadProgress>,
    download_rx: Option<Receiver<DownloadEvent>>,
    deno_installing: bool,
    deno_progress: Option<DownloadProgress>,
    deno_rx: Option<Receiver<DenoInstallEvent>>,
    js_runtime_label: String,
    ytdlp_version: String,
    ytdlp_latest_version: Option<String>,
    ytdlp_checking_update: bool,
    ytdlp_updating: bool,
    ytdlp_update_status: Option<String>,
    ytdlp_update_rx: Option<Receiver<YtDlpUpdateEvent>>,
    kuro_latest_version: Option<String>,
    kuro_update_available: bool,
    kuro_checking_update: bool,
    kuro_updating: bool,
    kuro_update_status: Option<String>,
    kuro_update_rx: Option<Receiver<KuroUpdateEvent>>,
    library_search: String,
    wifi_sync_server: Option<storage::WifiSyncServer>,
    wifi_sync_rx: Option<Receiver<Library>>,
    sync_notice: Option<String>,
    sync_replace_mode: bool,
    show_banned_tracks: bool,
    settings_tab: Option<SettingsTab>,
    account_prefs: storage::AccountPrefs,
    sc_token_draft: String,
    accounts_syncing: bool,
    accounts_sync_status: Option<String>,
    accounts_sync_rx: Option<Receiver<ytdlp::AccountSyncResult>>,

    // Offline track downloads & local folder
    track_dl_rx: Option<Receiver<TrackDownloadEvent>>,
    active_download: Option<(Track, f32)>,
    active_dl_cancel: Option<Arc<AtomicBool>>,
    active_dl_cancelling: bool,
    download_queue: VecDeque<Track>,
    downloaded_ids: HashSet<String>,
    local_tracks: Vec<Track>,
    downloads_total_bytes: u64,
}

impl KuroApp {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        let has_bold_font = load_system_fonts(&cc.egui_ctx);
        let library = storage::load_library();
        let account_prefs = storage::load_account_prefs();
        ytdlp::set_global_cookies_file(account_prefs.cookies_file.clone());
        ytdlp::set_global_sc_token(account_prefs.soundcloud_token.clone());
        let sc_token_draft = account_prefs.soundcloud_token.clone().unwrap_or_default();
        let pal = M3Palette::for_library(&library.theme_preset, library.custom_accent);
        apply_m3_visuals(&cc.egui_ctx, &pal);

        let initial_vol = library.volume.min(100);
        let (initial_proxy, proxy_source) = ytdlp::resolve_effective_proxy(
            library.auto_proxy,
            library.proxy_enabled,
            &library.proxy_url,
        );
        ytdlp::set_global_proxy(initial_proxy.clone());
        let mut mpv = MpvController::new();
        mpv.set_proxy(initial_proxy.clone());
        mpv.set_loudness_normalize(library.loudness_normalize);
        let _ = mpv.set_volume(initial_vol);
        let player_status = mpv.status().clone();
        let tools_ready = downloader::tools_available();

        let cached_for_you = storage::load_for_you_cache();
        let initial_for_you = cached_for_you.unwrap_or(ForYouFeed {
            seed_titles: Vec::new(),
            tracks: Vec::new(),
            mixes: Vec::new(),
            quick_picks: Vec::new(),
        });
        let seed = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0x9E37_79B9_7F4A_7C15)
            ^ (std::process::id() as u64).wrapping_mul(0xBF58_476D_1CE4_E5B9);

        let init_src_x = match library.search_source {
            SearchSource::All => 0.0,
            SearchSource::YouTube => 1.0,
            SearchSource::SoundCloud => 2.0,
        };
        let init_wf = generate_waveform("kuro_init_wave");
        let icons = Arc::new(std::sync::Mutex::new(CarbonIcons::new()));
        cc.egui_ctx
            .data_mut(|d| d.insert_temp(Id::new("kuro_carbon_store"), Arc::clone(&icons)));

        let mut app = Self {
            mpv,
            embed_host: None,
            library,
            thumbnails: ThumbnailCache::new(),
            _icons: CarbonIcons::new(),
            thumb_appear: HashMap::new(),
            has_bold_font,
            pal,
            target_pal: pal,
            pal_morph_from: pal,
            pal_morph_start: 0.0,
            pal_morphing: false,
            view_anim_start: -10.0,
            last_visuals_applied: Some(pal),
            search_query: String::new(),
            last_search_label: String::new(),
            search_results: Vec::new(),
            search_gen: 0,
            is_searching: false,
            search_rx: None,
            discover_mode: DiscoverMode::Tracks,
            playlist_results: Vec::new(),
            last_playlist_query: String::new(),
            playlist_search_gen: 0,
            is_searching_playlists: false,
            playlist_search_rx: None,
            profile_results: Vec::new(),
            last_profile_query: String::new(),
            profile_search_gen: 0,
            is_searching_profiles: false,
            profile_search_rx: None,
            opened_profile: None,
            profile_load_gen: 0,
            profile_load_rx: None,
            opened_remote_playlist: None,
            remote_pl_gen: 0,
            remote_pl_rx: None,
            remote_pl_more_gen: 0,
            remote_pl_more_rx: None,
            play_context_remote_url: None,
            play_context_remote_next_start: 1,
            play_context_remote_total: None,
            play_context_remote_exhausted: false,
            play_context_loading_more: false,
            play_context_play_on_load: false,
            is_loading_more: false,
            load_more_gen: 0,
            load_more_rx: None,
            focus_search_next: false,
            for_you_feed: initial_for_you,
            for_you_gen: 0,
            is_fetching_for_you: false,
            for_you_error: None,
            for_you_rx: None,
            for_you_page: 0,
            for_you_loading_more: false,
            for_you_more_gen: 0,
            for_you_more_rx: None,
            selected_for_you_mix: None,
            for_you_filter: ForYouFilter::All,
            resolve_gen: 0,
            is_resolving: false,
            resolve_rx: None,
            pending_track: None,
            pending_video_mode: VideoMode::Off,
            pending_start_pos: None,
            last_good_position: 0.0,
            retried_current: false,
            last_error_track: None,
            video_mode: VideoMode::Off,
            video_expanded: true,
            queue: Vec::new(),
            current_queue_index: None,
            play_context: Vec::new(),
            play_context_index: None,
            play_context_name: None,
            context_shuffle_history: Vec::new(),
            shuffle_history: Vec::new(),
            play_history: Vec::new(),
            current_from_autoplay: false,
            track_completed_recorded: false,
            rng_state: seed.max(1),
            autoplay_history: VecDeque::new(),
            autoplay_history_titles: VecDeque::new(),
            autoplay_pool: VecDeque::new(),
            autoplay_seed_id: None,
            radio_seed_track: None,
            radio_seed_title: None,
            autoplay_gen: 0,
            is_fetching_autoplay: false,
            play_autoplay_when_ready: false,
            autoplay_rx: None,
            player_status,
            volume: initial_vol,
            pre_mute_volume: initial_vol.max(50),
            fade_in_start: None,
            last_faded_vol: None,
            last_prefetched_key: None,
            is_seeking: false,
            seek_draft: 0.0,
            last_mpv_error: None,
            volume_dirty: false,
            nav_view: NavView::Search,
            now_playing_open: false,
            last_frame_instant: Instant::now(),
            np_anim_p: 0.0,
            np_t: 0.0,
            fx_drawer_open: false,
            fx_drawer_p: 0.0,
            fx_drawer_t: 0.0,
            fx_toggle_clicked_this_frame: false,
            view_anim_p: 1.0,
            src_slide_x: init_src_x,
            fy_filter_slide: 0.0,
            bg_parallax_x: 0.0,
            bg_parallax_y: 0.0,
            bg_phase: 0.0,
            bg_bass: 0.0,
            rail_bar_y: None,
            rail_bar_target_y: 0.0,
            wf_track_id: String::new(),
            wf_bars: init_wf,
            wf_target: init_wf,
            audio_fx: AudioFxConfig::normal(),
            np_corner_tint: OLED_BLACK,
            adaptive_seed: None,
            np_fullscreen_mode: false,
            visualizer: AudioVisualizer::start(),
            vis_bars: [0.0; 28],
            vis_peaks: [0.0; 28],
            vis_last_t: 0.0,
            last_trim_time: -10.0,
            creating_playlist: false,
            focus_new_playlist: false,
            focus_proxy_next: false,
            new_playlist_name: String::new(),
            picker_track: None,
            picker_new_playlist: String::new(),
            pending_delete: None,
            status_text: if tools_ready {
                "Ready".to_string()
            } else {
                "Downloading tools...".to_string()
            },
            error_text: None,
            detected_proxy: initial_proxy,
            proxy_source,
            tools_ready,
            is_downloading: false,
            download_progress: None,
            download_rx: None,
            deno_installing: false,
            deno_progress: None,
            deno_rx: None,
            js_runtime_label: downloader::js_runtime_status(),
            ytdlp_version: "checking...".to_string(),
            ytdlp_latest_version: None,
            ytdlp_checking_update: false,
            ytdlp_updating: false,
            ytdlp_update_status: None,
            ytdlp_update_rx: None,
            kuro_latest_version: None,
            kuro_update_available: false,
            kuro_checking_update: false,
            kuro_updating: false,
            kuro_update_status: None,
            kuro_update_rx: None,
            library_search: String::new(),
            wifi_sync_server: None,
            wifi_sync_rx: None,
            sync_notice: None,
            sync_replace_mode: false,
            show_banned_tracks: false,
            settings_tab: None,
            account_prefs,
            sc_token_draft,
            accounts_syncing: false,
            accounts_sync_status: None,
            accounts_sync_rx: None,
            track_dl_rx: None,
            active_download: None,
            active_dl_cancel: None,
            active_dl_cancelling: false,
            download_queue: VecDeque::new(),
            downloaded_ids: HashSet::new(),
            local_tracks: Vec::new(),
            downloads_total_bytes: 0,
        };

        app.refresh_local_downloads();
        app.start_ytdlp_check(true);
        app.start_kuro_update_check(true);
        if app.account_prefs.auto_sync_accounts {
            app.start_accounts_sync(true);
        }

        if !tools_ready {
            app.start_tool_download();
        } else {
            app.nav_view = NavView::ForYou;
            // Instant cached UI is already populated; quietly refresh in background.
            app.refresh_for_you();
        }
        trim_working_set();

        app
    }

    fn maybe_trim_ram(&mut self, now: f64) {
        if now - self.last_trim_time >= 5.0 {
            self.last_trim_time = now;
            trim_working_set();
        }
    }

    fn set_nav(&mut self, next: NavView, now: f64) {
        if self.now_playing_open {
            self.set_now_playing_open(false, now);
        }
        if self.nav_view != next {
            self.nav_view = next;
            self.view_anim_start = now;
            self.view_anim_p = 0.0;
            self.last_frame_instant = Instant::now();
            self.maybe_trim_ram(now);
        }
    }

    fn set_now_playing_open(&mut self, open: bool, now: f64) {
        if self.now_playing_open == open {
            return;
        }
        self.now_playing_open = open;
        self.last_frame_instant = Instant::now();
        if open {
            self.hide_embed_host();
        } else {
            self.view_anim_start = now;
            self.view_anim_p = 0.0;
        }
    }

    fn toggle_now_playing(&mut self, now: f64) {
        self.set_now_playing_open(!self.now_playing_open, now);
    }

    fn toggle_fx_drawer(&mut self) {
        self.fx_drawer_open = !self.fx_drawer_open;
        self.fx_toggle_clicked_this_frame = true;
        self.last_frame_instant = Instant::now();
    }

    fn apply_audio_fx(&mut self, fx: AudioFxConfig) {
        if self.audio_fx != fx {
            self.audio_fx = fx.clone();
            self.mpv.set_audio_fx(fx);
            self.status_text = if self.audio_fx.is_active() {
                format!("FX: {} ({:.2}x)", self.audio_fx.label(), self.audio_fx.speed)
            } else {
                "FX: Normal".to_string()
            };
        }
    }

    /// 120Hz silky animation engine with strictly clamped dt (max 16ms) so waking
    /// from 300ms idle NEVER skips frames or teleports an animation.
    fn update_ui_animations(&mut self, now: f64) -> bool {
        let now_inst = Instant::now();
        let raw_dt = now_inst.duration_since(self.last_frame_instant).as_secs_f32();
        self.last_frame_instant = now_inst;
        let dt = raw_dt.clamp(0.004, 0.016);
        let anim_on = self.library.animations_enabled;
        let mut moving = false;

        // 1. Now Playing solid sheet slide (0.32s ease_out_quint open / 0.26s ease_in_out_cubic close)
        let np_goal = if self.now_playing_open { 1.0 } else { 0.0 };
        if !anim_on {
            self.np_anim_p = np_goal;
            self.np_t = np_goal;
        } else if (self.np_anim_p - np_goal).abs() > 0.001 {
            let dur = if self.now_playing_open { 0.32 } else { 0.26 };
            let step = (dt / dur).min(0.07);
            if self.now_playing_open {
                self.np_anim_p = (self.np_anim_p + step).min(1.0);
                self.np_t = 1.0 - (1.0 - self.np_anim_p).powi(5);
            } else {
                self.np_anim_p = (self.np_anim_p - step).max(0.0);
                let p = self.np_anim_p;
                self.np_t = if p < 0.5 {
                    4.0 * p * p * p
                } else {
                    1.0 - (-2.0 * p + 2.0).powi(3) * 0.5
                };
            }
            if (self.np_anim_p - np_goal).abs() <= 0.001 {
                self.np_anim_p = np_goal;
                self.np_t = np_goal;
            } else {
                moving = true;
            }
        } else {
            self.np_anim_p = np_goal;
            self.np_t = np_goal;
        }

        // 2. AUDIO FX slide-out drawer (0.20s ease_out_quint open / 0.18s close)
        let fx_goal = if self.fx_drawer_open { 1.0 } else { 0.0 };
        if !anim_on {
            self.fx_drawer_p = fx_goal;
            self.fx_drawer_t = fx_goal;
        } else if (self.fx_drawer_p - fx_goal).abs() > 0.001 {
            let dur = if self.fx_drawer_open { 0.20 } else { 0.18 };
            let step = (dt / dur).min(0.09);
            if self.fx_drawer_open {
                self.fx_drawer_p = (self.fx_drawer_p + step).min(1.0);
                self.fx_drawer_t = 1.0 - (1.0 - self.fx_drawer_p).powi(5);
            } else {
                self.fx_drawer_p = (self.fx_drawer_p - step).max(0.0);
                let p = self.fx_drawer_p;
                self.fx_drawer_t = 1.0 - (1.0 - p).powi(3);
            }
            if (self.fx_drawer_p - fx_goal).abs() <= 0.001 {
                self.fx_drawer_p = fx_goal;
                self.fx_drawer_t = fx_goal;
            } else {
                moving = true;
            }
        } else {
            self.fx_drawer_p = fx_goal;
            self.fx_drawer_t = fx_goal;
        }

        // 3. View / Mix transition (0.24s ease_out_quint)
        if !anim_on {
            self.view_anim_p = 1.0;
        } else if self.view_anim_p < 0.999 {
            self.view_anim_p = (self.view_anim_p + (dt / 0.24).min(0.08)).min(1.0);
            if self.view_anim_p < 0.999 {
                moving = true;
            } else {
                self.view_anim_p = 1.0;
            }
        }

        // 4. Sliding horizontal indicators (ALL|YT|SC, For You filters)
        let exp_k = 1.0 - (-18.0 * dt).exp();

        let src_target = match self.library.search_source {
            SearchSource::All => 0.0,
            SearchSource::YouTube => 1.0,
            SearchSource::SoundCloud => 2.0,
        };
        if !anim_on || (self.src_slide_x - src_target).abs() <= 0.002 {
            self.src_slide_x = src_target;
        } else {
            self.src_slide_x += (src_target - self.src_slide_x) * exp_k;
            moving = true;
        }

        let fy_target = match self.for_you_filter {
            ForYouFilter::All => 0.0,
            ForYouFilter::Discovery => 1.0,
            ForYouFilter::Short => 2.0,
            ForYouFilter::Long => 3.0,
            ForYouFilter::Fresh => 4.0,
        };
        if !anim_on || (self.fy_filter_slide - fy_target).abs() <= 0.002 {
            self.fy_filter_slide = fy_target;
        } else {
            self.fy_filter_slide += (fy_target - self.fy_filter_slide) * exp_k;
            moving = true;
        }

        // 4. Left rail active red bar smooth vertical glide
        if let Some(cur_y) = self.rail_bar_y {
            if !anim_on || (cur_y - self.rail_bar_target_y).abs() <= 0.25 {
                self.rail_bar_y = Some(self.rail_bar_target_y);
            } else {
                self.rail_bar_y = Some(cur_y + (self.rail_bar_target_y - cur_y) * exp_k);
                moving = true;
            }
        }

        // 5. Subtle TE/Nothing schematic background parallax per section
        let (px_target, py_target) = match self.nav_view {
            NavView::ForYou => (0.0, 0.0),
            NavView::Search => (18.0, -10.0),
            NavView::Queue => (-16.0, 14.0),
            NavView::Favorites => (14.0, 18.0),
            NavView::Downloads => (-18.0, -12.0),
            NavView::Playlists => (22.0, 8.0),
            NavView::Profiles => (18.0, -14.0),
            NavView::Playlist(_) => (26.0, 16.0),
            NavView::Settings => (-20.0, 20.0),
        };
        let para_k = 1.0 - (-10.0 * dt).exp();
        if !anim_on
            || ((self.bg_parallax_x - px_target).abs() <= 0.15
                && (self.bg_parallax_y - py_target).abs() <= 0.15)
        {
            self.bg_parallax_x = px_target;
            self.bg_parallax_y = py_target;
        } else {
            self.bg_parallax_x += (px_target - self.bg_parallax_x) * para_k;
            self.bg_parallax_y += (py_target - self.bg_parallax_y) * para_k;
            moving = true;
        }

        // 6. Smooth 72-bar Waveform Seekbar morphing on track switch + subtle dark cover tint
        let active_track = self
            .pending_track
            .as_ref()
            .or(self.player_status.current_track.as_ref());
        let active_id = active_track.map(|t| t.id.as_str()).unwrap_or("");
        if active_id != self.wf_track_id {
            self.wf_track_id = active_id.to_string();
            self.wf_target = generate_waveform(if active_id.is_empty() {
                "kuro_idle_wave"
            } else {
                active_id
            });
        }
        let wf_k = 1.0 - (-14.0 * dt).exp();
        let mut wf_moving = false;
        for i in 0..72 {
            let diff = self.wf_target[i] - self.wf_bars[i];
            if !anim_on || diff.abs() <= 0.004 {
                self.wf_bars[i] = self.wf_target[i];
            } else {
                self.wf_bars[i] += diff * wf_k;
                wf_moving = true;
            }
        }
        if wf_moving {
            moving = true;
        }

        // Living Nothing schematic phase: advances ONLY while actively playing, animations on, not Eco Mode, and visualizer enabled (0% idle CPU on pause/eco)
        if anim_on
            && !self.library.eco_mode
            && self.library.visualizer_enabled
            && self.player_status.playing
            && !self.player_status.paused
        {
            let phase_dt = raw_dt.clamp(0.001, 0.020);
            self.bg_phase += phase_dt;
            if self.bg_phase > 100_000.0 {
                self.bg_phase -= 100_000.0;
            }
        }

        // Ensure hires cover is fetched when Adaptive theme is active (single 512px slot, 0 extra RAM)
        if normalize_preset(&self.library.theme_preset) == "adaptive" {
            if let Some(track) = active_track {
                if !is_local_track(track) {
                    let t_url = track.thumb_url();
                    if !t_url.is_empty() {
                        self.thumbnails.request_hires(&track.id, &t_url);
                    }
                }
            }
        }

        // Subtle atmospheric cover glow color from active hires cover (rendered dim alpha 6..10 orbiting in Now Playing)
        let hires_color = active_track.and_then(|t| self.thumbnails.get_hires_color(&t.id));
        let tint_target = hires_color.unwrap_or(Color32::from_rgb(36, 38, 44));
        if !anim_on || self.np_corner_tint == tint_target {
            self.np_corner_tint = tint_target;
        } else {
            let next_c = lerp_c(self.np_corner_tint, tint_target, (dt * 6.0).min(1.0));
            if next_c != self.np_corner_tint {
                self.np_corner_tint = next_c;
                moving = true;
            } else {
                self.np_corner_tint = tint_target;
            }
        }

        if normalize_preset(&self.library.theme_preset) == "adaptive"
            && hires_color != self.adaptive_seed
        {
            self.adaptive_seed = hires_color;
            let next = M3Palette::for_library_with_cover(
                &self.library.theme_preset,
                self.library.custom_accent,
                self.adaptive_seed,
            );
            if next != self.target_pal {
                self.target_pal = next;
                if !anim_on {
                    self.pal = next;
                    self.pal_morph_from = next;
                    self.pal_morphing = false;
                } else {
                    self.pal_morph_from = self.pal;
                    self.pal_morph_start = now;
                    self.pal_morphing = true;
                    moving = true;
                }
            }
        }

        moving
    }

    fn apply_theme_target(&mut self, ctx: &egui::Context, save: bool) {
        let next = M3Palette::for_library_with_cover(
            &self.library.theme_preset,
            self.library.custom_accent,
            self.adaptive_seed,
        );
        self.target_pal = next;
        if !self.library.animations_enabled {
            self.pal = next;
            self.pal_morph_from = next;
            self.pal_morphing = false;
            apply_m3_visuals(ctx, &self.pal);
            self.last_visuals_applied = Some(self.pal);
        } else if !self.pal.approx_eq(&next) {
            self.pal_morph_from = self.pal;
            self.pal_morph_start = ctx.input(|i| i.time);
            self.pal_morphing = true;
            let immediate = M3Palette::lerp(self.pal_morph_from, self.target_pal, 0.25);
            self.pal = immediate;
            apply_m3_visuals(ctx, &self.pal);
            self.last_visuals_applied = Some(self.pal);
        } else {
            self.pal = next;
            self.pal_morphing = false;
            apply_m3_visuals(ctx, &self.pal);
            self.last_visuals_applied = Some(self.pal);
        }
        ctx.request_repaint();
        if save {
            self.save_lib();
        }
    }

    fn update_theme_morph(&mut self, ctx: &egui::Context) {
        if self.pal_morphing {
            if !self.library.animations_enabled {
                self.pal = self.target_pal;
                self.pal_morphing = false;
            } else {
                let now = ctx.input(|i| i.time);
                let t = ((now - self.pal_morph_start) as f32 / 0.22).clamp(0.0, 1.0);
                let eased = 1.0 - (1.0 - t).powi(3);
                if t >= 1.0 {
                    self.pal = self.target_pal;
                    self.pal_morphing = false;
                } else {
                    self.pal = M3Palette::lerp(self.pal_morph_from, self.target_pal, eased);
                }
            }
        }
        if self.last_visuals_applied != Some(self.pal) {
            apply_m3_visuals(ctx, &self.pal);
            self.last_visuals_applied = Some(self.pal);
        }
    }

    fn update_visualizer(&mut self, now: f64) {
        if !self.library.visualizer_enabled {
            self.visualizer.set_active(false);
            self.vis_bars = [0.0; 28];
            self.vis_peaks = [0.0; 28];
            self.bg_bass = 0.0;
            self.vis_last_t = now;
            return;
        }

        let dt = if self.vis_last_t <= 0.0 {
            0.033
        } else {
            (now - self.vis_last_t).clamp(0.001, 0.12) as f32
        };
        self.vis_last_t = now;

        let active = self.player_status.playing
            && !self.player_status.paused
            && !self.is_resolving
            && !self.player_status.buffering;

        self.visualizer.set_active(active);

        if active && self.visualizer.is_live() {
            let live = self.visualizer.bands();
            for i in 0..28 {
                let target = live[i].clamp(0.0, 1.0);
                if target > self.vis_bars[i] {
                    self.vis_bars[i] =
                        self.vis_bars[i] + (target - self.vis_bars[i]) * (dt * 32.0).min(1.0);
                } else {
                    self.vis_bars[i] =
                        self.vis_bars[i] + (target - self.vis_bars[i]) * (dt * 14.0).min(1.0);
                }
                if self.vis_bars[i] >= self.vis_peaks[i] {
                    self.vis_peaks[i] = self.vis_bars[i];
                } else {
                    self.vis_peaks[i] = (self.vis_peaks[i] - dt * 0.72).max(self.vis_bars[i]);
                }
            }
        } else if active {
            // Gentle fallback only if WASAPI loopback is unavailable on the host device
            let t = now as f32;
            let pos_phase = (self.player_status.position as f32) * 0.7;
            let beat = ((t * 4.4 + pos_phase).sin() * 0.5 + 0.5).powf(1.6);
            let sub_beat = ((t * 2.15 + pos_phase * 0.5).sin() * 0.5 + 0.5).powf(1.3);

            for i in 0..28 {
                let f = i as f32 / 27.0;
                let band_shape = 0.88 - (f - 0.24).abs() * 0.65;
                let w1 = (t * (5.2 + f * 7.4) + i as f32 * 0.85 + pos_phase).sin() * 0.5 + 0.5;
                let w2 = (t * (3.1 + f * 4.9) - i as f32 * 1.37).cos() * 0.5 + 0.5;
                let w3 = (t * (8.8 - f * 3.1) + i as f32 * 2.11).sin() * 0.5 + 0.5;
                let raw = (w1 * 0.45 + w2 * 0.35 + w3 * 0.20)
                    * (0.55 + 0.30 * beat + 0.22 * sub_beat)
                    * band_shape;
                let target = raw.clamp(0.08, 1.0);
                if target > self.vis_bars[i] {
                    self.vis_bars[i] =
                        self.vis_bars[i] + (target - self.vis_bars[i]) * (dt * 24.0).min(1.0);
                } else {
                    self.vis_bars[i] =
                        self.vis_bars[i] + (target - self.vis_bars[i]) * (dt * 11.0).min(1.0);
                }
                if self.vis_bars[i] >= self.vis_peaks[i] {
                    self.vis_peaks[i] = self.vis_bars[i];
                } else {
                    self.vis_peaks[i] = (self.vis_peaks[i] - dt * 0.75).max(self.vis_bars[i]);
                }
            }
        } else {
            for i in 0..28 {
                self.vis_bars[i] = (self.vis_bars[i] - dt * 2.8).max(0.0);
                self.vis_peaks[i] = (self.vis_peaks[i] - dt * 1.5).max(self.vis_bars[i]);
            }
        }

        // Real WASAPI bass envelope from first 4 low-frequency bands (smoothly decays to 0 on pause)
        let raw_bass =
            (self.vis_bars[0] + self.vis_bars[1] + self.vis_bars[2] + self.vis_bars[3]) * 0.25;
        let bass_target = if active {
            raw_bass.clamp(0.0, 1.0)
        } else {
            0.0
        };
        let bass_k = if bass_target > self.bg_bass {
            (dt * 18.0).min(1.0)
        } else {
            (dt * 8.0).min(1.0)
        };
        self.bg_bass += (bass_target - self.bg_bass) * bass_k;
        if !active && self.bg_bass < 0.002 {
            self.bg_bass = 0.0;
        }
    }

    fn ensure_embed_host(&mut self) -> Option<isize> {
        if self.embed_host.is_none() {
            if let Some(hwnd) = mpv::find_app_hwnd() {
                if let Ok(host) = EmbedHost::new(hwnd) {
                    self.mpv.set_embed_wid(Some(host.hwnd()));
                    self.embed_host = Some(host);
                }
            }
        }
        self.embed_host.as_ref().map(|h| h.hwnd())
    }

    fn hide_embed_host(&mut self) {
        if let Some(host) = &mut self.embed_host {
            host.set_bounds(0, 0, 0, 0, false);
        }
    }

    fn bold_font(&self, size: f32) -> FontId {
        if self.has_bold_font {
            FontId::new(size, FontFamily::Name("semibold".into()))
        } else {
            FontId::proportional(size)
        }
    }

    fn request_thumb(&mut self, track: &Track, now: f64) {
        if is_local_track(track) {
            return;
        }
        let t_url = track.thumb_url();
        if t_url.is_empty() {
            return;
        }
        if self.thumbnails.get(&track.id).is_some() {
            self.thumb_appear.entry(track.id.clone()).or_insert(now);
        } else {
            self.thumbnails.request(&track.id, &t_url);
        }
    }

    fn thumb_alpha(&self, track_id: &str, now: f64) -> f32 {
        if !self.library.animations_enabled {
            return 1.0;
        }
        match self.thumb_appear.get(track_id) {
            Some(&t0) => ((now - t0) as f32 / 0.22).clamp(0.0, 1.0),
            None => 1.0,
        }
    }

    fn build_for_you_seeds(&self) -> Vec<Track> {
        let mut seeds = Vec::new();
        seeds.extend(self.library.favorites.iter().cloned());
        seeds.extend(self.library.downloads.iter().cloned());
        for pl in &self.library.playlists {
            seeds.extend(pl.tracks.iter().cloned());
        }
        if seeds.is_empty() {
            seeds.extend(self.local_tracks.iter().cloned());
        }
        seeds
    }

    fn refresh_for_you(&mut self) {
        if !self.tools_ready {
            return;
        }
        self.selected_for_you_mix = None;
        let seed_pool = self.build_for_you_seeds();

        let mut exclude_ids: Vec<String> = self.autoplay_history.iter().cloned().collect();
        let mut exclude_titles: Vec<String> =
            self.autoplay_history_titles.iter().cloned().collect();
        for t in self
            .library
            .favorites
            .iter()
            .chain(self.library.downloads.iter())
            .chain(self.local_tracks.iter())
        {
            if !exclude_ids.contains(&t.id) {
                exclude_ids.push(t.id.clone());
            }
            if !t.title.trim().is_empty() && !exclude_titles.contains(&t.title) {
                exclude_titles.push(t.title.clone());
            }
        }

        self.for_you_gen = self.for_you_gen.wrapping_add(1);
        self.for_you_page = 0;
        self.for_you_loading_more = false;
        self.for_you_more_rx = None;
        let gen = self.for_you_gen;
        self.is_fetching_for_you = true;
        self.for_you_error = None;
        let taste = self.taste_with_session(None);
        let cookies = self.library.cookies_browser.clone();
        let (tx, rx) = mpsc::channel();
        self.for_you_rx = Some(rx);

        thread::spawn(move || {
            let res = ytdlp::fetch_for_you_recommendations_with_taste(
                &seed_pool,
                &exclude_ids,
                &exclude_titles,
                Some(&taste),
                cookies.as_deref(),
            );
            let _ = tx.send((gen, res));
        });
    }

    fn load_more_for_you(&mut self) {
        if !self.tools_ready || self.for_you_loading_more || self.is_fetching_for_you {
            return;
        }
        let mut seed_pool: Vec<Track> = Vec::new();
        if let Some(cur) = self
            .pending_track
            .as_ref()
            .or(self.player_status.current_track.as_ref())
        {
            if !is_local_track(cur) {
                seed_pool.push(cur.clone());
            }
        }
        for t in self
            .library
            .favorites
            .iter()
            .chain(self.play_history.iter().rev())
            .chain(self.for_you_feed.quick_picks.iter())
            .chain(self.library.downloads.iter())
        {
            if !is_local_track(t) && !seed_pool.iter().any(|s| s.id == t.id) {
                seed_pool.push(t.clone());
                if seed_pool.len() >= 24 {
                    break;
                }
            }
        }

        let mut exclude_ids: Vec<String> = self.autoplay_history.iter().cloned().collect();
        let mut exclude_titles: Vec<String> =
            self.autoplay_history_titles.iter().cloned().collect();
        for t in self
            .for_you_feed
            .quick_picks
            .iter()
            .chain(self.for_you_feed.tracks.iter())
            .chain(self.for_you_feed.mixes.iter().flat_map(|m| m.tracks.iter()))
        {
            if !exclude_ids.contains(&t.id) {
                exclude_ids.push(t.id.clone());
            }
            if !t.title.trim().is_empty() && !exclude_titles.contains(&t.title) {
                exclude_titles.push(t.title.clone());
            }
        }

        self.for_you_page += 1;
        let page = self.for_you_page;
        self.for_you_more_gen = self.for_you_more_gen.wrapping_add(1);
        let gen = self.for_you_more_gen;
        self.for_you_loading_more = true;
        let taste = self.taste_with_session(None);
        let cookies = self.library.cookies_browser.clone();
        let (tx, rx) = mpsc::channel();
        self.for_you_more_rx = Some(rx);

        thread::spawn(move || {
            let res = ytdlp::fetch_more_for_you_picks(
                &seed_pool,
                &exclude_ids,
                &exclude_titles,
                page,
                Some(&taste),
                cookies.as_deref(),
            );
            let _ = tx.send((gen, res));
        });
    }

    fn load_more_search(&mut self) {
        let query = self.last_search_label.trim().to_string();
        if query.is_empty() || ytdlp::is_url(&query) || self.is_loading_more || !self.tools_ready {
            return;
        }
        self.load_more_gen = self.load_more_gen.wrapping_add(1);
        let gen = self.load_more_gen;
        self.is_loading_more = true;
        let source = self.library.search_source;
        let already = self.search_results.len();
        let existing_ids: Vec<String> = self.search_results.iter().map(|t| t.id.clone()).collect();
        let disliked = self.library.disliked_ids.clone();
        let cookies = self.library.cookies_browser.clone();
        let (tx, rx) = mpsc::channel();
        self.load_more_rx = Some(rx);

        thread::spawn(move || {
            let res = ytdlp::search_tracks_more(
                &query,
                source,
                already,
                &existing_ids,
                &disliked,
                cookies.as_deref(),
            );
            let _ = tx.send((gen, false, res));
        });
    }

    fn load_similar_search(&mut self) {
        if self.search_results.is_empty() || self.is_loading_more || !self.tools_ready {
            return;
        }
        self.load_more_gen = self.load_more_gen.wrapping_add(1);
        let gen = self.load_more_gen;
        self.is_loading_more = true;
        let seeds: Vec<Track> = self.search_results.iter().take(4).cloned().collect();
        let existing_ids: Vec<String> = self.search_results.iter().map(|t| t.id.clone()).collect();
        let existing_titles: Vec<String> =
            self.search_results.iter().map(|t| t.title.clone()).collect();
        let taste = self.taste_with_session(seeds.first());
        let cookies = self.library.cookies_browser.clone();
        let (tx, rx) = mpsc::channel();
        self.load_more_rx = Some(rx);

        thread::spawn(move || {
            let res = ytdlp::fetch_similar_tracks(
                &seeds,
                &existing_ids,
                &existing_titles,
                Some(&taste),
                cookies.as_deref(),
            );
            let _ = tx.send((gen, true, res));
        });
    }

    fn start_tool_download(&mut self) {
        if self.is_downloading {
            return;
        }
        self.is_downloading = true;
        self.error_text = None;
        self.status_text = "Downloading yt-dlp / mpv...".to_string();

        let (tx, rx) = mpsc::channel();
        self.download_rx = Some(rx);

        thread::spawn(move || {
            let tx_prog = tx.clone();
            let result = downloader::ensure_tools(move |progress| {
                let _ = tx_prog.send(DownloadEvent::Progress(progress));
            });
            let _ = tx.send(DownloadEvent::Finished(result));
        });
    }

    fn start_install_portable_deno(&mut self) {
        if self.deno_installing {
            return;
        }
        self.deno_installing = true;
        self.deno_progress = None;
        self.status_text = "Installing portable Deno...".to_string();

        let (tx, rx) = mpsc::channel();
        self.deno_rx = Some(rx);

        thread::spawn(move || {
            let tx_prog = tx.clone();
            let result = downloader::install_portable_deno(move |progress| {
                let _ = tx_prog.send(DenoInstallEvent::Progress(progress));
            });
            let _ = tx.send(DenoInstallEvent::Finished(result));
        });
    }

    fn start_ytdlp_check(&mut self, auto_update: bool) {
        if self.ytdlp_checking_update || self.ytdlp_updating {
            return;
        }
        self.ytdlp_checking_update = true;
        if !auto_update {
            self.ytdlp_update_status = Some("Checking GitHub releases...".to_string());
        }
        let proxy = self.detected_proxy.clone();
        let (tx, rx) = mpsc::channel();
        self.ytdlp_update_rx = Some(rx);
        thread::spawn(move || {
            let current = downloader::get_ytdlp_version();
            let latest = downloader::check_latest_ytdlp_version(proxy.as_deref());
            let _ = tx.send(YtDlpUpdateEvent::Checked {
                current,
                latest,
                auto_update,
            });
        });
    }

    fn start_ytdlp_update(&mut self) {
        if self.ytdlp_updating {
            return;
        }
        self.ytdlp_checking_update = false;
        self.ytdlp_updating = true;
        self.ytdlp_update_status = Some("Downloading latest yt-dlp.exe...".to_string());
        let proxy = self.detected_proxy.clone();
        let (tx, rx) = mpsc::channel();
        self.ytdlp_update_rx = Some(rx);
        thread::spawn(move || {
            let res = downloader::update_ytdlp(proxy.as_deref());
            let _ = tx.send(YtDlpUpdateEvent::Updated(res));
        });
    }

    fn submit_search_or_url(&mut self, now: f64) {
        let query = self.search_query.trim().to_string();
        if query.is_empty() {
            return;
        }
        if !self.tools_ready {
            self.error_text =
                Some("Wait for yt-dlp.exe and mpv.exe to finish downloading.".into());
            return;
        }

        let was_url = ytdlp::is_url(&query);
        self.opened_remote_playlist = None;
        self.opened_profile = None;
        if !was_url && self.discover_mode == DiscoverMode::Playlists {
            self.submit_playlist_search(&query, now);
            return;
        }
        if !was_url && self.discover_mode == DiscoverMode::Profiles {
            self.submit_profile_search(&query, now);
            return;
        }

        let search_source = self.library.search_source;
        let cookies = self.library.cookies_browser.clone();
        self.search_gen = self.search_gen.wrapping_add(1);
        let gen = self.search_gen;
        self.is_searching = true;
        self.error_text = None;
        let _ = now;
        self.status_text = if was_url {
            "Resolving URL...".to_string()
        } else {
            let src_name = match search_source {
                SearchSource::All => "all sources",
                SearchSource::YouTube => "YouTube",
                SearchSource::SoundCloud => "SoundCloud",
            };
            format!("Searching {src_name} \"{}\"...", truncate_text(&query, 18))
        };

        let (tx, rx) = mpsc::channel();
        self.search_rx = Some(rx);

        thread::spawn(move || {
            let result = ytdlp::search_or_resolve_source(&query, search_source, cookies.as_deref());
            let _ = tx.send(SearchOutcome {
                gen,
                was_url,
                query,
                result,
            });
        });
    }

    fn submit_playlist_search(&mut self, query: &str, now: f64) {
        let query = query.trim().to_string();
        if query.is_empty() {
            return;
        }
        if !self.tools_ready {
            self.error_text =
                Some("Wait for yt-dlp.exe and mpv.exe to finish downloading.".into());
            return;
        }

        let search_source = self.library.search_source;
        let cookies = self.library.cookies_browser.clone();
        self.opened_remote_playlist = None;
        self.playlist_search_gen = self.playlist_search_gen.wrapping_add(1);
        let gen = self.playlist_search_gen;
        self.is_searching_playlists = true;
        self.error_text = None;
        self.set_nav(NavView::Search, now);
        let src_name = match search_source {
            SearchSource::All => "all sources",
            SearchSource::YouTube => "YouTube",
            SearchSource::SoundCloud => "SoundCloud",
        };
        self.status_text = format!(
            "Searching {src_name} playlists \"{}\"...",
            truncate_text(&query, 18)
        );

        let (tx, rx) = mpsc::channel();
        self.playlist_search_rx = Some(rx);

        thread::spawn(move || {
            let result = ytdlp::search_playlists(&query, search_source, cookies.as_deref());
            let _ = tx.send((gen, query, result));
        });
    }

    fn submit_profile_search(&mut self, query: &str, now: f64) {
        let query = query.trim().to_string();
        if query.is_empty() {
            return;
        }
        if !self.tools_ready {
            self.error_text =
                Some("Wait for yt-dlp.exe and mpv.exe to finish downloading.".into());
            return;
        }

        let search_source = self.library.search_source;
        let cookies = self.library.cookies_browser.clone();
        self.opened_remote_playlist = None;
        self.opened_profile = None;
        self.profile_search_gen = self.profile_search_gen.wrapping_add(1);
        let gen = self.profile_search_gen;
        self.is_searching_profiles = true;
        self.error_text = None;
        self.set_nav(NavView::Search, now);
        let src_name = match search_source {
            SearchSource::All => "all sources",
            SearchSource::YouTube => "YouTube",
            SearchSource::SoundCloud => "SoundCloud",
        };
        self.status_text = format!(
            "Searching {src_name} profiles \"{}\"...",
            truncate_text(&query, 18)
        );

        let (tx, rx) = mpsc::channel();
        self.profile_search_rx = Some(rx);

        thread::spawn(move || {
            let result = ytdlp::search_profiles(&query, search_source, cookies.as_deref());
            let _ = tx.send((gen, query, result));
        });
    }

    fn open_profile(&mut self, profile: ProfileSearchResult) {
        if !self.tools_ready {
            self.error_text =
                Some("Wait for yt-dlp.exe and mpv.exe to finish downloading.".into());
            return;
        }
        let cookies = self.library.cookies_browser.clone();
        let name_short = truncate_text(&profile.name, 22);
        self.profile_load_gen = self.profile_load_gen.wrapping_add(1);
        let gen = self.profile_load_gen;
        let profile_clone = profile.clone();
        self.opened_profile = Some(OpenedProfile {
            meta: profile,
            tracks: Vec::new(),
            playlists: Vec::new(),
            sub_tab: ProfileSubTab::Tracks,
            loading: true,
            error: None,
        });
        self.status_text = format!("Loading profile \"{name_short}\"...");

        let (tx, rx) = mpsc::channel();
        self.profile_load_rx = Some(rx);

        thread::spawn(move || {
            let result = ytdlp::resolve_profile_content(&profile_clone, cookies.as_deref());
            let _ = tx.send((gen, result));
        });
    }

    fn open_remote_playlist(&mut self, pl: PlaylistSearchResult) {
        if !self.tools_ready {
            self.error_text =
                Some("Wait for yt-dlp.exe and mpv.exe to finish downloading.".into());
            return;
        }
        let cookies = self.library.cookies_browser.clone();
        let url = pl.url.clone();
        let title_short = truncate_text(&pl.title, 22);
        self.remote_pl_gen = self.remote_pl_gen.wrapping_add(1);
        let gen = self.remote_pl_gen;
        self.opened_remote_playlist = Some(OpenedRemotePlaylist {
            meta: pl,
            tracks: Vec::new(),
            loading: true,
            loading_more: false,
            exhausted: false,
            next_start_1based: 1,
            error: None,
        });
        self.status_text = format!("Loading playlist \"{title_short}\"...");

        let (tx, rx) = mpsc::channel();
        self.remote_pl_rx = Some(rx);

        thread::spawn(move || {
            let result = ytdlp::resolve_playlist_page_with_total(&url, 1, 50, cookies.as_deref())
                .or_else(|_| {
                    ytdlp::search_or_resolve_with_cookies(&url, cookies.as_deref())
                        .map(|tracks| (tracks, None))
                });
            let _ = tx.send((gen, result));
        });
    }

    fn load_more_remote_playlist(
        &mut self,
        url: String,
        start_1based: usize,
        play_when_loaded: bool,
    ) {
        if !self.tools_ready {
            return;
        }
        let already_loading = self.play_context_loading_more
            || self
                .opened_remote_playlist
                .as_ref()
                .is_some_and(|p| p.meta.url == url && p.loading_more);
        if already_loading {
            if play_when_loaded {
                self.play_context_play_on_load = true;
            }
            return;
        }
        self.remote_pl_more_gen = self.remote_pl_more_gen.wrapping_add(1);
        let gen = self.remote_pl_more_gen;
        if let Some(open) = &mut self.opened_remote_playlist {
            if open.meta.url == url {
                open.loading_more = true;
            }
        }
        if self.play_context_remote_url.as_deref() == Some(url.as_str()) {
            self.play_context_loading_more = true;
            if play_when_loaded {
                self.play_context_play_on_load = true;
                self.status_text = "Loading next playlist tracks...".to_string();
            }
        } else {
            self.status_text = "Loading more playlist tracks...".to_string();
        }

        let cookies = self.library.cookies_browser.clone();
        let (tx, rx) = mpsc::channel();
        self.remote_pl_more_rx = Some(rx);
        let url_bg = url.clone();

        thread::spawn(move || {
            let result = ytdlp::resolve_playlist_page_with_total(
                &url_bg,
                start_1based,
                50,
                cookies.as_deref(),
            );
            let _ = tx.send((gen, url_bg, start_1based, result));
        });
    }

    fn maybe_prefetch_remote_context_page(&mut self) {
        if self.play_context_remote_exhausted || self.play_context_loading_more {
            return;
        }
        let Some(url) = self.play_context_remote_url.clone() else {
            return;
        };
        let at_last = self
            .play_context_index
            .is_some_and(|i| i + 1 >= self.play_context.len());
        let has_more_total = self
            .play_context_remote_total
            .map_or(true, |tot| self.play_context.len() < tot as usize);
        if at_last && has_more_total {
            let next_start = self.play_context_remote_next_start;
            self.load_more_remote_playlist(url, next_start, false);
        }
    }

    fn start_next_download(&mut self) {
        if self.active_download.is_some() || !self.tools_ready {
            return;
        }
        while let Some(track) = self.download_queue.pop_front() {
            if self.downloaded_ids.contains(&track.id) {
                continue;
            }
            let cancel_flag = Arc::new(AtomicBool::new(false));
            let (evt_tx, evt_rx) = mpsc::channel::<TrackDownloadEvent>();
            let cookies = self.library.cookies_browser.clone();
            let id_prog = track.id.clone();
            let cancel_bg = cancel_flag.clone();

            self.active_download = Some((track.clone(), 0.0));
            self.active_dl_cancel = Some(cancel_flag);
            self.active_dl_cancelling = false;
            self.track_dl_rx = Some(evt_rx);
            self.status_text = format!("Downloading: {}", truncate_text(&track.title, 22));

            thread::spawn(move || {
                let evt_prog = evt_tx.clone();
                let res = ytdlp::download_track_cancellable(
                    &track,
                    cookies.as_deref(),
                    Some(&cancel_bg),
                    move |frac| {
                        let _ = evt_prog.send(TrackDownloadEvent::Progress(id_prog.clone(), frac));
                    },
                );
                let _ = evt_tx.send(TrackDownloadEvent::Finished(track, res));
            });
            return;
        }
    }

    fn cancel_active_download(&mut self) {
        if let Some(flag) = &self.active_dl_cancel {
            flag.store(true, Ordering::Relaxed);
            self.active_dl_cancelling = true;
            self.status_text = "Cancelling download...".to_string();
        }
    }

    fn remove_from_download_queue(&mut self, track_id: &str) {
        let before = self.download_queue.len();
        self.download_queue.retain(|t| t.id != track_id);
        if self.download_queue.len() < before {
            self.status_text = "Removed from download queue".to_string();
        }
    }

    fn clear_download_queue(&mut self) {
        if !self.download_queue.is_empty() {
            self.download_queue.clear();
            self.status_text = "Cleared download queue".to_string();
        }
    }

    fn download_state(&self, track_id: &str) -> TrackDownloadState {
        if self.downloaded_ids.contains(track_id) {
            TrackDownloadState::Downloaded
        } else if let Some((active, prog)) = &self.active_download {
            if active.id == track_id {
                TrackDownloadState::Downloading(*prog)
            } else if self.download_queue.iter().any(|t| t.id == track_id) {
                TrackDownloadState::Queued
            } else {
                TrackDownloadState::None
            }
        } else if self.download_queue.iter().any(|t| t.id == track_id) {
            TrackDownloadState::Queued
        } else {
            TrackDownloadState::None
        }
    }

    fn queue_track_download(&mut self, track: Track) {
        match self.download_state(&track.id) {
            TrackDownloadState::Downloaded => return,
            TrackDownloadState::Downloading(_) => {
                self.cancel_active_download();
                return;
            }
            TrackDownloadState::Queued => {
                self.remove_from_download_queue(&track.id);
                return;
            }
            TrackDownloadState::None => {}
        }
        if !self.tools_ready {
            self.error_text =
                Some("Wait for yt-dlp.exe and mpv.exe to finish downloading.".into());
            return;
        }
        let title = track.title.clone();
        self.download_queue.push_back(track);
        if self.active_download.is_none() {
            self.start_next_download();
        } else {
            self.status_text = format!(
                "Queued download ({}): {}",
                self.download_queue.len(),
                truncate_text(&title, 20)
            );
        }
    }

    fn refresh_local_downloads(&mut self) {
        let known_ids: HashSet<String> = self
            .library
            .downloads
            .iter()
            .flat_map(|t| [t.id.clone(), storage::sanitize_track_id(&t.id)])
            .collect();

        let scanned = storage::scan_local_tracks();
        self.local_tracks = scanned
            .into_iter()
            .filter(|t| !known_ids.contains(&t.id))
            .collect();

        let mut ids: HashSet<String> = self
            .library
            .downloads
            .iter()
            .filter(|t| storage::local_track_path(&t.id).is_some())
            .map(|t| t.id.clone())
            .collect();
        for t in &self.local_tracks {
            ids.insert(t.id.clone());
        }
        self.downloaded_ids = ids;
        self.downloads_total_bytes = storage::downloads_total_bytes();
    }

    fn delete_downloaded_track(&mut self, track_id: &str) {
        if let Err(err) = storage::delete_downloaded_file(track_id) {
            self.error_text = Some(format!("Failed to delete file: {err}"));
            return;
        }
        self.library.remove_download(track_id);
        self.local_tracks.retain(|t| t.id != track_id);
        self.downloaded_ids.remove(track_id);
        self.downloads_total_bytes = storage::downloads_total_bytes();
        self.save_lib();
        self.status_text = "Removed offline download".to_string();
    }

    fn effective_video_mode(&self, track: &Track, requested: VideoMode) -> VideoMode {
        if requested != VideoMode::Off && track.supports_video() && !is_local_track(track) {
            requested
        } else {
            VideoMode::Off
        }
    }

    fn start_resolve_and_play(
        &mut self,
        track: Track,
        requested_mode: VideoMode,
        start_pos: Option<f64>,
        keep_paused: bool,
        is_retry: bool,
    ) {
        let is_local_file = is_local_track(&track);
        let eff_mode = self.effective_video_mode(&track, requested_mode);

        if eff_mode == VideoMode::Embedded {
            let wid = self.ensure_embed_host();
            if wid.is_none() {
                self.video_mode = VideoMode::PopOut;
            }
        }
        let eff_mode = if eff_mode == VideoMode::Embedded && self.embed_host.is_none() {
            VideoMode::PopOut
        } else {
            eff_mode
        };

        if eff_mode == VideoMode::Off {
            let mut is_auto_cached = false;
            let local_opt = storage::local_track_path(&track.id)
                .or_else(|| {
                    if is_local_file {
                        let p = PathBuf::from(&track.url);
                        if p.exists() {
                            Some(p)
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                })
                .or_else(|| {
                    let cached = storage::audio_cache_path(&track.id)?;
                    is_auto_cached = true;
                    Some(cached)
                });
            if let Some(local_path) = local_opt {
                ytdlp::cancel_active_resolve();
                self.resolve_gen = self.resolve_gen.wrapping_add(1);
                self.resolve_rx = None;
                self.is_resolving = false;
                self.pending_track = None;
                self.pending_video_mode = VideoMode::Off;
                self.pending_start_pos = None;
                self.error_text = None;
                self.last_mpv_error = None;
                self.retried_current = false;
                self.last_error_track = Some((track.clone(), VideoMode::Off));

                let stream = ResolvedStream {
                    primary_url: local_path.to_string_lossy().to_string(),
                    audio_url: None,
                };
                let title = track.title.clone();
                if let Err(err) = self.mpv.load_resolved_track(
                    track,
                    stream,
                    VideoMode::Off,
                    start_pos,
                    keep_paused,
                ) {
                    self.error_text = Some(err);
                    self.status_text = "Failed to play local file".to_string();
                } else {
                    self.start_fade_in_if_enabled();
                    let label = if is_auto_cached { "cached" } else { "offline" };
                    self.status_text = format!("Playing ({label}): {}", truncate_text(&title, 20));
                    self.prefetch_next_track();
                }
                return;
            } else if is_local_file {
                self.error_text =
                    Some("Local file not found in downloads folder. Click Refresh.".to_string());
                self.status_text = "File missing".to_string();
                return;
            }
        }

        ytdlp::cancel_active_resolve();
        if start_pos.is_none() && !is_retry {
            self.mpv.silence_for_switch();
            self.last_good_position = 0.0;
        }

        let want_video = eff_mode != VideoMode::Off;
        self.resolve_gen = self.resolve_gen.wrapping_add(1);
        let gen = self.resolve_gen;
        self.is_resolving = true;
        self.pending_track = Some(track.clone());
        self.pending_video_mode = eff_mode;
        self.pending_start_pos = start_pos;
        self.error_text = None;
        self.last_mpv_error = None;
        if !is_retry {
            self.retried_current = false;
        }
        self.last_error_track = Some((track.clone(), eff_mode));
        self.status_text = if is_retry {
            "Retrying stream...".to_string()
        } else if want_video {
            format!("Loading video: {}", truncate_text(&track.title, 22))
        } else {
            format!("Loading: {}", truncate_text(&track.title, 24))
        };

        let cookies = self.library.cookies_browser.clone();
        let url = track.url.clone();
        let (tx, rx) = mpsc::channel();
        self.resolve_rx = Some(rx);

        thread::spawn(move || {
            let result = ytdlp::resolve_stream(&url, want_video, cookies.as_deref());
            let _ = tx.send(ResolveOutcome {
                gen,
                track,
                video_mode: eff_mode,
                start_pos,
                keep_paused,
                is_retry,
                result,
            });
        });
    }

    fn switch_video_mode(&mut self, next_mode: VideoMode) {
        self.video_mode = next_mode;
        if next_mode == VideoMode::Embedded {
            if self.ensure_embed_host().is_none() {
                self.video_mode = VideoMode::PopOut;
            }
        }
        let eff_target = self.video_mode;

        let target_track = self
            .pending_track
            .clone()
            .or_else(|| self.player_status.current_track.clone());
        let saved_pos = self.pending_start_pos.or_else(|| {
            if self.player_status.position > 1.0 {
                Some(self.player_status.position)
            } else if self.last_good_position > 1.0 {
                Some(self.last_good_position)
            } else {
                None
            }
        });
        let was_paused = self.player_status.paused;

        if eff_target != VideoMode::Embedded {
            self.hide_embed_host();
        }

        if let Some(track) = target_track {
            if !track.supports_video() || is_local_track(&track) {
                self.status_text = if eff_target != VideoMode::Off {
                    "Video applies to YouTube tracks".to_string()
                } else {
                    "Audio-only mode".to_string()
                };
                return;
            }
            ytdlp::cancel_active_resolve();
            let _ = self.mpv.set_video_mode(eff_target);
            self.start_resolve_and_play(track, eff_target, saved_pos, was_paused, false);
        } else {
            let _ = self.mpv.set_video_mode(eff_target);
            self.status_text = match eff_target {
                VideoMode::Off => "Audio-only mode".to_string(),
                VideoMode::Embedded => "Embedded video ready".to_string(),
                VideoMode::PopOut => "Pop-out video ready".to_string(),
            };
        }
    }

    fn record_play_history(&mut self, track: &Track) {
        if self.play_history.last().map(|t| t.id.as_str()) == Some(track.id.as_str()) {
            return;
        }
        self.play_history.push(track.clone());
        if self.play_history.len() > 50 {
            let overflow = self.play_history.len() - 50;
            self.play_history.drain(..overflow);
        }
    }

    fn taste_with_session(&self, transition_seed: Option<&Track>) -> crate::models::TasteSnapshot {
        let mut recent: Vec<Track> = Vec::with_capacity(5);
        if let Some(cur) = self
            .pending_track
            .as_ref()
            .or(self.player_status.current_track.as_ref())
        {
            recent.push(cur.clone());
        }
        for t in self.play_history.iter().rev() {
            if recent.len() >= 5 {
                break;
            }
            if !recent.iter().any(|r| r.id == t.id) {
                recent.push(t.clone());
            }
        }
        let mut snap = self.library.taste_snapshot().with_session_tracks(&recent);
        if let Some(seed) = transition_seed.or_else(|| recent.first()) {
            snap = snap.with_transition_from(&self.library, seed);
        }
        snap
    }

    fn start_radio_from_track(&mut self, track: Track) {
        if self.player_status.current_track.as_ref().map(|t| &t.id) != Some(&track.id) {
            self.maybe_record_early_skip();
        }
        self.library.autoplay = true;
        self.play_context.clear();
        self.play_context_index = None;
        self.play_context_name = Some(format!("Radio: {}", track.title));
        self.current_queue_index = None;
        self.radio_seed_track = Some(track.clone());
        self.radio_seed_title = Some(track.title.clone());
        self.autoplay_pool.clear();
        self.autoplay_gen = self.autoplay_gen.wrapping_add(1);
        self.autoplay_rx = None;
        self.is_fetching_autoplay = false;
        self.play_autoplay_when_ready = false;

        let already_playing = !self.is_resolving
            && self.player_status.current_track.as_ref().map(|t| &t.id) == Some(&track.id)
            && self.player_status.playing;
        if already_playing {
            self.current_from_autoplay = true;
            self.save_lib();
        } else {
            self.start_track_checked_ex(track.clone(), None, true);
        }
        self.ensure_autoplay_prefetched(&track, true);
        self.status_text = format!("Radio: {}", truncate_text(&track.title, 28));
    }

    fn record_autoplay_history(&mut self, track_id: &str, track_title: &str) {
        self.autoplay_history.retain(|id| id != track_id);
        self.autoplay_history.push_back(track_id.to_string());
        while self.autoplay_history.len() > 40 {
            self.autoplay_history.pop_front();
        }
        let trimmed = track_title.trim();
        if !trimmed.is_empty() {
            self.autoplay_history_titles.retain(|t| t != trimmed);
            self.autoplay_history_titles.push_back(trimmed.to_string());
            while self.autoplay_history_titles.len() > 40 {
                self.autoplay_history_titles.pop_front();
            }
        }
    }

    fn ensure_autoplay_prefetched(&mut self, seed: &Track, force_refresh: bool) {
        if !self.library.autoplay || !self.tools_ready {
            return;
        }
        // Always anchor on radio_seed_track when explicit Radio is active so the vibe never drifts!
        let anchor_seed = self.radio_seed_track.as_ref().unwrap_or(seed).clone();
        if !force_refresh && self.is_fetching_autoplay {
            return;
        }
        if !force_refresh
            && self.autoplay_pool.len() >= 3
            && self.autoplay_seed_id.as_deref() == Some(anchor_seed.id.as_str())
        {
            return;
        }

        self.autoplay_gen = self.autoplay_gen.wrapping_add(1);
        let gen = self.autoplay_gen;
        self.is_fetching_autoplay = true;
        self.autoplay_seed_id = Some(anchor_seed.id.clone());

        let seed_clone = anchor_seed;
        let mut exclude_ids: Vec<String> = self.autoplay_history.iter().cloned().collect();
        let mut exclude_titles: Vec<String> =
            self.autoplay_history_titles.iter().cloned().collect();
        for t in self.autoplay_pool.iter().chain(self.queue.iter()) {
            if !exclude_ids.contains(&t.id) {
                exclude_ids.push(t.id.clone());
            }
            if !t.title.trim().is_empty() && !exclude_titles.contains(&t.title) {
                exclude_titles.push(t.title.clone());
            }
        }
        let taste = self.taste_with_session(Some(&seed_clone));
        let cookies = self.library.cookies_browser.clone();
        let (tx, rx) = mpsc::channel();
        self.autoplay_rx = Some(rx);

        thread::spawn(move || {
            let res = ytdlp::fetch_related_tracks_with_taste(
                &seed_clone,
                &exclude_ids,
                &exclude_titles,
                Some(&taste),
                cookies.as_deref(),
            );
            let _ = tx.send((gen, res));
        });
    }

    fn load_more_radio(&mut self) {
        if !self.library.autoplay || self.is_fetching_autoplay || !self.tools_ready {
            return;
        }
        let seed = self
            .radio_seed_track
            .clone()
            .or_else(|| self.pending_track.clone())
            .or_else(|| self.player_status.current_track.clone())
            .or_else(|| self.autoplay_pool.back().cloned());
        if let Some(seed) = seed {
            self.ensure_autoplay_prefetched(&seed, true);
            self.status_text = "Loading more Radio tracks...".to_string();
        }
    }

    fn play_next_from_autoplay(&mut self) {
        if !self.library.autoplay {
            self.status_text = "Queue finished".to_string();
            return;
        }
        if let Some(next_track) = self.autoplay_pool.pop_front() {
            let refill_seed = self
                .autoplay_pool
                .back()
                .cloned()
                .unwrap_or_else(|| next_track.clone());
            self.play_autoplay_when_ready = false;
            self.start_track_checked_ex(next_track, None, true);
            if self.autoplay_pool.len() < 3 {
                self.ensure_autoplay_prefetched(&refill_seed, false);
            }
        } else {
            let seed = self
                .pending_track
                .clone()
                .or_else(|| self.player_status.current_track.clone());
            if let Some(s) = seed {
                self.play_autoplay_when_ready = true;
                self.status_text = "Finding similar tracks...".to_string();
                self.ensure_autoplay_prefetched(&s, !self.is_fetching_autoplay);
            } else {
                self.status_text = "Queue finished".to_string();
            }
        }
    }

    fn toggle_autoplay(&mut self) {
        self.library.autoplay = !self.library.autoplay;
        self.save_lib();
        if self.library.autoplay {
            self.status_text = "Radio: On".to_string();
            if let Some(seed) = self
                .pending_track
                .clone()
                .or_else(|| self.player_status.current_track.clone())
            {
                self.ensure_autoplay_prefetched(&seed, false);
            }
        } else {
            self.autoplay_gen = self.autoplay_gen.wrapping_add(1);
            self.autoplay_rx = None;
            self.is_fetching_autoplay = false;
            self.play_autoplay_when_ready = false;
            self.autoplay_pool.clear();
            self.radio_seed_track = None;
            self.radio_seed_title = None;
            self.status_text = "Radio: Off".to_string();
        }
    }

    fn start_fade_in_if_enabled(&mut self) {
        if self.library.smooth_transitions && self.volume > 0 {
            let _ = self.mpv.set_volume(0);
            self.last_faded_vol = Some(0);
            // Negative sentinel means "arm fade-in as soon as audio starts moving".
            self.fade_in_start = Some(-1.0);
        } else {
            self.fade_in_start = None;
            self.last_faded_vol = None;
            let _ = self.mpv.set_volume(self.volume);
        }
    }

    fn update_smooth_fade(&mut self, now: f64) {
        if !self.library.smooth_transitions || self.volume == 0 || self.is_seeking {
            if self.fade_in_start.is_some() || self.last_faded_vol.is_some() {
                self.fade_in_start = None;
                self.last_faded_vol = None;
                let _ = self.mpv.set_volume(self.volume);
            }
            return;
        }
        if !self.player_status.playing || self.player_status.paused {
            return;
        }

        // 1. Fade-in ramp over 1.1s at start of track
        if let Some(t0) = self.fade_in_start {
            let start = if t0 < 0.0 {
                if self.player_status.position > 0.01 {
                    self.fade_in_start = Some(now);
                    now
                } else {
                    return;
                }
            } else {
                t0
            };
            let frac = ((now - start) as f32 / 1.1).clamp(0.0, 1.0);
            let eased = 1.0 - (1.0 - frac).powi(2);
            let v = (self.volume as f32 * eased).round().clamp(0.0, 100.0) as u8;
            if self.last_faded_vol != Some(v) {
                let _ = self.mpv.set_volume(v);
                self.last_faded_vol = Some(v);
            }
            if frac >= 1.0 {
                self.fade_in_start = None;
                self.last_faded_vol = None;
                let _ = self.mpv.set_volume(self.volume);
            }
            return;
        }

        // 2. Smooth fade-out over the last 1.8s before track ends
        let dur = self.player_status.duration;
        if dur > 10.0 {
            let remaining = dur - self.player_status.position;
            if remaining > 0.0 && remaining <= 1.8 {
                let frac = (remaining as f32 / 1.8).clamp(0.0, 1.0);
                let v = (self.volume as f32 * frac).round().clamp(0.0, 100.0) as u8;
                if self.last_faded_vol != Some(v) {
                    let _ = self.mpv.set_volume(v);
                    self.last_faded_vol = Some(v);
                }
            } else if self.last_faded_vol.is_some() {
                self.last_faded_vol = None;
                let _ = self.mpv.set_volume(self.volume);
            }
        }
    }

    fn peek_next_tracks_for_prefetch(&self, max_items: usize) -> Vec<Track> {
        let mut out = Vec::new();
        if max_items == 0 {
            return out;
        }
        // Priority 1: Manual Queue
        if !self.queue.is_empty() {
            let start = match (self.current_queue_index, self.library.repeat) {
                (Some(i), RepeatMode::One) => Some(i),
                (Some(i), _) if i + 1 < self.queue.len() => Some(i + 1),
                (Some(_), RepeatMode::All) => Some(0),
                (None, _) => Some(0),
                _ => None,
            };
            if let Some(mut idx) = start {
                while out.len() < max_items && idx < self.queue.len() {
                    if self.current_queue_index != Some(idx) {
                        let t = &self.queue[idx];
                        if !out.iter().any(|x: &Track| x.id == t.id) {
                            out.push(t.clone());
                        }
                    }
                    idx += 1;
                }
            }
        }
        // Priority 2: Active Play Context (Mix / Playlist / Liked / Downloads / Discover)
        if out.len() < max_items && !self.play_context.is_empty() {
            let start = match (self.play_context_index, self.library.repeat) {
                (Some(i), RepeatMode::One) => Some(i),
                (Some(i), _) if i + 1 < self.play_context.len() => Some(i + 1),
                (Some(_), RepeatMode::All) => Some(0),
                _ => None,
            };
            if let Some(mut idx) = start {
                while out.len() < max_items && idx < self.play_context.len() {
                    if self.play_context_index != Some(idx) {
                        let t = &self.play_context[idx];
                        if !out.iter().any(|x: &Track| x.id == t.id) {
                            out.push(t.clone());
                        }
                    }
                    idx += 1;
                }
            }
        }
        // Priority 3: Autoplay Wave pool
        if out.len() < max_items && self.library.autoplay {
            for t in &self.autoplay_pool {
                if out.len() >= max_items {
                    break;
                }
                if !out.iter().any(|x: &Track| x.id == t.id) {
                    out.push(t.clone());
                }
            }
        }
        out
    }

    fn prefetch_next_track(&mut self) {
        let targets: Vec<(String, bool)> = self
            .peek_next_tracks_for_prefetch(2)
            .into_iter()
            .filter(|t| !is_local_track(t) && storage::local_track_path(&t.id).is_none())
            .map(|t| {
                let video = self.video_mode != VideoMode::Off && t.supports_video();
                (t.url, video)
            })
            .collect();
        if targets.is_empty() {
            return;
        }
        if self.last_prefetched_key.as_ref() == targets.first() {
            return;
        }
        self.last_prefetched_key = targets.first().cloned();
        let cookies = self.library.cookies_browser.clone();
        thread::spawn(move || {
            for (url, video) in targets {
                ytdlp::prefetch_stream(&url, video, cookies.as_deref());
            }
        });
    }

    fn start_kuro_update_check(&mut self, silent: bool) {
        if self.kuro_checking_update || self.kuro_updating {
            return;
        }
        self.kuro_checking_update = true;
        if !silent {
            self.kuro_update_status = Some("Checking GitHub releases...".to_string());
        }
        let proxy = ytdlp::get_global_proxy();
        let (tx, rx) = mpsc::channel();
        self.kuro_update_rx = Some(rx);
        thread::spawn(move || {
            let latest = downloader::check_latest_kuro_version(proxy.as_deref());
            let _ = tx.send(KuroUpdateEvent::Checked { latest, silent });
        });
    }

    fn start_kuro_self_update(&mut self) {
        if self.kuro_updating {
            return;
        }
        let Some(tag) = self.kuro_latest_version.clone() else {
            self.start_kuro_update_check(false);
            return;
        };
        self.kuro_updating = true;
        self.kuro_update_status = Some(format!("Downloading Kuro {tag}..."));
        let proxy = ytdlp::get_global_proxy();
        let (tx, rx) = mpsc::channel();
        self.kuro_update_rx = Some(rx);
        thread::spawn(move || {
            match downloader::download_and_apply_kuro_update(&tag, proxy.as_deref()) {
                Ok(()) => {
                    let _ = tx.send(KuroUpdateEvent::ReadyToRestart);
                }
                Err(e) => {
                    let _ = tx.send(KuroUpdateEvent::Failed(e));
                }
            }
        });
    }

    fn start_accounts_sync(&mut self, silent: bool) {
        if self.accounts_syncing {
            return;
        }
        let has_yt = self
            .account_prefs
            .cookies_file
            .as_deref()
            .is_some_and(|p| std::path::Path::new(p).is_file())
            || self
                .library
                .cookies_browser
                .as_deref()
                .is_some_and(|b| !b.trim().is_empty())
            || storage::data_dir().join("cookies.txt").is_file();
        let has_sc = self
            .account_prefs
            .soundcloud_token
            .as_deref()
            .is_some_and(|t| !t.trim().is_empty());
        if !has_yt && !has_sc {
            if !silent {
                self.accounts_sync_status =
                    Some("Connect YouTube or SoundCloud first".to_string());
            }
            return;
        }
        self.accounts_syncing = true;
        if !silent {
            self.accounts_sync_status = Some("Syncing likes & playlists...".to_string());
        }
        let browser = self.library.cookies_browser.clone();
        let include_playlists = self.account_prefs.sync_playlists;
        let (tx, rx) = mpsc::channel();
        self.accounts_sync_rx = Some(rx);
        thread::spawn(move || {
            let res = ytdlp::sync_accounts(browser.as_deref(), include_playlists);
            let _ = tx.send(res);
        });
    }

    fn poll_background_tasks(&mut self, ctx: &egui::Context, now: f64) {
        let _ = self.thumbnails.poll(ctx);

        let mut download_finished = false;
        let mut trigger_for_you = false;
        if let Some(rx) = &self.download_rx {
            while let Ok(evt) = rx.try_recv() {
                match evt {
                    DownloadEvent::Progress(p) => {
                        self.status_text = format!("{}: {}", p.component, p.message);
                        self.download_progress = Some(p);
                    }
                    DownloadEvent::Finished(res) => {
                        download_finished = true;
                        self.is_downloading = false;
                        match res {
                            Ok(_) => {
                                self.tools_ready = true;
                                self.download_progress = None;
                                self.js_runtime_label = downloader::js_runtime_status();
                                self.status_text = "Ready".to_string();
                                self.error_text = None;
                                trigger_for_you = true;
                            }
                            Err(err) => {
                                self.tools_ready = false;
                                self.js_runtime_label = downloader::js_runtime_status();
                                self.status_text = "Tool download failed".to_string();
                                self.error_text = Some(err);
                            }
                        }
                    }
                }
            }
        }
        if download_finished {
            self.download_rx = None;
        }

        // Portable Deno install events
        let mut deno_finished = false;
        if let Some(rx) = &self.deno_rx {
            while let Ok(evt) = rx.try_recv() {
                match evt {
                    DenoInstallEvent::Progress(p) => {
                        self.deno_progress = Some(p);
                    }
                    DenoInstallEvent::Finished(res) => {
                        deno_finished = true;
                        self.deno_installing = false;
                        self.deno_progress = None;
                        self.js_runtime_label = downloader::js_runtime_status();
                        match res {
                            Ok(_) => {
                                self.tools_ready = downloader::tools_available();
                                self.status_text = "Portable Deno installed".to_string();
                                self.error_text = None;
                            }
                            Err(err) => {
                                self.status_text = "Deno install failed".to_string();
                                self.error_text = Some(format!("Deno install failed: {err}"));
                            }
                        }
                    }
                }
            }
        }
        if deno_finished {
            self.deno_rx = None;
        }

        // Accounts auto-sync / manual sync results (merge newest-first, never wipe local library)
        let mut acc_res: Option<ytdlp::AccountSyncResult> = None;
        if let Some(rx) = &self.accounts_sync_rx {
            if let Ok(r) = rx.try_recv() {
                acc_res = Some(r);
            }
        }
        if let Some(r) = acc_res {
            self.accounts_sync_rx = None;
            self.accounts_syncing = false;
            let mut fav_added = 0usize;
            let mut pl_added = 0usize;
            let mut pl_trk_added = 0usize;

            let mut existing_favs: HashSet<String> = self
                .library
                .favorites
                .iter()
                .map(|t| t.id.clone())
                .collect();
            let mut new_favs: Vec<Track> = Vec::new();
            for t in r.yt_likes.into_iter().chain(r.sc_likes.into_iter()) {
                if !t.id.is_empty() && existing_favs.insert(t.id.clone()) {
                    new_favs.push(t);
                }
            }
            if !new_favs.is_empty() {
                fav_added = new_favs.len();
                new_favs.extend(self.library.favorites.drain(..));
                self.library.favorites = new_favs;
            }

            for inc_pl in r.yt_playlists.into_iter().chain(r.sc_playlists.into_iter()) {
                let name = inc_pl.name.trim().to_string();
                if name.is_empty() {
                    continue;
                }
                if let Some(ex) = self
                    .library
                    .playlists
                    .iter_mut()
                    .find(|p| p.name.trim().eq_ignore_ascii_case(&name))
                {
                    let mut seen: HashSet<String> =
                        ex.tracks.iter().map(|t| t.id.clone()).collect();
                    let mut fresh: Vec<Track> = Vec::new();
                    for t in inc_pl.tracks {
                        if !t.id.is_empty() && seen.insert(t.id.clone()) {
                            fresh.push(t);
                        }
                    }
                    if !fresh.is_empty() {
                        pl_trk_added += fresh.len();
                        fresh.extend(ex.tracks.drain(..));
                        ex.tracks = fresh;
                    }
                } else if !inc_pl.tracks.is_empty() {
                    pl_added += 1;
                    pl_trk_added += inc_pl.tracks.len();
                    self.library.playlists.insert(
                        0,
                        crate::models::Playlist {
                            name,
                            tracks: inc_pl.tracks,
                        },
                    );
                }
            }

            if fav_added > 0 || pl_added > 0 || pl_trk_added > 0 {
                self.save_lib();
            }
            let mut summary = format!(
                "Synced: +{fav_added} liked, +{pl_added} playlists (+{pl_trk_added} tracks)"
            );
            if !r.notes.is_empty() {
                summary.push_str(&format!(" | {}", r.notes.join("; ")));
            }
            self.accounts_sync_status = Some(summary);
        }

        // Kuro GitHub release check & self-update events
        let mut kuro_upd_evt: Option<KuroUpdateEvent> = None;
        if let Some(rx) = &self.kuro_update_rx {
            if let Ok(e) = rx.try_recv() {
                kuro_upd_evt = Some(e);
            }
        }
        if let Some(e) = kuro_upd_evt {
            self.kuro_update_rx = None;
            match e {
                KuroUpdateEvent::Checked { latest, silent } => {
                    self.kuro_checking_update = false;
                    match latest {
                        Ok(tag) => {
                            let newer =
                                downloader::is_newer_kuro_version(downloader::KURO_VERSION, &tag);
                            self.kuro_latest_version = Some(tag.clone());
                            self.kuro_update_available = newer;
                            self.kuro_update_status = Some(if newer {
                                format!("Update available: v{} -> {tag}", downloader::KURO_VERSION)
                            } else {
                                "Up to date".to_string()
                            });
                        }
                        Err(err) => {
                            if !silent {
                                self.kuro_update_status = Some(format!("Check failed: {err}"));
                            }
                        }
                    }
                }
                KuroUpdateEvent::ReadyToRestart => {
                    self.kuro_updating = false;
                    std::process::exit(0);
                }
                KuroUpdateEvent::Failed(err) => {
                    self.kuro_updating = false;
                    self.kuro_update_status = Some(format!("Update failed: {err}"));
                }
            }
        }

        // yt-dlp version check & auto-update events
        let mut ytdlp_evt_to_handle: Option<YtDlpUpdateEvent> = None;
        if let Some(rx) = &self.ytdlp_update_rx {
            if let Ok(evt) = rx.try_recv() {
                ytdlp_evt_to_handle = Some(evt);
            }
        }
        if let Some(evt) = ytdlp_evt_to_handle {
            self.ytdlp_update_rx = None;
            match evt {
                YtDlpUpdateEvent::Checked {
                    current,
                    latest,
                    auto_update,
                } => {
                    self.ytdlp_checking_update = false;
                    let cur_str = current.unwrap_or_else(|| "missing".to_string());
                    self.ytdlp_version = cur_str.clone();
                    match latest {
                        Ok(lat) => {
                            self.ytdlp_latest_version = Some(lat.clone());
                            if cur_str != lat && cur_str != "missing" {
                                self.ytdlp_update_status =
                                    Some(format!("Update available: {cur_str} → {lat}"));
                                if auto_update {
                                    self.start_ytdlp_update();
                                }
                            } else {
                                self.ytdlp_update_status = Some("Up to date".to_string());
                            }
                        }
                        Err(e) => {
                            if !auto_update {
                                self.ytdlp_update_status = Some(format!("Check failed: {e}"));
                            }
                        }
                    }
                }
                YtDlpUpdateEvent::Updated(res) => {
                    self.ytdlp_updating = false;
                    match res {
                        Ok(new_ver) => {
                            self.ytdlp_version = new_ver.clone();
                            self.ytdlp_latest_version = Some(new_ver.clone());
                            self.ytdlp_update_status = Some(format!("Updated to {new_ver}"));
                            self.status_text = format!("yt-dlp updated to {new_ver}");
                            self.tools_ready = downloader::tools_available();
                        }
                        Err(e) => {
                            self.ytdlp_update_status = Some(format!("Update failed: {e}"));
                        }
                    }
                }
            }
        }

        // Wi-Fi Android Sync merge events
        let mut synced_lib: Option<Library> = None;
        if let Some(rx) = &self.wifi_sync_rx {
            while let Ok(lib) = rx.try_recv() {
                synced_lib = Some(lib);
            }
        }
        if let Some(merged) = synced_lib {
            self.library = merged;
            self.refresh_local_downloads();
            let note = format!(
                "Synced with Android ({} liked, {} playlists)",
                self.library.favorites.len(),
                self.library.playlists.len()
            );
            self.sync_notice = Some(note.clone());
            self.status_text = note;
        }
        if trigger_for_you && self.for_you_feed.mixes.is_empty() && self.for_you_feed.quick_picks.is_empty() {
            self.refresh_for_you();
        }

        // For You feed events
        let mut fy_outcome: Option<(u64, Result<ForYouFeed, String>)> = None;
        if let Some(rx) = &self.for_you_rx {
            if let Ok(res) = rx.try_recv() {
                fy_outcome = Some(res);
            }
        }
        if let Some((gen, res)) = fy_outcome {
            if gen == self.for_you_gen {
                self.for_you_rx = None;
                self.is_fetching_for_you = false;
                match res {
                    Ok(feed) => {
                        let _ = storage::save_for_you_cache(&feed);
                        self.for_you_feed = feed;
                        self.for_you_error = None;
                        self.maybe_trim_ram(now);
                    }
                    Err(err) => {
                        if self.for_you_feed.mixes.is_empty()
                            && self.for_you_feed.quick_picks.is_empty()
                        {
                            self.for_you_error = Some(err);
                        }
                    }
                }
            }
        }

        // Infinite For You Load More events
        let mut fy_more_outcome: Option<(u64, Result<Vec<Track>, String>)> = None;
        if let Some(rx) = &self.for_you_more_rx {
            if let Ok(res) = rx.try_recv() {
                fy_more_outcome = Some(res);
            }
        }
        if let Some((gen, res)) = fy_more_outcome {
            if gen == self.for_you_more_gen {
                self.for_you_more_rx = None;
                self.for_you_loading_more = false;
                if let Ok(more_tracks) = res {
                    let mut added = 0usize;
                    for t in more_tracks {
                        if self.library.is_disliked(&t.id) {
                            continue;
                        }
                        if !self.for_you_feed.quick_picks.iter().any(|e| e.id == t.id) {
                            self.for_you_feed.quick_picks.push(t);
                            added += 1;
                        }
                    }
                    if added > 0 {
                        let _ = storage::save_for_you_cache(&self.for_you_feed);
                        self.status_text = format!("Loaded +{added} For You picks");
                    }
                }
            }
        }

        // Discover Load More / Load Similar events
        let mut lm_outcome: Option<(u64, bool, Result<Vec<Track>, String>)> = None;
        if let Some(rx) = &self.load_more_rx {
            if let Ok(res) = rx.try_recv() {
                lm_outcome = Some(res);
            }
        }
        if let Some((gen, is_similar, res)) = lm_outcome {
            if gen == self.load_more_gen {
                self.load_more_rx = None;
                self.is_loading_more = false;
                match res {
                    Ok(tracks) => {
                        let mut added = 0usize;
                        for t in tracks {
                            if self.library.is_disliked(&t.id) {
                                continue;
                            }
                            if !self.search_results.iter().any(|e| e.id == t.id) {
                                self.search_results.push(t);
                                added += 1;
                            }
                        }
                        self.status_text = if added == 0 {
                            if is_similar {
                                "No more similar tracks found".to_string()
                            } else {
                                "No more search results".to_string()
                            }
                        } else if is_similar {
                            format!("Added {added} similar tracks")
                        } else {
                            format!("Loaded +{added} tracks")
                        };
                    }
                    Err(err) => {
                        self.error_text = Some(err);
                    }
                }
            }
        }

        // Search / URL resolve events
        let mut search_outcome: Option<SearchOutcome> = None;
        if let Some(rx) = &self.search_rx {
            if let Ok(outcome) = rx.try_recv() {
                search_outcome = Some(outcome);
            }
        }
        if let Some(outcome) = search_outcome {
            if outcome.gen == self.search_gen {
                self.search_rx = None;
                self.is_searching = false;
                match outcome.result {
                    Ok(tracks) => {
                        if tracks.is_empty() {
                            self.search_results.clear();
                            self.last_search_label = outcome.query;
                            self.set_nav(NavView::Search, now);
                            self.status_text = "No results found".to_string();
                        } else if outcome.was_url && tracks.len() == 1 {
                            let track = tracks[0].clone();
                            self.search_results = tracks;
                            self.last_search_label = outcome.query;
                            self.play_track_now(track);
                        } else {
                            let count = tracks.len();
                            self.search_results = tracks;
                            self.last_search_label = outcome.query;
                            self.set_nav(NavView::Search, now);
                            self.status_text = if outcome.was_url {
                                format!("Loaded {count} tracks")
                            } else {
                                format!("Found {count} results")
                            };
                        }
                    }
                    Err(err) => {
                        self.status_text = "Search failed".to_string();
                        self.error_text = Some(err);
                    }
                }
            }
        }

        // Playlist search events
        let mut pl_search_outcome: Option<(u64, String, Result<Vec<PlaylistSearchResult>, String>)> =
            None;
        if let Some(rx) = &self.playlist_search_rx {
            if let Ok(res) = rx.try_recv() {
                pl_search_outcome = Some(res);
            }
        }
        if let Some((gen, query, res)) = pl_search_outcome {
            if gen == self.playlist_search_gen {
                self.playlist_search_rx = None;
                self.is_searching_playlists = false;
                match res {
                    Ok(playlists) => {
                        let count = playlists.len();
                        self.playlist_results = playlists;
                        self.last_playlist_query = query;
                        self.set_nav(NavView::Search, now);
                        self.status_text = if count == 0 {
                            "No playlists found".to_string()
                        } else {
                            format!("Found {count} playlists")
                        };
                    }
                    Err(err) => {
                        self.status_text = "Playlist search failed".to_string();
                        self.error_text = Some(err);
                    }
                }
            }
        }

        // Profile search events
        let mut prof_search_outcome: Option<(
            u64,
            String,
            Result<Vec<ProfileSearchResult>, String>,
        )> = None;
        if let Some(rx) = &self.profile_search_rx {
            if let Ok(res) = rx.try_recv() {
                prof_search_outcome = Some(res);
            }
        }
        if let Some((gen, query, res)) = prof_search_outcome {
            if gen == self.profile_search_gen {
                self.profile_search_rx = None;
                self.is_searching_profiles = false;
                match res {
                    Ok(profiles) => {
                        let count = profiles.len();
                        self.profile_results = profiles;
                        self.last_profile_query = query;
                        self.set_nav(NavView::Search, now);
                        self.status_text = if count == 0 {
                            "No profiles found".to_string()
                        } else {
                            format!("Found {count} profiles")
                        };
                    }
                    Err(err) => {
                        self.status_text = "Profile search failed".to_string();
                        self.error_text = Some(err);
                    }
                }
            }
        }

        // Opened profile content events
        let mut prof_load_outcome: Option<(
            u64,
            Result<(Vec<Track>, Vec<PlaylistSearchResult>), String>,
        )> = None;
        if let Some(rx) = &self.profile_load_rx {
            if let Ok(res) = rx.try_recv() {
                prof_load_outcome = Some(res);
            }
        }
        if let Some((gen, res)) = prof_load_outcome {
            if gen == self.profile_load_gen {
                self.profile_load_rx = None;
                if let Some(open) = &mut self.opened_profile {
                    open.loading = false;
                    match res {
                        Ok((tracks, playlists)) => {
                            let tc = tracks.len();
                            let pc = playlists.len();
                            open.tracks = tracks;
                            open.playlists = playlists;
                            if open.tracks.is_empty() && !open.playlists.is_empty() {
                                open.sub_tab = ProfileSubTab::Playlists;
                            }
                            open.error = None;
                            self.status_text =
                                format!("Loaded profile ({tc} tracks, {pc} playlists)");
                        }
                        Err(err) => {
                            open.error = Some(err);
                            self.status_text = "Failed to load profile".to_string();
                        }
                    }
                }
            }
        }

        // Opened remote playlist track resolution events
        let mut remote_pl_outcome: Option<(u64, Result<(Vec<Track>, Option<u32>), String>)> = None;
        if let Some(rx) = &self.remote_pl_rx {
            if let Ok(res) = rx.try_recv() {
                remote_pl_outcome = Some(res);
            }
        }
        if let Some((gen, res)) = remote_pl_outcome {
            if gen == self.remote_pl_gen {
                self.remote_pl_rx = None;
                if let Some(open) = &mut self.opened_remote_playlist {
                    open.loading = false;
                    match res {
                        Ok((tracks, total)) => {
                            let n = tracks.len();
                            if total.is_some() {
                                open.meta.track_count = total;
                            }
                            open.next_start_1based = 1 + n;
                            open.exhausted = n < 50
                                || open
                                    .meta
                                    .track_count
                                    .is_some_and(|tot| n >= tot as usize);
                            open.tracks = tracks;
                            open.error = None;
                            self.status_text = format!("Loaded {n} playlist tracks");
                        }
                        Err(err) => {
                            open.error = Some(err.clone());
                            self.status_text = "Failed to load playlist".to_string();
                        }
                    }
                }
            }
        }

        // Paginated remote playlist Load More / Auto-continue events
        let mut remote_pl_more_outcome: Option<(
            u64,
            String,
            usize,
            Result<(Vec<Track>, Option<u32>), String>,
        )> = None;
        if let Some(rx) = &self.remote_pl_more_rx {
            if let Ok(res) = rx.try_recv() {
                remote_pl_more_outcome = Some(res);
            }
        }
        if let Some((gen, url, start_1based, res)) = remote_pl_more_outcome {
            if gen == self.remote_pl_more_gen {
                self.remote_pl_more_rx = None;
                let was_play_on_load = self.play_context_play_on_load;
                self.play_context_play_on_load = false;
                if self.play_context_remote_url.as_deref() == Some(url.as_str()) {
                    self.play_context_loading_more = false;
                }
                if let Some(open) = &mut self.opened_remote_playlist {
                    if open.meta.url == url {
                        open.loading_more = false;
                    }
                }
                match res {
                    Ok((more_tracks, total)) => {
                        let raw_len = more_tracks.len();
                        let next_start = start_1based + raw_len;
                        let mut added_open = 0usize;
                        if let Some(open) = &mut self.opened_remote_playlist {
                            if open.meta.url == url {
                                if total.is_some() {
                                    open.meta.track_count = total;
                                }
                                for t in &more_tracks {
                                    if !open.tracks.iter().any(|e| e.id == t.id) {
                                        open.tracks.push(t.clone());
                                        added_open += 1;
                                    }
                                }
                                open.next_start_1based = next_start;
                                open.exhausted = raw_len == 0
                                    || (raw_len < 50 && added_open == 0)
                                    || open
                                        .meta
                                        .track_count
                                        .is_some_and(|tot| open.tracks.len() >= tot as usize);
                            }
                        }
                        let mut first_new_ctx_idx: Option<usize> = None;
                        if self.play_context_remote_url.as_deref() == Some(url.as_str()) {
                            if total.is_some() {
                                self.play_context_remote_total = total;
                            }
                            let old_len = self.play_context.len();
                            for t in &more_tracks {
                                if !self.play_context.iter().any(|e| e.id == t.id) {
                                    self.play_context.push(t.clone());
                                }
                            }
                            if self.play_context.len() > old_len {
                                first_new_ctx_idx = Some(old_len);
                            }
                            self.play_context_remote_next_start = next_start;
                            self.play_context_remote_exhausted = raw_len == 0
                                || self
                                    .play_context_remote_total
                                    .is_some_and(|tot| self.play_context.len() >= tot as usize);
                        }
                        if was_play_on_load {
                            if let Some(next_idx) = first_new_ctx_idx {
                                self.play_context_index = Some(next_idx);
                                let next_track = self.play_context[next_idx].clone();
                                self.start_track_checked_ex(next_track, None, false);
                                self.maybe_prefetch_remote_context_page();
                            } else if self.library.autoplay {
                                self.play_next_from_autoplay();
                            } else {
                                self.status_text = "Playlist finished".to_string();
                            }
                        } else if added_open > 0 {
                            self.status_text = format!("Loaded +{added_open} playlist tracks");
                        }
                    }
                    Err(err) => {
                        if was_play_on_load && self.library.autoplay {
                            self.play_next_from_autoplay();
                        } else {
                            self.status_text = format!("Load more failed: {}", truncate_text(&err, 32));
                        }
                    }
                }
            }
        }

        // Stream URL resolution events
        let mut resolve_outcome: Option<ResolveOutcome> = None;
        if let Some(rx) = &self.resolve_rx {
            if let Ok(outcome) = rx.try_recv() {
                resolve_outcome = Some(outcome);
            }
        }
        if let Some(outcome) = resolve_outcome {
            if outcome.gen == self.resolve_gen {
                self.resolve_rx = None;
                self.is_resolving = false;
                match outcome.result {
                    Ok(stream) => {
                        let title = outcome.track.title.clone();
                        let cache_id = outcome.track.id.clone();
                        let cache_dur = outcome.track.duration_secs;
                        let cache_url = stream.primary_url.clone();
                        let should_cache = outcome.video_mode == VideoMode::Off
                            && !is_local_track(&outcome.track)
                            && storage::local_track_path(&cache_id).is_none();
                        self.pending_track = None;
                        self.pending_start_pos = None;
                        if let Err(err) = self.mpv.load_resolved_track(
                            outcome.track,
                            stream,
                            outcome.video_mode,
                            outcome.start_pos,
                            outcome.keep_paused,
                        ) {
                            self.error_text = Some(err);
                            self.status_text = "Failed to start playback".to_string();
                        } else {
                            if outcome.start_pos.is_none() && !outcome.keep_paused {
                                self.start_fade_in_if_enabled();
                            } else {
                                self.fade_in_start = None;
                                self.last_faded_vol = None;
                                let _ = self.mpv.set_volume(self.volume);
                            }
                            self.status_text =
                                format!("Playing: {}", truncate_text(&title, 26));
                            if should_cache {
                                storage::maybe_cache_audio_async(
                                    cache_id,
                                    cache_url,
                                    cache_dur,
                                    ytdlp::get_global_proxy(),
                                );
                            }
                            self.prefetch_next_track();
                        }
                    }
                    Err(err) => {
                        if err.eq_ignore_ascii_case("cancelled") {
                            return;
                        }
                        if !outcome.is_retry && !self.retried_current {
                            self.retried_current = true;
                            ytdlp::invalidate_cached_stream(
                                &outcome.track.url,
                                outcome.video_mode != VideoMode::Off,
                            );
                            self.start_resolve_and_play(
                                outcome.track,
                                outcome.video_mode,
                                outcome.start_pos,
                                outcome.keep_paused,
                                true,
                            );
                        } else {
                            self.pending_track = None;
                            self.pending_start_pos = None;
                            self.error_text = Some(err);
                            self.status_text = "Failed to load stream".to_string();
                        }
                    }
                }
            }
        }

        // Offline track download worker events
        let mut dl_events = Vec::new();
        if let Some(rx) = &self.track_dl_rx {
            while let Ok(evt) = rx.try_recv() {
                dl_events.push(evt);
            }
        }
        for evt in dl_events {
            match evt {
                TrackDownloadEvent::Progress(id, frac) => {
                    if let Some((active, prog)) = &mut self.active_download {
                        if active.id == id {
                            *prog = frac.clamp(0.0, 1.0);
                        }
                    }
                }
                TrackDownloadEvent::Finished(track, res) => {
                    if self.active_download.as_ref().map(|(t, _)| t.id.as_str())
                        == Some(track.id.as_str())
                    {
                        self.active_download = None;
                        self.active_dl_cancel = None;
                        self.active_dl_cancelling = false;
                        self.track_dl_rx = None;
                    }
                    self.download_queue.retain(|t| t.id != track.id);
                    match res {
                        Ok(_) => {
                            let title = track.title.clone();
                            self.downloaded_ids.insert(track.id.clone());
                            self.local_tracks.retain(|t| t.id != track.id);
                            self.library.add_download(track);
                            self.downloads_total_bytes = storage::downloads_total_bytes();
                            self.save_lib();
                            self.status_text =
                                format!("Downloaded: {}", truncate_text(&title, 22));
                        }
                        Err(err) if err == ytdlp::DOWNLOAD_CANCELLED_ERR => {
                            self.status_text = format!(
                                "Cancelled download: {}",
                                truncate_text(&track.title, 20)
                            );
                        }
                        Err(err) => {
                            self.error_text = Some(format!("Download failed: {err}"));
                            self.status_text = "Download failed".to_string();
                        }
                    }
                    self.start_next_download();
                }
            }
        }

        // Autoplay / Radio Wave events
        let mut ap_result: Option<(u64, Result<Vec<Track>, String>)> = None;
        if let Some(rx) = &self.autoplay_rx {
            if let Ok(res) = rx.try_recv() {
                ap_result = Some(res);
            }
        }
        if let Some((gen, res)) = ap_result {
            if gen == self.autoplay_gen {
                self.autoplay_rx = None;
                self.is_fetching_autoplay = false;
                match res {
                    Ok(tracks) => {
                        let cur_id = self
                            .pending_track
                            .as_ref()
                            .or(self.player_status.current_track.as_ref())
                            .map(|t| t.id.as_str());
                        for t in tracks {
                            if Some(t.id.as_str()) == cur_id {
                                continue;
                            }
                            if self.autoplay_history.iter().any(|h| h == &t.id) {
                                continue;
                            }
                            if self.autoplay_pool.iter().any(|p| p.id == t.id) {
                                continue;
                            }
                            self.autoplay_pool.push_back(t);
                        }
                        if self.play_autoplay_when_ready {
                            if !self.autoplay_pool.is_empty() {
                                self.play_next_from_autoplay();
                            } else {
                                self.play_autoplay_when_ready = false;
                                self.status_text = "No similar tracks found".to_string();
                            }
                        } else if let Some(first) = self.autoplay_pool.front() {
                            if !is_local_track(first)
                                && storage::local_track_path(&first.id).is_none()
                            {
                                let url = first.url.clone();
                                let video =
                                    self.video_mode != VideoMode::Off && first.supports_video();
                                let cookies = self.library.cookies_browser.clone();
                                thread::spawn(move || {
                                    ytdlp::prefetch_stream(&url, video, cookies.as_deref());
                                });
                            }
                        }
                    }
                    Err(err) => {
                        if self.play_autoplay_when_ready {
                            self.play_autoplay_when_ready = false;
                            self.error_text = Some(format!("Radio: {err}"));
                            self.status_text = "Radio failed".to_string();
                        }
                    }
                }
            }
        }
    }

    fn poll_player(&mut self) {
        self.player_status = self.mpv.poll_status();

        if self.player_status.playing && self.player_status.position > 0.5 {
            self.last_good_position = self.player_status.position;
        }

        // TasteProfile learning: record track completion once past 75%.
        if self.player_status.playing
            && !self.track_completed_recorded
            && self.player_status.duration > 15.0
            && (self.player_status.position / self.player_status.duration) >= 0.75
        {
            if let Some(cur) = self.player_status.current_track.clone() {
                self.track_completed_recorded = true;
                self.library.record_play_complete(&cur);
                self.save_lib();
            }
        }

        if self.player_status.playing && self.player_status.error.is_none() && !self.is_resolving {
            self.error_text = None;
            self.last_mpv_error = None;
        }

        if self.player_status.video_window_closed {
            self.video_mode = VideoMode::Off;
            self.hide_embed_host();
            if let Some(track) = self
                .pending_track
                .clone()
                .or_else(|| self.player_status.current_track.clone())
            {
                let saved_pos = if self.last_good_position > 1.0 {
                    Some(self.last_good_position)
                } else {
                    None
                };
                self.start_resolve_and_play(track, VideoMode::Off, saved_pos, false, false);
                self.status_text = "Video closed — continuing audio".to_string();
            } else {
                self.status_text = "Audio-only mode".to_string();
            }
            return;
        }

        if self.player_status.error != self.last_mpv_error {
            self.last_mpv_error = self.player_status.error.clone();
            if let Some(err) = self.player_status.error.clone() {
                if !self.retried_current {
                    if let Some((track, vmode)) = self.last_error_track.clone() {
                        self.retried_current = true;
                        ytdlp::invalidate_cached_stream(&track.url, vmode != VideoMode::Off);
                        let pos = if self.player_status.position > 1.0 {
                            Some(self.player_status.position)
                        } else {
                            None
                        };
                        self.start_resolve_and_play(track, vmode, pos, false, true);
                        return;
                    }
                }
                self.error_text = Some(err);
                self.status_text = "Playback error".to_string();
            }
        }

        if !self.is_seeking {
            self.seek_draft = self.player_status.position;
        }

        if self.player_status.track_ended {
            self.advance_on_eof();
        }
    }

    fn next_rand(&mut self) -> u64 {
        let mut x = self.rng_state;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.rng_state = x.max(1);
        self.rng_state
    }

    fn pick_shuffle_index(&mut self, exclude: Option<usize>) -> Option<usize> {
        let len = self.queue.len();
        if len == 0 {
            return None;
        }
        if len == 1 {
            return Some(0);
        }
        let candidates: Vec<usize> = (0..len)
            .filter(|&i| Some(i) != exclude && !self.shuffle_history.contains(&i))
            .collect();
        if !candidates.is_empty() {
            let pick = (self.next_rand() as usize) % candidates.len();
            Some(candidates[pick])
        } else {
            self.shuffle_history.clear();
            let pool: Vec<usize> = (0..len).filter(|&i| Some(i) != exclude).collect();
            let pick = (self.next_rand() as usize) % pool.len();
            Some(pool[pick])
        }
    }

    fn pick_context_shuffle_index(&mut self, exclude: Option<usize>) -> Option<usize> {
        let len = self.play_context.len();
        if len == 0 {
            return None;
        }
        if len == 1 {
            return Some(0);
        }
        let candidates: Vec<usize> = (0..len)
            .filter(|&i| Some(i) != exclude && !self.context_shuffle_history.contains(&i))
            .collect();
        if !candidates.is_empty() {
            let pick = (self.next_rand() as usize) % candidates.len();
            Some(candidates[pick])
        } else {
            self.context_shuffle_history.clear();
            let pool: Vec<usize> = (0..len).filter(|&i| Some(i) != exclude).collect();
            let pick = (self.next_rand() as usize) % pool.len();
            Some(pool[pick])
        }
    }

    fn maybe_record_early_skip(&mut self) {
        if self.track_completed_recorded || !self.player_status.playing {
            return;
        }
        let pos = self.player_status.position;
        let dur = self.player_status.duration;
        if pos > 1.5 && pos < 45.0 && (dur <= 0.0 || (pos / dur) < 0.25) {
            if let Some(cur) = self.player_status.current_track.clone() {
                self.library.record_early_skip(&cur);
                self.save_lib();
            }
        }
    }

    fn advance_in_context(&mut self, is_eof: bool) -> bool {
        if self.play_context.is_empty() {
            return false;
        }
        if self.library.shuffle {
            if let Some(next) = self.pick_context_shuffle_index(self.play_context_index) {
                if !is_eof
                    || self.library.repeat == RepeatMode::All
                    || self.context_shuffle_history.len() + 1 < self.play_context.len()
                {
                    if let Some(prev) = self.play_context_index {
                        if prev != next && !self.context_shuffle_history.contains(&prev) {
                            self.context_shuffle_history.push(prev);
                        }
                    }
                    self.play_context_index = Some(next);
                    let track = self.play_context[next].clone();
                    self.start_track_checked_ex(track, None, false);
                    return true;
                }
            }
            return false;
        }
        match self.play_context_index {
            Some(i) if i + 1 < self.play_context.len() => {
                let next = i + 1;
                self.play_context_index = Some(next);
                let track = self.play_context[next].clone();
                self.start_track_checked_ex(track, None, false);
                self.maybe_prefetch_remote_context_page();
                true
            }
            Some(_)
                if self.play_context_remote_url.is_some()
                    && !self.play_context_remote_exhausted
                    && self
                        .play_context_remote_total
                        .map_or(true, |tot| self.play_context.len() < tot as usize) =>
            {
                if let Some(url) = self.play_context_remote_url.clone() {
                    let next_start = self.play_context_remote_next_start;
                    self.load_more_remote_playlist(url, next_start, true);
                    return true;
                }
                false
            }
            Some(_) if self.library.repeat == RepeatMode::All => {
                self.play_context_index = Some(0);
                let track = self.play_context[0].clone();
                self.start_track_checked_ex(track, None, false);
                true
            }
            _ => false,
        }
    }

    fn advance_on_eof(&mut self) {
        if self.library.repeat == RepeatMode::One {
            if let Some(idx) = self.current_queue_index {
                self.play_queue_index(idx);
            } else if let Some(track) = self.player_status.current_track.clone() {
                self.start_track_checked_ex(track, None, true);
            }
            return;
        }

        // Priority 1: Manual Queue (if currently in queue with more tracks, or user queued items)
        if !self.queue.is_empty() {
            if let Some(i) = self.current_queue_index {
                if self.library.shuffle {
                    if let Some(next) = self.pick_shuffle_index(Some(i)) {
                        if self.library.repeat == RepeatMode::All
                            || self.shuffle_history.len() + 1 < self.queue.len()
                        {
                            self.play_queue_index(next);
                            return;
                        }
                    }
                } else if i + 1 < self.queue.len() {
                    self.play_queue_index(i + 1);
                    return;
                } else if self.library.repeat == RepeatMode::All {
                    self.play_queue_index(0);
                    return;
                }
            } else {
                // User explicitly added track(s) to Queue while playing from context!
                self.play_queue_index(0);
                return;
            }
        }

        // Priority 2: Active Play Context (Mix / Playlist / Liked / Downloads / Discover)
        if self.advance_in_context(true) {
            return;
        }

        // Priority 3: Autoplay Wave
        if self.library.autoplay {
            self.play_next_from_autoplay();
        } else {
            self.status_text = "Queue finished".to_string();
        }
    }

    fn start_track_checked(&mut self, track: Track, queue_index: Option<usize>) {
        self.start_track_checked_ex(track, queue_index, false);
    }

    fn start_track_checked_ex(
        &mut self,
        track: Track,
        queue_index: Option<usize>,
        from_autoplay: bool,
    ) {
        if !self.tools_ready {
            self.error_text = Some("Download yt-dlp.exe and mpv.exe first.".into());
            return;
        }

        let eff_mode = self.effective_video_mode(&track, self.video_mode);

        if self.is_resolving
            && self.pending_track.as_ref().map(|t| &t.id) == Some(&track.id)
            && self.pending_video_mode == eff_mode
        {
            return;
        }

        if !self.is_resolving
            && self.player_status.current_track.as_ref().map(|t| &t.id) == Some(&track.id)
            && self.player_status.playing
            && self.player_status.video_mode == eff_mode
        {
            self.toggle_play_pause();
            return;
        }

        if let (Some(prev), Some(index)) = (self.current_queue_index, queue_index) {
            if prev != index && !self.shuffle_history.contains(&prev) {
                self.shuffle_history.push(prev);
            }
        }

        // Record artist co-occurrence transition when moving from a listened track (not an early skip)
        if let Some(prev_track) = self.player_status.current_track.clone() {
            if prev_track.id != track.id {
                let pos = self.player_status.position;
                let dur = self.player_status.duration;
                let was_early_skip = !self.track_completed_recorded
                    && self.player_status.playing
                    && pos > 1.5
                    && pos < 45.0
                    && (dur <= 0.0 || (pos / dur) < 0.25);
                let listened_enough = self.track_completed_recorded
                    || !self.player_status.playing
                    || pos >= 20.0
                    || (dur > 0.0 && (pos / dur) >= 0.25);
                if !was_early_skip && listened_enough {
                    self.library.record_transition(&prev_track, &track);
                }
            }
        }

        self.current_queue_index = queue_index;
        self.current_from_autoplay = from_autoplay;
        if !from_autoplay {
            self.radio_seed_track = None;
            self.radio_seed_title = None;
        }
        self.track_completed_recorded = false;
        self.record_play_history(&track);
        self.record_autoplay_history(&track.id, &track.title);
        self.library.record_play_start(&track);
        self.save_lib();

        if !from_autoplay {
            self.play_autoplay_when_ready = false;
            self.autoplay_pool.clear();
            self.autoplay_gen = self.autoplay_gen.wrapping_add(1);
            self.autoplay_rx = None;
            self.is_fetching_autoplay = false;
            if self.library.autoplay {
                self.ensure_autoplay_prefetched(&track, false);
            }
        }

        self.start_resolve_and_play(track, eff_mode, None, false, false);
    }

    fn play_from_context(&mut self, tracks: Vec<Track>, index: usize, context_name: &str) {
        let Some(track) = tracks.get(index).cloned() else {
            return;
        };
        if self.player_status.current_track.as_ref().map(|t| &t.id) != Some(&track.id) {
            self.maybe_record_early_skip();
        }
        self.play_context = tracks;
        self.play_context_index = Some(index);
        self.play_context_name = Some(context_name.to_string());
        self.play_context_remote_url = None;
        self.play_context_remote_next_start = 1;
        self.play_context_remote_total = None;
        self.play_context_remote_exhausted = true;
        self.play_context_loading_more = false;
        self.play_context_play_on_load = false;
        self.context_shuffle_history.clear();
        self.start_track_checked_ex(track, None, false);
    }

    fn play_from_remote_playlist(&mut self, opened: &OpenedRemotePlaylist, index: usize) {
        self.play_from_context(opened.tracks.clone(), index, &opened.meta.title);
        self.play_context_remote_url = Some(opened.meta.url.clone());
        self.play_context_remote_next_start = opened.next_start_1based;
        self.play_context_remote_total = opened.meta.track_count;
        self.play_context_remote_exhausted = opened.exhausted;
        self.play_context_loading_more = opened.loading_more;
        self.play_context_play_on_load = false;
        self.maybe_prefetch_remote_context_page();
    }

    fn play_queue_index(&mut self, index: usize) {
        let Some(track) = self.queue.get(index).cloned() else {
            return;
        };
        self.start_track_checked(track, Some(index));
    }

    fn play_track_now(&mut self, track: Track) {
        if self.player_status.current_track.as_ref().map(|t| &t.id) != Some(&track.id) {
            self.maybe_record_early_skip();
        }
        let existing = self.queue.iter().position(|t| t.id == track.id);
        self.start_track_checked(track, existing);
    }

    fn enqueue_track(&mut self, track: Track) {
        let title = track.title.clone();
        self.queue.push(track);
        self.status_text = format!("Queued: {}", truncate_text(&title, 28));
        self.prefetch_next_track();
    }

    fn play_list(&mut self, tracks: Vec<Track>, shuffle_start: bool, now: f64) {
        if tracks.is_empty() {
            return;
        }
        self.queue = tracks;
        self.shuffle_history.clear();
        self.set_nav(NavView::Queue, now);
        if shuffle_start {
            self.library.shuffle = true;
            self.save_lib();
            let start = (self.next_rand() as usize) % self.queue.len();
            self.play_queue_index(start);
        } else {
            self.play_queue_index(0);
        }
    }

    fn enqueue_list(&mut self, tracks: Vec<Track>) {
        if tracks.is_empty() {
            return;
        }
        let n = tracks.len();
        self.queue.extend(tracks);
        self.status_text = format!("Added {n} tracks to queue");
        self.prefetch_next_track();
    }

    fn play_prev(&mut self) {
        let has_active_track =
            self.pending_track.is_some() || self.player_status.current_track.is_some();

        if self.player_status.position > 3.0 && has_active_track {
            let _ = self.mpv.seek(0.0);
            self.seek_draft = 0.0;
            return;
        }

        if self.play_history.len() >= 2 {
            let left_track = self.play_history.pop();
            let was_from_wave = self.current_from_autoplay;
            if let Some(prev_track) = self.play_history.last().cloned() {
                if was_from_wave {
                    if let Some(left) = left_track {
                        if !self.autoplay_pool.iter().any(|t| t.id == left.id) {
                            self.autoplay_pool.push_front(left);
                        }
                    }
                }
                self.current_queue_index = self.queue.iter().position(|t| t.id == prev_track.id);
                if let Some(c_idx) = self.play_context.iter().position(|t| t.id == prev_track.id) {
                    self.play_context_index = Some(c_idx);
                }
                self.current_from_autoplay = false;
                self.play_autoplay_when_ready = false;
                self.track_completed_recorded = false;
                let eff_mode = self.effective_video_mode(&prev_track, self.video_mode);
                self.start_resolve_and_play(prev_track, eff_mode, None, false, false);
                return;
            }
        }

        // Previous in active play_context (playlist / mix / liked / downloads / discover)
        if !self.play_context.is_empty() {
            if let Some(i) = self.play_context_index {
                let prev = if i > 0 {
                    Some(i - 1)
                } else if self.library.repeat == RepeatMode::All {
                    Some(self.play_context.len() - 1)
                } else {
                    None
                };
                if let Some(p_idx) = prev {
                    self.play_context_index = Some(p_idx);
                    let track = self.play_context[p_idx].clone();
                    self.track_completed_recorded = false;
                    let eff_mode = self.effective_video_mode(&track, self.video_mode);
                    self.start_resolve_and_play(track, eff_mode, None, false, false);
                    return;
                }
            }
        }

        if !self.queue.is_empty() {
            if self.library.shuffle {
                if let Some(prev) = self.shuffle_history.pop() {
                    if prev < self.queue.len() {
                        self.current_queue_index = Some(prev);
                        let track = self.queue[prev].clone();
                        let eff_mode = self.effective_video_mode(&track, self.video_mode);
                        self.start_resolve_and_play(track, eff_mode, None, false, false);
                        return;
                    }
                }
            }
            let prev = match self.current_queue_index {
                Some(i) if i > 0 => i - 1,
                Some(_) if self.library.repeat == RepeatMode::All => self.queue.len() - 1,
                _ => 0,
            };
            self.play_queue_index(prev);
            return;
        }

        if has_active_track {
            let _ = self.mpv.seek(0.0);
            self.seek_draft = 0.0;
        }
    }

    fn play_next(&mut self) {
        self.maybe_record_early_skip();

        // Priority 1: Manual Queue
        if !self.queue.is_empty() {
            if self.library.shuffle && self.current_queue_index.is_some() {
                if let Some(next) = self.pick_shuffle_index(self.current_queue_index) {
                    self.play_queue_index(next);
                    return;
                }
            }
            match self.current_queue_index {
                Some(i) if i + 1 < self.queue.len() => {
                    self.play_queue_index(i + 1);
                    return;
                }
                Some(_) if self.library.repeat == RepeatMode::All => {
                    self.play_queue_index(0);
                    return;
                }
                None => {
                    self.play_queue_index(0);
                    return;
                }
                Some(_) => {}
            }
        }

        // Priority 2: Active Play Context (Mix / Playlist / Liked / Downloads / Discover)
        if self.advance_in_context(false) {
            return;
        }

        // Priority 3: Autoplay Wave
        if self.library.autoplay {
            self.play_next_from_autoplay();
        } else {
            self.status_text = "Queue finished".to_string();
        }
    }

    fn toggle_play_pause(&mut self) {
        if self.is_resolving {
            return;
        }
        if self.player_status.current_track.is_some() {
            if let Err(err) = self.mpv.toggle_pause() {
                self.error_text = Some(err);
            }
        } else if !self.queue.is_empty() {
            let idx = self.current_queue_index.unwrap_or(0).min(self.queue.len() - 1);
            self.play_queue_index(idx);
        }
    }

    fn cycle_repeat(&mut self) {
        self.library.repeat = match self.library.repeat {
            RepeatMode::Off => RepeatMode::All,
            RepeatMode::All => RepeatMode::One,
            RepeatMode::One => RepeatMode::Off,
        };
        self.save_lib();
        self.status_text = match self.library.repeat {
            RepeatMode::Off => "Repeat: Off",
            RepeatMode::All => "Repeat: All",
            RepeatMode::One => "Repeat: One",
        }
        .to_string();
    }

    fn toggle_shuffle(&mut self) {
        self.library.shuffle = !self.library.shuffle;
        self.shuffle_history.clear();
        self.save_lib();
        self.status_text = if self.library.shuffle {
            "Shuffle: On".to_string()
        } else {
            "Shuffle: Off".to_string()
        };
    }

    fn set_volume_persisted(&mut self, vol: u8) {
        let clamped = vol.min(100);
        self.volume = clamped;
        if clamped > 0 {
            self.pre_mute_volume = clamped;
        }
        self.fade_in_start = None;
        self.last_faded_vol = None;
        self.library.volume = clamped;
        self.volume_dirty = true;
        let _ = self.mpv.set_volume(clamped);
    }

    fn toggle_mute(&mut self) {
        if self.volume > 0 {
            self.pre_mute_volume = self.volume;
            self.set_volume_persisted(0);
        } else {
            let restore = self.pre_mute_volume.max(50);
            self.set_volume_persisted(restore);
        }
        self.save_lib();
        self.volume_dirty = false;
    }

    fn apply_proxy_settings(&mut self, reload_current: bool) {
        let prev = ytdlp::get_global_proxy();
        let (next, source) = ytdlp::resolve_effective_proxy(
            self.library.auto_proxy,
            self.library.proxy_enabled,
            &self.library.proxy_url,
        );
        self.detected_proxy = next.clone();
        self.proxy_source = source;
        self.save_lib();

        if prev == next {
            return;
        }

        ytdlp::set_global_proxy(next.clone());
        self.mpv.set_proxy(next.clone());
        self.thumbnails.retry_failed();

        self.status_text = match (&next, source) {
            (Some(p), src) => format!("Proxy ({src}): {}", truncate_text(p, 20)),
            (None, _) => "Proxy: Direct".to_string(),
        };

        if reload_current {
            if let Some(track) = self
                .pending_track
                .clone()
                .or_else(|| self.player_status.current_track.clone())
            {
                let eff_mode = self.effective_video_mode(&track, self.video_mode);
                let is_offline_audio =
                    eff_mode == VideoMode::Off && storage::local_track_path(&track.id).is_some();
                if !is_offline_audio {
                    let saved_pos = self.pending_start_pos.or_else(|| {
                        if self.player_status.position > 1.0 {
                            Some(self.player_status.position)
                        } else if self.last_good_position > 1.0 {
                            Some(self.last_good_position)
                        } else {
                            None
                        }
                    });
                    let was_paused = self.player_status.paused;
                    ytdlp::invalidate_cached_stream(&track.url, eff_mode != VideoMode::Off);
                    self.start_resolve_and_play(track, eff_mode, saved_pos, was_paused, false);
                }
            }
        }
    }

    fn save_lib(&mut self) {
        if let Err(err) = storage::save_library(&self.library) {
            self.error_text = Some(format!("Failed to save library: {err}"));
        }
    }

    fn toggle_favorite(&mut self, track: Track) {
        let added = self.library.toggle_favorite(track.clone());
        self.library.record_like(&track, added);
        self.save_lib();
        self.status_text = if added {
            format!("Liked: {}", truncate_text(&track.title, 26))
        } else {
            format!("Unliked: {}", truncate_text(&track.title, 24))
        };
    }

    fn dislike_track(&mut self, track: Track) {
        let id = track.id.clone();
        self.library.record_dislike(&track);
        self.save_lib();

        // Hide immediately across all feeds, queue & radio pools
        self.search_results.retain(|t| t.id != id);
        self.for_you_feed.quick_picks.retain(|t| t.id != id);
        self.for_you_feed.tracks.retain(|t| t.id != id);
        for m in &mut self.for_you_feed.mixes {
            m.tracks.retain(|t| t.id != id);
        }
        self.autoplay_pool.retain(|t| t.id != id);
        while let Some(q_pos) = self.queue.iter().position(|t| t.id == id) {
            self.remove_from_queue(q_pos);
        }
        if let Some(pos) = self.play_context.iter().position(|t| t.id == id) {
            self.play_context.remove(pos);
            if let Some(cur) = self.play_context_index {
                if pos < cur {
                    self.play_context_index = Some(cur - 1);
                } else if pos == cur {
                    self.play_context_index = if self.play_context.is_empty() {
                        None
                    } else {
                        Some(cur.min(self.play_context.len() - 1))
                    };
                }
            }
        }
        let _ = storage::save_for_you_cache(&self.for_you_feed);

        let is_active = self.pending_track.as_ref().map(|t| &t.id) == Some(&id)
            || self.player_status.current_track.as_ref().map(|t| &t.id) == Some(&id);
        if is_active {
            // Avoid double-penalizing as early skip since we already recorded dislike.
            self.track_completed_recorded = true;
            self.play_next();
        }
        self.status_text = format!("Not interested: {}", truncate_text(&track.title, 20));
    }

    fn move_queue_item(&mut self, idx: usize, delta: isize) {
        let target = idx as isize + delta;
        if target < 0 || target >= self.queue.len() as isize {
            return;
        }
        let target = target as usize;
        self.queue.swap(idx, target);
        if let Some(cur) = self.current_queue_index {
            if cur == idx {
                self.current_queue_index = Some(target);
            } else if cur == target {
                self.current_queue_index = Some(idx);
            }
        }
    }

    fn remove_from_queue(&mut self, idx: usize) {
        if idx >= self.queue.len() {
            return;
        }
        self.queue.remove(idx);
        self.shuffle_history.retain(|&i| i != idx);
        for h in &mut self.shuffle_history {
            if *h > idx {
                *h -= 1;
            }
        }
        if let Some(cur) = self.current_queue_index {
            if idx < cur {
                self.current_queue_index = Some(cur - 1);
            } else if idx == cur {
                if self.queue.is_empty() {
                    ytdlp::cancel_active_resolve();
                    self.resolve_gen = self.resolve_gen.wrapping_add(1);
                    self.resolve_rx = None;
                    self.is_resolving = false;
                    self.pending_track = None;
                    self.pending_start_pos = None;
                    self.last_good_position = 0.0;
                    self.current_queue_index = None;
                    let _ = self.mpv.stop();
                } else {
                    let next = cur.min(self.queue.len() - 1);
                    self.play_queue_index(next);
                }
            }
        }
    }

    fn clear_queue(&mut self) {
        ytdlp::cancel_active_resolve();
        self.resolve_gen = self.resolve_gen.wrapping_add(1);
        self.resolve_rx = None;
        self.is_resolving = false;
        self.pending_track = None;
        self.pending_start_pos = None;
        self.last_good_position = 0.0;
        self.queue.clear();
        self.shuffle_history.clear();
        self.current_queue_index = None;
        let _ = self.mpv.stop();
        self.status_text = "Queue cleared".to_string();
    }

    fn handle_shortcuts(&mut self, ctx: &egui::Context) {
        if self.pending_delete.is_some() {
            return;
        }
        if self.fx_drawer_open && ctx.input(|i| i.key_pressed(Key::Escape)) {
            self.fx_drawer_open = false;
            self.last_frame_instant = Instant::now();
            return;
        }
        if self.now_playing_open && ctx.input(|i| i.key_pressed(Key::Escape)) {
            let now = ctx.input(|i| i.time);
            self.set_now_playing_open(false, now);
            return;
        }
        let ctrl_k = ctx.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, Key::K));
        if ctrl_k {
            self.focus_search_next = true;
            return;
        }

        if ctx.wants_keyboard_input() {
            return;
        }

        let (space, left, right, up, down, mute) = ctx.input(|i| {
            (
                i.key_pressed(Key::Space),
                i.key_pressed(Key::ArrowLeft),
                i.key_pressed(Key::ArrowRight),
                i.key_pressed(Key::ArrowUp),
                i.key_pressed(Key::ArrowDown),
                i.key_pressed(Key::M),
            )
        });

        if space {
            self.toggle_play_pause();
        }
        if left && self.player_status.current_track.is_some() {
            let target = (self.player_status.position - 5.0).max(0.0);
            self.seek_draft = target;
            let _ = self.mpv.seek(target);
        }
        if right && self.player_status.current_track.is_some() {
            let max_d = self.player_status.duration.max(0.0);
            let target = (self.player_status.position + 5.0).min(if max_d > 0.0 {
                max_d
            } else {
                self.player_status.position + 5.0
            });
            self.seek_draft = target;
            let _ = self.mpv.seek(target);
        }
        if up {
            let next = self.volume.saturating_add(5).min(100);
            self.set_volume_persisted(next);
            self.save_lib();
            self.volume_dirty = false;
        }
        if down {
            let next = self.volume.saturating_sub(5);
            self.set_volume_persisted(next);
            self.save_lib();
            self.volume_dirty = false;
        }
        if mute {
            self.toggle_mute();
        }
    }

    // ---- Rendering ----

    fn draw_player_dock(&mut self, ctx: &egui::Context, now: f64) {
        let pal = self.pal;
        let anim = self.library.animations_enabled;

        egui::TopBottomPanel::bottom("player_dock")
            .exact_height(DOCK_HEIGHT)
            .show_separator_line(false)
            .frame(Frame::NONE.fill(OLED_BLACK).inner_margin(Margin::ZERO))
            .show(ctx, |ui| {
                let bar_rect = ui.max_rect();
                ui.painter().line_segment(
                    [bar_rect.left_top(), bar_rect.right_top()],
                    Stroke::new(1.0_f32, HAIRLINE),
                );

                let inner_rect = Rect::from_min_max(
                    pos2(bar_rect.left() + 16.0, bar_rect.top() + 10.0),
                    pos2(bar_rect.right() - 16.0, bar_rect.bottom() - 10.0),
                );
                // Exact 3-column geometry: 0.0px center drift AND guaranteed 16px right margin!
                let total_w = inner_rect.width().max(320.0);
                let max_side = ((total_w - 220.0 - 16.0) * 0.5).max(110.0);
                let side_w = (total_w * 0.31).min(max_side).min(330.0);
                let center_w = (total_w - side_w * 2.0 - 16.0).max(160.0);
                let left_w = side_w;
                let right_w = side_w;

                let left_rect = Rect::from_min_size(
                    inner_rect.left_top(),
                    vec2(left_w, inner_rect.height()),
                );
                let center_rect = Rect::from_min_size(
                    pos2(left_rect.right() + 8.0, inner_rect.top()),
                    vec2(center_w, inner_rect.height()),
                );
                let right_rect = Rect::from_min_size(
                    pos2(center_rect.right() + 8.0, inner_rect.top()),
                    vec2(right_w, inner_rect.height()),
                );

                // LEFT: Sharp square artwork (44x44, r=0) + Title/Artist + Badge + Mini Vis + Heart + Download
                {
                    let mut left_ui = ui.new_child(
                        egui::UiBuilder::new()
                            .max_rect(left_rect)
                            .layout(Layout::left_to_right(Align::Center)),
                    );
                    left_ui.set_clip_rect(left_rect);
                    let ui = &mut left_ui;
                    ui.spacing_mut().item_spacing.x = 8.0;
                    let art_size = 44.0;
                    let (art_rect, art_resp) =
                        ui.allocate_exact_size(Vec2::splat(art_size), Sense::click());

                    let display_track = self
                        .pending_track
                        .clone()
                        .or_else(|| self.player_status.current_track.clone());

                            if let Some(track) = display_track {
                                let art_resp = art_resp
                                    .on_hover_cursor(CursorIcon::PointingHand)
                                    .on_hover_text(if self.now_playing_open {
                                        "Close Now Playing (Esc)"
                                    } else {
                                        "Open Now Playing"
                                    });
                                self.request_thumb(&track, now);
                                let is_playing =
                                    self.player_status.playing && !self.player_status.paused;
                                let alpha = self.thumb_alpha(&track.id, now);
                                draw_thumbnail(
                                    ui,
                                    art_rect,
                                    self.thumbnails.get(&track.id),
                                    0.0,
                                    alpha,
                                    false,
                                    false,
                                    false,
                                    now,
                                    &pal,
                                );
                                ui.painter().rect_stroke(
                                    art_rect,
                                    CornerRadius::ZERO,
                                    Stroke::new(1.0_f32, HAIRLINE),
                                    StrokeKind::Inside,
                                );
                                if is_playing {
                                    ui.painter().circle_filled(
                                        pos2(art_rect.right() - 5.0, art_rect.top() + 5.0),
                                        2.5,
                                        pal.primary,
                                    );
                                }
                                if art_resp.hovered() {
                                    ui.painter().rect_filled(
                                        art_rect,
                                        CornerRadius::ZERO,
                                        Color32::from_rgba_unmultiplied(0, 0, 0, 175),
                                    );
                                    paint_chevron(
                                        ui.painter(),
                                        art_rect.center(),
                                        5.6,
                                        self.now_playing_open,
                                        pal.on_surface,
                                    );
                                }
                                let mut toggle_np = art_resp.clicked();

                                let right_icons_w = 112.0;
                                let text_w = (ui.available_width() - right_icons_w).max(40.0);
                                let loading_this = self.is_resolving
                                    && self.pending_track.as_ref().map(|t| &t.id)
                                        == Some(&track.id);
                                let buffering_this = !loading_this
                                    && (self.player_status.buffering
                                        || (self.player_status.playing
                                            && !self.player_status.paused
                                            && self.player_status.position <= 0.05
                                            && self.player_status.buffered_until <= 0.1));
                                let text_resp = ui.allocate_ui_with_layout(
                                    vec2(text_w, 42.0),
                                    Layout::top_down(Align::LEFT),
                                    |ui| {
                                        ui.spacing_mut().item_spacing.y = 3.0;
                                        let title_lbl = ui
                                            .add(
                                                egui::Label::new(
                                                    RichText::new(&track.title)
                                                        .font(self.bold_font(12.8))
                                                        .color(if self.now_playing_open {
                                                            pal.primary
                                                        } else {
                                                            pal.on_surface
                                                        }),
                                                )
                                                .truncate()
                                                .sense(Sense::click()),
                                            )
                                            .on_hover_cursor(CursorIcon::PointingHand)
                                            .on_hover_text(&track.title);
                                        if title_lbl.clicked() {
                                            toggle_np = true;
                                        }
                                        ui.horizontal(|ui| {
                                            ui.spacing_mut().item_spacing.x = 6.0;
                                            let is_offline =
                                                storage::local_track_path(&track.id).is_some();
                                            let live_audio = self
                                                .player_status
                                                .current_track
                                                .as_ref()
                                                .filter(|ct| {
                                                    ct.id == track.id && !self.is_resolving
                                                })
                                                .map(|_| &self.player_status);
                                            draw_tech_audio_badge(
                                                ui,
                                                &track,
                                                is_offline,
                                                live_audio,
                                                false,
                                                &pal,
                                            );
                                            let buf_owned: String;
                                            let sub = if loading_this {
                                                "Resolving stream..."
                                            } else if buffering_this {
                                                if let Some(pct) =
                                                    self.player_status.cache_buffering_state
                                                {
                                                    buf_owned = format!(
                                                        "Buffering {}%...",
                                                        pct.round().clamp(0.0, 100.0) as u32
                                                    );
                                                    buf_owned.as_str()
                                                } else {
                                                    "Buffering..."
                                                }
                                            } else if track.channel.is_empty() {
                                                match track.effective_source() {
                                                    MediaSource::YouTube => "YouTube",
                                                    MediaSource::SoundCloud => "SoundCloud",
                                                }
                                            } else {
                                                track.channel.as_str()
                                            };
                                            let sub_col = if loading_this || buffering_this {
                                                pal.primary
                                            } else {
                                                pal.on_surface_variant
                                            };
                                            ui.add(
                                                egui::Label::new(
                                                    RichText::new(sub).size(11.0).color(sub_col),
                                                )
                                                .truncate(),
                                            );
                                        });
                                    },
                                );
                                let _ = text_resp;
                                if toggle_np {
                                    self.toggle_now_playing(now);
                                }

                                // Compact 7-bar live mini visualizer
                                if self.library.visualizer_enabled {
                                    paint_mini_visualizer(
                                        ui,
                                        &self.vis_bars,
                                        &self.vis_peaks,
                                        &pal,
                                    );
                                }

                                let is_fav = self.library.is_favorite(&track.id);
                                if icon_button(
                                    ui,
                                    vec2(26.0, 26.0),
                                    if is_fav {
                                        "Remove from Liked Songs"
                                    } else {
                                        "Save to Liked Songs"
                                    },
                                    &pal,
                                    anim,
                                    |p, r, hov| {
                                        let col = if is_fav {
                                            pal.primary
                                        } else if hov {
                                            pal.on_surface
                                        } else {
                                            pal.text_dim
                                        };
                                        paint_heart(p, r.center(), 7.0, is_fav, col);
                                    },
                                )
                                .clicked()
                                {
                                    self.toggle_favorite(track.clone());
                                }

                                let dl_state = self.download_state(&track.id);
                                if draw_download_icon_btn(ui, dl_state, now as f32, &pal, anim) {
                                    self.queue_track_download(track);
                                }
                            } else {
                                draw_thumbnail(
                                    ui, art_rect, None, 0.0, 1.0, false, false, false, now, &pal,
                                );
                                ui.painter().rect_stroke(
                                    art_rect,
                                    CornerRadius::ZERO,
                                    Stroke::new(1.0_f32, HAIRLINE),
                                    StrokeKind::Inside,
                                );
                                ui.allocate_ui_with_layout(
                                    vec2(ui.available_width(), 38.0),
                                    Layout::top_down(Align::LEFT),
                                    |ui| {
                                        ui.spacing_mut().item_spacing.y = 2.0;
                                        ui.label(
                                            RichText::new("Nothing playing")
                                                .font(self.bold_font(12.8))
                                                .color(pal.on_surface_variant),
                                        );
                                        ui.label(
                                            RichText::new("Pick a track to start")
                                                .size(11.0)
                                                .color(pal.text_dim),
                                        );
                                    },
                                );
                            }
                }

                // CENTER: Mathematically centered 2 — [PLAY] — 2 transport + 2px Seek Bar
                {
                    let mut center_ui = ui.new_child(
                        egui::UiBuilder::new()
                            .max_rect(center_rect)
                            .layout(Layout::top_down(Align::Center)),
                    );
                    center_ui.set_clip_rect(center_rect);
                    let ui = &mut center_ui;
                    ui.spacing_mut().item_spacing.y = 6.0;

                            let time = now as f32;
                            let is_playing =
                                self.player_status.playing && !self.player_status.paused;
                            let is_loading = self.is_resolving || self.player_status.buffering;

                            // Allocate full center_w and place Play/Pause strictly at row_rect.center()!
                            let (row_rect, _) =
                                ui.allocate_exact_size(vec2(center_w, 40.0), Sense::hover());
                            let cx = row_rect.center().x;
                            let cy = row_rect.center().y;
                            let step1 = 42.0; // Play -> Prev / Next
                            let step2 = 34.0; // Prev -> Shuffle / Next -> Repeat

                            // Shuffle (cx - step1 - step2)
                            let shuf_r =
                                Rect::from_center_size(pos2(cx - step1 - step2, cy), Vec2::splat(28.0));
                            let shuf_on = self.library.shuffle;
                            if dock_placed_icon_btn(
                                ui,
                                shuf_r,
                                "dock_shuffle",
                                if shuf_on { "Shuffle: On" } else { "Shuffle: Off" },
                                &pal,
                                |p, r, hov| {
                                    let c = if shuf_on || hov {
                                        pal.on_surface
                                    } else {
                                        pal.on_surface_variant
                                    };
                                    paint_shuffle(p, r.center() - vec2(0.0, 1.5), 7.0, c);
                                    if shuf_on {
                                        p.circle_filled(
                                            pos2(r.center().x, r.bottom() + 0.5),
                                            1.8,
                                            pal.primary,
                                        );
                                    }
                                },
                            ) {
                                self.toggle_shuffle();
                            }

                            // Prev (cx - step1)
                            let prev_r =
                                Rect::from_center_size(pos2(cx - step1, cy), Vec2::splat(28.0));
                            if dock_placed_icon_btn(
                                ui,
                                prev_r,
                                "dock_prev",
                                "Previous / restart",
                                &pal,
                                |p, r, hov| {
                                    paint_skip(
                                        p,
                                        r.center(),
                                        7.2,
                                        false,
                                        if hov {
                                            pal.on_surface
                                        } else {
                                            pal.on_surface_variant
                                        },
                                    );
                                },
                            ) {
                                self.play_prev();
                            }

                            // Play/Pause strictly at (cx, cy) — 0.0px drift!
                            let play_rect =
                                Rect::from_center_size(pos2(cx, cy), Vec2::splat(38.0));
                            let play_resp = ui
                                .interact(play_rect, Id::new("dock_play_btn"), Sense::click())
                                .on_hover_cursor(CursorIcon::PointingHand)
                                .on_hover_text(if is_playing {
                                    "Pause (Space)"
                                } else {
                                    "Play (Space)"
                                });
                            let fab_rect = if play_resp.is_pointer_button_down_on() {
                                play_rect.shrink(1.0)
                            } else {
                                play_rect
                            };
                            let p = ui.painter();
                            p.rect_filled(
                                fab_rect,
                                CornerRadius::same(2),
                                if play_resp.hovered() {
                                    Color32::WHITE
                                } else {
                                    pal.on_surface
                                },
                            );
                            if is_loading {
                                paint_spinner_arc(
                                    p,
                                    fab_rect.center(),
                                    15.0,
                                    time * 5.0,
                                    pal.primary,
                                );
                            }
                            if is_playing {
                                paint_pause_bars(p, fab_rect.center(), 6.8, OLED_BLACK);
                                p.circle_filled(
                                    pos2(fab_rect.right() - 5.0, fab_rect.top() + 5.0),
                                    2.2,
                                    pal.primary,
                                );
                            } else {
                                paint_play_triangle(
                                    p,
                                    fab_rect.center() + vec2(1.4, 0.0),
                                    7.0,
                                    OLED_BLACK,
                                );
                            }
                            if play_resp.clicked() {
                                self.toggle_play_pause();
                            }

                            // Next (cx + step1)
                            let next_r =
                                Rect::from_center_size(pos2(cx + step1, cy), Vec2::splat(28.0));
                            if dock_placed_icon_btn(
                                ui,
                                next_r,
                                "dock_next",
                                "Next track",
                                &pal,
                                |p, r, hov| {
                                    paint_skip(
                                        p,
                                        r.center(),
                                        7.2,
                                        true,
                                        if hov {
                                            pal.on_surface
                                        } else {
                                            pal.on_surface_variant
                                        },
                                    );
                                },
                            ) {
                                self.play_next();
                            }

                            // Repeat (cx + step1 + step2)
                            let rep = self.library.repeat;
                            let rep_tip = match rep {
                                RepeatMode::Off => "Repeat: Off",
                                RepeatMode::All => "Repeat: All",
                                RepeatMode::One => "Repeat: One",
                            };
                            let rep_r = Rect::from_center_size(
                                pos2(cx + step1 + step2, cy),
                                Vec2::splat(28.0),
                            );
                            if dock_placed_icon_btn(
                                ui,
                                rep_r,
                                "dock_repeat",
                                rep_tip,
                                &pal,
                                |p, r, hov| {
                                    let active = rep != RepeatMode::Off;
                                    let c = if active || hov {
                                        pal.on_surface
                                    } else {
                                        pal.on_surface_variant
                                    };
                                    paint_repeat(
                                        p,
                                        r.center() - vec2(0.0, 1.5),
                                        7.0,
                                        rep == RepeatMode::One,
                                        c,
                                    );
                                    if active {
                                        p.circle_filled(
                                            pos2(r.center().x, r.bottom() + 0.5),
                                            1.8,
                                            pal.primary,
                                        );
                                    }
                                },
                            ) {
                                self.cycle_repeat();
                            }

                            // M3 Seek Bar
                            let duration = self.player_status.duration.max(0.0);
                            let has_duration =
                                duration > 0.5 && self.player_status.current_track.is_some();
                            let pos = if self.is_seeking {
                                self.seek_draft
                            } else {
                                self.player_status.position
                            }
                            .clamp(0.0, if has_duration { duration } else { 1.0 });

                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 8.0;
                                let time_w = 34.0;
                                ui.add_sized(
                                    [time_w, 18.0],
                                    egui::Label::new(
                                        RichText::new(format_time(pos))
                                            .size(10.5)
                                            .monospace()
                                            .color(pal.text_dim),
                                    ),
                                );

                                let bar_w = (center_w - time_w * 2.0 - 20.0).max(60.0);
                                let frac = if has_duration {
                                    (pos / duration) as f32
                                } else {
                                    0.0
                                };
                                let buffered_frac = if has_duration
                                    && self.player_status.buffered_until > 0.0
                                {
                                    Some((self.player_status.buffered_until / duration) as f32)
                                } else {
                                    None
                                };
                                let show_shimmer = self.is_resolving
                                    || self.player_status.buffering
                                    || (self.player_status.playing
                                        && !self.player_status.paused
                                        && self.player_status.position <= 0.05
                                        && self.player_status.buffered_until <= 0.1);
                                if let Some((new_frac, dragging, committed)) = m3_slider(
                                    ui,
                                    "seek_slider",
                                    bar_w,
                                    18.0,
                                    frac,
                                    has_duration,
                                    buffered_frac,
                                    show_shimmer,
                                    true,
                                    &pal,
                                    anim,
                                ) {
                                    let target = (new_frac as f64) * duration;
                                    if dragging {
                                        self.is_seeking = true;
                                        self.seek_draft = target;
                                    }
                                    if committed {
                                        self.is_seeking = false;
                                        self.seek_draft = target;
                                        let _ = self.mpv.seek(target);
                                    }
                                }

                                let total_str = if has_duration {
                                    format_time(duration)
                                } else {
                                    "--:--".to_string()
                                };
                                ui.add_sized(
                                    [time_w, 18.0],
                                    egui::Label::new(
                                        RichText::new(total_str)
                                            .size(10.5)
                                            .monospace()
                                            .color(pal.text_dim),
                                    ),
                                );
                            });
                }

                // RIGHT: Video pill + [FX] + Radio + Queue + Speaker + M3 Volume (guaranteed 16px+ right margin!)
                {
                    let mut right_ui = ui.new_child(
                        egui::UiBuilder::new()
                            .max_rect(right_rect)
                            .layout(Layout::right_to_left(Align::Center)),
                    );
                    right_ui.set_clip_rect(right_rect);
                    let ui = &mut right_ui;
                    ui.spacing_mut().item_spacing.x = 6.0;

                    let show_video_btn = match self
                        .pending_track
                        .as_ref()
                        .or(self.player_status.current_track.as_ref())
                    {
                        Some(t) => t.supports_video() && !is_local_track(t),
                        None => self.library.search_source != SearchSource::SoundCloud,
                    };
                    let fx_active = self.audio_fx.is_active();
                    let fx_text = if fx_active {
                        format!("FX:{}", self.audio_fx.label())
                    } else {
                        "FX".to_string()
                    };
                    let fx_w = if fx_active {
                        (fx_text.len() as f32 * 6.4 + 22.0).clamp(58.0, 96.0)
                    } else {
                        34.0
                    };
                    let mut controls_w = 26.0 + 26.0 + 26.0 + fx_w + 6.0 * 4.0 + 4.0;
                    if show_video_btn {
                        controls_w += 64.0 + 6.0;
                    }
                    let vol_w = (right_w - controls_w).clamp(56.0, 96.0);

                    // Extra 4px inner breathing space inside right_rect so thumb never touches the 16px margin
                    ui.add_space(4.0);

                    let vol_frac = self.volume as f32 / 100.0;
                    if let Some((new_frac, _dragging, committed)) = m3_slider(
                        ui,
                        "volume_slider",
                        vol_w,
                        18.0,
                        vol_frac,
                        true,
                        None,
                        false,
                        false,
                        &pal,
                        anim,
                    ) {
                                let new_vol = (new_frac * 100.0).round().clamp(0.0, 100.0) as u8;
                                if new_vol != self.volume {
                                    self.set_volume_persisted(new_vol);
                                }
                                if committed && self.volume_dirty {
                                    self.save_lib();
                                    self.volume_dirty = false;
                                }
                            } else if self.volume_dirty {
                                self.save_lib();
                                self.volume_dirty = false;
                            }

                            let vol = self.volume;
                            if icon_button(
                                ui,
                                vec2(26.0, 26.0),
                                &format!("Volume {vol}% (click to mute, M)"),
                                &pal,
                                anim,
                                |p, r, hov| {
                                    let c = if vol == 0 {
                                        pal.error
                                    } else if hov {
                                        pal.on_surface
                                    } else {
                                        pal.on_surface_variant
                                    };
                                    paint_speaker(p, r.center(), 7.0, vol, c);
                                },
                            )
                            .clicked()
                            {
                                self.toggle_mute();
                            }

                            // Radio toggle moved to right cluster so Play/Pause is strictly centered
                            let ap_on = self.library.autoplay;
                            if icon_button(
                                ui,
                                vec2(26.0, 26.0),
                                if ap_on {
                                    "Radio: On (plays similar tracks automatically)"
                                } else {
                                    "Radio: Off"
                                },
                                &pal,
                                anim,
                                |p, r, hov| {
                                    let c = if ap_on || hov {
                                        pal.on_surface
                                    } else {
                                        pal.on_surface_variant
                                    };
                                    paint_infinity(p, r.center() - vec2(0.0, 1.5), 6.8, c);
                                    if ap_on {
                                        p.circle_filled(
                                            pos2(r.center().x, r.bottom() + 1.5),
                                            1.8,
                                            pal.primary,
                                        );
                                    }
                                },
                            )
                            .clicked()
                            {
                                self.toggle_autoplay();
                            }

                            // [FX] indicator chip -> toggles AUDIO FX drawer
                            let (fx_rect, fx_resp) =
                                ui.allocate_exact_size(vec2(fx_w, 26.0), Sense::click());
                            let fx_resp = fx_resp
                                .on_hover_cursor(CursorIcon::PointingHand)
                                .on_hover_text(if fx_active {
                                    format!(
                                        "Audio FX: {} ({:.2}x) — click to adjust",
                                        self.audio_fx.label(),
                                        self.audio_fx.speed
                                    )
                                } else {
                                    "Open Audio FX (Slowed, Nightcore, Bass, Lo-Fi)".to_string()
                                });
                            let fp = ui.painter();
                            fp.rect_filled(
                                fx_rect,
                                CornerRadius::same(2),
                                if fx_active || fx_resp.hovered() {
                                    pal.surface_highest
                                } else {
                                    pal.surface_container
                                },
                            );
                            fp.rect_stroke(
                                fx_rect,
                                CornerRadius::same(2),
                                Stroke::new(
                                    1.0_f32,
                                    if fx_active {
                                        pal.primary
                                    } else if fx_resp.hovered() {
                                        HAIRLINE_ACTIVE
                                    } else {
                                        HAIRLINE
                                    },
                                ),
                                StrokeKind::Inside,
                            );
                            if fx_active {
                                fp.circle_filled(
                                    pos2(fx_rect.left() + 7.5, fx_rect.center().y),
                                    2.3,
                                    pal.primary,
                                );
                                fp.text(
                                    pos2(fx_rect.left() + 14.0, fx_rect.center().y),
                                    Align2::LEFT_CENTER,
                                    &fx_text,
                                    FontId::monospace(9.5),
                                    pal.on_surface,
                                );
                            } else {
                                fp.text(
                                    fx_rect.center(),
                                    Align2::CENTER_CENTER,
                                    &fx_text,
                                    FontId::monospace(9.8),
                                    if fx_resp.hovered() {
                                        pal.on_surface
                                    } else {
                                        pal.on_surface_variant
                                    },
                                );
                            }
                            if fx_resp.clicked() {
                                self.toggle_fx_drawer();
                            }

                            if show_video_btn {
                                let vid_on = self.video_mode != VideoMode::Off;
                                let (vid_rect, vid_resp) =
                                    ui.allocate_exact_size(vec2(64.0, 26.0), Sense::click());
                                let vid_resp = vid_resp
                                    .on_hover_cursor(CursorIcon::PointingHand)
                                    .on_hover_text(if vid_on {
                                        "Turn video off (audio-only)"
                                    } else {
                                        "Play video inside Kuro (<=480p)"
                                    });
                                let bg = if vid_on {
                                    pal.surface_highest
                                } else if vid_resp.hovered() {
                                    pal.surface_high
                                } else {
                                    pal.surface_container
                                };
                                let p = ui.painter();
                                p.rect_filled(vid_rect, CornerRadius::same(2), bg);
                                p.rect_stroke(
                                    vid_rect,
                                    CornerRadius::same(2),
                                    Stroke::new(1.0_f32, if vid_on { pal.primary } else { HAIRLINE }),
                                    StrokeKind::Inside,
                                );
                                let fg = if vid_on || vid_resp.hovered() {
                                    pal.on_surface
                                } else {
                                    pal.on_surface_variant
                                };
                                if vid_on {
                                    p.circle_filled(
                                        pos2(vid_rect.left() + 8.0, vid_rect.center().y),
                                        2.3,
                                        pal.primary,
                                    );
                                } else {
                                    paint_video_icon(
                                        p,
                                        pos2(vid_rect.left() + 13.0, vid_rect.center().y),
                                        4.8,
                                        fg,
                                    );
                                }
                                p.text(
                                    pos2(vid_rect.right() - 8.0, vid_rect.center().y),
                                    Align2::RIGHT_CENTER,
                                    "VIDEO",
                                    FontId::monospace(10.0),
                                    fg,
                                );
                                if vid_resp.clicked() {
                                    let next = if vid_on {
                                        VideoMode::Off
                                    } else {
                                        VideoMode::Embedded
                                    };
                                    self.switch_video_mode(next);
                                }
                            }
                }
            });
    }

    fn draw_sidebar(&mut self, ctx: &egui::Context, now: f64) {
        let pal = self.pal;
        let anim = self.library.animations_enabled;

        egui::SidePanel::left("sidebar")
            .resizable(false)
            .exact_width(RAIL_WIDTH)
            .show_separator_line(false)
            .frame(Frame::NONE.fill(OLED_BLACK).inner_margin(Margin::ZERO))
            .show(ctx, |ui| {
                let rail_rect = ui.max_rect();
                ui.painter().line_segment(
                    [rail_rect.right_top(), rail_rect.right_bottom()],
                    Stroke::new(1.0_f32, HAIRLINE),
                );

                let mut active_item_rect: Option<Rect> = None;

                Frame::NONE
                    .inner_margin(Margin::symmetric(8, 12))
                    .show(ui, |ui| {
                        ui.vertical_centered(|ui| {
                            ui.spacing_mut().item_spacing.y = 6.0;

                            // Logo #02 ("Vinyl Glitch") — pure emblem, non-interactive, no box
                            let (logo_rect, _) =
                                ui.allocate_exact_size(vec2(44.0, 44.0), Sense::hover());
                            paint_vinyl_glitch_logo(
                                ui.painter(),
                                pos2(logo_rect.center().x, logo_rect.top() + 15.0),
                                12.5,
                                pal.on_surface,
                                pal.primary,
                            );
                            ui.painter().text(
                                pos2(logo_rect.center().x, logo_rect.bottom() - 4.0),
                                Align2::CENTER_CENTER,
                                "KURO",
                                FontId::monospace(8.2),
                                pal.on_surface_variant,
                            );

                            ui.add_space(4.0);
                            let (sep_r, _) =
                                ui.allocate_exact_size(vec2(32.0, 1.0), Sense::hover());
                            ui.painter()
                                .rect_filled(sep_r, CornerRadius::ZERO, HAIRLINE);
                            ui.add_space(4.0);

                            // 1. For You
                            let on_fy = self.nav_view == NavView::ForYou;
                            let (fy_click, fy_rect) = rail_icon_item(
                                ui,
                                "rail_for_you",
                                "For You",
                                None,
                                on_fy,
                                &pal,
                                anim,
                                |p, c, col| paint_sparkle(p, c, 8.2, col),
                            );
                            if on_fy {
                                active_item_rect = Some(fy_rect);
                            }
                            if fy_click {
                                self.set_nav(NavView::ForYou, now);
                                if self.for_you_feed.mixes.is_empty()
                                    && self.for_you_feed.quick_picks.is_empty()
                                    && !self.is_fetching_for_you
                                {
                                    self.refresh_for_you();
                                }
                            }

                            // 2. Discover
                            let on_disc = self.nav_view == NavView::Search;
                            let (disc_click, disc_rect) = rail_icon_item(
                                ui,
                                "rail_discover",
                                "Discover",
                                None,
                                on_disc,
                                &pal,
                                anim,
                                |p, c, col| paint_carbon(p, CarbonIcon::Discover, c, 17.0, col),
                            );
                            if on_disc {
                                active_item_rect = Some(disc_rect);
                            }
                            if disc_click {
                                self.set_nav(NavView::Search, now);
                            }

                            // 3. Queue
                            let q_badge = if self.queue.is_empty() {
                                None
                            } else {
                                Some(self.queue.len())
                            };
                            let on_q = self.nav_view == NavView::Queue;
                            let (q_click, q_rect) = rail_icon_item(
                                ui,
                                "rail_queue",
                                "Queue",
                                q_badge,
                                on_q,
                                &pal,
                                anim,
                                |p, c, col| paint_queue_icon(p, c, 7.2, col),
                            );
                            if on_q {
                                active_item_rect = Some(q_rect);
                            }
                            if q_click {
                                self.set_nav(NavView::Queue, now);
                            }

                            // 4. Liked Songs
                            let fav_badge = if self.library.favorites.is_empty() {
                                None
                            } else {
                                Some(self.library.favorites.len())
                            };
                            let on_likes = self.nav_view == NavView::Favorites;
                            let (likes_click, likes_rect) = rail_icon_item(
                                ui,
                                "rail_likes",
                                "Liked Songs",
                                fav_badge,
                                on_likes,
                                &pal,
                                anim,
                                |p, c, col| paint_heart(p, c, 7.2, on_likes, col),
                            );
                            if on_likes {
                                active_item_rect = Some(likes_rect);
                            }
                            if likes_click {
                                self.set_nav(NavView::Favorites, now);
                            }

                            // 5. Downloads
                            let dl_badge = if self.downloaded_ids.is_empty() {
                                None
                            } else {
                                Some(self.downloaded_ids.len())
                            };
                            let on_dl = self.nav_view == NavView::Downloads;
                            let (dl_click, dl_rect) = rail_icon_item(
                                ui,
                                "rail_downloads",
                                "Downloads",
                                dl_badge,
                                on_dl,
                                &pal,
                                anim,
                                |p, c, col| paint_download_icon(p, c, 7.0, col),
                            );
                            if on_dl {
                                active_item_rect = Some(dl_rect);
                            }
                            if dl_click {
                                self.set_nav(NavView::Downloads, now);
                            }

                            // 6. Playlists Hub
                            let on_pl = matches!(
                                self.nav_view,
                                NavView::Playlists | NavView::Playlist(_)
                            );
                            let pl_badge = if self.library.playlists.is_empty() {
                                None
                            } else {
                                Some(self.library.playlists.len())
                            };
                            let (pl_click, pl_rect) = rail_icon_item(
                                ui,
                                "rail_playlists",
                                "Playlists",
                                pl_badge,
                                on_pl,
                                &pal,
                                anim,
                                |p, c, col| paint_playlists_icon(p, c, 7.2, col),
                            );
                            if on_pl {
                                active_item_rect = Some(pl_rect);
                            }
                            if pl_click {
                                self.set_nav(NavView::Playlists, now);
                            }

                            // 6b. Subscribed Profiles
                            let on_prof = self.nav_view == NavView::Profiles;
                            let prof_badge = if self.library.subscribed_profiles.is_empty() {
                                None
                            } else {
                                Some(self.library.subscribed_profiles.len())
                            };
                            let (prof_click, prof_rect) = rail_icon_item(
                                ui,
                                "rail_profiles",
                                "Profiles",
                                prof_badge,
                                on_prof,
                                &pal,
                                anim,
                                |p, c, col| paint_profile_icon(p, c, 7.2, col),
                            );
                            if on_prof {
                                active_item_rect = Some(prof_rect);
                            }
                            if prof_click {
                                self.opened_profile = None;
                                self.set_nav(NavView::Profiles, now);
                            }

                            // 7. Settings
                            let on_set = self.nav_view == NavView::Settings;
                            let (set_click, set_rect) = rail_icon_item(
                                ui,
                                "rail_settings",
                                "Settings",
                                None,
                                on_set,
                                &pal,
                                anim,
                                |p, c, col| paint_gear_icon(p, c, 7.4, col),
                            );
                            if on_set {
                                active_item_rect = Some(set_rect);
                            }
                            if self.kuro_update_available {
                                let badge_center = pos2(set_rect.right() - 7.0, set_rect.top() + 7.0);
                                let red = Color32::from_rgb(235, 52, 52);
                                let p = ui.painter();
                                p.circle_filled(badge_center, 6.5, red);
                                p.text(
                                    badge_center,
                                    Align2::CENTER_CENTER,
                                    "!",
                                    FontId::monospace(9.5),
                                    Color32::WHITE,
                                );
                            }
                            if set_click {
                                self.set_nav(NavView::Settings, now);
                            }
                        });
                    });

                // Smoothly sliding 2px vertical Nothing Red active indicator bar (clamped dt)
                if let Some(ar) = active_item_rect {
                    let target_y = ar.center().y;
                    if self.rail_bar_y.is_none() {
                        self.rail_bar_y = Some(target_y);
                    }
                    self.rail_bar_target_y = target_y;
                    let draw_y = self.rail_bar_y.unwrap_or(target_y);
                    let bar = Rect::from_center_size(
                        pos2(rail_rect.left() + 1.0, draw_y),
                        vec2(2.0, 28.0),
                    );
                    ui.painter().rect_filled(bar, CornerRadius::ZERO, pal.primary);
                }
            });
    }

    fn draw_top_header(&mut self, ctx: &egui::Context, now: f64) {
        let pal = self.pal;

        egui::TopBottomPanel::top("top_header")
            .show_separator_line(false)
            .frame(Frame::NONE.fill(OLED_BLACK).inner_margin(Margin::ZERO))
            .show(ctx, |ui| {
                let top_full = ui.max_rect();
                ui.painter().line_segment(
                    [top_full.left_bottom(), top_full.right_bottom()],
                    Stroke::new(1.0_f32, HAIRLINE),
                );

                Frame::NONE
                    .inner_margin(Margin::symmetric(18, 10))
                    .show(ui, |ui| {
                let mut switched_source: Option<SearchSource> = None;
                let mut submit_now = false;

                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 8.0;
                    let src_switch_w = 148.0;
                    let search_btn_w = 38.0;
                    let pill_w = (ui.available_width() - src_switch_w - search_btn_w - 18.0)
                        .clamp(160.0, 560.0);
                    let search_id = Id::new("main_search_input");
                    let focused = ctx.memory(|m| m.has_focus(search_id));
                    let active_src = self.library.search_source;

                    let (pill_rect, _) =
                        ui.allocate_exact_size(vec2(pill_w, 38.0), Sense::hover());
                    let p = ui.painter();
                    p.rect_filled(pill_rect, CornerRadius::same(2), pal.surface_container);
                    p.rect_stroke(
                        pill_rect,
                        CornerRadius::same(2),
                        Stroke::new(1.0_f32, if focused { pal.on_surface } else { HAIRLINE }),
                        StrokeKind::Inside,
                    );
                    paint_search_icon(
                        p,
                        pos2(pill_rect.left() + 17.0, pill_rect.center().y),
                        6.0,
                        if focused {
                            pal.on_surface
                        } else {
                            pal.on_surface_variant
                        },
                    );

                    let has_text = !self.search_query.is_empty();
                    let inner_rect = Rect::from_min_max(
                        pos2(pill_rect.left() + 32.0, pill_rect.top() + 8.0),
                        pos2(
                            pill_rect.right() - if has_text { 30.0 } else { 12.0 },
                            pill_rect.bottom() - 8.0,
                        ),
                    );
                    let hint = match active_src {
                        SearchSource::All => "SEARCH YOUTUBE / SOUNDCLOUD OR PASTE URL...",
                        SearchSource::YouTube => "SEARCH YOUTUBE OR PASTE URL...",
                        SearchSource::SoundCloud => "SEARCH SOUNDCLOUD OR PASTE URL...",
                    };
                    let mut child_ui = ui.new_child(egui::UiBuilder::new().max_rect(inner_rect));
                    let resp = child_ui.add(
                        TextEdit::singleline(&mut self.search_query)
                            .id(search_id)
                            .frame(false)
                            .desired_width(inner_rect.width())
                            .font(FontId::proportional(13.0))
                            .hint_text(RichText::new(hint).font(FontId::monospace(11.0))),
                    );
                    if self.focus_search_next {
                        resp.request_focus();
                        self.focus_search_next = false;
                    }
                    let enter = resp.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));

                    if has_text {
                        let clear_rect = Rect::from_center_size(
                            pos2(pill_rect.right() - 16.0, pill_rect.center().y),
                            Vec2::splat(22.0),
                        );
                        let clear_resp = ui
                            .interact(clear_rect, Id::new("search_clear_btn"), Sense::click())
                            .on_hover_cursor(CursorIcon::PointingHand)
                            .on_hover_text("Clear");
                        paint_x(
                            ui.painter(),
                            clear_rect.center(),
                            4.0,
                            if clear_resp.hovered() {
                                pal.on_surface
                            } else {
                                pal.on_surface_variant
                            },
                        );
                        if clear_resp.clicked() {
                            self.search_query.clear();
                        }
                    }

                    // Strict Technical Segmented Source Switcher (ALL | YT | SC)
                    let (seg_rect, _) =
                        ui.allocate_exact_size(vec2(src_switch_w, 38.0), Sense::hover());
                    ui.painter()
                        .rect_filled(seg_rect, CornerRadius::same(2), pal.surface_container);
                    let w_all = 50.0;
                    let w_yt = 49.0;
                    let w_sc = seg_rect.width() - w_all - w_yt;
                    let all_rect = Rect::from_min_size(seg_rect.min, vec2(w_all, seg_rect.height()));
                    let yt_rect = Rect::from_min_size(
                        pos2(all_rect.right(), seg_rect.top()),
                        vec2(w_yt, seg_rect.height()),
                    );
                    let sc_rect = Rect::from_min_size(
                        pos2(yt_rect.right(), seg_rect.top()),
                        vec2(w_sc, seg_rect.height()),
                    );
                    if m3_segment(
                        ui,
                        all_rect,
                        "src_all",
                        "ALL",
                        active_src == SearchSource::All,
                        CornerRadius::ZERO,
                        pal.surface_highest,
                        pal.on_surface,
                        &pal,
                    ) && active_src != SearchSource::All
                    {
                        switched_source = Some(SearchSource::All);
                    }
                    if m3_segment(
                        ui,
                        yt_rect,
                        "src_yt",
                        "YT",
                        active_src == SearchSource::YouTube,
                        CornerRadius::ZERO,
                        pal.surface_highest,
                        pal.on_surface,
                        &pal,
                    ) && active_src != SearchSource::YouTube
                    {
                        switched_source = Some(SearchSource::YouTube);
                    }
                    if m3_segment(
                        ui,
                        sc_rect,
                        "src_sc",
                        "SC",
                        active_src == SearchSource::SoundCloud,
                        CornerRadius::ZERO,
                        pal.surface_highest,
                        pal.on_surface,
                        &pal,
                    ) && active_src != SearchSource::SoundCloud
                    {
                        switched_source = Some(SearchSource::SoundCloud);
                    }
                    let sp = ui.painter();
                    // Smooth sliding 2px red indicator bar across ALL | YT | SC
                    let seg_w = seg_rect.width() / 3.0;
                    let slide_x = seg_rect.left() + self.src_slide_x * seg_w;
                    sp.rect_filled(
                        Rect::from_min_max(
                            pos2(slide_x + 8.0, seg_rect.bottom() - 2.0),
                            pos2(slide_x + seg_w - 8.0, seg_rect.bottom()),
                        ),
                        CornerRadius::ZERO,
                        pal.primary,
                    );
                    sp.rect_stroke(
                        seg_rect,
                        CornerRadius::same(2),
                        Stroke::new(1.0_f32, HAIRLINE),
                        StrokeKind::Inside,
                    );
                    sp.line_segment(
                        [
                            pos2(yt_rect.left(), seg_rect.top()),
                            pos2(yt_rect.left(), seg_rect.bottom()),
                        ],
                        Stroke::new(1.0_f32, HAIRLINE),
                    );
                    sp.line_segment(
                        [
                            pos2(sc_rect.left(), seg_rect.top()),
                            pos2(sc_rect.left(), seg_rect.bottom()),
                        ],
                        Stroke::new(1.0_f32, HAIRLINE),
                    );

                    // Sharp 38x38 Square Search Icon Button
                    let (sbtn_rect, sbtn_resp) =
                        ui.allocate_exact_size(vec2(search_btn_w, 38.0), Sense::click());
                    let sbtn_resp = sbtn_resp
                        .on_hover_cursor(CursorIcon::PointingHand)
                        .on_hover_text("Search / Play URL (Enter)");
                    let sbp = ui.painter();
                    let sbtn_bg = if sbtn_resp.hovered() {
                        Color32::WHITE
                    } else {
                        pal.on_surface
                    };
                    sbp.rect_filled(sbtn_rect, CornerRadius::same(2), sbtn_bg);
                    paint_search_icon(sbp, sbtn_rect.center(), 6.8, OLED_BLACK);

                    if enter || sbtn_resp.clicked() {
                        submit_now = true;
                    }
                });

                if self.is_downloading || !self.tools_ready {
                    ui.add_space(8.0);
                    glass_card_frame(14, Margin::symmetric(14, 8), &pal).show(ui, |ui| {
                        ui.horizontal(|ui| {
                            let label = if let Some(p) = &self.download_progress {
                                format!("{} — {}", p.component, p.message)
                            } else if self.is_downloading {
                                "Downloading yt-dlp / mpv...".to_string()
                            } else {
                                "yt-dlp / mpv missing — click to download".to_string()
                            };
                            ui.label(RichText::new(label).size(11.5).color(pal.on_surface));
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if self.is_downloading {
                                    let frac = self
                                        .download_progress
                                        .as_ref()
                                        .and_then(|p| p.fraction)
                                        .unwrap_or(0.25);
                                    ui.add_sized(
                                        [140.0, 6.0],
                                        egui::ProgressBar::new(frac.clamp(0.0, 1.0))
                                            .desired_height(5.0)
                                            .fill(pal.primary),
                                    );
                                } else if m3_button(
                                    ui,
                                    "Download tools",
                                    M3BtnStyle::Filled,
                                    26.0,
                                    &pal,
                                ) {
                                    self.start_tool_download();
                                }
                            });
                        });
                    });
                }

                if let Some(new_src) = switched_source {
                    self.library.search_source = new_src;
                    self.save_lib();
                    let q = self.search_query.trim();
                    if !q.is_empty() && !ytdlp::is_url(q) {
                        submit_now = true;
                    } else {
                        self.status_text = match new_src {
                            SearchSource::All => "Source: All".to_string(),
                            SearchSource::YouTube => "Source: YouTube".to_string(),
                            SearchSource::SoundCloud => "Source: SoundCloud".to_string(),
                        };
                    }
                }
                if submit_now {
                    self.submit_search_or_url(now);
                }

                    if self.is_searching
                    || self.is_searching_playlists
                    || self.is_resolving
                    || self.player_status.buffering
                {
                    ui.add_space(8.0);
                    paint_m3_linear_progress(ui, now as f32, &pal);
                }

                // Error Banner
                if let Some(err) = self.error_text.clone() {
                    ui.add_space(10.0);
                    let err_lower = err.to_lowercase();
                    let is_cookie_issue = err_lower.contains("cookie")
                        || err_lower.contains("sign in")
                        || err_lower.contains("bot")
                        || err_lower.contains("dpapi")
                        || err_lower.contains("locked");
                    let is_proxy_issue = err_lower.contains("timed out")
                        || err_lower.contains("timeout")
                        || err_lower.contains("proxy")
                        || err_lower.contains("connection reset")
                        || err_lower.contains("connection aborted");

                    Frame::NONE
                        .fill(pal.error_soft_bg)
                        .corner_radius(CornerRadius::same(16))
                        .inner_margin(Margin::symmetric(14, 10))
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.allocate_ui_with_layout(
                                    vec2((ui.available_width() - 28.0).max(120.0), 0.0),
                                    Layout::top_down(Align::LEFT),
                                    |ui| {
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new(&err)
                                                    .size(12.0)
                                                    .color(pal.on_error_container),
                                            )
                                            .wrap(),
                                        );
                                        if is_cookie_issue || is_proxy_issue {
                                            ui.add_space(8.0);
                                            ui.horizontal(|ui| {
                                                ui.spacing_mut().item_spacing.x = 6.0;
                                                if is_proxy_issue && !self.library.proxy_enabled {
                                                    if m3_button(
                                                        ui,
                                                        "Re-detect Proxy",
                                                        M3BtnStyle::Tonal,
                                                        26.0,
                                                        &pal,
                                                    ) {
                                                        self.library.auto_proxy = true;
                                                        self.apply_proxy_settings(false);
                                                        if let Some((track, vmode)) =
                                                            self.last_error_track.clone()
                                                        {
                                                            ytdlp::invalidate_cached_stream(
                                                                &track.url,
                                                                vmode != VideoMode::Off,
                                                            );
                                                            self.start_resolve_and_play(
                                                                track, vmode, None, false, false,
                                                            );
                                                        } else if self.detected_proxy.is_none() {
                                                            self.set_nav(NavView::Settings, now);
                                                            self.focus_proxy_next = true;
                                                        }
                                                    }
                                                }
                                                if is_cookie_issue {
                                                    for (key, label) in [
                                                        ("firefox", "Use Firefox"),
                                                        ("edge", "Use Edge"),
                                                        ("chrome", "Use Chrome"),
                                                    ] {
                                                        if m3_button(
                                                            ui,
                                                            label,
                                                            M3BtnStyle::Tonal,
                                                            26.0,
                                                            &pal,
                                                        ) {
                                                            self.library.cookies_browser =
                                                                Some(key.to_string());
                                                            self.save_lib();
                                                            self.error_text = None;
                                                            if let Some((track, vmode)) =
                                                                self.last_error_track.clone()
                                                            {
                                                                self.start_resolve_and_play(
                                                                    track, vmode, None, false,
                                                                    false,
                                                                );
                                                            } else {
                                                                self.status_text =
                                                                    format!("Cookies: {key}");
                                                            }
                                                        }
                                                    }
                                                }
                                                if self.last_error_track.is_some()
                                                    && m3_button(
                                                        ui,
                                                        "Retry",
                                                        M3BtnStyle::Filled,
                                                        26.0,
                                                        &pal,
                                                    )
                                                {
                                                    if self.proxy_source == "auto" || is_proxy_issue {
                                                        self.apply_proxy_settings(false);
                                                    }
                                                    if let Some((track, vmode)) =
                                                        self.last_error_track.clone()
                                                    {
                                                        ytdlp::invalidate_cached_stream(
                                                            &track.url,
                                                            vmode != VideoMode::Off,
                                                        );
                                                        self.start_resolve_and_play(
                                                            track, vmode, None, false, false,
                                                        );
                                                    }
                                                }
                                            });
                                        }
                                    },
                                );
                                ui.with_layout(Layout::right_to_left(Align::TOP), |ui| {
                                    if icon_button(
                                        ui,
                                        vec2(24.0, 24.0),
                                        "Dismiss",
                                        &pal,
                                        self.library.animations_enabled,
                                        |p, r, hov| {
                                            paint_x(
                                                p,
                                                r.center(),
                                                4.4,
                                                if hov {
                                                    pal.on_surface
                                                } else {
                                                    pal.on_error_container
                                                },
                                            );
                                        },
                                    )
                                    .clicked()
                                    {
                                        self.error_text = None;
                                        if self.tools_ready {
                                            self.status_text = "Ready".to_string();
                                        }
                                    }
                                });
                            });
                        });
                }
                    });
            });
    }

    fn draw_video_stage(&mut self, ui: &mut Ui, ctx: &egui::Context, now: f64) {
        let pal = self.pal;
        let active_track = self
            .pending_track
            .clone()
            .or_else(|| self.player_status.current_track.clone());

        let is_yt_video = active_track
            .as_ref()
            .map(|t| t.supports_video() && !is_local_track(t))
            .unwrap_or(false);

        if self.video_mode == VideoMode::Embedded && is_yt_video && self.nav_view != NavView::Settings
        {
            let title = active_track
                .as_ref()
                .map(|t| t.title.clone())
                .unwrap_or_default();
            let mut next_action: Option<VideoMode> = None;
            let mut toggle_expand = false;
            let mut video_rect_opt: Option<Rect> = None;

            Frame::NONE
                .fill(pal.surface_container)
                .stroke(Stroke::new(1.0_f32, HAIRLINE))
                .corner_radius(CornerRadius::same(2))
                .inner_margin(Margin::symmetric(12, 10))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.add(
                            egui::Label::new(
                                RichText::new(truncate_text(&title, 44))
                                    .font(self.bold_font(12.5))
                                    .color(pal.on_surface),
                            )
                            .truncate(),
                        );
                        Frame::NONE
                            .fill(pal.primary_container)
                            .corner_radius(CornerRadius::same(8))
                            .inner_margin(Margin::symmetric(7, 2))
                            .show(ui, |ui| {
                                ui.label(
                                    RichText::new("<=480p")
                                        .size(10.0)
                                        .color(pal.on_primary_container),
                                );
                            });
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.spacing_mut().item_spacing.x = 6.0;
                            if icon_button(
                                ui,
                                vec2(24.0, 24.0),
                                "Close video (audio continues)",
                                &pal,
                                self.library.animations_enabled,
                                |p, r, hov| {
                                    paint_x(
                                        p,
                                        r.center(),
                                        4.4,
                                        if hov {
                                            pal.error
                                        } else {
                                            pal.on_surface_variant
                                        },
                                    );
                                },
                            )
                            .clicked()
                            {
                                next_action = Some(VideoMode::Off);
                            }
                            if m3_button(ui, "Pop out ↗", M3BtnStyle::Tonal, 24.0, &pal) {
                                next_action = Some(VideoMode::PopOut);
                            }
                            let exp_label = if self.video_expanded { "Mini" } else { "Expand" };
                            if m3_button(ui, exp_label, M3BtnStyle::Tonal, 24.0, &pal) {
                                toggle_expand = true;
                            }
                        });
                    });

                    ui.add_space(8.0);
                    let avail_w = ui.available_width().max(160.0);
                    let target_h: f32 = if self.video_expanded { 248.0 } else { 148.0 };
                    let target_w = (target_h * (16.0 / 9.0)).min(avail_w);
                    let actual_h = (target_w * (9.0 / 16.0)).max(90.0);

                    ui.vertical_centered(|ui| {
                        let (vr, _) =
                            ui.allocate_exact_size(vec2(target_w, actual_h), Sense::hover());
                        ui.painter().rect_filled(
                            vr,
                            CornerRadius::same(12),
                            Color32::from_rgb(20, 18, 24),
                        );
                        if self.is_resolving {
                            paint_spinner_arc(
                                ui.painter(),
                                vr.center() - vec2(0.0, 10.0),
                                12.0,
                                now as f32 * 5.0,
                                pal.primary,
                            );
                            ui.painter().text(
                                vr.center() + vec2(0.0, 16.0),
                                Align2::CENTER_CENTER,
                                "Loading video...",
                                FontId::proportional(12.0),
                                pal.on_surface_variant,
                            );
                        }
                        video_rect_opt = Some(vr);
                    });
                });

            ui.add_space(10.0);

            if toggle_expand {
                self.video_expanded = !self.video_expanded;
            }
            if let Some(m) = next_action {
                self.switch_video_mode(m);
                return;
            }

            // Z-order safety: hide Win32 child HWND when any modal or loading spinner is visible.
            let show_embed = self.picker_track.is_none()
                && self.pending_delete.is_none()
                && !self.is_resolving
                && video_rect_opt.is_some();

            if show_embed {
                let _ = self.ensure_embed_host();
                if let (Some(vr), Some(host)) = (video_rect_opt, &mut self.embed_host) {
                    let ppp = ctx.pixels_per_point();
                    let px = (vr.left() * ppp).round() as i32;
                    let py = (vr.top() * ppp).round() as i32;
                    let pw = (vr.width() * ppp).round() as i32;
                    let ph = (vr.height() * ppp).round() as i32;
                    if pw >= 40 && ph >= 40 {
                        host.set_bounds(px, py, pw, ph, true);
                    } else {
                        host.set_bounds(0, 0, 0, 0, false);
                    }
                }
            } else {
                self.hide_embed_host();
            }
        } else {
            self.hide_embed_host();
            if self.video_mode == VideoMode::PopOut && is_yt_video {
                let mut action: Option<VideoMode> = None;
                Frame::NONE
                    .fill(pal.surface_container)
                    .stroke(Stroke::new(1.0_f32, HAIRLINE))
                    .corner_radius(CornerRadius::same(2))
                    .inner_margin(Margin::symmetric(14, 8))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new("Video playing in floating window")
                                    .size(12.0)
                                    .color(pal.on_surface_variant),
                            );
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                ui.spacing_mut().item_spacing.x = 6.0;
                                if m3_button(ui, "Audio only", M3BtnStyle::Tonal, 26.0, &pal) {
                                    action = Some(VideoMode::Off);
                                }
                                if m3_button(ui, "Dock inside ↙", M3BtnStyle::Filled, 26.0, &pal) {
                                    action = Some(VideoMode::Embedded);
                                }
                            });
                        });
                    });
                ui.add_space(10.0);
                if let Some(m) = action {
                    self.switch_video_mode(m);
                }
            }
        }
    }

    fn draw_main_content(&mut self, ctx: &egui::Context, now: f64) {
        if let NavView::Playlist(idx) = self.nav_view {
            if idx >= self.library.playlists.len() {
                self.nav_view = NavView::Playlists;
            }
        }

        let slide_y = if self.library.animations_enabled {
            let eased = 1.0 - (1.0 - self.view_anim_p).powi(5);
            (1.0 - eased) * 24.0
        } else {
            0.0
        };

        egui::CentralPanel::default()
            .frame(
                Frame::NONE
                    .fill(OLED_BLACK)
                    .inner_margin(Margin::symmetric(18, 12)),
            )
            .show(ctx, |ui| {
                let bg_phase = if self.library.eco_mode { 0.0 } else { self.bg_phase };
                let bg_live_fx = !self.library.eco_mode && self.library.visualizer_enabled;
                let bg_bass = if bg_live_fx { self.bg_bass } else { 0.0 };
                // Regular views stay clean schematic blueprint (particles & oscilloscope live strictly in Now Playing)
                paint_nothing_schematic_bg(
                    ui.painter(),
                    ui.max_rect(),
                    ui.clip_rect(),
                    vec2(self.bg_parallax_x, self.bg_parallax_y),
                    bg_phase,
                    bg_bass,
                    None,
                    None,
                );
                self.draw_video_stage(ui, ctx, now);
                if slide_y > 0.2 {
                    ui.add_space(slide_y);
                }
                match self.nav_view {
                    NavView::ForYou => self.draw_for_you_view(ui, now),
                    NavView::Search => self.draw_search_view(ui, now),
                    NavView::Queue => self.draw_queue_view(ui, now),
                    NavView::Favorites => self.draw_favorites_view(ui, now),
                    NavView::Downloads => self.draw_downloads_view(ui, now),
                    NavView::Playlists => self.draw_playlists_hub_view(ui, now),
                    NavView::Profiles => self.draw_profiles_hub_view(ui, now),
                    NavView::Settings => self.draw_settings_view(ui),
                    NavView::Playlist(idx) => self.draw_playlist_view(ui, idx, now),
                }
            });
    }

    fn draw_fullscreen_now_playing(&mut self, ctx: &egui::Context, now: f64) {
        let pal = self.pal;
        let anim = self.library.animations_enabled;
        let active_track = self
            .pending_track
            .clone()
            .or_else(|| self.player_status.current_track.clone());

        let screen = ctx.screen_rect();
        let t_open = self.np_t.clamp(0.0, 1.0);
        let y_offset = (1.0 - t_open) * screen.height();
        let cascade_y = (1.0 - t_open) * 14.0;

        // Single Area on Order::Middle: dark scrim on screen, then 100% SOLID OPAQUE #000000 sheet sliding up/down!
        egui::Area::new(Id::new("np_fullscreen_sheet"))
            .order(egui::Order::Middle)
            .fixed_pos(screen.min)
            .show(ctx, |ui| {
                ui.set_clip_rect(screen);
                let _ = ui.allocate_exact_size(screen.size(), Sense::hover());

                if t_open < 0.998 {
                    ui.painter().rect_filled(
                        screen,
                        CornerRadius::ZERO,
                        Color32::from_black_alpha((t_open * 195.0).round() as u8),
                    );
                }

                let sheet_origin = pos2(screen.left(), screen.top() + y_offset);
                let full_rect = Rect::from_min_size(sheet_origin, screen.size());
                let vis_sheet = full_rect.intersect(screen);

                // Solid 100% opaque #000000 backing so nothing beneath ever bleeds through!
                ui.painter()
                    .rect_filled(vis_sheet, CornerRadius::ZERO, OLED_BLACK);
                let cover_glow = active_track.as_ref().map(|_| {
                    let avail_w = full_rect.width();
                    let body_h = (full_rect.height() - 46.0).max(340.0);
                    if self.np_fullscreen_mode {
                        let art_side = (body_h * 0.44).clamp(180.0, 320.0);
                        let cover_center = pos2(
                            full_rect.center().x,
                            full_rect.top() + 46.0 + 28.0 + art_side * 0.5,
                        );
                        let glow_radius = (art_side * 1.45).clamp(360.0, 620.0);
                        (self.np_corner_tint, cover_center, glow_radius)
                    } else {
                        let left_w = (avail_w * 0.46).clamp(290.0, 560.0);
                        let max_art_h = (body_h - 148.0).clamp(200.0, 460.0);
                        let max_art_w = (left_w - 56.0).clamp(200.0, 460.0);
                        let art_side = max_art_h.min(max_art_w);
                        let stack_h = art_side + 86.0;
                        let top_pad = ((body_h - stack_h) * 0.46).max(20.0) + cascade_y * 0.5;
                        let cover_center = pos2(
                            full_rect.left() + left_w * 0.5,
                            full_rect.top() + 46.0 + top_pad + art_side * 0.5,
                        );
                        let glow_radius = (art_side * 1.15).clamp(320.0, 520.0);
                        (self.np_corner_tint, cover_center, glow_radius)
                    }
                });
                let np_bg_phase = if self.library.eco_mode { 0.0 } else { self.bg_phase };
                let np_live_fx = !self.library.eco_mode && self.library.visualizer_enabled;
                let np_bg_bass = if np_live_fx { self.bg_bass } else { 0.0 };
                let np_bg_bands = np_live_fx.then_some(&self.vis_bars);
                paint_nothing_schematic_bg(
                    ui.painter(),
                    full_rect,
                    vis_sheet,
                    vec2(-10.0, -8.0),
                    np_bg_phase,
                    np_bg_bass,
                    np_bg_bands,
                    cover_glow,
                );
                if t_open < 0.998 {
                    ui.painter().line_segment(
                        [full_rect.left_top(), full_rect.right_top()],
                        Stroke::new(1.0_f32, Color32::from_rgb(42, 42, 42)),
                    );
                }

                let mut sheet_ui = ui.new_child(
                    egui::UiBuilder::new()
                        .max_rect(full_rect)
                        .layout(Layout::top_down(Align::LEFT)),
                );
                sheet_ui.set_clip_rect(vis_sheet);
                let ui = &mut sheet_ui;

                // Gather Up Next entries
                enum UpNextSource {
                    Queue(usize),
                    Context(usize),
                    Wave(usize),
                }
                let mut up_next: Vec<(Track, UpNextSource, &'static str)> = Vec::new();
                if let Some(ref cur) = active_track {
                    if !self.queue.is_empty() {
                        let start = self.current_queue_index.map(|i| i + 1).unwrap_or(0);
                        for (i, t) in self.queue.iter().enumerate().skip(start) {
                            up_next.push((t.clone(), UpNextSource::Queue(i), "QUEUE"));
                            if up_next.len() >= 18 {
                                break;
                            }
                        }
                    }
                    if up_next.len() < 18 && !self.play_context.is_empty() {
                        let start = self.play_context_index.map(|i| i + 1).unwrap_or(0);
                        for (i, t) in self.play_context.iter().enumerate().skip(start) {
                            if t.id != cur.id && !up_next.iter().any(|(u, _, _)| u.id == t.id) {
                                up_next.push((t.clone(), UpNextSource::Context(i), "NEXT"));
                                if up_next.len() >= 18 {
                                    break;
                                }
                            }
                        }
                    }
                    if up_next.len() < 18 && self.library.autoplay {
                        for (i, t) in self.autoplay_pool.iter().enumerate() {
                            if t.id != cur.id && !up_next.iter().any(|(u, _, _)| u.id == t.id) {
                                up_next.push((t.clone(), UpNextSource::Wave(i), "RADIO"));
                                if up_next.len() >= 18 {
                                    break;
                                }
                            }
                        }
                    }
                }

                // ---- Top Studio Header Bar (46px, #060607) ----
                let (top_bar_rect, _) =
                    ui.allocate_exact_size(vec2(full_rect.width(), 46.0), Sense::hover());
                ui.painter()
                    .rect_filled(top_bar_rect, CornerRadius::ZERO, Color32::from_rgb(6, 6, 7));
                ui.painter().line_segment(
                    [top_bar_rect.left_bottom(), top_bar_rect.right_bottom()],
                    Stroke::new(1.0_f32, HAIRLINE),
                );

                // Left: 32x32 Collapse button + DECK // 01 coord
                let back_rect = Rect::from_min_size(
                    pos2(top_bar_rect.left() + 16.0, top_bar_rect.center().y - 16.0),
                    vec2(32.0, 32.0),
                );
                let back_resp = ui
                    .interact(back_rect, Id::new("np_collapse_btn"), Sense::click())
                    .on_hover_cursor(CursorIcon::PointingHand)
                    .on_hover_text("Collapse Now Playing (Esc)");
                let bp = ui.painter();
                bp.rect_filled(
                    back_rect,
                    CornerRadius::same(2),
                    if back_resp.hovered() {
                        pal.surface_highest
                    } else {
                        pal.surface_container
                    },
                );
                bp.rect_stroke(
                    back_rect,
                    CornerRadius::same(2),
                    Stroke::new(
                        1.0_f32,
                        if back_resp.hovered() {
                            HAIRLINE_ACTIVE
                        } else {
                            HAIRLINE
                        },
                    ),
                    StrokeKind::Inside,
                );
                paint_chevron(bp, back_rect.center(), 5.2, true, pal.on_surface);
                bp.text(
                    pos2(back_rect.right() + 12.0, top_bar_rect.center().y),
                    Align2::LEFT_CENTER,
                    "DECK // 01",
                    FontId::monospace(9.5),
                    pal.text_dim,
                );

                // Center: PLAYING FROM · <SOURCE>
                let tp = ui.painter();
                let is_playing_now = self.player_status.playing && !self.player_status.paused;
                let source_name = if self.current_queue_index.is_some() {
                    "QUEUE".to_string()
                } else if self.current_from_autoplay {
                    if let Some(seed_title) = &self.radio_seed_title {
                        format!("RADIO · {}", truncate_text(seed_title, 26).to_uppercase())
                    } else {
                        "RADIO".to_string()
                    }
                } else if let Some(name) = &self.play_context_name {
                    name.to_uppercase()
                } else {
                    "LIBRARY".to_string()
                };
                let center_x = top_bar_rect.center().x;
                tp.text(
                    pos2(center_x, top_bar_rect.center().y - 6.5),
                    Align2::CENTER_CENTER,
                    if is_playing_now {
                        "● PLAYING FROM"
                    } else {
                        "PLAYING FROM"
                    },
                    FontId::monospace(8.8),
                    if is_playing_now {
                        pal.primary
                    } else {
                        pal.text_dim
                    },
                );
                tp.text(
                    pos2(center_x, top_bar_rect.center().y + 6.5),
                    Align2::CENTER_CENTER,
                    truncate_text(&source_name, 36),
                    FontId::monospace(11.0),
                    pal.on_surface,
                );

                if back_resp.clicked() {
                    self.set_now_playing_open(false, now);
                    return;
                }

                let Some(track) = active_track else {
                    Frame::NONE.inner_margin(Margin::same(24)).show(ui, |ui| {
                        if draw_m3_empty_state(
                            ui,
                            "NOTHING PLAYING",
                            "Pick any track from For You, Discover, or your Library.",
                            Some("BACK"),
                            self.has_bold_font,
                            &pal,
                        ) {
                            self.set_now_playing_open(false, now);
                        }
                    });
                    return;
                };

                // Request crisp 512x512 hires cover (also updates subtle dark corner tint)
                if !is_local_track(&track) {
                    let t_url = track.thumb_url();
                    if !t_url.is_empty() {
                        self.thumbnails.request_hires(&track.id, &t_url);
                        self.request_thumb(&track, now);
                    }
                }
                let cover_tex = self
                    .thumbnails
                    .get_hires(&track.id)
                    .or_else(|| self.thumbnails.get(&track.id))
                    .cloned();
                let is_playing = self.player_status.playing && !self.player_status.paused;
                let is_loading = self.is_resolving || self.player_status.buffering;
                let is_offline = storage::local_track_path(&track.id).is_some();

                let avail_w = full_rect.width();
                let body_h = (full_rect.height() - 46.0).max(340.0);
                // Asymmetric 2-column Studio Hi-Fi Deck: 46% Left Art+Meter | 54% Right Controls+Tabs
                let left_w = (avail_w * 0.46).clamp(290.0, 560.0);
                let right_w = (avail_w - left_w).max(360.0);

                let mut clicked_up_next: Option<UpNextSource> = None;
                let mut action_like = false;
                let mut action_dislike = false;
                let mut action_download = false;
                let mut action_queue = false;
                let mut action_playlist = false;
                let mut action_radio = false;
                let mut action_video = false;
                let mut action_copy_link = false;
                let mut toggle_fx_from_np = false;
                let mut action_load_more_radio = false;

                if self.np_fullscreen_mode {
                    // Smooth event-driven collapse/expand transition (0% idle CPU)
                    let fs_raw = if anim {
                        ui.ctx().animate_bool_with_time(
                            Id::new("np_fs_anim"),
                            true,
                            0.24,
                        )
                    } else {
                        1.0
                    };
                    let fs_t = 1.0 - (1.0 - fs_raw).powi(3);
                    let slide_x = (1.0 - fs_t) * -34.0;
                    // Full-screen centered phone-like Now Playing view (no queue column)
                    let content_w = (avail_w * 0.56).clamp(320.0, 480.0);
                    let art_side = (body_h * 0.40).clamp(170.0, 300.0);
                    let stack_est = art_side + 290.0;
                    let top_pad = ((body_h - stack_est) * 0.42).max(16.0) + cascade_y * 0.4 + (1.0 - fs_t) * 10.0;

                    ui.allocate_ui_with_layout(
                        vec2(avail_w, body_h),
                        Layout::top_down(Align::Center),
                        |ui| {
                            ui.spacing_mut().item_spacing.y = 0.0;
                            ui.add_space(top_pad);

                            // Centered cover art with brackets + fade/zoom switch animation
                            let (raw_art_rect, _) =
                                ui.allocate_exact_size(Vec2::splat(art_side), Sense::hover());
                            let art_rect = raw_art_rect.translate(vec2(slide_x, 0.0));
                            let alpha = self.thumb_alpha(&track.id, now) * (0.35 + 0.65 * fs_t);
                            let eased_a = 1.0 - (1.0 - alpha).powi(3);
                            let anim_art_rect = if anim && (eased_a < 0.999 || fs_t < 0.999) {
                                art_rect.shrink((1.0 - eased_a.min(fs_t)) * (art_side * 0.04))
                            } else {
                                art_rect
                            };
                            draw_thumbnail(
                                ui,
                                anim_art_rect,
                                cover_tex.as_ref(),
                                0.0,
                                eased_a,
                                false,
                                false,
                                false,
                                now,
                                &pal,
                            );
                            ui.painter().rect_stroke(
                                art_rect,
                                CornerRadius::ZERO,
                                Stroke::new(1.0_f32, HAIRLINE),
                                StrokeKind::Inside,
                            );
                            paint_corner_brackets(
                                ui.painter(),
                                art_rect.expand(6.0),
                                8.0,
                                Color32::from_rgb(56, 56, 56),
                            );

                            ui.add_space(16.0);

                            // Visualizer across centered content width
                            if self.library.visualizer_enabled {
                                paint_hifi_visualizer(
                                    ui,
                                    content_w,
                                    28.0,
                                    &self.vis_bars,
                                    &self.vis_peaks,
                                    &pal,
                                );
                                ui.add_space(12.0);
                            }

                            // Centered Track Title + Artist
                            ui.allocate_ui_with_layout(
                                vec2(content_w, 44.0),
                                Layout::top_down(Align::Center),
                                |ui| {
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(&track.title)
                                                .font(self.bold_font(20.0))
                                                .color(pal.on_surface),
                                        )
                                        .truncate(),
                                    )
                                    .on_hover_text(&track.title);
                                    let ch = if track.channel.is_empty() {
                                        "YouTube"
                                    } else {
                                        track.channel.as_str()
                                    };
                                    ui.label(
                                        RichText::new(truncate_text(ch, 54))
                                            .font(FontId::monospace(11.0))
                                            .color(pal.on_surface_variant),
                                    );
                                },
                            );

                            ui.add_space(10.0);

                            // 72-bar interactive waveform seekbar + timestamps
                            let duration = self.player_status.duration.max(0.0);
                            let has_duration = duration > 0.5;
                            let pos = if self.is_seeking {
                                self.seek_draft
                            } else {
                                self.player_status.position
                            }
                            .clamp(0.0, if has_duration { duration } else { 1.0 });
                            let frac = if has_duration {
                                (pos / duration) as f32
                            } else {
                                0.0
                            };
                            let buffered_frac = if has_duration
                                && self.player_status.buffered_until > 0.0
                            {
                                Some((self.player_status.buffered_until / duration) as f32)
                            } else {
                                None
                            };
                            if let Some((new_frac, dragging, committed)) = waveform_seekbar(
                                ui,
                                "np_fs_waveform_seek",
                                content_w,
                                42.0,
                                &self.wf_bars,
                                frac,
                                buffered_frac,
                                has_duration,
                                duration,
                                is_loading,
                                &pal,
                            ) {
                                let target = (new_frac as f64) * duration;
                                if dragging {
                                    self.is_seeking = true;
                                    self.seek_draft = target;
                                }
                                if committed {
                                    self.is_seeking = false;
                                    self.seek_draft = target;
                                    let _ = self.mpv.seek(target);
                                }
                            }
                            ui.add_space(3.0);
                            ui.allocate_ui_with_layout(
                                vec2(content_w, 16.0),
                                Layout::left_to_right(Align::Center),
                                |ui| {
                                    ui.label(
                                        RichText::new(format_time(pos))
                                            .font(FontId::monospace(11.5))
                                            .color(pal.on_surface),
                                    );
                                    ui.with_layout(
                                        Layout::right_to_left(Align::Center),
                                        |ui| {
                                            let tot = if has_duration {
                                                format_time(duration)
                                            } else {
                                                "--:--".to_string()
                                            };
                                            ui.label(
                                                RichText::new(tot)
                                                    .font(FontId::monospace(11.5))
                                                    .color(pal.on_surface_variant),
                                            );
                                        },
                                    );
                                },
                            );

                            ui.add_space(12.0);

                            // Centered Transport Row
                            let (tr_rect, _) =
                                ui.allocate_exact_size(vec2(content_w, 54.0), Sense::hover());
                            let tcx = tr_rect.center().x;
                            let tcy = tr_rect.center().y;
                            let s1 = 58.0;
                            let s2 = 48.0;
                            let shuf_on = self.library.shuffle;
                            if dock_placed_icon_btn(
                                ui,
                                Rect::from_center_size(pos2(tcx - s1 - s2, tcy), Vec2::splat(36.0)),
                                "np_fs_shuf",
                                "Shuffle",
                                &pal,
                                |p, r, hov| {
                                    let c = if shuf_on || hov {
                                        pal.on_surface
                                    } else {
                                        pal.on_surface_variant
                                    };
                                    paint_shuffle(p, r.center(), 8.0, c);
                                    if shuf_on {
                                        p.circle_filled(
                                            pos2(r.center().x, r.bottom() - 3.0),
                                            2.0,
                                            pal.primary,
                                        );
                                    }
                                },
                            ) {
                                self.toggle_shuffle();
                            }
                            if dock_placed_icon_btn(
                                ui,
                                Rect::from_center_size(pos2(tcx - s1, tcy), Vec2::splat(40.0)),
                                "np_fs_prev",
                                "Previous",
                                &pal,
                                |p, r, hov| {
                                    paint_skip(
                                        p,
                                        r.center(),
                                        9.2,
                                        false,
                                        if hov {
                                            pal.on_surface
                                        } else {
                                            pal.on_surface_variant
                                        },
                                    );
                                },
                            ) {
                                self.play_prev();
                            }
                            let fab_r = Rect::from_center_size(pos2(tcx, tcy), Vec2::splat(52.0));
                            let fab_resp = ui
                                .interact(fab_r, Id::new("np_fs_play"), Sense::click())
                                .on_hover_cursor(CursorIcon::PointingHand)
                                .on_hover_text(if is_playing {
                                    "Pause (Space)"
                                } else {
                                    "Play (Space)"
                                });
                            let fp = ui.painter();
                            fp.rect_filled(
                                fab_r,
                                CornerRadius::same(2),
                                if fab_resp.hovered() {
                                    Color32::WHITE
                                } else {
                                    pal.on_surface
                                },
                            );
                            if is_loading {
                                paint_spinner_arc(fp, fab_r.center(), 20.0, now as f32 * 5.0, pal.primary);
                            }
                            if is_playing {
                                paint_pause_bars(fp, fab_r.center(), 9.2, OLED_BLACK);
                                fp.circle_filled(
                                    pos2(fab_r.right() - 6.0, fab_r.top() + 6.0),
                                    2.5,
                                    pal.primary,
                                );
                            } else {
                                paint_play_triangle(
                                    fp,
                                    fab_r.center() + vec2(2.0, 0.0),
                                    9.6,
                                    OLED_BLACK,
                                );
                            }
                            if fab_resp.clicked() {
                                self.toggle_play_pause();
                            }
                            if dock_placed_icon_btn(
                                ui,
                                Rect::from_center_size(pos2(tcx + s1, tcy), Vec2::splat(40.0)),
                                "np_fs_next",
                                "Next",
                                &pal,
                                |p, r, hov| {
                                    paint_skip(
                                        p,
                                        r.center(),
                                        9.2,
                                        true,
                                        if hov {
                                            pal.on_surface
                                        } else {
                                            pal.on_surface_variant
                                        },
                                    );
                                },
                            ) {
                                self.play_next();
                            }
                            let rep = self.library.repeat;
                            if dock_placed_icon_btn(
                                ui,
                                Rect::from_center_size(pos2(tcx + s1 + s2, tcy), Vec2::splat(36.0)),
                                "np_fs_rep",
                                "Repeat",
                                &pal,
                                |p, r, hov| {
                                    let on = rep != RepeatMode::Off;
                                    let c = if on || hov {
                                        pal.on_surface
                                    } else {
                                        pal.on_surface_variant
                                    };
                                    paint_repeat(p, r.center(), 8.0, rep == RepeatMode::One, c);
                                    if on {
                                        p.circle_filled(
                                            pos2(r.center().x, r.bottom() - 3.0),
                                            2.0,
                                            pal.primary,
                                        );
                                    }
                                },
                            ) {
                                self.cycle_repeat();
                            }

                            ui.add_space(12.0);

                            // Strictly Centered Borderless/Backgroundless Quick Action Row
                            let is_fav = self.library.is_favorite(&track.id);
                            let is_disliked = self.library.is_disliked(&track.id);
                            let dl_state = self.download_state(&track.id);
                            let dl_done = matches!(dl_state, TrackDownloadState::Downloaded);
                            let (act_rect, _) =
                                ui.allocate_exact_size(vec2(content_w, 34.0), Sense::hover());
                            let act_step = 42.0;
                            let act_count = 6.0;
                            let act_start_x =
                                act_rect.center().x - act_step * (act_count - 1.0) * 0.5;
                            let act_cy = act_rect.center().y;
                            let draw_bare_action = |ui: &mut Ui,
                                                    idx: usize,
                                                    id: &str,
                                                    tip: &str,
                                                    paint: &dyn Fn(&egui::Painter, egui::Pos2, Color32)|
                             -> bool {
                                let r = Rect::from_center_size(
                                    pos2(act_start_x + idx as f32 * act_step, act_cy),
                                    Vec2::splat(30.0),
                                );
                                let resp = ui
                                    .interact(r, Id::new(id), Sense::click())
                                    .on_hover_cursor(CursorIcon::PointingHand)
                                    .on_hover_text(tip);
                                let ht = if anim {
                                    ui.ctx().animate_bool_with_time(
                                        resp.id.with("bh"),
                                        resp.hovered(),
                                        0.10,
                                    )
                                } else if resp.hovered() {
                                    1.0
                                } else {
                                    0.0
                                };
                                let pt = if anim {
                                    ui.ctx().animate_bool_with_time(
                                        resp.id.with("bp"),
                                        resp.is_pointer_button_down_on(),
                                        0.06,
                                    )
                                } else {
                                    0.0
                                };
                                let fg = lerp_c(pal.on_surface_variant, pal.on_surface, ht);
                                let c = pos2(r.center().x, r.center().y + pt * 0.8);
                                paint(ui.painter(), c, fg);
                                resp.clicked()
                            };

                            if draw_bare_action(
                                ui,
                                0,
                                "np_fs_like",
                                if is_fav {
                                    "Remove from Favorites"
                                } else {
                                    "Add to Favorites"
                                },
                                &|p, c, fg| {
                                    paint_heart(
                                        p,
                                        c,
                                        6.6,
                                        is_fav,
                                        if is_fav { pal.primary } else { fg },
                                    );
                                },
                            ) {
                                action_like = true;
                            }
                            if draw_bare_action(
                                ui,
                                1,
                                "np_fs_dis",
                                "Dislike (Ban)",
                                &|p, c, fg| {
                                    paint_dislike_icon(
                                        p,
                                        c,
                                        6.3,
                                        if is_disliked { pal.error } else { fg },
                                    );
                                },
                            ) {
                                action_dislike = true;
                            }
                            if draw_bare_action(
                                ui,
                                2,
                                "np_fs_rad",
                                "Start Radio",
                                &|p, c, fg| {
                                    paint_infinity(
                                        p,
                                        c,
                                        6.6,
                                        if self.library.autoplay {
                                            pal.primary
                                        } else {
                                            fg
                                        },
                                    );
                                },
                            ) {
                                action_radio = true;
                            }
                            if draw_bare_action(
                                ui,
                                3,
                                "np_fs_dl",
                                if dl_done {
                                    "Downloaded"
                                } else {
                                    "Download offline"
                                },
                                &|p, c, fg| {
                                    if dl_done {
                                        paint_check_circle(p, c, 6.4, pal.success);
                                    } else {
                                        paint_download_icon(p, c, 6.2, fg);
                                    }
                                },
                            ) && !dl_done
                            {
                                action_download = true;
                            }
                            if draw_bare_action(
                                ui,
                                4,
                                "np_fs_pl",
                                "Add to Playlist",
                                &|p, c, fg| paint_plus(p, c, 6.0, fg),
                            ) {
                                action_playlist = true;
                            }
                            if draw_bare_action(
                                ui,
                                5,
                                "np_fs_fx",
                                "Audio FX",
                                &|p, c, fg| {
                                    p.text(
                                        c,
                                        Align2::CENTER_CENTER,
                                        "FX",
                                        FontId::monospace(10.0),
                                        if self.audio_fx.is_active() {
                                            pal.primary
                                        } else {
                                            fg
                                        },
                                    );
                                },
                            ) {
                                toggle_fx_from_np = true;
                            }
                        },
                    );

                    // Right-edge backgroundless "<" toggle to bring back the Queue column
                    let tog_rect = Rect::from_center_size(
                        pos2(full_rect.right() - 20.0, full_rect.top() + 46.0 + body_h * 0.72),
                        vec2(28.0, 52.0),
                    );
                    let tog_resp = ui
                        .interact(tog_rect, Id::new("np_queue_expand"), Sense::click())
                        .on_hover_cursor(CursorIcon::PointingHand)
                        .on_hover_text("Show queue panel");
                    let th = if anim {
                        ui.ctx().animate_bool_with_time(
                            Id::new("np_tog_ex_hov"),
                            tog_resp.hovered(),
                            0.10,
                        )
                    } else if tog_resp.hovered() {
                        1.0
                    } else {
                        0.0
                    };
                    ui.painter().text(
                        pos2(tog_rect.center().x - th * 2.0, tog_rect.center().y),
                        Align2::CENTER_CENTER,
                        "<",
                        FontId::monospace(17.0),
                        lerp_c(pal.text_dim, pal.on_surface, 0.45 + th * 0.55),
                    );
                    if tog_resp.clicked() {
                        self.np_fullscreen_mode = false;
                    }
                } else {
                // Keep anim bool updated so collapsing/expanding always animates both directions
                let _ = if anim {
                    ui.ctx()
                        .animate_bool_with_time(Id::new("np_fs_anim"), false, 0.24)
                } else {
                    0.0
                };
                ui.horizontal_top(|ui| {
                    ui.spacing_mut().item_spacing.x = 0.0;

                    // ==== LEFT COLUMN: Large Static Square Cover + Telemetry + 28-Bar Visualizer ====
                    ui.allocate_ui_with_layout(
                        vec2(left_w, body_h),
                        Layout::top_down(Align::Center),
                        |ui| {
                            ui.spacing_mut().item_spacing.y = 0.0;
                            let max_art_h = (body_h - 148.0).clamp(200.0, 460.0);
                            let max_art_w = (left_w - 56.0).clamp(200.0, 460.0);
                            let art_side = max_art_h.min(max_art_w);
                            let stack_h = art_side + 86.0;
                            let top_pad = ((body_h - stack_h) * 0.46).max(20.0) + cascade_y * 0.5;
                            ui.add_space(top_pad);

                            // Huge crisp static square cover (r=0, 1px hairline + [ ] brackets + smooth zoom/fade on switch)
                            let (art_rect, _) =
                                ui.allocate_exact_size(Vec2::splat(art_side), Sense::hover());
                            let alpha = self.thumb_alpha(&track.id, now);
                            let eased_a = 1.0 - (1.0 - alpha).powi(3);
                            let anim_art_rect = if anim && eased_a < 0.999 {
                                let inset = (1.0 - eased_a) * (art_side * 0.04);
                                art_rect.shrink(inset)
                            } else {
                                art_rect
                            };
                            draw_thumbnail(
                                ui,
                                anim_art_rect,
                                cover_tex.as_ref(),
                                0.0,
                                eased_a,
                                false,
                                false,
                                false,
                                now,
                                &pal,
                            );
                            ui.painter().rect_stroke(
                                art_rect,
                                CornerRadius::ZERO,
                                Stroke::new(1.0_f32, HAIRLINE),
                                StrokeKind::Inside,
                            );
                            paint_corner_brackets(
                                ui.painter(),
                                art_rect.expand(6.0),
                                8.0,
                                Color32::from_rgb(56, 56, 56),
                            );

                            ui.add_space(16.0);

                            // Technical Telemetry Bar directly beneath cover
                            let (tel_rect, tel_resp) =
                                ui.allocate_exact_size(vec2(art_side, 28.0), Sense::hover());
                            let tp = ui.painter();
                            tp.rect_filled(
                                tel_rect,
                                CornerRadius::same(2),
                                Color32::from_rgb(10, 10, 12),
                            );
                            tp.rect_stroke(
                                tel_rect,
                                CornerRadius::same(2),
                                Stroke::new(1.0_f32, HAIRLINE),
                                StrokeKind::Inside,
                            );
                            let live_audio = self
                                .player_status
                                .current_track
                                .as_ref()
                                .filter(|ct| ct.id == track.id && !self.is_resolving)
                                .map(|_| &self.player_status);
                            let src_badge = format_live_audio_badge(
                                &track,
                                is_offline,
                                live_audio,
                                art_side >= 330.0,
                            );
                            let left_tel_txt = if art_side >= 390.0 || !self.audio_fx.is_active() {
                                format!("SRC // {src_badge}")
                            } else {
                                src_badge
                            };
                            tp.text(
                                pos2(tel_rect.left() + 10.0, tel_rect.center().y),
                                Align2::LEFT_CENTER,
                                left_tel_txt,
                                FontId::monospace(9.0),
                                pal.on_surface_variant,
                            );
                            let fx_str = if self.audio_fx.is_active() {
                                format!(
                                    "● FX // {} {:.2}x",
                                    self.audio_fx.label(),
                                    self.audio_fx.speed
                                )
                            } else {
                                "FX // DIRECT".to_string()
                            };
                            tp.text(
                                pos2(tel_rect.right() - 10.0, tel_rect.center().y),
                                Align2::RIGHT_CENTER,
                                fx_str,
                                FontId::monospace(9.0),
                                if self.audio_fx.is_active() {
                                    pal.primary
                                } else {
                                    pal.text_dim
                                },
                            );
                            tel_resp.on_hover_text(format_audio_quality_tooltip(
                                &track,
                                is_offline,
                                live_audio,
                            ));

                            if self.library.visualizer_enabled {
                                ui.add_space(12.0);
                                // Live 28-bar Dot-Matrix Hi-Fi Visualizer with falling red peak dots
                                paint_hifi_visualizer(
                                    ui,
                                    art_side,
                                    28.0,
                                    &self.vis_bars,
                                    &self.vis_peaks,
                                    &pal,
                                );
                            }
                        },
                    );

                    // ==== RIGHT COLUMN: Hairline Divider + Waveform Deck + [UP NEXT | AUDIO FX] ====
                    ui.allocate_ui_with_layout(
                        vec2(right_w, body_h),
                        Layout::top_down(Align::LEFT),
                        |ui| {
                            let panel_rect = ui.available_rect_before_wrap();
                            ui.painter().line_segment(
                                [panel_rect.left_top(), panel_rect.left_bottom()],
                                Stroke::new(1.0_f32, HAIRLINE),
                            );
                            ui.spacing_mut().item_spacing.y = 0.0;

                            // ---- Top Playback Controls Section ----
                            let pad_x = if right_w >= 500.0 { 28.0 } else { 18.0 };
                            let deck_w = (right_w - pad_x * 2.0).max(260.0);
                            Frame::NONE
                                .inner_margin(Margin {
                                    left: pad_x as i8,
                                    right: pad_x as i8,
                                    top: (18.0 + cascade_y) as i8,
                                    bottom: 14,
                                })
                                .show(ui, |ui| {
                                    ui.set_width(deck_w);
                                    ui.spacing_mut().item_spacing.y = 0.0;

                                    // Track Title + Artist
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(&track.title)
                                                .font(self.bold_font(22.0))
                                                .color(pal.on_surface),
                                        )
                                        .truncate(),
                                    )
                                    .on_hover_text(&track.title);
                                    ui.add_space(4.0);
                                    let ch = if track.channel.is_empty() {
                                        "YouTube"
                                    } else {
                                        track.channel.as_str()
                                    };
                                    ui.horizontal(|ui| {
                                        ui.spacing_mut().item_spacing.x = 8.0;
                                        let live_audio = self
                                            .player_status
                                            .current_track
                                            .as_ref()
                                            .filter(|ct| {
                                                ct.id == track.id && !self.is_resolving
                                            })
                                            .map(|_| &self.player_status);
                                        draw_tech_audio_badge(
                                            ui,
                                            &track,
                                            is_offline,
                                            live_audio,
                                            true,
                                            &pal,
                                        );
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new(truncate_text(ch, 48))
                                                    .font(FontId::monospace(11.5))
                                                    .color(pal.on_surface_variant),
                                            )
                                            .truncate(),
                                        );
                                    });

                                    ui.add_space(16.0);

                                    // 72-Bar Interactive Waveform Seekbar!
                                    let duration = self.player_status.duration.max(0.0);
                                    let has_duration = duration > 0.5;
                                    let pos = if self.is_seeking {
                                        self.seek_draft
                                    } else {
                                        self.player_status.position
                                    }
                                    .clamp(0.0, if has_duration { duration } else { 1.0 });
                                    let frac = if has_duration {
                                        (pos / duration) as f32
                                    } else {
                                        0.0
                                    };
                                    let buffered_frac = if has_duration
                                        && self.player_status.buffered_until > 0.0
                                    {
                                        Some((self.player_status.buffered_until / duration) as f32)
                                    } else {
                                        None
                                    };
                                    if let Some((new_frac, dragging, committed)) = waveform_seekbar(
                                        ui,
                                        "np_waveform_seek",
                                        deck_w,
                                        48.0,
                                        &self.wf_bars,
                                        frac,
                                        buffered_frac,
                                        has_duration,
                                        duration,
                                        is_loading,
                                        &pal,
                                    ) {
                                        let target = (new_frac as f64) * duration;
                                        if dragging {
                                            self.is_seeking = true;
                                            self.seek_draft = target;
                                        }
                                        if committed {
                                            self.is_seeking = false;
                                            self.seek_draft = target;
                                            let _ = self.mpv.seek(target);
                                        }
                                    }
                                    ui.add_space(4.0);
                                    ui.allocate_ui_with_layout(
                                        vec2(deck_w, 18.0),
                                        Layout::left_to_right(Align::Center),
                                        |ui| {
                                            ui.label(
                                                RichText::new(format_time(pos))
                                                    .font(FontId::monospace(12.5))
                                                    .color(pal.on_surface),
                                            );
                                            ui.with_layout(
                                                Layout::right_to_left(Align::Center),
                                                |ui| {
                                                    let tot = if has_duration {
                                                        format_time(duration)
                                                    } else {
                                                        "--:--".to_string()
                                                    };
                                                    ui.label(
                                                        RichText::new(tot)
                                                            .font(FontId::monospace(12.5))
                                                            .color(pal.on_surface_variant),
                                                    );
                                                },
                                            );
                                        },
                                    );

                                    ui.add_space(10.0);

                                    // Mathematically Centered 2 — [PLAY] — 2 Transport Row (0.0px drift!)
                                    let (tr_rect, _) = ui
                                        .allocate_exact_size(vec2(deck_w, 54.0), Sense::hover());
                                    let tcx = tr_rect.center().x;
                                    let tcy = tr_rect.center().y;
                                    let s1 = 56.0;
                                    let s2 = 46.0;

                                    // Shuffle (tcx - s1 - s2)
                                    let shuf_on = self.library.shuffle;
                                    if dock_placed_icon_btn(
                                        ui,
                                        Rect::from_center_size(
                                            pos2(tcx - s1 - s2, tcy),
                                            Vec2::splat(36.0),
                                        ),
                                        "np_tr_shuf",
                                        "Shuffle",
                                        &pal,
                                        |p, r, hov| {
                                            let c = if shuf_on || hov {
                                                pal.on_surface
                                            } else {
                                                pal.on_surface_variant
                                            };
                                            paint_shuffle(p, r.center(), 8.0, c);
                                            if shuf_on {
                                                p.circle_filled(
                                                    pos2(r.center().x, r.bottom() - 3.0),
                                                    2.0,
                                                    pal.primary,
                                                );
                                            }
                                        },
                                    ) {
                                        self.toggle_shuffle();
                                    }

                                    // Prev (tcx - s1)
                                    if dock_placed_icon_btn(
                                        ui,
                                        Rect::from_center_size(
                                            pos2(tcx - s1, tcy),
                                            Vec2::splat(40.0),
                                        ),
                                        "np_tr_prev",
                                        "Previous",
                                        &pal,
                                        |p, r, hov| {
                                            paint_skip(
                                                p,
                                                r.center(),
                                                9.2,
                                                false,
                                                if hov {
                                                    pal.on_surface
                                                } else {
                                                    pal.on_surface_variant
                                                },
                                            );
                                        },
                                    ) {
                                        self.play_prev();
                                    }

                                    // Monolithic 52x52 Play/Pause strictly at (tcx, tcy)!
                                    let fab_r = Rect::from_center_size(
                                        pos2(tcx, tcy),
                                        Vec2::splat(52.0),
                                    );
                                    let fab_resp = ui
                                        .interact(fab_r, Id::new("np_tr_play"), Sense::click())
                                        .on_hover_cursor(CursorIcon::PointingHand)
                                        .on_hover_text(if is_playing {
                                            "Pause (Space)"
                                        } else {
                                            "Play (Space)"
                                        });
                                    let fp = ui.painter();
                                    fp.rect_filled(
                                        fab_r,
                                        CornerRadius::same(2),
                                        if fab_resp.hovered() {
                                            Color32::WHITE
                                        } else {
                                            pal.on_surface
                                        },
                                    );
                                    if is_loading {
                                        paint_spinner_arc(
                                            fp,
                                            fab_r.center(),
                                            20.0,
                                            now as f32 * 5.0,
                                            pal.primary,
                                        );
                                    }
                                    if is_playing {
                                        paint_pause_bars(fp, fab_r.center(), 9.2, OLED_BLACK);
                                        fp.circle_filled(
                                            pos2(fab_r.right() - 6.0, fab_r.top() + 6.0),
                                            2.5,
                                            pal.primary,
                                        );
                                    } else {
                                        paint_play_triangle(
                                            fp,
                                            fab_r.center() + vec2(2.0, 0.0),
                                            9.6,
                                            OLED_BLACK,
                                        );
                                    }
                                    if fab_resp.clicked() {
                                        self.toggle_play_pause();
                                    }

                                    // Next (tcx + s1)
                                    if dock_placed_icon_btn(
                                        ui,
                                        Rect::from_center_size(
                                            pos2(tcx + s1, tcy),
                                            Vec2::splat(40.0),
                                        ),
                                        "np_tr_next",
                                        "Next",
                                        &pal,
                                        |p, r, hov| {
                                            paint_skip(
                                                p,
                                                r.center(),
                                                9.2,
                                                true,
                                                if hov {
                                                    pal.on_surface
                                                } else {
                                                    pal.on_surface_variant
                                                },
                                            );
                                        },
                                    ) {
                                        self.play_next();
                                    }

                                    // Repeat (tcx + s1 + s2)
                                    let rep = self.library.repeat;
                                    if dock_placed_icon_btn(
                                        ui,
                                        Rect::from_center_size(
                                            pos2(tcx + s1 + s2, tcy),
                                            Vec2::splat(36.0),
                                        ),
                                        "np_tr_rep",
                                        "Repeat",
                                        &pal,
                                        |p, r, hov| {
                                            let active = rep != RepeatMode::Off;
                                            let c = if active || hov {
                                                pal.on_surface
                                            } else {
                                                pal.on_surface_variant
                                            };
                                            paint_repeat(
                                                p,
                                                r.center(),
                                                8.0,
                                                rep == RepeatMode::One,
                                                c,
                                            );
                                            if active {
                                                p.circle_filled(
                                                    pos2(r.center().x, r.bottom() - 3.0),
                                                    2.0,
                                                    pal.primary,
                                                );
                                            }
                                        },
                                    ) {
                                        self.cycle_repeat();
                                    }

                                    // Centered clickable "● RADIO" indicator strictly beneath Play/Pause (ONLY shown when Radio is ON)
                                    if self.library.autoplay {
                                        ui.add_space(4.0);
                                        let (rad_row, _) = ui
                                            .allocate_exact_size(vec2(deck_w, 16.0), Sense::hover());
                                        let rad_hit = Rect::from_center_size(
                                            pos2(rad_row.center().x, rad_row.center().y),
                                            vec2(64.0, 16.0),
                                        );
                                        let rad_resp = ui
                                            .interact(
                                                rad_hit,
                                                Id::new("np_under_play_radio"),
                                                Sense::click(),
                                            )
                                            .on_hover_cursor(CursorIcon::PointingHand)
                                            .on_hover_text("Radio: On (click to turn off)");
                                        ui.painter().text(
                                            rad_hit.center(),
                                            Align2::CENTER_CENTER,
                                            "● RADIO",
                                            FontId::monospace(9.5),
                                            pal.primary,
                                        );
                                        if rad_resp.clicked() {
                                            action_radio = true;
                                        }
                                    }

                                    ui.add_space(10.0);

                                    // Compact Action Row (LIKE, BAN, RADIO, DL, +Q, +PL, VID, FX) + Inline/Compact Volume
                                    let is_fav = self.library.is_favorite(&track.id);
                                    let dl_state = self.download_state(&track.id);
                                    let show_vid =
                                        track.supports_video() && !is_local_track(&track);
                                    let mut drew_np_vol = false;
                                    ui.horizontal(|ui| {
                                        ui.spacing_mut().item_spacing.x = 5.0;
                                        if np_icon_pill(
                                            ui,
                                            "np_act_like",
                                            if is_fav { "Unlike" } else { "Like" },
                                            is_fav,
                                            false,
                                            &pal,
                                            anim,
                                            |p, c, fg| {
                                                paint_heart(
                                                    p,
                                                    c,
                                                    6.2,
                                                    is_fav,
                                                    if is_fav { pal.primary } else { fg },
                                                );
                                            },
                                        ) {
                                            action_like = true;
                                        }
                                        if np_icon_pill(
                                            ui,
                                            "np_act_dislike",
                                            "Not Interested",
                                            false,
                                            true,
                                            &pal,
                                            anim,
                                            |p, c, fg| paint_dislike_icon(p, c, 6.0, fg),
                                        ) {
                                            action_dislike = true;
                                        }
                                        let is_radio_on = self.library.autoplay;
                                        if np_icon_pill(
                                            ui,
                                            "np_act_radio",
                                            if is_radio_on {
                                                "Radio: On (click to turn off)"
                                            } else {
                                                "Start Radio from this track"
                                            },
                                            is_radio_on,
                                            false,
                                            &pal,
                                            anim,
                                            |p, c, fg| {
                                                paint_infinity(
                                                    p,
                                                    c,
                                                    6.4,
                                                    if is_radio_on { pal.primary } else { fg },
                                                );
                                            },
                                        ) {
                                            action_radio = true;
                                        }
                                        let dl_done =
                                            matches!(dl_state, TrackDownloadState::Downloaded);
                                        let dl_tip_owned: String;
                                        let dl_tip = match dl_state {
                                            TrackDownloadState::Downloaded => "Downloaded",
                                            TrackDownloadState::Downloading(frac) => {
                                                let pct = (frac * 100.0).round().clamp(0.0, 100.0)
                                                    as u32;
                                                dl_tip_owned = format!(
                                                    "Downloading {pct}% (click to cancel)"
                                                );
                                                dl_tip_owned.as_str()
                                            }
                                            TrackDownloadState::Queued => {
                                                "Queued for download (click to remove)"
                                            }
                                            TrackDownloadState::None => "Download offline",
                                        };
                                        if np_icon_pill(
                                            ui,
                                            "np_act_dl",
                                            dl_tip,
                                            dl_done,
                                            false,
                                            &pal,
                                            anim,
                                            |p, c, fg| match dl_state {
                                                TrackDownloadState::Downloaded => {
                                                    paint_check_circle(p, c, 6.2, pal.success);
                                                }
                                                TrackDownloadState::Downloading(frac) => {
                                                    p.circle_stroke(
                                                        c,
                                                        6.2,
                                                        Stroke::new(1.5_f32, HAIRLINE_ACTIVE),
                                                    );
                                                    paint_progress_arc(
                                                        p,
                                                        c,
                                                        6.2,
                                                        frac.clamp(0.05, 1.0),
                                                        pal.primary,
                                                    );
                                                }
                                                TrackDownloadState::Queued => {
                                                    p.circle_stroke(
                                                        c,
                                                        6.0,
                                                        Stroke::new(1.3_f32, HAIRLINE_ACTIVE),
                                                    );
                                                    paint_spinner_arc(
                                                        p,
                                                        c,
                                                        6.0,
                                                        now as f32 * 2.5,
                                                        pal.primary,
                                                    );
                                                }
                                                TrackDownloadState::None => {
                                                    paint_download_icon(p, c, 6.0, fg);
                                                }
                                            },
                                        ) && !dl_done
                                        {
                                            action_download = true;
                                        }
                                        if np_icon_pill(
                                            ui,
                                            "np_act_queue",
                                            "Add to Queue",
                                            false,
                                            false,
                                            &pal,
                                            anim,
                                            |p, c, fg| paint_add_queue_icon(p, c, 6.0, fg),
                                        ) {
                                            action_queue = true;
                                        }
                                        if np_icon_pill(
                                            ui,
                                            "np_act_playlist",
                                            "Add to Playlist",
                                            false,
                                            false,
                                            &pal,
                                            anim,
                                            |p, c, fg| paint_plus(p, c, 5.8, fg),
                                        ) {
                                            action_playlist = true;
                                        }
                                        if show_vid {
                                            let vid_on = self.video_mode != VideoMode::Off;
                                            if np_icon_pill(
                                                ui,
                                                "np_act_video",
                                                if vid_on {
                                                    "Disable Video"
                                                } else {
                                                    "Watch Video"
                                                },
                                                vid_on,
                                                false,
                                                &pal,
                                                anim,
                                                |p, c, fg| paint_video_icon(p, c, 5.8, fg),
                                            ) {
                                                action_video = true;
                                            }
                                        }
                                        if !is_local_track(&track) && !track.url.trim().is_empty() {
                                            if np_icon_pill(
                                                ui,
                                                "np_act_copy_link",
                                                "Copy Link",
                                                false,
                                                false,
                                                &pal,
                                                anim,
                                                |p, c, fg| paint_link_icon(p, c, 5.8, fg),
                                            ) {
                                                action_copy_link = true;
                                            }
                                        }

                                        // [FX] hardware drawer toggle chip in Now Playing action bar
                                        let fx_on = self.audio_fx.is_active();
                                        let fx_lbl = if fx_on {
                                            format!("FX:{}", self.audio_fx.label())
                                        } else {
                                            "FX".to_string()
                                        };
                                        let fx_bw = if fx_on {
                                            (fx_lbl.len() as f32 * 6.4 + 22.0).clamp(58.0, 96.0)
                                        } else {
                                            38.0
                                        };
                                        let (fx_r, fx_btn_resp) = ui
                                            .allocate_exact_size(vec2(fx_bw, 34.0), Sense::click());
                                        let fx_btn_resp = fx_btn_resp
                                            .on_hover_cursor(CursorIcon::PointingHand)
                                            .on_hover_text("Toggle Audio FX drawer");
                                        let fbp = ui.painter();
                                        fbp.rect_filled(
                                            fx_r,
                                            CornerRadius::same(2),
                                            if fx_on || self.fx_drawer_open || fx_btn_resp.hovered()
                                            {
                                                pal.surface_highest
                                            } else {
                                                pal.surface_container
                                            },
                                        );
                                        fbp.rect_stroke(
                                            fx_r,
                                            CornerRadius::same(2),
                                            Stroke::new(
                                                1.0_f32,
                                                if fx_on || self.fx_drawer_open {
                                                    pal.primary
                                                } else if fx_btn_resp.hovered() {
                                                    HAIRLINE_ACTIVE
                                                } else {
                                                    HAIRLINE
                                                },
                                            ),
                                            StrokeKind::Inside,
                                        );
                                        if fx_on {
                                            fbp.circle_filled(
                                                pos2(fx_r.left() + 8.0, fx_r.center().y),
                                                2.3,
                                                pal.primary,
                                            );
                                            fbp.text(
                                                pos2(fx_r.left() + 14.0, fx_r.center().y),
                                                Align2::LEFT_CENTER,
                                                &fx_lbl,
                                                FontId::monospace(9.6),
                                                pal.on_surface,
                                            );
                                        } else {
                                            fbp.text(
                                                fx_r.center(),
                                                Align2::CENTER_CENTER,
                                                &fx_lbl,
                                                FontId::monospace(10.0),
                                                if self.fx_drawer_open || fx_btn_resp.hovered() {
                                                    pal.on_surface
                                                } else {
                                                    pal.on_surface_variant
                                                },
                                            );
                                        }
                                        if fx_btn_resp.clicked() {
                                            toggle_fx_from_np = true;
                                        }

                                        // Right-aligned inline Volume inside same row when room allows
                                        if ui.available_width() >= 118.0 {
                                            drew_np_vol = true;
                                            ui.with_layout(
                                                Layout::right_to_left(Align::Center),
                                                |ui| {
                                                    ui.spacing_mut().item_spacing.x = 6.0;
                                                    ui.label(
                                                        RichText::new(format!(
                                                            "{:02}%",
                                                            self.volume
                                                        ))
                                                        .font(FontId::monospace(10.0))
                                                        .color(pal.on_surface_variant),
                                                    );
                                                    let vw = (ui.available_width() - 34.0)
                                                        .clamp(60.0, 110.0);
                                                    if let Some((f, dragging, committed)) =
                                                        m3_slider(
                                                            ui,
                                                            "np_vol_slider",
                                                            vw,
                                                            18.0,
                                                            self.volume as f32 / 100.0,
                                                            true,
                                                            None,
                                                            false,
                                                            false,
                                                            &pal,
                                                            anim,
                                                        )
                                                    {
                                                        let v = (f * 100.0)
                                                            .round()
                                                            .clamp(0.0, 100.0)
                                                            as u8;
                                                        if v != self.volume {
                                                            self.volume = v;
                                                            if v > 0 {
                                                                self.pre_mute_volume = v;
                                                            }
                                                            let _ = self.mpv.set_volume(v);
                                                            self.library.volume = v;
                                                            self.volume_dirty = true;
                                                        }
                                                        if committed
                                                            && !dragging
                                                            && self.volume_dirty
                                                        {
                                                            self.save_lib();
                                                            self.volume_dirty = false;
                                                        }
                                                    }
                                                    let vol = self.volume;
                                                    if icon_button(
                                                        ui,
                                                        vec2(24.0, 24.0),
                                                        if vol == 0 { "Unmute" } else { "Mute" },
                                                        &pal,
                                                        anim,
                                                        |p, r, hov| {
                                                            paint_speaker(
                                                                p,
                                                                r.center(),
                                                                6.0,
                                                                vol,
                                                                if hov {
                                                                    pal.on_surface
                                                                } else {
                                                                    pal.on_surface_variant
                                                                },
                                                            );
                                                        },
                                                    )
                                                    .clicked()
                                                    {
                                                        if self.volume > 0 {
                                                            self.pre_mute_volume = self.volume;
                                                            self.volume = 0;
                                                        } else {
                                                            self.volume =
                                                                self.pre_mute_volume.max(40);
                                                        }
                                                        let _ = self.mpv.set_volume(self.volume);
                                                        self.library.volume = self.volume;
                                                        self.save_lib();
                                                        self.volume_dirty = false;
                                                    }
                                                },
                                            );
                                        }
                                    });

                                    // Compact fallback Volume row when right column is too narrow for inline placement
                                    if !drew_np_vol {
                                        ui.add_space(8.0);
                                        ui.horizontal(|ui| {
                                            ui.spacing_mut().item_spacing.x = 8.0;
                                            let vol = self.volume;
                                            if icon_button(
                                                ui,
                                                vec2(24.0, 24.0),
                                                if vol == 0 { "Unmute" } else { "Mute" },
                                                &pal,
                                                anim,
                                                |p, r, hov| {
                                                    paint_speaker(
                                                        p,
                                                        r.center(),
                                                        6.0,
                                                        vol,
                                                        if hov {
                                                            pal.on_surface
                                                        } else {
                                                            pal.on_surface_variant
                                                        },
                                                    );
                                                },
                                            )
                                            .clicked()
                                            {
                                                if self.volume > 0 {
                                                    self.pre_mute_volume = self.volume;
                                                    self.volume = 0;
                                                } else {
                                                    self.volume = self.pre_mute_volume.max(40);
                                                }
                                                let _ = self.mpv.set_volume(self.volume);
                                                self.library.volume = self.volume;
                                                self.save_lib();
                                                self.volume_dirty = false;
                                            }
                                            let vw = (deck_w - 76.0).clamp(110.0, 220.0);
                                            if let Some((f, dragging, committed)) = m3_slider(
                                                ui,
                                                "np_vol_slider_row",
                                                vw,
                                                18.0,
                                                self.volume as f32 / 100.0,
                                                true,
                                                None,
                                                false,
                                                false,
                                                &pal,
                                                anim,
                                            ) {
                                                let v = (f * 100.0).round().clamp(0.0, 100.0) as u8;
                                                if v != self.volume {
                                                    self.volume = v;
                                                    if v > 0 {
                                                        self.pre_mute_volume = v;
                                                    }
                                                    let _ = self.mpv.set_volume(v);
                                                    self.library.volume = v;
                                                    self.volume_dirty = true;
                                                }
                                                if committed && !dragging && self.volume_dirty {
                                                    self.save_lib();
                                                    self.volume_dirty = false;
                                                }
                                            }
                                            ui.label(
                                                RichText::new(format!("{:02}%", self.volume))
                                                    .font(FontId::monospace(10.0))
                                                    .color(pal.on_surface_variant),
                                            );
                                        });
                                    }
                                });

                            // ---- Clean UP NEXT Hairline Header (Audio FX lives in its own slide-out drawer!) ----
                            let (tab_bar_r, _) =
                                ui.allocate_exact_size(vec2(right_w, 34.0), Sense::hover());
                            let tbp = ui.painter();
                            tbp.rect_filled(
                                tab_bar_r,
                                CornerRadius::ZERO,
                                Color32::from_rgb(7, 7, 9),
                            );
                            tbp.line_segment(
                                [tab_bar_r.left_top(), tab_bar_r.right_top()],
                                Stroke::new(1.0_f32, HAIRLINE),
                            );
                            tbp.line_segment(
                                [tab_bar_r.left_bottom(), tab_bar_r.right_bottom()],
                                Stroke::new(1.0_f32, HAIRLINE),
                            );
                            tbp.text(
                                pos2(tab_bar_r.left() + pad_x, tab_bar_r.center().y),
                                Align2::LEFT_CENTER,
                                "UP NEXT",
                                FontId::monospace(11.0),
                                pal.on_surface,
                            );
                            tbp.text(
                                pos2(tab_bar_r.right() - pad_x, tab_bar_r.center().y),
                                Align2::RIGHT_CENTER,
                                format!("{:02} TRK", up_next.len()),
                                FontId::monospace(10.0),
                                pal.on_surface_variant,
                            );

                            // ---- Bottom UP NEXT List ----
                            let tab_body_h = (panel_rect.bottom() - tab_bar_r.bottom()).max(120.0);
                            Frame::NONE
                                .inner_margin(Margin::symmetric(pad_x as i8, 10))
                                .show(ui, |ui| {
                                    ui.set_width(deck_w);
                                    ui.set_min_height((tab_body_h - 20.0).max(100.0));

                                    if up_next.is_empty() && !self.library.autoplay {
                                        ui.add_space(14.0);
                                        ui.label(
                                            RichText::new(
                                                "Queue tracks or enable Radio to see upcoming tracks.",
                                            )
                                            .font(FontId::monospace(11.0))
                                            .color(pal.on_surface_variant),
                                        );
                                    } else {
                                        ScrollArea::vertical()
                                            .id_salt("np_up_next_scroll")
                                            .max_height((tab_body_h - 22.0).max(100.0))
                                            .auto_shrink([false, false])
                                            .show(ui, |ui| {
                                                ui.vertical(|ui| {
                                                    let row_w = ui.available_width();
                                                    ui.set_width(row_w);
                                                    ui.spacing_mut().item_spacing.y = 2.0;
                                                    for (idx, (ut, src, tag)) in
                                                        up_next.iter().enumerate()
                                                    {
                                                        self.request_thumb(ut, now);
                                                        let (r, resp) = ui.allocate_exact_size(
                                                            vec2(row_w, 48.0),
                                                            Sense::click(),
                                                        );
                                                        let resp = resp.on_hover_cursor(
                                                            CursorIcon::PointingHand,
                                                        );
                                                        if resp.hovered() {
                                                            ui.painter().rect_filled(
                                                                r,
                                                                CornerRadius::same(2),
                                                                pal.surface_highest,
                                                            );
                                                        }
                                                        ui.painter().line_segment(
                                                            [
                                                                pos2(r.left(), r.bottom()),
                                                                pos2(r.right(), r.bottom()),
                                                            ],
                                                            Stroke::new(
                                                                1.0_f32,
                                                                Color32::from_rgb(18, 18, 18),
                                                            ),
                                                        );
                                                        ui.painter().text(
                                                            pos2(r.left() + 6.0, r.center().y),
                                                            Align2::LEFT_CENTER,
                                                            format!("{:02}", idx + 1),
                                                            FontId::monospace(10.5),
                                                            pal.text_dim,
                                                        );
                                                        let ar = Rect::from_min_size(
                                                            pos2(
                                                                r.left() + 26.0,
                                                                r.center().y - 18.0,
                                                            ),
                                                            Vec2::splat(36.0),
                                                        );
                                                        draw_thumbnail(
                                                            ui,
                                                            ar,
                                                            self.thumbnails.get(&ut.id),
                                                            0.0,
                                                            self.thumb_alpha(&ut.id, now),
                                                            resp.hovered(),
                                                            false,
                                                            false,
                                                            now,
                                                            &pal,
                                                        );
                                                        ui.painter().rect_stroke(
                                                            ar,
                                                            CornerRadius::ZERO,
                                                            Stroke::new(1.0_f32, HAIRLINE),
                                                            StrokeKind::Inside,
                                                        );
                                                        let dur_str =
                                                            (ut.duration_secs > 0).then(|| {
                                                                format_time(ut.duration_secs as f64)
                                                            });
                                                        let dur_reserve = if dur_str.is_some() {
                                                            42.0
                                                        } else {
                                                            8.0
                                                        };
                                                        if let Some(ref ds) = dur_str {
                                                            ui.painter().text(
                                                                pos2(r.right() - 6.0, r.center().y),
                                                                Align2::RIGHT_CENTER,
                                                                ds,
                                                                FontId::monospace(10.0),
                                                                pal.text_dim,
                                                            );
                                                        }
                                                        let tr = Rect::from_min_max(
                                                            pos2(ar.right() + 10.0, r.top() + 6.0),
                                                            pos2(
                                                                (r.right() - dur_reserve)
                                                                    .max(ar.right() + 40.0),
                                                                r.bottom() - 6.0,
                                                            ),
                                                        );
                                                        let mut tu = ui.new_child(
                                                            egui::UiBuilder::new().max_rect(tr),
                                                        );
                                                        tu.vertical(|ui| {
                                                            ui.spacing_mut().item_spacing.y = 2.0;
                                                            ui.add(
                                                                egui::Label::new(
                                                                    RichText::new(&ut.title)
                                                                        .font(self.bold_font(12.2))
                                                                        .color(pal.on_surface),
                                                                )
                                                                .truncate()
                                                                .selectable(false),
                                                            );
                                                            ui.add(
                                                                egui::Label::new(
                                                                    RichText::new(format!(
                                                                        "[{tag}] {}",
                                                                        if ut.channel.is_empty() {
                                                                            "YouTube"
                                                                        } else {
                                                                            ut.channel.as_str()
                                                                        }
                                                                    ))
                                                                    .font(FontId::monospace(9.8))
                                                                    .color(pal.on_surface_variant),
                                                                )
                                                                .truncate()
                                                                .selectable(false),
                                                            );
                                                        });
                                                        if resp.clicked() {
                                                            clicked_up_next = Some(match src {
                                                                UpNextSource::Queue(q) => {
                                                                    UpNextSource::Queue(*q)
                                                                }
                                                                UpNextSource::Context(c) => {
                                                                    UpNextSource::Context(*c)
                                                                }
                                                                UpNextSource::Wave(w) => {
                                                                    UpNextSource::Wave(*w)
                                                                }
                                                            });
                                                        }
                                                    }

                                                    // [ LOAD MORE ] button for Radio directly at the bottom of UP NEXT
                                                    if self.library.autoplay {
                                                        ui.add_space(10.0);
                                                        ui.horizontal(|ui| {
                                                            if self.is_fetching_autoplay {
                                                                let (sr, _) = ui.allocate_exact_size(
                                                                    Vec2::splat(16.0),
                                                                    Sense::hover(),
                                                                );
                                                                paint_spinner_arc(
                                                                    ui.painter(),
                                                                    sr.center(),
                                                                    6.5,
                                                                    now as f32 * 5.0,
                                                                    pal.primary,
                                                                );
                                                                ui.label(
                                                                    RichText::new("LOADING...")
                                                                        .font(FontId::monospace(10.0))
                                                                        .color(pal.on_surface_variant),
                                                                );
                                                            } else {
                                                                let (br, bresp) = ui
                                                                    .allocate_exact_size(
                                                                        vec2(108.0, 26.0),
                                                                        Sense::click(),
                                                                    );
                                                                let bresp = bresp
                                                                    .on_hover_cursor(
                                                                        CursorIcon::PointingHand,
                                                                    )
                                                                    .on_hover_text(
                                                                        "Fetch more similar tracks into Radio queue",
                                                                    );
                                                                let bp = ui.painter();
                                                                bp.rect_filled(
                                                                    br,
                                                                    CornerRadius::same(2),
                                                                    if bresp.hovered() {
                                                                        pal.surface_highest
                                                                    } else {
                                                                        pal.surface_container
                                                                    },
                                                                );
                                                                bp.rect_stroke(
                                                                    br,
                                                                    CornerRadius::same(2),
                                                                    Stroke::new(
                                                                        1.0_f32,
                                                                        if bresp.hovered() {
                                                                            pal.primary
                                                                        } else {
                                                                            HAIRLINE
                                                                        },
                                                                    ),
                                                                    StrokeKind::Inside,
                                                                );
                                                                bp.text(
                                                                    br.center(),
                                                                    Align2::CENTER_CENTER,
                                                                    "[ LOAD MORE ]",
                                                                    FontId::monospace(9.5),
                                                                    if bresp.hovered() {
                                                                        pal.on_surface
                                                                    } else {
                                                                        pal.on_surface_variant
                                                                    },
                                                                );
                                                                if bresp.clicked() {
                                                                    action_load_more_radio = true;
                                                                }
                                                            }
                                                        });
                                                        ui.add_space(6.0);
                                                    }
                                                });
                                            });
                                    }
                                });
                        },
                    );
                });

                // Divider backgroundless ">" toggle button to open centered full-screen Now Playing
                let collapse_rect = Rect::from_center_size(
                    pos2(full_rect.left() + left_w, full_rect.top() + 46.0 + body_h * 0.74),
                    vec2(26.0, 48.0),
                );
                let collapse_resp = ui
                    .interact(collapse_rect, Id::new("np_queue_collapse"), Sense::click())
                    .on_hover_cursor(CursorIcon::PointingHand)
                    .on_hover_text("Full-screen player (hide queue)");
                let ch = if anim {
                    ui.ctx().animate_bool_with_time(
                        Id::new("np_tog_col_hov"),
                        collapse_resp.hovered(),
                        0.10,
                    )
                } else if collapse_resp.hovered() {
                    1.0
                } else {
                    0.0
                };
                ui.painter().text(
                    pos2(collapse_rect.center().x + ch * 2.0, collapse_rect.center().y),
                    Align2::CENTER_CENTER,
                    ">",
                    FontId::monospace(17.0),
                    lerp_c(pal.text_dim, pal.on_surface, 0.45 + ch * 0.55),
                );
                if collapse_resp.clicked() {
                    self.np_fullscreen_mode = true;
                }
                }

                if toggle_fx_from_np {
                    self.toggle_fx_drawer();
                } else if action_load_more_radio {
                    self.load_more_radio();
                } else if action_like {
                    self.toggle_favorite(track.clone());
                } else if action_dislike {
                    self.dislike_track(track.clone());
                } else if action_radio {
                    if self.library.autoplay {
                        self.toggle_autoplay();
                    } else {
                        self.start_radio_from_track(track.clone());
                    }
                } else if action_download {
                    self.queue_track_download(track.clone());
                } else if action_queue {
                    self.enqueue_track(track.clone());
                } else if action_playlist {
                    self.picker_track = Some(track.clone());
                } else if action_copy_link {
                    if !track.url.trim().is_empty() {
                        ctx.copy_text(track.url.clone());
                        self.status_text = "Link copied".to_string();
                    }
                } else if action_video {
                    if self.video_mode != VideoMode::Off {
                        self.switch_video_mode(VideoMode::Off);
                    } else {
                        self.set_now_playing_open(false, now);
                        self.switch_video_mode(VideoMode::Embedded);
                    }
                } else if let Some(src) = clicked_up_next {
                    match src {
                        UpNextSource::Queue(q) => self.play_queue_index(q),
                        UpNextSource::Context(c) => {
                            if let Some(t) = self.play_context.get(c).cloned() {
                                self.play_context_index = Some(c);
                                self.start_track_checked_ex(t, None, false);
                            }
                        }
                        UpNextSource::Wave(w) => {
                            if let Some(t) = self.autoplay_pool.remove(w) {
                                let refill = self
                                    .autoplay_pool
                                    .back()
                                    .cloned()
                                    .unwrap_or_else(|| t.clone());
                                self.start_track_checked_ex(t, None, true);
                                if self.autoplay_pool.len() < 3 {
                                    self.ensure_autoplay_prefetched(&refill, false);
                                }
                            }
                        }
                    }
                }
            });
    }

    fn draw_settings_view(&mut self, ui: &mut Ui) {
        let pal = self.pal;
        let anim = self.library.animations_enabled;

        ScrollArea::vertical()
            .id_salt("settings_scroll")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 12.0;

                // Header bar: "< Settings" or "< Category"
                glass_card_frame(20, Margin::same(16), &pal).show(ui, |ui| {
                    ui.horizontal(|ui| {
                        if let Some(tab) = self.settings_tab {
                            let (back_rect, back_resp) =
                                ui.allocate_exact_size(Vec2::splat(32.0), Sense::click());
                            let back_resp = back_resp
                                .on_hover_cursor(CursorIcon::PointingHand)
                                .on_hover_text("Back");
                            let hov_t = if anim {
                                ui.ctx().animate_bool_with_time(
                                    back_resp.id.with("hov"),
                                    back_resp.hovered(),
                                    0.10,
                                )
                            } else if back_resp.hovered() {
                                1.0
                            } else {
                                0.0
                            };
                            let press_t = if anim {
                                ui.ctx().animate_bool_with_time(
                                    back_resp.id.with("prs"),
                                    back_resp.is_pointer_button_down_on(),
                                    0.06,
                                )
                            } else {
                                0.0
                            };
                            let draw_rect = back_rect.shrink(press_t * 1.1);
                            let p = ui.painter();
                            p.rect_filled(
                                draw_rect,
                                CornerRadius::same(2),
                                lerp_c(pal.surface_high, pal.surface_highest, hov_t),
                            );
                            p.rect_stroke(
                                draw_rect,
                                CornerRadius::same(2),
                                Stroke::new(
                                    1.0_f32,
                                    lerp_c(pal.outline, pal.primary, hov_t * 0.45),
                                ),
                                StrokeKind::Inside,
                            );
                            paint_carbon(
                                p,
                                CarbonIcon::ArrowLeft,
                                draw_rect.center(),
                                16.0,
                                pal.on_surface,
                            );
                            if back_resp.clicked() {
                                self.settings_tab = None;
                            }
                            ui.add_space(10.0);
                            let title = match tab {
                                SettingsTab::Accounts => "Accounts",
                                SettingsTab::Audio => "Audio",
                                SettingsTab::Appearance => "Appearance",
                                SettingsTab::Sync => "Sync",
                                SettingsTab::Network => "Network",
                                SettingsTab::Other => "Other",
                            };
                            ui.label(
                                RichText::new(title)
                                    .font(FontId::monospace(18.0))
                                    .color(pal.on_surface),
                            );
                        } else {
                            let (box_rect, _) =
                                ui.allocate_exact_size(Vec2::splat(40.0), Sense::hover());
                            let p = ui.painter();
                            p.rect_filled(box_rect, CornerRadius::same(12), pal.secondary_container);
                            paint_gear_icon(
                                p,
                                box_rect.center(),
                                10.5,
                                pal.on_secondary_container,
                            );
                            ui.add_space(10.0);
                            ui.label(
                                RichText::new("Settings")
                                    .font(FontId::monospace(18.0))
                                    .color(pal.on_surface),
                            );
                        }
                    });
                });

                // Category Hub list (matches mobile reference)
                if self.settings_tab.is_none() {
                    let red = Color32::from_rgb(235, 52, 52);
                    let mut picked: Option<SettingsTab> = None;
                    let draw_row = |ui: &mut Ui, label: &str, tab: SettingsTab, badge: bool| -> bool {
                        let width = ui.available_width().max(120.0);
                        let (rect, resp) =
                            ui.allocate_exact_size(vec2(width, 50.0), Sense::click());
                        let resp = resp.on_hover_cursor(CursorIcon::PointingHand);
                        let hov_t = if anim {
                            ui.ctx().animate_bool_with_time(
                                Id::new(("set_cat_hov", label)),
                                resp.hovered(),
                                0.10,
                            )
                        } else if resp.hovered() {
                            1.0
                        } else {
                            0.0
                        };
                        let press_t = if anim {
                            ui.ctx().animate_bool_with_time(
                                Id::new(("set_cat_prs", label)),
                                resp.is_pointer_button_down_on(),
                                0.06,
                            )
                        } else {
                            0.0
                        };
                        let draw_rect = rect.shrink(press_t * 1.1);
                        let p = ui.painter();
                        p.rect_filled(
                            draw_rect,
                            CornerRadius::same(2),
                            lerp_c(pal.surface_container, pal.surface_highest, hov_t),
                        );
                        p.rect_stroke(
                            draw_rect,
                            CornerRadius::same(2),
                            Stroke::new(
                                1.0_f32,
                                lerp_c(pal.outline_variant, pal.outline, hov_t),
                            ),
                            StrokeKind::Inside,
                        );
                        let icon_center = pos2(draw_rect.left() + 26.0, draw_rect.center().y);
                        let icon_col = lerp_c(pal.on_surface_variant, pal.on_surface, 0.72 + hov_t * 0.28);
                        match tab {
                            SettingsTab::Accounts => paint_profile_icon(p, icon_center, 7.2, icon_col),
                            SettingsTab::Audio => paint_carbon(p, CarbonIcon::VolumeUp, icon_center, 18.0, icon_col),
                            SettingsTab::Appearance => paint_carbon(p, CarbonIcon::Star, icon_center, 18.0, icon_col),
                            SettingsTab::Sync => paint_carbon(p, CarbonIcon::Folder, icon_center, 18.0, icon_col),
                            SettingsTab::Network => paint_carbon(p, CarbonIcon::Link, icon_center, 18.0, icon_col),
                            SettingsTab::Other => paint_carbon(p, CarbonIcon::Settings, icon_center, 18.0, icon_col),
                        }
                        p.text(
                            pos2(draw_rect.left() + 50.0, draw_rect.center().y),
                            Align2::LEFT_CENTER,
                            label,
                            FontId::proportional(14.5),
                            pal.on_surface,
                        );
                        if badge {
                            let bc = pos2(draw_rect.right() - 42.0, draw_rect.center().y);
                            p.circle_filled(bc, 8.0, red);
                            p.text(
                                bc,
                                Align2::CENTER_CENTER,
                                "!",
                                FontId::monospace(10.5),
                                Color32::WHITE,
                            );
                        }
                        p.text(
                            pos2(draw_rect.right() - 18.0 + hov_t * 2.5, draw_rect.center().y),
                            Align2::RIGHT_CENTER,
                            ">",
                            FontId::monospace(15.0),
                            lerp_c(pal.text_dim, pal.on_surface_variant, hov_t),
                        );
                        resp.clicked()
                    };

                    ui.add_space(4.0);
                    ui.label(
                        RichText::new("GENERAL")
                            .font(FontId::monospace(10.5))
                            .color(pal.text_dim),
                    );
                    for (tab, label) in [
                        (SettingsTab::Accounts, "Accounts"),
                        (SettingsTab::Audio, "Audio"),
                        (SettingsTab::Appearance, "Appearance"),
                    ] {
                        if draw_row(ui, label, tab, false) {
                            picked = Some(tab);
                        }
                    }

                    ui.add_space(8.0);
                    ui.label(
                        RichText::new("DATA & SYSTEM")
                            .font(FontId::monospace(10.5))
                            .color(pal.text_dim),
                    );
                    for (tab, label) in [
                        (SettingsTab::Sync, "Sync"),
                        (SettingsTab::Network, "Network"),
                        (SettingsTab::Other, "Other"),
                    ] {
                        let show_badge = tab == SettingsTab::Other && self.kuro_update_available;
                        if draw_row(ui, label, tab, show_badge) {
                            picked = Some(tab);
                        }
                    }
                    if let Some(t) = picked {
                        self.settings_tab = Some(t);
                    }

                    ui.add_space(18.0);
                    ui.vertical_centered(|ui| {
                        ui.spacing_mut().item_spacing.y = 3.0;
                        ui.label(
                            RichText::new(format!("Kuro v{}", env!("CARGO_PKG_VERSION")))
                                .font(FontId::monospace(10.5))
                                .color(pal.text_dim),
                        );
                        let link = ui
                            .add(
                                egui::Label::new(
                                    RichText::new("github.com/AtomaSYASYA/Kuro")
                                        .font(FontId::monospace(10.5))
                                        .color(pal.text_dim)
                                        .underline(),
                                )
                                .sense(Sense::click()),
                            )
                            .on_hover_cursor(CursorIcon::PointingHand);
                        if link.clicked() {
                            ui.ctx().open_url(egui::OpenUrl::new_tab(
                                "https://github.com/AtomaSYASYA/Kuro",
                            ));
                        }
                    });
                }

                // Accounts (YouTube & SoundCloud local login + library auto-sync)
                if self.settings_tab == Some(SettingsTab::Accounts) {
                    // YouTube Card
                    glass_card_frame(2, Margin::same(18), &pal).show(ui, |ui| {
                        ui.spacing_mut().item_spacing.y = 10.0;
                        let yt_file_ok = self
                            .account_prefs
                            .cookies_file
                            .as_deref()
                            .is_some_and(|p| std::path::Path::new(p).is_file());
                        let yt_browser = self
                            .library
                            .cookies_browser
                            .clone()
                            .unwrap_or_default();
                        let yt_connected = yt_file_ok || !yt_browser.is_empty();
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new("YOUTUBE ACCOUNT")
                                    .font(FontId::monospace(12.5))
                                    .color(pal.on_surface),
                            );
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                ui.label(
                                    RichText::new(if yt_connected {
                                        "CONNECTED"
                                    } else {
                                        "NOT CONNECTED"
                                    })
                                    .font(FontId::monospace(10.5))
                                    .color(if yt_connected { pal.primary } else { pal.text_dim }),
                                );
                            });
                        });
                        ui.label(
                            RichText::new(
                                "Fixes LOGIN_REQUIRED and syncs your Liked Videos & Playlists. Stored locally only.",
                            )
                            .size(11.5)
                            .color(pal.text_dim),
                        );

                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new("Browser:")
                                    .size(12.0)
                                    .color(pal.on_surface_variant),
                            );
                            let current_label = ytdlp::COOKIE_BROWSERS
                                .iter()
                                .find(|(k, _)| *k == yt_browser.as_str())
                                .map(|(_, l)| *l)
                                .unwrap_or("Off");
                            let mut changed_to: Option<Option<String>> = None;
                            egui::ComboBox::from_id_salt("cookies_browser_accounts")
                                .width(130.0)
                                .selected_text(RichText::new(current_label).size(12.0))
                                .show_ui(ui, |ui| {
                                    for &(key, label) in ytdlp::COOKIE_BROWSERS {
                                        let selected = key == yt_browser.as_str();
                                        if ui
                                            .selectable_label(
                                                selected,
                                                RichText::new(label).size(12.0),
                                            )
                                            .clicked()
                                            && !selected
                                        {
                                            changed_to = Some(if key.is_empty() {
                                                None
                                            } else {
                                                Some(key.to_string())
                                            });
                                        }
                                    }
                                });
                            if let Some(new_val) = changed_to {
                                self.library.cookies_browser = new_val;
                                self.save_lib();
                            }
                        });

                        ui.horizontal(|ui| {
                            if m3_button(ui, "IMPORT COOKIES.TXT", M3BtnStyle::Tonal, 28.0, &pal) {
                                if let Some(path) = storage::pick_cookies_txt_file() {
                                    let pstr = path.to_string_lossy().to_string();
                                    self.account_prefs.cookies_file = Some(pstr.clone());
                                    ytdlp::set_global_cookies_file(Some(pstr));
                                    let _ = storage::save_account_prefs(&self.account_prefs);
                                    self.status_text = "YouTube cookies.txt loaded".to_string();
                                }
                            }
                            if self.account_prefs.cookies_file.is_some()
                                && m3_button(ui, "CLEAR FILE", M3BtnStyle::Text, 28.0, &pal)
                            {
                                self.account_prefs.cookies_file = None;
                                ytdlp::set_global_cookies_file(None);
                                let _ = storage::save_account_prefs(&self.account_prefs);
                            }
                        });
                        if let Some(ref p) = self.account_prefs.cookies_file {
                            ui.label(
                                RichText::new(format!("File: {p}"))
                                    .font(FontId::monospace(10.0))
                                    .color(pal.text_dim),
                            );
                        }
                    });

                    // SoundCloud Card
                    glass_card_frame(2, Margin::same(18), &pal).show(ui, |ui| {
                        ui.spacing_mut().item_spacing.y = 10.0;
                        let sc_connected = self
                            .account_prefs
                            .soundcloud_token
                            .as_deref()
                            .is_some_and(|t| !t.trim().is_empty());
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new("SOUNDCLOUD ACCOUNT")
                                    .font(FontId::monospace(12.5))
                                    .color(pal.on_surface),
                            );
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                ui.label(
                                    RichText::new(if sc_connected {
                                        "CONNECTED"
                                    } else {
                                        "NOT CONNECTED"
                                    })
                                    .font(FontId::monospace(10.5))
                                    .color(if sc_connected { pal.primary } else { pal.text_dim }),
                                );
                            });
                        });
                        ui.label(
                            RichText::new(
                                "Paste oauth_token cookie from soundcloud.com (DevTools -> Application -> Cookies).",
                            )
                            .size(11.5)
                            .color(pal.text_dim),
                        );
                        ui.horizontal(|ui| {
                            ui.add(
                                egui::TextEdit::singleline(&mut self.sc_token_draft)
                                    .password(true)
                                    .desired_width((ui.available_width() - 150.0).max(160.0))
                                    .hint_text("oauth_token..."),
                            );
                            if m3_button(ui, "SAVE", M3BtnStyle::Filled, 28.0, &pal) {
                                let clean = self
                                    .sc_token_draft
                                    .trim()
                                    .trim_start_matches("OAuth ")
                                    .trim()
                                    .to_string();
                                self.account_prefs.soundcloud_token = if clean.is_empty() {
                                    None
                                } else {
                                    Some(clean.clone())
                                };
                                ytdlp::set_global_sc_token(
                                    self.account_prefs.soundcloud_token.clone(),
                                );
                                let _ = storage::save_account_prefs(&self.account_prefs);
                                self.status_text = if clean.is_empty() {
                                    "SoundCloud token cleared".to_string()
                                } else {
                                    "SoundCloud connected".to_string()
                                };
                            }
                            if sc_connected
                                && m3_button(ui, "CLEAR", M3BtnStyle::Text, 28.0, &pal)
                            {
                                self.sc_token_draft.clear();
                                self.account_prefs.soundcloud_token = None;
                                ytdlp::set_global_sc_token(None);
                                let _ = storage::save_account_prefs(&self.account_prefs);
                            }
                        });
                    });

                    // Sync Card
                    glass_card_frame(2, Margin::same(18), &pal).show(ui, |ui| {
                        ui.spacing_mut().item_spacing.y = 10.0;
                        ui.label(
                            RichText::new("ACCOUNT LIBRARY SYNC")
                                .font(FontId::monospace(12.5))
                                .color(pal.on_surface),
                        );
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new("Auto-sync likes & playlists on startup")
                                    .size(12.0)
                                    .color(pal.on_surface),
                            );
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if m3_switch(
                                    ui,
                                    "auto_sync_accounts_sw",
                                    self.account_prefs.auto_sync_accounts,
                                    &pal,
                                ) {
                                    self.account_prefs.auto_sync_accounts =
                                        !self.account_prefs.auto_sync_accounts;
                                    let _ = storage::save_account_prefs(&self.account_prefs);
                                }
                            });
                        });
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new("Import playlists (prefixed [YT] / [SC])")
                                    .size(12.0)
                                    .color(pal.on_surface),
                            );
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if m3_switch(
                                    ui,
                                    "sync_playlists_sw",
                                    self.account_prefs.sync_playlists,
                                    &pal,
                                ) {
                                    self.account_prefs.sync_playlists =
                                        !self.account_prefs.sync_playlists;
                                    let _ = storage::save_account_prefs(&self.account_prefs);
                                }
                            });
                        });
                        ui.horizontal(|ui| {
                            let label = if self.accounts_syncing {
                                "SYNCING..."
                            } else {
                                "SYNC NOW"
                            };
                            if !self.accounts_syncing
                                && m3_button(ui, label, M3BtnStyle::Filled, 30.0, &pal)
                            {
                                self.start_accounts_sync(false);
                            } else if self.accounts_syncing {
                                let _ = m3_button(ui, label, M3BtnStyle::Tonal, 30.0, &pal);
                            }
                        });
                        if let Some(ref st) = self.accounts_sync_status {
                            ui.label(
                                RichText::new(st)
                                    .font(FontId::monospace(11.0))
                                    .color(pal.text_dim),
                            );
                        }
                    });
                }

                // Appearance (Nothing / Brutalist OLED)
                if self.settings_tab == Some(SettingsTab::Appearance) {
                glass_card_frame(2, Margin::same(18), &pal).show(ui, |ui| {
                        ui.spacing_mut().item_spacing.y = 12.0;
                        ui.label(
                            RichText::new("APPEARANCE")
                                .font(FontId::monospace(12.5))
                                .color(pal.on_surface),
                        );

                        let mut picked_preset: Option<String> = None;
                        let norm_key = normalize_preset(&self.library.theme_preset);
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing = vec2(12.0, 8.0);
                            for &(key, label, seed, mono) in THEME_PRESETS {
                                let selected = norm_key == key;
                                let preview_col = M3Palette::from_seed(seed, mono).primary;
                                if swatch_chip(ui, label, preview_col, selected, &pal) {
                                    picked_preset = Some(key.to_string());
                                }
                            }
                            let custom_selected = norm_key == "custom";
                            let custom_preview =
                                M3Palette::from_seed(self.library.custom_accent, false);
                            if swatch_chip(ui, "Custom", custom_preview.primary, custom_selected, &pal)
                            {
                                picked_preset = Some("custom".to_string());
                            }
                        });
                        if let Some(p_key) = picked_preset {
                            self.library.theme_preset = p_key;
                            let ctx = ui.ctx().clone();
                            self.apply_theme_target(&ctx, true);
                        }

                        // Standalone Adaptive Accent Mode card (MONO base + subtle cover accent shift)
                        let adaptive_on = normalize_preset(&self.library.theme_preset) == "adaptive";
                        let adaptive_preview = M3Palette::for_adaptive(
                            self.adaptive_seed
                                .unwrap_or(Color32::from_rgb(195, 200, 212)),
                        )
                        .primary;
                        Frame::NONE
                            .fill(if adaptive_on {
                                pal.surface_high
                            } else {
                                pal.surface_low
                            })
                            .stroke(Stroke::new(
                                1.0_f32,
                                if adaptive_on {
                                    pal.primary
                                } else {
                                    pal.outline_variant
                                },
                            ))
                            .corner_radius(CornerRadius::same(2))
                            .inner_margin(Margin::symmetric(12, 10))
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    let (dot_rect, _) =
                                        ui.allocate_exact_size(Vec2::splat(16.0), Sense::hover());
                                    ui.painter().rect_filled(
                                        dot_rect,
                                        CornerRadius::same(2),
                                        adaptive_preview,
                                    );
                                    ui.add_space(6.0);
                                    ui.vertical(|ui| {
                                        ui.spacing_mut().item_spacing.y = 1.0;
                                        ui.label(
                                            RichText::new("Adaptive Theme")
                                                .size(13.0)
                                                .color(pal.on_surface),
                                        );
                                        ui.label(
                                            RichText::new("MONO base with subtle cover accent shift")
                                                .size(11.0)
                                                .color(pal.text_dim),
                                        );
                                    });
                                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                        if m3_switch(ui, "adaptive_theme_switch", adaptive_on, &pal)
                                        {
                                            self.library.theme_preset = if adaptive_on {
                                                "mono".to_string()
                                            } else {
                                                "adaptive".to_string()
                                            };
                                            let ctx = ui.ctx().clone();
                                            self.apply_theme_target(&ctx, true);
                                        }
                                    });
                                });
                            });

                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new("Custom accent color")
                                    .size(12.5)
                                    .color(pal.on_surface_variant),
                            );
                            let mut rgb = self.library.custom_accent;
                            if ui.color_edit_button_srgb(&mut rgb).changed() {
                                self.library.custom_accent = rgb;
                                self.library.theme_preset = "custom".to_string();
                                let ctx = ui.ctx().clone();
                                self.apply_theme_target(&ctx, true);
                            }
                            ui.label(
                                RichText::new(format!(
                                    "#{:02X}{:02X}{:02X}",
                                    self.library.custom_accent[0],
                                    self.library.custom_accent[1],
                                    self.library.custom_accent[2]
                                ))
                                .size(11.5)
                                .monospace()
                                .color(pal.text_dim),
                            );
                        });

                        ui.horizontal(|ui| {
                            ui.vertical(|ui| {
                                ui.spacing_mut().item_spacing.y = 1.0;
                                ui.label(
                                    RichText::new("Smooth M3 Animations")
                                        .size(13.0)
                                        .color(pal.on_surface),
                                );
                                ui.label(
                                    RichText::new("Theme morph, view transitions, hover & glow")
                                        .size(11.0)
                                        .color(pal.text_dim),
                                );
                            });
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if m3_switch(ui, "anim_switch", anim, &pal) {
                                    self.library.animations_enabled = !anim;
                                    let ctx = ui.ctx().clone();
                                    self.apply_theme_target(&ctx, true);
                                }
                            });
                        });
                    });

                // Performance & Runtime (Eco Mode, Visualizer)
                glass_card_frame(2, Margin::same(18), &pal).show(ui, |ui| {
                    ui.spacing_mut().item_spacing.y = 12.0;
                    ui.label(
                        RichText::new("DISPLAY & VISUALIZER")
                            .font(FontId::monospace(12.5))
                            .color(pal.on_surface),
                    );

                    // Eco Mode toggle
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new("Eco Mode")
                                .size(13.0)
                                .color(pal.on_surface),
                        );
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if m3_switch(ui, "eco_mode_switch", self.library.eco_mode, &pal) {
                                self.library.eco_mode = !self.library.eco_mode;
                                self.save_lib();
                                self.status_text = if self.library.eco_mode {
                                    "Eco Mode: On".to_string()
                                } else {
                                    "Eco Mode: Off".to_string()
                                };
                            }
                        });
                    });

                    // Visualizer toggle (controls both LED spectrum & background wave)
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new("Visualizer")
                                .size(13.0)
                                .color(pal.on_surface),
                        );
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if m3_switch(
                                ui,
                                "vis_enabled_switch",
                                self.library.visualizer_enabled,
                                &pal,
                            ) {
                                self.library.visualizer_enabled = !self.library.visualizer_enabled;
                                if !self.library.visualizer_enabled {
                                    self.visualizer.set_active(false);
                                    self.vis_bars = [0.0; 28];
                                    self.vis_peaks = [0.0; 28];
                                    self.bg_bass = 0.0;
                                }
                                self.save_lib();
                                self.status_text = if self.library.visualizer_enabled {
                                    "Visualizer: On".to_string()
                                } else {
                                    "Visualizer: Off".to_string()
                                };
                            }
                        });
                    });
                });
                }

                // Runtime (Portable Deno JS Runtime) — under OTHER
                if self.settings_tab == Some(SettingsTab::Other) {
                glass_card_frame(2, Margin::same(18), &pal).show(ui, |ui| {
                    ui.spacing_mut().item_spacing.y = 10.0;
                    ui.label(
                        RichText::new("YOUTUBE JS RUNTIME")
                            .font(FontId::monospace(12.5))
                            .color(pal.on_surface),
                    );

                    // YouTube JS Runtime status + [ INSTALL PORTABLE DENO ] button
                    let rt_status = self.js_runtime_label.clone();
                    let rt_ok = rt_status != "missing";
                    let is_portable_deno = rt_status == "deno (portable)";
                    let mut click_install_deno = false;

                    ui.horizontal(|ui| {
                        ui.vertical(|ui| {
                            ui.spacing_mut().item_spacing.y = 2.0;
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 6.0;
                                ui.label(
                                    RichText::new("●")
                                        .font(FontId::monospace(10.0))
                                        .color(if rt_ok { pal.success } else { pal.primary }),
                                );
                                ui.label(
                                    RichText::new(format!("JS Runtime: {rt_status}"))
                                        .font(FontId::monospace(11.5))
                                        .color(pal.on_surface),
                                );
                            });
                            ui.label(
                                RichText::new(
                                    "Required by yt-dlp for YouTube signatures · auto-downloads bin/deno.exe on clean Windows",
                                )
                                .size(11.0)
                                .color(pal.text_dim),
                            );
                        });
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if self.deno_installing {
                                ui.label(
                                    RichText::new("INSTALLING DENO...")
                                        .font(FontId::monospace(10.0))
                                        .color(pal.primary),
                                );
                            } else if is_portable_deno {
                                let (badge_r, _) =
                                    ui.allocate_exact_size(vec2(142.0, 26.0), Sense::hover());
                                let bp = ui.painter();
                                bp.rect_filled(badge_r, CornerRadius::same(2), OLED_BLACK);
                                bp.rect_stroke(
                                    badge_r,
                                    CornerRadius::same(2),
                                    Stroke::new(1.0_f32, HAIRLINE),
                                    StrokeKind::Inside,
                                );
                                bp.text(
                                    badge_r.center(),
                                    Align2::CENTER_CENTER,
                                    "✓ PORTABLE DENO",
                                    FontId::monospace(9.5),
                                    pal.success,
                                );
                            } else {
                                let (btn_r, btn_resp) =
                                    ui.allocate_exact_size(vec2(174.0, 28.0), Sense::click());
                                let btn_resp = btn_resp
                                    .on_hover_cursor(CursorIcon::PointingHand)
                                    .on_hover_text(
                                        "Download portable bin/deno.exe next to kuro.exe so Kuro works out-of-the-box on any Windows PC",
                                    );
                                let bp = ui.painter();
                                bp.rect_filled(
                                    btn_r,
                                    CornerRadius::same(2),
                                    if btn_resp.hovered() {
                                        pal.surface_highest
                                    } else {
                                        OLED_BLACK
                                    },
                                );
                                bp.rect_stroke(
                                    btn_r,
                                    CornerRadius::same(2),
                                    Stroke::new(
                                        1.0_f32,
                                        if btn_resp.hovered() {
                                            pal.primary
                                        } else {
                                            HAIRLINE_ACTIVE
                                        },
                                    ),
                                    StrokeKind::Inside,
                                );
                                bp.text(
                                    btn_r.center(),
                                    Align2::CENTER_CENTER,
                                    "[ INSTALL PORTABLE DENO ]",
                                    FontId::monospace(9.5),
                                    if btn_resp.hovered() {
                                        pal.on_surface
                                    } else {
                                        pal.on_surface_variant
                                    },
                                );
                                if btn_resp.clicked() {
                                    click_install_deno = true;
                                }
                            }
                        });
                    });

                    if let Some(dp) = &self.deno_progress {
                        ui.add_space(4.0);
                        ui.label(
                            RichText::new(&dp.message)
                                .font(FontId::monospace(10.0))
                                .color(pal.on_surface_variant),
                        );
                        let bar_w = ui.available_width().max(100.0);
                        let (bar_r, _) =
                            ui.allocate_exact_size(vec2(bar_w, 3.0), Sense::hover());
                        let p = ui.painter();
                        p.rect_filled(bar_r, CornerRadius::ZERO, HAIRLINE);
                        let frac = dp.fraction.unwrap_or(0.0).clamp(0.0, 1.0);
                        let fw = (bar_w * frac).max(if frac > 0.0 { 2.0 } else { 0.0 });
                        if fw > 0.0 {
                            p.rect_filled(
                                Rect::from_min_size(bar_r.min, vec2(fw, bar_r.height())),
                                CornerRadius::ZERO,
                                pal.primary,
                            );
                        }
                    }

                    if click_install_deno {
                        self.start_install_portable_deno();
                    }
                });

                // Kuro GitHub Self-Updater — under OTHER
                glass_card_frame(2, Margin::same(18), &pal).show(ui, |ui| {
                    ui.spacing_mut().item_spacing.y = 8.0;
                    let mut do_kuro_check = false;
                    let mut do_kuro_update = false;
                    let upd_avail = self.kuro_update_available;
                    ui.horizontal(|ui| {
                        ui.vertical(|ui| {
                            ui.spacing_mut().item_spacing.y = 2.0;
                            ui.horizontal(|ui| {
                                ui.label(
                                    RichText::new("KURO UPDATER")
                                        .font(FontId::monospace(12.5))
                                        .color(pal.on_surface),
                                );
                                if upd_avail {
                                    ui.label(
                                        RichText::new("!")
                                            .font(FontId::monospace(12.5))
                                            .color(Color32::from_rgb(235, 52, 52)),
                                    );
                                }
                            });
                            let ver_line = match &self.kuro_latest_version {
                                Some(lat) if upd_avail => {
                                    format!("Installed: v{} · Latest: {lat}", downloader::KURO_VERSION)
                                }
                                Some(lat) => {
                                    format!("Installed: v{} (latest: {lat})", downloader::KURO_VERSION)
                                }
                                None => format!("Installed: v{}", downloader::KURO_VERSION),
                            };
                            ui.label(
                                RichText::new(ver_line)
                                    .font(FontId::monospace(10.5))
                                    .color(if upd_avail {
                                        Color32::from_rgb(235, 52, 52)
                                    } else {
                                        pal.on_surface_variant
                                    }),
                            );
                            if let Some(st) = &self.kuro_update_status {
                                ui.label(
                                    RichText::new(st)
                                        .font(FontId::monospace(10.0))
                                        .color(pal.text_dim),
                                );
                            }
                        });
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.spacing_mut().item_spacing.x = 6.0;
                            if self.kuro_updating {
                                ui.label(
                                    RichText::new("UPDATING...")
                                        .font(FontId::monospace(10.0))
                                        .color(pal.primary),
                                );
                            } else if self.kuro_checking_update {
                                ui.label(
                                    RichText::new("CHECKING...")
                                        .font(FontId::monospace(10.0))
                                        .color(pal.on_surface_variant),
                                );
                            } else {
                                if upd_avail
                                    && m3_button(ui, "UPDATE NOW", M3BtnStyle::Filled, 28.0, &pal)
                                {
                                    do_kuro_update = true;
                                }
                                if m3_button(ui, "CHECK", M3BtnStyle::Tonal, 28.0, &pal) {
                                    do_kuro_check = true;
                                }
                            }
                        });
                    });
                    if do_kuro_check {
                        self.start_kuro_update_check(false);
                    }
                    if do_kuro_update {
                        self.start_kuro_self_update();
                    }
                });

                // yt-dlp Auto-Update & Version Check — under OTHER
                glass_card_frame(2, Margin::same(18), &pal).show(ui, |ui| {
                    ui.spacing_mut().item_spacing.y = 8.0;
                    let mut do_check = false;
                    let mut do_update = false;
                    let has_newer = self
                        .ytdlp_latest_version
                        .as_deref()
                        .is_some_and(|lat| lat != self.ytdlp_version && self.ytdlp_version != "checking...");
                    ui.horizontal(|ui| {
                        ui.vertical(|ui| {
                            ui.spacing_mut().item_spacing.y = 2.0;
                            ui.label(
                                RichText::new("YT-DLP UPDATER")
                                    .font(FontId::monospace(12.5))
                                    .color(pal.on_surface),
                            );
                            let ver_line = match &self.ytdlp_latest_version {
                                Some(lat) if has_newer => {
                                    format!("Installed: {} · Latest: {}", self.ytdlp_version, lat)
                                }
                                Some(lat) => {
                                    format!("Installed: {} (latest: {})", self.ytdlp_version, lat)
                                }
                                None => format!("Installed: {}", self.ytdlp_version),
                            };
                            ui.label(
                                RichText::new(ver_line)
                                    .font(FontId::monospace(10.5))
                                    .color(if has_newer {
                                        pal.primary
                                    } else {
                                        pal.on_surface_variant
                                    }),
                            );
                            if let Some(st) = &self.ytdlp_update_status {
                                ui.label(
                                    RichText::new(st)
                                        .font(FontId::monospace(10.0))
                                        .color(pal.text_dim),
                                );
                            }
                        });
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.spacing_mut().item_spacing.x = 6.0;
                            if self.ytdlp_updating {
                                ui.label(
                                    RichText::new("UPDATING...")
                                        .font(FontId::monospace(10.0))
                                        .color(pal.primary),
                                );
                            } else if self.ytdlp_checking_update {
                                ui.label(
                                    RichText::new("CHECKING...")
                                        .font(FontId::monospace(10.0))
                                        .color(pal.on_surface_variant),
                                );
                            } else {
                                if m3_button(ui, "UPDATE NOW", M3BtnStyle::Filled, 28.0, &pal) {
                                    do_update = true;
                                }
                                if m3_button(ui, "CHECK", M3BtnStyle::Tonal, 28.0, &pal) {
                                    do_check = true;
                                }
                            }
                        });
                    });
                    if do_check {
                        self.start_ytdlp_check(false);
                    }
                    if do_update {
                        self.start_ytdlp_update();
                    }
                });
                }

                // Audio & Recommendations (Loudness Normalize, Transitions, Discovery Balance)
                if self.settings_tab == Some(SettingsTab::Audio) {
                glass_card_frame(20, Margin::same(18), &pal).show(ui, |ui| {
                        ui.spacing_mut().item_spacing.y = 12.0;
                        ui.label(
                            RichText::new("AUDIO & PLAYBACK")
                                .font(FontId::monospace(12.5))
                                .color(pal.on_surface),
                        );

                        ui.horizontal(|ui| {
                            ui.vertical(|ui| {
                                ui.spacing_mut().item_spacing.y = 1.0;
                                ui.label(
                                    RichText::new("Loudness Normalize")
                                        .size(13.0)
                                        .color(pal.on_surface),
                                );
                                ui.label(
                                    RichText::new("Gently balances quiet & loud tracks")
                                        .size(11.0)
                                        .color(pal.text_dim),
                                );
                            });
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if m3_switch(
                                    ui,
                                    "loudness_norm_switch",
                                    self.library.loudness_normalize,
                                    &pal,
                                ) {
                                    self.library.loudness_normalize =
                                        !self.library.loudness_normalize;
                                    self.mpv
                                        .set_loudness_normalize(self.library.loudness_normalize);
                                    self.save_lib();
                                    self.status_text = if self.library.loudness_normalize {
                                        "Loudness Normalize: On".to_string()
                                    } else {
                                        "Loudness Normalize: Off".to_string()
                                    };
                                }
                            });
                        });

                        ui.horizontal(|ui| {
                            ui.vertical(|ui| {
                                ui.spacing_mut().item_spacing.y = 1.0;
                                ui.label(
                                    RichText::new("Smooth track transitions")
                                        .size(13.0)
                                        .color(pal.on_surface),
                                );
                                ui.label(
                                    RichText::new(
                                        "Gentle fade-out & fade-in with next-track prefetch",
                                    )
                                    .size(11.0)
                                    .color(pal.text_dim),
                                );
                            });
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if m3_switch(
                                    ui,
                                    "smooth_trans_switch",
                                    self.library.smooth_transitions,
                                    &pal,
                                ) {
                                    self.library.smooth_transitions =
                                        !self.library.smooth_transitions;
                                    self.save_lib();
                                }
                            });
                        });

                        // Discovery Balance M3 Slider (Familiar <-> New Finds)
                        let disc = self.library.discovery_level.clamp(0.0, 1.0);
                        let disc_pct = (disc * 100.0).round() as u8;
                        let (disc_mode, disc_bg, disc_fg) = if disc < 0.30 {
                            (
                                "Familiar",
                                pal.secondary_container,
                                pal.on_secondary_container,
                            )
                        } else if disc <= 0.70 {
                            ("Balanced", pal.primary_container, pal.on_primary_container)
                        } else {
                            ("New Finds", pal.primary_container, pal.on_primary_container)
                        };

                        ui.vertical(|ui| {
                            ui.spacing_mut().item_spacing.y = 4.0;
                            ui.horizontal(|ui| {
                                ui.vertical(|ui| {
                                    ui.spacing_mut().item_spacing.y = 1.0;
                                    ui.label(
                                        RichText::new("Discovery Balance")
                                            .size(13.0)
                                            .color(pal.on_surface),
                                    );
                                    ui.label(
                                        RichText::new(
                                            "Familiar favorites vs. fresh artists & cross-platform picks in Radio & For You",
                                        )
                                        .size(11.0)
                                        .color(pal.text_dim),
                                    );
                                });
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    Frame::NONE
                                        .fill(disc_bg)
                                        .corner_radius(CornerRadius::same(10))
                                        .inner_margin(Margin::symmetric(9, 3))
                                        .show(ui, |ui| {
                                            ui.label(
                                                RichText::new(format!("{disc_mode} · {disc_pct}%"))
                                                    .size(11.0)
                                                    .color(disc_fg),
                                            );
                                        });
                                });
                            });

                            ui.add_space(4.0);
                            let slider_w = ui.available_width().clamp(180.0, 460.0);
                            if let Some((new_frac, dragging, committed)) = m3_slider(
                                ui,
                                "settings_discovery_slider",
                                slider_w,
                                22.0,
                                disc,
                                true,
                                None,
                                false,
                                true,
                                &pal,
                                anim,
                            ) {
                                let clamped = new_frac.clamp(0.0, 1.0);
                                self.library.discovery_level = clamped;
                                if committed && !dragging {
                                    self.save_lib();
                                    let p = (clamped * 100.0).round() as u8;
                                    self.status_text = format!("Discovery Balance: {p}%");
                                }
                            }
                            ui.allocate_ui_with_layout(
                                vec2(slider_w, 16.0),
                                Layout::left_to_right(Align::Center),
                                |ui| {
                                    ui.label(
                                        RichText::new("Familiar")
                                            .size(10.5)
                                            .color(pal.text_dim),
                                    );
                                    ui.with_layout(
                                        Layout::right_to_left(Align::Center),
                                        |ui| {
                                            ui.label(
                                                RichText::new("New Finds")
                                                    .size(10.5)
                                                    .color(pal.text_dim),
                                            );
                                        },
                                    );
                                },
                            );
                        });
                    });
                }

                // Network (Proxy & Browser Cookies)
                if self.settings_tab == Some(SettingsTab::Network) {
                glass_card_frame(20, Margin::same(18), &pal).show(ui, |ui| {
                        ui.spacing_mut().item_spacing.y = 10.0;
                        ui.horizontal(|ui| {
                            ui.vertical(|ui| {
                                ui.spacing_mut().item_spacing.y = 1.0;
                                ui.label(
                                    RichText::new("Network · Proxy")
                                        .font(self.bold_font(15.0))
                                        .color(pal.on_surface),
                                );
                                ui.label(
                                    RichText::new(
                                        "Auto-detects Windows / Happ / Clash / v2rayN proxy.",
                                    )
                                    .size(11.5)
                                    .color(pal.text_dim),
                                );
                            });
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if m3_button(ui, "Re-detect", M3BtnStyle::Tonal, 26.0, &pal) {
                                    self.apply_proxy_settings(true);
                                    self.status_text = match &self.detected_proxy {
                                        Some(p) => {
                                            format!(
                                                "Proxy ({}): {}",
                                                self.proxy_source,
                                                truncate_text(p, 22)
                                            )
                                        }
                                        None => "No proxy detected (Direct)".to_string(),
                                    };
                                }
                            });
                        });

                        // Auto-detect toggle
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new("Auto-detect system / Happ proxy")
                                    .size(12.5)
                                    .color(pal.on_surface),
                            );
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if m3_switch(ui, "auto_proxy_switch", self.library.auto_proxy, &pal)
                                {
                                    self.library.auto_proxy = !self.library.auto_proxy;
                                    self.apply_proxy_settings(true);
                                }
                            });
                        });

                        // Live active proxy indicator
                        let (status_line, status_col) = match &self.detected_proxy {
                            Some(p) => (
                                format!("Active: {p} ({})", self.proxy_source),
                                pal.success,
                            ),
                            None => (
                                "Active: Direct (no proxy detected)".to_string(),
                                pal.text_dim,
                            ),
                        };
                        ui.label(RichText::new(status_line).size(11.5).color(status_col));

                        // Manual override
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new("Manual proxy override")
                                    .size(12.0)
                                    .color(pal.on_surface_variant),
                            );
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if m3_switch(ui, "proxy_switch", self.library.proxy_enabled, &pal) {
                                    self.library.proxy_enabled = !self.library.proxy_enabled;
                                    if self.library.proxy_enabled
                                        && self.library.proxy_url.trim().is_empty()
                                    {
                                        self.focus_proxy_next = true;
                                    }
                                    self.apply_proxy_settings(true);
                                }
                            });
                        });

                        let resp = ui.add_sized(
                            [(ui.available_width()).min(420.0), 34.0],
                            TextEdit::singleline(&mut self.library.proxy_url)
                                .font(FontId::proportional(12.5))
                                .hint_text("127.0.0.1:10809 or socks5://127.0.0.1:10808")
                                .margin(Margin::symmetric(12, 8)),
                        );
                        if self.focus_proxy_next {
                            resp.request_focus();
                            self.focus_proxy_next = false;
                        }
                        let enter = resp.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
                        if enter {
                            if !self.library.proxy_url.trim().is_empty()
                                && !self.library.proxy_enabled
                            {
                                self.library.proxy_enabled = true;
                            }
                            self.apply_proxy_settings(true);
                        } else if resp.lost_focus() {
                            self.apply_proxy_settings(true);
                        }

                        // Browser Cookies selector (moved here from left rail)
                        ui.add_space(6.0);
                        ui.horizontal(|ui| {
                            ui.vertical(|ui| {
                                ui.spacing_mut().item_spacing.y = 1.0;
                                ui.label(
                                    RichText::new("Browser Cookies")
                                        .size(12.5)
                                        .color(pal.on_surface),
                                );
                                ui.label(
                                    RichText::new(
                                        "Use browser cookies with yt-dlp if YouTube asks to sign in",
                                    )
                                    .size(11.0)
                                    .color(pal.text_dim),
                                );
                            });
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                let current_key =
                                    self.library.cookies_browser.as_deref().unwrap_or("");
                                let current_label = ytdlp::COOKIE_BROWSERS
                                    .iter()
                                    .find(|(k, _)| *k == current_key)
                                    .map(|(_, l)| *l)
                                    .unwrap_or("Off");

                                let mut changed_to: Option<Option<String>> = None;
                                egui::ComboBox::from_id_salt("cookies_browser_settings")
                                    .width(120.0)
                                    .selected_text(RichText::new(current_label).size(12.0))
                                    .show_ui(ui, |ui| {
                                        for &(key, label) in ytdlp::COOKIE_BROWSERS {
                                            let selected = key == current_key;
                                            if ui
                                                .selectable_label(
                                                    selected,
                                                    RichText::new(label).size(12.0),
                                                )
                                                .clicked()
                                                && !selected
                                            {
                                                changed_to = Some(if key.is_empty() {
                                                    None
                                                } else {
                                                    Some(key.to_string())
                                                });
                                            }
                                        }
                                    });

                                if let Some(new_val) = changed_to {
                                    self.library.cookies_browser = new_val.clone();
                                    self.save_lib();
                                    self.status_text = match new_val {
                                        Some(b) => format!("Cookies: {b}"),
                                        None => "Cookies: Off".to_string(),
                                    };
                                }
                            });
                        });
                    });
                }

                // Library & Android Sync
                if self.settings_tab == Some(SettingsTab::Sync) {
                glass_card_frame(2, Margin::same(18), &pal).show(ui, |ui| {
                    ui.spacing_mut().item_spacing.y = 10.0;
                    ui.label(
                        RichText::new("LIBRARY & SYNC")
                            .font(FontId::monospace(12.5))
                            .color(pal.on_surface),
                    );

                    // Sync & Import Mode selector: MERGE (Recommended) vs REPLACE
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        ui.label(
                            RichText::new("SYNC MODE:")
                                .font(FontId::monospace(10.5))
                                .color(pal.text_dim),
                        );
                        let merge_style = if !self.sync_replace_mode {
                            M3BtnStyle::Filled
                        } else {
                            M3BtnStyle::Tonal
                        };
                        let replace_style = if self.sync_replace_mode {
                            M3BtnStyle::ErrorTonal
                        } else {
                            M3BtnStyle::Tonal
                        };
                        if m3_button(ui, "MERGE (RECOMMENDED)", merge_style, 26.0, &pal) {
                            self.sync_replace_mode = false;
                            if let Some(srv) = &self.wifi_sync_server {
                                srv.set_replace_mode(false);
                            }
                            self.status_text = "Sync mode: MERGE".to_string();
                        }
                        if m3_button(ui, "REPLACE", replace_style, 26.0, &pal) {
                            self.sync_replace_mode = true;
                            if let Some(srv) = &self.wifi_sync_server {
                                srv.set_replace_mode(true);
                            }
                            self.status_text = "Sync mode: REPLACE".to_string();
                        }
                    });

                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = vec2(8.0, 6.0);
                        if m3_button(ui, "IMPORT LIBRARY.JSON", M3BtnStyle::Filled, 30.0, &pal) {
                            if let Some(path) = storage::pick_library_json_file() {
                                match storage::import_library_file(
                                    &path,
                                    &mut self.library,
                                    self.sync_replace_mode,
                                ) {
                                    Ok(msg) => {
                                        self.save_lib();
                                        self.refresh_local_downloads();
                                        self.sync_notice = Some(msg.clone());
                                        self.status_text = msg;
                                        self.error_text = None;
                                    }
                                    Err(err) => {
                                        self.error_text = Some(format!("Import failed: {err}"));
                                    }
                                }
                            }
                        }
                        if m3_button(ui, "BACKUP LIBRARY.JSON", M3BtnStyle::Tonal, 30.0, &pal) {
                            self.save_lib();
                            let dest = storage::default_backup_path();
                            match storage::export_library_copy(&dest) {
                                Ok(()) => {
                                    let msg = format!("Backup saved: {}", dest.display());
                                    self.sync_notice = Some(msg.clone());
                                    self.status_text = "Backup saved to Downloads".to_string();
                                    self.error_text = None;
                                }
                                Err(err) => {
                                    self.error_text = Some(format!("Backup failed: {err}"));
                                }
                            }
                        }
                        if m3_button(ui, "OPEN DATA FOLDER", M3BtnStyle::Tonal, 30.0, &pal) {
                            let _ = std::process::Command::new("explorer.exe")
                                .arg(storage::data_dir())
                                .spawn();
                        }
                        if m3_button(ui, "RETRY FAILED COVERS", M3BtnStyle::Tonal, 30.0, &pal) {
                            self.thumbnails.retry_failed();
                            self.status_text = "Retrying album covers...".to_string();
                        }
                    });

                    // Hairline divider
                    let (div_r, _) =
                        ui.allocate_exact_size(vec2(ui.available_width(), 1.0), Sense::hover());
                    ui.painter().line_segment(
                        [div_r.left_center(), div_r.right_center()],
                        Stroke::new(1.0_f32, HAIRLINE),
                    );

                    // Wi-Fi Android Sync toggle
                    let sync_on = self.wifi_sync_server.is_some();
                    let mut toggle_wifi_sync = false;
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new("WI-FI ANDROID SYNC (PORT 17985)")
                                .font(FontId::monospace(12.0))
                                .color(pal.on_surface),
                        );
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if m3_switch(ui, "wifi_sync_switch", sync_on, &pal) {
                                toggle_wifi_sync = true;
                            }
                        });
                    });

                    if toggle_wifi_sync {
                        if sync_on {
                            self.wifi_sync_server = None;
                            self.wifi_sync_rx = None;
                            self.sync_notice = None;
                            self.status_text = "Wi-Fi Sync stopped".to_string();
                        } else {
                            self.save_lib();
                            let (tx, rx) = mpsc::channel();
                            match storage::WifiSyncServer::start(
                                storage::WIFI_SYNC_PORT,
                                self.sync_replace_mode,
                                tx,
                            ) {
                                Ok(srv) => {
                                    let url = srv.url.clone();
                                    self.wifi_sync_server = Some(srv);
                                    self.wifi_sync_rx = Some(rx);
                                    self.sync_notice = Some(format!(
                                        "Ready — enter this URL in Kuro Android (Settings -> Library & Sync)"
                                    ));
                                    self.status_text = format!("Wi-Fi Sync: {url}");
                                    self.error_text = None;
                                }
                                Err(err) => {
                                    self.error_text = Some(format!("Wi-Fi Sync failed: {err}"));
                                }
                            }
                        }
                    }

                    if let Some(srv) = &self.wifi_sync_server {
                        let sync_url = srv.url.clone();
                        let mut copy_sync_url = false;
                        Frame::NONE
                            .fill(OLED_BLACK)
                            .stroke(Stroke::new(1.0_f32, pal.primary))
                            .corner_radius(CornerRadius::same(2))
                            .inner_margin(Margin::symmetric(14, 10))
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing.x = 10.0;
                                    ui.label(
                                        RichText::new("● LIVE")
                                            .font(FontId::monospace(10.0))
                                            .color(pal.success),
                                    );
                                    ui.label(
                                        RichText::new(&sync_url)
                                            .font(FontId::monospace(16.0))
                                            .color(pal.on_surface),
                                    );
                                    ui.with_layout(
                                        Layout::right_to_left(Align::Center),
                                        |ui| {
                                            if m3_button(ui, "COPY", M3BtnStyle::Tonal, 26.0, &pal)
                                            {
                                                copy_sync_url = true;
                                            }
                                        },
                                    );
                                });
                            });
                        if copy_sync_url {
                            ui.ctx().copy_text(sync_url);
                            self.status_text = "Sync URL copied".to_string();
                        }
                    }

                    if let Some(note) = &self.sync_notice {
                        ui.label(
                            RichText::new(note)
                                .font(FontId::monospace(10.2))
                                .color(pal.success),
                        );
                    }

                    ui.add_space(2.0);
                    ui.label(
                        RichText::new("Kuro · Rust + egui + mpv + yt-dlp")
                            .size(11.0)
                            .color(pal.text_dim),
                    );
                });
                }

                // Banned Tracks (Unban manager)
                if self.settings_tab == Some(SettingsTab::Other) {
                glass_card_frame(2, Margin::same(18), &pal).show(ui, |ui| {
                    ui.spacing_mut().item_spacing.y = 8.0;
                    let ban_count = self.library.disliked_ids.len();
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(format!("BANNED TRACKS ({ban_count})"))
                                .font(FontId::monospace(12.5))
                                .color(pal.on_surface),
                        );
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if ban_count > 0 {
                                let lbl = if self.show_banned_tracks {
                                    "HIDE"
                                } else {
                                    "MANAGE"
                                };
                                if m3_button(ui, lbl, M3BtnStyle::Tonal, 26.0, &pal) {
                                    self.show_banned_tracks = !self.show_banned_tracks;
                                }
                            }
                        });
                    });

                    if ban_count == 0 {
                        ui.label(
                            RichText::new("No banned tracks.")
                                .size(11.5)
                                .color(pal.text_dim),
                        );
                    } else if self.show_banned_tracks {
                        let known_ids: HashSet<String> = self
                            .library
                            .disliked_tracks
                            .iter()
                            .map(|t| t.id.clone())
                            .collect();
                        let mut rows: Vec<(String, String, String)> = self
                            .library
                            .disliked_tracks
                            .iter()
                            .map(|t| (t.id.clone(), t.title.clone(), t.channel.clone()))
                            .collect();
                        let mut legacy_ids: Vec<String> = self
                            .library
                            .disliked_ids
                            .iter()
                            .filter(|id| !known_ids.contains(*id))
                            .cloned()
                            .collect();
                        legacy_ids.sort();
                        for id in legacy_ids {
                            rows.push((id.clone(), format!("Track ID: {id}"), String::new()));
                        }

                        let mut unban_id: Option<String> = None;
                        for (id, title, channel) in rows {
                            Frame::NONE
                                .fill(OLED_BLACK)
                                .stroke(Stroke::new(1.0_f32, HAIRLINE))
                                .corner_radius(CornerRadius::same(2))
                                .inner_margin(Margin::symmetric(10, 7))
                                .show(ui, |ui| {
                                    ui.horizontal(|ui| {
                                        ui.vertical(|ui| {
                                            ui.spacing_mut().item_spacing.y = 1.0;
                                            ui.label(
                                                RichText::new(truncate_text(&title, 48))
                                                    .size(12.5)
                                                    .color(pal.on_surface),
                                            );
                                            if !channel.is_empty() {
                                                ui.label(
                                                    RichText::new(truncate_text(&channel, 36))
                                                        .size(10.5)
                                                        .color(pal.text_dim),
                                                );
                                            }
                                        });
                                        ui.with_layout(
                                            Layout::right_to_left(Align::Center),
                                            |ui| {
                                                if m3_button(
                                                    ui,
                                                    "UNBAN",
                                                    M3BtnStyle::Tonal,
                                                    26.0,
                                                    &pal,
                                                ) {
                                                    unban_id = Some(id.clone());
                                                }
                                            },
                                        );
                                    });
                                });
                        }
                        if let Some(id) = unban_id {
                            self.library.unban_track(&id);
                            self.save_lib();
                            self.status_text = "Track unbanned".to_string();
                        }
                    }
                });
                }
            });
    }

    fn draw_for_you_view(&mut self, ui: &mut Ui, now: f64) {
        let pal = self.pal;
        let anim = self.library.animations_enabled;

        // Validate selected mix index
        if let Some(idx) = self.selected_for_you_mix {
            if idx >= self.for_you_feed.mixes.len() {
                self.selected_for_you_mix = None;
            }
        }

        if let Some(mix_idx) = self.selected_for_you_mix {
            let mix = self.for_you_feed.mixes[mix_idx].clone();
            let mut go_back = false;
            let mut play_all = false;
            let mut shuffle_all = false;
            let mut enqueue_all = false;
            let mut save_as_pl = false;

            ui.horizontal(|ui| {
                if m3_button(ui, "← Back to For You", M3BtnStyle::Tonal, 30.0, &pal) {
                    go_back = true;
                }
            });
            ui.add_space(10.0);

            // Mix Detail Hero Card with 116x116 2x2 collage
            Frame::NONE
                .fill(pal.surface_container)
                .stroke(Stroke::new(1.0_f32, HAIRLINE))
                .corner_radius(CornerRadius::same(2))
                .inner_margin(Margin::same(16))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        let (collage_rect, _) =
                            ui.allocate_exact_size(Vec2::splat(116.0), Sense::hover());
                        for t in mix.tracks.iter().take(4) {
                            self.request_thumb(t, now);
                        }
                        let alphas: Vec<f32> = mix
                            .tracks
                            .iter()
                            .take(4)
                            .map(|t| self.thumb_alpha(&t.id, now))
                            .collect();
                        draw_mix_collage(
                            ui,
                            collage_rect,
                            &mix.tracks,
                            &self.thumbnails,
                            &alphas,
                            mix.accent_rgb,
                            0.0,
                            &pal,
                        );
                        ui.add_space(14.0);

                        ui.vertical(|ui| {
                            ui.spacing_mut().item_spacing.y = 5.0;
                            draw_mix_tag_pill(ui, &mix.tag, &pal);
                            ui.label(
                                RichText::new(&mix.title)
                                    .font(self.bold_font(22.0))
                                    .color(pal.on_surface),
                            );
                            let sub = if mix.subtitle.is_empty() {
                                format!("{} tracks", mix.tracks.len())
                            } else {
                                format!("{} tracks · {}", mix.tracks.len(), mix.subtitle)
                            };
                            ui.label(
                                RichText::new(sub)
                                    .size(12.0)
                                    .color(pal.on_surface_variant),
                            );
                            ui.add_space(4.0);
                            ui.horizontal_wrapped(|ui| {
                                ui.spacing_mut().item_spacing = vec2(6.0, 6.0);
                                if m3_button(ui, "Play All", M3BtnStyle::Filled, 32.0, &pal) {
                                    play_all = true;
                                }
                                if m3_button(ui, "Shuffle", M3BtnStyle::Tonal, 32.0, &pal) {
                                    shuffle_all = true;
                                }
                                if m3_button(ui, "+ Queue", M3BtnStyle::Tonal, 32.0, &pal) {
                                    enqueue_all = true;
                                }
                                if m3_button(
                                    ui,
                                    "Save as Playlist",
                                    M3BtnStyle::Tonal,
                                    32.0,
                                    &pal,
                                ) {
                                    save_as_pl = true;
                                }
                            });
                        });
                    });
                });

            if go_back {
                self.selected_for_you_mix = None;
                self.view_anim_start = now;
                self.view_anim_p = 0.0;
                self.last_frame_instant = Instant::now();
                return;
            }
            if play_all {
                self.play_list(mix.tracks, false, now);
                return;
            } else if shuffle_all {
                self.play_list(mix.tracks, true, now);
                return;
            } else if enqueue_all {
                self.enqueue_list(mix.tracks);
                return;
            } else if save_as_pl {
                let mut name = mix.title.clone();
                let mut n = 2usize;
                while !self.library.add_playlist(name.clone()) && n < 50 {
                    name = format!("{} ({n})", mix.title);
                    n += 1;
                }
                if let Some(pl_idx) = self.library.playlists.len().checked_sub(1) {
                    if self.library.playlists[pl_idx].name.eq_ignore_ascii_case(&name) {
                        for t in &mix.tracks {
                            self.library.add_track_to_playlist(pl_idx, t.clone());
                        }
                        self.save_lib();
                        self.status_text = format!("Saved playlist \"{name}\"");
                    }
                }
            }

            ui.add_space(12.0);
            let current_id = self
                .pending_track
                .as_ref()
                .or(self.player_status.current_track.as_ref())
                .map(|t| t.id.clone());
            let is_playing =
                self.player_status.playing && !self.player_status.paused && !self.is_resolving;
            let mut picked: Option<(usize, TrackRowAction)> = None;

            ScrollArea::vertical()
                .id_salt(("for_you_mix_scroll", mix_idx))
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    ui.spacing_mut().item_spacing.y = 4.0;
                    for (idx, track) in mix.tracks.iter().enumerate() {
                        self.request_thumb(track, now);
                        let is_current = current_id.as_deref() == Some(track.id.as_str());
                        let is_fav = self.library.is_favorite(&track.id);
                        let alpha = self.thumb_alpha(&track.id, now);
                        if let Some(a) = draw_track_row(
                            ui,
                            track,
                            Some(idx),
                            self.thumbnails.get(&track.id),
                            alpha,
                            is_current,
                            is_current && is_playing,
                            is_fav,
                            self.download_state(&track.id),
                            false,
                            false,
                            true,
                            now,
                            self.has_bold_font,
                            &pal,
                            anim,
                        ) {
                            picked = Some((idx, a));
                        }
                    }
                });

            if let Some((idx, a)) = picked {
                match a {
                    TrackRowAction::Play(_) => self.play_from_context(mix.tracks, idx, &mix.title),
                    other => self.apply_track_action(other),
                }
            }
            return;
        }

        // ---- Home Showcase: Mix Folder Grid + Quick Picks ----
        let mixes = self.for_you_feed.mixes.clone();
        let quick_picks = if !self.for_you_feed.quick_picks.is_empty() {
            self.for_you_feed.quick_picks.clone()
        } else {
            self.for_you_feed.tracks.clone()
        };

        let mut do_refresh = false;
        let mut open_mix: Option<usize> = None;
        let mut play_mix: Option<Vec<Track>> = None;
        let mut qp_play_all = false;
        let mut qp_shuffle = false;
        let mut picked: Option<(usize, TrackRowAction)> = None;
        let active_filter = self.for_you_filter;
        let filtered_qp: Vec<Track> = match active_filter {
            ForYouFilter::Discovery => {
                let mut pool: Vec<Track> = quick_picks
                    .iter()
                    .filter(|t| {
                        !self.library.completed_ids.contains(&t.id)
                            && !self.library.is_favorite(&t.id)
                            && !self.autoplay_history.iter().any(|h| h == &t.id)
                            && self
                                .library
                                .taste_artist_scores
                                .get(&t.channel.trim().to_lowercase())
                                .copied()
                                .unwrap_or(0.0)
                                <= 0.5
                    })
                    .cloned()
                    .collect();
                if pool.is_empty() {
                    if let Some(fresh_mix) = mixes.iter().find(|m| m.id == "fresh_finds") {
                        pool = fresh_mix.tracks.clone();
                    } else {
                        pool = quick_picks
                            .iter()
                            .filter(|t| {
                                !self.library.completed_ids.contains(&t.id)
                                    && !self.library.is_favorite(&t.id)
                            })
                            .cloned()
                            .collect();
                    }
                }
                pool
            }
            _ => quick_picks
                .iter()
                .filter(|t| match active_filter {
                    ForYouFilter::All => true,
                    ForYouFilter::Discovery => true,
                    ForYouFilter::Short => t.duration_secs > 0 && t.duration_secs <= 300,
                    ForYouFilter::Long => t.duration_secs >= 480,
                    ForYouFilter::Fresh => {
                        !self.library.completed_ids.contains(&t.id)
                            && !self.autoplay_history.iter().any(|h| h == &t.id)
                    }
                })
                .cloned()
                .collect(),
        };

        // Industrial Telemetry Hero Strip (SYS // FOR YOU)
        let mut open_np_from_hero = false;
        let active_now_track = self
            .pending_track
            .clone()
            .or_else(|| self.player_status.current_track.clone());
        let net_tag = if self.library.proxy_enabled && !self.library.proxy_url.trim().is_empty() {
            "MANUAL"
        } else if self.detected_proxy.is_some() {
            "AUTO"
        } else {
            "DIRECT"
        };
        let hero_resp = Frame::NONE
            .fill(Color32::from_rgb(8, 8, 8))
            .stroke(Stroke::new(1.0_f32, HAIRLINE))
            .corner_radius(CornerRadius::same(2))
            .inner_margin(Margin::symmetric(14, 10))
            .show(ui, |ui| {
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 8.0;
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 10.0;
                        ui.label(
                            RichText::new("SYS // FOR YOU")
                                .font(FontId::monospace(14.5))
                                .color(pal.on_surface),
                        );
                        if self.is_fetching_for_you {
                            ui.label(
                                RichText::new("SYNCING...")
                                    .font(FontId::monospace(10.0))
                                    .color(pal.primary),
                            );
                        }
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.spacing_mut().item_spacing.x = 10.0;
                            if m3_button(ui, "REFRESH", M3BtnStyle::Tonal, 26.0, &pal) {
                                do_refresh = true;
                            }
                            if ui.available_width() > 260.0 {
                                ui.label(
                                    RichText::new(format!("NET: {net_tag}"))
                                        .font(FontId::monospace(10.0))
                                        .color(pal.on_surface_variant),
                                );
                                ui.label(
                                    RichText::new("·")
                                        .font(FontId::monospace(10.0))
                                        .color(pal.text_dim),
                                );
                                let radio_txt = if self.library.autoplay {
                                    "● RADIO: ON"
                                } else {
                                    "RADIO: OFF"
                                };
                                ui.label(
                                    RichText::new(radio_txt)
                                        .font(FontId::monospace(10.0))
                                        .color(if self.library.autoplay {
                                            pal.primary
                                        } else {
                                            pal.on_surface_variant
                                        }),
                                );
                                ui.label(
                                    RichText::new("·")
                                        .font(FontId::monospace(10.0))
                                        .color(pal.text_dim),
                                );
                                ui.label(
                                    RichText::new(format!(
                                        "OFFLINE: {:02}",
                                        self.downloaded_ids.len()
                                    ))
                                    .font(FontId::monospace(10.0))
                                    .color(pal.on_surface_variant),
                                );
                                ui.label(
                                    RichText::new("·")
                                        .font(FontId::monospace(10.0))
                                        .color(pal.text_dim),
                                );
                                ui.label(
                                    RichText::new(format!(
                                        "LIKED: {:02}",
                                        self.library.favorites.len()
                                    ))
                                    .font(FontId::monospace(10.0))
                                    .color(pal.on_surface_variant),
                                );
                            }
                        });
                    });

                    if let Some(ref cur) = active_now_track {
                        let (sep, _) =
                            ui.allocate_exact_size(vec2(ui.available_width(), 1.0), Sense::hover());
                        ui.painter().rect_filled(sep, CornerRadius::ZERO, HAIRLINE);
                        let is_live = self.player_status.playing && !self.player_status.paused;
                        let is_off = storage::local_track_path(&cur.id).is_some();
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 8.0;
                            ui.label(
                                RichText::new(if is_live { "● NOW //" } else { "NOW //" })
                                    .font(FontId::monospace(10.0))
                                    .color(if is_live {
                                        pal.primary
                                    } else {
                                        pal.on_surface_variant
                                    }),
                            );
                            let now_lbl = ui
                                .add(
                                    egui::Label::new(
                                        RichText::new(truncate_text(&cur.title, 48))
                                            .size(11.8)
                                            .color(pal.on_surface),
                                    )
                                    .truncate()
                                    .sense(Sense::click()),
                                )
                                .on_hover_cursor(CursorIcon::PointingHand)
                                .on_hover_text("Open Now Playing");
                            if now_lbl.clicked() {
                                open_np_from_hero = true;
                            }
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                let live_audio = self
                                    .player_status
                                    .current_track
                                    .as_ref()
                                    .filter(|ct| ct.id == cur.id && !self.is_resolving)
                                    .map(|_| &self.player_status);
                                draw_tech_audio_badge(ui, cur, is_off, live_audio, false, &pal);
                            });
                        });
                    }
                });
            });
        paint_corner_brackets(
            ui.painter(),
            hero_resp.response.rect,
            6.0,
            Color32::from_rgb(56, 56, 56),
        );
        if open_np_from_hero {
            self.toggle_now_playing(now);
            return;
        }

        if self.is_fetching_for_you {
            ui.add_space(8.0);
            paint_m3_linear_progress(ui, now as f32, &pal);
        }

        if let Some(err) = self.for_you_error.clone() {
            ui.add_space(8.0);
            Frame::NONE
                .fill(pal.error_soft_bg)
                .corner_radius(CornerRadius::same(14))
                .inner_margin(Margin::symmetric(14, 10))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(format!("Couldn't load mixes: {err}"))
                                .size(11.5)
                                .color(pal.on_error_container),
                        );
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if m3_button(ui, "Retry", M3BtnStyle::Tonal, 26.0, &pal) {
                                do_refresh = true;
                            }
                        });
                    });
                });
        }

        ui.add_space(12.0);

        if mixes.is_empty() && quick_picks.is_empty() && !self.is_fetching_for_you {
            if draw_m3_empty_state(
                ui,
                "Your personal mix starts here",
                "Hit Refresh to mix mood playlists, or like a few songs in Discover.",
                Some("Refresh Mixes"),
                self.has_bold_font,
                &pal,
            ) {
                do_refresh = true;
            }
            if do_refresh {
                self.refresh_for_you();
            }
            return;
        }

        let current_id = self
            .pending_track
            .as_ref()
            .or(self.player_status.current_track.as_ref())
            .map(|t| t.id.clone());
        let is_playing =
            self.player_status.playing && !self.player_status.paused && !self.is_resolving;

        // Gather up to 6 unique recently played tracks (active + play_history newest-first)
        let mut recent_tracks: Vec<Track> = Vec::with_capacity(6);
        if let Some(cur) = self
            .pending_track
            .as_ref()
            .or(self.player_status.current_track.as_ref())
        {
            recent_tracks.push(cur.clone());
        }
        for t in self.play_history.iter().rev() {
            if recent_tracks.len() >= 6 {
                break;
            }
            if !recent_tracks.iter().any(|r| r.id == t.id) {
                recent_tracks.push(t.clone());
            }
        }
        let mut clicked_recent: Option<usize> = None;
        let mut do_load_more_fy = false;

        let fy_scroll_out = ScrollArea::vertical()
            .id_salt("for_you_home_scroll")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                if !mixes.is_empty() {
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new("MADE FOR YOU")
                                .font(FontId::monospace(12.0))
                                .color(pal.on_surface),
                        );
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.label(
                                RichText::new(format!("{:02} MIX", mixes.len()))
                                    .font(FontId::monospace(10.0))
                                    .color(pal.text_dim),
                            );
                        });
                    });
                    ui.add_space(8.0);

                    let avail_w = ui.available_width();
                    let cols = ((avail_w / 230.0).floor() as usize).clamp(2, 6);
                    let gap = 12.0;
                    let card_w = ((avail_w - gap * (cols as f32 - 1.0)) / cols as f32)
                        .clamp(150.0, 240.0);

                    for chunk_start in (0..mixes.len()).step_by(cols) {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = gap;
                            for col_i in 0..cols {
                                let idx = chunk_start + col_i;
                                if let Some(mix) = mixes.get(idx) {
                                    for t in mix.tracks.iter().take(4) {
                                        self.request_thumb(t, now);
                                    }
                                    let alphas: Vec<f32> = mix
                                        .tracks
                                        .iter()
                                        .take(4)
                                        .map(|t| self.thumb_alpha(&t.id, now))
                                        .collect();
                                    let (clicked_open, clicked_play) = draw_mix_card(
                                        ui,
                                        idx,
                                        card_w,
                                        mix,
                                        &self.thumbnails,
                                        &alphas,
                                        self.has_bold_font,
                                        &pal,
                                        anim,
                                    );
                                    if clicked_play {
                                        play_mix = Some(mix.tracks.clone());
                                    } else if clicked_open {
                                        open_mix = Some(idx);
                                    }
                                }
                            }
                        });
                        ui.add_space(gap);
                    }
                }

                // RECENTLY PLAYED compact tile strip (up to 6 recent tracks)
                if !recent_tracks.is_empty() {
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new("RECENTLY PLAYED")
                                .font(FontId::monospace(12.0))
                                .color(pal.on_surface),
                        );
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.label(
                                RichText::new(format!("{:02} TRK", recent_tracks.len()))
                                    .font(FontId::monospace(10.0))
                                    .color(pal.text_dim),
                            );
                        });
                    });
                    ui.add_space(8.0);

                    let avail_w = ui.available_width();
                    let r_cols = if avail_w >= 840.0 { 3 } else { 2 };
                    let r_gap = 8.0;
                    let tile_w =
                        ((avail_w - r_gap * (r_cols as f32 - 1.0)) / r_cols as f32).max(160.0);

                    for chunk_start in (0..recent_tracks.len()).step_by(r_cols) {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = r_gap;
                            for col_i in 0..r_cols {
                                let r_idx = chunk_start + col_i;
                                if let Some(rt) = recent_tracks.get(r_idx) {
                                    self.request_thumb(rt, now);
                                    let is_cur = current_id.as_deref() == Some(rt.id.as_str());
                                    let (tr, tresp) = ui.allocate_exact_size(
                                        vec2(tile_w, 56.0),
                                        Sense::click(),
                                    );
                                    let tresp = tresp
                                        .on_hover_cursor(CursorIcon::PointingHand)
                                        .on_hover_text(&rt.title);
                                    let p = ui.painter();
                                    p.rect_filled(
                                        tr,
                                        CornerRadius::same(2),
                                        if tresp.hovered() {
                                            pal.surface_highest
                                        } else {
                                            pal.surface_container
                                        },
                                    );
                                    p.rect_stroke(
                                        tr,
                                        CornerRadius::same(2),
                                        Stroke::new(
                                            1.0_f32,
                                            if is_cur {
                                                pal.primary
                                            } else if tresp.hovered() {
                                                HAIRLINE_ACTIVE
                                            } else {
                                                HAIRLINE
                                            },
                                        ),
                                        StrokeKind::Inside,
                                    );
                                    let ar = Rect::from_min_size(
                                        pos2(tr.left() + 4.0, tr.center().y - 24.0),
                                        Vec2::splat(48.0),
                                    );
                                    draw_thumbnail(
                                        ui,
                                        ar,
                                        self.thumbnails.get(&rt.id),
                                        0.0,
                                        self.thumb_alpha(&rt.id, now),
                                        tresp.hovered() && !(is_cur && is_playing),
                                        is_cur,
                                        is_cur && is_playing,
                                        now,
                                        &pal,
                                    );
                                    let text_r = Rect::from_min_max(
                                        pos2(ar.right() + 9.0, tr.top() + 8.0),
                                        pos2(tr.right() - 8.0, tr.bottom() - 8.0),
                                    );
                                    let mut tu = ui.new_child(
                                        egui::UiBuilder::new().max_rect(text_r),
                                    );
                                    tu.vertical(|ui| {
                                        ui.spacing_mut().item_spacing.y = 2.0;
                                        ui.horizontal(|ui| {
                                            ui.spacing_mut().item_spacing.x = 6.0;
                                            ui.label(
                                                RichText::new(format!("R{:02}", r_idx + 1))
                                                    .font(FontId::monospace(9.5))
                                                    .color(if is_cur {
                                                        pal.primary
                                                    } else {
                                                        pal.text_dim
                                                    }),
                                            );
                                            let ch = if rt.channel.is_empty() {
                                                "YouTube"
                                            } else {
                                                rt.channel.as_str()
                                            };
                                            ui.add(
                                                egui::Label::new(
                                                    RichText::new(ch)
                                                        .font(FontId::monospace(9.5))
                                                        .color(pal.on_surface_variant),
                                                )
                                                .truncate()
                                                .selectable(false),
                                            );
                                        });
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new(&rt.title)
                                                    .font(self.bold_font(12.0))
                                                    .color(if is_cur {
                                                        pal.primary
                                                    } else {
                                                        pal.on_surface
                                                    }),
                                            )
                                            .truncate()
                                            .selectable(false),
                                        );
                                    });
                                    if tresp.clicked() {
                                        clicked_recent = Some(r_idx);
                                    }
                                }
                            }
                        });
                        ui.add_space(r_gap);
                    }
                }

                if !quick_picks.is_empty() {
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new("QUICK PICKS")
                                .font(FontId::monospace(12.5))
                                .color(pal.on_surface),
                        );
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.spacing_mut().item_spacing.x = 6.0;
                            if m3_button(ui, "Shuffle", M3BtnStyle::Tonal, 28.0, &pal) {
                                qp_shuffle = true;
                            }
                            if m3_button(ui, "Play All", M3BtnStyle::Tonal, 28.0, &pal) {
                                qp_play_all = true;
                            }
                        });
                    });
                    ui.add_space(6.0);

                    // Sliding Technical Filter Bar (ALL | DISCOVERY | SHORT | LONG | FRESH)
                    let filters = [
                        (ForYouFilter::All, "ALL"),
                        (ForYouFilter::Discovery, "DISCOVERY"),
                        (ForYouFilter::Short, "SHORT"),
                        (ForYouFilter::Long, "LONG"),
                        (ForYouFilter::Fresh, "FRESH"),
                    ];
                    let f_count = filters.len() as f32;
                    let f_bar_w = ui.available_width().min(430.0);
                    let f_item_w = f_bar_w / f_count;
                    let (f_rect, _) =
                        ui.allocate_exact_size(vec2(f_bar_w, 28.0), Sense::hover());
                    ui.painter()
                        .rect_filled(f_rect, CornerRadius::same(2), pal.surface_container);
                    for (fi, &(flt, lbl)) in filters.iter().enumerate() {
                        let ir = Rect::from_min_size(
                            pos2(f_rect.left() + fi as f32 * f_item_w, f_rect.top()),
                            vec2(f_item_w, 28.0),
                        );
                        let selected = self.for_you_filter == flt;
                        let ir_resp = ui
                            .interact(ir, Id::new(("fy_flt", fi)), Sense::click())
                            .on_hover_cursor(CursorIcon::PointingHand);
                        if selected || ir_resp.hovered() {
                            ui.painter().rect_filled(
                                ir,
                                CornerRadius::ZERO,
                                if selected {
                                    pal.surface_highest
                                } else {
                                    Color32::from_rgb(16, 16, 18)
                                },
                            );
                        }
                        ui.painter().text(
                            ir.center(),
                            Align2::CENTER_CENTER,
                            lbl,
                            FontId::monospace(9.8),
                            if selected || ir_resp.hovered() {
                                pal.on_surface
                            } else {
                                pal.on_surface_variant
                            },
                        );
                        if ir_resp.clicked() {
                            self.for_you_filter = flt;
                        }
                    }
                    // Smooth sliding 2px red indicator bar
                    let f_slide_l = f_rect.left() + self.fy_filter_slide * f_item_w;
                    ui.painter().rect_filled(
                        Rect::from_min_max(
                            pos2(f_slide_l + 6.0, f_rect.bottom() - 2.0),
                            pos2(f_slide_l + f_item_w - 6.0, f_rect.bottom()),
                        ),
                        CornerRadius::ZERO,
                        pal.primary,
                    );
                    ui.painter().rect_stroke(
                        f_rect,
                        CornerRadius::same(2),
                        Stroke::new(1.0_f32, HAIRLINE),
                        StrokeKind::Inside,
                    );
                    ui.add_space(6.0);

                    if filtered_qp.is_empty() {
                        ui.label(
                            RichText::new("No quick picks match this filter — switch back to All.")
                                .size(11.5)
                                .color(pal.text_dim),
                        );
                    } else {
                        for (idx, track) in filtered_qp.iter().enumerate() {
                            self.request_thumb(track, now);
                            let is_current = current_id.as_deref() == Some(track.id.as_str());
                            let is_fav = self.library.is_favorite(&track.id);
                            let alpha = self.thumb_alpha(&track.id, now);
                            if let Some(a) = draw_track_row(
                                ui,
                                track,
                                Some(idx),
                                self.thumbnails.get(&track.id),
                                alpha,
                                is_current,
                                is_current && is_playing,
                                is_fav,
                                self.download_state(&track.id),
                                false,
                                false,
                                true,
                                now,
                                self.has_bold_font,
                                &pal,
                                anim,
                            ) {
                                picked = Some((idx, a));
                            }
                        }

                        // Infinite For You footer: auto-loads near bottom + explicit [ LOAD MORE ] button
                        ui.add_space(10.0);
                        ui.vertical_centered(|ui| {
                            if self.for_you_loading_more {
                                ui.label(
                                    RichText::new("LOADING MORE PICKS...")
                                        .font(FontId::monospace(10.0))
                                        .color(pal.primary),
                                );
                                ui.add_space(4.0);
                                paint_m3_linear_progress(ui, now as f32, &pal);
                            } else if m3_button(ui, "LOAD MORE", M3BtnStyle::Tonal, 30.0, &pal) {
                                do_load_more_fy = true;
                            }
                        });
                        ui.add_space(8.0);
                    }
                }
            });

        // Auto-load next For You page when user scrolls near bottom of Quick Picks
        if !quick_picks.is_empty()
            && !self.for_you_loading_more
            && !self.is_fetching_for_you
            && self.for_you_page < 12
            && fy_scroll_out.content_size.y > fy_scroll_out.inner_rect.height() + 40.0
            && (fy_scroll_out.state.offset.y + fy_scroll_out.inner_rect.height())
                >= (fy_scroll_out.content_size.y - 140.0)
        {
            do_load_more_fy = true;
        }

        if do_refresh {
            self.refresh_for_you();
        } else if do_load_more_fy {
            self.load_more_for_you();
        } else if let Some(r_idx) = clicked_recent {
            self.play_from_context(recent_tracks, r_idx, "Recently Played");
        } else if let Some(tracks) = play_mix {
            self.play_list(tracks, false, now);
        } else if let Some(idx) = open_mix {
            self.selected_for_you_mix = Some(idx);
            self.view_anim_start = now;
            self.view_anim_p = 0.0;
            self.last_frame_instant = Instant::now();
        } else if qp_play_all {
            self.play_list(filtered_qp, false, now);
        } else if qp_shuffle {
            self.play_list(filtered_qp, true, now);
        } else if let Some((idx, a)) = picked {
            match a {
                TrackRowAction::Play(_) => self.play_from_context(filtered_qp, idx, "Quick Picks"),
                other => self.apply_track_action(other),
            }
        }
    }

    fn draw_search_view(&mut self, ui: &mut Ui, now: f64) {
        let pal = self.pal;
        let anim = self.library.animations_enabled;

        // ---- Opened Remote Playlist Detail View inside Discover ----
        if let Some(opened) = self.opened_remote_playlist.clone() {
            let mut go_back = false;
            let mut play_all = false;
            let mut shuffle_all = false;
            let mut enqueue_all = false;
            let mut save_as_pl = false;
            let mut copy_pl_link = false;
            let mut retry_load = false;

            let pl_thumb_key = format!("pl_{}", opened.meta.id);
            if let Some(t_url) = opened.meta.thumbnail_url.as_deref() {
                if !t_url.is_empty() {
                    if self.thumbnails.get(&pl_thumb_key).is_some() {
                        self.thumb_appear.entry(pl_thumb_key.clone()).or_insert(now);
                    } else {
                        self.thumbnails.request(&pl_thumb_key, t_url);
                    }
                }
            }
            let src_tag = match opened.meta.source {
                MediaSource::YouTube => "[YT · PLAYLIST]",
                MediaSource::SoundCloud => "[SC · PLAYLIST]",
            };
            let loaded_cnt = opened.tracks.len();
            let trk_badge = if let Some(tot) = opened.meta.track_count {
                let eff_tot = (tot as usize).max(loaded_cnt);
                if opened.loading && loaded_cnt == 0 {
                    format!("· {eff_tot} TRK")
                } else {
                    format!("· {loaded_cnt}/{eff_tot} TRK")
                }
            } else if loaded_cnt > 0 {
                format!("· {loaded_cnt} TRK")
            } else {
                String::new()
            };

            Frame::NONE
                .fill(pal.surface_container)
                .stroke(Stroke::new(1.0_f32, HAIRLINE))
                .corner_radius(CornerRadius::same(2))
                .inner_margin(Margin::same(16))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 12.0;
                        if m3_button(ui, "← BACK", M3BtnStyle::Tonal, 30.0, &pal) {
                            go_back = true;
                        }
                        let (art_r, _) =
                            ui.allocate_exact_size(Vec2::splat(56.0), Sense::hover());
                        let alpha = self.thumb_alpha(&pl_thumb_key, now);
                        draw_thumbnail(
                            ui,
                            art_r,
                            self.thumbnails.get(&pl_thumb_key),
                            0.0,
                            alpha,
                            false,
                            false,
                            false,
                            now,
                            &pal,
                        );
                        ui.painter().rect_stroke(
                            art_r,
                            CornerRadius::ZERO,
                            Stroke::new(1.0_f32, HAIRLINE),
                            StrokeKind::Inside,
                        );

                        ui.vertical(|ui| {
                            ui.spacing_mut().item_spacing.y = 3.0;
                            ui.label(
                                RichText::new(truncate_text(&opened.meta.title, 46))
                                    .font(self.bold_font(19.0))
                                    .color(pal.on_surface),
                            );
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 8.0;
                                ui.label(
                                    RichText::new(src_tag)
                                        .font(FontId::monospace(9.5))
                                        .color(pal.primary),
                                );
                                if !opened.meta.author.is_empty() {
                                    ui.label(
                                        RichText::new(truncate_text(&opened.meta.author, 32))
                                            .size(11.5)
                                            .color(pal.on_surface_variant),
                                    );
                                }
                                if !trk_badge.is_empty() {
                                    ui.label(
                                        RichText::new(&trk_badge)
                                            .font(FontId::monospace(10.0))
                                            .color(pal.text_dim),
                                    );
                                }
                            });
                        });
                    });

                    if !opened.tracks.is_empty() || !opened.meta.url.trim().is_empty() {
                        ui.add_space(10.0);
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 6.0;
                            if !opened.tracks.is_empty() {
                                if m3_button(ui, "Play All", M3BtnStyle::Filled, 30.0, &pal) {
                                    play_all = true;
                                }
                                if m3_button(ui, "Shuffle", M3BtnStyle::Tonal, 30.0, &pal) {
                                    shuffle_all = true;
                                }
                                if m3_button(ui, "+ Queue", M3BtnStyle::Tonal, 30.0, &pal) {
                                    enqueue_all = true;
                                }
                                if m3_button(ui, "Save as Playlist", M3BtnStyle::Tonal, 30.0, &pal)
                                {
                                    save_as_pl = true;
                                }
                            }
                            if !opened.meta.url.trim().is_empty()
                                && m3_button(ui, "Copy Link", M3BtnStyle::Tonal, 30.0, &pal)
                            {
                                copy_pl_link = true;
                            }
                        });
                    }
                });

            if go_back {
                self.opened_remote_playlist = None;
                return;
            } else if copy_pl_link {
                ui.ctx().copy_text(opened.meta.url.clone());
                self.status_text = "Link copied".to_string();
            } else if play_all {
                self.play_from_remote_playlist(&opened, 0);
                return;
            } else if shuffle_all {
                self.play_list(opened.tracks, true, now);
                return;
            } else if enqueue_all {
                self.enqueue_list(opened.tracks);
                return;
            } else if save_as_pl {
                let base_name = if opened.meta.title.trim().is_empty() {
                    "Saved Playlist".to_string()
                } else {
                    opened.meta.title.trim().to_string()
                };
                let mut name = base_name.clone();
                let mut n = 2usize;
                while !self.library.add_playlist(name.clone()) && n < 50 {
                    name = format!("{base_name} ({n})");
                    n += 1;
                }
                if let Some(pl_idx) = self.library.playlists.len().checked_sub(1) {
                    if self.library.playlists[pl_idx].name.eq_ignore_ascii_case(&name) {
                        for t in &opened.tracks {
                            self.library.add_track_to_playlist(pl_idx, t.clone());
                        }
                        self.save_lib();
                        self.status_text = format!(
                            "Saved playlist \"{name}\" ({} tracks)",
                            opened.tracks.len()
                        );
                    }
                }
            }

            ui.add_space(12.0);

            if opened.loading {
                Frame::NONE
                    .fill(pal.surface_container)
                    .stroke(Stroke::new(1.0_f32, HAIRLINE))
                    .corner_radius(CornerRadius::same(2))
                    .inner_margin(Margin::same(20))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 10.0;
                            let (sr, _) = ui.allocate_exact_size(Vec2::splat(20.0), Sense::hover());
                            paint_spinner_arc(
                                ui.painter(),
                                sr.center(),
                                8.0,
                                now as f32 * 5.0,
                                pal.primary,
                            );
                            ui.label(
                                RichText::new("LOADING PLAYLIST TRACKS...")
                                    .font(FontId::monospace(11.0))
                                    .color(pal.on_surface_variant),
                            );
                        });
                    });
                return;
            }

            if let Some(err) = &opened.error {
                Frame::NONE
                    .fill(pal.surface_container)
                    .stroke(Stroke::new(1.0_f32, pal.primary))
                    .corner_radius(CornerRadius::same(2))
                    .inner_margin(Margin::same(16))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new(format!("Failed to load playlist: {err}"))
                                    .size(12.0)
                                    .color(pal.on_surface),
                            );
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if m3_button(ui, "Retry", M3BtnStyle::Tonal, 28.0, &pal) {
                                    retry_load = true;
                                }
                            });
                        });
                    });
                if retry_load {
                    self.open_remote_playlist(opened.meta);
                }
                return;
            }

            if opened.tracks.is_empty() {
                draw_m3_empty_state(
                    ui,
                    "Playlist is empty",
                    "No playable tracks were returned for this playlist.",
                    None,
                    self.has_bold_font,
                    &pal,
                );
                return;
            }

            let current_id = self
                .pending_track
                .as_ref()
                .or(self.player_status.current_track.as_ref())
                .map(|t| t.id.clone());
            let is_playing = self.player_status.playing && !self.player_status.paused;
            let tracks = opened.tracks.clone();
            let can_load_more_pl = !opened.exhausted
                && opened
                    .meta
                    .track_count
                    .map_or(true, |tot| opened.tracks.len() < tot as usize);
            let mut picked: Option<(usize, TrackRowAction)> = None;
            let mut click_load_more_pl = false;

            ScrollArea::vertical()
                .id_salt("remote_playlist_scroll")
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    ui.spacing_mut().item_spacing.y = 4.0;
                    for (idx, track) in tracks.iter().enumerate() {
                        self.request_thumb(track, now);
                        let is_current = current_id.as_deref() == Some(track.id.as_str());
                        let is_fav = self.library.is_favorite(&track.id);
                        let alpha = self.thumb_alpha(&track.id, now);
                        if let Some(a) = draw_track_row(
                            ui,
                            track,
                            Some(idx),
                            self.thumbnails.get(&track.id),
                            alpha,
                            is_current,
                            is_current && is_playing && !self.is_resolving,
                            is_fav,
                            self.download_state(&track.id),
                            false,
                            false,
                            true,
                            now,
                            self.has_bold_font,
                            &pal,
                            anim,
                        ) {
                            picked = Some((idx, a));
                        }
                    }

                    if can_load_more_pl || opened.loading_more {
                        ui.add_space(10.0);
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 8.0;
                            if opened.loading_more {
                                let (sr, _) =
                                    ui.allocate_exact_size(Vec2::splat(16.0), Sense::hover());
                                paint_spinner_arc(
                                    ui.painter(),
                                    sr.center(),
                                    6.5,
                                    now as f32 * 5.0,
                                    pal.primary,
                                );
                                ui.label(
                                    RichText::new("LOADING...")
                                        .font(FontId::monospace(10.0))
                                        .color(pal.on_surface_variant),
                                );
                            } else {
                                let (br, bresp) =
                                    ui.allocate_exact_size(vec2(114.0, 28.0), Sense::click());
                                let bresp = bresp
                                    .on_hover_cursor(CursorIcon::PointingHand)
                                    .on_hover_text("Load next 50 tracks from this playlist");
                                let bp = ui.painter();
                                bp.rect_filled(
                                    br,
                                    CornerRadius::same(2),
                                    if bresp.hovered() {
                                        pal.surface_highest
                                    } else {
                                        pal.surface_container
                                    },
                                );
                                bp.rect_stroke(
                                    br,
                                    CornerRadius::same(2),
                                    Stroke::new(
                                        1.0_f32,
                                        if bresp.hovered() {
                                            pal.primary
                                        } else {
                                            HAIRLINE
                                        },
                                    ),
                                    StrokeKind::Inside,
                                );
                                bp.text(
                                    br.center(),
                                    Align2::CENTER_CENTER,
                                    "[ LOAD MORE ]",
                                    FontId::monospace(9.8),
                                    if bresp.hovered() {
                                        pal.on_surface
                                    } else {
                                        pal.on_surface_variant
                                    },
                                );
                                if bresp.clicked() {
                                    click_load_more_pl = true;
                                }
                            }
                        });
                        ui.add_space(8.0);
                    }
                });

            if click_load_more_pl {
                self.load_more_remote_playlist(
                    opened.meta.url.clone(),
                    opened.next_start_1based,
                    false,
                );
            } else if let Some((idx, a)) = picked {
                match a {
                    TrackRowAction::Play(_) => self.play_from_remote_playlist(&opened, idx),
                    other => self.apply_track_action(other),
                }
            }
            return;
        }

        // ---- Opened Profile Detail View inside Discover ----
        if self.opened_profile.is_some() {
            self.draw_opened_profile_view(ui, now);
            return;
        }

        // ---- Discover Header + [ TRACKS ] | [ PLAYLISTS ] | [ PROFILES ] Mode Switcher ----
        let is_pl_mode = self.discover_mode == DiscoverMode::Playlists;
        let is_prof_mode = self.discover_mode == DiscoverMode::Profiles;
        let count = if is_pl_mode {
            self.playlist_results.len()
        } else if is_prof_mode {
            self.profile_results.len()
        } else {
            self.search_results.len()
        };
        let subtitle = if is_pl_mode {
            if self.is_searching_playlists {
                "Searching playlists...".to_string()
            } else if count > 0 && !self.last_playlist_query.is_empty() {
                format!(
                    "{count} playlists for \"{}\"",
                    truncate_text(&self.last_playlist_query, 38)
                )
            } else {
                "Search YouTube & SoundCloud playlists above".to_string()
            }
        } else if is_prof_mode {
            if self.is_searching_profiles {
                "Searching profiles...".to_string()
            } else if count > 0 && !self.last_profile_query.is_empty() {
                format!(
                    "{count} profiles for \"{}\"",
                    truncate_text(&self.last_profile_query, 38)
                )
            } else {
                "Search YouTube channels & SoundCloud artists above".to_string()
            }
        } else if self.is_searching {
            "Searching...".to_string()
        } else if count > 0 && !self.last_search_label.is_empty() {
            format!(
                "{count} tracks for \"{}\"",
                truncate_text(&self.last_search_label, 38)
            )
        } else {
            "Search music or paste any YouTube / SoundCloud link above".to_string()
        };

        let mut action_play_all = false;
        let mut action_shuffle = false;
        let mut action_enqueue_all = false;
        let mut switched_mode: Option<DiscoverMode> = None;

        Frame::NONE
            .fill(pal.surface_container)
            .stroke(Stroke::new(1.0_f32, HAIRLINE))
            .corner_radius(CornerRadius::same(2))
            .inner_margin(Margin::same(16))
            .show(ui, |ui| {
                ui.set_width(ui.available_width().max(200.0));
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("Discover")
                            .font(self.bold_font(22.0))
                            .color(pal.on_surface),
                    );
                    if !is_pl_mode && !is_prof_mode && count > 0 {
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.spacing_mut().item_spacing.x = 6.0;
                            if m3_button(ui, "+ Queue", M3BtnStyle::Tonal, 32.0, &pal) {
                                action_enqueue_all = true;
                            }
                            if m3_button(ui, "Shuffle", M3BtnStyle::Tonal, 32.0, &pal) {
                                action_shuffle = true;
                            }
                            if m3_button(ui, "Play All", M3BtnStyle::Filled, 32.0, &pal) {
                                action_play_all = true;
                            }
                        });
                    }
                });
                ui.add_space(2.0);
                ui.label(
                    RichText::new(subtitle)
                        .size(12.0)
                        .color(pal.on_surface_variant),
                );

                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    for &(mode, label, bw) in &[
                        (DiscoverMode::Tracks, "TRACKS", 82.0_f32),
                        (DiscoverMode::Playlists, "PLAYLISTS", 98.0_f32),
                        (DiscoverMode::Profiles, "PROFILES", 94.0_f32),
                    ] {
                        let active = self.discover_mode == mode;
                        let (r, resp) = ui.allocate_exact_size(vec2(bw, 26.0), Sense::click());
                        let resp = resp.on_hover_cursor(CursorIcon::PointingHand);
                        let p = ui.painter();
                        p.rect_filled(
                            r,
                            CornerRadius::same(2),
                            if active {
                                pal.surface_highest
                            } else if resp.hovered() {
                                pal.surface_high
                            } else {
                                OLED_BLACK
                            },
                        );
                        p.rect_stroke(
                            r,
                            CornerRadius::same(2),
                            Stroke::new(
                                1.0_f32,
                                if active {
                                    HAIRLINE_ACTIVE
                                } else {
                                    HAIRLINE
                                },
                            ),
                            StrokeKind::Inside,
                        );
                        if active {
                            p.rect_filled(
                                Rect::from_min_size(
                                    pos2(r.left() + 1.0, r.bottom() - 2.0),
                                    vec2(r.width() - 2.0, 2.0),
                                ),
                                CornerRadius::ZERO,
                                pal.primary,
                            );
                        }
                        p.text(
                            r.center(),
                            Align2::CENTER_CENTER,
                            label,
                            FontId::monospace(10.0),
                            if active || resp.hovered() {
                                pal.on_surface
                            } else {
                                pal.on_surface_variant
                            },
                        );
                        if resp.clicked() && !active {
                            switched_mode = Some(mode);
                        }
                    }
                });
            });

        if let Some(new_mode) = switched_mode {
            self.discover_mode = new_mode;
            let q = {
                let raw = self.search_query.trim();
                if !raw.is_empty() {
                    raw.to_string()
                } else if !self.last_search_label.trim().is_empty() {
                    self.last_search_label.trim().to_string()
                } else if !self.last_playlist_query.trim().is_empty() {
                    self.last_playlist_query.trim().to_string()
                } else {
                    self.last_profile_query.trim().to_string()
                }
            };
            if !q.is_empty() && !ytdlp::is_url(&q) {
                match new_mode {
                    DiscoverMode::Playlists => {
                        if self.last_playlist_query != q || self.playlist_results.is_empty() {
                            self.submit_playlist_search(&q, now);
                        }
                    }
                    DiscoverMode::Profiles => {
                        if self.last_profile_query != q || self.profile_results.is_empty() {
                            self.submit_profile_search(&q, now);
                        }
                    }
                    DiscoverMode::Tracks => {
                        if self.last_search_label != q || self.search_results.is_empty() {
                            self.search_query = q;
                            self.submit_search_or_url(now);
                        }
                    }
                }
            }
        }

        if action_play_all {
            let all = self.search_results.clone();
            self.play_list(all, false, now);
        } else if action_shuffle {
            let all = self.search_results.clone();
            self.play_list(all, true, now);
        } else if action_enqueue_all {
            let all = self.search_results.clone();
            self.enqueue_list(all);
        }

        ui.add_space(12.0);

        // ---- PROFILES MODE RESULTS ----
        if self.discover_mode == DiscoverMode::Profiles {
            if self.profile_results.is_empty() {
                draw_m3_empty_state(
                    ui,
                    if self.is_searching_profiles {
                        "Searching profiles..."
                    } else {
                        "Find artists & channels"
                    },
                    "Search YouTube channels & SoundCloud profiles to browse tracks and subscribe.",
                    None,
                    self.has_bold_font,
                    &pal,
                );
                return;
            }
            let profiles = self.profile_results.clone();
            self.draw_profile_list(ui, "profile_results_scroll", &profiles, now);
            return;
        }

        // ---- PLAYLISTS MODE RESULTS ----
        if self.discover_mode == DiscoverMode::Playlists {
            if self.playlist_results.is_empty() {
                draw_m3_empty_state(
                    ui,
                    if self.is_searching_playlists {
                        "Searching playlists..."
                    } else {
                        "Find playlists to play"
                    },
                    "Type any genre, artist, or mood above to search YouTube & SoundCloud playlists.",
                    None,
                    self.has_bold_font,
                    &pal,
                );
                return;
            }

            let playlists = self.playlist_results.clone();
            let mut open_clicked: Option<PlaylistSearchResult> = None;

            ScrollArea::vertical()
                .id_salt("playlist_results_scroll")
                .max_height(ui.available_height().max(120.0))
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 4.0;
                    for (idx, pl) in playlists.iter().enumerate() {
                        let thumb_key = format!("pl_{}", pl.id);
                        if let Some(t_url) = pl.thumbnail_url.as_deref() {
                            if !t_url.is_empty() {
                                if self.thumbnails.get(&thumb_key).is_some() {
                                    self.thumb_appear.entry(thumb_key.clone()).or_insert(now);
                                } else {
                                    self.thumbnails.request(&thumb_key, t_url);
                                }
                            }
                        }

                        let row_w = ui.available_width();
                        let (row_rect, row_resp) =
                            ui.allocate_exact_size(vec2(row_w, 68.0), Sense::click());
                        if !ui.is_rect_visible(row_rect) {
                            continue;
                        }
                        let row_resp = row_resp.on_hover_cursor(CursorIcon::PointingHand);
                        let hov = row_resp.hovered();

                        let p = ui.painter();
                        p.rect_filled(
                            row_rect,
                            CornerRadius::same(2),
                            if hov {
                                pal.surface_highest
                            } else {
                                Color32::TRANSPARENT
                            },
                        );
                        if hov {
                            p.rect_filled(
                                Rect::from_min_size(
                                    row_rect.left_top(),
                                    vec2(2.0, row_rect.height()),
                                ),
                                CornerRadius::ZERO,
                                pal.primary,
                            );
                        }
                        p.line_segment(
                            [row_rect.left_bottom(), row_rect.right_bottom()],
                            Stroke::new(1.0_f32, Color32::from_rgb(18, 18, 18)),
                        );

                        // Monospace index P01..
                        p.text(
                            pos2(row_rect.left() + 18.0, row_rect.center().y),
                            Align2::CENTER_CENTER,
                            format!("P{:02}", idx + 1),
                            FontId::monospace(10.0),
                            if hov { pal.primary } else { pal.text_dim },
                        );

                        // 52x52 square cover (r=0)
                        let art_rect = Rect::from_min_size(
                            pos2(row_rect.left() + 38.0, row_rect.center().y - 26.0),
                            Vec2::splat(52.0),
                        );
                        let alpha = self.thumb_alpha(&thumb_key, now);
                        draw_thumbnail(
                            ui,
                            art_rect,
                            self.thumbnails.get(&thumb_key),
                            0.0,
                            alpha,
                            false,
                            false,
                            false,
                            now,
                            &pal,
                        );
                        ui.painter().rect_stroke(
                            art_rect,
                            CornerRadius::ZERO,
                            Stroke::new(1.0_f32, if hov { HAIRLINE_ACTIVE } else { HAIRLINE }),
                            StrokeKind::Inside,
                        );

                        // Right badges: [YT · PLAYLIST] / [SC · PLAYLIST] + {N} TRK
                        let src_badge = match pl.source {
                            MediaSource::YouTube => "[YT · PLAYLIST]",
                            MediaSource::SoundCloud => "[SC · PLAYLIST]",
                        };
                        let right_pad = 14.0;
                        let mut rx_edge = row_rect.right() - right_pad;

                        if let Some(cnt) = pl.track_count {
                            let cnt_txt = format!("{cnt} TRK");
                            let cnt_w = (cnt_txt.len() as f32 * 6.0 + 12.0).ceil();
                            let cnt_r = Rect::from_min_size(
                                pos2(rx_edge - cnt_w, row_rect.center().y - 10.0),
                                vec2(cnt_w, 20.0),
                            );
                            let p = ui.painter();
                            p.rect_filled(cnt_r, CornerRadius::same(2), OLED_BLACK);
                            p.rect_stroke(
                                cnt_r,
                                CornerRadius::same(2),
                                Stroke::new(1.0_f32, HAIRLINE),
                                StrokeKind::Inside,
                            );
                            p.text(
                                cnt_r.center(),
                                Align2::CENTER_CENTER,
                                cnt_txt,
                                FontId::monospace(9.2),
                                pal.on_surface_variant,
                            );
                            rx_edge = cnt_r.left() - 6.0;
                        }

                        let badge_w = 104.0;
                        let badge_r = Rect::from_min_size(
                            pos2(rx_edge - badge_w, row_rect.center().y - 10.0),
                            vec2(badge_w, 20.0),
                        );
                        let p = ui.painter();
                        p.rect_filled(badge_r, CornerRadius::same(2), pal.surface_container);
                        p.rect_stroke(
                            badge_r,
                            CornerRadius::same(2),
                            Stroke::new(1.0_f32, if hov { HAIRLINE_ACTIVE } else { HAIRLINE }),
                            StrokeKind::Inside,
                        );
                        p.text(
                            badge_r.center(),
                            Align2::CENTER_CENTER,
                            src_badge,
                            FontId::monospace(8.8),
                            if hov {
                                pal.on_surface
                            } else {
                                pal.on_surface_variant
                            },
                        );

                        // Title + Author in the center space (strictly clipped to ScrollArea viewport!)
                        let text_left = art_rect.right() + 12.0;
                        let text_w = (badge_r.left() - 12.0 - text_left).max(60.0);
                        let text_rect = Rect::from_min_size(
                            pos2(text_left, row_rect.top() + 12.0),
                            vec2(text_w, 44.0),
                        );
                        let mut text_ui = ui.new_child(
                            egui::UiBuilder::new()
                                .max_rect(text_rect)
                                .layout(Layout::top_down(Align::LEFT)),
                        );
                        text_ui.set_clip_rect(text_rect.intersect(ui.clip_rect()));
                        text_ui.spacing_mut().item_spacing.y = 3.0;
                        text_ui.add(
                            egui::Label::new(
                                RichText::new(&pl.title)
                                    .font(self.bold_font(13.5))
                                    .color(pal.on_surface),
                            )
                            .truncate()
                            .selectable(false),
                        );
                        let author_lbl = if pl.author.trim().is_empty() {
                            match pl.source {
                                MediaSource::YouTube => "YouTube Playlist",
                                MediaSource::SoundCloud => "SoundCloud Set",
                            }
                        } else {
                            pl.author.as_str()
                        };
                        text_ui.add(
                            egui::Label::new(
                                RichText::new(author_lbl)
                                    .size(11.4)
                                    .color(pal.on_surface_variant),
                            )
                            .truncate()
                            .selectable(false),
                        );

                        if row_resp.clicked() {
                            open_clicked = Some(pl.clone());
                        }
                    }
                    });
                });

            if let Some(pl) = open_clicked {
                self.open_remote_playlist(pl);
            }
            return;
        }

        // ---- TRACKS MODE RESULTS ----
        if self.search_results.is_empty() {
            draw_m3_empty_state(
                ui,
                if self.is_searching {
                    "Searching..."
                } else {
                    "Find something good to play"
                },
                "Press Ctrl+K to focus search, or paste any YouTube or SoundCloud link.",
                None,
                self.has_bold_font,
                &pal,
            );
            return;
        }

        let current_id = self
            .pending_track
            .as_ref()
            .or(self.player_status.current_track.as_ref())
            .map(|t| t.id.clone());
        let is_playing = self.player_status.playing && !self.player_status.paused;
        let results = self.search_results.clone();

        let mut picked: Option<(usize, TrackRowAction)> = None;
        let mut click_load_more = false;
        let mut click_load_similar = false;
        let can_load_more =
            !self.last_search_label.trim().is_empty() && !ytdlp::is_url(&self.last_search_label);

        ScrollArea::vertical()
            .id_salt("search_results_scroll")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 4.0;
                for (idx, track) in results.iter().enumerate() {
                    self.request_thumb(track, now);
                    let is_current = current_id.as_deref() == Some(track.id.as_str());
                    let is_fav = self.library.is_favorite(&track.id);
                    let alpha = self.thumb_alpha(&track.id, now);
                    if let Some(a) = draw_track_row(
                        ui,
                        track,
                        Some(idx),
                        self.thumbnails.get(&track.id),
                        alpha,
                        is_current,
                        is_current && is_playing && !self.is_resolving,
                        is_fav,
                        self.download_state(&track.id),
                        false,
                        false,
                        true,
                        now,
                        self.has_bold_font,
                        &pal,
                        anim,
                    ) {
                        picked = Some((idx, a));
                    }
                }

                ui.add_space(12.0);
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 8.0;
                    if self.is_loading_more {
                        let (sr, _) = ui.allocate_exact_size(Vec2::splat(20.0), Sense::hover());
                        paint_spinner_arc(ui.painter(), sr.center(), 7.5, now as f32 * 5.0, pal.primary);
                        ui.label(
                            RichText::new("Loading more tracks...")
                                .size(12.0)
                                .color(pal.on_surface_variant),
                        );
                    } else {
                        if can_load_more
                            && m3_button(ui, "Load More (+20)", M3BtnStyle::Tonal, 32.0, &pal)
                        {
                            click_load_more = true;
                        }
                        if m3_button(ui, "Load Similar", M3BtnStyle::Tonal, 32.0, &pal) {
                            click_load_similar = true;
                        }
                    }
                });
                ui.add_space(8.0);
            });

        if click_load_more {
            self.load_more_search();
        } else if click_load_similar {
            self.load_similar_search();
        } else if let Some((idx, a)) = picked {
            match a {
                TrackRowAction::Play(_) => self.play_from_context(results, idx, "Discover"),
                other => self.apply_track_action(other),
            }
        }
    }

    fn draw_queue_view(&mut self, ui: &mut Ui, now: f64) {
        let pal = self.pal;
        let count = self.queue.len();
        let mut do_clear = false;
        let mut do_shuffle = false;

        Frame::NONE
            .fill(pal.surface_container)
            .stroke(Stroke::new(1.0_f32, HAIRLINE))
            .corner_radius(CornerRadius::same(2))
            .inner_margin(Margin::same(16))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = 2.0;
                        ui.label(
                            RichText::new("Queue")
                                .font(self.bold_font(22.0))
                                .color(pal.on_surface),
                        );
                        let sub = if count == 0 {
                            "Up next is empty".to_string()
                        } else {
                            format!("{count} tracks · Up next")
                        };
                        ui.label(RichText::new(sub).size(12.0).color(pal.on_surface_variant));
                    });
                    if count > 0 {
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.spacing_mut().item_spacing.x = 6.0;
                            if m3_button(ui, "Clear", M3BtnStyle::ErrorTonal, 32.0, &pal) {
                                do_clear = true;
                            }
                            let shuf_label = if self.library.shuffle {
                                "Shuffle: On"
                            } else {
                                "Shuffle"
                            };
                            let st = if self.library.shuffle {
                                M3BtnStyle::Filled
                            } else {
                                M3BtnStyle::Tonal
                            };
                            if m3_button(ui, shuf_label, st, 32.0, &pal) {
                                do_shuffle = true;
                            }
                        });
                    }
                });
            });

        if do_clear {
            self.pending_delete = Some(ConfirmDelete::ClearQueue { count });
            return;
        }
        if do_shuffle {
            self.toggle_shuffle();
        }

        ui.add_space(12.0);

        let has_autoplay_section = self.library.autoplay
            && (!self.autoplay_pool.is_empty()
                || self.is_fetching_autoplay
                || self.pending_track.is_some()
                || self.player_status.current_track.is_some());

        if self.queue.is_empty() && !has_autoplay_section {
            draw_m3_empty_state(
                ui,
                "Your queue is empty",
                "Play anything from For You, Discover, or Liked Songs — or tap Queue icon to add.",
                None,
                self.has_bold_font,
                &pal,
            );
            return;
        }

        let is_playing =
            self.player_status.playing && !self.player_status.paused && !self.is_resolving;
        let anim = self.library.animations_enabled;
        let mut op: Option<(usize, TrackRowAction)> = None;
        let mut ap_op: Option<(usize, TrackRowAction)> = None;
        let mut do_refresh_wave = false;
        let mut do_load_more_wave = false;
        let cur_active_id = self
            .pending_track
            .as_ref()
            .or(self.player_status.current_track.as_ref())
            .map(|t| t.id.clone());
        let q_clone = self.queue.clone();
        let ap_clone: Vec<Track> = self.autoplay_pool.iter().cloned().collect();

        ScrollArea::vertical()
            .id_salt("queue_results_scroll")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 4.0;
                for (idx, track) in q_clone.iter().enumerate() {
                    self.request_thumb(track, now);
                    let is_current = self.current_queue_index == Some(idx);
                    let is_fav = self.library.is_favorite(&track.id);
                    let alpha = self.thumb_alpha(&track.id, now);
                    if let Some(a) = draw_track_row(
                        ui,
                        track,
                        Some(idx),
                        self.thumbnails.get(&track.id),
                        alpha,
                        is_current,
                        is_current && is_playing,
                        is_fav,
                        self.download_state(&track.id),
                        true,
                        true,
                        false,
                        now,
                        self.has_bold_font,
                        &pal,
                        anim,
                    ) {
                        op = Some((idx, a));
                    }
                }

                if has_autoplay_section {
                    if !q_clone.is_empty() {
                        ui.add_space(14.0);
                    }
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new("RADIO · UP NEXT")
                                .font(FontId::monospace(12.5))
                                .color(pal.primary),
                        );
                        if self.is_fetching_autoplay {
                            ui.label(
                                RichText::new("Tuning radio...")
                                    .size(11.0)
                                    .color(pal.text_dim),
                            );
                        }
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if m3_button(ui, "Refresh Radio", M3BtnStyle::Tonal, 26.0, &pal) {
                                do_refresh_wave = true;
                            }
                        });
                    });
                    ui.add_space(6.0);

                    if ap_clone.is_empty() {
                        ui.label(
                            RichText::new(if self.is_fetching_autoplay {
                                "Finding similar tracks..."
                            } else {
                                "Radio is empty — click Refresh Radio."
                            })
                            .size(11.5)
                            .color(pal.text_dim),
                        );
                    } else {
                        for (idx, track) in ap_clone.iter().enumerate() {
                            self.request_thumb(track, now);
                            let is_current = cur_active_id.as_deref() == Some(track.id.as_str());
                            let is_fav = self.library.is_favorite(&track.id);
                            let alpha = self.thumb_alpha(&track.id, now);
                            if let Some(a) = draw_track_row(
                                ui,
                                track,
                                Some(idx),
                                self.thumbnails.get(&track.id),
                                alpha,
                                is_current,
                                is_current && is_playing,
                                is_fav,
                                self.download_state(&track.id),
                                true,
                                false,
                                true,
                                now,
                                self.has_bold_font,
                                &pal,
                                anim,
                            ) {
                                ap_op = Some((idx, a));
                            }
                        }
                    }

                    // [ LOAD MORE ] button at the bottom of RADIO · UP NEXT
                    ui.add_space(10.0);
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 8.0;
                        if self.is_fetching_autoplay {
                            let (sr, _) =
                                ui.allocate_exact_size(Vec2::splat(16.0), Sense::hover());
                            paint_spinner_arc(
                                ui.painter(),
                                sr.center(),
                                6.5,
                                now as f32 * 5.0,
                                pal.primary,
                            );
                            ui.label(
                                RichText::new("LOADING...")
                                    .font(FontId::monospace(10.0))
                                    .color(pal.on_surface_variant),
                            );
                        } else {
                            let (br, bresp) =
                                ui.allocate_exact_size(vec2(114.0, 28.0), Sense::click());
                            let bresp = bresp
                                .on_hover_cursor(CursorIcon::PointingHand)
                                .on_hover_text("Append more similar tracks to Radio queue");
                            let bp = ui.painter();
                            bp.rect_filled(
                                br,
                                CornerRadius::same(2),
                                if bresp.hovered() {
                                    pal.surface_highest
                                } else {
                                    pal.surface_container
                                },
                            );
                            bp.rect_stroke(
                                br,
                                CornerRadius::same(2),
                                Stroke::new(
                                    1.0_f32,
                                    if bresp.hovered() {
                                        pal.primary
                                    } else {
                                        HAIRLINE
                                    },
                                ),
                                StrokeKind::Inside,
                            );
                            bp.text(
                                br.center(),
                                Align2::CENTER_CENTER,
                                "[ LOAD MORE ]",
                                FontId::monospace(9.8),
                                if bresp.hovered() {
                                    pal.on_surface
                                } else {
                                    pal.on_surface_variant
                                },
                            );
                            if bresp.clicked() {
                                do_load_more_wave = true;
                            }
                        }
                    });
                    ui.add_space(8.0);
                }
            });

        if do_load_more_wave {
            self.load_more_radio();
        } else if do_refresh_wave {
            if let Some(seed) = self
                .pending_track
                .clone()
                .or_else(|| self.player_status.current_track.clone())
            {
                self.autoplay_pool.clear();
                self.ensure_autoplay_prefetched(&seed, true);
            }
        }

        if let Some((idx, a)) = op {
            match a {
                TrackRowAction::Play(_) => self.play_queue_index(idx),
                TrackRowAction::StartRadio(t) => self.start_radio_from_track(t),
                TrackRowAction::MoveUp => self.move_queue_item(idx, -1),
                TrackRowAction::MoveDown => self.move_queue_item(idx, 1),
                TrackRowAction::Remove => self.remove_from_queue(idx),
                TrackRowAction::ToggleFavorite(t) => self.toggle_favorite(t),
                TrackRowAction::Dislike(t) => self.dislike_track(t),
                TrackRowAction::AddToPlaylist(t) => self.picker_track = Some(t),
                TrackRowAction::Download(t) => self.queue_track_download(t),
                TrackRowAction::Enqueue(_) => {}
            }
        }

        if let Some((idx, a)) = ap_op {
            match a {
                TrackRowAction::Play(_) => {
                    if let Some(track) = self.autoplay_pool.remove(idx) {
                        let refill_seed = self
                            .autoplay_pool
                            .back()
                            .cloned()
                            .unwrap_or_else(|| track.clone());
                        self.start_track_checked_ex(track, None, true);
                        if self.autoplay_pool.len() < 3 {
                            self.ensure_autoplay_prefetched(&refill_seed, false);
                        }
                    }
                }
                TrackRowAction::Remove => {
                    let _ = self.autoplay_pool.remove(idx);
                }
                other => self.apply_track_action(other),
            }
        }
    }

    fn draw_favorites_view(&mut self, ui: &mut Ui, now: f64) {
        let pal = self.pal;
        let tracks = self.library.favorites.clone();
        let mut play_all = false;
        let mut shuffle_all = false;
        let mut enqueue_all = false;

        Frame::NONE
            .fill(pal.surface_container)
            .stroke(Stroke::new(1.0_f32, HAIRLINE))
            .corner_radius(CornerRadius::same(2))
            .inner_margin(Margin::same(16))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    let (box_rect, _) = ui.allocate_exact_size(Vec2::splat(56.0), Sense::hover());
                    let p = ui.painter();
                    p.rect_filled(box_rect, CornerRadius::same(16), pal.primary_container);
                    paint_heart(p, box_rect.center(), 13.0, true, pal.on_primary_container);
                    ui.add_space(12.0);

                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = 2.0;
                        ui.label(
                            RichText::new("Liked Songs")
                                .font(self.bold_font(22.0))
                                .color(pal.on_surface),
                        );
                        ui.label(
                            RichText::new(format!("{} saved tracks", tracks.len()))
                                .size(12.0)
                                .color(pal.on_surface_variant),
                        );
                    });

                    if !tracks.is_empty() {
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.spacing_mut().item_spacing.x = 6.0;
                            if m3_button(ui, "+ Queue", M3BtnStyle::Tonal, 32.0, &pal) {
                                enqueue_all = true;
                            }
                            if m3_button(ui, "Shuffle", M3BtnStyle::Tonal, 32.0, &pal) {
                                shuffle_all = true;
                            }
                            if m3_button(ui, "Play All", M3BtnStyle::Filled, 32.0, &pal) {
                                play_all = true;
                            }
                        });
                    }
                });
            });

        if play_all {
            self.play_list(tracks, false, now);
            return;
        } else if shuffle_all {
            self.play_list(tracks, true, now);
            return;
        } else if enqueue_all {
            self.enqueue_list(tracks);
            return;
        }

        ui.add_space(10.0);
        draw_library_search_bar(ui, &mut self.library_search, "Filter liked songs...", &pal);
        ui.add_space(8.0);

        let q_lc = self.library_search.trim().to_ascii_lowercase();
        let tracks: Vec<Track> = if q_lc.is_empty() {
            tracks
        } else {
            tracks
                .into_iter()
                .filter(|t| {
                    t.title.to_ascii_lowercase().contains(&q_lc)
                        || t.channel.to_ascii_lowercase().contains(&q_lc)
                })
                .collect()
        };

        if tracks.is_empty() {
            draw_m3_empty_state(
                ui,
                if q_lc.is_empty() { "No liked songs yet" } else { "No matching tracks" },
                if q_lc.is_empty() {
                    "Tap the heart icon on any track to save it here."
                } else {
                    "Try a different search query."
                },
                None,
                self.has_bold_font,
                &pal,
            );
            return;
        }

        let current_id = self
            .pending_track
            .as_ref()
            .or(self.player_status.current_track.as_ref())
            .map(|t| t.id.clone());
        let is_playing =
            self.player_status.playing && !self.player_status.paused && !self.is_resolving;
        let anim = self.library.animations_enabled;

        let mut picked: Option<(usize, TrackRowAction)> = None;
        ScrollArea::vertical()
            .id_salt("favorites_scroll")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 4.0;
                for (idx, track) in tracks.iter().enumerate() {
                    self.request_thumb(track, now);
                    let is_current = current_id.as_deref() == Some(track.id.as_str());
                    let alpha = self.thumb_alpha(&track.id, now);
                    if let Some(a) = draw_track_row(
                        ui,
                        track,
                        Some(idx),
                        self.thumbnails.get(&track.id),
                        alpha,
                        is_current,
                        is_current && is_playing,
                        true,
                        self.download_state(&track.id),
                        false,
                        false,
                        false,
                        now,
                        self.has_bold_font,
                        &pal,
                        anim,
                    ) {
                        picked = Some((idx, a));
                    }
                }
            });

        if let Some((idx, a)) = picked {
            match a {
                TrackRowAction::Play(_) => self.play_from_context(tracks, idx, "Liked Songs"),
                other => self.apply_track_action(other),
            }
        }
    }

    fn draw_downloads_view(&mut self, ui: &mut Ui, now: f64) {
        let pal = self.pal;
        let mut tracks = self.library.downloads.clone();
        tracks.extend(self.local_tracks.iter().cloned());
        let mut play_all = false;
        let mut shuffle_all = false;
        let mut enqueue_all = false;
        let mut open_folder = false;
        let mut refresh_folder = false;

        Frame::NONE
            .fill(pal.surface_container)
            .stroke(Stroke::new(1.0_f32, HAIRLINE))
            .corner_radius(CornerRadius::same(2))
            .inner_margin(Margin::same(16))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    let (box_rect, _) = ui.allocate_exact_size(Vec2::splat(56.0), Sense::hover());
                    let p = ui.painter();
                    p.rect_filled(box_rect, CornerRadius::same(16), pal.success_container);
                    paint_download_icon(p, box_rect.center(), 12.5, pal.success);
                    ui.add_space(12.0);

                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = 2.0;
                        ui.label(
                            RichText::new("Downloads")
                                .font(self.bold_font(22.0))
                                .color(pal.on_surface),
                        );
                        let size_str = format_bytes(self.downloads_total_bytes);
                        ui.label(
                            RichText::new(format!("{} tracks · {size_str} offline", tracks.len()))
                                .size(12.0)
                                .color(pal.on_surface_variant),
                        );
                    });

                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        if m3_button(ui, "Refresh", M3BtnStyle::Tonal, 30.0, &pal) {
                            refresh_folder = true;
                        }
                        if m3_button(ui, "Open Folder", M3BtnStyle::Tonal, 30.0, &pal) {
                            open_folder = true;
                        }
                        if !tracks.is_empty() {
                            if m3_button(ui, "+ Queue", M3BtnStyle::Tonal, 30.0, &pal) {
                                enqueue_all = true;
                            }
                            if m3_button(ui, "Shuffle", M3BtnStyle::Tonal, 30.0, &pal) {
                                shuffle_all = true;
                            }
                            if m3_button(ui, "Play All", M3BtnStyle::Filled, 30.0, &pal) {
                                play_all = true;
                            }
                        }
                    });
                });
            });

        if open_folder {
            let dir = storage::downloads_dir();
            let _ = std::process::Command::new("explorer.exe").arg(dir).spawn();
        }
        if refresh_folder {
            self.refresh_local_downloads();
            self.status_text = format!("{} offline tracks", self.downloaded_ids.len());
            return;
        }
        if play_all {
            self.play_list(tracks, false, now);
            return;
        } else if shuffle_all {
            self.play_list(tracks, true, now);
            return;
        } else if enqueue_all {
            self.enqueue_list(tracks);
            return;
        }

        let has_active_dl = self.active_download.is_some() || !self.download_queue.is_empty();
        let mut cancel_active_clicked = false;
        let mut remove_queued_id: Option<String> = None;
        let mut clear_dl_queue_clicked = false;

        if let Some((active_track, prog)) = &self.active_download {
            let pct = (*prog * 100.0).round().clamp(0.0, 100.0) as u32;
            let cancelling = self.active_dl_cancelling;
            ui.add_space(10.0);
            Frame::NONE
                .fill(pal.surface_container)
                .stroke(Stroke::new(
                    1.0_f32,
                    if cancelling { pal.primary } else { HAIRLINE },
                ))
                .corner_radius(CornerRadius::same(2))
                .inner_margin(Margin::symmetric(14, 11))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 8.0;
                        ui.label(
                            RichText::new(if cancelling {
                                "● CANCELLING"
                            } else {
                                "● DOWNLOADING"
                            })
                            .font(FontId::monospace(9.8))
                            .color(pal.primary),
                        );
                        ui.label(
                            RichText::new(truncate_text(&active_track.title, 42))
                                .size(12.2)
                                .color(pal.on_surface),
                        );
                        if !active_track.channel.is_empty() {
                            ui.label(
                                RichText::new(format!(
                                    "· {}",
                                    truncate_text(&active_track.channel, 24)
                                ))
                                .size(11.0)
                                .color(pal.text_dim),
                            );
                        }
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.spacing_mut().item_spacing.x = 8.0;
                            let (btn_r, btn_resp) = ui.allocate_exact_size(
                                vec2(84.0, 22.0),
                                if cancelling {
                                    Sense::hover()
                                } else {
                                    Sense::click()
                                },
                            );
                            let btn_resp = if cancelling {
                                btn_resp
                            } else {
                                btn_resp
                                    .on_hover_cursor(CursorIcon::PointingHand)
                                    .on_hover_text("Cancel download and clean up temporary files")
                            };
                            let bp = ui.painter();
                            bp.rect_filled(
                                btn_r,
                                CornerRadius::same(2),
                                if btn_resp.hovered() && !cancelling {
                                    pal.surface_highest
                                } else {
                                    OLED_BLACK
                                },
                            );
                            bp.rect_stroke(
                                btn_r,
                                CornerRadius::same(2),
                                Stroke::new(
                                    1.0_f32,
                                    if btn_resp.hovered() && !cancelling {
                                        pal.primary
                                    } else {
                                        HAIRLINE_ACTIVE
                                    },
                                ),
                                StrokeKind::Inside,
                            );
                            bp.text(
                                btn_r.center(),
                                Align2::CENTER_CENTER,
                                if cancelling { "STOPPING" } else { "[ × CANCEL ]" },
                                FontId::monospace(9.2),
                                if cancelling {
                                    pal.text_dim
                                } else if btn_resp.hovered() {
                                    pal.primary
                                } else {
                                    pal.on_surface
                                },
                            );
                            if !cancelling && btn_resp.clicked() {
                                cancel_active_clicked = true;
                            }

                            ui.label(
                                RichText::new(format!("{pct:02}%"))
                                    .font(FontId::monospace(10.5))
                                    .color(pal.primary),
                            );
                        });
                    });
                    ui.add_space(8.0);
                    let bar_w = ui.available_width().max(80.0);
                    let (bar_r, _) = ui.allocate_exact_size(vec2(bar_w, 3.0), Sense::hover());
                    let p = ui.painter();
                    p.rect_filled(bar_r, CornerRadius::ZERO, HAIRLINE);
                    let fill_w = (bar_w * prog.clamp(0.0, 1.0)).max(if *prog > 0.0 { 2.0 } else { 0.0 });
                    if fill_w > 0.0 {
                        p.rect_filled(
                            Rect::from_min_size(bar_r.min, vec2(fill_w, bar_r.height())),
                            CornerRadius::ZERO,
                            pal.primary,
                        );
                    }
                });
        }

        if !self.download_queue.is_empty() {
            let q_len = self.download_queue.len();
            ui.add_space(8.0);
            Frame::NONE
                .fill(Color32::from_rgb(10, 10, 12))
                .stroke(Stroke::new(1.0_f32, HAIRLINE))
                .corner_radius(CornerRadius::same(2))
                .inner_margin(Margin::symmetric(14, 10))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(format!("DOWNLOAD QUEUE · {q_len}"))
                                .font(FontId::monospace(9.8))
                                .color(pal.on_surface_variant),
                        );
                        if q_len > 1 {
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                let (clr_r, clr_resp) =
                                    ui.allocate_exact_size(vec2(54.0, 20.0), Sense::click());
                                let clr_resp = clr_resp
                                    .on_hover_cursor(CursorIcon::PointingHand)
                                    .on_hover_text("Clear queued downloads");
                                let cp = ui.painter();
                                cp.rect_filled(
                                    clr_r,
                                    CornerRadius::same(2),
                                    if clr_resp.hovered() {
                                        pal.surface_highest
                                    } else {
                                        OLED_BLACK
                                    },
                                );
                                cp.rect_stroke(
                                    clr_r,
                                    CornerRadius::same(2),
                                    Stroke::new(
                                        1.0_f32,
                                        if clr_resp.hovered() {
                                            pal.primary
                                        } else {
                                            HAIRLINE
                                        },
                                    ),
                                    StrokeKind::Inside,
                                );
                                cp.text(
                                    clr_r.center(),
                                    Align2::CENTER_CENTER,
                                    "CLEAR",
                                    FontId::monospace(9.0),
                                    if clr_resp.hovered() {
                                        pal.primary
                                    } else {
                                        pal.on_surface_variant
                                    },
                                );
                                if clr_resp.clicked() {
                                    clear_dl_queue_clicked = true;
                                }
                            });
                        }
                    });
                    ui.add_space(6.0);
                    for (qi, qtrack) in self.download_queue.iter().enumerate() {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 8.0;
                            ui.label(
                                RichText::new(format!("Q{:02}", qi + 1))
                                    .font(FontId::monospace(10.0))
                                    .color(pal.text_dim),
                            );
                            ui.label(
                                RichText::new(truncate_text(&qtrack.title, 46))
                                    .size(11.8)
                                    .color(pal.on_surface),
                            );
                            if !qtrack.channel.is_empty() {
                                ui.label(
                                    RichText::new(format!(
                                        "· {}",
                                        truncate_text(&qtrack.channel, 24)
                                    ))
                                    .size(10.8)
                                    .color(pal.text_dim),
                                );
                            }
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                let (xr, xresp) =
                                    ui.allocate_exact_size(vec2(22.0, 20.0), Sense::click());
                                let xresp = xresp
                                    .on_hover_cursor(CursorIcon::PointingHand)
                                    .on_hover_text("Remove from download queue");
                                paint_x(
                                    ui.painter(),
                                    xr.center(),
                                    4.5,
                                    if xresp.hovered() {
                                        pal.primary
                                    } else {
                                        pal.on_surface_variant
                                    },
                                );
                                if xresp.clicked() {
                                    remove_queued_id = Some(qtrack.id.clone());
                                }
                            });
                        });
                    }
                });
        }

        if cancel_active_clicked {
            self.cancel_active_download();
        }
        if clear_dl_queue_clicked {
            self.clear_download_queue();
        } else if let Some(rid) = remove_queued_id {
            self.remove_from_download_queue(&rid);
        }

        ui.add_space(12.0);

        if tracks.is_empty() && !has_active_dl {
            draw_m3_empty_state(
                ui,
                "No offline downloads yet",
                "Click the download arrow on any track or drop MP3/FLAC/OGG files into the folder.",
                None,
                self.has_bold_font,
                &pal,
            );
            return;
        }

        let current_id = self
            .pending_track
            .as_ref()
            .or(self.player_status.current_track.as_ref())
            .map(|t| t.id.clone());
        let is_playing =
            self.player_status.playing && !self.player_status.paused && !self.is_resolving;
        let anim = self.library.animations_enabled;

        let mut op: Option<(usize, Track, TrackRowAction)> = None;
        draw_library_search_bar(ui, &mut self.library_search, "Filter downloads...", &pal);
        ui.add_space(8.0);
        let q_lc = self.library_search.trim().to_ascii_lowercase();
        let filtered_dl: Vec<Track> = if q_lc.is_empty() {
            tracks.clone()
        } else {
            tracks
                .iter()
                .filter(|t| {
                    t.title.to_ascii_lowercase().contains(&q_lc)
                        || t.channel.to_ascii_lowercase().contains(&q_lc)
                })
                .cloned()
                .collect()
        };
        let tracks = filtered_dl;
        ScrollArea::vertical()
            .id_salt("downloads_scroll")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 4.0;
                for (idx, track) in tracks.iter().enumerate() {
                    self.request_thumb(track, now);
                    let is_current = current_id.as_deref() == Some(track.id.as_str());
                    let is_fav = self.library.is_favorite(&track.id);
                    let alpha = self.thumb_alpha(&track.id, now);
                    if let Some(a) = draw_track_row(
                        ui,
                        track,
                        Some(idx),
                        self.thumbnails.get(&track.id),
                        alpha,
                        is_current,
                        is_current && is_playing,
                        is_fav,
                        self.download_state(&track.id),
                        true,
                        false,
                        false,
                        now,
                        self.has_bold_font,
                        &pal,
                        anim,
                    ) {
                        op = Some((idx, track.clone(), a));
                    }
                }
            });

        if let Some((idx, track, a)) = op {
            match a {
                TrackRowAction::Play(_) => self.play_from_context(tracks, idx, "Downloads"),
                TrackRowAction::Remove => {
                    self.pending_delete = Some(ConfirmDelete::DownloadedTrack {
                        id: track.id,
                        title: track.title,
                    });
                }
                other => self.apply_track_action(other),
            }
        }
    }

    fn draw_profiles_hub_view(&mut self, ui: &mut Ui, now: f64) {
        let pal = self.pal;
        if self.opened_remote_playlist.is_some() {
            self.draw_search_view(ui, now);
            return;
        }
        if self.opened_profile.is_some() {
            self.draw_opened_profile_view(ui, now);
            return;
        }

        let subs = self.library.subscribed_profiles.clone();
        Frame::NONE
            .fill(pal.surface_container)
            .stroke(Stroke::new(1.0_f32, HAIRLINE))
            .corner_radius(CornerRadius::same(2))
            .inner_margin(Margin::same(16))
            .show(ui, |ui| {
                ui.set_width(ui.available_width().max(200.0));
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("Subscribed Profiles")
                            .font(self.bold_font(22.0))
                            .color(pal.on_surface),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if m3_button(ui, "Find Profiles", M3BtnStyle::Tonal, 30.0, &pal) {
                            self.discover_mode = DiscoverMode::Profiles;
                            self.set_nav(NavView::Search, now);
                            self.focus_search_next = true;
                        }
                    });
                });
                ui.add_space(2.0);
                ui.label(
                    RichText::new(format!("{} subscribed channels & artists", subs.len()))
                        .size(12.0)
                        .color(pal.on_surface_variant),
                );
            });

        ui.add_space(10.0);
        draw_library_search_bar(ui, &mut self.library_search, "Filter subscribed profiles...", &pal);
        ui.add_space(8.0);

        let q_lc = self.library_search.trim().to_ascii_lowercase();
        let subs: Vec<ProfileSearchResult> = if q_lc.is_empty() {
            subs
        } else {
            subs.into_iter()
                .filter(|p| {
                    p.name.to_ascii_lowercase().contains(&q_lc)
                        || p.subtitle
                            .as_deref()
                            .is_some_and(|s| s.to_ascii_lowercase().contains(&q_lc))
                })
                .collect()
        };

        if subs.is_empty() {
            draw_m3_empty_state(
                ui,
                if q_lc.is_empty() { "No subscriptions yet" } else { "No matching profiles" },
                if q_lc.is_empty() {
                    "Search YouTube or SoundCloud profiles in Discover -> PROFILES and subscribe."
                } else {
                    "Try a different search query."
                },
                None,
                self.has_bold_font,
                &pal,
            );
            return;
        }

        self.draw_profile_list(ui, "subscribed_profiles_scroll", &subs, now);
    }

    fn draw_profile_list(
        &mut self,
        ui: &mut Ui,
        scroll_id: &str,
        profiles: &[ProfileSearchResult],
        now: f64,
    ) {
        let pal = self.pal;
        let mut open_clicked: Option<ProfileSearchResult> = None;
        let mut toggle_sub: Option<ProfileSearchResult> = None;

        ScrollArea::vertical()
            .id_salt(scroll_id)
            .max_height(ui.available_height().max(120.0))
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 4.0;
                for (idx, prof) in profiles.iter().enumerate() {
                    let thumb_key = format!("prof_{}", prof.id);
                    if let Some(a_url) = prof.avatar_url.as_deref() {
                        if !a_url.is_empty() {
                            if self.thumbnails.get(&thumb_key).is_some() {
                                self.thumb_appear.entry(thumb_key.clone()).or_insert(now);
                            } else {
                                self.thumbnails.request(&thumb_key, a_url);
                            }
                        }
                    }

                    let is_sub = self.library.is_subscribed(&prof.id, &prof.url);
                    let row_w = ui.available_width();
                    let (row_rect, row_resp) =
                        ui.allocate_exact_size(vec2(row_w, 64.0), Sense::click());
                    if !ui.is_rect_visible(row_rect) {
                        continue;
                    }
                    let row_resp = row_resp.on_hover_cursor(CursorIcon::PointingHand);
                    let hov = row_resp.hovered();

                    let p = ui.painter();
                    p.rect_filled(
                        row_rect,
                        CornerRadius::same(2),
                        if hov {
                            pal.surface_highest
                        } else {
                            Color32::TRANSPARENT
                        },
                    );
                    if hov {
                        p.rect_filled(
                            Rect::from_min_size(
                                row_rect.left_top(),
                                vec2(2.0, row_rect.height()),
                            ),
                            CornerRadius::ZERO,
                            pal.primary,
                        );
                    }
                    p.line_segment(
                        [row_rect.left_bottom(), row_rect.right_bottom()],
                        Stroke::new(1.0_f32, Color32::from_rgb(18, 18, 18)),
                    );

                    p.text(
                        pos2(row_rect.left() + 18.0, row_rect.center().y),
                        Align2::CENTER_CENTER,
                        format!("{:02}", idx + 1),
                        FontId::monospace(10.0),
                        if hov { pal.primary } else { pal.text_dim },
                    );

                    let art_rect = Rect::from_min_size(
                        pos2(row_rect.left() + 38.0, row_rect.center().y - 24.0),
                        Vec2::splat(48.0),
                    );
                    let alpha = self.thumb_alpha(&thumb_key, now);
                    draw_thumbnail(
                        ui,
                        art_rect,
                        self.thumbnails.get(&thumb_key),
                        0.0,
                        alpha,
                        false,
                        false,
                        false,
                        now,
                        &pal,
                    );
                    ui.painter().rect_stroke(
                        art_rect,
                        CornerRadius::ZERO,
                        Stroke::new(1.0_f32, if hov { HAIRLINE_ACTIVE } else { HAIRLINE }),
                        StrokeKind::Inside,
                    );

                    // Right side: [ SUBSCRIBE ] / [ SUBSCRIBED ] button + [YT]/[SC] source badge
                    let sub_w = if is_sub { 104.0 } else { 96.0 };
                    let sub_r = Rect::from_min_size(
                        pos2(row_rect.right() - 12.0 - sub_w, row_rect.center().y - 13.0),
                        vec2(sub_w, 26.0),
                    );
                    let sub_resp = ui
                        .interact(
                            sub_r,
                            Id::new(("prof_sub_btn", scroll_id, idx, &prof.id)),
                            Sense::click(),
                        )
                        .on_hover_cursor(CursorIcon::PointingHand);
                    let sp = ui.painter();
                    sp.rect_filled(
                        sub_r,
                        CornerRadius::same(2),
                        if is_sub {
                            pal.primary
                        } else if sub_resp.hovered() {
                            pal.surface_highest
                        } else {
                            OLED_BLACK
                        },
                    );
                    sp.rect_stroke(
                        sub_r,
                        CornerRadius::same(2),
                        Stroke::new(
                            1.0_f32,
                            if is_sub || sub_resp.hovered() {
                                pal.primary
                            } else {
                                HAIRLINE_ACTIVE
                            },
                        ),
                        StrokeKind::Inside,
                    );
                    sp.text(
                        sub_r.center(),
                        Align2::CENTER_CENTER,
                        if is_sub { "✓ SUBSCRIBED" } else { "+ SUBSCRIBE" },
                        FontId::monospace(9.0),
                        if is_sub {
                            pal.on_primary
                        } else {
                            pal.on_surface
                        },
                    );

                    let src_badge = match prof.source {
                        MediaSource::YouTube => "[YT]",
                        MediaSource::SoundCloud => "[SC]",
                    };
                    let badge_w = 40.0;
                    let badge_r = Rect::from_min_size(
                        pos2(sub_r.left() - 8.0 - badge_w, row_rect.center().y - 10.0),
                        vec2(badge_w, 20.0),
                    );
                    let bp = ui.painter();
                    bp.rect_filled(badge_r, CornerRadius::same(2), OLED_BLACK);
                    bp.rect_stroke(
                        badge_r,
                        CornerRadius::same(2),
                        Stroke::new(1.0_f32, HAIRLINE),
                        StrokeKind::Inside,
                    );
                    bp.text(
                        badge_r.center(),
                        Align2::CENTER_CENTER,
                        src_badge,
                        FontId::monospace(9.2),
                        pal.primary,
                    );

                    let text_left = art_rect.right() + 12.0;
                    let text_w = (badge_r.left() - 10.0 - text_left).max(60.0);
                    let text_rect = Rect::from_min_size(
                        pos2(text_left, row_rect.top() + 11.0),
                        vec2(text_w, 42.0),
                    );
                    let mut text_ui = ui.new_child(
                        egui::UiBuilder::new()
                            .max_rect(text_rect)
                            .layout(Layout::top_down(Align::LEFT)),
                    );
                    text_ui.set_clip_rect(text_rect.intersect(ui.clip_rect()));
                    text_ui.spacing_mut().item_spacing.y = 2.0;
                    text_ui.add(
                        egui::Label::new(
                            RichText::new(&prof.name)
                                .font(self.bold_font(13.5))
                                .color(pal.on_surface),
                        )
                        .truncate()
                        .selectable(false),
                    );
                    let sub_lbl = prof
                        .subtitle
                        .as_deref()
                        .filter(|s| !s.is_empty())
                        .unwrap_or(match prof.source {
                            MediaSource::YouTube => "YouTube Channel",
                            MediaSource::SoundCloud => "SoundCloud Artist",
                        });
                    text_ui.add(
                        egui::Label::new(
                            RichText::new(sub_lbl)
                                .size(11.0)
                                .color(pal.on_surface_variant),
                        )
                        .truncate()
                        .selectable(false),
                    );

                    if sub_resp.clicked() {
                        toggle_sub = Some(prof.clone());
                    } else if row_resp.clicked() {
                        open_clicked = Some(prof.clone());
                    }
                }
            });

        if let Some(p) = toggle_sub {
            let now_sub = self.library.toggle_subscription(p.clone());
            self.save_lib();
            self.status_text = if now_sub {
                format!("Subscribed: {}", truncate_text(&p.name, 22))
            } else {
                format!("Unsubscribed: {}", truncate_text(&p.name, 22))
            };
        } else if let Some(p) = open_clicked {
            self.open_profile(p);
        }
    }

    fn draw_opened_profile_view(&mut self, ui: &mut Ui, now: f64) {
        let pal = self.pal;
        let anim = self.library.animations_enabled;
        let Some(opened) = self.opened_profile.clone() else {
            return;
        };

        let mut go_back = false;
        let mut click_sub = false;
        let mut click_radio = false;
        let mut click_copy = false;
        let mut switch_tab: Option<ProfileSubTab> = None;
        let mut retry_load = false;

        let thumb_key = format!("prof_{}", opened.meta.id);
        if let Some(a_url) = opened.meta.avatar_url.as_deref() {
            if !a_url.is_empty() {
                if self.thumbnails.get(&thumb_key).is_some() {
                    self.thumb_appear.entry(thumb_key.clone()).or_insert(now);
                } else {
                    self.thumbnails.request(&thumb_key, a_url);
                }
            }
        }
        let is_sub = self
            .library
            .is_subscribed(&opened.meta.id, &opened.meta.url);
        let src_tag = match opened.meta.source {
            MediaSource::YouTube => "[YT · PROFILE]",
            MediaSource::SoundCloud => "[SC · PROFILE]",
        };

        Frame::NONE
            .fill(pal.surface_container)
            .stroke(Stroke::new(1.0_f32, HAIRLINE))
            .corner_radius(CornerRadius::same(2))
            .inner_margin(Margin::same(16))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 12.0;
                    if m3_button(ui, "← BACK", M3BtnStyle::Tonal, 30.0, &pal) {
                        go_back = true;
                    }
                    let (art_r, _) = ui.allocate_exact_size(Vec2::splat(56.0), Sense::hover());
                    let alpha = self.thumb_alpha(&thumb_key, now);
                    draw_thumbnail(
                        ui,
                        art_r,
                        self.thumbnails.get(&thumb_key),
                        0.0,
                        alpha,
                        false,
                        false,
                        false,
                        now,
                        &pal,
                    );
                    ui.painter().rect_stroke(
                        art_r,
                        CornerRadius::ZERO,
                        Stroke::new(1.0_f32, HAIRLINE),
                        StrokeKind::Inside,
                    );
                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = 3.0;
                        ui.label(
                            RichText::new(truncate_text(&opened.meta.name, 42))
                                .font(self.bold_font(19.0))
                                .color(pal.on_surface),
                        );
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 8.0;
                            ui.label(
                                RichText::new(src_tag)
                                    .font(FontId::monospace(9.5))
                                    .color(pal.primary),
                            );
                            if let Some(sub) = opened.meta.subtitle.as_deref() {
                                if !sub.is_empty() {
                                    ui.label(
                                        RichText::new(sub)
                                            .font(FontId::monospace(10.0))
                                            .color(pal.on_surface_variant),
                                    );
                                }
                            }
                        });
                    });
                });

                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    let sub_lbl = if is_sub { "✓ SUBSCRIBED" } else { "+ SUBSCRIBE" };
                    let sub_style = if is_sub {
                        M3BtnStyle::Filled
                    } else {
                        M3BtnStyle::Tonal
                    };
                    if m3_button(ui, sub_lbl, sub_style, 30.0, &pal) {
                        click_sub = true;
                    }
                    if !opened.tracks.is_empty()
                        && m3_button(ui, "Radio", M3BtnStyle::Tonal, 30.0, &pal)
                    {
                        click_radio = true;
                    }
                    if !opened.meta.url.trim().is_empty()
                        && m3_button(ui, "Copy Link", M3BtnStyle::Tonal, 30.0, &pal)
                    {
                        click_copy = true;
                    }

                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        let pl_lbl = format!("PLAYLISTS ({})", opened.playlists.len());
                        let tr_lbl = format!("TRACKS ({})", opened.tracks.len());
                        if m3_button(
                            ui,
                            &pl_lbl,
                            if opened.sub_tab == ProfileSubTab::Playlists {
                                M3BtnStyle::Filled
                            } else {
                                M3BtnStyle::Tonal
                            },
                            28.0,
                            &pal,
                        ) {
                            switch_tab = Some(ProfileSubTab::Playlists);
                        }
                        if m3_button(
                            ui,
                            &tr_lbl,
                            if opened.sub_tab == ProfileSubTab::Tracks {
                                M3BtnStyle::Filled
                            } else {
                                M3BtnStyle::Tonal
                            },
                            28.0,
                            &pal,
                        ) {
                            switch_tab = Some(ProfileSubTab::Tracks);
                        }
                    });
                });
            });

        if go_back {
            self.opened_profile = None;
            return;
        }
        if click_sub {
            let now_sub = self.library.toggle_subscription(opened.meta.clone());
            self.save_lib();
            self.status_text = if now_sub {
                format!("Subscribed: {}", truncate_text(&opened.meta.name, 22))
            } else {
                format!("Unsubscribed: {}", truncate_text(&opened.meta.name, 22))
            };
        }
        if click_copy {
            ui.ctx().copy_text(opened.meta.url.clone());
            self.status_text = "Profile link copied".to_string();
        }
        if click_radio {
            if let Some(first) = opened.tracks.first().cloned() {
                self.start_radio_from_track(first);
            }
        }
        if let Some(t) = switch_tab {
            if let Some(op) = &mut self.opened_profile {
                op.sub_tab = t;
            }
        }

        ui.add_space(12.0);

        if opened.loading {
            Frame::NONE
                .fill(pal.surface_container)
                .stroke(Stroke::new(1.0_f32, HAIRLINE))
                .corner_radius(CornerRadius::same(2))
                .inner_margin(Margin::same(20))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 10.0;
                        let (sr, _) = ui.allocate_exact_size(Vec2::splat(20.0), Sense::hover());
                        paint_spinner_arc(
                            ui.painter(),
                            sr.center(),
                            8.0,
                            now as f32 * 5.0,
                            pal.primary,
                        );
                        ui.label(
                            RichText::new("LOADING PROFILE TRACKS & PLAYLISTS...")
                                .font(FontId::monospace(11.0))
                                .color(pal.on_surface_variant),
                        );
                    });
                });
            return;
        }

        if let Some(err) = &opened.error {
            Frame::NONE
                .fill(pal.surface_container)
                .stroke(Stroke::new(1.0_f32, pal.primary))
                .corner_radius(CornerRadius::same(2))
                .inner_margin(Margin::same(16))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(format!("Profile error: {err}"))
                                .size(12.0)
                                .color(pal.on_surface),
                        );
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if m3_button(ui, "Retry", M3BtnStyle::Tonal, 28.0, &pal) {
                                retry_load = true;
                            }
                        });
                    });
                });
            if retry_load {
                self.open_profile(opened.meta);
            }
            return;
        }

        match opened.sub_tab {
            ProfileSubTab::Tracks => {
                if opened.tracks.is_empty() {
                    draw_m3_empty_state(
                        ui,
                        "No tracks found",
                        "Try switching to the Playlists tab.",
                        None,
                        self.has_bold_font,
                        &pal,
                    );
                    return;
                }
                let current_id = self
                    .pending_track
                    .as_ref()
                    .or(self.player_status.current_track.as_ref())
                    .map(|t| t.id.clone());
                let is_playing = self.player_status.playing && !self.player_status.paused;
                let tracks = opened.tracks.clone();
                let mut picked: Option<(usize, TrackRowAction)> = None;

                ScrollArea::vertical()
                    .id_salt("opened_profile_tracks_scroll")
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        ui.spacing_mut().item_spacing.y = 4.0;
                        for (idx, track) in tracks.iter().enumerate() {
                            self.request_thumb(track, now);
                            let is_current = current_id.as_deref() == Some(track.id.as_str());
                            let is_fav = self.library.is_favorite(&track.id);
                            let alpha = self.thumb_alpha(&track.id, now);
                            if let Some(a) = draw_track_row(
                                ui,
                                track,
                                Some(idx),
                                self.thumbnails.get(&track.id),
                                alpha,
                                is_current,
                                is_current && is_playing && !self.is_resolving,
                                is_fav,
                                self.download_state(&track.id),
                                false,
                                false,
                                true,
                                now,
                                self.has_bold_font,
                                &pal,
                                anim,
                            ) {
                                picked = Some((idx, a));
                            }
                        }
                    });

                if let Some((idx, a)) = picked {
                    match a {
                        TrackRowAction::Play(_) => {
                            let label = format!("PROFILE // {}", opened.meta.name);
                            self.play_from_context(tracks, idx, &label);
                        }
                        other => self.apply_track_action(other),
                    }
                }
            }
            ProfileSubTab::Playlists => {
                if opened.playlists.is_empty() {
                    draw_m3_empty_state(
                        ui,
                        "No public playlists",
                        "This profile has no public playlists or albums.",
                        None,
                        self.has_bold_font,
                        &pal,
                    );
                    return;
                }
                let playlists = opened.playlists.clone();
                let mut open_pl: Option<PlaylistSearchResult> = None;
                ScrollArea::vertical()
                    .id_salt("opened_profile_playlists_scroll")
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        ui.spacing_mut().item_spacing.y = 4.0;
                        for (idx, pl) in playlists.iter().enumerate() {
                            let pl_key = format!("pl_{}", pl.id);
                            if let Some(u) = pl.thumbnail_url.as_deref() {
                                if !u.is_empty() {
                                    if self.thumbnails.get(&pl_key).is_some() {
                                        self.thumb_appear.entry(pl_key.clone()).or_insert(now);
                                    } else {
                                        self.thumbnails.request(&pl_key, u);
                                    }
                                }
                            }
                            let row_w = ui.available_width();
                            let (row_rect, row_resp) =
                                ui.allocate_exact_size(vec2(row_w, 60.0), Sense::click());
                            if !ui.is_rect_visible(row_rect) {
                                continue;
                            }
                            let row_resp = row_resp.on_hover_cursor(CursorIcon::PointingHand);
                            let hov = row_resp.hovered();
                            let p = ui.painter();
                            p.rect_filled(
                                row_rect,
                                CornerRadius::same(2),
                                if hov {
                                    pal.surface_highest
                                } else {
                                    Color32::TRANSPARENT
                                },
                            );
                            p.line_segment(
                                [row_rect.left_bottom(), row_rect.right_bottom()],
                                Stroke::new(1.0_f32, Color32::from_rgb(18, 18, 18)),
                            );
                            p.text(
                                pos2(row_rect.left() + 18.0, row_rect.center().y),
                                Align2::CENTER_CENTER,
                                format!("P{:02}", idx + 1),
                                FontId::monospace(10.0),
                                if hov { pal.primary } else { pal.text_dim },
                            );
                            let art_r = Rect::from_min_size(
                                pos2(row_rect.left() + 38.0, row_rect.center().y - 22.0),
                                Vec2::splat(44.0),
                            );
                            let alpha = self.thumb_alpha(&pl_key, now);
                            draw_thumbnail(
                                ui,
                                art_r,
                                self.thumbnails.get(&pl_key),
                                0.0,
                                alpha,
                                false,
                                false,
                                false,
                                now,
                                &pal,
                            );
                            let p = ui.painter();
                            let cnt_txt = pl
                                .track_count
                                .map(|c| format!("{c} TRK"))
                                .unwrap_or_else(|| "PLAYLIST".to_string());
                            p.text(
                                pos2(row_rect.right() - 14.0, row_rect.center().y),
                                Align2::RIGHT_CENTER,
                                cnt_txt,
                                FontId::monospace(9.5),
                                pal.text_dim,
                            );
                            p.text(
                                pos2(art_r.right() + 12.0, row_rect.center().y),
                                Align2::LEFT_CENTER,
                                truncate_text(&pl.title, 48),
                                self.bold_font(13.0),
                                pal.on_surface,
                            );
                            if row_resp.clicked() {
                                open_pl = Some(pl.clone());
                            }
                        }
                    });
                if let Some(pl) = open_pl {
                    self.open_remote_playlist(pl);
                }
            }
        }
    }

    fn draw_playlists_hub_view(&mut self, ui: &mut Ui, now: f64) {
        let pal = self.pal;
        let anim = self.library.animations_enabled;
        let pl_count = self.library.playlists.len();

        glass_card_frame(20, Margin::same(16), &pal).show(ui, |ui| {
            ui.horizontal(|ui| {
                let (box_rect, _) = ui.allocate_exact_size(Vec2::splat(52.0), Sense::hover());
                let p = ui.painter();
                p.rect_filled(box_rect, CornerRadius::same(16), pal.primary_container);
                paint_playlists_icon(p, box_rect.center(), 12.0, pal.on_primary_container);
                ui.add_space(12.0);
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 2.0;
                    ui.label(
                        RichText::new("PLAYLISTS")
                            .font(FontId::monospace(18.0))
                            .color(pal.on_surface),
                    );
                    ui.label(
                        RichText::new(format!("{:02} PLAYLISTS", pl_count))
                            .font(FontId::monospace(11.0))
                            .color(pal.on_surface_variant),
                    );
                });
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if m3_button(ui, "+ New Playlist", M3BtnStyle::Filled, 34.0, &pal) {
                        self.creating_playlist = !self.creating_playlist;
                        if self.creating_playlist {
                            self.focus_new_playlist = true;
                        }
                    }
                });
            });
        });

        if self.creating_playlist {
            ui.add_space(10.0);
            glass_card_frame(16, Margin::symmetric(14, 10), &pal).show(ui, |ui| {
                ui.horizontal(|ui| {
                    let resp = ui.add(
                        TextEdit::singleline(&mut self.new_playlist_name)
                            .frame(false)
                            .font(FontId::proportional(13.0))
                            .hint_text("Enter new playlist name...")
                            .desired_width((ui.available_width() - 150.0).max(120.0)),
                    );
                    if self.focus_new_playlist {
                        resp.request_focus();
                        self.focus_new_playlist = false;
                    }
                    let enter = resp.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
                    let mut create_now = enter;
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        if m3_button(ui, "Cancel", M3BtnStyle::Text, 28.0, &pal) {
                            self.creating_playlist = false;
                            self.new_playlist_name.clear();
                        }
                        if m3_button(ui, "Create", M3BtnStyle::Filled, 28.0, &pal) {
                            create_now = true;
                        }
                    });
                    if create_now {
                        let name = self.new_playlist_name.trim().to_string();
                        if self.library.add_playlist(name) {
                            let idx = self.library.playlists.len() - 1;
                            self.new_playlist_name.clear();
                            self.creating_playlist = false;
                            self.save_lib();
                            self.status_text = "Playlist created".to_string();
                            self.set_nav(NavView::Playlist(idx), now);
                        } else {
                            self.creating_playlist = false;
                        }
                    } else if ui.input(|i| i.key_pressed(Key::Escape)) {
                        self.creating_playlist = false;
                        self.new_playlist_name.clear();
                    }
                });
            });
        }

        ui.add_space(10.0);
        draw_library_search_bar(ui, &mut self.library_search, "Filter playlists...", &pal);
        ui.add_space(10.0);

        if self.library.playlists.is_empty() {
            if draw_m3_empty_state(
                ui,
                "No playlists yet",
                "Create a playlist to group your favorite tracks or save a For You mix.",
                Some("+ New Playlist"),
                self.has_bold_font,
                &pal,
            ) {
                self.creating_playlist = true;
                self.focus_new_playlist = true;
            }
            return;
        }

        let q_lc = self.library_search.trim().to_ascii_lowercase();
        let playlists: Vec<(usize, crate::models::Playlist)> = self
            .library
            .playlists
            .iter()
            .cloned()
            .enumerate()
            .filter(|(_, p)| {
                q_lc.is_empty() || p.name.to_ascii_lowercase().contains(&q_lc)
            })
            .collect();
        if playlists.is_empty() {
            draw_m3_empty_state(
                ui,
                "No matching playlists",
                "Try a different search query.",
                None,
                self.has_bold_font,
                &pal,
            );
            return;
        }
        let mut open_idx: Option<usize> = None;
        let mut play_tracks: Option<Vec<Track>> = None;

        ScrollArea::vertical()
            .id_salt("playlists_hub_scroll")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                let avail_w = ui.available_width();
                let cols = ((avail_w / 230.0).floor() as usize).clamp(2, 6);
                let gap = 14.0;
                let card_w = ((avail_w - gap * (cols as f32 - 1.0)) / cols as f32)
                    .clamp(150.0, 240.0);

                for chunk_start in (0..playlists.len()).step_by(cols) {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = gap;
                        for col_i in 0..cols {
                            if let Some((idx, pl)) = playlists.get(chunk_start + col_i) {
                                let idx = *idx;
                                for t in pl.tracks.iter().take(4) {
                                    self.request_thumb(t, now);
                                }
                                let alphas: Vec<f32> = pl
                                    .tracks
                                    .iter()
                                    .take(4)
                                    .map(|t| self.thumb_alpha(&t.id, now))
                                    .collect();
                                let fake_mix = ForYouMix {
                                    id: format!("pl_{idx}"),
                                    title: pl.name.clone(),
                                    subtitle: "Local playlist".to_string(),
                                    tag: "PLAYLIST".to_string(),
                                    accent_rgb: [
                                        pal.primary.r(),
                                        pal.primary.g(),
                                        pal.primary.b(),
                                    ],
                                    tracks: pl.tracks.clone(),
                                };
                                let (clicked_open, clicked_play) = draw_mix_card(
                                    ui,
                                    1000 + idx,
                                    card_w,
                                    &fake_mix,
                                    &self.thumbnails,
                                    &alphas,
                                    self.has_bold_font,
                                    &pal,
                                    anim,
                                );
                                if clicked_play && !pl.tracks.is_empty() {
                                    play_tracks = Some(pl.tracks.clone());
                                } else if clicked_open {
                                    open_idx = Some(idx);
                                }
                            }
                        }
                    });
                    ui.add_space(gap);
                }
            });

        if let Some(tracks) = play_tracks {
            self.play_list(tracks, false, now);
        } else if let Some(idx) = open_idx {
            self.set_nav(NavView::Playlist(idx), now);
        }
    }

    fn draw_playlist_view(&mut self, ui: &mut Ui, pl_idx: usize, now: f64) {
        let pal = self.pal;
        let (pl_name, tracks) = {
            let Some(pl) = self.library.playlists.get(pl_idx) else {
                return;
            };
            (pl.name.clone(), pl.tracks.clone())
        };

        let mut go_back = false;
        let mut play_all = false;
        let mut shuffle_all = false;
        let mut enqueue_all = false;
        let mut delete_pl = false;

        ui.horizontal(|ui| {
            if m3_button(ui, "← Playlists", M3BtnStyle::Tonal, 28.0, &pal) {
                go_back = true;
            }
        });
        if go_back {
            self.set_nav(NavView::Playlists, now);
            return;
        }
        ui.add_space(8.0);

        glass_card_frame(20, Margin::same(16), &pal).show(ui, |ui| {
                ui.horizontal(|ui| {
                    let (box_rect, _) = ui.allocate_exact_size(Vec2::splat(56.0), Sense::hover());
                    let p = ui.painter();
                    p.rect_filled(box_rect, CornerRadius::same(16), pal.secondary_container);
                    paint_music_note(p, box_rect.center(), 12.5, pal.on_secondary_container);
                    ui.add_space(12.0);

                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = 2.0;
                        ui.label(
                            RichText::new(&pl_name)
                                .font(self.bold_font(22.0))
                                .color(pal.on_surface),
                        );
                        ui.label(
                            RichText::new(format!("Playlist · {} tracks", tracks.len()))
                                .size(12.0)
                                .color(pal.on_surface_variant),
                        );
                    });

                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        if m3_button(ui, "Delete", M3BtnStyle::ErrorTonal, 32.0, &pal) {
                            delete_pl = true;
                        }
                        if !tracks.is_empty() {
                            if m3_button(ui, "+ Queue", M3BtnStyle::Tonal, 32.0, &pal) {
                                enqueue_all = true;
                            }
                            if m3_button(ui, "Shuffle", M3BtnStyle::Tonal, 32.0, &pal) {
                                shuffle_all = true;
                            }
                            if m3_button(ui, "Play All", M3BtnStyle::Filled, 32.0, &pal) {
                                play_all = true;
                            }
                        }
                    });
                });
            });

        if delete_pl {
            self.pending_delete = Some(ConfirmDelete::Playlist {
                index: pl_idx,
                name: pl_name,
            });
            return;
        }
        if play_all {
            self.play_list(tracks, false, now);
            return;
        } else if shuffle_all {
            self.play_list(tracks, true, now);
            return;
        } else if enqueue_all {
            self.enqueue_list(tracks);
            return;
        }

        ui.add_space(10.0);
        draw_library_search_bar(ui, &mut self.library_search, "Filter tracks in playlist...", &pal);
        ui.add_space(8.0);

        let q_lc = self.library_search.trim().to_ascii_lowercase();
        let filtered: Vec<(usize, Track)> = tracks
            .iter()
            .cloned()
            .enumerate()
            .filter(|(_, t)| {
                q_lc.is_empty()
                    || t.title.to_ascii_lowercase().contains(&q_lc)
                    || t.channel.to_ascii_lowercase().contains(&q_lc)
            })
            .collect();

        if filtered.is_empty() {
            draw_m3_empty_state(
                ui,
                if q_lc.is_empty() { "This playlist is empty" } else { "No matching tracks" },
                if q_lc.is_empty() {
                    "Tap the + icon on any track to add it here."
                } else {
                    "Try a different search query."
                },
                None,
                self.has_bold_font,
                &pal,
            );
            return;
        }

        let current_id = self
            .pending_track
            .as_ref()
            .or(self.player_status.current_track.as_ref())
            .map(|t| t.id.clone());
        let is_playing =
            self.player_status.playing && !self.player_status.paused && !self.is_resolving;
        let anim = self.library.animations_enabled;

        let mut op: Option<(usize, usize, TrackRowAction)> = None;
        ScrollArea::vertical()
            .id_salt(("playlist_scroll", pl_idx))
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 4.0;
                for (vis_idx, (orig_idx, track)) in filtered.iter().enumerate() {
                    self.request_thumb(track, now);
                    let is_current = current_id.as_deref() == Some(track.id.as_str());
                    let is_fav = self.library.is_favorite(&track.id);
                    let alpha = self.thumb_alpha(&track.id, now);
                    if let Some(a) = draw_track_row(
                        ui,
                        track,
                        Some(vis_idx),
                        self.thumbnails.get(&track.id),
                        alpha,
                        is_current,
                        is_current && is_playing,
                        is_fav,
                        self.download_state(&track.id),
                        true,
                        false,
                        false,
                        now,
                        self.has_bold_font,
                        &pal,
                        anim,
                    ) {
                        op = Some((*orig_idx, vis_idx, a));
                    }
                }
            });

        if let Some((orig_idx, _vis_idx, a)) = op {
            match a {
                TrackRowAction::Play(_) => self.play_from_context(tracks, orig_idx, &pl_name),
                TrackRowAction::Remove => {
                    self.library.remove_track_from_playlist(pl_idx, orig_idx);
                    self.save_lib();
                }
                other => self.apply_track_action(other),
            }
        }
    }

    fn draw_fx_drawer(&mut self, ctx: &egui::Context) {
        if self.fx_drawer_t <= 0.002 && !self.fx_drawer_open {
            return;
        }
        let pal = self.pal;
        let anim = self.library.animations_enabled;
        let screen = ctx.screen_rect();
        let drawer_w = 360.0_f32.min(screen.width() - 28.0);
        let drawer_h = 342.0_f32.min(screen.height() - 120.0);
        let bottom_margin = if self.np_t > 0.5 {
            16.0
        } else {
            DOCK_HEIGHT + 12.0
        };
        let target_x = screen.right() - drawer_w - 14.0;
        let x_off = (1.0 - self.fx_drawer_t.clamp(0.0, 1.0)) * (drawer_w + 28.0);
        let pos = pos2(
            target_x + x_off,
            (screen.bottom() - bottom_margin - drawer_h).max(screen.top() + 14.0),
        );

        let mut fx = self.audio_fx.clone();
        let mut fx_changed = false;
        let mut close_now = false;

        let area_resp = egui::Area::new(Id::new("audio_fx_slide_drawer"))
            .order(egui::Order::Foreground)
            .fixed_pos(pos)
            .show(ctx, |ui| {
                ui.set_clip_rect(screen);
                let (box_rect, _) =
                    ui.allocate_exact_size(vec2(drawer_w, drawer_h), Sense::hover());
                let bp = ui.painter();
                // 100% solid opaque #08080A hardware drawer panel
                bp.rect_filled(box_rect, CornerRadius::same(2), Color32::from_rgb(8, 8, 10));
                bp.rect_stroke(
                    box_rect,
                    CornerRadius::same(2),
                    Stroke::new(1.0_f32, Color32::from_rgb(36, 36, 36)),
                    StrokeKind::Inside,
                );
                paint_corner_brackets(bp, box_rect, 6.0, Color32::from_rgb(68, 68, 68));

                let inner = box_rect.shrink(16.0);
                let mut ui = ui.new_child(
                    egui::UiBuilder::new()
                        .max_rect(inner)
                        .layout(Layout::top_down(Align::LEFT)),
                );
                ui.spacing_mut().item_spacing.y = 10.0;

                // Header: ● AUDIO FX | RESET | ×
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(if fx.is_active() {
                            format!("● AUDIO FX // {}", fx.label())
                        } else {
                            "AUDIO FX".to_string()
                        })
                        .font(FontId::monospace(12.0))
                        .color(if fx.is_active() {
                            pal.primary
                        } else {
                            pal.on_surface
                        }),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        if icon_button(
                            ui,
                            vec2(24.0, 24.0),
                            "Close (Esc)",
                            &pal,
                            anim,
                            |p, r, hov| {
                                paint_x(
                                    p,
                                    r.center(),
                                    4.4,
                                    if hov {
                                        pal.on_surface
                                    } else {
                                        pal.on_surface_variant
                                    },
                                );
                            },
                        )
                        .clicked()
                        {
                            close_now = true;
                        }
                        if fx.is_active()
                            && m3_button(ui, "RESET", M3BtnStyle::Tonal, 22.0, &pal)
                        {
                            fx = AudioFxConfig::normal();
                            fx_changed = true;
                        }
                    });
                });

                let (sep, _) =
                    ui.allocate_exact_size(vec2(inner.width(), 1.0), Sense::hover());
                ui.painter().rect_filled(sep, CornerRadius::ZERO, HAIRLINE);

                // Preset Hardware Buttons
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = vec2(6.0, 6.0);
                    for (preset, lbl) in [
                        (AudioFxPreset::Normal, "NORMAL"),
                        (AudioFxPreset::SlowedReverb, "SLOWED + REVERB"),
                        (AudioFxPreset::Nightcore, "NIGHTCORE"),
                        (AudioFxPreset::BassBoost, "BASS BOOST"),
                        (AudioFxPreset::LoFi, "LO-FI"),
                    ] {
                        let active = fx.preset == preset;
                        let bw = lbl.len() as f32 * 6.5 + 22.0;
                        let (pr, presp) =
                            ui.allocate_exact_size(vec2(bw, 26.0), Sense::click());
                        let presp = presp.on_hover_cursor(CursorIcon::PointingHand);
                        let pp = ui.painter();
                        pp.rect_filled(
                            pr,
                            CornerRadius::same(2),
                            if active || presp.hovered() {
                                pal.surface_highest
                            } else {
                                pal.surface_container
                            },
                        );
                        pp.rect_stroke(
                            pr,
                            CornerRadius::same(2),
                            Stroke::new(
                                1.0_f32,
                                if active { pal.on_surface } else { HAIRLINE },
                            ),
                            StrokeKind::Inside,
                        );
                        if active {
                            pp.circle_filled(
                                pos2(pr.left() + 7.5, pr.center().y),
                                2.3,
                                pal.primary,
                            );
                        }
                        pp.text(
                            pos2(
                                pr.center().x + if active { 3.0 } else { 0.0 },
                                pr.center().y,
                            ),
                            Align2::CENTER_CENTER,
                            lbl,
                            FontId::monospace(9.5),
                            if active || presp.hovered() {
                                pal.on_surface
                            } else {
                                pal.on_surface_variant
                            },
                        );
                        if presp.clicked() {
                            fx = AudioFxConfig::from_preset(preset);
                            fx_changed = true;
                        }
                    }
                });

                // Live Manual Controls
                let sw = inner.width();
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("SPEED")
                            .font(FontId::monospace(10.5))
                            .color(pal.on_surface),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        if (fx.speed - 1.0).abs() > 0.01
                            && m3_button(ui, "1.00X", M3BtnStyle::Tonal, 20.0, &pal)
                        {
                            fx.speed = 1.0;
                            fx.preset = AudioFxPreset::Custom;
                            fx_changed = true;
                        }
                        ui.label(
                            RichText::new(format!("{:.2}x", fx.speed))
                                .font(FontId::monospace(10.5))
                                .color(if (fx.speed - 1.0).abs() > 0.01 {
                                    pal.primary
                                } else {
                                    pal.on_surface_variant
                                }),
                        );
                    });
                });
                let sp_frac = ((fx.speed - 0.65) / 0.85) as f32;
                if let Some((nf, _, _)) = m3_slider(
                    &mut ui,
                    "fx_drawer_speed",
                    sw,
                    16.0,
                    sp_frac.clamp(0.0, 1.0),
                    true,
                    None,
                    false,
                    true,
                    &pal,
                    anim,
                ) {
                    let spd = (0.65 + nf as f64 * 0.85).clamp(0.65, 1.50);
                    let snapped = (spd * 100.0).round() / 100.0;
                    if (snapped - fx.speed).abs() > 0.005 {
                        fx.speed = snapped;
                        fx.preset = AudioFxPreset::Custom;
                        fx_changed = true;
                    }
                }

                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("SUB BASS")
                            .font(FontId::monospace(10.5))
                            .color(pal.on_surface),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.label(
                            RichText::new(format!("+{:.1} dB", fx.bass_db))
                                .font(FontId::monospace(10.5))
                                .color(if fx.bass_db > 0.2 {
                                    pal.primary
                                } else {
                                    pal.on_surface_variant
                                }),
                        );
                    });
                });
                if let Some((nf, _, _)) = m3_slider(
                    &mut ui,
                    "fx_drawer_bass",
                    sw,
                    16.0,
                    (fx.bass_db / 10.0).clamp(0.0, 1.0),
                    true,
                    None,
                    false,
                    true,
                    &pal,
                    anim,
                ) {
                    let db = ((nf * 10.0) * 2.0).round() * 0.5;
                    if (db - fx.bass_db).abs() > 0.05 {
                        fx.bass_db = db.clamp(0.0, 10.0);
                        fx.preset = AudioFxPreset::Custom;
                        fx_changed = true;
                    }
                }

                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("TAPE PITCH")
                            .font(FontId::monospace(10.5))
                            .color(pal.on_surface),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if m3_switch(ui, "fx_drawer_tape", fx.tape_pitch, &pal) {
                            fx.tape_pitch = !fx.tape_pitch;
                            fx.preset = AudioFxPreset::Custom;
                            fx_changed = true;
                        }
                    });
                });
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("REVERB")
                            .font(FontId::monospace(10.5))
                            .color(pal.on_surface),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if m3_switch(ui, "fx_drawer_reverb", fx.reverb, &pal) {
                            fx.reverb = !fx.reverb;
                            fx.preset = AudioFxPreset::Custom;
                            fx_changed = true;
                        }
                    });
                });
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("LO-FI FILTER")
                            .font(FontId::monospace(10.5))
                            .color(pal.on_surface),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if m3_switch(ui, "fx_drawer_lofi", fx.lofi_filter, &pal) {
                            fx.lofi_filter = !fx.lofi_filter;
                            fx.preset = AudioFxPreset::Custom;
                            fx_changed = true;
                        }
                    });
                });
            });

        // Click outside drawer smoothly collapses it (unless user just clicked an [FX] toggle button)
        if self.fx_drawer_open && !self.fx_toggle_clicked_this_frame && ctx.input(|i| i.pointer.any_click()) {
            if let Some(cp) = ctx.input(|i| i.pointer.interact_pos()) {
                if !area_resp.response.rect.contains(cp) {
                    close_now = true;
                }
            }
        }

        if fx_changed {
            self.apply_audio_fx(fx);
        }
        if close_now {
            self.fx_drawer_open = false;
            self.last_frame_instant = Instant::now();
        }
    }

    fn draw_playlist_picker(&mut self, ctx: &egui::Context) {
        let Some(track) = self.picker_track.clone() else {
            return;
        };
        let pal = self.pal;

        let screen = ctx.screen_rect();
        egui::Area::new(Id::new("picker_backdrop"))
            .order(egui::Order::Middle)
            .fixed_pos(screen.min)
            .show(ctx, |ui| {
                let (r, _) = ui.allocate_exact_size(screen.size(), Sense::click());
                ui.painter().rect_filled(
                    r,
                    CornerRadius::ZERO,
                    Color32::from_rgba_unmultiplied(0, 0, 0, 145),
                );
            });

        let mut open = true;
        let mut close_now = false;
        let mut add_to_idx: Option<usize> = None;
        let mut create_and_add = false;

        egui::Window::new("Add to Playlist")
            .open(&mut open)
            .order(egui::Order::Foreground)
            .collapsible(false)
            .resizable(false)
            .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
            .fixed_size(vec2(336.0, 268.0))
            .frame(
                Frame::NONE
                    .fill(pal.surface_container)
                    .stroke(Stroke::new(1.0_f32, HAIRLINE_ACTIVE))
                    .corner_radius(CornerRadius::same(2))
                    .inner_margin(Margin::same(22)),
            )
            .show(ctx, |ui| {
                ui.add(
                    egui::Label::new(
                        RichText::new(&track.title)
                            .size(12.5)
                            .color(pal.on_surface_variant),
                    )
                    .truncate(),
                );
                ui.add_space(10.0);

                if self.library.playlists.is_empty() {
                    ui.label(
                        RichText::new("No playlists yet. Create one below.")
                            .size(12.0)
                            .color(pal.text_dim),
                    );
                } else {
                    ScrollArea::vertical().max_height(132.0).show(ui, |ui| {
                        ui.spacing_mut().item_spacing.y = 4.0;
                        for (idx, pl) in self.library.playlists.iter().enumerate() {
                            let already = pl.tracks.iter().any(|t| t.id == track.id);
                            let label = if already {
                                format!("{}  (added)", pl.name)
                            } else {
                                pl.name.clone()
                            };
                            let btn = Button::new(RichText::new(label).size(12.5).color(
                                if already {
                                    pal.text_dim
                                } else {
                                    pal.on_surface
                                },
                            ))
                            .fill(pal.surface_container)
                            .stroke(Stroke::NONE)
                            .corner_radius(CornerRadius::same(14))
                            .min_size(vec2(ui.available_width(), 32.0));
                            if ui.add_enabled(!already, btn).clicked() {
                                add_to_idx = Some(idx);
                            }
                        }
                    });
                }

                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    let resp = ui.add_sized(
                        [(ui.available_width() - 78.0).max(90.0), 30.0],
                        TextEdit::singleline(&mut self.picker_new_playlist)
                            .hint_text("New playlist name..."),
                    );
                    let enter = resp.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
                    if m3_button(ui, "Create", M3BtnStyle::Filled, 30.0, &pal) || enter {
                        create_and_add = true;
                    }
                });

                ui.add_space(8.0);
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if m3_button(ui, "Close", M3BtnStyle::Text, 28.0, &pal) {
                        close_now = true;
                    }
                });
            });

        if let Some(idx) = add_to_idx {
            if self.library.add_track_to_playlist(idx, track.clone()) {
                let name = self.library.playlists[idx].name.clone();
                self.save_lib();
                self.status_text = format!("Added to \"{name}\"");
            }
            close_now = true;
        }

        if create_and_add {
            let name = self.picker_new_playlist.trim().to_string();
            if self.library.add_playlist(name.clone()) {
                let idx = self.library.playlists.len() - 1;
                self.library.add_track_to_playlist(idx, track);
                self.picker_new_playlist.clear();
                self.save_lib();
                self.status_text = format!("Added to \"{name}\"");
                close_now = true;
            }
        }

        if !open || close_now {
            self.picker_track = None;
            self.picker_new_playlist.clear();
        }
    }

    fn draw_confirm_delete(&mut self, ctx: &egui::Context) {
        let Some(action) = self.pending_delete.clone() else {
            return;
        };
        let pal = self.pal;

        if ctx.input(|i| i.key_pressed(Key::Escape)) {
            self.pending_delete = None;
            return;
        }

        let screen = ctx.screen_rect();
        egui::Area::new(Id::new("confirm_delete_backdrop"))
            .order(egui::Order::Middle)
            .fixed_pos(screen.min)
            .show(ctx, |ui| {
                let (r, _) = ui.allocate_exact_size(screen.size(), Sense::click());
                ui.painter().rect_filled(
                    r,
                    CornerRadius::ZERO,
                    Color32::from_rgba_unmultiplied(0, 0, 0, 150),
                );
            });

        let (title, body, confirm_label) = match &action {
            ConfirmDelete::DownloadedTrack { title, .. } => (
                "Delete download?",
                format!(
                    "Remove \"{}\" from disk?\nYou can re-download it anytime.",
                    truncate_text(title, 48)
                ),
                "Delete",
            ),
            ConfirmDelete::Playlist { name, .. } => (
                "Delete playlist?",
                format!(
                    "Delete playlist \"{}\"?\nThis cannot be undone.",
                    truncate_text(name, 48)
                ),
                "Delete",
            ),
            ConfirmDelete::ClearQueue { count } => (
                "Clear queue?",
                format!("Remove all {count} tracks from the queue?"),
                "Clear",
            ),
        };

        let mut confirmed = false;
        let mut cancelled = false;
        let mut open = true;

        egui::Window::new(title)
            .id(Id::new("confirm_delete_modal"))
            .open(&mut open)
            .order(egui::Order::Foreground)
            .collapsible(false)
            .resizable(false)
            .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
            .fixed_size(vec2(344.0, 0.0))
            .frame(
                Frame::NONE
                    .fill(pal.surface_container)
                    .stroke(Stroke::new(1.0_f32, HAIRLINE_ACTIVE))
                    .corner_radius(CornerRadius::same(2))
                    .inner_margin(Margin::same(22)),
            )
            .show(ctx, |ui| {
                ui.add(
                    egui::Label::new(
                        RichText::new(&body)
                            .size(13.0)
                            .color(pal.on_surface_variant),
                    )
                    .wrap(),
                );
                ui.add_space(18.0);
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 8.0;
                    if m3_button(ui, confirm_label, M3BtnStyle::ErrorTonal, 34.0, &pal) {
                        confirmed = true;
                    }
                    if m3_button(ui, "Cancel", M3BtnStyle::Text, 34.0, &pal) {
                        cancelled = true;
                    }
                });
            });

        if confirmed {
            self.pending_delete = None;
            match action {
                ConfirmDelete::DownloadedTrack { id, .. } => self.delete_downloaded_track(&id),
                ConfirmDelete::Playlist { index, name } => {
                    if index < self.library.playlists.len()
                        && self.library.playlists[index].name == name
                    {
                        self.library.remove_playlist(index);
                        self.nav_view = NavView::Playlists;
                        self.save_lib();
                        self.status_text = format!("Deleted \"{name}\"");
                    }
                }
                ConfirmDelete::ClearQueue { .. } => self.clear_queue(),
            }
        } else if cancelled || !open {
            self.pending_delete = None;
        }
    }

    fn apply_track_action(&mut self, action: TrackRowAction) {
        match action {
            TrackRowAction::Play(t) => self.play_track_now(t),
            TrackRowAction::StartRadio(t) => self.start_radio_from_track(t),
            TrackRowAction::Enqueue(t) => self.enqueue_track(t),
            TrackRowAction::ToggleFavorite(t) => self.toggle_favorite(t),
            TrackRowAction::Dislike(t) => self.dislike_track(t),
            TrackRowAction::AddToPlaylist(t) => self.picker_track = Some(t),
            TrackRowAction::Download(t) => self.queue_track_download(t),
            TrackRowAction::MoveUp | TrackRowAction::MoveDown | TrackRowAction::Remove => {}
        }
    }
}

impl eframe::App for KuroApp {
    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        OLED_BLACK.to_normalized_gamma_f32()
    }

    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        let now = ctx.input(|i| i.time);

        if ctx.input(|i| i.viewport().close_requested()) {
            if self.volume_dirty {
                self.save_lib();
                self.volume_dirty = false;
            }
            self.wifi_sync_server = None;
            self.wifi_sync_rx = None;
            self.hide_embed_host();
            self.mpv.shutdown();
        }

        // Drag-and-drop library.json anywhere onto Kuro window for instant merge
        let dropped_files = ctx.input(|i| i.raw.dropped_files.clone());
        if !dropped_files.is_empty() {
            for df in dropped_files {
                if let Some(path) = df.path {
                    let is_json = path
                        .extension()
                        .and_then(|e| e.to_str())
                        .is_some_and(|e| e.eq_ignore_ascii_case("json"));
                    if is_json {
                        match storage::import_library_file(
                            &path,
                            &mut self.library,
                            self.sync_replace_mode,
                        ) {
                            Ok(msg) => {
                                self.save_lib();
                                self.refresh_local_downloads();
                                self.sync_notice = Some(msg.clone());
                                self.status_text = msg;
                                self.error_text = None;
                            }
                            Err(err) => {
                                self.error_text = Some(format!("Library import failed: {err}"));
                            }
                        }
                    }
                }
            }
        }

        let minimized = ctx.input(|i| i.viewport().minimized.unwrap_or(false));
        let focused = ctx.input(|i| i.viewport().focused.unwrap_or(true));

        // Hard CPU/GPU sleep while minimized: pause WASAPI FFT, skip ALL UI/bg drawing, keep EOF/downloads alive at 600ms
        if minimized {
            self.visualizer.set_active(false);
            self.poll_background_tasks(ctx, now);
            self.poll_player();
            self.update_smooth_fade(now);
            self.last_frame_instant = Instant::now();
            ctx.request_repaint_after(Duration::from_millis(600));
            return;
        }

        self.fx_toggle_clicked_this_frame = false;
        self.update_theme_morph(ctx);
        let ui_anim_moving = self.update_ui_animations(now);
        self.handle_shortcuts(ctx);
        self.poll_background_tasks(ctx, now);
        self.poll_player();
        self.update_smooth_fade(now);
        self.update_visualizer(now);

        if self.np_t < 0.998 {
            self.draw_player_dock(ctx, now);
            self.draw_sidebar(ctx, now);
            self.draw_top_header(ctx, now);
            self.draw_main_content(ctx, now);
        }
        if self.np_t > 0.002 || self.now_playing_open {
            self.hide_embed_host();
            self.draw_fullscreen_now_playing(ctx, now);
        }
        self.draw_fx_drawer(ctx);
        self.draw_playlist_picker(ctx);
        self.draw_confirm_delete(ctx);

        // Clean drop overlay when dragging a library.json file over Kuro
        if ctx.input(|i| !i.raw.hovered_files.is_empty()) {
            let screen = ctx.screen_rect();
            egui::Area::new(Id::new("library_drop_overlay"))
                .order(egui::Order::Foreground)
                .fixed_pos(screen.min)
                .show(ctx, |ui| {
                    let p = ui.painter();
                    p.rect_filled(screen, CornerRadius::ZERO, Color32::from_black_alpha(180));
                    let box_r = Rect::from_center_size(screen.center(), vec2(340.0, 96.0));
                    p.rect_filled(box_r, CornerRadius::same(2), OLED_BLACK);
                    p.rect_stroke(
                        box_r,
                        CornerRadius::same(2),
                        Stroke::new(1.0_f32, self.pal.primary),
                        StrokeKind::Inside,
                    );
                    p.text(
                        pos2(box_r.center().x, box_r.center().y - 10.0),
                        Align2::CENTER_CENTER,
                        "DROP LIBRARY.JSON",
                        FontId::monospace(14.0),
                        self.pal.on_surface,
                    );
                    p.text(
                        pos2(box_r.center().x, box_r.center().y + 14.0),
                        Align2::CENTER_CENTER,
                        "Merges likes, playlists & taste profile cleanly",
                        FontId::proportional(11.5),
                        self.pal.on_surface_variant,
                    );
                });
        }

        // Re-check post-interaction animation targets so clicks/Esc NEVER wait 300ms before frame 1!
        let np_goal = if self.now_playing_open { 1.0 } else { 0.0 };
        let fx_goal = if self.fx_drawer_open { 1.0 } else { 0.0 };
        let anim_pending = self.library.animations_enabled
            && ((self.np_anim_p - np_goal).abs() > 0.001
                || (self.np_t - np_goal).abs() > 0.002
                || (self.fx_drawer_p - fx_goal).abs() > 0.001
                || (self.fx_drawer_t - fx_goal).abs() > 0.002
                || self.view_anim_p < 0.999);

        let thumb_fading = self.library.animations_enabled
            && self.thumb_appear.values().any(|&t0| (now - t0) < 0.25);
        let vis_settling = self.library.visualizer_enabled
            && (self.vis_peaks.iter().any(|&p| p > 0.01) || self.bg_bass > 0.005);

        if self.pal_morphing || ui_anim_moving || anim_pending || thumb_fading {
            ctx.request_repaint();
        } else {
            let playing_now = self.player_status.playing && !self.player_status.paused;
            let has_bg_work = self.is_searching
                || self.is_searching_playlists
                || self
                    .opened_remote_playlist
                    .as_ref()
                    .is_some_and(|p| p.loading || p.loading_more)
                || self.play_context_loading_more
                || self.is_loading_more
                || self.is_resolving
                || self.is_downloading
                || self.deno_installing
                || self.is_fetching_for_you
                || self.for_you_loading_more
                || self.active_download.is_some()
                || self.is_fetching_autoplay
                || self.play_autoplay_when_ready
                || self.fade_in_start.is_some()
                || self.player_status.buffering;

            let delay_ms = if has_bg_work {
                if focused {
                    60
                } else {
                    140
                }
            } else if playing_now || vis_settling {
                if !self.library.visualizer_enabled {
                    500
                } else if !focused {
                    120
                } else if self.library.eco_mode {
                    66
                } else {
                    33
                }
            } else if focused {
                300
            } else {
                500
            };
            ctx.request_repaint_after(Duration::from_millis(delay_ms));
        }
    }
}

// ---- Reusable Material You Widgets ----

#[allow(clippy::too_many_arguments)]
fn draw_track_row(
    ui: &mut Ui,
    track: &Track,
    index: Option<usize>,
    thumb: Option<&egui::TextureHandle>,
    thumb_alpha: f32,
    is_current: bool,
    is_playing: bool,
    is_favorite: bool,
    dl_state: TrackDownloadState,
    removable: bool,
    reorderable: bool,
    show_dislike: bool,
    now: f64,
    has_bold_font: bool,
    pal: &M3Palette,
    anim: bool,
) -> Option<TrackRowAction> {
    let mut action = None;
    let row_h = 58.0;
    let row_w = ui.available_width();
    let (row_rect, row_resp) = ui.allocate_exact_size(vec2(row_w, row_h), Sense::hover());
    let hovered = ui.rect_contains_pointer(row_rect);

    let hover_t = if anim {
        ui.ctx()
            .animate_bool_with_time(row_resp.id.with("row_hov"), hovered, 0.14)
    } else if hovered {
        1.0
    } else {
        0.0
    };
    let bg = if is_current {
        pal.active_row
    } else if hover_t > 0.01 {
        lerp_c(Color32::TRANSPARENT, pal.surface_highest, hover_t)
    } else {
        Color32::TRANSPARENT
    };
    ui.painter().rect_filled(row_rect, CornerRadius::same(2), bg);
    if is_current {
        ui.painter().rect_filled(
            Rect::from_min_size(row_rect.left_top(), vec2(2.0, row_rect.height())),
            CornerRadius::ZERO,
            pal.primary,
        );
    }
    ui.painter().line_segment(
        [
            pos2(row_rect.left(), row_rect.bottom()),
            pos2(row_rect.right(), row_rect.bottom()),
        ],
        Stroke::new(1.0_f32, Color32::from_rgb(18, 18, 18)),
    );

    let base_right = if reorderable {
        255.0
    } else if removable {
        213.0
    } else {
        215.0
    };
    let right_controls_w = base_right + if show_dislike { 29.0 } else { 0.0 };
    let play_rect = Rect::from_min_max(
        row_rect.min,
        pos2(
            (row_rect.right() - right_controls_w).max(row_rect.left() + 140.0),
            row_rect.bottom(),
        ),
    );
    let play_resp = ui
        .interact(
            play_rect,
            row_resp.id.with(("play_hit", &track.id, index)),
            Sense::click(),
        )
        .on_hover_cursor(CursorIcon::PointingHand);
    if play_resp.clicked() {
        action = Some(TrackRowAction::Play(track.clone()));
    }

    let mut x = row_rect.left() + 12.0;
    if let Some(idx) = index {
        let idx_rect = Rect::from_min_size(pos2(x, row_rect.top()), vec2(24.0, row_h));
        if is_playing {
            paint_equalizer(ui.painter(), idx_rect.center(), 10.5, now as f32, pal.primary);
        } else {
            ui.painter().text(
                idx_rect.center(),
                Align2::CENTER_CENTER,
                format!("{:02}", idx + 1),
                FontId::monospace(11.0),
                if is_current { pal.primary } else { pal.text_dim },
            );
        }
        x += 30.0;
    }

    let art_size = 44.0;
    let art_rect = Rect::from_min_size(
        pos2(x, row_rect.center().y - art_size * 0.5),
        Vec2::splat(art_size),
    );
    draw_thumbnail(
        ui,
        art_rect,
        thumb,
        0.0,
        thumb_alpha,
        hovered && !is_playing,
        is_current,
        is_playing,
        now,
        pal,
    );
    ui.painter().rect_stroke(
        art_rect,
        CornerRadius::ZERO,
        Stroke::new(1.0_f32, HAIRLINE),
        StrokeKind::Inside,
    );
    x += art_size + 12.0;

    let text_rect = Rect::from_min_max(
        pos2(x, row_rect.top() + 9.0),
        pos2(
            (play_rect.right() - 8.0).max(x + 40.0),
            row_rect.bottom() - 9.0,
        ),
    );
    let mut text_ui = ui.new_child(egui::UiBuilder::new().max_rect(text_rect));
    text_ui.vertical(|ui| {
        ui.spacing_mut().item_spacing.y = 3.0;
        let title_font = if has_bold_font && is_current {
            FontId::new(13.0, FontFamily::Name("semibold".into()))
        } else {
            FontId::proportional(13.0)
        };
        ui.add(
            egui::Label::new(
                RichText::new(&track.title)
                    .font(title_font)
                    .color(if is_current {
                        pal.primary
                    } else {
                        pal.on_surface
                    }),
            )
            .truncate()
            .selectable(false),
        );
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 5.0;
            draw_source_badge_for_track(ui, track, pal);
            let ch = if track.channel.is_empty() {
                match track.effective_source() {
                    MediaSource::YouTube => "YouTube",
                    MediaSource::SoundCloud => "SoundCloud",
                }
            } else {
                track.channel.as_str()
            };
            ui.add(
                egui::Label::new(
                    RichText::new(ch)
                        .size(11.5)
                        .color(pal.on_surface_variant),
                )
                .truncate()
                .selectable(false),
            );
        });
    });

    let ctrl_rect = Rect::from_min_max(
        pos2(play_rect.right(), row_rect.top()),
        pos2(row_rect.right() - 10.0, row_rect.bottom()),
    );
    let mut ctrl_ui = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(ctrl_rect)
            .layout(Layout::right_to_left(Align::Center)),
    );
    ctrl_ui.spacing_mut().item_spacing.x = 3.0;

    ctrl_ui.add_sized(
        [50.0, 20.0],
        egui::Label::new(
            RichText::new(track.formatted_duration())
                .size(11.0)
                .monospace()
                .color(pal.text_dim),
        )
        .selectable(false),
    );

    if removable {
        if icon_button(&mut ctrl_ui, vec2(26.0, 26.0), "Remove", pal, anim, |p, r, hov| {
            let c = if hov { pal.error } else { pal.text_dim };
            paint_x(p, r.center(), 4.2, c);
        })
        .clicked()
        {
            action = Some(TrackRowAction::Remove);
        }
    }

    if reorderable {
        if icon_button(&mut ctrl_ui, vec2(20.0, 26.0), "Move down", pal, anim, |p, r, hov| {
            paint_chevron(
                p,
                r.center(),
                3.8,
                true,
                if hov { pal.on_surface } else { pal.text_dim },
            );
        })
        .clicked()
        {
            action = Some(TrackRowAction::MoveDown);
        }
        if icon_button(&mut ctrl_ui, vec2(20.0, 26.0), "Move up", pal, anim, |p, r, hov| {
            paint_chevron(
                p,
                r.center(),
                3.8,
                false,
                if hov { pal.on_surface } else { pal.text_dim },
            );
        })
        .clicked()
        {
            action = Some(TrackRowAction::MoveUp);
        }
    }

    if icon_button(
        &mut ctrl_ui,
        vec2(26.0, 26.0),
        "Start Radio from this track",
        pal,
        anim,
        |p, r, hov| {
            paint_infinity(
                p,
                r.center(),
                6.0,
                if hov {
                    pal.primary
                } else {
                    pal.on_surface_variant
                },
            );
        },
    )
    .clicked()
    {
        action = Some(TrackRowAction::StartRadio(track.clone()));
    }

    if icon_button(
        &mut ctrl_ui,
        vec2(26.0, 26.0),
        "Add to playlist",
        pal,
        anim,
        |p, r, hov| {
            paint_plus(
                p,
                r.center(),
                4.8,
                if hov {
                    pal.on_surface
                } else {
                    pal.on_surface_variant
                },
            );
        },
    )
    .clicked()
    {
        action = Some(TrackRowAction::AddToPlaylist(track.clone()));
    }

    if !removable {
        if icon_button(
            &mut ctrl_ui,
            vec2(26.0, 26.0),
            "Add to Queue",
            pal,
            anim,
            |p, r, hov| {
                paint_queue_icon(
                    p,
                    r.center(),
                    5.8,
                    if hov {
                        pal.on_surface
                    } else {
                        pal.on_surface_variant
                    },
                );
            },
        )
        .clicked()
        {
            action = Some(TrackRowAction::Enqueue(track.clone()));
        }
    }

    if draw_download_icon_btn(&mut ctrl_ui, dl_state, now as f32, pal, anim) {
        action = Some(TrackRowAction::Download(track.clone()));
    }

    if show_dislike {
        if icon_button(
            &mut ctrl_ui,
            vec2(26.0, 26.0),
            "Not interested (hide & tune taste)",
            pal,
            anim,
            |p, r, hov| {
                let c = if hov {
                    pal.error
                } else if hovered {
                    pal.on_surface_variant
                } else {
                    pal.text_dim
                };
                paint_dislike_icon(p, r.center(), 5.8, c);
            },
        )
        .clicked()
        {
            action = Some(TrackRowAction::Dislike(track.clone()));
        }
    }

    if icon_button(
        &mut ctrl_ui,
        vec2(26.0, 26.0),
        if is_favorite {
            "Remove from Liked Songs"
        } else {
            "Save to Liked Songs"
        },
        pal,
        anim,
        |p, r, hov| {
            let c = if is_favorite {
                pal.primary
            } else if hov {
                pal.on_surface
            } else if hovered {
                pal.on_surface_variant
            } else {
                pal.text_dim
            };
            paint_heart(p, r.center(), 6.0, is_favorite, c);
        },
    )
    .clicked()
    {
        action = Some(TrackRowAction::ToggleFavorite(track.clone()));
    }

    action
}

fn is_local_track(track: &Track) -> bool {
    track.channel == "Local file"
}

fn format_sample_rate_khz(hz: u32) -> String {
    if hz % 1000 == 0 {
        format!("{} KHZ", hz / 1000)
    } else {
        format!("{:.1} KHZ", hz as f32 / 1000.0)
    }
}

fn format_channels_label(ch: u32) -> String {
    match ch {
        1 => "1.0 MONO".to_string(),
        2 => "2.0 STEREO".to_string(),
        6 => "5.1".to_string(),
        8 => "7.1".to_string(),
        n => format!("{n}CH"),
    }
}

fn audio_source_prefix(track: &Track, is_offline: bool) -> &'static str {
    if is_local_track(track) {
        "LOCAL"
    } else if is_offline {
        "OFFLINE"
    } else {
        match track.effective_source() {
            MediaSource::YouTube => "YT",
            MediaSource::SoundCloud => "SC",
        }
    }
}

fn format_live_audio_badge(
    track: &Track,
    is_offline: bool,
    status: Option<&PlayerStatus>,
    full: bool,
) -> String {
    let src = audio_source_prefix(track, is_offline);
    let fallback = if is_local_track(track) || is_offline {
        "FILE"
    } else {
        "STREAM"
    };

    let Some(st) = status else {
        return format!("[{src} · {fallback}]");
    };

    let codec = st
        .audio_codec
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_uppercase());
    let bitrate = st.audio_bitrate_kbps.filter(|&b| b > 0);
    let sample_rate = st.audio_sample_rate_hz.filter(|&sr| sr > 0);

    if codec.is_none() && bitrate.is_none() && sample_rate.is_none() {
        return format!("[{src} · {fallback}]");
    }

    let mut parts: Vec<String> = Vec::with_capacity(4);
    parts.push(src.to_string());
    if let Some(c) = codec {
        parts.push(c);
    }
    if full {
        if let Some(kbps) = bitrate {
            parts.push(format!("{kbps} KBPS"));
        }
        if let Some(hz) = sample_rate {
            parts.push(format_sample_rate_khz(hz));
        }
    } else if let Some(kbps) = bitrate {
        parts.push(format!("{kbps}K"));
    } else if let Some(hz) = sample_rate {
        parts.push(format_sample_rate_khz(hz));
    }

    format!("[{}]", parts.join(" · "))
}

fn format_audio_quality_tooltip(
    track: &Track,
    is_offline: bool,
    status: Option<&PlayerStatus>,
) -> String {
    let src_name = if is_local_track(track) {
        "Local file"
    } else if is_offline {
        "Offline download"
    } else {
        match track.effective_source() {
            MediaSource::YouTube => "YouTube stream",
            MediaSource::SoundCloud => "SoundCloud stream",
        }
    };

    let Some(st) = status else {
        return format!("Source: {src_name}\nWaiting for mpv audio telemetry...");
    };

    let codec = st
        .audio_codec
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_uppercase())
        .unwrap_or_else(|| "—".to_string());
    let bitrate = st
        .audio_bitrate_kbps
        .filter(|&b| b > 0)
        .map(|b| format!("{b} kbps"))
        .unwrap_or_else(|| "—".to_string());
    let sample_rate = st
        .audio_sample_rate_hz
        .filter(|&sr| sr > 0)
        .map(|sr| {
            if sr % 1000 == 0 {
                format!("{} kHz ({sr} Hz)", sr / 1000)
            } else {
                format!("{:.1} kHz ({sr} Hz)", sr as f32 / 1000.0)
            }
        })
        .unwrap_or_else(|| "—".to_string());
    let channels = st
        .audio_channels
        .filter(|&c| c > 0)
        .map(format_channels_label)
        .unwrap_or_else(|| "—".to_string());

    format!(
        "Source: {src_name}\nCodec: {codec}\nBitrate: {bitrate}\nSample rate: {sample_rate}\nChannels: {channels}"
    )
}

fn draw_tech_audio_badge(
    ui: &mut Ui,
    track: &Track,
    is_offline: bool,
    status: Option<&PlayerStatus>,
    full: bool,
    pal: &M3Palette,
) {
    let label = format_live_audio_badge(track, is_offline, status, full);
    let fg = if is_local_track(track) || is_offline {
        pal.success
    } else {
        pal.on_surface_variant
    };
    let font = FontId::monospace(8.8);
    let text_w = ui.fonts(|f| f.layout_no_wrap(label.clone(), font.clone(), fg).size().x);
    let w = (text_w + 10.0).ceil();
    let (rect, resp) = ui.allocate_exact_size(vec2(w, 15.0), Sense::hover());
    let p = ui.painter();
    p.rect_filled(rect, CornerRadius::same(2), pal.surface_container);
    p.rect_stroke(
        rect,
        CornerRadius::same(2),
        Stroke::new(1.0_f32, HAIRLINE),
        StrokeKind::Inside,
    );
    p.text(rect.center(), Align2::CENTER_CENTER, label, font, fg);
    resp.on_hover_text(format_audio_quality_tooltip(track, is_offline, status));
}

fn generate_waveform(seed: &str) -> [f32; 72] {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in seed.as_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    let mut out = [0.4_f32; 72];
    let mut s = h.max(1);
    for i in 0..72 {
        s ^= s << 13;
        s ^= s >> 7;
        s ^= s << 17;
        let rnd = ((s & 0xFFFF) as f32) / 65535.0;
        let pos = i as f32 / 71.0;
        // Natural song energy arc (intro -> verse -> chorus -> bridge -> outro)
        let macro_env = (pos * PI).sin().powf(0.45) * 0.65
            + ((pos * PI * 3.0 + (h % 7) as f32).sin() * 0.5 + 0.5) * 0.35;
        let prev = if i > 0 { out[i - 1] } else { 0.35 };
        let val = (0.16 + macro_env * (0.38 + rnd * 0.52)) * 0.72 + prev * 0.28;
        out[i] = val.clamp(0.14, 1.0);
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn waveform_seekbar(
    ui: &mut Ui,
    id_salt: &str,
    width: f32,
    height: f32,
    bars: &[f32; 72],
    fraction: f32,
    buffered_frac: Option<f32>,
    enabled: bool,
    duration: f64,
    loading_shimmer: bool,
    pal: &M3Palette,
) -> Option<(f32, bool, bool)> {
    let (rect, resp) = ui.allocate_exact_size(
        vec2(width, height),
        if enabled {
            Sense::click_and_drag()
        } else {
            Sense::hover()
        },
    );
    let resp = if enabled {
        resp.on_hover_cursor(CursorIcon::PointingHand)
    } else {
        resp
    };

    let hover_frac = resp
        .hover_pos()
        .or_else(|| resp.interact_pointer_pos())
        .map(|p| ((p.x - rect.left()) / rect.width()).clamp(0.0, 1.0));
    let display_frac = if resp.dragged() {
        hover_frac.unwrap_or(fraction)
    } else {
        fraction
    }
    .clamp(0.0, 1.0);

    let p = ui.painter();
    const N: usize = 72;
    let step = rect.width() / N as f32;
    let bar_w = (step * 0.56).clamp(1.8, 4.2);
    let cy = rect.center().y;
    let max_h = (rect.height() - 6.0).max(12.0);
    let shimmer_phase = if loading_shimmer {
        Some((ui.ctx().input(|i| i.time) as f32 * 0.9).fract())
    } else {
        None
    };

    for i in 0..N {
        let bf = (i as f32 + 0.5) / N as f32;
        let cx = rect.left() + (i as f32 + 0.5) * step;
        let bh = (bars[i] * max_h).max(3.0);
        let br = Rect::from_center_size(pos2(cx, cy), vec2(bar_w, bh));

        let is_played = enabled && bf <= display_frac;
        let is_hovered_range = enabled
            && resp.hovered()
            && hover_frac.map(|hf| (bf - hf).abs() < (1.0 / N as f32)).unwrap_or(false);
        let is_buf = buffered_frac.map(|b| bf <= b).unwrap_or(false);
        let is_shimmer = shimmer_phase
            .map(|ph| (bf - ph).abs() < 0.12)
            .unwrap_or(false);

        let col = if is_hovered_range {
            Color32::WHITE
        } else if is_played {
            pal.primary
        } else if is_shimmer {
            Color32::from_rgb(92, 92, 98)
        } else if is_buf {
            Color32::from_rgb(56, 56, 60)
        } else {
            Color32::from_rgb(28, 28, 32)
        };
        p.rect_filled(br, CornerRadius::ZERO, col);
    }

    // Crisp vertical playhead needle
    if enabled {
        let px = rect.left() + display_frac * rect.width();
        p.line_segment(
            [pos2(px, rect.top()), pos2(px, rect.bottom())],
            Stroke::new(1.5_f32, pal.on_surface),
        );
    }

    // Floating monospace timecode preview on hover/drag
    if enabled && (resp.hovered() || resp.dragged()) {
        if let Some(hf) = hover_frac {
            let hx = (rect.left() + hf * rect.width())
                .clamp(rect.left() + 24.0, rect.right() - 24.0);
            let tag_r = Rect::from_center_size(pos2(hx, rect.top() - 9.0), vec2(44.0, 15.0));
            p.rect_filled(tag_r, CornerRadius::same(2), pal.surface_highest);
            p.rect_stroke(
                tag_r,
                CornerRadius::same(2),
                Stroke::new(1.0_f32, HAIRLINE_ACTIVE),
                StrokeKind::Inside,
            );
            p.text(
                tag_r.center(),
                Align2::CENTER_CENTER,
                format_time((hf as f64) * duration),
                FontId::monospace(9.5),
                pal.on_surface,
            );
        }
    }

    let _ = id_salt;
    if !enabled {
        return None;
    }
    if resp.dragged() {
        hover_frac.map(|f| (f, true, false))
    } else if resp.drag_stopped() {
        let f = hover_frac
            .or_else(|| {
                ui.input(|i| i.pointer.latest_pos())
                    .map(|pos| ((pos.x - rect.left()) / rect.width()).clamp(0.0, 1.0))
            })
            .unwrap_or(fraction);
        Some((f, false, true))
    } else if resp.clicked() {
        hover_frac.map(|f| (f, false, true))
    } else {
        None
    }
}

fn dock_placed_icon_btn(
    ui: &mut Ui,
    rect: Rect,
    id_salt: &str,
    tooltip: &str,
    pal: &M3Palette,
    paint_fn: impl FnOnce(&egui::Painter, Rect, bool),
) -> bool {
    let resp = ui
        .interact(rect, Id::new(id_salt), Sense::click())
        .on_hover_cursor(CursorIcon::PointingHand)
        .on_hover_text(tooltip);
    if resp.hovered() {
        ui.painter()
            .rect_filled(rect, CornerRadius::same(2), pal.surface_highest);
    }
    paint_fn(ui.painter(), rect, resp.hovered());
    resp.clicked()
}

/// Multi-layer Teenage Engineering / Nothing OS architectural schematic background (0 extra RAM).
#[allow(clippy::too_many_arguments)]
fn paint_nothing_schematic_bg(
    painter: &egui::Painter,
    rect: Rect,
    clip: Rect,
    parallax: Vec2,
    bg_phase: f32,
    bass: f32,
    vis_bands: Option<&[f32; 28]>,
    cover_glow: Option<(Color32, egui::Pos2, f32)>,
) {
    let vis = rect.intersect(clip);
    if !vis.is_positive() {
        return;
    }
    let bass_t = bass.clamp(0.0, 1.0);

    // 1. Optional dim smoothly orbiting radial cover halo in Now Playing (alpha 14..22, zero texture RAM)
    if let Some((tint, cover_center, base_radius)) = cover_glow {
        if tint.r() >= 4 || tint.g() >= 4 || tint.b() >= 4 {
            let dx = (bg_phase * 0.35).sin() * 90.0;
            let dy = (bg_phase * 0.27).cos() * 70.0;
            let gc = pos2(cover_center.x + dx, cover_center.y + dy);
            let radius = base_radius * (1.0 + bass_t * 0.12);
            let mid_r = radius * 0.48;
            let peak_a = (14.0 + bass_t * 8.0).round().clamp(14.0, 22.0) as u8;
            let mid_a = (peak_a as f32 * 0.44).round() as u8;
            let c_center = Color32::from_rgba_unmultiplied(tint.r(), tint.g(), tint.b(), peak_a);
            let c_mid = Color32::from_rgba_unmultiplied(tint.r(), tint.g(), tint.b(), mid_a);
            let c_edge = Color32::TRANSPARENT;

            const SEGS: usize = 28;
            let mut glow_mesh = egui::Mesh::default();
            glow_mesh.vertices.push(egui::epaint::Vertex {
                pos: gc,
                uv: egui::epaint::WHITE_UV,
                color: c_center,
            });
            for i in 0..SEGS {
                let a = (i as f32 / SEGS as f32) * std::f32::consts::TAU;
                let (s, c) = a.sin_cos();
                glow_mesh.vertices.push(egui::epaint::Vertex {
                    pos: pos2(gc.x + c * mid_r, gc.y + s * mid_r),
                    uv: egui::epaint::WHITE_UV,
                    color: c_mid,
                });
            }
            for i in 0..SEGS {
                let a = (i as f32 / SEGS as f32) * std::f32::consts::TAU;
                let (s, c) = a.sin_cos();
                glow_mesh.vertices.push(egui::epaint::Vertex {
                    pos: pos2(gc.x + c * radius, gc.y + s * radius),
                    uv: egui::epaint::WHITE_UV,
                    color: c_edge,
                });
            }
            let mid_start = 1u32;
            let out_start = 1u32 + SEGS as u32;
            for i in 0..SEGS as u32 {
                let next = (i + 1) % SEGS as u32;
                // Inner fan: center -> mid[i] -> mid[next]
                glow_mesh
                    .indices
                    .extend_from_slice(&[0, mid_start + i, mid_start + next]);
                // Outer smooth falloff ring: mid -> outer
                glow_mesh.indices.extend_from_slice(&[
                    mid_start + i,
                    out_start + i,
                    out_start + next,
                    mid_start + i,
                    out_start + next,
                    mid_start + next,
                ]);
            }
            painter.add(egui::Shape::mesh(glow_mesh));
        }
    }

    // 2. Batched micro dot-grid (24px) + bass-reactive 5px '+' crosshairs (120px) in ONE single GPU mesh!
    const STEP: f32 = 24.0;
    let dot_col = Color32::from_rgb(21, 21, 23);
    let cross_col = lerp_c(
        Color32::from_rgb(35, 35, 39),
        Color32::from_rgb(61, 61, 69),
        bass_t,
    );
    let ix0 = ((vis.left() - rect.left()) / STEP).floor().max(0.0) as i32;
    let iy0 = ((vis.top() - rect.top()) / STEP).floor().max(0.0) as i32;
    let ix1 = ((vis.right() - rect.left()) / STEP).ceil() as i32;
    let iy1 = ((vis.bottom() - rect.top()) / STEP).ceil() as i32;

    let est_cells = ((ix1 - ix0 + 1).max(0) as usize) * ((iy1 - iy0 + 1).max(0) as usize);
    let mut mesh = egui::Mesh::default();
    mesh.vertices.reserve(est_cells.saturating_mul(4).min(16384));
    mesh.indices.reserve(est_cells.saturating_mul(6).min(24576));

    #[inline]
    fn push_quad(mesh: &mut egui::Mesh, x0: f32, y0: f32, x1: f32, y1: f32, color: Color32) {
        let base = mesh.vertices.len() as u32;
        mesh.vertices.extend_from_slice(&[
            egui::epaint::Vertex { pos: pos2(x0, y0), uv: egui::epaint::WHITE_UV, color },
            egui::epaint::Vertex { pos: pos2(x1, y0), uv: egui::epaint::WHITE_UV, color },
            egui::epaint::Vertex { pos: pos2(x1, y1), uv: egui::epaint::WHITE_UV, color },
            egui::epaint::Vertex { pos: pos2(x0, y1), uv: egui::epaint::WHITE_UV, color },
        ]);
        mesh.indices
            .extend_from_slice(&[base, base + 1, base + 2, base, base + 2, base + 3]);
    }

    for iy in iy0..=iy1 {
        let y = rect.top() + iy as f32 * STEP + 12.0;
        if y < vis.top() || y > vis.bottom() {
            continue;
        }
        let y_cross = iy % 5 == 0;
        for ix in ix0..=ix1 {
            let x = rect.left() + ix as f32 * STEP + 12.0;
            if x < vis.left() || x > vis.right() {
                continue;
            }
            if y_cross && ix % 5 == 0 {
                push_quad(&mut mesh, x - 2.5, y - 0.5, x + 2.5, y + 0.5, cross_col);
                push_quad(&mut mesh, x - 0.5, y - 2.5, x + 0.5, y + 2.5, cross_col);
            } else {
                push_quad(&mut mesh, x - 0.65, y - 0.65, x + 0.65, y + 0.65, dot_col);
            }
        }
    }

    if !mesh.indices.is_empty() {
        painter.add(egui::Shape::mesh(mesh));
    }

    // 2c. Android-style horizontal oscilloscope thread with smooth dark Gaussian bloom (Now Playing only)
    if let Some(bands) = vis_bands {
        let energy: f32 = bands.iter().sum::<f32>() / 28.0;
        let energy_t = (energy * 3.2).clamp(0.0, 1.0);
        let bloom_base = match cover_glow {
            Some((tint, _, _)) if tint.r() >= 12 || tint.g() >= 12 || tint.b() >= 12 => {
                lerp_c(Color32::from_rgb(200, 204, 224), tint, 0.42)
            }
            _ => Color32::from_rgb(200, 204, 224),
        };
        let cy = rect.top() + rect.height() * 0.48;
        if cy >= vis.top() - 96.0 && cy <= vis.bottom() + 96.0 {
            const SAMPLES: usize = 80;
            let mut pts = Vec::with_capacity(SAMPLES + 1);
            let x0 = vis.left();
            let span_w = vis.width().max(1.0);
            let max_amp = (rect.height() * 0.058).clamp(24.0, 62.0);
            let low_e = ((bands[0] + bands[1] + bands[2] + bands[3]) * 0.25).clamp(0.0, 1.0);
            let mid_e = ((bands[8] + bands[9] + bands[10] + bands[11] + bands[12] + bands[13]) / 6.0)
                .clamp(0.0, 1.0);
            let high_e = ((bands[18] + bands[19] + bands[20] + bands[21] + bands[22] + bands[23]) / 6.0)
                .clamp(0.0, 1.0);
            let bass_drive = bass_t.max(low_e).powf(1.12);
            let wave_energy = (bass_drive * 0.65 + mid_e * 0.25 + high_e * 0.15).clamp(0.0, 1.0);
            for s in 0..=SAMPLES {
                let u = s as f32 / SAMPLES as f32;
                let x = x0 + u * span_w;
                let win = (u * std::f32::consts::PI).sin().max(0.0).powf(1.15);
                // Symmetric folded band index: heavy bass near center, snares/hi-hats rippling outward (1:1 Android)
                let folded_u = (u * 2.0 - 1.0).abs();
                let bf = (folded_u * 24.0).clamp(0.0, 26.0);
                let b0 = bf.floor() as usize;
                let b1 = (b0 + 1).min(27);
                let frac = bf - b0 as f32;
                let local_band = (bands[b0] * (1.0 - frac) + bands[b1] * frac)
                    .max(0.0)
                    .powf(1.08);
                let h_low = (u * 10.0 - bg_phase * 2.2).sin() * bass_drive * 0.85;
                let h_mid = (u * 22.0 + bg_phase * 3.5 + folded_u * 2.5).sin()
                    * (mid_e * 0.55 + local_band * 0.35);
                let h_high = (u * 40.0 - bg_phase * 5.4).cos() * high_e * 0.32;
                let y = cy + (h_low + h_mid + h_high) * win * max_amp;
                pts.push(pos2(x, y));
            }
            // Smooth 7-row dark Gaussian vertex-alpha ribbon (matches Android BlurMaskFilter look, 0 bands!)
            let r_outer = 24.0_f32;
            let r_mid2 = 11.5_f32;
            let r_mid1 = 4.2_f32;
            let peak_a = (13.0 + wave_energy * 13.0).round().clamp(11.0, 26.0) as u8;
            let mid1_a = (peak_a as f32 * 0.48).round() as u8;
            let mid2_a = (peak_a as f32 * 0.16).round() as u8;
            let c_zero = Color32::TRANSPARENT;
            let c_mid2 = Color32::from_rgba_unmultiplied(
                bloom_base.r(),
                bloom_base.g(),
                bloom_base.b(),
                mid2_a,
            );
            let c_mid1 = Color32::from_rgba_unmultiplied(
                bloom_base.r(),
                bloom_base.g(),
                bloom_base.b(),
                mid1_a,
            );
            let c_peak = Color32::from_rgba_unmultiplied(
                bloom_base.r(),
                bloom_base.g(),
                bloom_base.b(),
                peak_a,
            );

            let n_pts = pts.len();
            let mut ribbon = egui::Mesh::default();
            ribbon.vertices.reserve(n_pts * 7);
            ribbon.indices.reserve((n_pts - 1) * 36);
            for i in 0..n_pts {
                let p_prev = pts[i.saturating_sub(1)];
                let p_next = pts[(i + 1).min(n_pts - 1)];
                let tang = (p_next - p_prev).normalized();
                let norm = vec2(-tang.y, tang.x);
                let p = pts[i];
                ribbon.vertices.extend_from_slice(&[
                    egui::epaint::Vertex { pos: p + norm * r_outer, uv: egui::epaint::WHITE_UV, color: c_zero },
                    egui::epaint::Vertex { pos: p + norm * r_mid2, uv: egui::epaint::WHITE_UV, color: c_mid2 },
                    egui::epaint::Vertex { pos: p + norm * r_mid1, uv: egui::epaint::WHITE_UV, color: c_mid1 },
                    egui::epaint::Vertex { pos: p, uv: egui::epaint::WHITE_UV, color: c_peak },
                    egui::epaint::Vertex { pos: p - norm * r_mid1, uv: egui::epaint::WHITE_UV, color: c_mid1 },
                    egui::epaint::Vertex { pos: p - norm * r_mid2, uv: egui::epaint::WHITE_UV, color: c_mid2 },
                    egui::epaint::Vertex { pos: p - norm * r_outer, uv: egui::epaint::WHITE_UV, color: c_zero },
                ]);
            }
            for i in 0..(n_pts - 1) as u32 {
                let a = i * 7;
                let b = (i + 1) * 7;
                for row in 0..6u32 {
                    ribbon.indices.extend_from_slice(&[
                        a + row,
                        b + row,
                        b + row + 1,
                        a + row,
                        b + row + 1,
                        a + row + 1,
                    ]);
                }
            }
            painter.add(egui::Shape::mesh(ribbon));

            // Dark subtle 0.95px core thread (matches Android alpha 0.14..0.25 -> 36..62)
            let core_col = lerp_c(bloom_base, Color32::from_rgb(245, 245, 245), 0.35);
            let core_a = (36.0 + energy_t * 24.0).round().clamp(34.0, 62.0) as u8;
            painter.add(egui::Shape::line(
                pts,
                Stroke::new(
                    0.95_f32,
                    Color32::from_rgba_unmultiplied(
                        core_col.r(),
                        core_col.g(),
                        core_col.b(),
                        core_a,
                    ),
                ),
            ));
        }
    }

    // 3. Large 1px Vinyl Glitch #02 Engineering Schematic (slowly rotating concentric arcs + 45° diagonal slice)
    let sc = pos2(
        rect.right() - rect.width() * 0.18 + parallax.x,
        rect.top() + rect.height() * 0.42 + parallax.y,
    );
    let ring_s1 = Stroke::new(1.0_f32, Color32::from_rgb(19, 19, 23));
    let ring_s2 = Stroke::new(1.0_f32, Color32::from_rgb(24, 24, 28));
    let rot = bg_phase * 0.08;
    let slice_a = -std::f32::consts::FRAC_PI_4 + rot;
    let pi = std::f32::consts::PI;
    let cull = vis.expand(4.0);

    // Inner & outer concentric Vinyl Glitch arcs rotating with the 45° slice gap
    paint_schematic_arc(painter, cull, sc, 260.0, slice_a + 0.18, slice_a + pi - 0.18, 28, ring_s2);
    paint_schematic_arc(
        painter,
        cull,
        sc,
        260.0,
        slice_a + pi + 0.18,
        slice_a + std::f32::consts::TAU - 0.18,
        28,
        ring_s2,
    );
    // Middle counter-rotating precision instrument arcs
    let mid_rot = -rot * 0.6;
    paint_schematic_arc(painter, cull, sc, 380.0, mid_rot + 0.25, mid_rot + 2.45, 32, ring_s1);
    paint_schematic_arc(
        painter,
        cull,
        sc,
        380.0,
        mid_rot + pi + 0.25,
        mid_rot + pi + 2.45,
        32,
        ring_s1,
    );
    // Outer concentric Vinyl Glitch arcs
    paint_schematic_arc(painter, cull, sc, 500.0, slice_a + 0.11, slice_a + pi - 0.11, 36, ring_s1);
    paint_schematic_arc(
        painter,
        cull,
        sc,
        500.0,
        slice_a + pi + 0.11,
        slice_a + std::f32::consts::TAU - 0.11,
        36,
        ring_s1,
    );
    // Small radial registration ticks flanking the inner ring slice gap
    for &tick_a in &[
        slice_a + 0.18,
        slice_a + pi - 0.18,
        slice_a + pi + 0.18,
        slice_a + std::f32::consts::TAU - 0.18,
    ] {
        let (ts, tc) = tick_a.sin_cos();
        let a = pos2(sc.x + tc * 254.0, sc.y + ts * 254.0);
        let b = pos2(sc.x + tc * 266.0, sc.y + ts * 266.0);
        if cull.contains(a) || cull.contains(b) {
            painter.line_segment([a, b], ring_s2);
        }
    }
    // Rotating 45° diagonal schematic cut line through center
    let (sin_s, cos_s) = slice_a.sin_cos();
    let cut_len = 540.0;
    painter.line_segment(
        [
            pos2(sc.x - cos_s * cut_len, sc.y - sin_s * cut_len),
            pos2(sc.x + cos_s * cut_len, sc.y + sin_s * cut_len),
        ],
        ring_s1,
    );
    // Subtle corner diagonal hatch strip (///) bottom-right
    let hatch_s = Stroke::new(1.0_f32, Color32::from_rgb(16, 16, 19));
    for k in 0..8 {
        let off = k as f32 * 10.0;
        painter.line_segment(
            [
                pos2(rect.right() - 88.0 + off, rect.bottom() - 4.0),
                pos2(rect.right() - 72.0 + off, rect.bottom() - 20.0),
            ],
            hatch_s,
        );
    }

    // 4. Tiny monospace technical frame coordinate stamps
    let coord_col = Color32::from_rgb(38, 38, 44);
    painter.text(
        pos2(rect.right() - 14.0, rect.bottom() - 8.0),
        Align2::RIGHT_BOTTOM,
        "SYS.01 // GRID 24",
        FontId::monospace(8.5),
        coord_col,
    );
}

fn paint_schematic_arc(
    painter: &egui::Painter,
    cull: Rect,
    c: egui::Pos2,
    r: f32,
    a0: f32,
    a1: f32,
    segs: usize,
    stroke: Stroke,
) {
    let mut prev = {
        let (s, co) = a0.sin_cos();
        pos2(c.x + co * r, c.y + s * r)
    };
    for i in 1..=segs {
        let t = i as f32 / segs as f32;
        let a = a0 + (a1 - a0) * t;
        let (s, co) = a.sin_cos();
        let next = pos2(c.x + co * r, c.y + s * r);
        if cull.contains(prev) || cull.contains(next) {
            painter.line_segment([prev, next], stroke);
        }
        prev = next;
    }
}

fn paint_corner_brackets(p: &egui::Painter, r: Rect, arm: f32, col: Color32) {
    let s = Stroke::new(1.0_f32, col);
    // Top-left
    p.line_segment([r.left_top(), pos2(r.left() + arm, r.top())], s);
    p.line_segment([r.left_top(), pos2(r.left(), r.top() + arm)], s);
    // Top-right
    p.line_segment([r.right_top(), pos2(r.right() - arm, r.top())], s);
    p.line_segment([r.right_top(), pos2(r.right(), r.top() + arm)], s);
    // Bottom-left
    p.line_segment([r.left_bottom(), pos2(r.left() + arm, r.bottom())], s);
    p.line_segment([r.left_bottom(), pos2(r.left(), r.bottom() - arm)], s);
    // Bottom-right
    p.line_segment([r.right_bottom(), pos2(r.right() - arm, r.bottom())], s);
    p.line_segment([r.right_bottom(), pos2(r.right(), r.bottom() - arm)], s);
}

fn paint_vinyl_glitch_logo(
    p: &egui::Painter,
    c: egui::Pos2,
    r: f32,
    ring_col: Color32,
    dot_col: Color32,
) {
    let stroke_w = (r * 0.17).clamp(1.6, 2.8);
    let ring_r = r * 0.86;
    let s = Stroke::new(stroke_w, ring_col);
    let segs = 22;

    // Two clean arcs sliced diagonally at 45° (-45° / +135° gap along y = -x)
    for &(deg0, deg1) in &[(-32.0_f32, 122.0_f32), (148.0_f32, 302.0_f32)] {
        let a0 = deg0.to_radians();
        let a1 = deg1.to_radians();
        let mut pts = Vec::with_capacity(segs + 1);
        for i in 0..=segs {
            let a = a0 + (a1 - a0) * (i as f32 / segs as f32);
            pts.push(pos2(c.x + a.cos() * ring_r, c.y + a.sin() * ring_r));
        }
        p.add(egui::Shape::line(pts, s));
    }

    // Subtle parallel inner glitch chord lines along the 45° slice
    let chord_s = Stroke::new((stroke_w * 0.58).clamp(1.0, 1.6), ring_col);
    let inv_s2 = std::f32::consts::FRAC_1_SQRT_2;
    let gap = r * 0.19;
    let len0 = r * 0.36;
    let len1 = r * 0.74;
    for &sign in &[-1.0_f32, 1.0_f32] {
        let ox = sign * gap * inv_s2;
        let oy = sign * gap * inv_s2;
        // Upper-right & lower-left segments parallel to diagonal (1, -1)
        let p0 = pos2(c.x + ox + len0 * inv_s2, c.y + oy - len0 * inv_s2);
        let p1 = pos2(c.x + ox + len1 * inv_s2, c.y + oy - len1 * inv_s2);
        let q0 = pos2(c.x + ox - len0 * inv_s2, c.y + oy + len0 * inv_s2);
        let q1 = pos2(c.x + ox - len1 * inv_s2, c.y + oy + len1 * inv_s2);
        p.line_segment([p0, p1], chord_s);
        p.line_segment([q0, q1], chord_s);
    }

    // Center pinpoint Nothing Red dot
    p.circle_filled(c, (r * 0.22).clamp(2.4, 5.0), dot_col);
}

fn paint_hifi_visualizer(
    ui: &mut Ui,
    width: f32,
    height: f32,
    bars: &[f32; 28],
    peaks: &[f32; 28],
    pal: &M3Palette,
) {
    let (rect, _) = ui.allocate_exact_size(vec2(width, height), Sense::hover());
    let p = ui.painter();
    const COLS: usize = 28;
    const ROWS: usize = 6;

    let col_step = rect.width() / COLS as f32;
    let bar_w = (col_step * 0.56).clamp(2.5, 8.0);
    let cell_h = (rect.height() - (ROWS as f32 - 1.0) * 2.0) / ROWS as f32;
    let seg_h = cell_h.clamp(1.5, 3.0);
    let row_step = (rect.height() - seg_h) / (ROWS as f32 - 1.0);

    for i in 0..COLS {
        let cx = rect.left() + (i as f32 + 0.5) * col_step;
        let val = bars[i].clamp(0.0, 1.0);
        let peak = peaks[i].clamp(0.0, 1.0);
        let lit_rows = (val * ROWS as f32).round() as usize;
        let peak_row = ((peak * (ROWS as f32 - 1.0)).round() as usize).min(ROWS - 1);

        // Baseline micro dot
        let base_y = rect.bottom() - seg_h * 0.5;
        p.rect_filled(
            Rect::from_center_size(pos2(cx, base_y), vec2(bar_w, seg_h)),
            CornerRadius::ZERO,
            Color32::from_rgb(24, 24, 24),
        );

        for r in 0..lit_rows {
            let y = rect.bottom() - seg_h * 0.5 - r as f32 * row_step;
            p.rect_filled(
                Rect::from_center_size(pos2(cx, y), vec2(bar_w, seg_h)),
                CornerRadius::ZERO,
                pal.on_surface,
            );
        }

        if peak > 0.04 {
            let py = rect.bottom() - seg_h * 0.5 - peak_row as f32 * row_step;
            p.rect_filled(
                Rect::from_center_size(pos2(cx, py), vec2(bar_w, seg_h)),
                CornerRadius::ZERO,
                pal.primary,
            );
        }
    }
}

fn paint_mini_visualizer(
    ui: &mut Ui,
    bars: &[f32; 28],
    peaks: &[f32; 28],
    pal: &M3Palette,
) {
    let (rect, _) = ui.allocate_exact_size(vec2(26.0, 16.0), Sense::hover());
    let p = ui.painter();
    const COLS: usize = 7;
    let bw = 2.0;
    let gap = 2.0;
    let mut x = rect.left();
    for i in 0..COLS {
        let base = i * 4;
        // Average 4 real FFT bands per mini-bar & take max peak across those 4 bands
        let v = ((bars[base] + bars[base + 1] + bars[base + 2] + bars[base + 3]) * 0.25)
            .clamp(0.0, 1.0);
        let pk = peaks[base]
            .max(peaks[base + 1])
            .max(peaks[base + 2])
            .max(peaks[base + 3])
            .clamp(0.0, 1.0);
        let bh = (v * (rect.height() - 2.0)).max(2.0);
        let col = if v > 0.04 {
            pal.on_surface
        } else {
            Color32::from_rgb(38, 38, 38)
        };
        p.rect_filled(
            Rect::from_min_max(pos2(x, rect.bottom() - bh), pos2(x + bw, rect.bottom())),
            CornerRadius::ZERO,
            col,
        );
        if pk > 0.08 {
            let py = (rect.bottom() - pk * (rect.height() - 2.0) - 2.0).max(rect.top());
            p.rect_filled(
                Rect::from_min_size(pos2(x, py), vec2(bw, 1.8)),
                CornerRadius::ZERO,
                pal.primary,
            );
        }
        x += bw + gap;
    }
}

fn draw_source_badge_for_track(ui: &mut Ui, track: &Track, pal: &M3Palette) {
    let (label, fg, w) = if is_local_track(track) {
        ("[FILE]", pal.success, 42.0)
    } else {
        match track.effective_source() {
            MediaSource::YouTube => ("[YT]", pal.on_surface_variant, 30.0),
            MediaSource::SoundCloud => ("[SC]", pal.on_surface_variant, 30.0),
        }
    };
    let (rect, _) = ui.allocate_exact_size(vec2(w, 14.0), Sense::hover());
    ui.painter().text(
        rect.center(),
        Align2::CENTER_CENTER,
        label,
        FontId::monospace(9.0),
        fg,
    );
}

#[allow(clippy::too_many_arguments)]
fn draw_thumbnail(
    ui: &mut Ui,
    rect: Rect,
    thumb: Option<&egui::TextureHandle>,
    radius: f32,
    alpha: f32,
    hover_play: bool,
    is_current: bool,
    is_playing: bool,
    now: f64,
    pal: &M3Palette,
) {
    let cr = CornerRadius::same(radius as u8);
    let p = ui.painter();
    p.rect_filled(rect, cr, pal.surface_highest);
    if let Some(tex) = thumb {
        let a = (alpha.clamp(0.0, 1.0) * 255.0).round() as u8;
        egui::Image::new(tex)
            .corner_radius(cr)
            .tint(Color32::from_rgba_unmultiplied(255, 255, 255, a))
            .paint_at(ui, rect);
    } else {
        paint_music_note(p, rect.center(), rect.width() * 0.22, pal.text_dim);
    }

    if hover_play || (is_current && is_playing && rect.width() <= 46.0) {
        let p = ui.painter();
        p.rect_filled(
            rect,
            cr,
            Color32::from_rgba_unmultiplied(16, 14, 20, if hover_play { 155 } else { 115 }),
        );
        if hover_play {
            paint_play_triangle(p, rect.center() + vec2(1.0, 0.0), 7.2, pal.primary);
        } else {
            paint_equalizer(p, rect.center(), 11.0, now as f32, pal.primary);
        }
    }
}

fn draw_mix_tag_pill(ui: &mut Ui, tag: &str, pal: &M3Palette) {
    let upper = tag.to_uppercase();
    Frame::NONE
        .fill(Color32::from_rgb(16, 16, 16))
        .stroke(Stroke::new(1.0_f32, HAIRLINE))
        .corner_radius(CornerRadius::same(2))
        .inner_margin(Margin::symmetric(6, 2))
        .show(ui, |ui| {
            if let Some((num, rest)) = upper.split_once(" // ") {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 0.0;
                    ui.label(
                        RichText::new(num)
                            .font(FontId::monospace(8.8))
                            .color(pal.primary),
                    );
                    ui.label(
                        RichText::new(format!(" // {rest}"))
                            .font(FontId::monospace(8.8))
                            .color(Color32::from_rgb(166, 166, 166)),
                    );
                });
            } else {
                ui.label(
                    RichText::new(upper)
                        .font(FontId::monospace(8.8))
                        .color(Color32::from_rgb(186, 186, 186)),
                );
            }
        });
}

#[allow(clippy::too_many_arguments)]
fn draw_mix_collage(
    ui: &mut Ui,
    rect: Rect,
    tracks: &[Track],
    thumbs: &ThumbnailCache,
    alphas: &[f32],
    _accent_rgb: [u8; 3],
    radius: f32,
    pal: &M3Palette,
) {
    let cr = CornerRadius::same(radius as u8);
    let p = ui.painter();
    p.rect_filled(rect, cr, pal.surface_highest);

    let gap = 2.0;
    let cw = (rect.width() - gap) * 0.5;
    let ch = (rect.height() - gap) * 0.5;
    let corners = [
        CornerRadius { nw: radius as u8, ne: 2, sw: 2, se: 2 },
        CornerRadius { nw: 2, ne: radius as u8, sw: 2, se: 2 },
        CornerRadius { nw: 2, ne: 2, sw: radius as u8, se: 2 },
        CornerRadius { nw: 2, ne: 2, sw: 2, se: radius as u8 },
    ];

    for i in 0..4 {
        let gx = (i % 2) as f32;
        let gy = (i / 2) as f32;
        let cell = Rect::from_min_size(
            pos2(rect.left() + gx * (cw + gap), rect.top() + gy * (ch + gap)),
            vec2(cw, ch),
        );
        if let Some(track) = tracks.get(i) {
            if let Some(tex) = thumbs.get(&track.id) {
                let a = (alphas.get(i).copied().unwrap_or(1.0).clamp(0.0, 1.0) * 255.0).round() as u8;
                egui::Image::new(tex)
                    .corner_radius(corners[i])
                    .tint(Color32::from_rgba_unmultiplied(255, 255, 255, a))
                    .paint_at(ui, cell);
                continue;
            }
        }
        // Strict monochrome matte coal fallback quadrant
        let v = 18u8 + (i as u8) * 4;
        let qcol = Color32::from_rgb(v, v, v);
        ui.painter().rect_filled(cell, corners[i], qcol);
        paint_music_note(
            ui.painter(),
            cell.center(),
            (cw.min(ch) * 0.20).clamp(6.0, 12.0),
            pal.text_dim,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_mix_card(
    ui: &mut Ui,
    idx: usize,
    card_w: f32,
    mix: &ForYouMix,
    thumbs: &ThumbnailCache,
    alphas: &[f32],
    has_bold_font: bool,
    pal: &M3Palette,
    anim: bool,
) -> (bool, bool) {
    let pad = 10.0;
    let collage_side = (card_w - pad * 2.0).min(220.0);
    let card_h = collage_side + 84.0;
    let (card_rect, card_resp) =
        ui.allocate_exact_size(vec2(card_w, card_h), Sense::click());
    let hovered = ui.rect_contains_pointer(card_rect);
    let hov_t = if anim {
        ui.ctx()
            .animate_bool_with_time(Id::new(("mix_card_hov", idx)), hovered, 0.14)
    } else if hovered {
        1.0
    } else {
        0.0
    };

    let bg = lerp_c(pal.surface_container, pal.surface_highest, hov_t);
    let border_col = lerp_c(HAIRLINE, Color32::from_rgb(58, 58, 58), hov_t);
    let p = ui.painter();
    p.rect_filled(card_rect, CornerRadius::same(2), bg);
    p.rect_stroke(
        card_rect,
        CornerRadius::same(2),
        Stroke::new(1.0_f32, border_col),
        StrokeKind::Inside,
    );
    if hov_t > 0.02 {
        paint_corner_brackets(
            p,
            card_rect,
            6.0,
            Color32::from_rgba_unmultiplied(110, 110, 110, (hov_t * 220.0).round() as u8),
        );
    }

    let collage_rect = Rect::from_min_size(
        pos2(card_rect.center().x - collage_side * 0.5, card_rect.top() + pad),
        Vec2::splat(collage_side),
    );
    draw_mix_collage(
        ui,
        collage_rect,
        &mix.tracks,
        thumbs,
        alphas,
        mix.accent_rgb,
        0.0,
        pal,
    );
    ui.painter().rect_stroke(
        collage_rect,
        CornerRadius::ZERO,
        Stroke::new(1.0_f32, HAIRLINE),
        StrokeKind::Inside,
    );

    // Sharp monolithic Play button anchored bottom-right over collage
    let fab_size = 32.0;
    let fab_rect = Rect::from_min_size(
        pos2(
            collage_rect.right() - fab_size - 6.0,
            collage_rect.bottom() - fab_size - 6.0,
        ),
        Vec2::splat(fab_size),
    );
    let fab_resp = ui
        .interact(fab_rect, Id::new(("mix_fab", idx)), Sense::click())
        .on_hover_cursor(CursorIcon::PointingHand)
        .on_hover_text("Play mix");
    let fp = ui.painter();
    fp.rect_filled(
        fab_rect,
        CornerRadius::same(2),
        if fab_resp.hovered() {
            Color32::WHITE
        } else {
            pal.on_surface
        },
    );
    paint_play_triangle(fp, fab_rect.center() + vec2(1.2, 0.0), 5.8, OLED_BLACK);

    // Tag pill + Title + Subtitle below collage
    let text_rect = Rect::from_min_max(
        pos2(card_rect.left() + pad, collage_rect.bottom() + 8.0),
        pos2(card_rect.right() - pad, card_rect.bottom() - pad),
    );
    let mut text_ui = ui.new_child(egui::UiBuilder::new().max_rect(text_rect));
    text_ui.vertical(|ui| {
        ui.spacing_mut().item_spacing.y = 3.0;
        let display_num = (idx % 1000) + 1;
        let indexed_tag = format!("{:02} // {}", display_num, mix.tag.to_uppercase());
        draw_mix_tag_pill(ui, &indexed_tag, pal);
        let t_font = if has_bold_font {
            FontId::new(13.5, FontFamily::Name("semibold".into()))
        } else {
            FontId::proportional(13.5)
        };
        ui.add(
            egui::Label::new(RichText::new(&mix.title).font(t_font).color(pal.on_surface))
                .truncate()
                .selectable(false),
        );
        let sub = if mix.subtitle.is_empty() {
            format!("{:02} TRK", mix.tracks.len())
        } else {
            format!("{:02} TRK · {}", mix.tracks.len(), mix.subtitle)
        };
        ui.add(
            egui::Label::new(
                RichText::new(sub)
                    .font(FontId::monospace(10.0))
                    .color(pal.on_surface_variant),
            )
            .truncate()
            .selectable(false),
        );
    });

    let open_clicked = card_resp
        .on_hover_cursor(CursorIcon::PointingHand)
        .clicked()
        && !fab_resp.clicked();
    (open_clicked, fab_resp.clicked())
}

fn draw_m3_empty_state(
    ui: &mut Ui,
    title: &str,
    hint: &str,
    cta_label: Option<&str>,
    _has_bold_font: bool,
    pal: &M3Palette,
) -> bool {
    let mut clicked = false;
    ui.add_space(36.0);
    ui.vertical_centered(|ui| {
        let resp = glass_card_frame(2, Margin::symmetric(30, 26), pal).show(ui, |ui| {
            ui.vertical_centered(|ui| {
                let (icon_rect, _) = ui.allocate_exact_size(Vec2::splat(44.0), Sense::hover());
                paint_vinyl_glitch_logo(
                    ui.painter(),
                    icon_rect.center(),
                    17.0,
                    pal.on_surface,
                    pal.primary,
                );
                ui.add_space(12.0);
                ui.label(
                    RichText::new(title.to_uppercase())
                        .font(FontId::monospace(13.5))
                        .color(pal.on_surface),
                );
                ui.add_space(4.0);
                ui.label(RichText::new(hint).size(12.0).color(pal.on_surface_variant));
                if let Some(lbl) = cta_label {
                    ui.add_space(14.0);
                    if m3_button(ui, lbl, M3BtnStyle::Tonal, 32.0, pal) {
                        clicked = true;
                    }
                }
            });
        });
        paint_corner_brackets(
            ui.painter(),
            resp.response.rect,
            6.0,
            Color32::from_rgb(56, 56, 56),
        );
    });
    clicked
}

fn swatch_chip(ui: &mut Ui, label: &str, color: Color32, selected: bool, pal: &M3Palette) -> bool {
    let (rect, resp) = ui.allocate_exact_size(vec2(64.0, 56.0), Sense::click());
    let resp = resp.on_hover_cursor(CursorIcon::PointingHand);
    let hov_t = ui
        .ctx()
        .animate_bool_with_time(resp.id.with("sw_hov"), resp.hovered(), 0.10);
    let press_t = ui
        .ctx()
        .animate_bool_with_time(resp.id.with("sw_prs"), resp.is_pointer_button_down_on(), 0.06);
    let p = ui.painter();
    let cc = pos2(rect.center().x, rect.top() + 20.0);
    let r_fill = 15.0 + hov_t * 1.1 - press_t * 1.8;
    if selected {
        p.circle_stroke(cc, 19.0 - press_t * 1.4, Stroke::new(2.0_f32, pal.primary));
    } else if hov_t > 0.01 {
        p.circle_stroke(
            cc,
            18.0 + hov_t * 0.6 - press_t * 1.4,
            Stroke::new(1.2_f32, lerp_c(Color32::TRANSPARENT, pal.outline, hov_t)),
        );
    }
    p.circle_filled(cc, r_fill, color);
    if selected {
        paint_check_mark(p, cc, 6.2, Color32::from_rgb(20, 18, 24));
    }
    p.text(
        pos2(rect.center().x, rect.bottom() - 8.0),
        Align2::CENTER_CENTER,
        label,
        FontId::proportional(10.8),
        if selected {
            pal.on_surface
        } else {
            lerp_c(pal.on_surface_variant, pal.on_surface, hov_t * 0.6)
        },
    );
    resp.clicked()
}

fn m3_switch(ui: &mut Ui, id_salt: &str, on: bool, pal: &M3Palette) -> bool {
    let (rect, resp) = ui.allocate_exact_size(vec2(44.0, 22.0), Sense::click());
    let resp = resp.on_hover_cursor(CursorIcon::PointingHand);
    let t = ui
        .ctx()
        .animate_bool_with_time(Id::new(id_salt), on, 0.14);
    let press_t = ui
        .ctx()
        .animate_bool_with_time(Id::new(id_salt).with("prs"), resp.is_pointer_button_down_on(), 0.06);
    let track_col = lerp_c(pal.surface_container, pal.primary, t);
    let thumb_col = lerp_c(pal.on_surface_variant, pal.on_primary, t);
    let p = ui.painter();
    p.rect_filled(rect, CornerRadius::same(2), track_col);
    p.rect_stroke(
        rect,
        CornerRadius::same(2),
        Stroke::new(1.0_f32, if on { pal.primary } else { pal.outline }),
        StrokeKind::Inside,
    );
    let tx = rect.left() + 11.0 + t * 22.0;
    let thumb = Rect::from_center_size(
        pos2(tx, rect.center().y),
        vec2(14.0 + press_t * 2.5, 14.0 - press_t * 1.2),
    );
    p.rect_filled(thumb, CornerRadius::same(1), thumb_col);
    resp.clicked()
}

fn glass_card_frame(_radius: u8, margin: Margin, pal: &M3Palette) -> Frame {
    Frame::NONE
        .fill(pal.surface_container)
        .stroke(Stroke::new(1.0_f32, pal.outline_variant))
        .corner_radius(CornerRadius::same(2))
        .inner_margin(margin)
}

#[allow(clippy::too_many_arguments)]
fn rail_icon_item(
    ui: &mut Ui,
    id_salt: &str,
    tooltip: &str,
    badge: Option<usize>,
    active: bool,
    pal: &M3Palette,
    anim: bool,
    draw_icon: impl FnOnce(&egui::Painter, egui::Pos2, Color32),
) -> (bool, Rect) {
    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(44.0), Sense::click());
    let resp = resp
        .on_hover_cursor(CursorIcon::PointingHand)
        .on_hover_text(tooltip);
    let hov_t = if anim {
        ui.ctx()
            .animate_bool_with_time(Id::new(id_salt).with("hov"), resp.hovered(), 0.12)
    } else if resp.hovered() {
        1.0
    } else {
        0.0
    };
    let press_t = if anim {
        ui.ctx().animate_bool_with_time(
            Id::new(id_salt).with("prs"),
            resp.is_pointer_button_down_on(),
            0.06,
        )
    } else {
        0.0
    };
    let draw_rect = rect.shrink(press_t * 2.0);
    let p = ui.painter();

    if active {
        p.rect_filled(draw_rect, CornerRadius::same(2), pal.surface_container);
    } else if hov_t > 0.01 {
        p.rect_filled(
            draw_rect,
            CornerRadius::same(2),
            lerp_c(Color32::TRANSPARENT, pal.surface_highest, hov_t),
        );
    }

    let fg = if active {
        pal.on_surface
    } else {
        lerp_c(pal.on_surface_variant, pal.on_surface, hov_t)
    };
    draw_icon(p, draw_rect.center(), fg);

    if let Some(n) = badge {
        let badge_text = if n > 99 {
            "99+".to_string()
        } else {
            format!("{:02}", n)
        };
        let bw = if n > 99 { 22.0 } else { 18.0 };
        let badge_rect = Rect::from_center_size(
            pos2(rect.right() - 7.0, rect.top() + 8.0),
            vec2(bw, 13.0),
        );
        p.rect_filled(
            badge_rect,
            CornerRadius::same(2),
            if active { pal.primary } else { pal.surface_highest },
        );
        p.text(
            badge_rect.center(),
            Align2::CENTER_CENTER,
            badge_text,
            FontId::monospace(8.5),
            if active { pal.on_primary } else { pal.on_surface },
        );
    }

    (resp.clicked(), rect)
}

#[allow(clippy::too_many_arguments)]
fn m3_segment(
    ui: &mut Ui,
    rect: Rect,
    id_salt: &str,
    label: &str,
    active: bool,
    cr: CornerRadius,
    active_bg: Color32,
    active_fg: Color32,
    pal: &M3Palette,
) -> bool {
    let resp = ui
        .interact(rect, Id::new(id_salt), Sense::click())
        .on_hover_cursor(CursorIcon::PointingHand);
    let hov_t = ui
        .ctx()
        .animate_bool_with_time(resp.id.with("seg_hov"), resp.hovered(), 0.10);
    let press_t = ui
        .ctx()
        .animate_bool_with_time(resp.id.with("seg_prs"), resp.is_pointer_button_down_on(), 0.06);
    let draw_rect = rect.shrink(press_t * 1.1);
    let p = ui.painter();
    if active {
        p.rect_filled(draw_rect, cr, active_bg);
    } else if hov_t > 0.01 {
        p.rect_filled(
            draw_rect,
            cr,
            lerp_c(Color32::TRANSPARENT, pal.surface_highest, hov_t),
        );
    }
    p.text(
        draw_rect.center(),
        Align2::CENTER_CENTER,
        label,
        FontId::monospace(10.8),
        if active {
            active_fg
        } else {
            lerp_c(pal.on_surface_variant, pal.on_surface, hov_t)
        },
    );
    resp.clicked()
}

fn m3_button(ui: &mut Ui, label: &str, style: M3BtnStyle, height: f32, pal: &M3Palette) -> bool {
    let text = label.to_uppercase();
    let font = FontId::monospace(10.8);
    let galley = ui.fonts(|f| f.layout_no_wrap(text, font, Color32::WHITE));
    let desired = vec2((galley.size().x + 20.0).max(height), height);
    let (rect, resp) = ui.allocate_exact_size(desired, Sense::click());
    let resp = resp.on_hover_cursor(CursorIcon::PointingHand);
    // Ultra-lightweight event-driven animations: egui only repaints during the 60-120ms hover/press
    // transition and uses 0% CPU and 0 extra RAM when idle.
    let hov_t = ui
        .ctx()
        .animate_bool_with_time(resp.id.with("btn_hov"), resp.hovered(), 0.10);
    let press_t = ui
        .ctx()
        .animate_bool_with_time(resp.id.with("btn_prs"), resp.is_pointer_button_down_on(), 0.06);

    let (base_bg, hover_bg, fg, base_stroke, hover_stroke) = match style {
        M3BtnStyle::Filled => (
            pal.primary,
            lerp_c(pal.primary, Color32::WHITE, 0.14),
            pal.on_primary,
            Color32::TRANSPARENT,
            Color32::TRANSPARENT,
        ),
        M3BtnStyle::Tonal => (
            pal.surface_container,
            pal.surface_highest,
            pal.on_surface,
            pal.outline_variant,
            pal.outline,
        ),
        M3BtnStyle::ErrorTonal => (
            pal.error_container,
            lerp_c(pal.error_container, pal.error, 0.18),
            pal.error,
            Color32::from_rgb(58, 20, 23),
            pal.error,
        ),
        M3BtnStyle::Text => (
            Color32::TRANSPARENT,
            pal.surface_highest,
            lerp_c(pal.on_surface_variant, pal.on_surface, hov_t),
            Color32::TRANSPARENT,
            Color32::TRANSPARENT,
        ),
    };

    let bg = lerp_c(
        lerp_c(base_bg, hover_bg, hov_t),
        lerp_c(hover_bg, Color32::BLACK, 0.12),
        press_t,
    );
    let stroke_col = lerp_c(base_stroke, hover_stroke, hov_t);
    let draw_rect = rect.shrink(press_t * 1.2);
    let p = ui.painter();
    if bg.a() > 0 {
        p.rect_filled(draw_rect, CornerRadius::same(2), bg);
    }
    if stroke_col.a() > 0 {
        p.rect_stroke(
            draw_rect,
            CornerRadius::same(2),
            Stroke::new(1.0_f32, stroke_col),
            StrokeKind::Inside,
        );
    }
    let text_pos = pos2(
        draw_rect.center().x - galley.size().x * 0.5,
        draw_rect.center().y - galley.size().y * 0.5,
    );
    p.galley(text_pos, galley, fg);
    resp.clicked()
}

fn icon_button(
    ui: &mut Ui,
    size: Vec2,
    tooltip: &str,
    pal: &M3Palette,
    anim: bool,
    paint_fn: impl FnOnce(&egui::Painter, Rect, bool),
) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    let resp = resp
        .on_hover_cursor(CursorIcon::PointingHand)
        .on_hover_text(tooltip);
    let t = if anim {
        ui.ctx()
            .animate_bool_with_time(resp.id.with("icon_hov"), resp.hovered(), 0.10)
    } else if resp.hovered() {
        1.0
    } else {
        0.0
    };
    let press_t = if anim {
        ui.ctx().animate_bool_with_time(
            resp.id.with("icon_prs"),
            resp.is_pointer_button_down_on(),
            0.06,
        )
    } else {
        0.0
    };
    let draw_rect = rect.shrink(press_t * 1.8);
    if t > 0.01 {
        ui.painter().rect_filled(
            draw_rect,
            CornerRadius::same(2),
            lerp_c(Color32::TRANSPARENT, pal.surface_highest, t),
        );
    }
    paint_fn(ui.painter(), draw_rect, resp.hovered());
    resp
}

fn draw_download_icon_btn(
    ui: &mut Ui,
    state: TrackDownloadState,
    time: f32,
    pal: &M3Palette,
    anim: bool,
) -> bool {
    match state {
        TrackDownloadState::None => icon_button(
            ui,
            vec2(26.0, 26.0),
            "Download for offline playback",
            pal,
            anim,
            |p, r, hov| {
                let col = if hov {
                    pal.on_surface
                } else {
                    pal.on_surface_variant
                };
                paint_download_icon(p, r.center(), 5.8, col);
            },
        )
        .clicked(),
        TrackDownloadState::Queued => icon_button(
            ui,
            vec2(26.0, 26.0),
            "Queued for download (click to remove)",
            pal,
            anim,
            |p, r, hov| {
                if hov {
                    paint_x(p, r.center(), 5.0, pal.primary);
                } else {
                    p.circle_stroke(r.center(), 5.8, Stroke::new(1.3_f32, pal.outline_variant));
                    paint_spinner_arc(p, r.center(), 5.8, time * 2.5, pal.primary);
                }
            },
        )
        .clicked(),
        TrackDownloadState::Downloading(frac) => {
            let pct = (frac * 100.0).round().clamp(0.0, 100.0) as u32;
            icon_button(
                ui,
                vec2(26.0, 26.0),
                &format!("Downloading {pct}% (click to cancel)"),
                pal,
                anim,
                |p, r, hov| {
                    if hov {
                        paint_x(p, r.center(), 5.0, pal.primary);
                    } else {
                        p.circle_stroke(
                            r.center(),
                            6.2,
                            Stroke::new(1.5_f32, pal.surface_highest),
                        );
                        paint_progress_arc(p, r.center(), 6.2, frac.clamp(0.05, 1.0), pal.primary);
                    }
                },
            )
            .clicked()
        }
        TrackDownloadState::Downloaded => {
            icon_button(
                ui,
                vec2(26.0, 26.0),
                "Downloaded (plays offline instantly)",
                pal,
                anim,
                |p, r, _| {
                    paint_check_circle(p, r.center(), 6.4, pal.success);
                },
            );
            false
        }
    }
}

fn paint_m3_linear_progress(ui: &mut Ui, t: f32, pal: &M3Palette) {
    let (bar_rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 3.0), Sense::hover());
    let p = ui.painter();
    p.rect_filled(bar_rect, CornerRadius::same(2), pal.surface_highest);
    let seg_w = (bar_rect.width() * 0.28).max(40.0);
    let phase = (t * 0.95).fract();
    let x0 = bar_rect.left() - seg_w + phase * (bar_rect.width() + seg_w);
    let l = x0.max(bar_rect.left());
    let r = (x0 + seg_w).min(bar_rect.right());
    if r > l {
        p.rect_filled(
            Rect::from_min_max(pos2(l, bar_rect.top()), pos2(r, bar_rect.bottom())),
            CornerRadius::same(2),
            pal.primary,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn m3_slider(
    ui: &mut Ui,
    id_salt: &str,
    width: f32,
    height: f32,
    fraction: f32,
    enabled: bool,
    buffered_frac: Option<f32>,
    loading_shimmer: bool,
    pill_handle: bool,
    pal: &M3Palette,
    anim: bool,
) -> Option<(f32, bool, bool)> {
    let (rect, resp) = ui.allocate_exact_size(
        vec2(width, height),
        if enabled {
            Sense::click_and_drag()
        } else {
            Sense::hover()
        },
    );
    let resp = if enabled {
        resp.on_hover_cursor(CursorIcon::PointingHand)
    } else {
        resp
    };

    let active = enabled && (resp.hovered() || resp.dragged());
    let hover_t = if anim {
        ui.ctx()
            .animate_bool_with_time(Id::new(id_salt).with("hov"), active, 0.12)
    } else if active {
        1.0
    } else {
        0.0
    };
    let pointer_frac = resp
        .interact_pointer_pos()
        .map(|pos| ((pos.x - rect.left()) / rect.width()).clamp(0.0, 1.0));
    let display_frac = if resp.dragged() {
        pointer_frac.unwrap_or(fraction)
    } else {
        fraction
    }
    .clamp(0.0, 1.0);

    let active_h = 2.0 + hover_t;
    let inactive_h = 2.0;
    let cy = rect.center().y;
    let fill_x = rect.left() + rect.width() * display_frac;

    let p = ui.painter();
    let inactive_rect = Rect::from_min_max(
        pos2(rect.left(), cy - inactive_h * 0.5),
        pos2(rect.right(), cy + inactive_h * 0.5),
    );
    p.rect_filled(inactive_rect, CornerRadius::ZERO, HAIRLINE);

    if let Some(bf) = buffered_frac {
        let bf_clamped = bf.clamp(display_frac, 1.0);
        let buf_r = rect.left() + rect.width() * bf_clamped;
        if buf_r > rect.left() + 1.0 {
            p.rect_filled(
                Rect::from_min_max(
                    pos2(rect.left(), cy - inactive_h * 0.5),
                    pos2(buf_r, cy + inactive_h * 0.5),
                ),
                CornerRadius::ZERO,
                HAIRLINE_ACTIVE,
            );
        }
    }

    if loading_shimmer {
        let t = ui.ctx().input(|i| i.time) as f32;
        let seg_w = (rect.width() * 0.28).max(24.0);
        let phase = (t * 0.9).fract();
        let x0 = rect.left() - seg_w + phase * (rect.width() + seg_w);
        let l = x0.max(rect.left());
        let r = (x0 + seg_w).min(rect.right());
        if r > l {
            p.rect_filled(
                Rect::from_min_max(pos2(l, cy - 1.5), pos2(r, cy + 1.5)),
                CornerRadius::ZERO,
                pal.primary,
            );
        }
    }

    if fill_x > rect.left() + 0.5 && enabled {
        let gap = if pill_handle { 2.0 } else { 0.0 };
        let end_x = (fill_x - gap).max(rect.left());
        if end_x > rect.left() {
            p.rect_filled(
                Rect::from_min_max(
                    pos2(rect.left(), cy - active_h * 0.5),
                    pos2(end_x, cy + active_h * 0.5),
                ),
                CornerRadius::ZERO,
                pal.primary,
            );
        }
    }

    if enabled {
        if pill_handle {
            let handle_h = 10.0 + hover_t * 3.0;
            let handle = Rect::from_center_size(pos2(fill_x, cy), vec2(2.5, handle_h));
            p.rect_filled(handle, CornerRadius::ZERO, pal.on_surface);
        } else {
            let side = 7.0 + hover_t * 1.5;
            let handle = Rect::from_center_size(pos2(fill_x, cy), Vec2::splat(side));
            p.rect_filled(handle, CornerRadius::ZERO, pal.on_surface);
        }
    }

    if !enabled {
        return None;
    }
    if resp.dragged() {
        pointer_frac.map(|f| (f, true, false))
    } else if resp.drag_stopped() {
        let f = pointer_frac
            .or_else(|| {
                ui.input(|i| i.pointer.latest_pos())
                    .map(|pos| ((pos.x - rect.left()) / rect.width()).clamp(0.0, 1.0))
            })
            .unwrap_or(fraction);
        Some((f, false, true))
    } else if resp.clicked() {
        pointer_frac.map(|f| (f, false, true))
    } else {
        None
    }
}

// ---- Official IBM Carbon Icon Painters (@carbon/icons 32px -> 64x64 white alpha PNGs) ----

fn paint_carbon(p: &egui::Painter, icon: CarbonIcon, c: egui::Pos2, size: f32, col: Color32) {
    let ctx = p.ctx();
    let ppp = ctx.pixels_per_point().max(1.0);
    let phys_px = (size * ppp).round().clamp(10.0, 96.0) as u32;
    let store = ctx.data(|d| d.get_temp::<Arc<std::sync::Mutex<CarbonIcons>>>(Id::new("kuro_carbon_store")));
    let Some(store) = store else { return };
    let tex_id = {
        let Ok(mut guard) = store.lock() else { return };
        guard.texture_for_px(ctx, icon, phys_px)
    };
    let s = phys_px as f32 / ppp;
    let min_x = ((c.x - s * 0.5) * ppp).round() / ppp;
    let min_y = ((c.y - s * 0.5) * ppp).round() / ppp;
    let rect = Rect::from_min_size(pos2(min_x, min_y), Vec2::splat(s));
    let uv = Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0));
    p.image(tex_id, rect, uv, col);
}

fn paint_sparkle(p: &egui::Painter, c: egui::Pos2, r: f32, col: Color32) {
    paint_carbon(p, CarbonIcon::Star, c, (r * 2.35).max(16.0), col);
}

fn paint_gear_icon(p: &egui::Painter, c: egui::Pos2, r: f32, col: Color32) {
    paint_carbon(p, CarbonIcon::Settings, c, r * 2.25, col);
}

fn paint_check_mark(p: &egui::Painter, c: egui::Pos2, r: f32, col: Color32) {
    paint_carbon(p, CarbonIcon::Check, c, r * 2.3, col);
}

fn paint_play_triangle(p: &egui::Painter, c: egui::Pos2, r: f32, col: Color32) {
    paint_carbon(p, CarbonIcon::Play, c, r * 2.2, col);
}

fn paint_pause_bars(p: &egui::Painter, c: egui::Pos2, r: f32, col: Color32) {
    paint_carbon(p, CarbonIcon::Pause, c, r * 2.2, col);
}

fn paint_skip(p: &egui::Painter, c: egui::Pos2, r: f32, forward: bool, col: Color32) {
    let icon = if forward {
        CarbonIcon::Next
    } else {
        CarbonIcon::Prev
    };
    paint_carbon(p, icon, c, r * 2.2, col);
}

fn paint_shuffle(p: &egui::Painter, c: egui::Pos2, r: f32, col: Color32) {
    paint_carbon(p, CarbonIcon::Shuffle, c, r * 2.2, col);
}

fn paint_infinity(p: &egui::Painter, c: egui::Pos2, r: f32, col: Color32) {
    paint_carbon(p, CarbonIcon::Radio, c, (r * 2.5).max(15.0), col);
}

fn paint_repeat(p: &egui::Painter, c: egui::Pos2, r: f32, one: bool, col: Color32) {
    let icon = if one {
        CarbonIcon::RepeatOne
    } else {
        CarbonIcon::Repeat
    };
    paint_carbon(p, icon, c, r * 2.2, col);
}

fn paint_heart(p: &egui::Painter, c: egui::Pos2, r: f32, filled: bool, col: Color32) {
    let icon = if filled {
        CarbonIcon::FavoriteFilled
    } else {
        CarbonIcon::Favorite
    };
    paint_carbon(p, icon, c, r * 2.25, col);
}

fn paint_search_icon(p: &egui::Painter, c: egui::Pos2, r: f32, col: Color32) {
    paint_carbon(p, CarbonIcon::Search, c, r * 2.25, col);
}

fn paint_playlists_icon(p: &egui::Painter, c: egui::Pos2, r: f32, col: Color32) {
    paint_carbon(p, CarbonIcon::Playlists, c, r * 2.3, col);
}

#[allow(clippy::too_many_arguments)]
fn np_icon_pill(
    ui: &mut Ui,
    id_salt: &str,
    tooltip: &str,
    active: bool,
    danger: bool,
    pal: &M3Palette,
    anim: bool,
    paint_icon: impl FnOnce(&egui::Painter, egui::Pos2, Color32),
) -> bool {
    let (rect, resp) = ui.allocate_exact_size(vec2(40.0, 34.0), Sense::click());
    let resp = resp
        .on_hover_cursor(CursorIcon::PointingHand)
        .on_hover_text(tooltip);
    let hov = if anim {
        ui.ctx()
            .animate_bool_with_time(Id::new(id_salt).with("hov"), resp.hovered(), 0.10)
    } else if resp.hovered() {
        1.0
    } else {
        0.0
    };
    let bg = if active {
        pal.surface_highest
    } else if danger && resp.hovered() {
        pal.error_soft_bg
    } else {
        lerp_c(pal.surface_container, pal.surface_highest, hov)
    };
    let fg = if active {
        pal.on_surface
    } else if danger && resp.hovered() {
        pal.error
    } else if resp.hovered() {
        pal.on_surface
    } else {
        pal.on_surface_variant
    };
    let p = ui.painter();
    p.rect_filled(rect, CornerRadius::same(2), bg);
    p.rect_stroke(
        rect,
        CornerRadius::same(2),
        Stroke::new(
            1.0_f32,
            if active {
                pal.primary
            } else if resp.hovered() {
                HAIRLINE_ACTIVE
            } else {
                HAIRLINE
            },
        ),
        StrokeKind::Inside,
    );
    paint_icon(p, rect.center(), fg);
    resp.clicked()
}

fn paint_add_queue_icon(p: &egui::Painter, c: egui::Pos2, r: f32, col: Color32) {
    paint_carbon(p, CarbonIcon::AddQueue, c, r * 2.4, col);
}

fn paint_queue_icon(p: &egui::Painter, c: egui::Pos2, r: f32, col: Color32) {
    paint_carbon(p, CarbonIcon::Queue, c, (r * 2.45).max(14.5), col);
}

fn paint_speaker(p: &egui::Painter, c: egui::Pos2, r: f32, vol: u8, col: Color32) {
    let icon = if vol == 0 {
        CarbonIcon::VolumeMute
    } else if vol < 45 {
        CarbonIcon::VolumeDown
    } else {
        CarbonIcon::VolumeUp
    };
    paint_carbon(p, icon, c, r * 2.35, col);
}

fn paint_video_icon(p: &egui::Painter, c: egui::Pos2, r: f32, col: Color32) {
    paint_carbon(p, CarbonIcon::Video, c, r * 2.45, col);
}

fn paint_music_note(p: &egui::Painter, c: egui::Pos2, r: f32, col: Color32) {
    paint_carbon(p, CarbonIcon::Music, c, r * 2.2, col);
}

fn paint_equalizer(p: &egui::Painter, c: egui::Pos2, h: f32, t: f32, col: Color32) {
    let w = 2.6;
    let gap = 2.0;
    let total = 3.0 * w + 2.0 * gap;
    let mut x = c.x - total * 0.5;
    for i in 0..3 {
        let wave = ((t * 5.2 + i as f32 * 1.7).sin() * 0.5 + 0.5).max(0.2);
        let bh = h * wave;
        p.rect_filled(
            Rect::from_min_size(pos2(x, c.y + h * 0.5 - bh), vec2(w, bh)),
            CornerRadius::ZERO,
            col,
        );
        x += w + gap;
    }
}

fn paint_download_icon(p: &egui::Painter, c: egui::Pos2, r: f32, col: Color32) {
    paint_carbon(p, CarbonIcon::Download, c, r * 2.35, col);
}

fn paint_check_circle(p: &egui::Painter, c: egui::Pos2, r: f32, col: Color32) {
    paint_carbon(p, CarbonIcon::CheckCircle, c, r * 2.3, col);
}

fn paint_progress_arc(p: &egui::Painter, c: egui::Pos2, r: f32, frac: f32, col: Color32) {
    let segs = 16;
    let span = TAU * frac.clamp(0.0, 1.0);
    let start = -PI * 0.5;
    let mut pts = Vec::with_capacity(segs + 1);
    for i in 0..=segs {
        let a = start + (i as f32 / segs as f32) * span;
        pts.push(pos2(c.x + a.cos() * r, c.y + a.sin() * r));
    }
    p.add(egui::Shape::line(pts, Stroke::new(1.8_f32, col)));
}

fn paint_plus(p: &egui::Painter, c: egui::Pos2, r: f32, col: Color32) {
    paint_carbon(p, CarbonIcon::Add, c, (r * 3.1).max(16.0), col);
}

fn paint_dislike_icon(p: &egui::Painter, c: egui::Pos2, r: f32, col: Color32) {
    paint_carbon(p, CarbonIcon::Ban, c, (r * 2.5).max(14.5), col);
}

fn paint_x(p: &egui::Painter, c: egui::Pos2, r: f32, col: Color32) {
    paint_carbon(p, CarbonIcon::Close, c, (r * 2.9).max(14.0), col);
}

fn paint_chevron(p: &egui::Painter, c: egui::Pos2, r: f32, down: bool, col: Color32) {
    let icon = if down {
        CarbonIcon::ChevronDown
    } else {
        CarbonIcon::ChevronUp
    };
    paint_carbon(p, icon, c, r * 2.35, col);
}

fn paint_spinner_arc(p: &egui::Painter, c: egui::Pos2, r: f32, angle: f32, col: Color32) {
    let segs = 12;
    let span = PI * 0.85;
    let mut pts = Vec::with_capacity(segs + 1);
    for i in 0..=segs {
        let a = angle + (i as f32 / segs as f32) * span;
        pts.push(pos2(c.x + a.cos() * r, c.y + a.sin() * r));
    }
    p.add(egui::Shape::line(pts, Stroke::new(2.2_f32, col)));
}

fn format_bytes(bytes: u64) -> String {
    if bytes == 0 {
        "0 MB".to_string()
    } else if bytes < 1024 * 1024 {
        format!("{} KB", (bytes as f64 / 1024.0).round() as u64)
    } else {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    }
}

// ---- Theme & Fonts ----

fn load_system_fonts(ctx: &egui::Context) -> bool {
    let mut fonts = FontDefinitions::default();
    let mut loaded_regular = false;
    let mut loaded_bold = false;

    // Prefer modern Windows 11 Segoe UI Variable (1.77 MB), fallback to segoeui.ttf (0.94 MB).
    for path in [
        r"C:\Windows\Fonts\SegUIVar.ttf",
        r"C:\Windows\Fonts\segoeui.ttf",
    ] {
        if let Ok(bytes) = std::fs::read(path) {
            fonts
                .font_data
                .insert("segoe_ui".to_owned(), Arc::new(FontData::from_owned(bytes)));
            for fam in fonts.families.values_mut() {
                fam.retain(|n| n != "Ubuntu-Light");
            }
            fonts
                .families
                .entry(FontFamily::Proportional)
                .or_default()
                .insert(0, "segoe_ui".to_owned());
            fonts.font_data.remove("Ubuntu-Light");
            loaded_regular = true;
            break;
        }
    }

    // Prefer clean M3 Semibold (seguisb.ttf, 0.95 MB), fallback to Bold (segoeuib.ttf).
    for path in [
        r"C:\Windows\Fonts\seguisb.ttf",
        r"C:\Windows\Fonts\segoeuib.ttf",
    ] {
        if let Ok(bytes) = std::fs::read(path) {
            fonts.font_data.insert(
                "segoe_ui_bold".to_owned(),
                Arc::new(FontData::from_owned(bytes)),
            );
            let mut fam = vec!["segoe_ui_bold".to_owned()];
            if loaded_regular {
                fam.push("segoe_ui".to_owned());
            }
            fam.extend(
                fonts
                    .families
                    .get(&FontFamily::Proportional)
                    .cloned()
                    .unwrap_or_default(),
            );
            fonts
                .families
                .insert(FontFamily::Name("semibold".into()), fam);
            loaded_bold = true;
            break;
        }
    }

    // Load native Windows Monospace font (CascadiaMono / Consolas) for technical timecodes & CAPS
    for path in [
        r"C:\Windows\Fonts\CascadiaMono.ttf",
        r"C:\Windows\Fonts\consola.ttf",
    ] {
        if let Ok(bytes) = std::fs::read(path) {
            fonts.font_data.insert(
                "win_mono".to_owned(),
                Arc::new(FontData::from_owned(bytes)),
            );
            fonts
                .families
                .entry(FontFamily::Monospace)
                .or_default()
                .insert(0, "win_mono".to_owned());
            break;
        }
    }

    if loaded_regular || loaded_bold {
        let mut fallback_keys: Vec<String> = Vec::new();
        if let Ok(bytes) = std::fs::read(r"C:\Windows\Fonts\seguisym.ttf") {
            fonts.font_data.insert(
                "segoe_sym".to_owned(),
                Arc::new(FontData::from_owned(bytes)),
            );
            fallback_keys.push("segoe_sym".to_owned());
        }
        // Prefer lighter msgothic.ttc (8.5 MB) over 13.2 MB YuGothR.ttc to keep RAM low.
        for (key, path) in [
            ("ms_gothic", r"C:\Windows\Fonts\msgothic.ttc"),
            ("yu_gothic", r"C:\Windows\Fonts\YuGothR.ttc"),
        ] {
            if let Ok(bytes) = std::fs::read(path) {
                fonts
                    .font_data
                    .insert(key.to_owned(), Arc::new(FontData::from_owned(bytes)));
                fallback_keys.push(key.to_owned());
                break;
            }
        }
        for key in &fallback_keys {
            fonts
                .families
                .entry(FontFamily::Proportional)
                .or_default()
                .push(key.clone());
            fonts
                .families
                .entry(FontFamily::Monospace)
                .or_default()
                .push(key.clone());
            if loaded_bold {
                fonts
                    .families
                    .entry(FontFamily::Name("semibold".into()))
                    .or_default()
                    .push(key.clone());
            }
        }
        ctx.set_fonts(fonts);
    }
    loaded_bold
}

fn apply_m3_visuals(ctx: &egui::Context, pal: &M3Palette) {
    let mut visuals = egui::Visuals::dark();
    visuals.panel_fill = OLED_BLACK;
    visuals.window_fill = pal.surface_container;
    visuals.window_stroke = Stroke::new(1.0_f32, HAIRLINE);
    visuals.extreme_bg_color = OLED_BLACK;
    visuals.override_text_color = Some(pal.on_surface);
    visuals.selection.bg_fill = pal.surface_highest;
    visuals.selection.stroke = Stroke::new(1.0_f32, pal.primary);

    visuals.widgets.noninteractive.bg_fill = pal.surface_container;
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, HAIRLINE);
    visuals.widgets.noninteractive.corner_radius = CornerRadius::same(2);

    visuals.widgets.inactive.bg_fill = pal.surface_container;
    visuals.widgets.inactive.bg_stroke = Stroke::new(1.0_f32, HAIRLINE);
    visuals.widgets.inactive.corner_radius = CornerRadius::same(2);

    visuals.widgets.hovered.bg_fill = pal.surface_highest;
    visuals.widgets.hovered.bg_stroke = Stroke::new(1.0_f32, HAIRLINE_ACTIVE);
    visuals.widgets.hovered.corner_radius = CornerRadius::same(2);

    visuals.widgets.active.bg_fill = pal.surface_highest;
    visuals.widgets.active.bg_stroke = Stroke::new(1.0_f32, pal.primary);
    visuals.widgets.active.corner_radius = CornerRadius::same(2);

    ctx.set_visuals(visuals);
}

fn paint_link_icon(p: &egui::Painter, c: egui::Pos2, r: f32, col: Color32) {
    paint_carbon(p, CarbonIcon::Link, c, r * 2.4, col);
}

fn paint_profile_icon(p: &egui::Painter, c: egui::Pos2, r: f32, col: Color32) {
    let s = Stroke::new(1.5_f32, col);
    p.circle_stroke(pos2(c.x, c.y - r * 0.36), r * 0.38, s);
    let mut pts = Vec::with_capacity(11);
    for i in 0..=10 {
        let a = std::f32::consts::PI * (1.0 - i as f32 / 10.0);
        pts.push(pos2(
            c.x + a.cos() * r * 0.85,
            c.y + r * 0.85 - a.sin() * r * 0.52,
        ));
    }
    p.add(egui::Shape::line(pts, s));
}

fn draw_library_search_bar(ui: &mut Ui, query: &mut String, hint: &str, pal: &M3Palette) {
    Frame::NONE
        .fill(pal.surface_container)
        .stroke(Stroke::new(1.0_f32, HAIRLINE))
        .corner_radius(CornerRadius::same(2))
        .inner_margin(Margin::symmetric(10, 6))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                let (ir, _) = ui.allocate_exact_size(Vec2::splat(16.0), Sense::hover());
                paint_search_icon(ui.painter(), ir.center(), 6.5, pal.text_dim);
                let has_text = !query.is_empty();
                let w = (ui.available_width() - if has_text { 28.0 } else { 4.0 }).max(80.0);
                ui.add_sized(
                    [w, 20.0],
                    TextEdit::singleline(query)
                        .frame(false)
                        .font(FontId::proportional(12.5))
                        .hint_text(hint),
                );
                if has_text
                    && m3_button(ui, "×", M3BtnStyle::Text, 22.0, pal)
                {
                    query.clear();
                }
            });
        });
}

fn truncate_text(s: &str, max_chars: usize) -> String {
    let count = s.chars().count();
    if count <= max_chars {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max_chars.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}
