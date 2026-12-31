use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Read};
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

#[cfg(windows)]
use std::os::windows::process::CommandExt;

use crate::downloader::find_existing_ytdlp;
pub use crate::models::{ForYouFeed, ForYouMix, PlaylistSearchResult, ProfileSearchResult};
use crate::models::{MediaSource, SearchSource, TasteSnapshot, Track};
use crate::storage::{
    data_dir, downloads_dir, indexed_owner_of_filename, local_track_path,
    register_downloaded_file, sanitize_track_id,
};

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

const STREAM_CACHE_TTL: Duration = Duration::from_secs(3 * 60 * 60);
const STREAM_CACHE_MAX_ENTRIES: usize = 64;
const COOKIE_CACHE_TTL: Duration = Duration::from_secs(30 * 60);

/// Supported browser identifiers for `yt-dlp --cookies-from-browser`.
pub const COOKIE_BROWSERS: &[(&str, &str)] = &[
    ("", "Off"),
    ("chrome", "Chrome"),
    ("edge", "Edge"),
    ("firefox", "Firefox"),
    ("brave", "Brave"),
    ("opera", "Opera"),
];

/// Direct media stream URL(s) resolved by `yt-dlp -g`.
/// For audio-only (or muxed video), `audio_url` is `None`.
/// For separate video+audio streams, `primary_url` is video and `audio_url` is audio.
#[derive(Debug, Clone)]
pub struct ResolvedStream {
    pub primary_url: String,
    pub audio_url: Option<String>,
}

type StreamCacheMap = HashMap<(String, bool), (ResolvedStream, Instant)>;

fn stream_cache() -> &'static Mutex<StreamCacheMap> {
    static CACHE: OnceLock<Mutex<StreamCacheMap>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn global_proxy() -> &'static Mutex<Option<String>> {
    static PROXY: OnceLock<Mutex<Option<String>>> = OnceLock::new();
    PROXY.get_or_init(|| Mutex::new(None))
}

/// Sets the global proxy used by all `yt-dlp` invocations and thumbnail fetches.
/// Clears the in-memory stream URL cache whenever the proxy value changes.
pub fn set_global_proxy(proxy: Option<String>) {
    let normalized = proxy.and_then(|s| {
        let t = s.trim().to_string();
        if t.is_empty() {
            None
        } else {
            Some(t)
        }
    });
    let changed = if let Ok(mut slot) = global_proxy().lock() {
        if *slot != normalized {
            *slot = normalized;
            true
        } else {
            false
        }
    } else {
        false
    };
    if changed {
        if let Ok(mut cache) = stream_cache().lock() {
            cache.clear();
        }
    }
}

pub fn get_global_proxy() -> Option<String> {
    global_proxy().lock().ok().and_then(|g| g.clone())
}

fn global_cookies_file() -> &'static Mutex<Option<String>> {
    static COOKIES_FILE: OnceLock<Mutex<Option<String>>> = OnceLock::new();
    COOKIES_FILE.get_or_init(|| Mutex::new(None))
}

pub fn set_global_cookies_file(path: Option<String>) {
    let normalized = path.and_then(|s| {
        let t = s.trim().to_string();
        if t.is_empty() { None } else { Some(t) }
    });
    if let Ok(mut g) = global_cookies_file().lock() {
        *g = normalized;
    }
    crate::fast_tv::reset_cache();
}

pub fn get_global_cookies_file() -> Option<String> {
    global_cookies_file().lock().ok().and_then(|g| g.clone())
}

fn global_sc_token() -> &'static Mutex<Option<String>> {
    static SC_TOKEN: OnceLock<Mutex<Option<String>>> = OnceLock::new();
    SC_TOKEN.get_or_init(|| Mutex::new(None))
}

pub fn set_global_sc_token(token: Option<String>) {
    let normalized = token.and_then(|s| {
        let t = s.trim().trim_start_matches("OAuth ").trim().to_string();
        if t.is_empty() { None } else { Some(t) }
    });
    if let Ok(mut g) = global_sc_token().lock() {
        *g = normalized;
    }
}

pub fn get_global_sc_token() -> Option<String> {
    global_sc_token().lock().ok().and_then(|g| g.clone())
}

/// Resolves the active proxy and source label (`"manual"`, `"auto"`, or `"direct"`).
pub fn resolve_effective_proxy(
    auto_proxy: bool,
    manual_enabled: bool,
    manual_url: &str,
) -> (Option<String>, &'static str) {
    if manual_enabled {
        (crate::models::normalize_proxy(true, manual_url), "manual")
    } else if auto_proxy {
        (detect_system_proxy(), "auto")
    } else {
        (None, "direct")
    }
}

/// Auto-detects an active proxy via:
/// 1. Windows WinINet registry (`ProxyEnable` + `ProxyServer`)
/// 2. Standard proxy env vars (`HTTPS_PROXY`, `HTTP_PROXY`, `ALL_PROXY`)
/// 3. Fast 60ms TCP probe of common local HTTP proxy ports (Happ/Clash/v2rayN/NekoBox).
pub fn detect_system_proxy() -> Option<String> {
    #[cfg(windows)]
    if let Some(p) = detect_wininet_proxy() {
        return Some(p);
    }

    for var in [
        "HTTPS_PROXY",
        "HTTP_PROXY",
        "ALL_PROXY",
        "https_proxy",
        "http_proxy",
        "all_proxy",
    ] {
        if let Ok(val) = std::env::var(var) {
            if let Some(norm) = crate::models::normalize_proxy(true, &val) {
                return Some(norm);
            }
        }
    }

    // Probe common local HTTP proxy ports (skip 10808 socks port where Happ may hang).
    for port in [10809u16, 7890, 2081, 2080] {
        let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
        if std::net::TcpStream::connect_timeout(&addr, Duration::from_millis(60)).is_ok() {
            return Some(format!("http://127.0.0.1:{port}"));
        }
    }

    None
}

#[cfg(windows)]
fn detect_wininet_proxy() -> Option<String> {
    let mut cmd = Command::new("reg.exe");
    cmd.args([
        "query",
        r"HKCU\Software\Microsoft\Windows\CurrentVersion\Internet Settings",
    ])
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::null())
    .creation_flags(CREATE_NO_WINDOW);

    let output = cmd.output().ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let mut enabled = false;
    let mut server: Option<String> = None;

    for line in text.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("ProxyEnable") {
            let val = rest.split_whitespace().last().unwrap_or("");
            enabled = val == "0x1" || val == "1";
        } else if let Some(rest) = trimmed.strip_prefix("ProxyServer") {
            // Line format: "ProxyServer    REG_SZ    <value>"
            if let Some(pos) = rest.find("REG_SZ") {
                let val = rest[pos + 6..].trim();
                if !val.is_empty() {
                    server = Some(val.to_string());
                }
            }
        }
    }

    if !enabled {
        return None;
    }
    let raw = server?;
    parse_wininet_proxy_server(&raw)
}

#[cfg(windows)]
fn parse_wininet_proxy_server(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if !trimmed.contains('=') {
        return crate::models::normalize_proxy(true, trimmed);
    }

    let mut https_val: Option<&str> = None;
    let mut http_val: Option<&str> = None;
    let mut socks_val: Option<&str> = None;
    for part in trimmed.split(';') {
        let Some((scheme, addr)) = part.split_once('=') else {
            continue;
        };
        let addr = addr.trim();
        if addr.is_empty() {
            continue;
        }
        match scheme.trim().to_ascii_lowercase().as_str() {
            "https" => https_val = Some(addr),
            "http" => http_val = Some(addr),
            "socks" | "socks5" => socks_val = Some(addr),
            _ => {}
        }
    }

    if let Some(v) = https_val.or(http_val) {
        return crate::models::normalize_proxy(true, v);
    }
    if let Some(v) = socks_val {
        let with_scheme = if v.contains("://") {
            v.to_string()
        } else {
            format!("socks5h://{v}")
        };
        return crate::models::normalize_proxy(true, &with_scheme);
    }
    None
}

fn cached_js_runtime() -> Option<String> {
    detect_js_runtime()
}

fn cookie_export_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

fn active_resolve_pid() -> &'static Mutex<Option<u32>> {
    static PID: OnceLock<Mutex<Option<u32>>> = OnceLock::new();
    PID.get_or_init(|| Mutex::new(None))
}

static ACTIVE_RESOLVE_GEN: AtomicU64 = AtomicU64::new(0);

/// Cancels any currently running foreground `resolve_stream` `yt-dlp.exe` process tree.
/// Does NOT affect background `prefetch_stream` calls.
pub fn cancel_active_resolve() {
    ACTIVE_RESOLVE_GEN.fetch_add(1, Ordering::SeqCst);
    let pid = active_resolve_pid().lock().ok().and_then(|mut g| g.take());
    if let Some(p) = pid {
        kill_process_tree(p);
    }
}

fn kill_process_tree(pid: u32) {
    let mut cmd = Command::new("taskkill.exe");
    cmd.args(["/F", "/T", "/PID", &pid.to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    let _ = cmd.status();
}

fn is_foreground_resolve_active() -> bool {
    active_resolve_pid()
        .lock()
        .ok()
        .and_then(|g| *g)
        .is_some()
}

fn ytdlp_cache_dir() -> std::path::PathBuf {
    let dir = data_dir().join("ytdlp-cache");
    let _ = std::fs::create_dir_all(&dir);
    dir
}

pub fn active_cookies_txt_path(cookies_browser: Option<&str>) -> Option<std::path::PathBuf> {
    if let Some(p) = get_global_cookies_file() {
        let pb = std::path::PathBuf::from(p);
        if pb.is_file() {
            return Some(pb);
        }
    }
    if let Some(b) = cookies_browser.map(str::trim).filter(|b| !b.is_empty()) {
        let cached = cached_browser_cookies_path(b);
        if cached.is_file() {
            return Some(cached);
        }
    }
    let fallback = data_dir().join("cookies.txt");
    if fallback.is_file() {
        return Some(fallback);
    }
    None
}

fn cached_browser_cookies_path(browser: &str) -> std::path::PathBuf {
    let safe: String = browser
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .collect();
    data_dir().join(format!(".cookies-{safe}.txt"))
}

fn is_fresh_cookie_file(path: &std::path::Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if meta.len() < 16 {
        return false;
    }
    meta.modified()
        .ok()
        .and_then(|m| m.elapsed().ok())
        .is_some_and(|age| age < COOKIE_CACHE_TTL)
}

fn invalidate_cached_browser_cookies(browser: &str) {
    let path = cached_browser_cookies_path(browser);
    let _ = std::fs::remove_file(path);
}

fn get_cached_stream(url: &str, video_enabled: bool) -> Option<ResolvedStream> {
    let key = (url.trim().to_string(), video_enabled);
    let mut cache = stream_cache().lock().ok()?;
    if let Some((stream, inserted_at)) = cache.get(&key) {
        if inserted_at.elapsed() < STREAM_CACHE_TTL {
            return Some(stream.clone());
        }
        cache.remove(&key);
    }
    None
}

fn put_cached_stream(url: &str, video_enabled: bool, stream: ResolvedStream) {
    let Ok(mut cache) = stream_cache().lock() else {
        return;
    };
    cache.retain(|_, (_, ts)| ts.elapsed() < STREAM_CACHE_TTL);
    if cache.len() >= STREAM_CACHE_MAX_ENTRIES {
        if let Some(oldest_key) = cache
            .iter()
            .min_by_key(|(_, (_, ts))| *ts)
            .map(|(k, _)| k.clone())
        {
            cache.remove(&oldest_key);
        }
    }
    cache.insert(
        (url.trim().to_string(), video_enabled),
        (stream, Instant::now()),
    );
}

/// Removes a cached stream URL (e.g. after an expired link playback error).
pub fn invalidate_cached_stream(url: &str, video_enabled: bool) {
    let effective_video = video_enabled && !is_soundcloud_url(url);
    if let Ok(mut cache) = stream_cache().lock() {
        cache.remove(&(url.trim().to_string(), effective_video));
    }
}

/// Resolves a track stream into the in-memory cache if not already fresh.
/// Safe to invoke from a background thread; yields/skips if a foreground resolve is active.
pub fn prefetch_stream(url: &str, video_enabled: bool, cookies_browser: Option<&str>) {
    let u = url.trim();
    if u.is_empty() || is_foreground_resolve_active() {
        return;
    }
    let effective_video = video_enabled && !is_soundcloud_url(u);
    if get_cached_stream(u, effective_video).is_some() {
        return;
    }
    let _ = resolve_stream_internal(u, effective_video, cookies_browser, false);
}

/// Returns the yt-dlp format selector string.
/// Audio-only stays minimal; video mode prefers <=480p mp4+m4a for smooth hwdec.
pub fn ytdl_format(video_enabled: bool) -> &'static str {
    if video_enabled {
        "bestvideo[height<=480][ext=mp4]+bestaudio[ext=m4a]/bestvideo[height<=480]+bestaudio/best[height<=480]/best"
    } else {
        "bestaudio/best"
    }
}

/// SoundCloud format selector: prefers single-stream progressive HTTP audio over
/// multi-segment HLS `.m3u8` to minimize stalls and `loading failed` errors.
pub fn soundcloud_format() -> &'static str {
    "http_mp3_1_0/http_aac_1_0/bestaudio[protocol=https]/bestaudio[protocol^=http]/bestaudio/best"
}

pub fn is_soundcloud_url(url: &str) -> bool {
    let lower = url.trim().to_ascii_lowercase();
    lower.contains("soundcloud.com/")
        || lower.starts_with("soundcloud.com")
        || lower.contains("m.soundcloud.com")
        || lower.contains("on.soundcloud.com")
}

pub fn is_url(input: &str) -> bool {
    let s = input.trim().to_ascii_lowercase();
    s.starts_with("http://")
        || s.starts_with("https://")
        || s.starts_with("youtu.be/")
        || s.starts_with("soundcloud.com/")
        || s.starts_with("m.soundcloud.com/")
        || s.starts_with("on.soundcloud.com/")
}

#[allow(dead_code)]
pub fn search_or_resolve(input: &str) -> Result<Vec<Track>, String> {
    search_or_resolve_source(input, SearchSource::YouTube, None)
}

#[allow(dead_code)]
pub fn search_or_resolve_with_cookies(
    input: &str,
    cookies_browser: Option<&str>,
) -> Result<Vec<Track>, String> {
    search_or_resolve_source(input, SearchSource::YouTube, cookies_browser)
}

pub fn search_or_resolve_source(
    input: &str,
    search_source: SearchSource,
    cookies_browser: Option<&str>,
) -> Result<Vec<Track>, String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    if is_url(trimmed) {
        let lower = trimmed.to_ascii_lowercase();
        let mut url = if lower.starts_with("youtu.be/")
            || lower.starts_with("soundcloud.com/")
            || lower.starts_with("m.soundcloud.com/")
            || lower.starts_with("on.soundcloud.com/")
        {
            format!("https://{trimmed}")
        } else {
            trimmed.to_string()
        };
        if url.to_ascii_lowercase().contains("://m.soundcloud.com/") {
            url = url
                .replace("://m.soundcloud.com/", "://soundcloud.com/")
                .replace("://M.SOUNDCLOUD.COM/", "://soundcloud.com/");
        }
        if is_soundcloud_url(&url) {
            resolve_url_for_source(&url, MediaSource::SoundCloud, None)
        } else {
            resolve_url_for_source(&url, MediaSource::YouTube, cookies_browser)
        }
    } else {
        match search_source {
            SearchSource::All => search_all_interleaved(trimmed, cookies_browser),
            SearchSource::SoundCloud => search_soundcloud(trimmed),
            SearchSource::YouTube => search_youtube_with_cookies(trimmed, cookies_browser),
        }
    }
}

fn search_all_interleaved(
    query: &str,
    cookies_browser: Option<&str>,
) -> Result<Vec<Track>, String> {
    let (yt_res, sc_res) = std::thread::scope(|s| {
        let yt = s.spawn(|| search_youtube_limit(query, 6, cookies_browser));
        let sc = s.spawn(|| search_soundcloud_limit(query, 6));
        let yt_out = yt
            .join()
            .unwrap_or_else(|_| Err("YouTube search thread panicked".to_string()));
        let sc_out = sc
            .join()
            .unwrap_or_else(|_| Err("SoundCloud search thread panicked".to_string()));
        (yt_out, sc_out)
    });

    match (yt_res, sc_res) {
        (Ok(yt), Ok(sc)) => {
            let mut merged = Vec::with_capacity(yt.len() + sc.len());
            let mut yt_it = yt.into_iter();
            let mut sc_it = sc.into_iter();
            loop {
                match (yt_it.next(), sc_it.next()) {
                    (Some(a), Some(b)) => {
                        merged.push(a);
                        merged.push(b);
                    }
                    (Some(a), None) => merged.push(a),
                    (None, Some(b)) => merged.push(b),
                    (None, None) => break,
                }
            }
            Ok(merged)
        }
        (Ok(yt), Err(_)) => Ok(yt),
        (Err(_), Ok(sc)) => Ok(sc),
        (Err(e1), Err(e2)) => Err(format!("YouTube: {e1} | SoundCloud: {e2}")),
    }
}

#[allow(dead_code)]
pub fn search_youtube(query: &str) -> Result<Vec<Track>, String> {
    search_youtube_with_cookies(query, None)
}

pub fn search_youtube_with_cookies(
    query: &str,
    cookies_browser: Option<&str>,
) -> Result<Vec<Track>, String> {
    search_youtube_limit(query, 10, cookies_browser)
}

fn search_youtube_limit(
    query: &str,
    limit: usize,
    cookies_browser: Option<&str>,
) -> Result<Vec<Track>, String> {
    let q = query.trim();
    if q.is_empty() {
        return Ok(Vec::new());
    }
    run_ytdlp_json_lines(
        &[
            "--flat-playlist",
            "--dump-json",
            "--no-warnings",
            &format!("ytsearch{limit}:{q}"),
        ],
        MediaSource::YouTube,
        cookies_browser,
        true,
    )
}

pub fn search_soundcloud(query: &str) -> Result<Vec<Track>, String> {
    search_soundcloud_limit(query, 10)
}

/// Searches YouTube playlists (`sp=EgIQAw==`) and/or SoundCloud sets (`/search/sets`).
/// When `source` is `SearchSource::All`, queries both in parallel and interleaves results.
pub fn search_playlists(
    query: &str,
    source: SearchSource,
    cookies_browser: Option<&str>,
) -> Result<Vec<PlaylistSearchResult>, String> {
    let q = query.trim();
    if q.is_empty() {
        return Ok(Vec::new());
    }

    match source {
        SearchSource::YouTube => search_youtube_playlists(q, cookies_browser),
        SearchSource::SoundCloud => search_soundcloud_playlists(q),
        SearchSource::All => {
            let (yt_res, sc_res) = std::thread::scope(|s| {
                let yt = s.spawn(|| search_youtube_playlists(q, cookies_browser));
                let sc = s.spawn(|| search_soundcloud_playlists(q));
                let yt_out = yt
                    .join()
                    .unwrap_or_else(|_| Err("YouTube playlist search thread panicked".to_string()));
                let sc_out = sc.join().unwrap_or_else(|_| {
                    Err("SoundCloud playlist search thread panicked".to_string())
                });
                (yt_out, sc_out)
            });

            match (yt_res, sc_res) {
                (Ok(yt), Ok(sc)) => {
                    let mut merged = Vec::with_capacity(yt.len() + sc.len());
                    let mut yt_it = yt.into_iter();
                    let mut sc_it = sc.into_iter();
                    loop {
                        match (yt_it.next(), sc_it.next()) {
                            (Some(a), Some(b)) => {
                                merged.push(a);
                                merged.push(b);
                            }
                            (Some(a), None) => merged.push(a),
                            (None, Some(b)) => merged.push(b),
                            (None, None) => break,
                        }
                    }
                    Ok(merged)
                }
                (Ok(yt), Err(_)) => Ok(yt),
                (Err(_), Ok(sc)) => Ok(sc),
                (Err(e1), Err(e2)) => Err(format!("YouTube: {e1} | SoundCloud: {e2}")),
            }
        }
    }
}

fn percent_encode_query(s: &str) -> String {
    let mut out = String::with_capacity(s.len() * 2);
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            b' ' => out.push_str("%20"),
            _ => {
                use std::fmt::Write;
                let _ = write!(out, "%{b:02X}");
            }
        }
    }
    out
}

fn search_youtube_playlists(
    query: &str,
    cookies_browser: Option<&str>,
) -> Result<Vec<PlaylistSearchResult>, String> {
    let encoded = percent_encode_query(query);
    let url = format!("https://www.youtube.com/results?search_query={encoded}&sp=EgIQAw%3D%3D");
    run_ytdlp_playlist_search(&url, MediaSource::YouTube, cookies_browser, true)
}

fn search_soundcloud_playlists(query: &str) -> Result<Vec<PlaylistSearchResult>, String> {
    let encoded = percent_encode_query(query);
    let mut cid = get_soundcloud_client_id(false)?;
    let url = format!(
        "https://api-v2.soundcloud.com/search/playlists?q={encoded}&limit=15&client_id={cid}"
    );
    let body = match sc_curl_get(&url, 12) {
        Ok(b) => b,
        Err(first_err) => {
            if first_err.contains("401") || first_err.contains("403") {
                cid = get_soundcloud_client_id(true)?;
                let retry_url = format!(
                    "https://api-v2.soundcloud.com/search/playlists?q={encoded}&limit=15&client_id={cid}"
                );
                sc_curl_get(&retry_url, 12)?
            } else {
                return Err(first_err);
            }
        }
    };
    parse_soundcloud_api_playlists(&body)
}

fn sc_curl_get(url: &str, timeout_secs: u32) -> Result<String, String> {
    let mut cmd = Command::new("curl.exe");
    cmd.args([
        "-fsSL",
        "--ipv4",
        "--ssl-no-revoke",
        "--max-time",
        &timeout_secs.to_string(),
        "-A",
        "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36",
    ]);
    if let Some(proxy) = get_global_proxy() {
        cmd.arg("-x").arg(proxy);
    }
    if let Some(tok) = get_global_sc_token() {
        cmd.arg("-H").arg(format!("Authorization: OAuth {tok}"));
    }
    cmd.arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);

    let output = cmd
        .output()
        .map_err(|e| format!("Failed to launch curl.exe for SoundCloud search: {e}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let msg = stderr.trim();
        return Err(if msg.is_empty() {
            format!("SoundCloud request failed ({:?})", output.status.code())
        } else {
            format!("SoundCloud request failed: {msg}")
        });
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn get_soundcloud_client_id(force_refresh: bool) -> Result<String, String> {
    static CACHE: OnceLock<Mutex<Option<(String, Instant)>>> = OnceLock::new();
    const TTL: Duration = Duration::from_secs(6 * 60 * 60);

    let cache = CACHE.get_or_init(|| Mutex::new(None));
    if !force_refresh {
        if let Ok(guard) = cache.lock() {
            if let Some((ref id, ts)) = *guard {
                if ts.elapsed() < TTL {
                    return Ok(id.clone());
                }
            }
        }
    }

    let html = sc_curl_get("https://soundcloud.com/search/sets?q=music", 12)?;
    let mut js_urls = Vec::new();
    let mut rest = html.as_str();
    const PREFIX: &str = "https://a-v2.sndcdn.com/assets/";
    while let Some(pos) = rest.find(PREFIX) {
        let after = &rest[pos..];
        let end = after
            .find(|c: char| matches!(c, '"' | '\'' | ' ' | '>' | ')'))
            .unwrap_or(after.len());
        let candidate = &after[..end];
        if candidate.ends_with(".js") && !js_urls.contains(&candidate) {
            js_urls.push(candidate);
        }
        rest = &after[end.max(PREFIX.len())..];
    }

    for js_url in js_urls.into_iter().rev().take(4) {
        let Ok(js) = sc_curl_get(js_url, 12) else {
            continue;
        };
        if let Some(cid) = extract_sc_client_id(&js) {
            if let Ok(mut guard) = cache.lock() {
                *guard = Some((cid.clone(), Instant::now()));
            }
            return Ok(cid);
        }
    }

    Err("Could not extract SoundCloud client_id for playlist search.".to_string())
}

fn extract_sc_client_id(js: &str) -> Option<String> {
    for needle in ["client_id:\"", "client_id="] {
        let mut rest = js;
        while let Some(pos) = rest.find(needle) {
            let after = &rest[pos + needle.len()..];
            let token: String = after
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric())
                .collect();
            if token.len() == 32 {
                return Some(token);
            }
            rest = after;
        }
    }
    None
}

fn parse_soundcloud_api_playlists(body: &str) -> Result<Vec<PlaylistSearchResult>, String> {
    let v: serde_json::Value =
        serde_json::from_str(body).map_err(|e| format!("Invalid SoundCloud API JSON: {e}"))?;
    let Some(collection) = v.get("collection").and_then(|c| c.as_array()) else {
        return Ok(Vec::new());
    };

    let mut results = Vec::with_capacity(collection.len());
    let mut seen = HashSet::new();
    for item in collection {
        let raw_url = item
            .get("permalink_url")
            .and_then(|x| x.as_str())
            .map(str::trim)
            .unwrap_or("");
        if raw_url.is_empty() || !seen.insert(raw_url.to_ascii_lowercase()) {
            continue;
        }
        let title = item
            .get("title")
            .and_then(|x| x.as_str())
            .map(str::trim)
            .unwrap_or("");
        if title.is_empty() {
            continue;
        }
        let id = item
            .get("id")
            .and_then(|x| {
                x.as_u64()
                    .map(|n| n.to_string())
                    .or_else(|| x.as_str().map(|s| s.to_string()))
            })
            .unwrap_or_else(|| raw_url.to_string());
        let author = item
            .get("user")
            .and_then(|u| u.get("username"))
            .and_then(|x| x.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("SoundCloud")
            .to_string();
        let track_count = item
            .get("track_count")
            .and_then(|x| x.as_u64())
            .filter(|&n| n > 0)
            .map(|n| n.min(u32::MAX as u64) as u32);
        let thumbnail_url = item
            .get("artwork_url")
            .and_then(|x| x.as_str())
            .map(str::trim)
            .filter(|s| is_supported_thumb_url(s))
            .or_else(|| {
                item.get("tracks")
                    .and_then(|t| t.as_array())
                    .and_then(|arr| {
                        arr.iter().find_map(|tr| {
                            tr.get("artwork_url")
                                .and_then(|x| x.as_str())
                                .map(str::trim)
                                .filter(|s| is_supported_thumb_url(s))
                        })
                    })
            })
            .map(|s| upgrade_soundcloud_thumb(s.to_string(), MediaSource::SoundCloud));

        results.push(PlaylistSearchResult {
            id,
            title: title.to_string(),
            author,
            url: raw_url.to_string(),
            source: MediaSource::SoundCloud,
            track_count,
            thumbnail_url,
        });
    }
    Ok(results)
}

/// Searches YouTube channels (`sp=EgIQAg==`) and/or SoundCloud user profiles (`/search/users`).
pub fn search_profiles(
    query: &str,
    source: SearchSource,
    cookies_browser: Option<&str>,
) -> Result<Vec<ProfileSearchResult>, String> {
    let q = query.trim();
    if q.is_empty() {
        return Ok(Vec::new());
    }

    match source {
        SearchSource::YouTube => search_youtube_profiles(q, cookies_browser),
        SearchSource::SoundCloud => search_soundcloud_profiles(q),
        SearchSource::All => {
            let (yt_res, sc_res) = std::thread::scope(|s| {
                let yt = s.spawn(|| search_youtube_profiles(q, cookies_browser));
                let sc = s.spawn(|| search_soundcloud_profiles(q));
                let yt_out = yt
                    .join()
                    .unwrap_or_else(|_| Err("YouTube profile search thread panicked".to_string()));
                let sc_out = sc.join().unwrap_or_else(|_| {
                    Err("SoundCloud profile search thread panicked".to_string())
                });
                (yt_out, sc_out)
            });

            match (yt_res, sc_res) {
                (Ok(yt), Ok(sc)) => {
                    let mut merged = Vec::with_capacity(yt.len() + sc.len());
                    let mut yt_it = yt.into_iter();
                    let mut sc_it = sc.into_iter();
                    loop {
                        match (yt_it.next(), sc_it.next()) {
                            (Some(a), Some(b)) => {
                                merged.push(a);
                                merged.push(b);
                            }
                            (Some(a), None) => merged.push(a),
                            (None, Some(b)) => merged.push(b),
                            (None, None) => break,
                        }
                    }
                    Ok(merged)
                }
                (Ok(yt), Err(_)) => Ok(yt),
                (Err(_), Ok(sc)) => Ok(sc),
                (Err(e1), Err(e2)) => Err(format!("YouTube: {e1} | SoundCloud: {e2}")),
            }
        }
    }
}

fn format_compact_count(n: u64, unit: &str) -> String {
    if n >= 1_000_000 {
        format!("{:.1}M {unit}", n as f64 / 1_000_000.0)
    } else if n >= 1_000 {
        format!("{:.1}K {unit}", n as f64 / 1_000.0)
    } else {
        format!("{n} {unit}")
    }
}

fn search_youtube_profiles(
    query: &str,
    cookies_browser: Option<&str>,
) -> Result<Vec<ProfileSearchResult>, String> {
    let encoded = percent_encode_query(query);
    let url = format!("https://www.youtube.com/results?search_query={encoded}&sp=EgIQAg%3D%3D");
    let args = vec![
        "--flat-playlist".to_string(),
        "--dump-json".to_string(),
        "--no-warnings".to_string(),
        "--playlist-end".to_string(),
        "15".to_string(),
        url,
    ];
    let ytdlp = find_existing_ytdlp()
        .ok_or_else(|| "yt-dlp.exe not found in bin/. Download tools first.".to_string())?;
    let out = run_ytdlp_with_options(&ytdlp, cookies_browser, true, false, false, |cmd| {
        cmd.args(&args);
    })?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    let mut results = Vec::new();
    let mut seen = HashSet::new();

    for line in stdout.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || !trimmed.starts_with('{') {
            continue;
        }
        let Ok(v) = serde_json::from_str::<serde_json::Value>(trimmed) else {
            continue;
        };
        let raw_url = v
            .get("url")
            .or_else(|| v.get("channel_url"))
            .or_else(|| v.get("uploader_url"))
            .and_then(|x| x.as_str())
            .map(str::trim)
            .unwrap_or("");
        let chan_id = v
            .get("channel_id")
            .or_else(|| v.get("id"))
            .and_then(|x| x.as_str())
            .map(str::trim)
            .unwrap_or("");
        let final_url = if raw_url.starts_with("http://") || raw_url.starts_with("https://") {
            raw_url.to_string()
        } else if !chan_id.is_empty() {
            format!("https://www.youtube.com/channel/{chan_id}")
        } else {
            continue;
        };
        if !seen.insert(final_url.to_ascii_lowercase()) {
            continue;
        }
        let name = v
            .get("channel")
            .or_else(|| v.get("title"))
            .or_else(|| v.get("uploader"))
            .and_then(|x| x.as_str())
            .map(str::trim)
            .unwrap_or("");
        if name.is_empty() {
            continue;
        }
        let id = if !chan_id.is_empty() {
            chan_id.to_string()
        } else {
            final_url.clone()
        };
        let avatar_url = v
            .get("thumbnails")
            .and_then(|t| t.as_array())
            .and_then(|arr| {
                arr.iter().rev().find_map(|th| {
                    th.get("url")
                        .and_then(|u| u.as_str())
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(|s| {
                            if s.starts_with("//") {
                                format!("https:{s}")
                            } else {
                                s.to_string()
                            }
                        })
                })
            })
            .or_else(|| {
                v.get("thumbnail")
                    .and_then(|u| u.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(|s| {
                        if s.starts_with("//") {
                            format!("https:{s}")
                        } else {
                            s.to_string()
                        }
                    })
            });
        let subtitle = v
            .get("channel_follower_count")
            .and_then(|x| x.as_u64())
            .filter(|&n| n > 0)
            .map(|n| format_compact_count(n, "SUBS"))
            .or_else(|| {
                v.get("uploader_id")
                    .and_then(|x| x.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
            });

        results.push(ProfileSearchResult {
            id,
            name: name.to_string(),
            url: final_url,
            source: MediaSource::YouTube,
            avatar_url,
            subtitle,
        });
    }
    Ok(results)
}

fn search_soundcloud_profiles(query: &str) -> Result<Vec<ProfileSearchResult>, String> {
    let encoded = percent_encode_query(query);
    let (body, _) = sc_api_get_with_refresh(&format!("/search/users?q={encoded}&limit=15"), 12)?;
    let v: serde_json::Value =
        serde_json::from_str(&body).map_err(|e| format!("Invalid SoundCloud users JSON: {e}"))?;
    let Some(collection) = v.get("collection").and_then(|c| c.as_array()) else {
        return Ok(Vec::new());
    };
    let mut results = Vec::with_capacity(collection.len());
    let mut seen = HashSet::new();
    for item in collection {
        let raw_url = item
            .get("permalink_url")
            .and_then(|x| x.as_str())
            .map(str::trim)
            .unwrap_or("");
        if raw_url.is_empty() || !seen.insert(raw_url.to_ascii_lowercase()) {
            continue;
        }
        let name = item
            .get("username")
            .and_then(|x| x.as_str())
            .map(str::trim)
            .unwrap_or("");
        if name.is_empty() {
            continue;
        }
        let id = item
            .get("id")
            .and_then(|x| x.as_u64().map(|n| n.to_string()))
            .unwrap_or_else(|| raw_url.to_string());
        let avatar_url = item
            .get("avatar_url")
            .and_then(|x| x.as_str())
            .map(str::trim)
            .filter(|s| is_supported_thumb_url(s))
            .map(|s| upgrade_soundcloud_thumb(s.to_string(), MediaSource::SoundCloud));
        let followers = item
            .get("followers_count")
            .and_then(|x| x.as_u64())
            .filter(|&n| n > 0)
            .map(|n| format_compact_count(n, "FOLLOWERS"));
        let trk_cnt = item
            .get("track_count")
            .and_then(|x| x.as_u64())
            .filter(|&n| n > 0)
            .map(|n| format!("{n} TRK"));
        let subtitle = match (followers, trk_cnt) {
            (Some(f), Some(t)) => Some(format!("{f} · {t}")),
            (Some(f), None) => Some(f),
            (None, Some(t)) => Some(t),
            (None, None) => None,
        };
        results.push(ProfileSearchResult {
            id,
            name: name.to_string(),
            url: raw_url.to_string(),
            source: MediaSource::SoundCloud,
            avatar_url,
            subtitle,
        });
    }
    Ok(results)
}

/// Fetches tracks & playlists belonging to a YouTube channel or SoundCloud user profile.
pub fn resolve_profile_content(
    profile: &ProfileSearchResult,
    cookies_browser: Option<&str>,
) -> Result<(Vec<Track>, Vec<PlaylistSearchResult>), String> {
    match profile.source {
        MediaSource::SoundCloud => resolve_soundcloud_profile_content(profile),
        MediaSource::YouTube => resolve_youtube_profile_content(profile, cookies_browser),
    }
}

fn resolve_soundcloud_profile_content(
    profile: &ProfileSearchResult,
) -> Result<(Vec<Track>, Vec<PlaylistSearchResult>), String> {
    let uid = if !profile.id.is_empty() && profile.id.chars().all(|c| c.is_ascii_digit()) {
        profile.id.clone()
    } else {
        let enc = percent_encode_query(&profile.url);
        let (body, _) = sc_api_get_with_refresh(&format!("/resolve?url={enc}"), 12)?;
        let v: serde_json::Value =
            serde_json::from_str(&body).map_err(|e| format!("SoundCloud profile JSON: {e}"))?;
        v.get("id")
            .and_then(|x| x.as_u64().map(|n| n.to_string()))
            .ok_or_else(|| "Could not resolve SoundCloud user ID".to_string())?
    };

    let (tracks_res, playlists_res) = std::thread::scope(|s| {
        let uid_a = uid.clone();
        let uid_b = uid.clone();
        let t_h = s.spawn(move || {
            let (body, _) =
                sc_api_get_with_refresh(&format!("/users/{uid_a}/tracks?limit=35"), 12)?;
            let v: serde_json::Value =
                serde_json::from_str(&body).map_err(|e| format!("SC tracks JSON: {e}"))?;
            let arr = v
                .get("collection")
                .and_then(|c| c.as_array())
                .cloned()
                .unwrap_or_default();
            let tracks: Vec<Track> = arr
                .iter()
                .filter_map(|item| parse_sc_api_track(item, None))
                .collect();
            Ok::<Vec<Track>, String>(tracks)
        });
        let p_h = s.spawn(move || {
            let (body, _) = sc_api_get_with_refresh(
                &format!("/users/{uid_b}/playlists_without_albums?limit=20"),
                12,
            )?;
            let mut lists = parse_soundcloud_api_playlists(&body).unwrap_or_default();
            if let Ok((alb_body, _)) =
                sc_api_get_with_refresh(&format!("/users/{uid_b}/albums?limit=15"), 12)
            {
                if let Ok(albums) = parse_soundcloud_api_playlists(&alb_body) {
                    let seen: HashSet<String> =
                        lists.iter().map(|p| p.url.to_ascii_lowercase()).collect();
                    for a in albums {
                        if !seen.contains(&a.url.to_ascii_lowercase()) {
                            lists.push(a);
                        }
                    }
                }
            }
            Ok::<Vec<PlaylistSearchResult>, String>(lists)
        });
        (
            t_h.join().unwrap_or_else(|_| Ok(Vec::new())),
            p_h.join().unwrap_or_else(|_| Ok(Vec::new())),
        )
    });

    let tracks = tracks_res.unwrap_or_default();
    let playlists = playlists_res.unwrap_or_default();
    if tracks.is_empty() && playlists.is_empty() {
        return Err("No public tracks or playlists found for this SoundCloud profile".to_string());
    }
    Ok((tracks, playlists))
}

fn resolve_youtube_profile_content(
    profile: &ProfileSearchResult,
    cookies_browser: Option<&str>,
) -> Result<(Vec<Track>, Vec<PlaylistSearchResult>), String> {
    let base = profile
        .url
        .trim()
        .trim_end_matches('/')
        .trim_end_matches("/videos")
        .trim_end_matches("/playlists")
        .trim_end_matches("/featured")
        .trim_end_matches("/releases")
        .to_string();
    let videos_url = format!("{base}/videos");
    let playlists_url = format!("{base}/playlists");
    let releases_url = format!("{base}/releases");

    let (tracks_res, playlists_res, releases_res) = std::thread::scope(|s| {
        let t_h = s.spawn(|| resolve_playlist_page(&videos_url, 1, 35, cookies_browser));
        let p_h = s.spawn(|| {
            run_ytdlp_playlist_search_limit(
                &playlists_url,
                MediaSource::YouTube,
                cookies_browser,
                true,
                35,
            )
        });
        let r_h = s.spawn(|| {
            run_ytdlp_playlist_search_limit(
                &releases_url,
                MediaSource::YouTube,
                cookies_browser,
                true,
                35,
            )
        });
        (
            t_h.join().unwrap_or_else(|_| Ok(Vec::new())),
            p_h.join().unwrap_or_else(|_| Ok(Vec::new())),
            r_h.join().unwrap_or_else(|_| Ok(Vec::new())),
        )
    });

    let tracks = tracks_res.unwrap_or_default();
    let mut playlists = playlists_res.unwrap_or_default();
    let mut seen: HashSet<String> = playlists
        .iter()
        .map(|p| {
            if !p.url.is_empty() {
                p.url.to_ascii_lowercase()
            } else {
                p.id.to_ascii_lowercase()
            }
        })
        .collect();
    for rel in releases_res.unwrap_or_default() {
        let key = if !rel.url.is_empty() {
            rel.url.to_ascii_lowercase()
        } else {
            rel.id.to_ascii_lowercase()
        };
        if seen.insert(key) {
            playlists.push(rel);
        }
    }
    if tracks.is_empty() && playlists.is_empty() {
        return Err("No public videos or playlists found for this YouTube channel".to_string());
    }
    Ok((tracks, playlists))
}

fn resolve_soundcloud_stream_fast(track_url: &str) -> Option<ResolvedStream> {
    let encoded = percent_encode_query(track_url.trim());
    let (body, cid) = sc_api_get_with_refresh(&format!("/resolve?url={encoded}"), 10).ok()?;
    let root: serde_json::Value = serde_json::from_str(&body).ok()?;
    let transcodings = root
        .pointer("/media/transcodings")
        .and_then(|v| v.as_array())?;
    if transcodings.is_empty() {
        return None;
    }
    // Prefer progressive HTTP MP3/AAC over HLS for fastest startup
    let chosen = transcodings
        .iter()
        .find(|tc| {
            tc.pointer("/format/protocol")
                .and_then(|v| v.as_str())
                .is_some_and(|p| p.eq_ignore_ascii_case("progressive"))
                && tc.get("url").and_then(|v| v.as_str()).is_some_and(|s| !s.is_empty())
        })
        .or_else(|| {
            transcodings
                .iter()
                .find(|tc| tc.get("url").and_then(|v| v.as_str()).is_some_and(|s| !s.is_empty()))
        })?;
    let tc_url = chosen.get("url")?.as_str()?;
    let sep = if tc_url.contains('?') { '&' } else { '?' };
    let full_tc_url = format!("{tc_url}{sep}client_id={cid}");
    let tc_body = sc_curl_get(&full_tc_url, 10).ok()?;
    let tc_json: serde_json::Value = serde_json::from_str(&tc_body).ok()?;
    let stream_url = tc_json
        .get("url")
        .and_then(|v| v.as_str())
        .filter(|s| s.starts_with("http"))?
        .to_string();
    Some(ResolvedStream {
        primary_url: stream_url,
        audio_url: None,
    })
}

fn sc_api_get_with_refresh(path_and_query: &str, timeout_secs: u32) -> Result<(String, String), String> {
    let sep = if path_and_query.contains('?') { '&' } else { '?' };
    let mut cid = get_soundcloud_client_id(false)?;
    let url = format!("https://api-v2.soundcloud.com{path_and_query}{sep}client_id={cid}");
    match sc_curl_get(&url, timeout_secs) {
        Ok(body) => Ok((body, cid)),
        Err(first_err) => {
            if first_err.contains("401") || first_err.contains("403") {
                cid = get_soundcloud_client_id(true)?;
                let retry_url =
                    format!("https://api-v2.soundcloud.com{path_and_query}{sep}client_id={cid}");
                let body = sc_curl_get(&retry_url, timeout_secs)?;
                Ok((body, cid))
            } else {
                Err(first_err)
            }
        }
    }
}

fn resolve_soundcloud_playlist_api(url: &str) -> Result<Vec<Track>, String> {
    resolve_soundcloud_playlist_api_range_with_total(url, 0, 300).map(|(t, _)| t)
}

fn resolve_soundcloud_playlist_api_range_with_total(
    url: &str,
    offset: usize,
    limit: usize,
) -> Result<(Vec<Track>, Option<u32>), String> {
    let encoded = percent_encode_query(url);
    let (body, mut cid) = sc_api_get_with_refresh(&format!("/resolve?url={encoded}"), 12)?;
    let v: serde_json::Value =
        serde_json::from_str(&body).map_err(|e| format!("Invalid SoundCloud resolve JSON: {e}"))?;

    let playlist_art = v
        .get("artwork_url")
        .and_then(|x| x.as_str())
        .map(str::trim)
        .filter(|s| is_supported_thumb_url(s))
        .map(|s| upgrade_soundcloud_thumb(s.to_string(), MediaSource::SoundCloud));

    let Some(raw_tracks) = v.get("tracks").and_then(|t| t.as_array()) else {
        // Handle single-track resolve URLs gracefully if encountered on page 1.
        if offset == 0 {
            if let Some(track) = parse_sc_api_track(&v, playlist_art.as_deref()) {
                return Ok((vec![track], Some(1)));
            }
        }
        return Ok((Vec::new(), Some(0)));
    };

    let total = Some(raw_tracks.len().min(u32::MAX as usize) as u32);
    if offset >= raw_tracks.len() || limit == 0 {
        return Ok((Vec::new(), total));
    }
    let slice_end = raw_tracks.len().min(offset.saturating_add(limit));
    let slice = &raw_tracks[offset..slice_end];

    let mut ordered: Vec<Option<Track>> = vec![None; slice.len()];
    let mut missing: Vec<(usize, String)> = Vec::new();

    for (idx, item) in slice.iter().enumerate() {
        if let Some(track) = parse_sc_api_track(item, playlist_art.as_deref()) {
            ordered[idx] = Some(track);
            continue;
        }
        if let Some(id) = item.get("id").and_then(|x| {
            x.as_u64()
                .filter(|&n| n > 0)
                .map(|n| n.to_string())
                .or_else(|| x.as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string))
        }) {
            missing.push((idx, id));
        }
    }

    // Hydrate stub track IDs in batches of 50 (SoundCloud api-v2 limit).
    if !missing.is_empty() {
        let mut by_id: HashMap<String, Track> = HashMap::with_capacity(missing.len());
        for chunk in missing.chunks(50) {
            let ids_csv = chunk
                .iter()
                .map(|(_, id)| id.as_str())
                .collect::<Vec<_>>()
                .join(",");
            let req_url =
                format!("https://api-v2.soundcloud.com/tracks?ids={ids_csv}&client_id={cid}");
            let tracks_body = match sc_curl_get(&req_url, 12) {
                Ok(b) => b,
                Err(e) if e.contains("401") || e.contains("403") => {
                    cid = get_soundcloud_client_id(true)?;
                    let retry_url = format!(
                        "https://api-v2.soundcloud.com/tracks?ids={ids_csv}&client_id={cid}"
                    );
                    match sc_curl_get(&retry_url, 12) {
                        Ok(b) => b,
                        Err(_) => continue,
                    }
                }
                Err(_) => continue,
            };
            if let Ok(arr) = serde_json::from_str::<Vec<serde_json::Value>>(&tracks_body) {
                for item in &arr {
                    if let Some(track) = parse_sc_api_track(item, playlist_art.as_deref()) {
                        by_id.insert(track.id.clone(), track);
                    }
                }
            }
        }
        for (idx, id) in missing {
            if let Some(track) = by_id.remove(&id) {
                ordered[idx] = Some(track);
            }
        }
    }

    Ok((ordered.into_iter().flatten().collect(), total))
}

fn parse_sc_api_track(item: &serde_json::Value, fallback_art: Option<&str>) -> Option<Track> {
    let title = item
        .get("title")
        .and_then(|x| x.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    let url = item
        .get("permalink_url")
        .and_then(|x| x.as_str())
        .map(str::trim)
        .filter(|s| s.starts_with("http://") || s.starts_with("https://"))?;
    let id = item
        .get("id")
        .and_then(|x| {
            x.as_u64()
                .filter(|&n| n > 0)
                .map(|n| n.to_string())
                .or_else(|| {
                    x.as_str()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                })
        })?;
    let channel = item
        .get("user")
        .and_then(|u| u.get("username"))
        .and_then(|x| x.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("SoundCloud")
        .to_string();
    let duration_secs = item
        .get("duration")
        .and_then(|x| x.as_u64())
        .map(|ms| ms / 1000)
        .unwrap_or(0);
    let thumbnail_url = item
        .get("artwork_url")
        .and_then(|x| x.as_str())
        .map(str::trim)
        .filter(|s| is_supported_thumb_url(s))
        .or_else(|| {
            item.get("user")
                .and_then(|u| u.get("avatar_url"))
                .and_then(|x| x.as_str())
                .map(str::trim)
                .filter(|s| is_supported_thumb_url(s))
        })
        .map(|s| upgrade_soundcloud_thumb(s.to_string(), MediaSource::SoundCloud))
        .or_else(|| fallback_art.map(str::to_string));

    Some(Track {
        id,
        title: title.to_string(),
        channel,
        duration_secs,
        url: url.to_string(),
        thumbnail_url,
        source: MediaSource::SoundCloud,
    })
}

fn run_ytdlp_playlist_search(
    url: &str,
    source: MediaSource,
    cookies_browser: Option<&str>,
    allow_cookies: bool,
) -> Result<Vec<PlaylistSearchResult>, String> {
    run_ytdlp_playlist_search_limit(url, source, cookies_browser, allow_cookies, 15)
}

fn run_ytdlp_playlist_search_limit(
    url: &str,
    source: MediaSource,
    cookies_browser: Option<&str>,
    allow_cookies: bool,
    limit: usize,
) -> Result<Vec<PlaylistSearchResult>, String> {
    let ytdlp = find_existing_ytdlp()
        .ok_or_else(|| "yt-dlp.exe not found in bin/. Download tools first.".to_string())?;

    let limit_str = limit.max(1).to_string();
    let args = [
        "--flat-playlist",
        "--playlist-end",
        limit_str.as_str(),
        "--dump-json",
        "--no-warnings",
        url,
    ];

    let output = run_ytdlp_with_options(
        &ytdlp,
        cookies_browser,
        allow_cookies,
        false,
        false,
        |cmd| {
            cmd.args(args);
        },
    )?;

    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut results = Vec::new();
    let mut seen = HashSet::new();
    for line in stdout.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(item) = parse_playlist_search_json(line, source) {
            let dedup_key = if !item.url.is_empty() {
                item.url.to_ascii_lowercase()
            } else {
                item.id.to_ascii_lowercase()
            };
            if seen.insert(dedup_key) {
                results.push(item);
            }
        }
    }

    if results.is_empty() && !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(summarize_ytdlp_error(stderr.trim(), output.status.code()));
    }

    Ok(results)
}

fn parse_playlist_search_json(line: &str, source: MediaSource) -> Option<PlaylistSearchResult> {
    let v: serde_json::Value = serde_json::from_str(line).ok()?;

    let raw_id = v
        .get("id")
        .and_then(|x| {
            x.as_str()
                .map(|s| s.trim().to_string())
                .or_else(|| x.as_u64().map(|n| n.to_string()))
        })
        .unwrap_or_default();

    let raw_url = v
        .get("webpage_url")
        .or_else(|| v.get("url"))
        .and_then(|x| x.as_str())
        .map(str::trim)
        .unwrap_or("");

    let url = if raw_url.starts_with("http://") || raw_url.starts_with("https://") {
        if source == MediaSource::SoundCloud {
            raw_url
                .replace("://m.soundcloud.com/", "://soundcloud.com/")
                .replace("://M.SOUNDCLOUD.COM/", "://soundcloud.com/")
        } else {
            raw_url.to_string()
        }
    } else if source == MediaSource::YouTube && !raw_id.is_empty() {
        format!("https://www.youtube.com/playlist?list={raw_id}")
    } else {
        String::new()
    };

    if url.is_empty() || (raw_id.is_empty() && url.is_empty()) {
        return None;
    }

    let id = if !raw_id.is_empty() {
        raw_id
    } else {
        url.clone()
    };

    let title = v
        .get("title")
        .and_then(|x| x.as_str())
        .map(str::trim)
        .unwrap_or("")
        .to_string();
    if title.is_empty() {
        return None;
    }

    let author = v
        .get("channel")
        .or_else(|| v.get("uploader"))
        .or_else(|| v.get("creator"))
        .or_else(|| v.get("uploader_id"))
        .and_then(|x| x.as_str())
        .map(str::trim)
        .unwrap_or("")
        .to_string();

    // Do NOT fall back to `n_entries`: on a channel `/playlists` or `/releases` tab,
    // `n_entries` is the number of entries in the parent tab, not inside the playlist.
    let track_count = v
        .get("playlist_count")
        .or_else(|| v.get("track_count"))
        .and_then(|x| x.as_u64())
        .filter(|&n| n > 0)
        .map(|n| n.min(u32::MAX as u64) as u32);

    let thumbnail_url = pick_playlist_thumbnail_url(&v, source);

    Some(PlaylistSearchResult {
        id,
        title,
        author: if author.is_empty() {
            match source {
                MediaSource::YouTube => "YouTube".to_string(),
                MediaSource::SoundCloud => "SoundCloud".to_string(),
            }
        } else {
            author
        },
        url,
        source,
        track_count,
        thumbnail_url,
    })
}

fn pick_playlist_thumbnail_url(v: &serde_json::Value, source: MediaSource) -> Option<String> {
    if source == MediaSource::SoundCloud {
        return pick_thumbnail_url(v, MediaSource::SoundCloud);
    }

    // YouTube playlist IDs (PL...) are NOT video IDs, so extract the actual thumbnail URL
    // from yt-dlp JSON and clean any expiring `?sqp=...` query params on `i.ytimg.com/vi/`.
    let normalize_yt = |u: &str| -> String {
        let base = u.split('?').next().unwrap_or(u);
        if let Some(pos) = base.find("i.ytimg.com/vi/") {
            let rest = &base[pos + "i.ytimg.com/vi/".len()..];
            if let Some(vid) = rest.split('/').next().filter(|s| !s.is_empty()) {
                return format!("https://i.ytimg.com/vi/{vid}/mqdefault.jpg");
            }
        }
        u.to_string()
    };

    if let Some(thumbs) = v.get("thumbnails").and_then(|t| t.as_array()) {
        let mut fallback: Option<String> = None;
        for thumb in thumbs {
            let Some(u) = thumb.get("url").and_then(|x| x.as_str()).map(str::trim) else {
                continue;
            };
            if !is_supported_thumb_url(u) {
                continue;
            }
            if u.contains("mqdefault") {
                return Some(normalize_yt(u));
            }
            let width = thumb.get("width").and_then(|w| w.as_u64()).unwrap_or(0);
            if fallback.is_none() || (120..=640).contains(&width) {
                fallback = Some(normalize_yt(u));
            }
        }
        if fallback.is_some() {
            return fallback;
        }
    }

    v.get("thumbnail")
        .and_then(|x| x.as_str())
        .map(str::trim)
        .filter(|u| is_supported_thumb_url(u))
        .map(normalize_yt)
}

/// Fetches additional search results beyond `already_have_count` (+20 step, capped at 120),
/// filtering out `existing_ids` and `disliked_ids` so Discover can load more tracks seamlessly.
pub fn search_tracks_more(
    query: &str,
    search_source: SearchSource,
    already_have_count: usize,
    existing_ids: &[String],
    disliked_ids: &HashSet<String>,
    cookies_browser: Option<&str>,
) -> Result<Vec<Track>, String> {
    let q = query.trim();
    if q.is_empty() {
        return Ok(Vec::new());
    }
    let existing: HashSet<&str> = existing_ids.iter().map(String::as_str).collect();
    let total_limit = (already_have_count + 20).clamp(20, 120);

    let candidates = match search_source {
        SearchSource::All => {
            let per_source = (total_limit / 2).clamp(12, 60);
            let (yt_res, sc_res) = std::thread::scope(|s| {
                let yt = s.spawn(|| search_youtube_limit(q, per_source, cookies_browser));
                let sc = s.spawn(|| search_soundcloud_limit(q, per_source));
                (
                    yt.join()
                        .unwrap_or_else(|_| Err("YouTube search panicked".to_string())),
                    sc.join()
                        .unwrap_or_else(|_| Err("SoundCloud search panicked".to_string())),
                )
            });
            match (yt_res, sc_res) {
                (Ok(yt), Ok(sc)) => {
                    let mut merged = Vec::with_capacity(yt.len() + sc.len());
                    let mut yt_it = yt.into_iter();
                    let mut sc_it = sc.into_iter();
                    loop {
                        match (yt_it.next(), sc_it.next()) {
                            (Some(a), Some(b)) => {
                                merged.push(a);
                                merged.push(b);
                            }
                            (Some(a), None) => merged.push(a),
                            (None, Some(b)) => merged.push(b),
                            (None, None) => break,
                        }
                    }
                    merged
                }
                (Ok(yt), Err(_)) => yt,
                (Err(_), Ok(sc)) => sc,
                (Err(e1), Err(e2)) => return Err(format!("YouTube: {e1} | SoundCloud: {e2}")),
            }
        }
        SearchSource::YouTube => search_youtube_limit(q, total_limit, cookies_browser)?,
        SearchSource::SoundCloud => search_soundcloud_limit(q, total_limit)?,
    };

    let mut seen = HashSet::new();
    let mut fresh = Vec::new();
    for t in candidates {
        if existing.contains(t.id.as_str())
            || disliked_ids.contains(&t.id)
            || !seen.insert(t.id.clone())
        {
            continue;
        }
        fresh.push(t);
    }
    Ok(fresh)
}

/// Fetches similar tracks seeded from the top results of a Discover search.
pub fn fetch_similar_tracks(
    seed_tracks: &[Track],
    existing_ids: &[String],
    existing_titles: &[String],
    taste: Option<&TasteSnapshot>,
    cookies_browser: Option<&str>,
) -> Result<Vec<Track>, String> {
    let mut seeds: Vec<&Track> = Vec::with_capacity(2);
    let mut seen_channels = HashSet::new();
    for t in seed_tracks {
        if taste.is_some_and(|tp| tp.is_disliked(&t.id)) {
            continue;
        }
        let ch = t.channel.trim().to_lowercase();
        if seeds.len() < 2 && (ch.is_empty() || seen_channels.insert(ch)) {
            seeds.push(t);
        }
    }
    if seeds.is_empty() {
        if let Some(first) = seed_tracks
            .iter()
            .find(|t| !taste.is_some_and(|tp| tp.is_disliked(&t.id)))
        {
            seeds.push(first);
        }
    }
    if seeds.is_empty() {
        return Ok(Vec::new());
    }

    let mut all_exclude_ids = existing_ids.to_vec();
    let mut all_exclude_titles = existing_titles.to_vec();
    for s in &seeds {
        all_exclude_ids.push(s.id.clone());
        all_exclude_titles.push(s.title.clone());
    }

    let results: Vec<Result<Vec<Track>, String>> = std::thread::scope(|scope| {
        let handles: Vec<_> = seeds
            .iter()
            .map(|&seed| {
                let ids_ref = &all_exclude_ids;
                let titles_ref = &all_exclude_titles;
                scope.spawn(move || {
                    fetch_related_tracks_with_taste(seed, ids_ref, titles_ref, taste, cookies_browser)
                })
            })
            .collect();
        handles.into_iter().filter_map(|h| h.join().ok()).collect()
    });

    let mut ok_lists = Vec::new();
    let mut last_err = None;
    for res in results {
        match res {
            Ok(list) if !list.is_empty() => ok_lists.push(list),
            Ok(_) => {}
            Err(e) => last_err = Some(e),
        }
    }
    if ok_lists.is_empty() {
        if let Some(err) = last_err {
            return Err(err);
        }
        return Ok(Vec::new());
    }

    let excluded_id_set: HashSet<&str> = all_exclude_ids.iter().map(String::as_str).collect();
    let base_fps: Vec<(String, Vec<String>)> = all_exclude_titles
        .iter()
        .map(|t| fingerprint_title(t))
        .filter(|fp| !fp.0.is_empty() || !fp.1.is_empty())
        .collect();
    let refs: Vec<&[Track]> = ok_lists.iter().map(Vec::as_slice).collect();
    Ok(interleave_dedup_tracks(
        &refs,
        &excluded_id_set,
        &base_fps,
        20,
    ))
}

#[allow(dead_code)]
pub fn fetch_for_you_recommendations(
    seed_pool: &[Track],
    exclude_ids: &[String],
    exclude_titles: &[String],
    cookies_browser: Option<&str>,
) -> Result<ForYouFeed, String> {
    fetch_for_you_recommendations_with_taste(
        seed_pool,
        exclude_ids,
        exclude_titles,
        None,
        cookies_browser,
    )
}

/// Generates a taste-aware personal "For You" feed by selecting up to 2 diverse seeds
/// weighted by `TasteSnapshot` + likes + downloads, fetching 2 vibe/mood mixes in parallel,
/// filtering `disliked_ids`, and scoring candidates for familiar vibe + fresh artists.
pub fn fetch_for_you_recommendations_with_taste(
    seed_pool: &[Track],
    exclude_ids: &[String],
    exclude_titles: &[String],
    taste: Option<&TasteSnapshot>,
    cookies_browser: Option<&str>,
) -> Result<ForYouFeed, String> {
    // Deduplicate seed pool by id and fuzzy title fingerprint, skipping disliked tracks.
    let mut seen_ids = HashSet::new();
    let mut seed_fps: Vec<(String, Vec<String>)> = Vec::new();
    let mut unique_seeds: Vec<&Track> = Vec::new();
    for track in seed_pool {
        if track.title.trim().is_empty() || !seen_ids.insert(track.id.as_str()) {
            continue;
        }
        if taste.is_some_and(|t| t.is_disliked(&track.id)) {
            continue;
        }
        let fp = fingerprint_title(&track.title);
        if seed_fps.iter().any(|existing| is_same_song_fp(&fp, existing)) {
            continue;
        }
        seed_fps.push(fp);
        unique_seeds.push(track);
    }

    // Weight seeds by TasteSnapshot artist score + slight random jitter so picks stay fresh.
    let mut scored_indices: Vec<(usize, f32)> = (0..unique_seeds.len())
        .map(|i| {
            let base = taste
                .map(|t| t.score_candidate(unique_seeds[i], &[]))
                .unwrap_or(0.0);
            let jitter = (random_u64() as f32 / u64::MAX as f32) * 4.0;
            (i, base + jitter)
        })
        .collect();
    scored_indices.sort_by(|a, b| b.1.total_cmp(&a.1));

    let mut chosen: Vec<&Track> = Vec::with_capacity(2);
    let mut chosen_channels = HashSet::new();
    let mut leftover: Vec<&Track> = Vec::new();
    for (idx, _) in scored_indices {
        let t = unique_seeds[idx];
        let ch = t.channel.trim().to_lowercase();
        if chosen.len() < 2 && (ch.is_empty() || chosen_channels.insert(ch)) {
            chosen.push(t);
        } else {
            leftover.push(t);
        }
    }
    for t in leftover {
        if chosen.len() >= 2 {
            break;
        }
        chosen.push(t);
    }

    let mut all_exclude_ids: Vec<String> = exclude_ids.to_vec();
    if let Some(tp) = taste {
        for bad in &tp.disliked_ids {
            all_exclude_ids.push(bad.clone());
        }
    }
    let mut all_exclude_titles: Vec<String> = exclude_titles.to_vec();
    for s in &chosen {
        all_exclude_ids.push(s.id.clone());
        all_exclude_titles.push(s.title.clone());
    }

    let night_query = if let Some(s0) = chosen.first() {
        let vibe = build_broad_vibe_query(&s0.title, &s0.channel);
        if vibe.is_empty() {
            "late night ambient chill dreamcore music".to_string()
        } else {
            format!("{vibe} ambient chill night")
        }
    } else {
        "late night ambient chill dreamcore music".to_string()
    };

    let focus_query = if let Some(s1) = chosen.get(1).or(chosen.first()) {
        let vibe = build_broad_vibe_query(&s1.title, &s1.channel);
        if vibe.is_empty() {
            "atmospheric electronic instrumental ost chill".to_string()
        } else {
            format!("{vibe} instrumental ost chill")
        }
    } else {
        "atmospheric electronic instrumental ost chill".to_string()
    };

    let excluded_id_set: std::collections::HashSet<&str> = all_exclude_ids
        .iter()
        .map(String::as_str)
        .collect();
    let base_excluded_fps: Vec<(String, Vec<String>)> = all_exclude_titles
        .iter()
        .map(|t| fingerprint_title(t))
        .filter(|fp| !fp.0.is_empty() || !fp.1.is_empty())
        .collect();

    // Run up to 2 personal seed fetches + 2 mood/vibe fetches in parallel.
    let (seed_results, night_res, focus_res) = std::thread::scope(|scope| {
        let seed_handles: Vec<_> = chosen
            .iter()
            .map(|&seed| {
                let ids_ref = &all_exclude_ids;
                let titles_ref = &all_exclude_titles;
                scope.spawn(move || {
                    (
                        seed,
                        fetch_related_tracks_with_taste(
                            seed,
                            ids_ref,
                            titles_ref,
                            taste,
                            cookies_browser,
                        ),
                    )
                })
            })
            .collect();

        let nq = &night_query;
        let night_handle = scope.spawn(move || search_youtube_limit(nq, 14, cookies_browser));

        let fq = &focus_query;
        let focus_handle = scope.spawn(move || search_youtube_limit(fq, 14, cookies_browser));

        let s_out: Vec<(&Track, Result<Vec<Track>, String>)> = seed_handles
            .into_iter()
            .filter_map(|h| h.join().ok())
            .collect();
        let n_out = night_handle
            .join()
            .unwrap_or_else(|_| Err("Night & Chill thread panicked".to_string()));
        let f_out = focus_handle
            .join()
            .unwrap_or_else(|_| Err("Deep Focus thread panicked".to_string()));
        (s_out, n_out, f_out)
    });

    let mut last_err: Option<String> = None;
    let mut seed_titles: Vec<String> = Vec::new();
    let mut personal_raw: Vec<(usize, &Track, Vec<Track>)> = Vec::new();
    let seed_accents: &[[u8; 3]] = &[[168, 85, 247], [56, 189, 248]];

    for (idx, (seed, res)) in seed_results.into_iter().enumerate() {
        match res {
            Ok(list) => {
                let deduped =
                    filter_and_rank_related(list, &excluded_id_set, &base_excluded_fps, 600);
                if !deduped.is_empty() {
                    seed_titles.push(short_seed_label(&seed.title));
                    personal_raw.push((idx, seed, deduped));
                }
            }
            Err(e) => last_err = Some(e),
        }
    }

    let is_late_night = is_late_night_local();
    let night_mix_title = if is_late_night {
        "Late Night".to_string()
    } else {
        "Night & Chill".to_string()
    };
    let night_mix_tag = if is_late_night {
        "LATE NIGHT".to_string()
    } else {
        "VIBE".to_string()
    };

    let night_pool = match night_res {
        Ok(list) => {
            let filtered =
                filter_and_rank_related(list, &excluded_id_set, &base_excluded_fps, 600);
            rank_with_taste_and_cap(filtered, taste)
        }
        Err(e) => {
            last_err = Some(e);
            Vec::new()
        }
    };

    let focus_pool = match focus_res {
        Ok(list) => {
            let filtered =
                filter_and_rank_related(list, &excluded_id_set, &base_excluded_fps, 600);
            rank_with_taste_and_cap(filtered, taste)
        }
        Err(e) => {
            last_err = Some(e);
            Vec::new()
        }
    };

    // Global cross-mix deduplication state: every track (id + fuzzy title) can appear in AT MOST ONE mix!
    let mut used_ids: HashSet<String> = excluded_id_set
        .iter()
        .map(|s| (*s).to_string())
        .collect();
    let mut used_fps: Vec<(String, Vec<String>)> = base_excluded_fps.clone();
    let mut global_artist_counts: HashMap<String, usize> = HashMap::new();

    // Helper: claim unique tracks from `pool` into the global sets.
    let mut claim_unique = |pool: &[Track], max_len: usize, cap_artists: bool| -> Vec<Track> {
        let mut out = Vec::with_capacity(max_len);
        let mut overflow = Vec::new();
        let mut local_artists: HashMap<String, usize> = HashMap::new();
        for t in pool {
            if out.len() >= max_len {
                break;
            }
            if used_ids.contains(&t.id) {
                continue;
            }
            let fp = fingerprint_title(&t.title);
            if used_fps.iter().any(|ef| is_same_song_fp(&fp, ef)) {
                continue;
            }
            let artist_key = t.channel.trim().to_lowercase();
            let local_cnt = local_artists.get(&artist_key).copied().unwrap_or(0);
            let global_cnt = global_artist_counts.get(&artist_key).copied().unwrap_or(0);
            if local_cnt >= 2 || (cap_artists && !artist_key.is_empty() && global_cnt >= 2) {
                overflow.push((t.clone(), fp, artist_key));
                continue;
            }
            used_ids.insert(t.id.clone());
            used_fps.push(fp);
            *local_artists.entry(artist_key.clone()).or_insert(0) += 1;
            if cap_artists && !artist_key.is_empty() {
                *global_artist_counts.entry(artist_key).or_insert(0) += 1;
            }
            out.push(t.clone());
        }
        // Only dip into overflow if the mix would otherwise look too thin (< 4 tracks).
        if out.len() < 4 {
            for (t, fp, artist_key) in overflow {
                if out.len() >= 4.min(max_len) {
                    break;
                }
                if used_ids.contains(&t.id)
                    || used_fps.iter().any(|ef| is_same_song_fp(&fp, ef))
                {
                    continue;
                }
                used_ids.insert(t.id.clone());
                used_fps.push(fp);
                if cap_artists && !artist_key.is_empty() {
                    *global_artist_counts.entry(artist_key).or_insert(0) += 1;
                }
                out.push(t);
            }
        }
        out
    };

    // Build interleaved candidate pool for Daily Mix.
    let mut daily_candidates = Vec::new();
    if !personal_raw.is_empty() {
        let max_p = personal_raw.iter().map(|(_, _, l)| l.len()).max().unwrap_or(0);
        for i in 0..max_p {
            for (_, _, list) in &personal_raw {
                if let Some(t) = list.get(i) {
                    daily_candidates.push(t.clone());
                }
            }
        }
    } else {
        let max_m = night_pool.len().max(focus_pool.len());
        for i in 0..max_m {
            if let Some(t) = night_pool.get(i) {
                daily_candidates.push(t.clone());
            }
            if let Some(t) = focus_pool.get(i) {
                daily_candidates.push(t.clone());
            }
        }
    }

    // Build Late Night first if after 22:00 / before 05:00 so it gets fresh first pick.
    let mut night_mix: Option<ForYouMix> = None;
    if is_late_night {
        let tracks = claim_unique(&night_pool, 10, true);
        if tracks.len() >= 3 {
            let subtitle = format_mix_subtitle(&tracks);
            night_mix = Some(ForYouMix {
                id: "night_chill".to_string(),
                title: night_mix_title.clone(),
                subtitle,
                tag: night_mix_tag.clone(),
                accent_rgb: [99, 102, 241],
                tracks,
            });
        }
    }

    // 1. Daily Mix (strictly unique tracks).
    let daily_tracks = claim_unique(&daily_candidates, 10, true);

    // 2. Fresh Finds (unheard tracks only, high discovery, strictly unique from Daily Mix).
    let mut fresh_pool: Vec<Track> = Vec::new();
    for (_, _, list) in &personal_raw {
        fresh_pool.extend(list.iter().cloned());
    }
    fresh_pool.extend(night_pool.iter().cloned());
    fresh_pool.extend(focus_pool.iter().cloned());
    if let Some(tp) = taste {
        fresh_pool.retain(|t| {
            !tp.is_disliked(&t.id)
                && !tp.completed_ids.contains(&t.id)
                && !tp.favorite_ids.contains(&t.id)
        });
    }
    let mut fresh_taste = taste.cloned().unwrap_or_default();
    fresh_taste.discovery_level = 0.85;
    let fresh_ranked = rank_with_taste_and_cap(fresh_pool, Some(&fresh_taste));
    let fresh_finds = claim_unique(&fresh_ranked, 10, true);

    // 3. Personal Seed Mixes (unique leftovers from each seed; allow seed artist freely).
    let mut personal_mixes: Vec<ForYouMix> = Vec::new();
    for (idx, seed, list) in &personal_raw {
        let unique = claim_unique(list, 10, false);
        if unique.len() >= 3 {
            let base_label = build_broad_vibe_query(&seed.title, &seed.channel);
            let raw_name = if base_label.chars().count() >= 3 {
                base_label
            } else {
                seed.title.clone()
            };
            let title_label = format!("{} Mix", short_mix_name(&raw_name));
            let subtitle = format_mix_subtitle(&unique);
            personal_mixes.push(ForYouMix {
                id: format!("seed_{idx}"),
                title: title_label,
                subtitle,
                tag: "FOR YOU".to_string(),
                accent_rgb: seed_accents[*idx % seed_accents.len()],
                tracks: unique,
            });
        }
    }

    // 4. Daytime Night & Chill + Deep Focus (strictly unique).
    if night_mix.is_none() {
        let tracks = claim_unique(&night_pool, 10, true);
        if tracks.len() >= 3 {
            let subtitle = format_mix_subtitle(&tracks);
            night_mix = Some(ForYouMix {
                id: "night_chill".to_string(),
                title: night_mix_title,
                subtitle,
                tag: night_mix_tag,
                accent_rgb: [99, 102, 241],
                tracks,
            });
        }
    }

    let focus_tracks = claim_unique(&focus_pool, 10, true);
    let focus_mix = if focus_tracks.len() >= 3 {
        let subtitle = format_mix_subtitle(&focus_tracks);
        Some(ForYouMix {
            id: "deep_focus".to_string(),
            title: "Deep Focus".to_string(),
            subtitle,
            tag: "MOOD".to_string(),
            accent_rgb: [251, 146, 60],
            tracks: focus_tracks,
        })
    } else {
        None
    };

    let mut mixes: Vec<ForYouMix> = Vec::new();
    if is_late_night {
        if let Some(nm) = night_mix.take() {
            mixes.push(nm);
        }
    }
    if !daily_tracks.is_empty() {
        let subtitle = format_mix_subtitle(&daily_tracks);
        mixes.push(ForYouMix {
            id: "daily_mix".to_string(),
            title: "Daily Mix".to_string(),
            subtitle,
            tag: "DAILY MIX".to_string(),
            accent_rgb: [244, 63, 94],
            tracks: daily_tracks,
        });
    }
    if fresh_finds.len() >= 3 {
        let subtitle = format_mix_subtitle(&fresh_finds);
        mixes.push(ForYouMix {
            id: "fresh_finds".to_string(),
            title: "Fresh Finds".to_string(),
            subtitle,
            tag: "FRESH".to_string(),
            accent_rgb: [52, 211, 153],
            tracks: fresh_finds,
        });
    }
    mixes.extend(personal_mixes);
    if let Some(nm) = night_mix {
        mixes.push(nm);
    }
    if let Some(fm) = focus_mix {
        mixes.push(fm);
    }

    if mixes.is_empty() {
        if let Some(err) = last_err {
            return Err(err);
        }
        return Ok(ForYouFeed {
            seed_titles: Vec::new(),
            tracks: Vec::new(),
            mixes: Vec::new(),
            quick_picks: Vec::new(),
        });
    }

    // Quick Picks: prefer completely unclaimed leftovers first, then mix tails (skipping 2x2 cover positions 0..4).
    let mut quick_candidates: Vec<Track> = Vec::new();
    for (_, _, list) in &personal_raw {
        quick_candidates.extend(list.iter().cloned());
    }
    quick_candidates.extend(night_pool.into_iter());
    quick_candidates.extend(focus_pool.into_iter());

    let mut quick_picks = claim_unique(&quick_candidates, 10, true);
    if quick_picks.len() < 10 {
        let mut qp_ids: HashSet<String> = quick_picks.iter().map(|t| t.id.clone()).collect();
        let mut qp_fps: Vec<(String, Vec<String>)> = quick_picks
            .iter()
            .map(|t| fingerprint_title(&t.title))
            .collect();
        for start_offset in [4usize, 0usize] {
            for m in &mixes {
                for t in m.tracks.iter().skip(start_offset) {
                    if quick_picks.len() >= 10 {
                        break;
                    }
                    if qp_ids.contains(&t.id) {
                        continue;
                    }
                    let fp = fingerprint_title(&t.title);
                    if qp_fps.iter().any(|ef| is_same_song_fp(&fp, ef)) {
                        continue;
                    }
                    qp_ids.insert(t.id.clone());
                    qp_fps.push(fp);
                    quick_picks.push(t.clone());
                }
            }
        }
    }

    let all_sources: Vec<&[Track]> = mixes.iter().map(|m| m.tracks.as_slice()).collect();
    let tracks = interleave_dedup_tracks(&all_sources, &excluded_id_set, &base_excluded_fps, 20);

    Ok(ForYouFeed {
        seed_titles,
        tracks,
        mixes,
        quick_picks,
    })
}

fn interleave_dedup_tracks(
    lists: &[&[Track]],
    excluded_id_set: &std::collections::HashSet<&str>,
    base_excluded_fps: &[(String, Vec<String>)],
    max_items: usize,
) -> Vec<Track> {
    let max_len = lists.iter().map(|l| l.len()).max().unwrap_or(0);
    let mut accepted_ids = std::collections::HashSet::new();
    let mut accepted_fps: Vec<(String, Vec<String>)> = base_excluded_fps.to_vec();
    let mut channel_counts: std::collections::HashMap<String, usize> =
        std::collections::HashMap::new();
    let mut out = Vec::with_capacity(max_items);
    let mut overflow = Vec::new();

    for i in 0..max_len {
        for list in lists {
            let Some(t) = list.get(i) else {
                continue;
            };
            if excluded_id_set.contains(t.id.as_str()) || !accepted_ids.insert(t.id.clone()) {
                continue;
            }
            let fp = fingerprint_title(&t.title);
            if accepted_fps.iter().any(|ef| is_same_song_fp(&fp, ef)) {
                continue;
            }
            accepted_fps.push(fp);

            let ch = t.channel.trim().to_lowercase();
            let cnt = channel_counts.entry(ch).or_insert(0);
            if *cnt < 2 {
                *cnt += 1;
                out.push(t.clone());
                if out.len() >= max_items {
                    return out;
                }
            } else {
                overflow.push(t.clone());
            }
        }
    }

    for t in overflow {
        if out.len() >= max_items {
            break;
        }
        out.push(t);
    }
    out
}

fn format_mix_subtitle(tracks: &[Track]) -> String {
    let mut artists: Vec<String> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for t in tracks {
        let ch = t.channel.trim();
        if ch.is_empty()
            || ch.eq_ignore_ascii_case("unknown")
            || ch.eq_ignore_ascii_case("local file")
        {
            continue;
        }
        let clean = ch.strip_suffix(" - Topic").unwrap_or(ch).trim();
        let key = clean.to_lowercase();
        if seen.insert(key) {
            artists.push(clean.to_string());
            if artists.len() >= 2 {
                break;
            }
        }
    }
    if artists.is_empty() {
        format!("{} tracks", tracks.len())
    } else if tracks.len() > artists.len() {
        format!("{} & more", artists.join(", "))
    } else {
        artists.join(", ")
    }
}

fn short_mix_name(name: &str) -> String {
    let trimmed = name.trim();
    if trimmed.chars().count() <= 20 {
        trimmed.to_string()
    } else {
        let mut s: String = trimmed.chars().take(18).collect();
        s.push_str("...");
        s
    }
}

fn short_seed_label(title: &str) -> String {
    let trimmed = title.trim();
    if trimmed.chars().count() <= 34 {
        trimmed.to_string()
    } else {
        let mut s: String = trimmed.chars().take(31).collect();
        s.push_str("...");
        s
    }
}

fn xorshift_shuffle<T>(items: &mut [T]) {
    if items.len() <= 1 {
        return;
    }
    let mut state = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0x9E37_79B9_7F4A_7C15)
        ^ 0xD1B5_4A32_D192_ED03;
    if state == 0 {
        state = 0x9E37_79B9_7F4A_7C15;
    }
    let mut next_u64 = || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    for i in (1..items.len()).rev() {
        let j = (next_u64() as usize) % (i + 1);
        items.swap(i, j);
    }
}

fn random_u64() -> u64 {
    static COUNTER: AtomicU64 = AtomicU64::new(1);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0x9E37_79B9_7F4A_7C15);
    let c = COUNTER.fetch_add(1, Ordering::Relaxed);
    let mut x = nanos ^ c.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ 0xD1B5_4A32_D192_ED03;
    x ^= x << 13;
    x ^= x >> 7;
    x ^= x << 17;
    x
}

fn is_junk_recommendation(track: &Track, allows_long_recs: bool) -> bool {
    let lower = track.title.to_lowercase();
    // Always skip podcasts/interviews/non-music spam in recommendations (never in search!).
    const JUNK_KEYWORDS: &[&str] = &[
        "podcast",
        "interview",
        "stream",
        "vod",
        "episode",
        "ep.",
        "audiobook",
        "commentary",
        "essay",
        "review",
        "explained",
        "tier list",
        "unboxing",
        "gameplay",
        "walkthrough",
        "vlog",
        "talk show",
        "documentary",
        "trailer",
        "behind the scenes",
        "reaction",
        "karaoke",
        "tutorial",
        "подкаст",
        "интервью",
        "стрим",
        "обзор",
        "реакция",
        "выпуск",
        "эпизод",
        "аудиокнига",
        "лекция",
        "разбор",
        "летсплей",
        "влог",
    ];
    for kw in JUNK_KEYWORDS {
        if lower.contains(kw) {
            return true;
        }
    }
    if !allows_long_recs {
        if track.duration_secs > 0 && (track.duration_secs < 35 || track.duration_secs > 720) {
            return true;
        }
        if crate::models::title_has_long_loop_marker(&track.title) {
            return true;
        }
    }
    false
}

fn rank_with_taste_and_cap(mut tracks: Vec<Track>, taste: Option<&TasteSnapshot>) -> Vec<Track> {
    let allows_long = taste.is_some_and(|t| t.allows_long_recs);
    tracks.retain(|t| !is_junk_recommendation(t, allows_long));
    if tracks.len() <= 1 {
        return tracks;
    }
    if let Some(tp) = taste {
        tracks.retain(|t| !tp.is_disliked(&t.id));
        let mut scored: Vec<(Track, f32)> = tracks
            .into_iter()
            .map(|t| {
                let score = tp.score_candidate(&t, &[]);
                // Add gentle jitter so repeated refreshes stay lively and fresh.
                let jitter = (random_u64() as f32 / u64::MAX as f32) * 3.5;
                (t, score + jitter)
            })
            .collect();
        scored.sort_by(|a, b| b.1.total_cmp(&a.1));
        tracks = scored.into_iter().map(|(t, _)| t).collect();
    } else {
        xorshift_shuffle(&mut tracks);
    }

    // Cap max 2 tracks per channel unless fewer than 5 total tracks remain.
    let mut counts: HashMap<String, usize> = HashMap::new();
    let mut capped = Vec::with_capacity(tracks.len());
    let mut overflow = Vec::new();
    for t in tracks {
        let key = t.channel.trim().to_lowercase();
        let cnt = counts.entry(key).or_insert(0);
        if *cnt < 2 {
            *cnt += 1;
            capped.push(t);
        } else {
            overflow.push(t);
        }
    }
    if capped.len() < 5 {
        for t in overflow {
            capped.push(t);
            if capped.len() >= 5 {
                break;
            }
        }
    }
    capped
}

#[allow(dead_code)]
pub fn fetch_related_tracks(
    seed: &Track,
    exclude_ids: &[String],
    exclude_titles: &[String],
    cookies_browser: Option<&str>,
) -> Result<Vec<Track>, String> {
    fetch_related_tracks_with_taste(seed, exclude_ids, exclude_titles, None, cookies_browser)
}

fn is_late_night_local() -> bool {
    #[cfg(windows)]
    {
        #[repr(C)]
        struct SystemTimeWin {
            year: u16,
            month: u16,
            day_of_week: u16,
            day: u16,
            hour: u16,
            minute: u16,
            second: u16,
            milliseconds: u16,
        }
        extern "system" {
            fn GetLocalTime(lp_system_time: *mut SystemTimeWin);
        }
        let mut st = SystemTimeWin {
            year: 0,
            month: 0,
            day_of_week: 0,
            day: 0,
            hour: 12,
            minute: 0,
            second: 0,
            milliseconds: 0,
        };
        unsafe { GetLocalTime(&mut st) };
        st.hour >= 22 || st.hour < 5
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// Taste-aware related tracks fetcher used by Autoplay Wave, For You, and Load Similar.
/// When `discovery_level >= 0.4`, mixes ~20-30% cross-platform tracks (SoundCloud <-> YouTube).
pub fn fetch_related_tracks_with_taste(
    seed: &Track,
    exclude_ids: &[String],
    exclude_titles: &[String],
    taste: Option<&TasteSnapshot>,
    cookies_browser: Option<&str>,
) -> Result<Vec<Track>, String> {
    let mut excluded_ids: HashSet<&str> = exclude_ids
        .iter()
        .map(String::as_str)
        .chain(std::iter::once(seed.id.as_str()))
        .collect();
    if let Some(tp) = taste {
        for bad in &tp.disliked_ids {
            excluded_ids.insert(bad.as_str());
        }
    }

    let mut excluded_fingerprints: Vec<(String, Vec<String>)> =
        Vec::with_capacity(exclude_titles.len() + 1);
    excluded_fingerprints.push(fingerprint_title(&seed.title));
    for t in exclude_titles {
        let fp = fingerprint_title(t);
        if !fp.0.is_empty() || !fp.1.is_empty() {
            excluded_fingerprints.push(fp);
        }
    }

    let discovery = taste.map(|t| t.discovery_level).unwrap_or(0.5);
    let mix_cross_platform = discovery >= 0.4;

    let raw_tracks = if seed.effective_source() == MediaSource::YouTube
        && seed.channel != "Local file"
    {
        let broad = build_broad_vibe_query(&seed.title, &seed.channel);
        // Primary: native YouTube Radio Mix (RD<id>) + optional lightweight SoundCloud cross-mix.
        let (rd_res, sc_opt) = std::thread::scope(|s| {
            let yt_h = s.spawn(|| fetch_youtube_rd_mix(&seed.id, cookies_browser, 25));
            let sc_h = if mix_cross_platform && !broad.is_empty() {
                let b = broad.as_str();
                Some(s.spawn(move || search_soundcloud_limit(b, 5)))
            } else {
                None
            };
            let yt_out = yt_h.join().ok().unwrap_or_else(|| Err("YT thread panicked".to_string()));
            let sc_out = sc_h.and_then(|h| h.join().ok()).and_then(Result::ok);
            (yt_out, sc_out)
        });

        let mut filtered_rd = rd_res
            .map(|list| {
                filter_and_rank_related(list, &excluded_ids, &excluded_fingerprints, seed.duration_secs)
            })
            .unwrap_or_default();

        if !filtered_rd.is_empty() {
            let mut primary = rank_with_taste_and_cap(filtered_rd, taste);
            if let Some(sc_raw) = sc_opt {
                let sc_filtered = filter_and_rank_related(
                    sc_raw,
                    &excluded_ids,
                    &excluded_fingerprints,
                    seed.duration_secs,
                );
                let sc_ranked: Vec<Track> = rank_with_taste_and_cap(sc_filtered, taste)
                    .into_iter()
                    .take(4)
                    .collect();
                if !sc_ranked.is_empty() {
                    // Interleave ~20-30% SoundCloud tracks smoothly into the YouTube wave.
                    let mut blended = Vec::with_capacity(primary.len() + sc_ranked.len());
                    let mut sc_it = sc_ranked.into_iter();
                    for (idx, yt_t) in primary.drain(..).enumerate() {
                        blended.push(yt_t);
                        if idx % 3 == 2 {
                            if let Some(sc_t) = sc_it.next() {
                                blended.push(sc_t);
                            }
                        }
                    }
                    blended.extend(sc_it);
                    return Ok(blended);
                }
            }
            return Ok(primary);
        }

        if broad.is_empty() {
            return Ok(Vec::new());
        }
        filtered_rd.append(&mut search_youtube_limit(&broad, 15, cookies_browser)?);
        filtered_rd
    } else {
        // SoundCloud & Local seeds: bridge into YouTube's real RD Radio Mix for cross-song vibes!
        let seed_query = build_related_query(&seed.title, "");
        let mut bridged_tracks = Vec::new();
        if !seed_query.is_empty() {
            if let Ok(found) = search_youtube_limit(&seed_query, 1, cookies_browser) {
                if let Some(first) = found.into_iter().next() {
                    if let Ok(rd) = fetch_youtube_rd_mix(&first.id, cookies_browser, 25) {
                        bridged_tracks = rd;
                    }
                }
            }
        }
        let filtered_bridge = filter_and_rank_related(
            bridged_tracks,
            &excluded_ids,
            &excluded_fingerprints,
            seed.duration_secs,
        );
        if filtered_bridge.len() >= 3 {
            return Ok(rank_with_taste_and_cap(filtered_bridge, taste));
        }

        let broad = build_broad_vibe_query(&seed.title, &seed.channel);
        if broad.is_empty() {
            return Ok(rank_with_taste_and_cap(filtered_bridge, taste));
        }
        let mut combined = filtered_bridge;
        let sc_res = if seed.effective_source() == MediaSource::SoundCloud {
            search_soundcloud_limit(&broad, 15)
        } else {
            search_youtube_limit(&broad, 15, cookies_browser)
                .or_else(|_| search_soundcloud_limit(&broad, 15))
        };
        if let Ok(list) = sc_res {
            let mut extra = filter_and_rank_related(
                list,
                &excluded_ids,
                &excluded_fingerprints,
                seed.duration_secs,
            );
            combined.append(&mut extra);
        }
        return Ok(rank_with_taste_and_cap(combined, taste));
    };

    let filtered = filter_and_rank_related(
        raw_tracks,
        &excluded_ids,
        &excluded_fingerprints,
        seed.duration_secs,
    );
    Ok(rank_with_taste_and_cap(filtered, taste))
}

fn fetch_youtube_rd_mix(
    video_id: &str,
    cookies_browser: Option<&str>,
    limit: usize,
) -> Result<Vec<Track>, String> {
    let limit_str = limit.to_string();
    // Primary: YouTube Music Radio (`RDAMVM<id>`) — cleaner music-only recommendations.
    let ytm_url = format!("https://www.youtube.com/watch?v={video_id}&list=RDAMVM{video_id}");
    if let Ok(tracks) = run_ytdlp_json_lines(
        &[
            "--yes-playlist",
            "--flat-playlist",
            "--dump-json",
            "--no-warnings",
            "--playlist-end",
            &limit_str,
            &ytm_url,
        ],
        MediaSource::YouTube,
        cookies_browser,
        true,
    ) {
        if !tracks.is_empty() {
            return Ok(tracks);
        }
    }
    // Fallback: standard YouTube Radio Mix (`RD<id>`).
    let rd_url = format!("https://www.youtube.com/watch?v={video_id}&list=RD{video_id}");
    run_ytdlp_json_lines(
        &[
            "--yes-playlist",
            "--flat-playlist",
            "--dump-json",
            "--no-warnings",
            "--playlist-end",
            &limit_str,
            &rd_url,
        ],
        MediaSource::YouTube,
        cookies_browser,
        true,
    )
}

/// Fetches an additional page of fresh recommendations for infinite `For You` Quick Picks.
/// Rotates seeds by `page`, mixes `RDAMVM` + artist/genre vibe searches in parallel,
/// and applies full anti-podcast, dislike, and fuzzy duplicate filtering.
pub fn fetch_more_for_you_picks(
    seed_pool: &[Track],
    exclude_ids: &[String],
    exclude_titles: &[String],
    page: usize,
    taste: Option<&TasteSnapshot>,
    cookies_browser: Option<&str>,
) -> Result<Vec<Track>, String> {
    let mut excluded_ids: HashSet<&str> = exclude_ids.iter().map(String::as_str).collect();
    if let Some(tp) = taste {
        for bad in &tp.disliked_ids {
            excluded_ids.insert(bad.as_str());
        }
    }
    let excluded_fps: Vec<(String, Vec<String>)> = exclude_titles
        .iter()
        .map(|t| fingerprint_title(t))
        .filter(|fp| !fp.0.is_empty() || !fp.1.is_empty())
        .collect();

    // Rotate through unique seeds using `page` so every load hits different songs/artists.
    let mut unique_seeds: Vec<&Track> = Vec::new();
    let mut seen_s = HashSet::new();
    for t in seed_pool {
        if t.title.trim().is_empty()
            || taste.is_some_and(|tp| tp.is_disliked(&t.id))
            || !seen_s.insert(t.id.as_str())
        {
            continue;
        }
        unique_seeds.push(t);
    }

    let seed_pick = if !unique_seeds.is_empty() {
        Some(unique_seeds[page % unique_seeds.len()])
    } else {
        None
    };

    const VIBE_FALLBACKS: &[&str] = &[
        "ambient dreamcore ost music",
        "atmospheric electronic chill music",
        "shoegaze indie instrumental music",
        "late night lofi synthwave music",
        "breakcore jungle electronic music",
        "melancholic piano game soundtrack",
    ];
    let vibe_query = if let Some(s) = seed_pick {
        let base = build_broad_vibe_query(&s.title, &s.channel);
        if base.is_empty() {
            VIBE_FALLBACKS[page % VIBE_FALLBACKS.len()].to_string()
        } else {
            let suffix = match page % 3 {
                0 => "similar music",
                1 => "ambient chill",
                _ => "instrumental ost",
            };
            format!("{base} {suffix}")
        }
    } else {
        VIBE_FALLBACKS[page % VIBE_FALLBACKS.len()].to_string()
    };

    let (primary_res, sc_res) = std::thread::scope(|scope| {
        let p_h = scope.spawn(|| {
            if let Some(seed) = seed_pick {
                if seed.effective_source() == MediaSource::YouTube && seed.channel != "Local file" {
                    if let Ok(rd) = fetch_youtube_rd_mix(&seed.id, cookies_browser, 25) {
                        if !rd.is_empty() {
                            return Ok(rd);
                        }
                    }
                }
            }
            search_youtube_limit(&vibe_query, 18, cookies_browser)
        });
        let q_ref = &vibe_query;
        let sc_h = scope.spawn(move || search_soundcloud_limit(q_ref, 10));
        (
            p_h.join()
                .unwrap_or_else(|_| Err("For You primary thread panicked".to_string())),
            sc_h.join().ok().and_then(Result::ok),
        )
    });

    let mut combined = Vec::new();
    let mut err_out = None;
    match primary_res {
        Ok(list) => combined.extend(list),
        Err(e) => err_out = Some(e),
    }
    if let Some(sc) = sc_res {
        combined.extend(sc);
    }

    if combined.is_empty() {
        if let Some(e) = err_out {
            return Err(e);
        }
        return Ok(Vec::new());
    }

    let allows_long = taste.is_some_and(|t| t.allows_long_recs);
    combined.retain(|t| !is_junk_recommendation(t, allows_long));
    let deduped = filter_and_rank_related(combined, &excluded_ids, &excluded_fps, 240);
    let mut ranked = rank_with_taste_and_cap(deduped, taste);
    ranked.truncate(16);
    Ok(ranked)
}

fn fingerprint_title(title: &str) -> (String, Vec<String>) {
    let tokens = title_tokens(title);
    let norm = tokens.join(" ");
    (norm, tokens)
}

fn title_tokens(title: &str) -> Vec<String> {
    const NOISE: &[&str] = &[
        "official", "video", "audio", "lyrics", "lyric", "hd", "hq", "4k", "mv", "pv",
        "slowed", "reverb", "nightcore", "sped", "up", "extended", "loop", "ost",
        "theme", "remix", "cover", "version", "ver", "full", "hour", "hours", "mix",
        "music", "track", "feat", "ft", "prod", "visualizer", "remastered",
    ];

    let mut cleaned = String::with_capacity(title.len());
    let mut depth_paren = 0usize;
    let mut depth_brack = 0usize;
    let mut depth_cjk = 0usize;
    for ch in title.chars() {
        match ch {
            '(' | '（' => depth_paren += 1,
            ')' | '）' => depth_paren = depth_paren.saturating_sub(1),
            '[' => depth_brack += 1,
            ']' => depth_brack = depth_brack.saturating_sub(1),
            '【' => depth_cjk += 1,
            '】' => depth_cjk = depth_cjk.saturating_sub(1),
            _ if depth_paren == 0 && depth_brack == 0 && depth_cjk == 0 => cleaned.push(ch),
            _ => cleaned.push(' '),
        }
    }

    // Collapse spaced-out single-letter runs like "s n o w  w o r l d" -> "snow world"
    // so vaporwave/aesthetic duplicate titles match cleanly.
    let collapsed = collapse_spaced_letters(&cleaned);

    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for part in collapsed.split(|c: char| !c.is_alphanumeric()) {
        let lower = part.to_lowercase();
        if lower.chars().count() < 2 {
            continue;
        }
        // Skip pure numeric track numbers like "009", "017".
        if lower.chars().all(|c| c.is_ascii_digit()) {
            continue;
        }
        if NOISE.contains(&lower.as_str()) {
            continue;
        }
        if seen.insert(lower.clone()) {
            out.push(lower);
        }
    }
    out
}

fn collapse_spaced_letters(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let chars: Vec<char> = input.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let ch = chars[i];
        // Collapse a single space between two single-alphanumeric-char tokens (e.g. "s n o w").
        if ch == ' ' && i > 0 && i + 1 < chars.len() {
            let prev_is_single = chars[i - 1].is_alphanumeric()
                && (i == 1 || !chars[i - 2].is_alphanumeric());
            let next_is_single = chars[i + 1].is_alphanumeric()
                && (i + 2 >= chars.len() || !chars[i + 2].is_alphanumeric());
            if prev_is_single && next_is_single {
                i += 1;
                continue;
            }
        }
        out.push(ch);
        i += 1;
    }
    out
}

fn is_same_song_fp(a: &(String, Vec<String>), b: &(String, Vec<String>)) -> bool {
    if !a.0.is_empty() && a.0 == b.0 {
        return true;
    }
    if a.1.is_empty() || b.1.is_empty() {
        return false;
    }
    let set_a: std::collections::HashSet<&str> = a.1.iter().map(String::as_str).collect();
    let set_b: std::collections::HashSet<&str> = b.1.iter().map(String::as_str).collect();
    let inter = set_a.intersection(&set_b).count();
    let min_len = set_a.len().min(set_b.len());
    let union = set_a.len() + set_b.len() - inter;
    if min_len >= 2 && (inter as f32 / min_len as f32) >= 0.60 {
        return true;
    }
    if union > 0 && (inter as f32 / union as f32) >= 0.55 {
        return true;
    }
    false
}

fn filter_and_rank_related(
    tracks: Vec<Track>,
    excluded_ids: &std::collections::HashSet<&str>,
    excluded_fps: &[(String, Vec<String>)],
    seed_duration_secs: u64,
) -> Vec<Track> {
    let mut seen_ids = std::collections::HashSet::new();
    let mut accepted_fps: Vec<(String, Vec<String>)> = Vec::new();
    let mut short = Vec::new();
    let mut long = Vec::new();
    let prefer_short = seed_duration_secs > 0 && seed_duration_secs < 900;

    for t in tracks {
        if excluded_ids.contains(t.id.as_str()) || !seen_ids.insert(t.id.clone()) {
            continue;
        }
        let fp = fingerprint_title(&t.title);
        if excluded_fps.iter().any(|ef| is_same_song_fp(&fp, ef)) {
            continue;
        }
        if accepted_fps.iter().any(|af| is_same_song_fp(&fp, af)) {
            continue;
        }
        accepted_fps.push(fp);
        if prefer_short && t.duration_secs > 1200 {
            long.push(t);
        } else {
            short.push(t);
        }
    }

    if prefer_short && short.len() < 3 {
        short.extend(long);
    }
    short
}

fn diversify_and_shuffle(mut tracks: Vec<Track>) -> Vec<Track> {
    if tracks.len() <= 1 {
        return tracks;
    }
    // Lightweight xorshift64 seeded from wall-clock nanos for dynamic wave order.
    let mut state = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0x9E37_79B9_7F4A_7C15)
        ^ 0xD1B5_4A32_D192_ED03;
    if state == 0 {
        state = 0x9E37_79B9_7F4A_7C15;
    }
    let mut next_u64 = || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };

    // Light Fisher-Yates shuffle within the pool (preserving general relevance).
    for i in (1..tracks.len()).rev() {
        let j = (next_u64() as usize) % (i + 1);
        tracks.swap(i, j);
    }

    // Cap max 2 tracks per channel unless fewer than 5 total tracks remain.
    let mut counts: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    let mut capped = Vec::with_capacity(tracks.len());
    let mut overflow = Vec::new();
    for t in tracks {
        let key = t.channel.trim().to_lowercase();
        let cnt = counts.entry(key).or_insert(0);
        if *cnt < 2 {
            *cnt += 1;
            capped.push(t);
        } else {
            overflow.push(t);
        }
    }
    if capped.len() < 5 {
        for t in overflow {
            capped.push(t);
            if capped.len() >= 5 {
                break;
            }
        }
    }
    capped
}

/// Builds a broad artist/franchise query (avoiding specific song title after `-`).
fn build_broad_vibe_query(title: &str, channel: &str) -> String {
    // 1. Prefer franchise/artist prefix before "-" / "–" / "—" if meaningful.
    for sep in [" - ", " – ", " — "] {
        if let Some((prefix, _)) = title.split_once(sep) {
            let p = prefix
                .trim()
                .trim_start_matches(|c: char| !c.is_alphanumeric())
                .trim();
            if p.chars().filter(|c| c.is_alphanumeric()).count() >= 3 {
                return p.to_string();
            }
        }
    }
    // 2. Otherwise use channel/artist if it looks like a real name.
    let ch = channel.trim();
    if !ch.eq_ignore_ascii_case("unknown")
        && !ch.eq_ignore_ascii_case("local file")
        && ch.chars().filter(|c| c.is_alphanumeric()).count() >= 3
    {
        return ch.to_string();
    }
    // 3. Last resort: first 2 clean tokens.
    title_tokens(title)
        .into_iter()
        .take(2)
        .collect::<Vec<_>>()
        .join(" ")
}

fn build_related_query(title: &str, channel: &str) -> String {
    let mut cleaned = title.to_string();
    for (open, close) in [('(', ')'), ('[', ']'), ('【', '】')] {
        while let (Some(start), Some(end)) = (cleaned.find(open), cleaned.find(close)) {
            if end >= start {
                cleaned.replace_range(start..=end, " ");
            } else {
                break;
            }
        }
    }
    let trimmed = cleaned
        .trim()
        .trim_start_matches(|c: char| c.is_ascii_digit() || c == '.' || c == '-' || c == ' ');
    let base = if trimmed.is_empty() {
        title.trim()
    } else {
        trimmed
    };
    let ch = channel.trim();
    if ch.is_empty()
        || ch.eq_ignore_ascii_case("unknown")
        || ch.eq_ignore_ascii_case("local file")
        || base.to_lowercase().contains(&ch.to_lowercase())
    {
        base.split_whitespace().collect::<Vec<_>>().join(" ")
    } else {
        format!("{base} {ch}")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    }
}

fn search_soundcloud_limit(query: &str, limit: usize) -> Result<Vec<Track>, String> {
    let q = query.trim();
    if q.is_empty() {
        return Ok(Vec::new());
    }
    run_ytdlp_json_lines(
        &[
            "--flat-playlist",
            "--playlist-end",
            "50",
            "--dump-json",
            "--no-warnings",
            &format!("scsearch{limit}:{q}"),
        ],
        MediaSource::SoundCloud,
        None,
        false,
    )
}

#[allow(dead_code)]
pub fn resolve_url(url: &str) -> Result<Vec<Track>, String> {
    resolve_url_for_source(url, MediaSource::YouTube, None)
}

/// Fetches a 1-based page of tracks (`start_1based..=start_1based + page_size - 1`)
/// from a YouTube or SoundCloud playlist for incremental loading / auto-pagination.
/// Returns an empty `Vec` once the end of the playlist is reached.
#[allow(dead_code)]
pub fn resolve_playlist_page(
    url: &str,
    start_1based: usize,
    page_size: usize,
    cookies_browser: Option<&str>,
) -> Result<Vec<Track>, String> {
    resolve_playlist_page_with_total(url, start_1based, page_size, cookies_browser)
        .map(|(tracks, _)| tracks)
}

/// Same as `resolve_playlist_page`, but also returns the total playlist track count when reported
/// (`playlist_count` / `n_entries` from YouTube `yt-dlp` JSON, or `tracks.len()` from SoundCloud).
pub fn resolve_playlist_page_with_total(
    url: &str,
    start_1based: usize,
    page_size: usize,
    cookies_browser: Option<&str>,
) -> Result<(Vec<Track>, Option<u32>), String> {
    let mut u = url.trim().to_string();
    if u.is_empty() {
        return Ok((Vec::new(), None));
    }
    let lower = u.to_ascii_lowercase();
    if lower.starts_with("soundcloud.com/")
        || lower.starts_with("m.soundcloud.com/")
        || lower.starts_with("on.soundcloud.com/")
    {
        u = format!("https://{u}");
    }
    if u.to_ascii_lowercase().contains("://m.soundcloud.com/") {
        u = u
            .replace("://m.soundcloud.com/", "://soundcloud.com/")
            .replace("://M.SOUNDCLOUD.COM/", "://soundcloud.com/");
    }

    let start = start_1based.max(1);
    let count = page_size.clamp(1, 200);
    let end = start.saturating_add(count - 1);
    let lower = u.to_ascii_lowercase();

    if is_soundcloud_url(&u) && (lower.contains("/sets/") || lower.contains("on.soundcloud.com")) {
        return resolve_soundcloud_playlist_api_range_with_total(&u, start - 1, count);
    }

    let ytdlp = find_existing_ytdlp()
        .ok_or_else(|| "yt-dlp.exe not found in bin/. Download tools first.".to_string())?;
    let start_s = start.to_string();
    let end_s = end.to_string();
    let args = [
        "--flat-playlist",
        "--playlist-start",
        &start_s,
        "--playlist-end",
        &end_s,
        "--dump-json",
        "--no-warnings",
        &u,
    ];
    let output = run_ytdlp_with_options(&ytdlp, cookies_browser, true, false, false, |cmd| {
        cmd.args(args);
    })?;

    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut tracks = Vec::new();
    let mut total: Option<u32> = None;
    for line in stdout.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if total.is_none() {
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(line) {
                total = v
                    .get("playlist_count")
                    .or_else(|| v.get("n_entries"))
                    .and_then(|x| x.as_u64())
                    .filter(|&n| n > 0)
                    .map(|n| n.min(u32::MAX as u64) as u32);
            }
        }
        if let Some(track) = parse_track_json(line, MediaSource::YouTube) {
            tracks.push(track);
        }
    }

    if tracks.is_empty() && !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(summarize_ytdlp_error(stderr.trim(), output.status.code()));
    }

    Ok((tracks, total))
}

fn resolve_url_for_source(
    url: &str,
    source: MediaSource,
    cookies_browser: Option<&str>,
) -> Result<Vec<Track>, String> {
    let mut u = url.trim().to_string();
    if u.is_empty() {
        return Ok(Vec::new());
    }
    if u.to_ascii_lowercase().contains("://m.soundcloud.com/") {
        u = u
            .replace("://m.soundcloud.com/", "://soundcloud.com/")
            .replace("://M.SOUNDCLOUD.COM/", "://soundcloud.com/");
    }

    let use_cookies = source == MediaSource::YouTube;
    let lower = u.to_ascii_lowercase();
    let is_sc_playlist = (source == MediaSource::SoundCloud || is_soundcloud_url(&u))
        && (lower.contains("/sets/") || lower.contains("on.soundcloud.com"));

    if is_sc_playlist {
        // Fast path: resolve SoundCloud playlists via api-v2 (batches stub track IDs by 50)
        // so large 150-200+ track sets load in ~1-2s instead of stalling inside yt-dlp.
        if let Ok(api_tracks) = resolve_soundcloud_playlist_api(&u) {
            if !api_tracks.is_empty() {
                return Ok(api_tracks);
            }
        }
        // Fallback: yt-dlp capped at 60 tracks.
        return run_ytdlp_json_lines(
            &[
                "--yes-playlist",
                "--playlist-end",
                "60",
                "--dump-json",
                "--no-warnings",
                &u,
            ],
            MediaSource::SoundCloud,
            None,
            false,
        );
    }

    run_ytdlp_json_lines(
        &[
            "--flat-playlist",
            "--playlist-end",
            "250",
            "--dump-json",
            "--no-warnings",
            &u,
        ],
        source,
        if use_cookies { cookies_browser } else { None },
        use_cookies,
    )
}

/// Resolves direct stream URL(s) for a track URL using `yt-dlp -f <fmt> -g` with a 3-hour
/// in-memory cache. Foreground calls can be cancelled via `cancel_active_resolve()`.
pub fn resolve_stream(
    url: &str,
    video_enabled: bool,
    cookies_browser: Option<&str>,
) -> Result<ResolvedStream, String> {
    let u = url.trim();
    if u.is_empty() {
        return Err("Track URL is empty.".to_string());
    }
    let effective_video = video_enabled && !is_soundcloud_url(u);
    resolve_stream_internal(u, effective_video, cookies_browser, true)
}

fn resolve_stream_internal(
    url: &str,
    video_enabled: bool,
    cookies_browser: Option<&str>,
    track_active: bool,
) -> Result<ResolvedStream, String> {
    if let Some(cached) = get_cached_stream(url, video_enabled) {
        return Ok(cached);
    }

    let is_sc = is_soundcloud_url(url);
    if !video_enabled && !is_sc {
        if let Some(fast) = crate::fast_tv::resolve_youtube_audio_fast(url, cookies_browser) {
            put_cached_stream(url, false, fast.clone());
            return Ok(fast);
        }
    }
    if is_sc {
        if let Some(fast_sc) = resolve_soundcloud_stream_fast(url) {
            put_cached_stream(url, false, fast_sc.clone());
            return Ok(fast_sc);
        }
    }

    let ytdlp = find_existing_ytdlp()
        .ok_or_else(|| "yt-dlp.exe not found in bin/. Download tools first.".to_string())?;

    let browser = if is_sc {
        None
    } else {
        cookies_browser.map(str::trim).filter(|b| !b.is_empty())
    };
    let my_gen = ACTIVE_RESOLVE_GEN.load(Ordering::SeqCst);

    let mut final_output =
        run_resolve_stream_cmd(&ytdlp, url, video_enabled, browser, is_sc, false, track_active)?;

    if track_active && ACTIVE_RESOLVE_GEN.load(Ordering::SeqCst) != my_gen {
        return Err("Cancelled".to_string());
    }

    let stdout = String::from_utf8_lossy(&final_output.stdout);
    let mut urls: Vec<String> = stdout
        .lines()
        .map(str::trim)
        .filter(|l| l.starts_with("http://") || l.starts_with("https://"))
        .map(ToString::to_string)
        .collect();

    // If cached browser cookies expired and YouTube asked to sign in, refresh once from browser.
    if (!final_output.status.success() || urls.is_empty()) && browser.is_some() {
        let stderr_lc = String::from_utf8_lossy(&final_output.stderr).to_ascii_lowercase();
        if stderr_lc.contains("sign in to confirm") || stderr_lc.contains("cookies") {
            if let Some(b) = browser {
                invalidate_cached_browser_cookies(b);
            }
            let retry_out = run_resolve_stream_cmd(
                &ytdlp,
                url,
                video_enabled,
                browser,
                is_sc,
                true,
                track_active,
            )?;
            if track_active && ACTIVE_RESOLVE_GEN.load(Ordering::SeqCst) != my_gen {
                return Err("Cancelled".to_string());
            }
            let retry_stdout = String::from_utf8_lossy(&retry_out.stdout);
            urls = retry_stdout
                .lines()
                .map(str::trim)
                .filter(|l| l.starts_with("http://") || l.starts_with("https://"))
                .map(ToString::to_string)
                .collect();
            final_output = retry_out;
        }
    }

    // Fallback: if YouTube returns "No player URL available" / "Requested format is not available",
    // retry once with alternate player clients (`tv,web_embedded,ios`) which bypass broken web player responses.
    if (!final_output.status.success() || urls.is_empty()) && !is_sc {
        let stderr_lc = String::from_utf8_lossy(&final_output.stderr).to_ascii_lowercase();
        if stderr_lc.contains("no player url")
            || stderr_lc.contains("requested format is not available")
            || stderr_lc.contains("missing a url")
            || stderr_lc.contains("unable to extract")
        {
            let retry_out = run_resolve_stream_cmd_with_client(
                &ytdlp,
                url,
                video_enabled,
                browser,
                is_sc,
                false,
                track_active,
                Some("tv,web_embedded,android_vr,ios"),
            )?;
            if track_active && ACTIVE_RESOLVE_GEN.load(Ordering::SeqCst) != my_gen {
                return Err("Cancelled".to_string());
            }
            let retry_stdout = String::from_utf8_lossy(&retry_out.stdout);
            urls = retry_stdout
                .lines()
                .map(str::trim)
                .filter(|l| l.starts_with("http://") || l.starts_with("https://"))
                .map(ToString::to_string)
                .collect();
            final_output = retry_out;
        }
    }

    if !final_output.status.success() || urls.is_empty() {
        let stderr = String::from_utf8_lossy(&final_output.stderr);
        return Err(summarize_ytdlp_error(
            stderr.trim(),
            final_output.status.code(),
        ));
    }

    let mut iter = urls.into_iter();
    let primary_url = iter
        .next()
        .ok_or_else(|| "yt-dlp returned no playable stream URL.".to_string())?;
    let audio_url = iter.next();

    let resolved = ResolvedStream {
        primary_url,
        audio_url,
    };
    put_cached_stream(url, video_enabled, resolved.clone());

    Ok(resolved)
}

/// Error string returned when an offline download is cancelled via `cancel_flag`.
pub const DOWNLOAD_CANCELLED_ERR: &str = "cancelled";

fn remove_dir_all_retry(path: &std::path::Path) {
    for attempt in 0..5 {
        if !path.exists() {
            return;
        }
        if std::fs::remove_dir_all(path).is_ok() {
            return;
        }
        if attempt < 4 {
            std::thread::sleep(Duration::from_millis(60));
        }
    }
}

/// Downloads a track's native audio stream into `data/downloads/<readable_name>.<ext>`.
/// Streams progress fractions (`0.0..=1.0`) via `on_progress`.
#[allow(dead_code)]
pub fn download_track<F>(
    track: &Track,
    cookies_browser: Option<&str>,
    on_progress: F,
) -> Result<PathBuf, String>
where
    F: FnMut(f32),
{
    download_track_cancellable(track, cookies_browser, None, on_progress)
}

/// Downloads a track's native audio stream with cooperative cancellation via `cancel_flag`.
/// On cancellation, kills the entire `yt-dlp.exe` process tree, deletes `_tmp_<id>/`
/// (leaving no `.part`/temp junk), and returns `Err("cancelled")`.
pub fn download_track_cancellable<F>(
    track: &Track,
    cookies_browser: Option<&str>,
    cancel_flag: Option<&AtomicBool>,
    mut on_progress: F,
) -> Result<PathBuf, String>
where
    F: FnMut(f32),
{
    if cancel_flag.is_some_and(|f| f.load(Ordering::Relaxed)) {
        return Err(DOWNLOAD_CANCELLED_ERR.to_string());
    }
    if let Some(existing) = local_track_path(&track.id) {
        on_progress(1.0);
        return Ok(existing);
    }

    let ytdlp = find_existing_ytdlp()
        .ok_or_else(|| "yt-dlp.exe not found in bin/. Download tools first.".to_string())?;
    let dl_dir = downloads_dir();
    let stem = sanitize_track_id(&track.id);
    // Download into an isolated temp directory with a relative ASCII template so
    // non-ASCII user paths and stale HLS `.part-Frag*` files can never cause Errno 22
    // or leave a corrupted audio file in `data/downloads/`.
    let tmp_dir = dl_dir.join(format!("_tmp_{stem}"));
    remove_dir_all_retry(&tmp_dir);
    std::fs::create_dir_all(&tmp_dir)
        .map_err(|e| format!("Failed to create temp download dir: {e}"))?;
    let out_tmpl = format!("{stem}.%(ext)s");

    let is_sc = is_soundcloud_url(&track.url);
    let browser = if is_sc {
        None
    } else {
        cookies_browser.map(str::trim).filter(|b| !b.is_empty())
    };

    let res = run_download_cmd(
        &ytdlp,
        &track.url,
        &tmp_dir,
        &out_tmpl,
        is_sc,
        browser,
        false,
        cancel_flag,
        &mut on_progress,
    );
    let (status, stderr) = match res {
        Ok(pair) => pair,
        Err(e) => {
            remove_dir_all_retry(&tmp_dir);
            return Err(e);
        }
    };

    if cancel_flag.is_some_and(|f| f.load(Ordering::Relaxed)) {
        remove_dir_all_retry(&tmp_dir);
        return Err(DOWNLOAD_CANCELLED_ERR.to_string());
    }

    // If cached browser cookies expired on YouTube, refresh once and retry.
    let (final_status, final_stderr) = if !status.success() && browser.is_some() {
        let lower = stderr.to_ascii_lowercase();
        if lower.contains("sign in to confirm") || lower.contains("cookies") {
            remove_dir_all_retry(&tmp_dir);
            std::fs::create_dir_all(&tmp_dir)
                .map_err(|e| format!("Failed to recreate temp download dir: {e}"))?;
            if let Some(b) = browser {
                invalidate_cached_browser_cookies(b);
            }
            match run_download_cmd(
                &ytdlp,
                &track.url,
                &tmp_dir,
                &out_tmpl,
                is_sc,
                browser,
                true,
                cancel_flag,
                &mut on_progress,
            ) {
                Ok(pair) => pair,
                Err(e) => {
                    remove_dir_all_retry(&tmp_dir);
                    return Err(e);
                }
            }
        } else {
            (status, stderr)
        }
    } else {
        (status, stderr)
    };

    if cancel_flag.is_some_and(|f| f.load(Ordering::Relaxed)) {
        remove_dir_all_retry(&tmp_dir);
        return Err(DOWNLOAD_CANCELLED_ERR.to_string());
    }

    if !final_status.success() {
        remove_dir_all_retry(&tmp_dir);
        return Err(summarize_ytdlp_error(
            final_stderr.trim(),
            final_status.code(),
        ));
    }

    let moved = move_completed_audio_file(&tmp_dir, &dl_dir, &stem, track);
    remove_dir_all_retry(&tmp_dir);
    let saved = moved?;
    on_progress(1.0);
    Ok(saved)
}

fn sanitize_windows_filename_part(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut last_space = true;
    for ch in raw.chars() {
        let replaced = match ch {
            '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => ' ',
            c if c.is_control() => ' ',
            c => c,
        };
        if replaced.is_whitespace() {
            if !last_space {
                out.push(' ');
                last_space = true;
            }
        } else {
            out.push(replaced);
            last_space = false;
        }
    }
    out.trim_matches(|c: char| c == ' ' || c == '.').to_string()
}

fn is_windows_reserved_name(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    matches!(
        upper.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

/// Builds a clean, Windows-safe human-readable filename stem like `"Artist - Title"` (<=90 chars).
fn build_readable_filename_stem(track: &Track) -> String {
    let clean_title = sanitize_windows_filename_part(&track.title);
    let raw_artist = track
        .channel
        .trim()
        .strip_suffix(" - Topic")
        .unwrap_or(track.channel.trim());
    let clean_artist = sanitize_windows_filename_part(raw_artist);

    let combined = if clean_artist.is_empty()
        || clean_artist.eq_ignore_ascii_case("unknown")
        || clean_artist.eq_ignore_ascii_case("local file")
        || clean_title
            .to_lowercase()
            .contains(&clean_artist.to_lowercase())
    {
        clean_title
    } else if clean_title.is_empty() {
        clean_artist
    } else {
        format!("{clean_artist} - {clean_title}")
    };

    let mut truncated: String = combined.chars().take(90).collect();
    truncated = truncated
        .trim_matches(|c: char| c == ' ' || c == '.')
        .to_string();
    if truncated.is_empty() || is_windows_reserved_name(&truncated) {
        return sanitize_track_id(&track.id);
    }
    truncated
}

fn move_completed_audio_file(
    tmp_dir: &std::path::Path,
    dl_dir: &std::path::Path,
    temp_stem: &str,
    track: &Track,
) -> Result<PathBuf, String> {
    const EXTS: &[&str] = &[
        "opus", "webm", "m4a", "mp3", "ogg", "aac", "mp4", "flac", "wav",
    ];
    let entries = std::fs::read_dir(tmp_dir)
        .map_err(|e| format!("Failed to read temp download dir: {e}"))?;
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if !EXTS.contains(&ext.as_str()) {
            continue;
        }
        let file_stem = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("");
        if file_stem != temp_stem {
            continue;
        }

        let readable_stem = build_readable_filename_stem(track);
        let mut final_name = format!("{readable_stem}.{ext}");
        let mut target = dl_dir.join(&final_name);

        // Disambiguate if another track already occupies this human-readable filename.
        let occupied_by_other = indexed_owner_of_filename(&final_name)
            .is_some_and(|owner| owner != track.id);
        if occupied_by_other || (target.exists() && indexed_owner_of_filename(&final_name).is_none())
        {
            let short_id: String = temp_stem.chars().take(8).collect();
            final_name = format!("{readable_stem} ({short_id}).{ext}");
            target = dl_dir.join(&final_name);
        }

        let _ = std::fs::remove_file(&target);
        std::fs::rename(&path, &target)
            .or_else(|_| std::fs::copy(&path, &target).map(|_| ()))
            .map_err(|e| format!("Failed to save downloaded file: {e}"))?;
        register_downloaded_file(&track.id, &final_name);
        return Ok(target);
    }
    Err("Download finished, but no audio file was found in temp dir.".to_string())
}

#[allow(clippy::too_many_arguments)]
fn run_download_cmd<F>(
    ytdlp: &std::path::Path,
    url: &str,
    work_dir: &std::path::Path,
    out_tmpl: &str,
    is_soundcloud: bool,
    cookies_browser: Option<&str>,
    force_refresh_cookies: bool,
    cancel_flag: Option<&AtomicBool>,
    on_progress: &mut F,
) -> Result<(std::process::ExitStatus, String), String>
where
    F: FnMut(f32),
{
    if cancel_flag.is_some_and(|f| f.load(Ordering::Relaxed)) {
        return Err(DOWNLOAD_CANCELLED_ERR.to_string());
    }

    let js_rt = if is_soundcloud {
        None
    } else {
        cached_js_runtime()
    };
    // Offline downloads prefer native `.m4a`/`.mp3` (no ffmpeg transcoding required),
    // while streaming keeps `bestaudio/best` (Opus).
    let fmt = if is_soundcloud {
        "http_mp3_1_0/bestaudio[ext=mp3]/bestaudio[ext=m4a]/http_aac_1_0/bestaudio[protocol=https]/bestaudio[protocol^=http]/bestaudio/best"
    } else {
        "bestaudio[ext=m4a]/bestaudio[ext=mp3]/bestaudio/best"
    };

    let (mut cmd, _export_guard) =
        prepare_ytdlp_command(ytdlp, cookies_browser, !is_soundcloud, force_refresh_cookies);
    cmd.current_dir(work_dir)
        .env("PYTHONUTF8", "1")
        .env("PYTHONIOENCODING", "utf-8");
    if let Some(rt) = js_rt.as_deref() {
        cmd.args(["--js-runtimes", rt, "--remote-components", "ejs:github"]);
    }
    cmd.args([
        "-f",
        fmt,
        "--no-part",
        "--no-continue",
        "--no-mtime",
        "--windows-filenames",
        "--fragment-retries",
        "5",
        "--newline",
        "--progress",
        "--no-warnings",
        "--no-playlist",
        "-o",
        out_tmpl,
        "--",
        url,
    ]);

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("Failed to spawn yt-dlp.exe for download: {e}"))?;
    let pid = child.id();

    let stderr_handle = child.stderr.take().map(|mut err_pipe| {
        std::thread::spawn(move || {
            let mut buf = String::new();
            let _ = err_pipe.read_to_string(&mut buf);
            buf
        })
    });

    let (prog_tx, prog_rx) = std::sync::mpsc::channel::<f32>();
    let stdout_handle = child.stdout.take().map(|stdout| {
        std::thread::spawn(move || {
            let reader = BufReader::new(stdout);
            for line in reader.lines().map_while(Result::ok) {
                if let Some(frac) = parse_download_progress(&line) {
                    if prog_tx.send(frac).is_err() {
                        break;
                    }
                }
            }
        })
    });

    loop {
        while let Ok(frac) = prog_rx.try_recv() {
            on_progress(frac);
        }
        if cancel_flag.is_some_and(|f| f.load(Ordering::Relaxed)) {
            kill_process_tree(pid);
            let _ = child.wait();
            return Err(DOWNLOAD_CANCELLED_ERR.to_string());
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                if let Some(h) = stdout_handle {
                    let _ = h.join();
                }
                while let Ok(frac) = prog_rx.try_recv() {
                    on_progress(frac);
                }
                let stderr = stderr_handle
                    .and_then(|h| h.join().ok())
                    .unwrap_or_default();
                return Ok((status, stderr));
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(80)),
            Err(e) => {
                kill_process_tree(pid);
                let _ = child.wait();
                return Err(format!("Failed waiting for yt-dlp download: {e}"));
            }
        }
    }
}

fn parse_download_progress(line: &str) -> Option<f32> {
    let rest = line.trim().strip_prefix("[download]")?;
    let pct_pos = rest.find('%')?;
    let before = rest[..pct_pos].trim();
    let num_str = before.split_whitespace().last()?;
    let pct = num_str.parse::<f32>().ok()?;
    Some((pct / 100.0).clamp(0.0, 1.0))
}

fn prepare_ytdlp_command(
    ytdlp: &std::path::Path,
    cookies_browser: Option<&str>,
    allow_cookies: bool,
    force_refresh_cookies: bool,
) -> (Command, Option<std::sync::MutexGuard<'static, ()>>) {
    let mut cmd = Command::new(ytdlp);
    cmd.args([
        "-4",
        "--socket-timeout",
        "25",
        "--retries",
        "5",
        "--extractor-retries",
        "5",
        "--retry-sleep",
        "linear=1::2",
        "--cache-dir",
    ])
    .arg(ytdlp_cache_dir());

    if let Some(proxy) = get_global_proxy() {
        cmd.arg("--proxy").arg(proxy);
    }

    let browser = if allow_cookies {
        cookies_browser.map(str::trim).filter(|b| !b.is_empty())
    } else {
        None
    };

    let custom_cookies = if allow_cookies {
        get_global_cookies_file().filter(|p| std::path::Path::new(p).is_file())
    } else {
        None
    };

    let export_guard = if let Some(ref cp) = custom_cookies {
        cmd.arg("--cookies").arg(cp);
        None
    } else if let Some(b) = browser {
        let cached = cached_browser_cookies_path(b);
        if !force_refresh_cookies && is_fresh_cookie_file(&cached) {
            cmd.arg("--cookies").arg(&cached);
            None
        } else {
            let guard = cookie_export_lock().lock().ok();
            if !force_refresh_cookies && is_fresh_cookie_file(&cached) {
                cmd.arg("--cookies").arg(&cached);
                None
            } else {
                let _ = std::fs::create_dir_all(data_dir());
                cmd.args(["--cookies-from-browser", b])
                    .arg("--cookies")
                    .arg(&cached);
                guard
            }
        }
    } else if allow_cookies {
        let cookies_path = data_dir().join("cookies.txt");
        if cookies_path.is_file() {
            cmd.arg("--cookies").arg(&cookies_path);
        }
        None
    } else {
        None
    };

    cmd.stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .stdin(Stdio::null());
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);

    (cmd, export_guard)
}

fn run_ytdlp_with_options(
    ytdlp: &std::path::Path,
    cookies_browser: Option<&str>,
    allow_cookies: bool,
    force_refresh_cookies: bool,
    track_active: bool,
    configure: impl FnOnce(&mut Command),
) -> Result<Output, String> {
    let (mut cmd, _export_guard) =
        prepare_ytdlp_command(ytdlp, cookies_browser, allow_cookies, force_refresh_cookies);
    configure(&mut cmd);

    if !track_active {
        return cmd
            .output()
            .map_err(|e| format!("Failed to spawn yt-dlp.exe: {e}"));
    }

    let child = cmd
        .spawn()
        .map_err(|e| format!("Failed to spawn yt-dlp.exe: {e}"))?;
    let pid = child.id();
    if let Ok(mut slot) = active_resolve_pid().lock() {
        *slot = Some(pid);
    }
    let res = child
        .wait_with_output()
        .map_err(|e| format!("Failed waiting for yt-dlp.exe: {e}"));
    if let Ok(mut slot) = active_resolve_pid().lock() {
        if *slot == Some(pid) {
            *slot = None;
        }
    }
    res
}

fn run_resolve_stream_cmd(
    ytdlp: &std::path::Path,
    url: &str,
    video_enabled: bool,
    cookies_browser: Option<&str>,
    is_soundcloud: bool,
    force_refresh_cookies: bool,
    track_active: bool,
) -> Result<Output, String> {
    run_resolve_stream_cmd_with_client(
        ytdlp,
        url,
        video_enabled,
        cookies_browser,
        is_soundcloud,
        force_refresh_cookies,
        track_active,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
fn run_resolve_stream_cmd_with_client(
    ytdlp: &std::path::Path,
    url: &str,
    video_enabled: bool,
    cookies_browser: Option<&str>,
    is_soundcloud: bool,
    force_refresh_cookies: bool,
    track_active: bool,
    player_clients: Option<&str>,
) -> Result<Output, String> {
    let js_rt = if is_soundcloud {
        None
    } else {
        cached_js_runtime()
    };
    let fmt = if is_soundcloud {
        soundcloud_format()
    } else {
        ytdl_format(video_enabled)
    };
    run_ytdlp_with_options(
        ytdlp,
        cookies_browser,
        !is_soundcloud,
        force_refresh_cookies,
        track_active,
        |cmd| {
            if let Some(rt) = js_rt.as_deref() {
                cmd.args(["--js-runtimes", rt, "--remote-components", "ejs:github"]);
            }
            if let Some(clients) = player_clients {
                cmd.args([
                    "--extractor-args",
                    &format!("youtube:player_client={clients}"),
                ]);
            }
            cmd.args(["-f", fmt, "-g", "--no-warnings", "--no-playlist", "--", url]);
        },
    )
}

fn detect_js_runtime() -> Option<String> {
    crate::downloader::find_js_runtime().map(|(kind, path)| format!("{kind}:{}", path.display()))
}

fn run_ytdlp_json_lines(
    args: &[&str],
    default_source: MediaSource,
    cookies_browser: Option<&str>,
    allow_cookies: bool,
) -> Result<Vec<Track>, String> {
    let ytdlp = find_existing_ytdlp()
        .ok_or_else(|| "yt-dlp.exe not found in bin/. Download tools first.".to_string())?;

    let output = run_ytdlp_with_options(
        &ytdlp,
        cookies_browser,
        allow_cookies,
        false,
        false,
        |cmd| {
            cmd.args(args);
        },
    )?;

    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut tracks = Vec::new();
    for line in stdout.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(track) = parse_track_json(line, default_source) {
            tracks.push(track);
        }
    }

    if tracks.is_empty() && !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(summarize_ytdlp_error(stderr.trim(), output.status.code()));
    }

    Ok(tracks)
}

fn summarize_ytdlp_error(stderr: &str, exit_code: Option<i32>) -> String {
    let err_line = stderr
        .lines()
        .map(str::trim)
        .find(|l| l.starts_with("ERROR:"))
        .or_else(|| stderr.lines().map(str::trim).find(|l| !l.is_empty()));

    let Some(line) = err_line else {
        return match exit_code {
            Some(c) => format!("yt-dlp exited with code {c}"),
            None => "yt-dlp failed without output.".to_string(),
        };
    };

    let lower = line.to_ascii_lowercase();
    if lower.contains("sign in to confirm") && lower.contains("not a bot") {
        return "YouTube requires sign-in (bot check). Choose a browser in Cookies (or add data/cookies.txt) and retry.".to_string();
    }
    if lower.contains("could not copy") && lower.contains("cookie") {
        return "Could not read browser cookies (close the browser and retry, or try Firefox / data/cookies.txt).".to_string();
    }
    if lower.contains("failed to decrypt") && lower.contains("dpapi") {
        return "Could not decrypt browser cookies (try Firefox or export data/cookies.txt).".to_string();
    }
    if lower.contains("read timed out")
        || lower.contains("connect timeout")
        || lower.contains("connection aborted")
        || lower.contains("connection reset")
    {
        if let Some(host) = extract_timeout_host(line) {
            return format!(
                "Connection timed out reaching {host}. Enable or check Proxy in the sidebar and retry."
            );
        }
        return "Connection timed out. Enable or check Proxy in the sidebar and retry.".to_string();
    }

    let clean = line.strip_prefix("ERROR:").unwrap_or(line).trim();
    if lower.contains("no player url")
        || lower.contains("yt-dlp -u")
        || lower.contains("confirm you are on the latest")
        || lower.contains("requested format is not available")
        || lower.contains("signature extraction")
        || lower.contains("nsig")
        || lower.contains("unable to extract")
    {
        return format!("yt-dlp error: {clean} — update yt-dlp in Settings → OTHER");
    }
    format!("yt-dlp error: {clean}")
}

fn extract_timeout_host(line: &str) -> Option<&str> {
    if let Some(pos) = line.find("host='") {
        let rest = &line[pos + 6..];
        let end = rest.find('\'')?;
        return Some(&rest[..end]);
    }
    for domain in ["api-v2.soundcloud.com", "soundcloud.com", "youtube.com", "youtu.be"] {
        if line.to_ascii_lowercase().contains(domain) {
            return Some(domain);
        }
    }
    None
}

fn is_supported_thumb_url(u: &str) -> bool {
    let lower = u.to_ascii_lowercase();
    (lower.starts_with("http://") || lower.starts_with("https://"))
        && !lower.contains(".webp")
        && !lower.contains("/vi_webp/")
}

fn pick_thumbnail_url(v: &serde_json::Value, source: MediaSource) -> Option<String> {
    // For YouTube, always let Track::thumb_url() build clean `i.ytimg.com/vi/{id}/mqdefault.jpg`
    // instead of expiring signed `?sqp=...` URLs.
    if source == MediaSource::YouTube {
        return None;
    }

    if let Some(thumbs) = v.get("thumbnails").and_then(|t| t.as_array()) {
        let mut fallback: Option<String> = None;
        for thumb in thumbs {
            let Some(u) = thumb.get("url").and_then(|x| x.as_str()).map(str::trim) else {
                continue;
            };
            if !is_supported_thumb_url(u) {
                continue;
            }
            if source == MediaSource::YouTube && u.contains("mqdefault") {
                return Some(u.to_string());
            }
            if source == MediaSource::SoundCloud && (u.contains("t300x300") || u.contains("t500x500"))
            {
                return Some(u.to_string());
            }
            let width = thumb.get("width").and_then(|w| w.as_u64()).unwrap_or(0);
            if fallback.is_none() || (120..=500).contains(&width) {
                fallback = Some(u.to_string());
            }
        }
        if let Some(f) = fallback {
            return Some(upgrade_soundcloud_thumb(f, source));
        }
    }

    v.get("thumbnail")
        .and_then(|x| x.as_str())
        .map(str::trim)
        .filter(|u| is_supported_thumb_url(u))
        .map(|u| upgrade_soundcloud_thumb(u.to_string(), source))
}

fn upgrade_soundcloud_thumb(url: String, source: MediaSource) -> String {
    if source == MediaSource::SoundCloud && url.contains("-large.jpg") {
        url.replace("-large.jpg", "-t300x300.jpg")
    } else {
        url
    }
}

fn parse_track_json(line: &str, default_source: MediaSource) -> Option<Track> {
    let v: serde_json::Value = serde_json::from_str(line).ok()?;
    if v.get("_type").and_then(|t| t.as_str()) == Some("playlist") {
        return None;
    }
    let id = v
        .get("id")
        .and_then(|x| {
            x.as_str()
                .map(ToString::to_string)
                .or_else(|| x.as_u64().map(|n| n.to_string()))
        })
        .unwrap_or_default()
        .trim()
        .to_string();
    let title = v
        .get("title")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .trim()
        .to_string();

    if title.is_empty()
        || title == "[Deleted video]"
        || title == "[Private video]"
        || id.is_empty()
    {
        return None;
    }

    let channel = v
        .get("channel")
        .or_else(|| v.get("uploader"))
        .or_else(|| v.get("artist"))
        .or_else(|| v.get("creator"))
        .and_then(|x| x.as_str())
        .unwrap_or("Unknown")
        .trim()
        .to_string();

    let duration_secs = v
        .get("duration")
        .and_then(|x| x.as_f64().or_else(|| x.as_u64().map(|u| u as f64)))
        .unwrap_or(0.0)
        .max(0.0)
        .round() as u64;

    let raw_url = v
        .get("webpage_url")
        .or_else(|| v.get("original_url"))
        .or_else(|| v.get("url"))
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .trim();

    let extractor = v
        .get("extractor_key")
        .or_else(|| v.get("extractor"))
        .or_else(|| v.get("ie_key"))
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_ascii_lowercase();

    let source = if extractor.contains("soundcloud") || is_soundcloud_url(raw_url) {
        MediaSource::SoundCloud
    } else {
        default_source
    };

    let url = if raw_url.starts_with("http://") || raw_url.starts_with("https://") {
        raw_url.to_string()
    } else if source == MediaSource::YouTube {
        format!("https://www.youtube.com/watch?v={id}")
    } else {
        return None;
    };

    let thumbnail_url = pick_thumbnail_url(&v, source);

    Some(Track {
        id,
        title,
        channel,
        duration_secs,
        url,
        thumbnail_url,
        source,
    })
}

#[derive(Debug, Default)]
pub struct AccountSyncResult {
    pub yt_likes: Vec<Track>,
    pub yt_playlists: Vec<crate::models::Playlist>,
    pub sc_likes: Vec<Track>,
    pub sc_playlists: Vec<crate::models::Playlist>,
    pub notes: Vec<String>,
}

/// Syncs YouTube likes/playlists (via active `cookies.txt` or `--cookies-from-browser`)
/// and SoundCloud likes/playlists (via optional `oauth_token`).
pub fn sync_accounts(_cookies_browser: Option<&str>, include_playlists: bool) -> AccountSyncResult {
    let mut out = AccountSyncResult::default();
    if get_global_sc_token().is_some() {
        // 1) SoundCloud Likes
        match sc_api_get_with_refresh("/me/likes/tracks?limit=100&linked_partitioning=1", 15) {
            Ok((body, _)) => {
                if let Ok(v) = serde_json::from_str::<serde_json::Value>(&body) {
                    if let Some(arr) = v.get("collection").and_then(|c| c.as_array()) {
                        for item in arr {
                            let track_obj = item.get("track").unwrap_or(item);
                            if let Some(t) = parse_sc_api_track(track_obj, None) {
                                out.sc_likes.push(t);
                            }
                        }
                    }
                }
            }
            Err(e) => out.notes.push(format!("SC likes err: {e}")),
        }

        // 2) SoundCloud Playlists — only when opted in
        if include_playlists {
        match sc_api_get_with_refresh("/me/playlists?limit=25&linked_partitioning=1", 15) {
            Ok((body, _)) => {
                if let Ok(v) = serde_json::from_str::<serde_json::Value>(&body) {
                    if let Some(arr) = v.get("collection").and_then(|c| c.as_array()) {
                        for pl in arr {
                            let name = pl
                                .get("title")
                                .and_then(|x| x.as_str())
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .unwrap_or("")
                                .to_string();
                            if name.is_empty() {
                                continue;
                            }
                            let mut tracks = Vec::new();
                            if let Some(raw_tracks) = pl.get("tracks").and_then(|t| t.as_array()) {
                                for tr in raw_tracks {
                                    if let Some(t) = parse_sc_api_track(tr, None) {
                                        tracks.push(t);
                                    }
                                }
                            }
                            if !tracks.is_empty() {
                                out.sc_playlists.push(crate::models::Playlist {
                                    name: format!("[SC] {name}"),
                                    tracks,
                                });
                            }
                        }
                    }
                }
            }
            Err(e) => out.notes.push(format!("SC playlists err: {e}")),
        }
        }
    }

    out
}
