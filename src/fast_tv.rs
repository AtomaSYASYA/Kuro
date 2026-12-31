use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[cfg(windows)]
use std::os::windows::process::CommandExt;

use serde_json::{json, Value};

use crate::downloader::find_js_runtime;
use crate::storage::data_dir;
use crate::ytdlp::{self, ResolvedStream};

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

const TV_CLIENT_NAME: &str = "TVHTML5";
const TV_CLIENT_ID: &str = "7";
const TV_CLIENT_VERSION_DEFAULT: &str = "7.20261220.19.00";
const TV_API_KEY_DEFAULT: &str = "AIzaSyAO_FJ2SlqU8Q4STEHLGCilw_Y9_11qcW8";
const TV_USER_AGENT: &str =
    "Mozilla/5.0 (ChromiumStylePlatform) Cobalt/25.lts.30.1034943-gold (unlike Gecko), Unknown_TV_Unknown_0/Unknown (Unknown, Unknown)";
const YT_CONSENT_COOKIE: &str =
    "SOCS=CAESEwgDEgk0ODE3Nzk3MjQaAmVuIAEaBgiA_LyaBg; CONSENT=YES+cb.20210328-17-p0.en+FX+917";

const EJS_LIB_JS: &str = include_str!("../assets/ejs/lib.min.js");
const EJS_CORE_JS: &str = include_str!("../assets/ejs/core.min.js");

const COOLDOWN_SECS: u64 = 10 * 60;

struct TvConfigCache {
    fetched_at: Option<Instant>,
    client_version: String,
    api_key: String,
    visitor_data: Option<String>,
    delegated_id: Option<String>,
    user_session_id: Option<String>,
    session_index: Option<String>,
    logged_in: bool,
    tcl_player_url: Option<String>,
    tcl_player_file: Option<PathBuf>,
    tv_sts: Option<u64>,
    failures: u32,
    cooldown_until: Option<Instant>,
}

impl Default for TvConfigCache {
    fn default() -> Self {
        Self {
            fetched_at: None,
            client_version: TV_CLIENT_VERSION_DEFAULT.to_string(),
            api_key: TV_API_KEY_DEFAULT.to_string(),
            visitor_data: None,
            delegated_id: None,
            user_session_id: None,
            session_index: None,
            logged_in: false,
            tcl_player_url: None,
            tcl_player_file: None,
            tv_sts: None,
            failures: 0,
            cooldown_until: None,
        }
    }
}

struct WarmJsWorker {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

fn tv_cache() -> &'static Mutex<TvConfigCache> {
    static CACHE: OnceLock<Mutex<TvConfigCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(TvConfigCache::default()))
}

fn js_worker() -> &'static Mutex<Option<WarmJsWorker>> {
    static WORKER: OnceLock<Mutex<Option<WarmJsWorker>>> = OnceLock::new();
    WORKER.get_or_init(|| Mutex::new(None))
}

/// Resets cooldown/config cache (call when cookies or proxy change).
pub fn reset_cache() {
    if let Ok(mut c) = tv_cache().lock() {
        c.fetched_at = None;
        c.failures = 0;
        c.cooldown_until = None;
    }
}

fn record_result(ok: bool, hard_fail: bool) {
    if let Ok(mut c) = tv_cache().lock() {
        if ok {
            c.failures = 0;
            c.cooldown_until = None;
        } else {
            c.failures = c.failures.saturating_add(1);
            if hard_fail || c.failures >= 3 {
                c.cooldown_until = Some(Instant::now() + Duration::from_secs(COOLDOWN_SECS));
            }
        }
    }
}

fn is_available() -> bool {
    tv_cache()
        .lock()
        .ok()
        .map(|c| c.cooldown_until.is_none_or(|until| Instant::now() >= until))
        .unwrap_or(true)
}

/// Fast-path YouTube audio resolver (~0.2–0.5s warm) using `TVHTML5` + persistent Deno/Node V8 EJS worker.
/// Returns `None` on any issue so `ytdlp::resolve_stream_internal` falls back seamlessly to `yt-dlp.exe`.
pub fn resolve_youtube_audio_fast(url: &str, cookies_browser: Option<&str>) -> Option<ResolvedStream> {
    if !is_available() {
        return None;
    }
    let video_id = extract_video_id(url)?;
    let cookies_path = ytdlp::active_cookies_txt_path(cookies_browser)?;
    let cookies_map = parse_netscape_cookies(&cookies_path)?;
    if cookies_map.is_empty() {
        return None;
    }
    let user_cookies = cookies_map
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("; ");

    // 1) Ensure /tv config + 8-digit TCL STS cached
    ensure_tv_config_and_sts(&user_cookies)?;

    let (client_ver, api_key, visitor, delegated, user_sid, session_idx, logged_in, player_url, player_file, tv_sts) = {
        let c = tv_cache().lock().ok()?;
        (
            c.client_version.clone(),
            c.api_key.clone(),
            c.visitor_data.clone(),
            c.delegated_id.clone(),
            c.user_session_id.clone(),
            c.session_index.clone(),
            c.logged_in,
            c.tcl_player_url.clone()?,
            c.tcl_player_file.clone()?,
            c.tv_sts,
        )
    };

    // 2) Call InnerTube TVHTML5 /youtubei/v1/player
    let mut client_obj = json!({
        "clientName": TV_CLIENT_NAME,
        "clientVersion": client_ver,
        "userAgent": TV_USER_AGENT,
        "hl": "en",
        "gl": "US"
    });
    if let Some(ref vis) = visitor {
        client_obj["visitorData"] = Value::String(vis.clone());
    }
    let mut payload = json!({
        "videoId": video_id,
        "context": { "client": client_obj },
        "contentCheckOk": true,
        "racyCheckOk": true
    });
    if let Some(sts) = tv_sts {
        payload["playbackContext"] = json!({
            "contentPlaybackContext": { "signatureTimestamp": sts }
        });
    }

    let full_cookie = format!("{user_cookies}; {YT_CONSENT_COOKIE}");
    let mut headers: Vec<String> = vec![
        format!("User-Agent: {TV_USER_AGENT}"),
        "Content-Type: application/json; charset=utf-8".to_string(),
        "Accept: application/json".to_string(),
        "Origin: https://www.youtube.com".to_string(),
        "X-Origin: https://www.youtube.com".to_string(),
        "Referer: https://www.youtube.com/tv".to_string(),
        format!("X-YouTube-Client-Name: {TV_CLIENT_ID}"),
        format!("X-YouTube-Client-Version: {client_ver}"),
        format!("Cookie: {full_cookie}"),
    ];
    if logged_in {
        headers.push("X-Youtube-Bootstrap-Logged-In: true".to_string());
    }
    if let Some(ref vis) = visitor {
        headers.push(format!("X-Goog-Visitor-Id: {vis}"));
    }
    if let Some(ref del) = delegated {
        headers.push(format!("X-Goog-PageId: {del}"));
    }
    if delegated.is_some() || session_idx.is_some() {
        headers.push(format!(
            "X-Goog-AuthUser: {}",
            session_idx.as_deref().unwrap_or("0")
        ));
    }
    if let Some(auth) = build_sid_auth_header(&cookies_map, user_sid.as_deref()) {
        headers.push(format!("Authorization: {auth}"));
    }

    let api_url = format!(
        "https://www.youtube.com/youtubei/v1/player?key={api_key}&prettyPrint=false"
    );
    let resp_body = curl_post_json(&api_url, &payload.to_string(), &headers, 12)?;
    let root: Value = serde_json::from_str(&resp_body).ok()?;

    let status = root
        .pointer("/playabilityStatus/status")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    if !status.eq_ignore_ascii_case("OK") {
        let reason = root
            .pointer("/playabilityStatus/reason")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        let hard = status.eq_ignore_ascii_case("LOGIN_REQUIRED")
            || reason.contains("not a bot")
            || reason.contains("needs to be reloaded");
        record_result(false, hard);
        return None;
    }

    let streaming = root.get("streamingData")?;
    let chosen = pick_best_audio_format(streaming)?;

    let (base_url, obf_sig, sp) = extract_format_url_and_sig(chosen)?;
    let raw_n = extract_query_param(&base_url, "n");

    let mut final_url = base_url;
    if raw_n.is_some() || obf_sig.is_some() {
        let (n_map, sig_map) = solve_with_warm_js(
            &player_url,
            &player_file,
            raw_n.as_deref(),
            obf_sig.as_deref(),
        )?;
        if let Some(ref s) = obf_sig {
            let clean_sig = sig_map.get(s)?;
            let sep = if final_url.contains('?') { '&' } else { '?' };
            final_url = format!("{final_url}{sep}{sp}={}", url_encode(clean_sig));
        }
        if let Some(ref n) = raw_n {
            let clean_n = n_map.get(n)?;
            final_url = replace_query_param(&final_url, "n", clean_n);
        }
    }

    record_result(true, false);
    Some(ResolvedStream {
        primary_url: final_url,
        audio_url: None,
    })
}

fn ensure_tv_config_and_sts(user_cookies: &str) -> Option<()> {
    {
        let c = tv_cache().lock().ok()?;
        if let Some(at) = c.fetched_at {
            if at.elapsed() < Duration::from_secs(30 * 60)
                && c.tcl_player_url.is_some()
                && c.tcl_player_file.as_ref().is_some_and(|p| p.is_file())
                && c.tv_sts.is_some()
            {
                return Some(());
            }
        }
    }

    let headers = vec![
        format!("User-Agent: {TV_USER_AGENT}"),
        "Accept-Language: en-US,en;q=0.9".to_string(),
        format!("Cookie: {user_cookies}; {YT_CONSENT_COOKIE}"),
    ];
    let html = curl_get("https://www.youtube.com/tv", &headers, 12)?;

    let client_ver = extract_json_str_field(&html, "INNERTUBE_CLIENT_VERSION")
        .unwrap_or_else(|| TV_CLIENT_VERSION_DEFAULT.to_string());
    let api_key = extract_json_str_field(&html, "INNERTUBE_API_KEY")
        .unwrap_or_else(|| TV_API_KEY_DEFAULT.to_string());
    let visitor = extract_json_str_field(&html, "VISITOR_DATA");
    let session_idx = extract_json_str_field(&html, "SESSION_INDEX");
    let logged_in = html.contains("\"LOGGED_IN\":true") || html.contains("\"LOGGED_IN\": true");
    let mut delegated = extract_json_str_field(&html, "DELEGATED_SESSION_ID");
    let mut user_sid = extract_json_str_field(&html, "USER_SESSION_ID");

    if let Some(ds) = extract_json_str_field(&html, "DATASYNC_ID") {
        if let Some((first, second)) = ds.split_once("||") {
            let f = first.trim();
            let s = second.trim();
            if !s.is_empty() {
                if delegated.is_none() && !f.is_empty() {
                    delegated = Some(f.to_string());
                }
                if user_sid.is_none() {
                    user_sid = Some(s.to_string());
                }
            } else if !f.is_empty() && user_sid.is_none() {
                user_sid = Some(f.to_string());
            }
        } else if !ds.trim().is_empty() && user_sid.is_none() {
            user_sid = Some(ds.trim().to_string());
        }
    }

    let player_id = extract_player_id(&html)?;
    let tcl_url = format!(
        "https://www.youtube.com/s/player/{player_id}/player_ias_tcl.vflset/en_US/base.js"
    );
    let _ = std::fs::create_dir_all(data_dir());
    let player_file = data_dir().join(format!(".tv_player_{player_id}.js"));

    let js_body = if player_file.is_file()
        && std::fs::metadata(&player_file).map(|m| m.len()).unwrap_or(0) > 50_000
    {
        std::fs::read_to_string(&player_file).ok()?
    } else {
        let js = curl_get(&tcl_url, &[format!("User-Agent: {TV_USER_AGENT}")], 15)?;
        if js.len() < 50_000 {
            return None;
        }
        let _ = std::fs::write(&player_file, &js);
        js
    };

    let sts = extract_sts(&js_body)?;

    if let Ok(mut c) = tv_cache().lock() {
        c.fetched_at = Some(Instant::now());
        c.client_version = client_ver;
        c.api_key = api_key;
        c.visitor_data = visitor;
        c.delegated_id = delegated;
        c.user_session_id = user_sid;
        c.session_index = session_idx;
        c.logged_in = logged_in;
        c.tcl_player_url = Some(tcl_url);
        c.tcl_player_file = Some(player_file);
        c.tv_sts = Some(sts);
    }
    Some(())
}

fn solve_with_warm_js(
    player_url: &str,
    player_file: &Path,
    n_param: Option<&str>,
    sig_param: Option<&str>,
) -> Option<(HashMap<String, String>, HashMap<String, String>)> {
    let mut guard = js_worker().lock().ok()?;
    if guard.is_none() {
        *guard = spawn_warm_js_worker();
    }
    let worker = guard.as_mut()?;

    let req = json!({
        "player_url": player_url,
        "player_file": player_file.to_string_lossy(),
        "n": n_param.map(|s| vec![s]).unwrap_or_default(),
        "sig": sig_param.map(|s| vec![s]).unwrap_or_default(),
    });
    let line = format!("{req}\n");
    if worker.stdin.write_all(line.as_bytes()).is_err() || worker.stdin.flush().is_err() {
        let _ = worker.child.kill();
        *guard = None;
        return None;
    }

    let mut resp_line = String::new();
    if worker.stdout.read_line(&mut resp_line).is_err() || resp_line.trim().is_empty() {
        let _ = worker.child.kill();
        *guard = None;
        return None;
    }

    let v: Value = serde_json::from_str(resp_line.trim()).ok()?;
    if v.get("ok").and_then(|x| x.as_bool()) != Some(true) {
        return None;
    }
    let mut n_map = HashMap::new();
    if let Some(obj) = v.get("n").and_then(|x| x.as_object()) {
        for (k, val) in obj {
            if let Some(s) = val.as_str() {
                n_map.insert(k.clone(), s.to_string());
            }
        }
    }
    let mut sig_map = HashMap::new();
    if let Some(obj) = v.get("sig").and_then(|x| x.as_object()) {
        for (k, val) in obj {
            if let Some(s) = val.as_str() {
                sig_map.insert(k.clone(), s.to_string());
            }
        }
    }
    Some((n_map, sig_map))
}

fn spawn_warm_js_worker() -> Option<WarmJsWorker> {
    let (kind, bin_path) = find_js_runtime()?;
    let _ = std::fs::create_dir_all(data_dir());
    let worker_path = data_dir().join(".kuro_ejs_worker.js");

    let script = format!(
        r#"
(function() {{
  const OrigFunction = globalThis.Function;
  globalThis.__kuroCaptured = null;
  globalThis.Function = function() {{
    const fn = OrigFunction.apply(this, arguments);
    if (arguments.length === 2 && arguments[0] === "_result") {{
      return function(resultObj) {{
        const r = fn.call(this, resultObj);
        globalThis.__kuroCaptured = resultObj;
        return r;
      }};
    }}
    return fn;
  }};
}})();
{EJS_LIB_JS}
function require(name) {{
  const result = (lib && lib.lib ? lib.lib : lib)[name];
  if (!result) throw new Error("Missing library: " + name);
  return result;
}}
if (typeof structuredClone !== "function") {{
  globalThis.structuredClone = function(x) {{ return JSON.parse(JSON.stringify(x)); }};
}}
{EJS_CORE_JS}

let __kuroSolvers = null;
let __kuroSolversUrl = "";

function readFileText(p) {{
  if (typeof Deno !== "undefined") return Deno.readTextFileSync(p);
  return process.mainModule.require("fs").readFileSync(p, "utf8");
}}

function handleLine(rawLine) {{
  const line = rawLine.trim();
  if (!line) return null;
  try {{
    const msg = JSON.parse(line);
    const reqs = [];
    if (msg.n && msg.n.length) reqs.push({{ type: "n", challenges: msg.n }});
    if (msg.sig && msg.sig.length) reqs.push({{ type: "sig", challenges: msg.sig }});

    if (__kuroSolvers && __kuroSolversUrl === msg.player_url) {{
      const nOut = {{}}, sigOut = {{}};
      for (const ch of (msg.n || [])) nOut[ch] = __kuroSolvers.n(ch);
      for (const ch of (msg.sig || [])) sigOut[ch] = __kuroSolvers.sig(ch);
      return JSON.stringify({{ ok: true, n: nOut, sig: sigOut }});
    }}

    globalThis.__kuroCaptured = null;
    const rawPlayer = readFileText(msg.player_file);
    const out = jsc.default({{ type: "player", player: rawPlayer, requests: reqs, output_preprocessed: false }});
    if (!out || out.type !== "result") {{
      return JSON.stringify({{ ok: false, error: out ? out.error : "no result" }});
    }}
    if (globalThis.__kuroCaptured) {{
      __kuroSolvers = globalThis.__kuroCaptured;
      __kuroSolversUrl = msg.player_url;
    }}
    const nOut = {{}}, sigOut = {{}};
    let idx = 0;
    if (msg.n && msg.n.length && out.responses[idx]) {{
      Object.assign(nOut, out.responses[idx].data || {{}});
      idx++;
    }}
    if (msg.sig && msg.sig.length && out.responses[idx]) {{
      Object.assign(sigOut, out.responses[idx].data || {{}});
    }}
    return JSON.stringify({{ ok: true, n: nOut, sig: sigOut }});
  }} catch (e) {{
    return JSON.stringify({{ ok: false, error: String(e) }});
  }}
}}

if (typeof Deno !== "undefined") {{
  (async () => {{
    const decoder = new TextDecoder();
    const encoder = new TextEncoder();
    let buf = "";
    for await (const chunk of Deno.stdin.readable) {{
      buf += decoder.decode(chunk, {{ stream: true }});
      let nl;
      while ((nl = buf.indexOf("\n")) >= 0) {{
        const line = buf.slice(0, nl);
        buf = buf.slice(nl + 1);
        const res = handleLine(line);
        if (res !== null) {{
          await Deno.stdout.write(encoder.encode(res + "\n"));
        }}
      }}
    }}
  }})();
}} else {{
  const rl = process.mainModule.require("readline").createInterface({{ input: process.stdin }});
  rl.on("line", (line) => {{
    const res = handleLine(line);
    if (res !== null) process.stdout.write(res + "\n");
  }});
}}
"#
    );

    std::fs::write(&worker_path, script).ok()?;

    let mut cmd = Command::new(&bin_path);
    if kind == "deno" {
        cmd.args(["run", "--no-prompt", "--allow-read"])
            .arg(&worker_path);
    } else {
        cmd.arg(&worker_path);
    }
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);

    let mut child = cmd.spawn().ok()?;
    let stdin = child.stdin.take()?;
    let stdout = BufReader::new(child.stdout.take()?);
    Some(WarmJsWorker {
        child,
        stdin,
        stdout,
    })
}

fn pick_best_audio_format(streaming: &Value) -> Option<&Value> {
    let adaptive = streaming
        .get("adaptiveFormats")
        .and_then(|v| v.as_array())
        .map(|a| a.as_slice())
        .unwrap_or(&[]);

    let best_audio = adaptive
        .iter()
        .filter(|fmt| {
            let mime = fmt.get("mimeType").and_then(|x| x.as_str()).unwrap_or("");
            let has_url = fmt.get("url").and_then(|x| x.as_str()).is_some_and(|s| !s.is_empty())
                || fmt.get("signatureCipher").and_then(|x| x.as_str()).is_some_and(|s| !s.is_empty())
                || fmt.get("cipher").and_then(|x| x.as_str()).is_some_and(|s| !s.is_empty());
            mime.to_ascii_lowercase().starts_with("audio/") && has_url
        })
        .max_by_key(|fmt| {
            let br = fmt
                .get("averageBitrate")
                .or_else(|| fmt.get("bitrate"))
                .and_then(|x| x.as_u64())
                .unwrap_or(64_000);
            let mime = fmt
                .get("mimeType")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            let bonus = if mime.contains("opus") || mime.contains("audio/webm") {
                25_000
            } else if mime.contains("audio/mp4") {
                20_000
            } else {
                0
            };
            br + bonus
        });

    if best_audio.is_some() {
        return best_audio;
    }

    streaming
        .get("formats")
        .and_then(|v| v.as_array())
        .and_then(|arr| {
            arr.iter().find(|fmt| {
                fmt.get("url").and_then(|x| x.as_str()).is_some_and(|s| !s.is_empty())
                    || fmt.get("signatureCipher").and_then(|x| x.as_str()).is_some_and(|s| !s.is_empty())
                    || fmt.get("cipher").and_then(|x| x.as_str()).is_some_and(|s| !s.is_empty())
            })
        })
}

fn extract_format_url_and_sig(fmt: &Value) -> Option<(String, Option<String>, String)> {
    if let Some(u) = fmt.get("url").and_then(|x| x.as_str()).filter(|s| s.starts_with("http")) {
        return Some((u.to_string(), None, "sig".to_string()));
    }
    let cipher = fmt
        .get("signatureCipher")
        .or_else(|| fmt.get("cipher"))
        .and_then(|x| x.as_str())?;
    let mut map = HashMap::new();
    for pair in cipher.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            map.insert(url_decode(k), url_decode(v));
        }
    }
    let base_url = map.get("url")?.clone();
    if !base_url.starts_with("http") {
        return None;
    }
    let sig = map.get("s").cloned();
    let sp = map
        .get("sp")
        .filter(|s| !s.is_empty())
        .cloned()
        .unwrap_or_else(|| "sig".to_string());
    Some((base_url, sig, sp))
}

fn extract_video_id(url: &str) -> Option<String> {
    let trimmed = url.trim();
    if trimmed.len() == 11
        && trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Some(trimmed.to_string());
    }
    if let Some(v) = extract_query_param(trimmed, "v") {
        if v.len() == 11 {
            return Some(v);
        }
    }
    if let Some(idx) = trimmed.find("youtu.be/") {
        let rest = &trimmed[idx + 9..];
        let id = rest.split(['?', '&', '/']).next().unwrap_or("");
        if id.len() == 11 {
            return Some(id.to_string());
        }
    }
    None
}

fn parse_netscape_cookies(path: &Path) -> Option<HashMap<String, String>> {
    let raw = std::fs::read_to_string(path).ok()?;
    let mut map = HashMap::new();
    for line in raw.lines() {
        let l = line.trim();
        if l.is_empty() || l.starts_with('#') {
            continue;
        }
        let cols: Vec<&str> = l.split('\t').collect();
        if cols.len() >= 7 {
            let domain = cols[0].to_ascii_lowercase();
            if domain.contains("youtube.com") || domain.contains("google.com") {
                let name = cols[5].trim();
                let val = cols[6].trim();
                if !name.is_empty() && !val.is_empty() {
                    map.insert(name.to_string(), val.to_string());
                }
            }
        }
    }
    Some(map)
}

fn build_sid_auth_header(
    cookies: &HashMap<String, String>,
    user_session_id: Option<&str>,
) -> Option<String> {
    let sapisid = cookies
        .get("SAPISID")
        .or_else(|| cookies.get("__Secure-3PAPISID"));
    let p1 = cookies.get("__Secure-1PAPISID");
    let p3 = cookies.get("__Secure-3PAPISID");
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()?
        .as_secs();
    let origin = "https://www.youtube.com";
    let mut parts = Vec::new();

    let mut add = |scheme: &str, sid: &str| {
        let input = match user_session_id.filter(|s| !s.is_empty()) {
            Some(u) => format!("{u} {ts} {sid} {origin}"),
            None => format!("{ts} {sid} {origin}"),
        };
        let hex = sha1_hex(input.as_bytes());
        let suffix = if user_session_id.is_some_and(|s| !s.is_empty()) {
            "_u"
        } else {
            ""
        };
        parts.push(format!("{scheme} {ts}_{hex}{suffix}"));
    };

    if let Some(s) = sapisid {
        add("SAPISIDHASH", s);
    }
    if let Some(s) = p1 {
        add("SAPISID1PHASH", s);
    }
    if let Some(s) = p3 {
        add("SAPISID3PHASH", s);
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join(" "))
    }
}

fn curl_get(url: &str, headers: &[String], timeout_secs: u32) -> Option<String> {
    let mut cmd = Command::new("curl.exe");
    cmd.args(["-fsSL", "--max-time", &timeout_secs.to_string()]);
    for h in headers {
        cmd.arg("-H").arg(h);
    }
    if let Some(proxy) = ytdlp::get_global_proxy() {
        cmd.arg("-x").arg(proxy);
    }
    cmd.arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    let out = cmd.output().ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn curl_post_json(url: &str, body: &str, headers: &[String], timeout_secs: u32) -> Option<String> {
    let mut cmd = Command::new("curl.exe");
    cmd.args([
        "-fsSL",
        "--max-time",
        &timeout_secs.to_string(),
        "-X",
        "POST",
        "--data-binary",
        "@-",
    ]);
    for h in headers {
        cmd.arg("-H").arg(h);
    }
    if let Some(proxy) = ytdlp::get_global_proxy() {
        cmd.arg("-x").arg(proxy);
    }
    cmd.arg(url)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    let mut child = cmd.spawn().ok()?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(body.as_bytes());
    }
    let out = child.wait_with_output().ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn extract_json_str_field(haystack: &str, key: &str) -> Option<String> {
    let pat = format!("\"{key}\":\"");
    let start = haystack.find(&pat)? + pat.len();
    let rest = &haystack[start..];
    let end = rest.find('"')?;
    let val = &rest[..end];
    if val.is_empty() { None } else { Some(val.to_string()) }
}

fn extract_player_id(html: &str) -> Option<String> {
    let idx = html.find("/s/player/")? + 10;
    let rest = &html[idx..];
    let end = rest.find('/')?;
    let id = &rest[..end];
    if !id.is_empty()
        && id.len() <= 24
        && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        Some(id.to_string())
    } else {
        None
    }
}

fn extract_sts(js: &str) -> Option<u64> {
    let idx = js.find("signatureTimestamp:")? + 19;
    let digits: String = js[idx..]
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    digits.parse::<u64>().ok()
}

fn extract_query_param(url: &str, key: &str) -> Option<String> {
    let query = url.split_once('?')?.1;
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            if k == key {
                return Some(url_decode(v));
            }
        }
    }
    None
}

fn replace_query_param(url: &str, key: &str, new_val: &str) -> String {
    let enc = url_encode(new_val);
    let Some((base, query)) = url.split_once('?') else {
        return format!("{url}?{key}={enc}");
    };
    let mut found = false;
    let mut rebuilt = Vec::new();
    for pair in query.split('&') {
        if let Some((k, _)) = pair.split_once('=') {
            if k == key {
                rebuilt.push(format!("{key}={enc}"));
                found = true;
                continue;
            }
        }
        rebuilt.push(pair.to_string());
    }
    if !found {
        rebuilt.push(format!("{key}={enc}"));
    }
    format!("{base}?{}", rebuilt.join("&"))
}

fn url_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(val) = u8::from_str_radix(hex, 16) {
                    out.push(val);
                    i += 3;
                    continue;
                }
            }
        } else if bytes[i] == b'+' {
            out.push(b' ');
            i += 1;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn url_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{:02X}", b));
        }
    }
    out
}

/// Minimal dependency-free RFC 3174 SHA-1 for YouTube `SAPISIDHASH` header.
fn sha1_hex(data: &[u8]) -> String {
    let mut h0: u32 = 0x6745_2301;
    let mut h1: u32 = 0xEFCD_AB89;
    let mut h2: u32 = 0x98BA_DCFE;
    let mut h3: u32 = 0x1032_5476;
    let mut h4: u32 = 0xC3D2_E1F0;

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut msg = data.to_vec();
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in msg.chunks_exact(64) {
        let mut w = [0u32; 80];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let (mut a, mut b, mut c, mut d, mut e) = (h0, h1, h2, h3, h4);
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A82_7999),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC),
                _ => (b ^ c ^ d, 0xCA62_C1D6),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        h0 = h0.wrapping_add(a);
        h1 = h1.wrapping_add(b);
        h2 = h2.wrapping_add(c);
        h3 = h3.wrapping_add(d);
        h4 = h4.wrapping_add(e);
    }

    format!("{h0:08x}{h1:08x}{h2:08x}{h3:08x}{h4:08x}")
}
