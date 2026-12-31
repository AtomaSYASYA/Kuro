#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod audio_vis;
mod downloader;
mod fast_tv;
mod icons;
mod models;
mod mpv;
mod storage;
mod thumbnails;
mod ui;
mod ytdlp;

use std::sync::Arc;

use eframe::egui;

/// Generate a crisp 4x4 supersampled 64x64 RGBA icon for Logo #02 ("Vinyl Glitch"):
/// pure #000000 OLED background, #F5F5F5 flat-cap ring cleanly sliced at 45°, and #F5F5F5 Mono center dot.
fn build_vinyl_glitch_icon() -> egui::IconData {
    const SIZE: usize = 64;
    const SUB: usize = 4;
    const HALF: f32 = SIZE as f32 * 0.5;
    const INV_SQRT2: f32 = std::f32::consts::FRAC_1_SQRT_2;

    let mut rgba = vec![0u8; SIZE * SIZE * 4];

    for py in 0..SIZE {
        for px in 0..SIZE {
            let mut acc_r = 0.0_f32;
            let mut acc_g = 0.0_f32;
            let mut acc_b = 0.0_f32;

            for sy in 0..SUB {
                for sx in 0..SUB {
                    let x = px as f32 + (sx as f32 + 0.5) / SUB as f32 - HALF;
                    let y = py as f32 + (sy as f32 + 0.5) / SUB as f32 - HALF;
                    let r = (x * x + y * y).sqrt();
                    let slash = (x + y) * INV_SQRT2;

                    let (cr, cg, cb) = if r <= 4.9
                        || (r >= 17.6 && r <= 23.4 && slash.abs() >= 3.4)
                        || (r >= 10.2 && r <= 21.8 && (slash.abs() - 4.3).abs() <= 1.05)
                    {
                        // Mono white ring + flat-cap diagonal chords + center dot (#F5F5F5)
                        (245.0, 245.0, 245.0)
                    } else {
                        // Pure OLED black (#000000)
                        (0.0, 0.0, 0.0)
                    };

                    acc_r += cr;
                    acc_g += cg;
                    acc_b += cb;
                }
            }

            let inv = 1.0 / (SUB * SUB) as f32;
            let idx = (py * SIZE + px) * 4;
            rgba[idx] = (acc_r * inv).round().clamp(0.0, 255.0) as u8;
            rgba[idx + 1] = (acc_g * inv).round().clamp(0.0, 255.0) as u8;
            rgba[idx + 2] = (acc_b * inv).round().clamp(0.0, 255.0) as u8;
            rgba[idx + 3] = 255;
        }
    }

    egui::IconData {
        rgba,
        width: SIZE as u32,
        height: SIZE as u32,
    }
}

fn main() -> eframe::Result<()> {
    let icon = Arc::new(build_vinyl_glitch_icon());
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([940.0, 650.0])
            .with_min_inner_size([700.0, 520.0])
            .with_icon(icon)
            .with_title("Kuro"),
        ..Default::default()
    };

    eframe::run_native(
        "Kuro",
        options,
        Box::new(|cc| Ok(Box::new(ui::KuroApp::new(cc)))),
    )
}
