use std::collections::{HashMap, HashSet, VecDeque};
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

#[cfg(windows)]
use std::os::windows::process::CommandExt;

use eframe::egui;
use image::imageops::FilterType;
use image::{DynamicImage, GenericImageView};

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

const MAX_CACHED_TEXTURES: usize = 320;
const MAX_FAILED_IDS: usize = 256;
const FAILED_COOLDOWN: Duration = Duration::from_secs(45);
const THUMB_SIZE: u32 = 160;
const HIRES_THUMB_SIZE: u32 = 512;
const WORKER_COUNT: usize = 4;

struct ThumbJob {
    track_id: String,
    url: String,
    hires: bool,
}

struct ThumbResult {
    track_id: String,
    hires: bool,
    pixels: Option<(usize, usize, Vec<u8>)>,
    dominant_color: Option<[u8; 3]>,
}

/// Parallel async LRU thumbnail cache:
/// - Hard-capped at 320 standard textures (`160x160`), evicting least-recently-used on insert.
/// - Dedicated single high-res slot (`512x512`) + extracted dominant color for Now Playing.
pub struct ThumbnailCache {
    textures: HashMap<String, egui::TextureHandle>,
    lru_order: VecDeque<String>,
    in_flight: HashSet<String>,
    failed: HashMap<String, Instant>,
    hires: Option<(String, egui::TextureHandle, Option<egui::Color32>)>,
    hires_in_flight: Option<String>,
    hires_failed: Option<(String, Instant)>,
    req_tx: Sender<ThumbJob>,
    res_rx: Receiver<ThumbResult>,
}

impl Default for ThumbnailCache {
    fn default() -> Self {
        Self::new()
    }
}

impl ThumbnailCache {
    pub fn new() -> Self {
        let (req_tx, req_rx) = mpsc::channel::<ThumbJob>();
        let (res_tx, res_rx) = mpsc::channel::<ThumbResult>();
        let shared_rx = Arc::new(Mutex::new(req_rx));

        for _ in 0..WORKER_COUNT {
            let rx = Arc::clone(&shared_rx);
            let tx = res_tx.clone();
            thread::spawn(move || loop {
                let job = {
                    let Ok(guard) = rx.lock() else {
                        break;
                    };
                    guard.recv().ok()
                };
                let Some(job) = job else {
                    break;
                };
                let (pixels, dominant_color) = if job.hires {
                    fetch_and_decode_hires(&job.url)
                } else {
                    (fetch_and_decode_thumb(&job.url, THUMB_SIZE), None)
                };
                if tx
                    .send(ThumbResult {
                        track_id: job.track_id,
                        hires: job.hires,
                        pixels,
                        dominant_color,
                    })
                    .is_err()
                {
                    break;
                }
            });
        }

        Self {
            textures: HashMap::new(),
            lru_order: VecDeque::new(),
            in_flight: HashSet::new(),
            failed: HashMap::new(),
            hires: None,
            hires_in_flight: None,
            hires_failed: None,
            req_tx,
            res_rx,
        }
    }

    /// Queues a standard `160x160` thumbnail download if not already cached, failed, or in flight.
    /// Marks already-cached entries as most-recently-used.
    pub fn request(&mut self, track_id: &str, url: &str) {
        if track_id.is_empty() || url.is_empty() {
            return;
        }
        if self.textures.contains_key(track_id) {
            self.touch_lru(track_id);
            return;
        }
        if self.in_flight.contains(track_id) {
            return;
        }
        if let Some(&failed_at) = self.failed.get(track_id) {
            if failed_at.elapsed() < FAILED_COOLDOWN {
                return;
            }
            self.failed.remove(track_id);
        }
        let id = track_id.to_string();
        if self
            .req_tx
            .send(ThumbJob {
                track_id: id.clone(),
                url: url.to_string(),
                hires: false,
            })
            .is_ok()
        {
            self.in_flight.insert(id);
        }
    }

    /// Queues a `512x512` cover (preferring `sddefault` -> `hqdefault` -> original for YouTube)
    /// and computes its dominant color for the single active Now Playing slot.
    pub fn request_hires(&mut self, track_id: &str, url: &str) {
        if track_id.is_empty() || url.is_empty() {
            return;
        }
        if self.hires.as_ref().is_some_and(|(id, _, _)| id == track_id)
            || self.hires_in_flight.as_deref() == Some(track_id)
        {
            return;
        }
        if let Some((ref fid, failed_at)) = self.hires_failed {
            if fid == track_id {
                if failed_at.elapsed() < FAILED_COOLDOWN {
                    return;
                }
                self.hires_failed = None;
            }
        }
        let id = track_id.to_string();
        if self
            .req_tx
            .send(ThumbJob {
                track_id: id.clone(),
                url: url.to_string(),
                hires: true,
            })
            .is_ok()
        {
            self.hires_in_flight = Some(id);
        }
    }

    /// Drains decoded thumbnails into GPU textures. Returns `true` if any new texture arrived.
    pub fn poll(&mut self, ctx: &egui::Context) -> bool {
        let mut updated = false;
        while let Ok(res) = self.res_rx.try_recv() {
            if res.hires {
                if self.hires_in_flight.as_deref() == Some(&res.track_id) {
                    self.hires_in_flight = None;
                }
                let Some((w, h, rgba)) = res.pixels else {
                    self.hires_failed = Some((res.track_id, Instant::now()));
                    continue;
                };
                self.hires_failed = None;
                let image = egui::ColorImage::from_rgba_unmultiplied([w, h], &rgba);
                let handle = ctx.load_texture(
                    format!("thumb_hi_{}", res.track_id),
                    image,
                    egui::TextureOptions::LINEAR,
                );
                let color = res
                    .dominant_color
                    .map(|[r, g, b]| egui::Color32::from_rgb(r, g, b));
                // Replace the single high-res slot immediately, freeing the old GPU texture.
                self.hires = Some((res.track_id, handle, color));
                updated = true;
                continue;
            }

            self.in_flight.remove(&res.track_id);
            let Some((w, h, rgba)) = res.pixels else {
                if self.failed.len() >= MAX_FAILED_IDS {
                    self.failed.retain(|_, ts| ts.elapsed() < FAILED_COOLDOWN);
                    if self.failed.len() >= MAX_FAILED_IDS {
                        if let Some(oldest_key) = self
                            .failed
                            .iter()
                            .min_by_key(|(_, ts)| *ts)
                            .map(|(k, _)| k.clone())
                        {
                            self.failed.remove(&oldest_key);
                        }
                    }
                }
                self.failed.insert(res.track_id, Instant::now());
                continue;
            };
            self.failed.remove(&res.track_id);

            let image = egui::ColorImage::from_rgba_unmultiplied([w, h], &rgba);
            let handle = ctx.load_texture(
                format!("thumb_{}", res.track_id),
                image,
                egui::TextureOptions::LINEAR,
            );

            self.lru_order.retain(|id| id != &res.track_id);
            self.lru_order.push_back(res.track_id.clone());
            self.textures.insert(res.track_id, handle);

            while self.textures.len() > MAX_CACHED_TEXTURES {
                if let Some(evict) = self.lru_order.pop_front() {
                    self.textures.remove(&evict);
                } else {
                    break;
                }
            }

            updated = true;
        }
        updated
    }

    pub fn get(&self, track_id: &str) -> Option<&egui::TextureHandle> {
        self.textures.get(track_id)
    }

    /// Returns the `512x512` cover for `track_id` if currently loaded in the single high-res slot.
    pub fn get_hires(&self, track_id: &str) -> Option<&egui::TextureHandle> {
        self.hires
            .as_ref()
            .and_then(|(id, tex, _)| if id == track_id { Some(tex) } else { None })
    }

    /// Returns the extracted expressive dominant color for the active high-res cover.
    pub fn get_hires_color(&self, track_id: &str) -> Option<egui::Color32> {
        self.hires
            .as_ref()
            .and_then(|(id, _, color)| if id == track_id { *color } else { None })
    }

    /// Clears failed thumbnail IDs so they can be retried (e.g. after toggling Proxy).
    pub fn retry_failed(&mut self) {
        self.failed.clear();
        self.hires_failed = None;
    }

    fn touch_lru(&mut self, track_id: &str) {
        if self.lru_order.back().map(String::as_str) == Some(track_id) {
            return;
        }
        self.lru_order.retain(|id| id != track_id);
        self.lru_order.push_back(track_id.to_string());
    }
}

fn fetch_and_decode_hires(url: &str) -> (Option<(usize, usize, Vec<u8>)>, Option<[u8; 3]>) {
    let mut candidates = Vec::with_capacity(3);
    if let Some(prefix) = url.strip_suffix("/mqdefault.jpg") {
        candidates.push(format!("{prefix}/sddefault.jpg"));
        candidates.push(format!("{prefix}/hqdefault.jpg"));
    } else if let Some(prefix) = url.strip_suffix("/hqdefault.jpg") {
        candidates.push(format!("{prefix}/sddefault.jpg"));
    }
    candidates.push(url.to_string());

    for cand in candidates {
        if let Some(img) = fetch_image(&cand) {
            let trimmed = trim_horizontal_letterbox(img);
            let cropped = trimmed.resize_to_fill(
                HIRES_THUMB_SIZE,
                HIRES_THUMB_SIZE,
                FilterType::Triangle,
            );
            let rgba = cropped.to_rgba8();
            let (w, h) = rgba.dimensions();
            let raw = rgba.into_raw();
            let dominant = extract_dominant_color(&raw);
            return (Some((w as usize, h as usize, raw)), Some(dominant));
        }
    }
    (None, None)
}

fn fetch_and_decode_thumb(url: &str, target_size: u32) -> Option<(usize, usize, Vec<u8>)> {
    if let Some(px) = fetch_decode_once(url, target_size) {
        return Some(px);
    }
    if let Some(prefix) = url.strip_suffix("/mqdefault.jpg") {
        let hq = format!("{prefix}/hqdefault.jpg");
        return fetch_decode_once(&hq, target_size);
    }
    None
}

fn fetch_decode_once(url: &str, target_size: u32) -> Option<(usize, usize, Vec<u8>)> {
    let img = fetch_image(url)?;
    let cropped = img.resize_to_fill(target_size, target_size, FilterType::Triangle);
    let rgba = cropped.to_rgba8();
    let (w, h) = rgba.dimensions();
    Some((w as usize, h as usize, rgba.into_raw()))
}

fn fetch_image(url: &str) -> Option<DynamicImage> {
    let mut cmd = Command::new("curl.exe");
    cmd.args([
        "-fsSL",
        "--ipv4",
        "--http1.1",
        "--ssl-no-revoke",
        "--retry",
        "1",
        "--max-time",
        "10",
        "-A",
        "Kuro/0.1",
    ]);
    if let Some(proxy) = crate::ytdlp::get_global_proxy() {
        cmd.arg("-x").arg(proxy);
    }
    cmd.arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);

    let output = cmd.output().ok()?;
    if !output.status.success() || output.stdout.is_empty() {
        return None;
    }

    image::load_from_memory(&output.stdout).ok()
}

/// Strips YouTube 4:3 letterbox black bars (top/bottom) so `sddefault`/`hqdefault`
/// square-crop cleanly without dark horizontal stripes.
fn trim_horizontal_letterbox(img: DynamicImage) -> DynamicImage {
    let (w, h) = img.dimensions();
    if w == 0 || h < 64 {
        return img;
    }
    let max_trim = h / 4;
    let step = (w / 32).max(1);

    let is_dark_row = |y: u32| -> bool {
        let mut x = 0;
        let mut sum: u32 = 0;
        let mut cnt: u32 = 0;
        while x < w {
            let p = img.get_pixel(x, y);
            sum += p[0] as u32 + p[1] as u32 + p[2] as u32;
            cnt += 1;
            x += step;
        }
        cnt > 0 && (sum / (cnt * 3)) < 14
    };

    let mut top = 0u32;
    while top < max_trim && is_dark_row(top) {
        top += 1;
    }
    let mut bottom = h;
    while bottom > h.saturating_sub(max_trim) && is_dark_row(bottom - 1) {
        bottom -= 1;
    }
    let new_h = bottom.saturating_sub(top);
    if top > 0 || bottom < h {
        if new_h >= h / 2 {
            return img.crop_imm(0, top, w, new_h);
        }
    }
    img
}

/// Extracts an expressive, moderately bright dominant color from RGBA pixels
/// using 12 hue buckets weighted by saturation (avoiding pure black/white/gray).
fn extract_dominant_color(rgba: &[u8]) -> [u8; 3] {
    let mut bucket_weight = [0.0_f32; 12];
    let mut bucket_rgb = [[0.0_f32; 3]; 12];
    let mut fallback_sum = [0.0_f32; 3];
    let mut fallback_cnt = 0.0_f32;

    // Sample every 16th pixel (stride 64 bytes) for near-instant extraction.
    let mut i = 0;
    while i + 3 < rgba.len() {
        let r = rgba[i] as f32 / 255.0;
        let g = rgba[i + 1] as f32 / 255.0;
        let b = rgba[i + 2] as f32 / 255.0;
        fallback_sum[0] += r;
        fallback_sum[1] += g;
        fallback_sum[2] += b;
        fallback_cnt += 1.0;

        let max = r.max(g).max(b);
        let min = r.min(g).min(b);
        let delta = max - min;
        if max > 0.14 && min < 0.90 && delta > 0.08 {
            let sat = delta / max;
            if sat >= 0.16 {
                let hue = if (max - r).abs() < f32::EPSILON {
                    ((g - b) / delta).rem_euclid(6.0)
                } else if (max - g).abs() < f32::EPSILON {
                    (b - r) / delta + 2.0
                } else {
                    (r - g) / delta + 4.0
                };
                let bucket = ((hue * 2.0).floor() as usize).min(11);
                let bright_pref = 1.0 - (max - 0.58).abs().min(0.6);
                let weight = sat * sat * (0.35 + 0.65 * bright_pref);
                bucket_weight[bucket] += weight;
                bucket_rgb[bucket][0] += r * weight;
                bucket_rgb[bucket][1] += g * weight;
                bucket_rgb[bucket][2] += b * weight;
            }
        }
        i += 64;
    }

    let best = bucket_weight
        .iter()
        .enumerate()
        .max_by(|a, b| a.1.total_cmp(b.1))
        .filter(|(_, &w)| w > 0.05)
        .map(|(idx, &w)| {
            [
                bucket_rgb[idx][0] / w,
                bucket_rgb[idx][1] / w,
                bucket_rgb[idx][2] / w,
            ]
        });

    let [mut r, mut g, mut b] = best.unwrap_or_else(|| {
        if fallback_cnt > 0.0 {
            [
                fallback_sum[0] / fallback_cnt,
                fallback_sum[1] / fallback_cnt,
                fallback_sum[2] / fallback_cnt,
            ]
        } else {
            [0.32, 0.24, 0.34]
        }
    });

    // Clamp brightness into a lush, readable range for dark M3 Expressive gradients.
    let lum = 0.2126 * r + 0.7152 * g + 0.0722 * b;
    let target_lum = lum.clamp(0.24, 0.52);
    if lum > 0.001 {
        let scale = target_lum / lum;
        r = (r * scale).clamp(0.0, 1.0);
        g = (g * scale).clamp(0.0, 1.0);
        b = (b * scale).clamp(0.0, 1.0);
    }

    [(r * 255.0) as u8, (g * 255.0) as u8, (b * 255.0) as u8]
}
