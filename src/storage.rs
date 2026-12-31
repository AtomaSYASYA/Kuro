use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{ErrorKind, Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream, UdpSocket};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread::{self, JoinHandle};
use std::time::Duration;

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

use crate::models::{ForYouFeed, Library, MediaSource, Track};

pub const WIFI_SYNC_PORT: u16 = 17985;
const MAX_SYNC_BODY_BYTES: usize = 16 * 1024 * 1024;

const AUDIO_EXTENSIONS: &[&str] = &[
    "opus", "webm", "m4a", "mp3", "ogg", "aac", "mp4", "flac", "wav",
];

/// Base directory for portable app data (`bin/`, `data/`): directory containing the executable,
/// falling back to the current working directory.
pub fn base_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| PathBuf::from("."))
}

pub fn data_dir() -> PathBuf {
    base_dir().join("data")
}

pub fn library_path() -> PathBuf {
    data_dir().join("library.json")
}

pub fn for_you_cache_path() -> PathBuf {
    data_dir().join("for_you_cache.json")
}

pub fn load_for_you_cache() -> Option<ForYouFeed> {
    let raw = fs::read_to_string(for_you_cache_path()).ok()?;
    let feed: ForYouFeed = serde_json::from_str(&raw).ok()?;
    if feed.mixes.is_empty() && feed.quick_picks.is_empty() && feed.tracks.is_empty() {
        None
    } else {
        Some(feed)
    }
}

pub fn save_for_you_cache(feed: &ForYouFeed) -> Result<(), String> {
    let dir = data_dir();
    fs::create_dir_all(&dir).map_err(|e| format!("Failed to create data dir: {e}"))?;
    let json = serde_json::to_string(feed)
        .map_err(|e| format!("Failed to serialize For You cache: {e}"))?;
    let path = for_you_cache_path();
    let tmp = path.with_extension("json.tmp");
    fs::write(&tmp, json).map_err(|e| format!("Failed to write temp For You cache: {e}"))?;
    fs::rename(&tmp, &path).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        format!("Failed to save For You cache: {e}")
    })
}

pub fn downloads_dir() -> PathBuf {
    let dir = data_dir().join("downloads");
    let _ = fs::create_dir_all(&dir);
    dir
}

const AUDIO_CACHE_MAX_BYTES: u64 = 250 * 1024 * 1024;
const AUDIO_CACHE_MAX_FILE_BYTES: u64 = 26 * 1024 * 1024;
const AUDIO_CACHE_MAX_DURATION_SECS: u64 = 15 * 60;

pub fn audio_cache_dir() -> PathBuf {
    let dir = data_dir().join("audio_cache");
    let _ = fs::create_dir_all(&dir);
    dir
}

pub fn audio_cache_path(track_id: &str) -> Option<PathBuf> {
    let path = audio_cache_dir().join(format!("{}.audio", sanitize_track_id(track_id)));
    let meta = fs::metadata(&path).ok()?;
    if !meta.is_file() || meta.len() < 32 * 1024 {
        return None;
    }
    Some(path)
}

/// Quietly caches a direct HTTP audio stream (`<= 15m`, `<= 26 MB`, non-HLS) in `data/audio_cache/`
/// on a background thread so replaying or pressing Prev starts in ~0ms.
pub fn maybe_cache_audio_async(
    track_id: String,
    url: String,
    duration_secs: u64,
    proxy: Option<String>,
) {
    let low = url.to_ascii_lowercase();
    if !low.starts_with("http")
        || low.contains(".m3u8")
        || low.contains("hls_playlist")
        || duration_secs > AUDIO_CACHE_MAX_DURATION_SECS
        || audio_cache_path(&track_id).is_some()
    {
        return;
    }
    let _ = thread::Builder::new()
        .name("kuro-audio-cache".to_string())
        .spawn(move || {
            thread::sleep(Duration::from_millis(2500));
            if audio_cache_path(&track_id).is_some() {
                return;
            }
            let dir = audio_cache_dir();
            let safe = sanitize_track_id(&track_id);
            let target = dir.join(format!("{safe}.audio"));
            let tmp = dir.join(format!("{safe}.tmp"));
            let mut cmd = Command::new("curl.exe");
            cmd.args([
                "-fsSL",
                "--ipv4",
                "--http1.1",
                "--ssl-no-revoke",
                "--max-time",
                "60",
                "--max-filesize",
                &AUDIO_CACHE_MAX_FILE_BYTES.to_string(),
                "-A",
                "Kuro/2.8",
                "-o",
            ]);
            cmd.arg(&tmp);
            if let Some(ref p) = proxy {
                if !p.trim().is_empty() {
                    cmd.arg("-x").arg(p.trim());
                }
            }
            cmd.arg(&url)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            #[cfg(windows)]
            cmd.creation_flags(CREATE_NO_WINDOW);
            let ok = cmd.status().is_ok_and(|s| s.success());
            let valid_size = fs::metadata(&tmp)
                .ok()
                .is_some_and(|m| m.is_file() && m.len() >= 32 * 1024 && m.len() <= AUDIO_CACHE_MAX_FILE_BYTES);
            if ok && valid_size {
                let _ = fs::remove_file(&target);
                if fs::rename(&tmp, &target).is_err() {
                    let _ = fs::remove_file(&tmp);
                } else {
                    trim_audio_cache(&dir);
                }
            } else {
                let _ = fs::remove_file(&tmp);
            }
        });
}

fn trim_audio_cache(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut files: Vec<(PathBuf, u64, std::time::SystemTime)> = entries
        .flatten()
        .filter_map(|e| {
            let p = e.path();
            if p.extension().and_then(|x| x.to_str()) != Some("audio") {
                return None;
            }
            let meta = e.metadata().ok()?;
            let mtime = meta.modified().unwrap_or(std::time::UNIX_EPOCH);
            Some((p, meta.len(), mtime))
        })
        .collect();
    let mut total: u64 = files.iter().map(|(_, len, _)| *len).sum();
    if total <= AUDIO_CACHE_MAX_BYTES {
        return;
    }
    files.sort_by_key(|(_, _, mtime)| *mtime);
    for (p, len, _) in files {
        if total <= AUDIO_CACHE_MAX_BYTES {
            break;
        }
        if fs::remove_file(p).is_ok() {
            total = total.saturating_sub(len);
        }
    }
}

/// Sanitizes a track ID into a Windows-safe filename stem (max 64 chars).
pub fn sanitize_track_id(track_id: &str) -> String {
    let sanitized: String = track_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .take(64)
        .collect();
    if sanitized.is_empty() {
        "track".to_string()
    } else {
        sanitized
    }
}

fn is_audio_file(path: &Path) -> bool {
    if !path.is_file() {
        return false;
    }
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    AUDIO_EXTENSIONS.contains(&ext.as_str())
}

fn download_index_path() -> PathBuf {
    data_dir().join("downloads").join(".index.json")
}

fn load_download_index() -> HashMap<String, String> {
    let Ok(raw) = fs::read_to_string(download_index_path()) else {
        return HashMap::new();
    };
    serde_json::from_str(&raw).unwrap_or_default()
}

fn save_download_index(index: &HashMap<String, String>) {
    let dir = downloads_dir();
    let Ok(json) = serde_json::to_string_pretty(index) else {
        return;
    };
    let path = dir.join(".index.json");
    let tmp = path.with_extension("json.tmp");
    if fs::write(&tmp, json).is_ok() {
        if fs::rename(&tmp, &path).is_err() {
            let _ = fs::remove_file(&tmp);
        }
    }
}

/// Records the human-readable filename (inside `data/downloads/`) for a downloaded `track_id`.
pub fn register_downloaded_file(track_id: &str, filename: &str) {
    let mut index = load_download_index();
    index.insert(track_id.to_string(), filename.to_string());
    save_download_index(&index);
}

/// Returns `Some(track_id)` if `filename` is already claimed in `.index.json` by a different track.
pub fn indexed_owner_of_filename(filename: &str) -> Option<String> {
    let index = load_download_index();
    let lower = filename.to_lowercase();
    index
        .into_iter()
        .find(|(_, f)| f.to_lowercase() == lower)
        .map(|(id, _)| id)
}

/// Returns the downloaded or user-dropped local audio file path for `track_id` if present.
/// Checks `.index.json` (human-readable names) first, then exact stem, then `sanitize_track_id`.
pub fn local_track_path(track_id: &str) -> Option<PathBuf> {
    let dir = data_dir().join("downloads");
    if let Some(filename) = load_download_index().get(track_id) {
        let p = dir.join(filename);
        if is_audio_file(&p) {
            return Some(p);
        }
    }
    let target_sanitized = sanitize_track_id(track_id);
    let entries = fs::read_dir(&dir).ok()?;
    let mut sanitized_match: Option<PathBuf> = None;
    for entry in entries.flatten() {
        let path = entry.path();
        if !is_audio_file(&path) {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        if stem == track_id {
            return Some(path);
        }
        if sanitized_match.is_none() && stem == target_sanitized {
            sanitized_match = Some(path);
        }
    }
    sanitized_match
}

/// Scans `data/downloads/` for supported local audio files (including custom user-dropped files).
/// Skips files already registered in `.index.json` so human-readable downloads aren't duplicated.
pub fn scan_local_tracks() -> Vec<Track> {
    let dir = data_dir().join("downloads");
    let Ok(entries) = fs::read_dir(&dir) else {
        return Vec::new();
    };
    let indexed_files: HashSet<String> = load_download_index()
        .into_values()
        .map(|f| f.to_lowercase())
        .collect();
    let mut tracks = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !is_audio_file(&path) {
            continue;
        }
        if let Some(fname) = path.file_name().and_then(|n| n.to_str()) {
            if indexed_files.contains(&fname.to_lowercase()) {
                continue;
            }
        }
        let Some(stem) = path.file_stem().map(|s| s.to_string_lossy().to_string()) else {
            continue;
        };
        if stem.is_empty() {
            continue;
        }
        tracks.push(Track {
            id: stem.clone(),
            title: stem,
            channel: "Local file".to_string(),
            duration_secs: 0,
            url: path.to_string_lossy().to_string(),
            thumbnail_url: None,
            source: MediaSource::YouTube,
        });
    }
    tracks.sort_by(|a, b| a.title.to_lowercase().cmp(&b.title.to_lowercase()));
    tracks
}

/// Deletes any local audio file(s) matching `track_id` from `data/downloads/`.
/// Checks `.index.json` first, then exact stem (Cyrillic/custom names), then `sanitize_track_id`.
pub fn delete_downloaded_file(track_id: &str) -> Result<bool, String> {
    let dir = data_dir().join("downloads");
    let mut index = load_download_index();
    let indexed_filename = index.remove(track_id);
    let mut removed = false;

    if let Some(filename) = indexed_filename {
        let path = dir.join(filename);
        if path.is_file() {
            fs::remove_file(&path).map_err(|e| format!("Failed to delete file: {e}"))?;
            removed = true;
        }
        save_download_index(&index);
        if removed {
            return Ok(true);
        }
    }

    let Ok(entries) = fs::read_dir(&dir) else {
        return Ok(false);
    };
    let target_sanitized = sanitize_track_id(track_id);
    let mut exact_matches = Vec::new();
    let mut sanitized_matches = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !is_audio_file(&path) {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        if stem == track_id {
            exact_matches.push(path);
        } else if stem == target_sanitized {
            sanitized_matches.push(path);
        }
    }
    let targets = if !exact_matches.is_empty() {
        exact_matches
    } else {
        sanitized_matches
    };
    for path in targets {
        fs::remove_file(&path).map_err(|e| format!("Failed to delete file: {e}"))?;
        removed = true;
    }
    Ok(removed)
}

/// Sums the total size in bytes of downloaded audio files in `data/downloads/`.
pub fn downloads_total_bytes() -> u64 {
    let dir = data_dir().join("downloads");
    let Ok(entries) = fs::read_dir(&dir) else {
        return 0;
    };
    let mut total: u64 = 0;
    for entry in entries.flatten() {
        let path = entry.path();
        if !is_audio_file(&path) {
            continue;
        }
        if let Ok(meta) = fs::metadata(&path) {
            total = total.saturating_add(meta.len());
        }
    }
    total
}

pub fn load_library() -> Library {
    let path = library_path();
    let Ok(raw) = fs::read_to_string(&path) else {
        return Library::default();
    };
    let mut lib: Library = serde_json::from_str(&raw).unwrap_or_default();
    lib.apply_taste_decay();
    lib
}

pub fn save_library(lib: &Library) -> Result<(), String> {
    let dir = data_dir();
    fs::create_dir_all(&dir).map_err(|e| format!("Failed to create data dir: {e}"))?;
    let json = serde_json::to_string_pretty(lib)
        .map_err(|e| format!("Failed to serialize library: {e}"))?;
    let path = library_path();
    let tmp = path.with_extension("json.tmp");
    fs::write(&tmp, json).map_err(|e| format!("Failed to write temp library file: {e}"))?;
    fs::rename(&tmp, &path).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        format!("Failed to save library file: {e}")
    })
}

/// Default backup path in the user's `Downloads` folder (`kuro-library-backup.json`).
pub fn default_backup_path() -> PathBuf {
    if let Some(home) = std::env::var_os("USERPROFILE") {
        let dl = PathBuf::from(home).join("Downloads");
        if dl.is_dir() {
            return dl.join("kuro-library-backup.json");
        }
    }
    data_dir().join("kuro-library-backup.json")
}

/// Exports a clean copy of the current `library.json` to `dest`.
pub fn export_library_copy(dest: &Path) -> Result<(), String> {
    if let Some(parent) = dest.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("Failed to create export directory: {e}"))?;
        }
    }
    let src = library_path();
    if src.is_file() {
        fs::copy(&src, dest)
            .map(|_| ())
            .map_err(|e| format!("Failed to export library.json: {e}"))
    } else {
        let json = serde_json::to_string_pretty(&Library::default())
            .map_err(|e| format!("Failed to serialize library: {e}"))?;
        fs::write(dest, json).map_err(|e| format!("Failed to write library backup: {e}"))
    }
}

/// Imports a `library.json` file from `src` in either `MERGE` (default) or `REPLACE` mode,
/// saves to disk, and returns a short human-readable summary.
pub fn import_library_file(src: &Path, lib: &mut Library, replace: bool) -> Result<String, String> {
    let raw = fs::read_to_string(src)
        .map_err(|e| format!("Failed to read {}: {e}", src.display()))?;
    let incoming: Library = serde_json::from_str(&raw)
        .map_err(|e| format!("Invalid library.json format: {e}"))?;

    if replace {
        lib.replace_from(incoming);
        save_library(lib)?;
        Ok(format!(
            "Replaced library: {} liked, {} playlists, {} profiles",
            lib.favorites.len(),
            lib.playlists.len(),
            lib.subscribed_profiles.len()
        ))
    } else {
        let fav_before = lib.favorites.len();
        let pl_before = lib.playlists.len();
        let trk_before: usize = lib.playlists.iter().map(|p| p.tracks.len()).sum();

        lib.merge_from(incoming);
        save_library(lib)?;

        let fav_added = lib.favorites.len().saturating_sub(fav_before);
        let pl_added = lib.playlists.len().saturating_sub(pl_before);
        let trk_after: usize = lib.playlists.iter().map(|p| p.tracks.len()).sum();
        let trk_added = trk_after.saturating_sub(trk_before);

        Ok(format!(
            "Merged library: +{fav_added} liked, +{pl_added} playlists, +{trk_added} tracks"
        ))
    }
}

/// Opens a native Windows file picker for selecting a `library.json` file.
#[cfg(windows)]
pub fn pick_library_json_file() -> Option<PathBuf> {
    let ps = "Add-Type -AssemblyName System.Windows.Forms; \
              $dlg = New-Object System.Windows.Forms.OpenFileDialog; \
              $dlg.Filter = 'Kuro Library (*.json)|*.json|All Files (*.*)|*.*'; \
              $dlg.Title = 'Import library.json'; \
              if ($dlg.ShowDialog() -eq [System.Windows.Forms.DialogResult]::OK) { Write-Output $dlg.FileName }";
    let mut cmd = Command::new("powershell.exe");
    cmd.args(["-NoProfile", "-STA", "-Command", ps])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW);
    let out = cmd.output().ok()?;
    let path_str = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if path_str.is_empty() {
        None
    } else {
        Some(PathBuf::from(path_str))
    }
}

#[cfg(not(windows))]
pub fn pick_library_json_file() -> Option<PathBuf> {
    None
}

/// Local device-only account credentials (never exported into `library.json` or Wi-Fi Sync!).
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct AccountPrefs {
    #[serde(default)]
    pub cookies_file: Option<String>,
    #[serde(default)]
    pub soundcloud_token: Option<String>,
    #[serde(default = "default_true_acc")]
    pub auto_sync_accounts: bool,
    #[serde(default)]
    pub sync_playlists: bool,
}

fn default_true_acc() -> bool {
    false
}

impl Default for AccountPrefs {
    fn default() -> Self {
        Self {
            cookies_file: None,
            soundcloud_token: None,
            auto_sync_accounts: false,
            sync_playlists: false,
        }
    }
}

pub fn accounts_path() -> PathBuf {
    data_dir().join("accounts.json")
}

pub fn load_account_prefs() -> AccountPrefs {
    let p = accounts_path();
    let Ok(raw) = fs::read_to_string(&p) else {
        return AccountPrefs::default();
    };
    serde_json::from_str(&raw).unwrap_or_default()
}

pub fn save_account_prefs(prefs: &AccountPrefs) -> Result<(), String> {
    let dir = data_dir();
    fs::create_dir_all(&dir).map_err(|e| format!("Failed to create data dir: {e}"))?;
    let json = serde_json::to_string_pretty(prefs)
        .map_err(|e| format!("Failed to serialize accounts.json: {e}"))?;
    fs::write(accounts_path(), json).map_err(|e| format!("Failed to save accounts.json: {e}"))
}

#[cfg(windows)]
pub fn pick_cookies_txt_file() -> Option<PathBuf> {
    let ps = "Add-Type -AssemblyName System.Windows.Forms; \
              $dlg = New-Object System.Windows.Forms.OpenFileDialog; \
              $dlg.Filter = 'Netscape Cookies (*.txt)|*.txt|All Files (*.*)|*.*'; \
              $dlg.Title = 'Import YouTube cookies.txt'; \
              if ($dlg.ShowDialog() -eq [System.Windows.Forms.DialogResult]::OK) { Write-Output $dlg.FileName }";
    let mut cmd = Command::new("powershell.exe");
    cmd.args(["-NoProfile", "-STA", "-Command", ps])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW);
    let out = cmd.output().ok()?;
    let path_str = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if path_str.is_empty() {
        None
    } else {
        Some(PathBuf::from(path_str))
    }
}

#[cfg(not(windows))]
pub fn pick_cookies_txt_file() -> Option<PathBuf> {
    None
}

/// Detects the machine's real physical LAN IPv4 address for Wi-Fi sync with Kuro Android,
/// avoiding virtual/VPN TUN adapters (Happ, sing-box, wintun, vEthernet, etc.).
pub fn local_lan_ip() -> String {
    #[cfg(windows)]
    {
        if let Some(ip) = detect_lan_ip_from_ipconfig() {
            return ip;
        }
    }

    if let Ok(socket) = UdpSocket::bind("0.0.0.0:0") {
        if socket.connect("8.8.8.8:80").is_ok() {
            if let Ok(std::net::SocketAddr::V4(addr)) = socket.local_addr() {
                let ip = *addr.ip();
                if is_usable_lan_ipv4(ip) {
                    return ip.to_string();
                }
            }
        }
    }
    "127.0.0.1".to_string()
}

fn is_usable_lan_ipv4(ip: Ipv4Addr) -> bool {
    let oct = ip.octets();
    if ip.is_loopback() || ip.is_link_local() || ip.is_unspecified() || ip.is_multicast() {
        return false;
    }
    // Exclude common VPN / TUN / virtual / Windows Mobile Hotspot ranges:
    // 198.18.0.0/15, 172.16.0.0/12, and 192.168.137.0/24 (Windows ICS / Hotspot).
    if oct[0] == 198 && (oct[1] == 18 || oct[1] == 19) {
        return false;
    }
    if oct[0] == 172 && (16..=31).contains(&oct[1]) {
        return false;
    }
    if oct[0] == 192 && oct[1] == 168 && oct[2] == 137 {
        return false;
    }
    true
}

#[cfg(windows)]
fn detect_lan_ip_from_ipconfig() -> Option<String> {
    let mut cmd = Command::new("ipconfig");
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW);
    let output = cmd.output().ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);

    const VIRTUAL_MARKERS: &[&str] = &[
        "tun",
        "wintun",
        "sing-box",
        "singbox",
        "happ",
        "vethernet",
        "hyper-v",
        "vmware",
        "virtualbox",
        "docker",
        "wsl",
        "tap",
        "tailscale",
        "zerotier",
        "wireguard",
        "loopback",
        "bluetooth",
        "vpn",
        "npcap",
    ];

    let mut current_virtual = false;
    let mut current_ip: Option<Ipv4Addr> = None;
    let mut current_has_gw = false;
    let mut best: Option<(u8, Ipv4Addr)> = None;

    let flush = |best: &mut Option<(u8, Ipv4Addr)>,
                 is_virt: bool,
                 ip_opt: Option<Ipv4Addr>,
                 has_gw: bool| {
        if is_virt {
            return;
        }
        let Some(ip) = ip_opt else {
            return;
        };
        if !is_usable_lan_ipv4(ip) {
            return;
        }
        let oct = ip.octets();
        let rank: u8 = if oct[0] == 192 && oct[1] == 168 {
            if has_gw { 4 } else { 3 }
        } else if oct[0] == 10 {
            if has_gw { 2 } else { 1 }
        } else {
            0
        };
        if best.is_none_or(|(best_rank, _)| rank > best_rank) {
            *best = Some((rank, ip));
        }
    };

    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        // Unindented lines ending with ':' start a new adapter section in `ipconfig`.
        if !line.starts_with(' ') && !line.starts_with('\t') && trimmed.ends_with(':') {
            flush(&mut best, current_virtual, current_ip, current_has_gw);
            let lower = trimmed.to_ascii_lowercase();
            current_virtual = VIRTUAL_MARKERS.iter().any(|m| lower.contains(m));
            current_ip = None;
            current_has_gw = false;
            continue;
        }
        if let Some((_, rhs)) = trimmed.split_once(':') {
            let val = rhs.trim();
            if trimmed.to_ascii_lowercase().contains("ipv4") {
                let ip_str = val.split(|c: char| !c.is_ascii_digit() && c != '.').next().unwrap_or("");
                if let Ok(ip) = ip_str.parse::<Ipv4Addr>() {
                    current_ip = Some(ip);
                }
            } else if !val.is_empty() && val.parse::<Ipv4Addr>().is_ok() {
                // On any locale, a non-empty IPv4 value on a gateway line indicates active routing
                // (ignore subnet masks starting with 255.).
                if !val.starts_with("255.") {
                    current_has_gw = true;
                }
            }
        }
    }
    flush(&mut best, current_virtual, current_ip, current_has_gw);

    best.map(|(_, ip)| ip.to_string())
}

/// Lightweight local HTTP server (`GET/POST /library.json`) for wireless two-way sync
/// with Kuro Android. Stops cleanly on `Drop`.
pub struct WifiSyncServer {
    stop: Arc<AtomicBool>,
    replace_mode: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
    pub url: String,
}

impl WifiSyncServer {
    pub fn start(
        port: u16,
        replace_mode: bool,
        on_merged: mpsc::Sender<Library>,
    ) -> Result<Self, String> {
        let listener = TcpListener::bind(("0.0.0.0", port))
            .map_err(|e| format!("Failed to start Wi-Fi sync on port {port}: {e}"))?;
        listener
            .set_nonblocking(true)
            .map_err(|e| format!("Failed to configure sync socket: {e}"))?;

        let ip = local_lan_ip();
        let url = format!("http://{ip}:{port}");
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);
        let replace_flag = Arc::new(AtomicBool::new(replace_mode));
        let replace_ref = Arc::clone(&replace_flag);

        let handle = thread::spawn(move || {
            while !stop_flag.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        handle_sync_connection(
                            stream,
                            replace_ref.load(Ordering::Relaxed),
                            &on_merged,
                        );
                    }
                    Err(e) if e.kind() == ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(120));
                    }
                    Err(_) => {
                        thread::sleep(Duration::from_millis(150));
                    }
                }
            }
        });

        Ok(Self {
            stop,
            replace_mode: replace_flag,
            handle: Some(handle),
            url,
        })
    }

    pub fn set_replace_mode(&self, replace: bool) {
        self.replace_mode.store(replace, Ordering::Relaxed);
    }
}

impl Drop for WifiSyncServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn handle_sync_connection(
    mut stream: TcpStream,
    replace_mode: bool,
    on_merged: &mpsc::Sender<Library>,
) {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));

    let mut buf = Vec::with_capacity(4096);
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        match stream.read(&mut chunk) {
            Ok(0) => return,
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    break pos + 4;
                }
                if buf.len() > 64 * 1024 {
                    write_http_response(
                        &mut stream,
                        "413 Payload Too Large",
                        "application/json",
                        br#"{"error":"headers too large"}"#,
                    );
                    return;
                }
            }
            Err(_) => return,
        }
    };

    let header_text = String::from_utf8_lossy(&buf[..header_end]);
    let mut lines = header_text.lines();
    let req_line = lines.next().unwrap_or("");
    let mut parts = req_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let raw_path = parts.next().unwrap_or("");
    let path = raw_path.split('?').next().unwrap_or(raw_path);

    if method == "OPTIONS" {
        write_http_response(&mut stream, "204 No Content", "text/plain", b"");
        return;
    }

    if path != "/library.json" && !(method == "GET" && path == "/") {
        write_http_response(
            &mut stream,
            "404 Not Found",
            "application/json",
            br#"{"error":"not found"}"#,
        );
        return;
    }

    if method == "GET" {
        let lib = load_library();
        let body = serde_json::to_vec_pretty(&lib).unwrap_or_else(|_| b"{}".to_vec());
        write_http_response(&mut stream, "200 OK", "application/json; charset=utf-8", &body);
        return;
    }

    if method == "POST" {
        let mut content_len: usize = 0;
        for line in lines {
            if let Some((k, v)) = line.split_once(':') {
                if k.trim().eq_ignore_ascii_case("content-length") {
                    content_len = v.trim().parse::<usize>().unwrap_or(0);
                }
            }
        }
        if content_len > MAX_SYNC_BODY_BYTES {
            write_http_response(
                &mut stream,
                "413 Payload Too Large",
                "application/json",
                br#"{"error":"library too large"}"#,
            );
            return;
        }

        let mut body = buf[header_end..].to_vec();
        while body.len() < content_len {
            match stream.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => {
                    let remain = content_len - body.len();
                    body.extend_from_slice(&chunk[..n.min(remain)]);
                }
                Err(_) => break,
            }
        }
        body.truncate(content_len);

        let Ok(incoming) = serde_json::from_slice::<Library>(&body) else {
            write_http_response(
                &mut stream,
                "400 Bad Request",
                "application/json",
                br#"{"error":"invalid library.json"}"#,
            );
            return;
        };

        let mut current = load_library();
        if replace_mode {
            current.replace_from(incoming);
        } else {
            current.merge_from(incoming);
        }
        if let Err(e) = save_library(&current) {
            let err_json = serde_json::json!({ "error": e }).to_string();
            write_http_response(
                &mut stream,
                "500 Internal Server Error",
                "application/json",
                err_json.as_bytes(),
            );
            return;
        }

        let _ = on_merged.send(current.clone());
        let resp_body = serde_json::to_vec_pretty(&current).unwrap_or_else(|_| b"{}".to_vec());
        write_http_response(
            &mut stream,
            "200 OK",
            "application/json; charset=utf-8",
            &resp_body,
        );
        return;
    }

    write_http_response(
        &mut stream,
        "405 Method Not Allowed",
        "application/json",
        br#"{"error":"method not allowed"}"#,
    );
}

fn write_http_response(stream: &mut TcpStream, status: &str, content_type: &str, body: &[u8]) {
    let header = format!(
        "HTTP/1.1 {status}\r\n\
         Content-Type: {content_type}\r\n\
         Content-Length: {}\r\n\
         Access-Control-Allow-Origin: *\r\n\
         Access-Control-Allow-Methods: GET, POST, OPTIONS\r\n\
         Access-Control-Allow-Headers: Content-Type\r\n\
         Connection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(header.as_bytes());
    if !body.is_empty() {
        let _ = stream.write_all(body);
    }
    let _ = stream.flush();
}
