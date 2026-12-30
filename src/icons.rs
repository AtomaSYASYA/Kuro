//! Official IBM Carbon Icons (`@carbon/icons` 32px SVGs, MIT) rasterized to 64x64 white
//! alpha masks (`assets/icons/carbon/*.png`) and lazily uploaded as GPU textures on first draw.

use std::collections::HashMap;

use eframe::egui;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[allow(dead_code)]
pub enum CarbonIcon {
    ForYou,
    Star,
    Discover,
    Search,
    Queue,
    Playlists,
    AddQueue,
    ListBoxes,
    Add,
    Favorite,
    FavoriteFilled,
    Ban,
    ThumbsDown,
    Radio,
    Download,
    CheckCircle,
    Check,
    Video,
    Music,
    Link,
    Play,
    Pause,
    Prev,
    Next,
    Shuffle,
    Repeat,
    RepeatOne,
    VolumeUp,
    VolumeDown,
    VolumeMute,
    Settings,
    Fx,
    Close,
    ChevronDown,
    ChevronUp,
    ArrowLeft,
    Trash,
    Folder,
}

impl CarbonIcon {
    fn png_bytes(self) -> &'static [u8] {
        match self {
            Self::ForYou => include_bytes!("../assets/icons/carbon/ai-recommend.png"),
            Self::Star => include_bytes!("../assets/icons/carbon/star.png"),
            Self::Discover => include_bytes!("../assets/icons/carbon/compass.png"),
            Self::Search => include_bytes!("../assets/icons/carbon/search.png"),
            Self::Queue => include_bytes!("../assets/icons/carbon/list.png"),
            Self::Playlists => include_bytes!("../assets/icons/carbon/playlist.png"),
            Self::AddQueue => include_bytes!("../assets/icons/carbon/music--add.png"),
            Self::ListBoxes => include_bytes!("../assets/icons/carbon/list--boxes.png"),
            Self::Add => include_bytes!("../assets/icons/carbon/add.png"),
            Self::Favorite => include_bytes!("../assets/icons/carbon/favorite.png"),
            Self::FavoriteFilled => include_bytes!("../assets/icons/carbon/favorite--filled.png"),
            Self::Ban => include_bytes!("../assets/icons/carbon/misuse--outline.png"),
            Self::ThumbsDown => include_bytes!("../assets/icons/carbon/thumbs-down.png"),
            Self::Radio => include_bytes!("../assets/icons/carbon/radio.png"),
            Self::Download => include_bytes!("../assets/icons/carbon/download.png"),
            Self::CheckCircle => include_bytes!("../assets/icons/carbon/checkmark--outline.png"),
            Self::Check => include_bytes!("../assets/icons/carbon/checkmark.png"),
            Self::Video => include_bytes!("../assets/icons/carbon/video.png"),
            Self::Music => include_bytes!("../assets/icons/carbon/music.png"),
            Self::Link => include_bytes!("../assets/icons/carbon/link.png"),
            Self::Play => include_bytes!("../assets/icons/carbon/play--filled--alt.png"),
            Self::Pause => include_bytes!("../assets/icons/carbon/pause--filled.png"),
            Self::Prev => include_bytes!("../assets/icons/carbon/skip--back--filled.png"),
            Self::Next => include_bytes!("../assets/icons/carbon/skip--forward--filled.png"),
            Self::Shuffle => include_bytes!("../assets/icons/carbon/shuffle.png"),
            Self::Repeat => include_bytes!("../assets/icons/carbon/repeat.png"),
            Self::RepeatOne => include_bytes!("../assets/icons/carbon/repeat--one.png"),
            Self::VolumeUp => include_bytes!("../assets/icons/carbon/volume--up.png"),
            Self::VolumeDown => include_bytes!("../assets/icons/carbon/volume--down.png"),
            Self::VolumeMute => include_bytes!("../assets/icons/carbon/volume--mute.png"),
            Self::Settings => include_bytes!("../assets/icons/carbon/settings.png"),
            Self::Fx => include_bytes!("../assets/icons/carbon/settings--adjust.png"),
            Self::Close => include_bytes!("../assets/icons/carbon/close.png"),
            Self::ChevronDown => include_bytes!("../assets/icons/carbon/chevron--down.png"),
            Self::ChevronUp => include_bytes!("../assets/icons/carbon/chevron--up.png"),
            Self::ArrowLeft => include_bytes!("../assets/icons/carbon/arrow--left.png"),
            Self::Trash => include_bytes!("../assets/icons/carbon/trash-can.png"),
            Self::Folder => include_bytes!("../assets/icons/carbon/folder.png"),
        }
    }

    fn tex_name(self) -> &'static str {
        match self {
            Self::ForYou => "carbon_for_you",
            Self::Star => "carbon_star",
            Self::Discover => "carbon_discover",
            Self::Search => "carbon_search",
            Self::Queue => "carbon_queue",
            Self::Playlists => "carbon_playlists",
            Self::AddQueue => "carbon_add_queue",
            Self::ListBoxes => "carbon_list_boxes",
            Self::Add => "carbon_add",
            Self::Favorite => "carbon_favorite",
            Self::FavoriteFilled => "carbon_favorite_filled",
            Self::Ban => "carbon_ban",
            Self::ThumbsDown => "carbon_thumbs_down",
            Self::Radio => "carbon_radio",
            Self::Download => "carbon_download",
            Self::CheckCircle => "carbon_check_circle",
            Self::Check => "carbon_check",
            Self::Video => "carbon_video",
            Self::Music => "carbon_music",
            Self::Link => "carbon_link",
            Self::Play => "carbon_play",
            Self::Pause => "carbon_pause",
            Self::Prev => "carbon_prev",
            Self::Next => "carbon_next",
            Self::Shuffle => "carbon_shuffle",
            Self::Repeat => "carbon_repeat",
            Self::RepeatOne => "carbon_repeat_one",
            Self::VolumeUp => "carbon_volume_up",
            Self::VolumeDown => "carbon_volume_down",
            Self::VolumeMute => "carbon_volume_mute",
            Self::Settings => "carbon_settings",
            Self::Fx => "carbon_fx",
            Self::Close => "carbon_close",
            Self::ChevronDown => "carbon_chevron_down",
            Self::ChevronUp => "carbon_chevron_up",
            Self::ArrowLeft => "carbon_arrow_left",
            Self::Trash => "carbon_trash",
            Self::Folder => "carbon_folder",
        }
    }
}

pub struct CarbonIcons {
    // Source 64x64 alpha masks decoded lazily once per icon.
    sources: HashMap<CarbonIcon, (u32, u32, Vec<f32>)>,
    // Exact physical-pixel textures so every icon renders 1:1 (zero GPU rescale blur, zero dropped strokes).
    cache: HashMap<(CarbonIcon, u32), egui::TextureHandle>,
}

impl Default for CarbonIcons {
    fn default() -> Self {
        Self::new()
    }
}

#[allow(dead_code)]
impl CarbonIcons {
    pub fn new() -> Self {
        Self {
            sources: HashMap::new(),
            cache: HashMap::new(),
        }
    }

    pub fn texture_for_px(
        &mut self,
        ctx: &egui::Context,
        icon: CarbonIcon,
        phys_px: u32,
    ) -> egui::TextureId {
        let px = phys_px.clamp(10, 96);
        if let Some(h) = self.cache.get(&(icon, px)) {
            return h.id();
        }
        let (sw, sh, ref alpha) = *self
            .sources
            .entry(icon)
            .or_insert_with(|| decode_alpha_mask(icon.png_bytes()));
        let color_image = build_crisp_white_alpha(sw, sh, alpha, px);
        let handle = ctx.load_texture(
            format!("{}_{px}", icon.tex_name()),
            color_image,
            egui::TextureOptions::LINEAR,
        );
        let id = handle.id();
        self.cache.insert((icon, px), handle);
        id
    }

    pub fn texture(&mut self, ctx: &egui::Context, icon: CarbonIcon) -> &egui::TextureHandle {
        let _ = self.texture_for_px(ctx, icon, 64);
        self.cache.get(&(icon, 64)).expect("64px texture cached")
    }

    pub fn draw(
        &mut self,
        ctx: &egui::Context,
        painter: &egui::Painter,
        icon: CarbonIcon,
        rect: egui::Rect,
        tint: egui::Color32,
    ) {
        let ppp = ctx.pixels_per_point().max(1.0);
        let px = (rect.width().max(rect.height()) * ppp).round().clamp(10.0, 96.0) as u32;
        let tex_id = self.texture_for_px(ctx, icon, px);
        let uv = egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0));
        painter.image(tex_id, rect, uv, tint);
    }

    pub fn draw_centered(
        &mut self,
        ctx: &egui::Context,
        painter: &egui::Painter,
        icon: CarbonIcon,
        center: egui::Pos2,
        size: f32,
        tint: egui::Color32,
    ) {
        let rect = egui::Rect::from_center_size(center, egui::vec2(size, size));
        self.draw(ctx, painter, icon, rect, tint);
    }
}

fn decode_alpha_mask(bytes: &[u8]) -> (u32, u32, Vec<f32>) {
    let img = image::load_from_memory_with_format(bytes, image::ImageFormat::Png)
        .expect("embedded Carbon icon PNG must be valid")
        .to_rgba8();
    let (w, h) = img.dimensions();
    let alpha = img.pixels().map(|p| p.0[3] as f32 / 255.0).collect();
    (w, h, alpha)
}

/// Exact area-box downsample in alpha space + crisp edge contrast (no low-alpha halo bloat),
/// paired with exact 1:1 physical-pixel rendering for razor-clean icons at any size/DPI.
fn build_crisp_white_alpha(sw: u32, sh: u32, src: &[f32], target: u32) -> egui::ColorImage {
    let dw = target.max(1);
    let dh = target.max(1);
    let mut pixels = Vec::with_capacity((dw * dh) as usize);

    if sw == dw && sh == dh {
        for &a in src {
            let byte = (a.clamp(0.0, 1.0) * 255.0).round() as u8;
            pixels.push(egui::Color32::from_rgba_unmultiplied(255, 255, 255, byte));
        }
        return egui::ColorImage {
            size: [dw as usize, dh as usize],
            pixels,
        };
    }

    let scale_x = sw as f32 / dw as f32;
    let scale_y = sh as f32 / dh as f32;

    for dy in 0..dh {
        let sy0 = dy as f32 * scale_y;
        let sy1 = (dy + 1) as f32 * scale_y;
        let iy0 = sy0.floor().max(0.0) as u32;
        let iy1 = sy1.ceil().min(sh as f32) as u32;

        for dx in 0..dw {
            let sx0 = dx as f32 * scale_x;
            let sx1 = (dx + 1) as f32 * scale_x;
            let ix0 = sx0.floor().max(0.0) as u32;
            let ix1 = sx1.ceil().min(sw as f32) as u32;

            let mut sum = 0.0f32;
            let mut w_sum = 0.0f32;
            for sy in iy0..iy1 {
                let wy = (sy1.min((sy + 1) as f32) - sy0.max(sy as f32)).max(0.0);
                if wy <= 0.0 {
                    continue;
                }
                let row = (sy * sw) as usize;
                for sx in ix0..ix1 {
                    let wx = (sx1.min((sx + 1) as f32) - sx0.max(sx as f32)).max(0.0);
                    let w = wx * wy;
                    if w > 0.0 {
                        sum += src[row + sx as usize] * w;
                        w_sum += w;
                    }
                }
            }
            let raw_a = if w_sum > 0.0 { sum / w_sum } else { 0.0 };
            // Cut ultra-faint halo (<0.05) and mildly boost stroke coverage so thin lines
            // (like `+` and `list`) stay solid and crisp instead of soft or invisible.
            let crisp_a = ((raw_a - 0.04) * 1.38).clamp(0.0, 1.0);
            let byte = (crisp_a * 255.0).round() as u8;
            pixels.push(egui::Color32::from_rgba_unmultiplied(255, 255, 255, byte));
        }
    }

    egui::ColorImage {
        size: [dw as usize, dh as usize],
        pixels,
    }
}
