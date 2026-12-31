use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::Duration;

#[cfg(windows)]
use std::os::windows::process::CommandExt;

use crate::models::DownloadProgress;
use crate::storage::base_dir;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

const USER_AGENT: &str = "yt-lite-player/0.1";
const YTDLP_URL: &str = "https://github.com/yt-dlp/yt-dlp/releases/latest/download/yt-dlp.exe";
const DENO_LATEST_URL: &str =
    "https://github.com/denoland/deno/releases/latest/download/deno-x86_64-pc-windows-msvc.zip";
const MPV_REPOS: &[&str] = &[
    "shinchiro/mpv-winbuild-cmake",
    "zhongfly/mpv-winbuild",
];

pub struct ToolPaths {
    pub ytdlp: PathBuf,
    pub mpv: PathBuf,
}

pub fn bin_dir() -> PathBuf {
    base_dir().join("bin")
}

pub fn ytdlp_path() -> PathBuf {
    bin_dir().join("yt-dlp.exe")
}

pub fn mpv_path() -> PathBuf {
    bin_dir().join("mpv.exe")
}

/// Checks `exe_dir/bin/<name>` first, then `cwd/bin/<name>` (handy for `cargo run`).
fn find_tool(filename: &str) -> Option<PathBuf> {
    let primary = bin_dir().join(filename);
    if primary.is_file() {
        return Some(primary);
    }
    if let Ok(cwd) = std::env::current_dir() {
        let secondary = cwd.join("bin").join(filename);
        if secondary.is_file() {
            return Some(secondary);
        }
    }
    None
}

pub fn find_existing_ytdlp() -> Option<PathBuf> {
    find_tool("yt-dlp.exe")
}

/// Returns the installed `yt-dlp.exe --version` string (e.g. `"2026.12.12"`).
pub fn get_ytdlp_version() -> Option<String> {
    let exe = find_existing_ytdlp()?;
    let mut cmd = Command::new(&exe);
    cmd.arg("--version")
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .stdin(Stdio::null());
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    let out = cmd.output().ok()?;
    if !out.status.success() {
        return None;
    }
    let ver = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if ver.is_empty() { None } else { Some(ver) }
}

/// Queries GitHub for the latest `yt-dlp` release tag (e.g. `"2026.12.12"`).
/// Uses the zero-rate-limit `releases/latest` HTTP redirect first, falling back to the REST API.
pub fn check_latest_ytdlp_version(proxy: Option<&str>) -> Result<String, String> {
    // 1) Primary: HEAD https://github.com/yt-dlp/yt-dlp/releases/latest -> 302 Location: .../tag/2026.12.12
    let mut head_cmd = Command::new("curl.exe");
    head_cmd.args([
        "-sI",
        "--max-time",
        "12",
        "-H",
        &format!("User-Agent: {USER_AGENT}"),
    ]);
    if let Some(p) = proxy.filter(|s| !s.trim().is_empty()) {
        head_cmd.args(["-x", p]);
    }
    head_cmd
        .arg("https://github.com/yt-dlp/yt-dlp/releases/latest")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .stdin(Stdio::null());
    #[cfg(windows)]
    head_cmd.creation_flags(CREATE_NO_WINDOW);

    if let Ok(out) = head_cmd.output() {
        if out.status.success() {
            let headers = String::from_utf8_lossy(&out.stdout);
            for line in headers.lines() {
                if let Some(rest) = line
                    .strip_prefix("location:")
                    .or_else(|| line.strip_prefix("Location:"))
                {
                    let loc = rest.trim();
                    if let Some(tag) = loc.rsplit("/tag/").next().filter(|s| {
                        !s.is_empty() && *s != loc && !s.contains('/')
                    }) {
                        return Ok(tag.trim().to_string());
                    }
                }
            }
        }
    }

    // 2) Fallback: GitHub REST API (can be rate-limited per IP)
    let mut cmd = Command::new("curl.exe");
    cmd.args([
        "-sSL",
        "--max-time",
        "12",
        "-H",
        &format!("User-Agent: {USER_AGENT}"),
        "-H",
        "Accept: application/vnd.github+json",
    ]);
    if let Some(p) = proxy.filter(|s| !s.trim().is_empty()) {
        cmd.args(["-x", p]);
    }
    cmd.arg("https://api.github.com/repos/yt-dlp/yt-dlp/releases/latest")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .stdin(Stdio::null());
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);

    let out = cmd
        .output()
        .map_err(|e| format!("Failed to run curl.exe: {e}"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(if err.is_empty() {
            "Failed to reach GitHub".to_string()
        } else {
            err
        });
    }
    let v: serde_json::Value = serde_json::from_slice(&out.stdout)
        .map_err(|e| format!("Invalid GitHub API JSON: {e}"))?;
    if let Some(tag) = v
        .get("tag_name")
        .and_then(|t| t.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Ok(tag.to_string());
    }
    if let Some(msg) = v
        .get("message")
        .and_then(|m| m.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Err(msg.to_string());
    }
    Err("Missing tag_name in GitHub release".to_string())
}

/// Downloads the latest `yt-dlp.exe` release atomically into `bin/yt-dlp.exe` and returns its `--version`.
pub fn update_ytdlp(proxy: Option<&str>) -> Result<String, String> {
    let dir = bin_dir();
    fs::create_dir_all(&dir).map_err(|e| format!("Failed to create bin/: {e}"))?;
    let dest = find_existing_ytdlp().unwrap_or_else(ytdlp_path);
    let tmp = dest.with_extension("exe.new");
    let _ = fs::remove_file(&tmp);

    let mut cmd = Command::new("curl.exe");
    cmd.args([
        "-fSL",
        "--max-time",
        "120",
        "-H",
        &format!("User-Agent: {USER_AGENT}"),
    ]);
    if let Some(p) = proxy.filter(|s| !s.trim().is_empty()) {
        cmd.args(["-x", p]);
    }
    cmd.arg("-o").arg(&tmp).arg(YTDLP_URL)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .stdin(Stdio::null());
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);

    let out = cmd
        .output()
        .map_err(|e| format!("Failed to spawn curl.exe: {e}"))?;
    if !out.status.success() {
        let _ = fs::remove_file(&tmp);
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(if err.is_empty() {
            "Failed to download yt-dlp.exe".to_string()
        } else {
            err
        });
    }
    let size = fs::metadata(&tmp).map(|m| m.len()).unwrap_or(0);
    if size < 5 * 1024 * 1024 {
        let _ = fs::remove_file(&tmp);
        return Err(format!("Downloaded yt-dlp.exe too small ({size} bytes)"));
    }
    let _ = fs::remove_file(&dest);
    fs::rename(&tmp, &dest).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        format!("Failed to replace yt-dlp.exe: {e}")
    })?;
    Ok(get_ytdlp_version().unwrap_or_else(|| "updated".to_string()))
}

pub const KURO_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Parses a semver-like tag (`"v2.6.8"` or `"2.6.8"`) into `(major, minor, patch)`.
pub fn parse_semver(tag: &str) -> Option<(u32, u32, u32)> {
    let clean = tag.trim().trim_start_matches('v').trim_start_matches('V');
    let mut parts = clean.split(['.', '-', '+']);
    let major = parts.next()?.parse::<u32>().ok()?;
    let minor = parts.next().and_then(|s| s.parse::<u32>().ok()).unwrap_or(0);
    let patch = parts.next().and_then(|s| s.parse::<u32>().ok()).unwrap_or(0);
    Some((major, minor, patch))
}

pub fn is_newer_kuro_version(current: &str, latest: &str) -> bool {
    match (parse_semver(current), parse_semver(latest)) {
        (Some(c), Some(l)) => l > c,
        _ => {
            let c = current.trim().trim_start_matches('v').trim_start_matches('V');
            let l = latest.trim().trim_start_matches('v').trim_start_matches('V');
            !l.is_empty() && l != c
        }
    }
}

/// Checks `AtomaSYASYA/Kuro` latest GitHub release tag via zero-rate-limit HTTP redirect.
pub fn check_latest_kuro_version(proxy: Option<&str>) -> Result<String, String> {
    let mut cmd = Command::new("curl.exe");
    cmd.args([
        "-sI",
        "--max-time",
        "12",
        "-H",
        &format!("User-Agent: {USER_AGENT}"),
    ]);
    if let Some(p) = proxy.filter(|s| !s.trim().is_empty()) {
        cmd.args(["-x", p]);
    }
    cmd.arg("https://github.com/AtomaSYASYA/Kuro/releases/latest")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .stdin(Stdio::null());
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);

    let out = cmd
        .output()
        .map_err(|e| format!("Failed to run curl.exe: {e}"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(if err.is_empty() {
            "Failed to reach GitHub".to_string()
        } else {
            err
        });
    }
    let headers = String::from_utf8_lossy(&out.stdout);
    for line in headers.lines() {
        if let Some(rest) = line
            .strip_prefix("location:")
            .or_else(|| line.strip_prefix("Location:"))
        {
            let loc = rest.trim();
            if let Some(tag) = loc
                .rsplit("/tag/")
                .next()
                .filter(|s| !s.is_empty() && *s != loc && !s.contains('/'))
            {
                return Ok(tag.trim().to_string());
            }
        }
    }
    Err("No release tag found".to_string())
}

/// Downloads `Kuro-portable.zip` for `tag`, extracts `kuro.exe`, schedules safe self-replace
/// via a tiny detached `%TEMP%\kuro-apply-update.cmd` (preserving `data/` and `bin/`), and relaunches.
pub fn download_and_apply_kuro_update(tag: &str, proxy: Option<&str>) -> Result<(), String> {
    let url = format!(
        "https://github.com/AtomaSYASYA/Kuro/releases/download/{tag}/Kuro-portable.zip"
    );
    let temp_dir = std::env::temp_dir();
    let zip_path = temp_dir.join("kuro-update.zip");
    let extract_dir = temp_dir.join("kuro-update-extract");
    let _ = fs::remove_file(&zip_path);
    let _ = fs::remove_dir_all(&extract_dir);

    let mut dl = Command::new("curl.exe");
    dl.args([
        "-fSL",
        "--max-time",
        "180",
        "-H",
        &format!("User-Agent: {USER_AGENT}"),
    ]);
    if let Some(p) = proxy.filter(|s| !s.trim().is_empty()) {
        dl.args(["-x", p]);
    }
    dl.arg("-o")
        .arg(&zip_path)
        .arg(&url)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .stdin(Stdio::null());
    #[cfg(windows)]
    dl.creation_flags(CREATE_NO_WINDOW);

    let out = dl
        .output()
        .map_err(|e| format!("Failed to spawn curl.exe: {e}"))?;
    if !out.status.success() {
        let _ = fs::remove_file(&zip_path);
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(if err.is_empty() {
            "Failed to download Kuro-portable.zip".to_string()
        } else {
            err
        });
    }
    let size = fs::metadata(&zip_path).map(|m| m.len()).unwrap_or(0);
    if size < 1024 * 1024 {
        let _ = fs::remove_file(&zip_path);
        return Err(format!("Downloaded zip too small ({size} bytes)"));
    }

    let ps_cmd = format!(
        "Expand-Archive -Path '{}' -DestinationPath '{}' -Force",
        zip_path.to_string_lossy().replace('\'', "''"),
        extract_dir.to_string_lossy().replace('\'', "''")
    );
    let mut unzip = Command::new("powershell.exe");
    unzip
        .args(["-NoProfile", "-Command", &ps_cmd])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .stdin(Stdio::null());
    #[cfg(windows)]
    unzip.creation_flags(CREATE_NO_WINDOW);
    let uout = unzip
        .output()
        .map_err(|e| format!("Failed to extract update: {e}"))?;
    if !uout.status.success() {
        return Err("Failed to extract Kuro-portable.zip".to_string());
    }

    let new_exe = extract_dir.join("kuro.exe");
    if !new_exe.is_file() {
        return Err("kuro.exe missing inside update archive".to_string());
    }

    let current_exe = std::env::current_exe()
        .map_err(|e| format!("Failed to locate current kuro.exe: {e}"))?;
    let bat_path = temp_dir.join("kuro-apply-update.cmd");
    let script = format!(
        "@echo off\r\nping 127.0.0.1 -n 3 > nul\r\ncopy /Y \"{}\" \"{}\"\r\nstart \"\" \"{}\"\r\ndel /Q \"{}\"\r\nrmdir /S /Q \"{}\"\r\n",
        new_exe.to_string_lossy(),
        current_exe.to_string_lossy(),
        current_exe.to_string_lossy(),
        zip_path.to_string_lossy(),
        extract_dir.to_string_lossy(),
    );
    fs::write(&bat_path, script).map_err(|e| format!("Failed to write update script: {e}"))?;

    let mut runner = Command::new("cmd.exe");
    runner
        .args(["/C", &bat_path.to_string_lossy()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    runner.creation_flags(CREATE_NO_WINDOW);
    runner
        .spawn()
        .map_err(|e| format!("Failed to launch update helper: {e}"))?;

    Ok(())
}

pub fn find_existing_mpv() -> Option<PathBuf> {
    find_tool("mpv.exe")
}

/// Locates a JavaScript runtime required by `yt-dlp` for YouTube signature solving.
/// Order: portable `bin/deno.exe` -> portable `bin/node.exe` -> system `node.exe` -> system `deno.exe`.
pub fn find_js_runtime() -> Option<(&'static str, PathBuf)> {
    find_js_runtime_detailed().map(|(kind, path, _)| (kind, path))
}

fn find_js_runtime_detailed() -> Option<(&'static str, PathBuf, &'static str)> {
    if let Some(p) = find_tool("deno.exe") {
        return Some(("deno", p, "portable"));
    }
    if let Some(p) = find_tool("node.exe") {
        return Some(("node", p, "portable"));
    }

    let node_candidates = [
        r"C:\Program Files\nodejs\node.exe",
        r"C:\Program Files (x86)\nodejs\node.exe",
    ];
    for c in node_candidates {
        let p = PathBuf::from(c);
        if p.is_file() {
            return Some(("node", p, "system"));
        }
    }
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let n = dir.join("node.exe");
            if n.is_file() {
                return Some(("node", n, "system"));
            }
        }
    }

    if let Some(home) = std::env::var_os("USERPROFILE") {
        let d = PathBuf::from(home).join(".deno").join("bin").join("deno.exe");
        if d.is_file() {
            return Some(("deno", d, "system"));
        }
    }
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let d = dir.join("deno.exe");
            if d.is_file() {
                return Some(("deno", d, "system"));
            }
        }
    }

    None
}

/// Human-readable JS runtime status for Settings (e.g. `"node (system)"`, `"deno (portable)"`, `"missing"`).
pub fn js_runtime_status() -> String {
    match find_js_runtime_detailed() {
        Some((kind, _, origin)) => format!("{kind} ({origin})"),
        None => "missing".to_string(),
    }
}

pub fn tools_available() -> bool {
    find_existing_ytdlp().is_some()
        && find_existing_mpv().is_some()
        && find_js_runtime().is_some()
}

pub fn ensure_tools<F>(mut on_progress: F) -> Result<ToolPaths, String>
where
    F: FnMut(DownloadProgress),
{
    fs::create_dir_all(bin_dir()).map_err(|e| format!("Failed to create bin dir: {e}"))?;

    let ytdlp = match find_existing_ytdlp() {
        Some(p) => p,
        None => download_ytdlp(&mut on_progress)?,
    };

    let mpv = match find_existing_mpv() {
        Some(p) => p,
        None => download_mpv(&mut on_progress)?,
    };

    if find_js_runtime().is_none() {
        download_deno(&mut on_progress)?;
    }

    on_progress(DownloadProgress {
        component: "ready".to_string(),
        message: "Ready".to_string(),
        fraction: Some(1.0),
        done: true,
        error: None,
    });

    Ok(ToolPaths { ytdlp, mpv })
}

/// Downloads portable `deno.exe` into `bin/deno.exe` (even if a system runtime is installed),
/// useful for preparing a self-contained portable folder.
pub fn install_portable_deno<F>(mut on_progress: F) -> Result<PathBuf, String>
where
    F: FnMut(DownloadProgress),
{
    download_deno(&mut on_progress)
}

pub fn download_deno<F>(on_progress: &mut F) -> Result<PathBuf, String>
where
    F: FnMut(DownloadProgress),
{
    let dir = bin_dir();
    fs::create_dir_all(&dir).map_err(|e| format!("Failed to create bin dir: {e}"))?;
    let dest = dir.join("deno.exe");

    let tmp_dir = dir.join("_deno_tmp");
    let _ = fs::remove_dir_all(&tmp_dir);
    fs::create_dir_all(&tmp_dir).map_err(|e| format!("Failed to create temp dir: {e}"))?;
    let archive_path = tmp_dir.join("deno-x86_64-pc-windows-msvc.zip");

    let dl_res = download_file_with_curl(DENO_LATEST_URL, &archive_path, "deno", on_progress);
    if let Err(err) = dl_res {
        let _ = fs::remove_dir_all(&tmp_dir);
        return Err(err);
    }

    on_progress(DownloadProgress {
        component: "deno".to_string(),
        message: "Extracting deno.exe...".to_string(),
        fraction: None,
        done: false,
        error: None,
    });

    let extract_res = extract_archive(&archive_path, &tmp_dir);
    if let Err(err) = extract_res {
        let _ = fs::remove_dir_all(&tmp_dir);
        return Err(err);
    }

    let found_exe = match find_file_recursive(&tmp_dir, "deno.exe") {
        Some(p) => p,
        None => {
            let _ = fs::remove_dir_all(&tmp_dir);
            return Err("deno.exe was not found inside downloaded archive".to_string());
        }
    };

    let _ = fs::remove_file(&dest);
    if let Err(e) =
        fs::rename(&found_exe, &dest).or_else(|_| fs::copy(&found_exe, &dest).map(|_| ()))
    {
        let _ = fs::remove_dir_all(&tmp_dir);
        return Err(format!("Failed to install deno.exe: {e}"));
    }

    let _ = fs::remove_dir_all(&tmp_dir);

    if !dest.is_file() {
        return Err("deno.exe missing after extraction".to_string());
    }

    on_progress(DownloadProgress {
        component: "deno".to_string(),
        message: "deno ready".to_string(),
        fraction: Some(1.0),
        done: true,
        error: None,
    });

    Ok(dest)
}

pub fn download_ytdlp<F>(on_progress: &mut F) -> Result<PathBuf, String>
where
    F: FnMut(DownloadProgress),
{
    let dir = bin_dir();
    fs::create_dir_all(&dir).map_err(|e| format!("Failed to create bin dir: {e}"))?;
    let dest = dir.join("yt-dlp.exe");

    download_file_with_curl(YTDLP_URL, &dest, "yt-dlp", on_progress)?;
    Ok(dest)
}

pub fn download_mpv<F>(on_progress: &mut F) -> Result<PathBuf, String>
where
    F: FnMut(DownloadProgress),
{
    let dir = bin_dir();
    fs::create_dir_all(&dir).map_err(|e| format!("Failed to create bin dir: {e}"))?;
    let dest = dir.join("mpv.exe");

    on_progress(DownloadProgress {
        component: "mpv".to_string(),
        message: "Checking latest portable mpv release...".to_string(),
        fraction: None,
        done: false,
        error: None,
    });

    let (asset_name, asset_url) = find_mpv_asset_url()?;
    let tmp_dir = dir.join("_mpv_tmp");
    let _ = fs::remove_dir_all(&tmp_dir);
    fs::create_dir_all(&tmp_dir).map_err(|e| format!("Failed to create temp dir: {e}"))?;
    let archive_path = tmp_dir.join(&asset_name);

    let dl_res = download_file_with_curl(&asset_url, &archive_path, "mpv", on_progress);
    if let Err(err) = dl_res {
        let _ = fs::remove_dir_all(&tmp_dir);
        return Err(err);
    }

    on_progress(DownloadProgress {
        component: "mpv".to_string(),
        message: "Extracting mpv.exe...".to_string(),
        fraction: None,
        done: false,
        error: None,
    });

    let extract_res = extract_archive(&archive_path, &tmp_dir);
    if let Err(err) = extract_res {
        let _ = fs::remove_dir_all(&tmp_dir);
        return Err(err);
    }

    let found_exe = find_file_recursive(&tmp_dir, "mpv.exe")
        .ok_or_else(|| "mpv.exe was not found inside downloaded archive".to_string());
    let found_exe = match found_exe {
        Ok(p) => p,
        Err(err) => {
            let _ = fs::remove_dir_all(&tmp_dir);
            return Err(err);
        }
    };

    // Copy mpv.exe (and any sibling .dll files, if the build isn't fully static) into bin/
    let parent = found_exe.parent().unwrap_or(&tmp_dir);
    if let Ok(entries) = fs::read_dir(parent) {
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
            let name = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            if ext == "dll" || name == "mpv.exe" || name == "mpv.com" {
                let target = dir.join(entry.file_name());
                let _ = fs::remove_file(&target);
                if let Err(e) =
                    fs::rename(&path, &target).or_else(|_| fs::copy(&path, &target).map(|_| ()))
                {
                    let _ = fs::remove_dir_all(&tmp_dir);
                    return Err(format!("Failed to install {name}: {e}"));
                }
            }
        }
    }

    let _ = fs::remove_dir_all(&tmp_dir);

    if !dest.is_file() {
        return Err("mpv.exe missing after extraction".to_string());
    }

    on_progress(DownloadProgress {
        component: "mpv".to_string(),
        message: "mpv ready".to_string(),
        fraction: Some(1.0),
        done: false,
        error: None,
    });

    Ok(dest)
}

fn curl_command() -> Command {
    let mut cmd = Command::new("curl.exe");
    cmd.arg("-fsSL")
        .arg("--ssl-no-revoke")
        .arg("--retry")
        .arg("3")
        .arg("--retry-delay")
        .arg("1")
        .arg("--retry-all-errors")
        .arg("-A")
        .arg(USER_AGENT)
        .arg("--connect-timeout")
        .arg("15")
        .stdin(Stdio::null());
    if let Some(proxy) = crate::ytdlp::get_global_proxy() {
        cmd.arg("-x").arg(proxy);
    }
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    cmd
}

fn resolve_effective_url(url: &str) -> Result<String, String> {
    let output = curl_command()
        .arg("-I")
        .arg("-o")
        .arg("NUL")
        .arg("-w")
        .arg("%{url_effective}")
        .arg("--max-time")
        .arg("30")
        .arg(url)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| format!("Failed to run curl.exe: {e}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(if stderr.is_empty() {
            format!("curl exited with status {}", output.status)
        } else {
            stderr
        });
    }

    let resolved = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if resolved.is_empty() {
        return Err("Empty redirect URL".to_string());
    }
    Ok(resolved)
}

fn fetch_text_with_curl(url: &str) -> Result<String, String> {
    let output = curl_command()
        .arg("--max-time")
        .arg("45")
        .arg(url)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| format!("Failed to run curl.exe: {e}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(if stderr.is_empty() {
            format!("curl exited with status {}", output.status)
        } else {
            stderr
        });
    }

    String::from_utf8(output.stdout).map_err(|e| format!("Invalid UTF-8 response: {e}"))
}

fn pick_best_mpv_asset(candidates: impl Iterator<Item = (String, String)>) -> Option<(String, String)> {
    // Prefer standard x86_64 archive (compatible with all CPUs, avoids dev/debug/v3).
    let mut fallback: Option<(String, String)> = None;
    for (name, url) in candidates {
        if url.is_empty() || !name.starts_with("mpv-") {
            continue;
        }
        if !(name.ends_with(".7z") || name.ends_with(".zip")) {
            continue;
        }
        if name.contains("dev")
            || name.contains("debug")
            || name.contains("aarch64")
            || name.contains("i686")
        {
            continue;
        }
        if name.contains("x86_64") && !name.contains("x86_64-v3") {
            return Some((name, url));
        }
        if name.contains("x86_64-v3") && fallback.is_none() {
            fallback = Some((name, url));
        }
    }
    fallback
}

fn find_mpv_asset_via_html(repo: &str) -> Result<(String, String), String> {
    let latest_url = format!("https://github.com/{repo}/releases/latest");
    let effective = resolve_effective_url(&latest_url)?;
    let tag = effective
        .rsplit("/tag/")
        .next()
        .filter(|t| !t.is_empty() && !t.starts_with("http"))
        .ok_or_else(|| format!("Could not extract release tag from {effective}"))?;

    let assets_url = format!("https://github.com/{repo}/releases/expanded_assets/{tag}");
    let html = fetch_text_with_curl(&assets_url)?;

    let mut candidates = Vec::new();
    let mut rest = html.as_str();
    while let Some(pos) = rest.find("href=\"") {
        rest = &rest[pos + 6..];
        let Some(end) = rest.find('"') else {
            break;
        };
        let href = &rest[..end];
        rest = &rest[end + 1..];

        if !href.contains("/releases/download/") {
            continue;
        }
        let Some(filename) = href.rsplit('/').next() else {
            continue;
        };
        let full_url = if href.starts_with("http://") || href.starts_with("https://") {
            href.to_string()
        } else {
            format!("https://github.com{href}")
        };
        candidates.push((filename.to_string(), full_url));
    }

    pick_best_mpv_asset(candidates.into_iter())
        .ok_or_else(|| format!("{repo} ({tag}): no suitable x86_64 mpv archive found"))
}

fn find_mpv_asset_via_api(repo: &str) -> Result<(String, String), String> {
    let api_url = format!("https://api.github.com/repos/{repo}/releases/latest");
    let body = fetch_text_with_curl(&api_url)?;
    let json: serde_json::Value =
        serde_json::from_str(&body).map_err(|e| format!("{api_url} json error: {e}"))?;
    let assets = json
        .get("assets")
        .and_then(|a| a.as_array())
        .ok_or_else(|| format!("{api_url}: no assets field"))?;

    let iter = assets.iter().filter_map(|asset| {
        let name = asset.get("name").and_then(|v| v.as_str())?;
        let url = asset
            .get("browser_download_url")
            .and_then(|v| v.as_str())?;
        Some((name.to_string(), url.to_string()))
    });

    pick_best_mpv_asset(iter)
        .ok_or_else(|| format!("{api_url}: no suitable x86_64 mpv archive found"))
}

fn find_mpv_asset_url() -> Result<(String, String), String> {
    let mut last_err = String::new();

    // Primary: github.com releases redirect + expanded_assets HTML (avoids api.github.com TLS issues / rate limits).
    for repo in MPV_REPOS {
        match find_mpv_asset_via_html(repo) {
            Ok(pair) => return Ok(pair),
            Err(e) => last_err = format!("{repo} (web): {e}"),
        }
    }

    // Fallback: GitHub REST API.
    for repo in MPV_REPOS {
        match find_mpv_asset_via_api(repo) {
            Ok(pair) => return Ok(pair),
            Err(e) => last_err = format!("{repo} (api): {e}"),
        }
    }

    Err(format!("Failed to locate portable mpv release: {last_err}"))
}

fn download_file_with_curl<F>(
    url: &str,
    dest: &Path,
    component: &str,
    on_progress: &mut F,
) -> Result<(), String>
where
    F: FnMut(DownloadProgress),
{
    let tmp_path = dest.with_extension("part");
    let _ = fs::remove_file(&tmp_path);

    on_progress(DownloadProgress {
        component: component.to_string(),
        message: format!("Downloading {component}..."),
        fraction: None,
        done: false,
        error: None,
    });

    // Capture stderr so failures report cleanly; stdout is redirected to tmp_path via -o.
    let mut child = curl_command()
        .arg("--max-time")
        .arg("600")
        .arg("-o")
        .arg(&tmp_path)
        .arg(url)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("Failed to spawn curl.exe for {component}: {e}"))?;

    let mut last_bytes: u64 = 0;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => {
                if let Ok(meta) = fs::metadata(&tmp_path) {
                    let bytes = meta.len();
                    if bytes >= last_bytes + 256 * 1024 {
                        last_bytes = bytes;
                        let mb = bytes as f64 / (1024.0 * 1024.0);
                        on_progress(DownloadProgress {
                            component: component.to_string(),
                            message: format!("Downloading {component}: {mb:.1} MB"),
                            fraction: None,
                            done: false,
                            error: None,
                        });
                    }
                }
                thread::sleep(Duration::from_millis(200));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = fs::remove_file(&tmp_path);
                return Err(format!("Failed waiting for curl.exe ({component}): {e}"));
            }
        }
    };

    if !status.success() {
        let mut stderr = String::new();
        if let Some(mut err_pipe) = child.stderr.take() {
            let _ = std::io::Read::read_to_string(&mut err_pipe, &mut stderr);
        }
        let _ = fs::remove_file(&tmp_path);
        let msg = stderr.trim();
        return Err(if msg.is_empty() {
            format!("Failed to download {component} (curl exit {status})")
        } else {
            format!("Failed to download {component}: {msg}")
        });
    }

    let size = fs::metadata(&tmp_path).map(|m| m.len()).unwrap_or(0);
    if size == 0 {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!("Downloaded {component} file was empty"));
    }

    let _ = fs::remove_file(dest);
    fs::rename(&tmp_path, dest).map_err(|e| {
        let _ = fs::remove_file(&tmp_path);
        format!("Failed to finalize {component}: {e}")
    })?;

    Ok(())
}

fn extract_archive(archive: &Path, out_dir: &Path) -> Result<(), String> {
    // 1. Try Windows built-in bsdtar (supports .zip and .7z on modern Windows 10/11).
    let mut cmd = Command::new("tar.exe");
    cmd.arg("-xf").arg(archive).arg("-C").arg(out_dir);
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);

    if let Ok(output) = cmd.output() {
        if output.status.success() {
            return Ok(());
        }
        let tar_err = String::from_utf8_lossy(&output.stderr).trim().to_string();

        // 2. Fallback to 7z.exe if installed on PATH or in Program Files.
        let candidates = [
            PathBuf::from("7z.exe"),
            PathBuf::from(r"C:\Program Files\7-Zip\7z.exe"),
            PathBuf::from(r"C:\Program Files (x86)\7-Zip\7z.exe"),
        ];
        for sevenz in candidates {
            let mut zcmd = Command::new(&sevenz);
            zcmd.arg("x")
                .arg("-y")
                .arg(format!("-o{}", out_dir.display()))
                .arg(archive);
            #[cfg(windows)]
            zcmd.creation_flags(CREATE_NO_WINDOW);
            if let Ok(zout) = zcmd.output() {
                if zout.status.success() {
                    return Ok(());
                }
            }
        }

        return Err(format!(
            "Failed to extract mpv archive with tar.exe: {tar_err}"
        ));
    }

    Err("Failed to run tar.exe to extract mpv archive".to_string())
}

fn find_file_recursive(dir: &Path, filename: &str) -> Option<PathBuf> {
    let entries = fs::read_dir(dir).ok()?;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_file() {
            if path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.eq_ignore_ascii_case(filename))
            {
                return Some(path);
            }
        } else if path.is_dir() {
            if let Some(found) = find_file_recursive(&path, filename) {
                return Some(found);
            }
        }
    }
    None
}
