//! Antarmuka pengguna khusus Android (`Simpan`) bergaya tenang & presisi:
//! - Latar belakang pola doodle gelap (`chat_wallpaper.zbin` 23 KB dari aplikasi `See`, di-tile
//!   mulus penuh tepi-ke-tepi, sekaligus mendukung mode Terang yang kontras penuh).
//! - Animasi orbit 7 kelopak gradien berputar di tengah layar saat kosong atau memeriksa tautan
//!   (porting 1:1 `render_ai_orbit` dari `See`, ketuk ikon untuk jeda/lanjut, 0% CPU saat tersembunyi).
//! - Bilah input mengambang di bawah layar dengan 4 tombol ikon bundar (Tempel cepat, Riwayat,
//!   Unduh Massal, Pengaturan) yang mengembang rapi saat diketik dan otomatis naik di atas keyboard.
//! - Kartu unduhan ringkas proporsional dengan target sentuh minimum 44x44 dp (memperbaiki bug
//!   kartu melar vertikal pada layar ponsel).

use std::collections::HashMap;
use std::io::Read;
use std::path::Path;
use std::time::{Duration, Instant};

use egui::epaint::RectShape;
use egui::scroll_area::{ScrollBarVisibility, ScrollSource};
use egui::text::{LayoutJob, TextFormat};
use egui::{
    pos2, vec2, Align, Area, Color32, ColorImage, Context, CornerRadius, FontId, Frame, Id, Key,
    LayerId, Layout, Margin, Order, Painter, Pos2, Rect, RichText, ScrollArea, Sense, Stroke,
    StrokeKind, TextEdit, TextureFilter, TextureHandle, TextureOptions, TextureWrapMode, Ui,
};
use flate2::read::ZlibDecoder;

use crate::core::engine::audio::is_audio_preset;
use crate::core::formatters::{format_bytes, format_duration, format_percent, format_speed};
use crate::core::models::{
    DownloadQualityPreset, DownloadStatus, DownloadTask, GalleryPhotoItem, MediaKind, Platform,
};
use crate::core::platform::ParsedPlatformUrl;
use crate::ui::components::download_list::DownloadRowAction;
use crate::ui::components::save_bar::SaveBarAction;
use crate::ui::components::status_pills::PrefetchBadgeState;
use crate::ui::components::toolbar::{has_multiple_url_lines, ToolbarAction};
use crate::ui::icons::{paint_icon, paint_refresh_icon, IconKind};
use crate::ui::theme::{SimpanPalette, ThemeMode};
use crate::ui::thumbnails::{adaptive_thumbnail_size, cover_uv_rect, ThumbnailCache};

/// Dimensi ubin latar belakang doodle 1-bit terkompresi zlib dari aplikasi `See`.
const WALLPAPER_W: usize = 380;
const WALLPAPER_H: usize = 690;
const WALLPAPER_ROW_BYTES: usize = WALLPAPER_W.div_ceil(8);
const WALLPAPER_RAW_LEN: usize = WALLPAPER_ROW_BYTES * WALLPAPER_H;

/// Data ubin pola doodle gelap (`chat_wallpaper.zbin`, 23 KB).
static WALLPAPER_ZBIN: &[u8] = include_bytes!("../../assets/chat_wallpaper.zbin");

/// Atlas 7 logo brand resmi resolusi tinggi (`448x64` RGBA, 7 slot `64x64`:
/// TikTok, YouTube, Facebook, Instagram, Threads, X, Pinterest).
static PLATFORM_LOGOS_PNG: &[u8] = include_bytes!("../../assets/platform_logos.png");
const PLATFORM_LOGO_SLOTS: usize = 7;

/// Ukuran buffer animasi orbit 7 kelopak (`186x186` px = 1.5x dari ukuran tampil `124x124` dp).
const ORBIT_TEX_DIM: usize = 186;
const ORBIT_DISPLAY_DP: f32 = 124.0;

/// Token warna terverifikasi WCAG AA (teks >= 4.5:1, batas kontrol >= 3.0:1) untuk Android.
#[derive(Debug, Clone, Copy)]
pub struct AndroidColors {
    pub canvas_bg: Color32,
    pub composer_bg: Color32,
    pub composer_border: Color32,
    pub composer_border_focus: Color32,
    pub chip_bg: Color32,
    pub chip_border: Color32,
    pub chip_fg: Color32,
    pub chip_active_bg: Color32,
    pub chip_active_border: Color32,
    pub chip_active_fg: Color32,
    pub circle_bg: Color32,
    pub circle_pressed: Color32,
    pub circle_active_ring: Color32,
    pub card_bg: Color32,
    pub card_border: Color32,
    pub card_divider: Color32,
    pub badge_bg: Color32,
    pub badge_fg: Color32,
    pub text_primary: Color32,
    pub text_secondary: Color32,
    pub placeholder: Color32,
    pub accent: Color32,
    pub accent_active: Color32,
    pub accent_fg: Color32,
    pub accent_text: Color32,
    pub success: Color32,
    pub success_soft: Color32,
    pub danger: Color32,
    pub danger_soft: Color32,
    pub progress_track: Color32,
}

impl AndroidColors {
    pub fn for_mode(mode: ThemeMode) -> Self {
        match mode {
            ThemeMode::Dark => Self {
                canvas_bg: Color32::from_rgb(0x0B, 0x14, 0x1A),
                composer_bg: Color32::from_rgb(0x20, 0x1F, 0x21),
                composer_border: Color32::from_rgb(0x66, 0x65, 0x6C),
                composer_border_focus: Color32::from_rgb(0x78, 0x77, 0x80),
                chip_bg: Color32::from_rgb(0x16, 0x1A, 0x20),
                chip_border: Color32::from_rgb(0x5E, 0x65, 0x73),
                chip_fg: Color32::from_rgb(0xC6, 0xCD, 0xD6),
                chip_active_bg: Color32::from_rgb(0x20, 0x22, 0x3A),
                chip_active_border: Color32::from_rgb(0x7C, 0x66, 0xFF),
                chip_active_fg: Color32::WHITE,
                circle_bg: Color32::from_rgb(0x32, 0x31, 0x32),
                circle_pressed: Color32::from_rgb(0x48, 0x47, 0x49),
                circle_active_ring: Color32::from_rgb(0x00, 0xC1, 0xCD),
                card_bg: Color32::from_rgb(0x19, 0x1C, 0x22),
                card_border: Color32::from_rgb(0x6E, 0x74, 0x80),
                card_divider: Color32::from_rgb(0x2E, 0x33, 0x3E),
                badge_bg: Color32::from_rgb(0x27, 0x2C, 0x36),
                badge_fg: Color32::from_rgb(0xE2, 0xE6, 0xED),
                text_primary: Color32::from_rgb(0xF3, 0xF1, 0xEC),
                text_secondary: Color32::from_rgb(0xAE, 0xB6, 0xBE),
                placeholder: Color32::from_rgb(0xA8, 0xA6, 0xA1),
                accent: Color32::from_rgb(0x00, 0xC1, 0xCD),
                accent_active: Color32::from_rgb(0x00, 0xA5, 0xB0),
                accent_fg: Color32::from_rgb(0x07, 0x15, 0x18),
                accent_text: Color32::from_rgb(0x00, 0xD4, 0xE0),
                success: Color32::from_rgb(0x4A, 0xDE, 0x80),
                success_soft: Color32::from_rgba_unmultiplied(0x4A, 0xDE, 0x80, 42),
                danger: Color32::from_rgb(0xFB, 0x71, 0x85),
                danger_soft: Color32::from_rgba_unmultiplied(0xFB, 0x71, 0x85, 42),
                progress_track: Color32::from_rgb(0x2D, 0x33, 0x3F),
            },
            ThemeMode::Light => Self {
                canvas_bg: Color32::from_rgb(0xEC, 0xE5, 0xDD),
                composer_bg: Color32::WHITE,
                composer_border: Color32::from_rgb(0x71, 0x71, 0x7A),
                composer_border_focus: Color32::from_rgb(0x00, 0x7A, 0x82),
                chip_bg: Color32::WHITE,
                chip_border: Color32::from_rgb(0x71, 0x71, 0x7A),
                chip_fg: Color32::from_rgb(0x27, 0x27, 0x2A),
                chip_active_bg: Color32::from_rgb(0xE2, 0xF4, 0xF6),
                chip_active_border: Color32::from_rgb(0x00, 0x7A, 0x82),
                chip_active_fg: Color32::from_rgb(0x00, 0x5A, 0x60),
                circle_bg: Color32::from_rgb(0xE8, 0xE6, 0xE1),
                circle_pressed: Color32::from_rgb(0xD6, 0xD3, 0xCD),
                circle_active_ring: Color32::from_rgb(0x00, 0x7A, 0x82),
                card_bg: Color32::WHITE,
                card_border: Color32::from_rgb(0x71, 0x71, 0x7A),
                card_divider: Color32::from_rgb(0xE4, 0xE4, 0xE7),
                badge_bg: Color32::from_rgb(0xF1, 0xF3, 0xF5),
                badge_fg: Color32::from_rgb(0x27, 0x27, 0x2A),
                text_primary: Color32::from_rgb(0x18, 0x18, 0x1B),
                text_secondary: Color32::from_rgb(0x4B, 0x4E, 0x57),
                placeholder: Color32::from_rgb(0x52, 0x52, 0x5B),
                accent: Color32::from_rgb(0x00, 0x7A, 0x82),
                accent_active: Color32::from_rgb(0x00, 0x62, 0x69),
                accent_fg: Color32::WHITE,
                accent_text: Color32::from_rgb(0x00, 0x7A, 0x82),
                success: Color32::from_rgb(0x15, 0x80, 0x3D),
                success_soft: Color32::from_rgb(0xDC, 0xFC, 0xE7),
                danger: Color32::from_rgb(0xC8, 0x1E, 0x26),
                danger_soft: Color32::from_rgb(0xFE, 0xE2, 0xE2),
                progress_track: Color32::from_rgb(0xE4, 0xE4, 0xE7),
            },
        }
    }
}

/// Warna latar kanvas Android untuk clear framebuffer awal sebelum lapisan wallpaper digambar.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub fn android_canvas_rgb(mode: ThemeMode) -> [u8; 3] {
    let c = AndroidColors::for_mode(mode).canvas_bg;
    [c.r(), c.g(), c.b()]
}

/// State visual & tekstur ringan khusus layar Android (disimpan di `SimpanApp`).
pub struct AndroidVisualState {
    wallpaper_tex: Option<TextureHandle>,
    wallpaper_theme: Option<ThemeMode>,
    platform_logos_tex: Option<TextureHandle>,
    orbit_tex: Option<TextureHandle>,
    orbit_pixels: Vec<Color32>,
    orbit_started_at: Instant,
    orbit_paused: bool,
    orbit_paused_secs: f64,
    url_input_id: Option<Id>,
    selected_platform: Option<Platform>,
    edge_dock_open: bool,
    edge_dock_progress: f32,
    edge_dock_last_tick: Instant,
    edge_dock_dragging: bool,
}

impl Default for AndroidVisualState {
    fn default() -> Self {
        Self {
            wallpaper_tex: None,
            wallpaper_theme: None,
            platform_logos_tex: None,
            orbit_tex: None,
            orbit_pixels: Vec::new(),
            orbit_started_at: Instant::now(),
            orbit_paused: false,
            orbit_paused_secs: 0.0,
            url_input_id: None,
            selected_platform: None,
            edge_dock_open: false,
            edge_dock_progress: 0.0,
            edge_dock_last_tick: Instant::now(),
            edge_dock_dragging: false,
        }
    }
}

impl AndroidVisualState {
    /// Menutup bilah geser tepi kanan jika sedang terbuka (dipakai tombol Back Android).
    #[cfg_attr(not(target_os = "android"), allow(dead_code))]
    pub fn dismiss_top_menu(&mut self) -> bool {
        if self.edge_dock_open || self.edge_dock_progress > 0.05 {
            self.edge_dock_open = false;
            self.edge_dock_dragging = false;
            true
        } else {
            false
        }
    }

    /// Melepas buffer tekstur sementara orbit saat aplikasi sedang diam di latar belakang.
    #[cfg_attr(not(target_os = "android"), allow(dead_code))]
    pub fn trim_idle_buffers(&mut self) {
        self.orbit_pixels = Vec::new();
    }

    fn ensure_wallpaper(&mut self, ctx: &Context, mode: ThemeMode) -> &TextureHandle {
        if self.wallpaper_tex.is_none() || self.wallpaper_theme != Some(mode) {
            let img = decode_doodle_wallpaper(mode);
            let opts = TextureOptions {
                magnification: TextureFilter::Linear,
                minification: TextureFilter::Linear,
                wrap_mode: TextureWrapMode::Repeat,
                mipmap_mode: None,
            };
            self.wallpaper_tex = Some(ctx.load_texture("simpan_android_doodle_wp", img, opts));
            self.wallpaper_theme = Some(mode);
        }
        self.wallpaper_tex
            .as_ref()
            .expect("tekstur wallpaper selalu terinisialisasi")
    }

    fn ensure_platform_logos(&mut self, ctx: &Context) -> egui::TextureId {
        if self.platform_logos_tex.is_none() {
            let img = decode_platform_logos_atlas();
            let opts = TextureOptions {
                magnification: TextureFilter::Linear,
                minification: TextureFilter::Linear,
                wrap_mode: TextureWrapMode::ClampToEdge,
                mipmap_mode: Some(TextureFilter::Linear),
            };
            self.platform_logos_tex =
                Some(ctx.load_texture("simpan_android_platform_logos", img, opts));
        }
        self.platform_logos_tex
            .as_ref()
            .expect("atlas logo platform selalu terinisialisasi")
            .id()
    }

    fn current_orbit_time(&self) -> f32 {
        if self.orbit_paused {
            self.orbit_paused_secs as f32
        } else {
            self.orbit_started_at.elapsed().as_secs_f64() as f32
        }
    }

    fn toggle_orbit_pause(&mut self) {
        if self.orbit_paused {
            let resumed_offset = Duration::from_secs_f64(self.orbit_paused_secs.max(0.0));
            self.orbit_started_at = Instant::now()
                .checked_sub(resumed_offset)
                .unwrap_or_else(Instant::now);
            self.orbit_paused = false;
        } else {
            self.orbit_paused_secs = self.orbit_started_at.elapsed().as_secs_f64();
            self.orbit_paused = true;
        }
    }

    fn update_and_get_orbit(&mut self, ctx: &Context, busy: bool) -> &TextureHandle {
        let desktop_unfocused = !cfg!(target_os = "android") && !ctx.input(|i| i.focused);
        let should_rerender =
            self.orbit_tex.is_none() || (!self.orbit_paused && !desktop_unfocused);

        if should_rerender {
            let t_sec = self.current_orbit_time();
            if self.orbit_pixels.len() != ORBIT_TEX_DIM * ORBIT_TEX_DIM {
                self.orbit_pixels = vec![Color32::TRANSPARENT; ORBIT_TEX_DIM * ORBIT_TEX_DIM];
            }
            render_orbit_pixels(t_sec, busy, &mut self.orbit_pixels);
            let img = ColorImage {
                size: [ORBIT_TEX_DIM, ORBIT_TEX_DIM],
                source_size: vec2(ORBIT_TEX_DIM as f32, ORBIT_TEX_DIM as f32),
                pixels: self.orbit_pixels.clone(),
            };
            let opts = TextureOptions {
                magnification: TextureFilter::Linear,
                minification: TextureFilter::Linear,
                wrap_mode: TextureWrapMode::ClampToEdge,
                mipmap_mode: None,
            };
            if let Some(handle) = self.orbit_tex.as_mut() {
                handle.set(img, opts);
            } else {
                self.orbit_tex = Some(ctx.load_texture("simpan_android_orbit", img, opts));
            }
        }

        if !self.orbit_paused && !desktop_unfocused {
            #[cfg(target_os = "android")]
            ctx.request_repaint();
            // Di desktop (Win32 GDI tanpa VSync), kunci ke ~40 FPS (25 ms) agar rotasi orbit
            // tetap mulus alami namun konsumsi CPU idle tetap sangat ringan.
            #[cfg(not(target_os = "android"))]
            ctx.request_repaint_after(Duration::from_millis(25));
        }

        self.orbit_tex
            .as_ref()
            .expect("tekstur orbit selalu terinisialisasi")
    }
}

/// Mendekode ubin pola doodle 1-bit (`chat_wallpaper.zbin`) dari aplikasi `See` menjadi
/// `ColorImage` 380x690 halus (filter antialias 5-tap persis `See`) untuk mode Gelap maupun Terang.
pub fn decode_doodle_wallpaper(mode: ThemeMode) -> ColorImage {
    let base_rgb: [u8; 3] = match mode {
        ThemeMode::Dark => [11, 20, 26],
        ThemeMode::Light => [236, 229, 221],
    };

    let mut bits = Vec::with_capacity(WALLPAPER_RAW_LEN);
    let mut decoder = ZlibDecoder::new(WALLPAPER_ZBIN);
    let decoded_ok = decoder.read_to_end(&mut bits).is_ok() && bits.len() >= WALLPAPER_RAW_LEN;

    let mut pixels =
        vec![Color32::from_rgb(base_rgb[0], base_rgb[1], base_rgb[2]); WALLPAPER_W * WALLPAPER_H];
    if !decoded_ok {
        return ColorImage {
            size: [WALLPAPER_W, WALLPAPER_H],
            source_size: vec2(WALLPAPER_W as f32, WALLPAPER_H as f32),
            pixels,
        };
    }

    let bit =
        |x: usize, y: usize| -> u8 { (bits[y * WALLPAPER_ROW_BYTES + (x >> 3)] >> (x & 7)) & 1 };
    for y in 0..WALLPAPER_H {
        let ym = y.saturating_sub(1);
        let yp = (y + 1).min(WALLPAPER_H - 1);
        let row = y * WALLPAPER_W;
        for x in 0..WALLPAPER_W {
            let xm = x.saturating_sub(1);
            let xp = (x + 1).min(WALLPAPER_W - 1);
            let cov = (bit(x, y) << 2) + bit(xm, y) + bit(xp, y) + bit(x, ym) + bit(x, yp);
            pixels[row + x] = match mode {
                ThemeMode::Dark => {
                    let d = ((cov as u16 * 15 + 4) >> 3) as u8;
                    Color32::from_rgb(base_rgb[0] + d, base_rgb[1] + d, base_rgb[2] + d)
                }
                ThemeMode::Light => {
                    let d = ((cov as u16 * 14 + 4) >> 3) as u8;
                    Color32::from_rgb(
                        base_rgb[0].saturating_sub(d),
                        base_rgb[1].saturating_sub(d),
                        base_rgb[2].saturating_sub(d),
                    )
                }
            };
        }
    }

    ColorImage {
        size: [WALLPAPER_W, WALLPAPER_H],
        source_size: vec2(WALLPAPER_W as f32, WALLPAPER_H as f32),
        pixels,
    }
}

/// Gradien 4-titik khas orbit 7 kelopak `See` (`#4B8DFF` -> `#7C66FF` -> `#C452FF` -> `#F55CE8`).
#[inline]
fn sample_see_orbit_gradient(t: f32) -> (u8, u8, u8) {
    let t = t.clamp(0.0, 1.0);
    let (r0, g0, b0, r1, g1, b1, f) = if t < 0.36 {
        (
            75.0_f32,
            141.0_f32,
            255.0_f32,
            124.0_f32,
            102.0_f32,
            255.0_f32,
            t / 0.36,
        )
    } else if t < 0.70 {
        (124.0, 102.0, 255.0, 196.0, 82.0, 255.0, (t - 0.36) / 0.34)
    } else {
        (196.0, 82.0, 255.0, 245.0, 92.0, 232.0, (t - 0.70) / 0.30)
    };
    (
        (r0 + (r1 - r0) * f + 0.5) as u8,
        (g0 + (g1 - g0) * f + 0.5) as u8,
        (b0 + (b1 - b0) * f + 0.5) as u8,
    )
}

/// Merender 1 frame animasi orbit 7 kelopak SDF anti-aliased identik 1:1 dengan `See`
/// (`idle`: putaran tenang 26 deg/dtk + gelombang halus; `busy`: kejaran komet cepat 210 deg/dtk).
pub fn render_orbit_pixels(t_sec: f32, busy: bool, out: &mut [Color32]) {
    const N: usize = ORBIT_TEX_DIM;
    const S: f32 = 1.5;
    const C: f32 = 62.0 * S;
    const DEG: f32 = std::f32::consts::PI / 180.0;
    const STEP: f32 = std::f32::consts::TAU / 7.0;

    if out.len() < N * N {
        return;
    }
    out[..N * N].fill(Color32::TRANSPARENT);

    let spin = t_sec * (if busy { 210.0 } else { 26.0 }) * DEG;
    let cycle = t_sec * 72.0 * DEG;
    let sweep = t_sec * (if busy { 480.0 } else { 108.0 }) * DEG;
    let grad_ang = (t_sec * (if busy { 260.0 } else { 72.0 }) + 90.0) * DEG;
    let gx = grad_ang.sin();
    let gy = -grad_ang.cos();
    let inv_span = 1.0 / (N as f32 * (gx.abs() + gy.abs()).max(1.0));

    let s_pos = cycle.sin().max(0.0);
    let burst_env = s_pos * s_pos * s_pos * s_pos;
    let breathe = if busy { (t_sec * 5.2).sin() } else { 0.0 };

    for i in 0..7 {
        let offset = i as f32 * STEP;
        let theta = spin + offset;
        let (dip, petal_alpha) = if busy {
            let behind = (sweep - offset).rem_euclid(std::f32::consts::TAU) / std::f32::consts::TAU;
            let lead = 1.0 - behind;
            let tail_alpha = 0.14 + 0.86 * (lead * lead);
            (lead * lead, tail_alpha)
        } else {
            let wave_focus = 0.5 + 0.5 * (sweep - offset).cos();
            (burst_env * wave_focus * wave_focus, 1.0)
        };

        let orbit_r = (33.5
            + if busy {
                2.0 * breathe + 2.2 * dip
            } else {
                3.2 * dip
            })
            * S;
        let a = (15.2 + if busy { 2.6 * dip } else { 2.4 * dip }) * S;
        let b = (8.8 - if busy { 2.4 * (1.0 - dip) } else { 6.0 * dip }) * S;
        let inv_a = 1.0 / a;
        let inv_b = 1.0 / b;

        let phi = theta - 40.0 * DEG;
        let cx = C + orbit_r * theta.cos();
        let cy = C + orbit_r * theta.sin();
        let ux = phi.cos();
        let uy = phi.sin();
        let vx = -uy;
        let vy = ux;

        let ext_x = (a * ux * a * ux + b * vx * b * vx).sqrt() + 1.5;
        let ext_y = (a * uy * a * uy + b * vy * b * vy).sqrt() + 1.5;
        let x0 = ((cx - ext_x).floor() as isize).clamp(0, (N - 1) as isize) as usize;
        let x1 = ((cx + ext_x).ceil() as isize).clamp(0, (N - 1) as isize) as usize;
        let y0 = ((cy - ext_y).floor() as isize).clamp(0, (N - 1) as isize) as usize;
        let y1 = ((cy + ext_y).ceil() as isize).clamp(0, (N - 1) as isize) as usize;

        let alpha_scale = petal_alpha * 255.0;
        let start_dx = x0 as f32 + 0.5 - cx;
        let start_gx = (x0 as f32 + 0.5 - C) * gx;

        for py in y0..=y1 {
            let dy = py as f32 + 0.5 - cy;
            let gy_term = (py as f32 + 0.5 - C) * gy;
            let row = py * N;
            let mut rx = start_dx * ux + dy * uy;
            let mut ry = start_dx * vx + dy * vy;
            let mut gx_term = start_gx;
            for px in x0..=x1 {
                let nx = rx * inv_a;
                let ny = ry * inv_b;
                let d2 = nx * nx + ny * ny;
                if d2 <= 1.35 {
                    let d = d2.sqrt();
                    let gx_n = nx * inv_a;
                    let gy_n = ny * inv_b;
                    let grad_len = (gx_n * gx_n + gy_n * gy_n).sqrt().max(1e-4);
                    let signed_px = (1.0 - d) / grad_len;
                    let alpha = (signed_px + 0.5).clamp(0.0, 1.0);
                    if alpha > 0.002 {
                        let gt = 0.5 + (gx_term + gy_term) * inv_span;
                        let (r, g, bl) = sample_see_orbit_gradient(gt);
                        let a8 = (alpha * alpha_scale + 0.5) as u8;
                        let dst = &mut out[row + px];
                        if a8 >= dst.a() {
                            *dst = Color32::from_rgba_unmultiplied(r, g, bl, a8);
                        }
                    }
                }
                rx += ux;
                ry += vx;
                gx_term += gx;
            }
        }
    }
}

/// Properti antarmuka utama Simpan (bersama untuk Android & Desktop) yang diteruskan dari `SimpanApp::render_ui`.
pub struct AndroidStageProps<'a> {
    pub palette: &'a SimpanPalette,
    pub theme_mode: ThemeMode,
    pub safe_insets: [f32; 4],
    pub url_text: &'a mut String,
    pub url_error: Option<&'a str>,
    pub is_inspecting: bool,
    pub finished_count: usize,
    pub has_attention_badge: bool,
    pub focus_url_requested: &'a mut bool,
    pub auto_install_label: Option<&'a str>,
    pub clipboard_suggestion: Option<&'a ParsedPlatformUrl>,
    pub download_dir: &'a str,
    pub modal_blocking_orbit: bool,
    pub live_detected: Option<&'a ParsedPlatformUrl>,
    pub prefetch_state: PrefetchBadgeState,
    pub playlist_preview_count: Option<usize>,
    pub tasks: &'a [DownloadTask],
    pub postprocessors: &'a HashMap<String, String>,
    pub thumbnails: &'a mut ThumbnailCache,
    pub proxy_url: Option<&'a str>,
    pub runtime: &'a tokio::runtime::Handle,
}

/// Gabungan hasil aksi antarmuka utama Simpan pada satu frame.
pub struct AndroidStageOutput {
    pub toolbar_action: ToolbarAction,
    pub row_action: DownloadRowAction,
    pub save_bar_action: SaveBarAction,
    pub clipboard_action: DesktopClipboardBannerAction,
}

/// Aksi banner deteksi clipboard cepat pada desktop (hanya saat pemantau clipboard aktif).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum DesktopClipboardBannerAction {
    #[default]
    None,
    Inspect(String),
    Dismiss,
}

/// Geometri seragam dialog modern Simpan: Bottom Sheet di Android, Dialog Tengah di Desktop.
pub struct ModernDialogLayout {
    pub anchor: egui::Align2,
    pub corners: CornerRadius,
    pub width: f32,
    pub inner_width: f32,
    pub show_grab_handle: bool,
    pub top_margin: i8,
    pub bottom_pad: f32,
    pub shadow: egui::Shadow,
}

pub fn modern_dialog_layout(
    screen: Rect,
    safe_bottom: f32,
    desktop_max_w: f32,
) -> ModernDialogLayout {
    if cfg!(target_os = "android") {
        let w = screen.width().clamp(300.0, 520.0);
        ModernDialogLayout {
            anchor: egui::Align2::CENTER_BOTTOM,
            corners: CornerRadius {
                nw: 26,
                ne: 26,
                sw: 0,
                se: 0,
            },
            width: w,
            inner_width: (w - 32.0).max(268.0),
            show_grab_handle: true,
            top_margin: 10,
            bottom_pad: (safe_bottom + 14.0).max(20.0),
            shadow: egui::Shadow::NONE,
        }
    } else {
        let w = (screen.width() - 48.0).clamp(320.0, desktop_max_w);
        ModernDialogLayout {
            anchor: egui::Align2::CENTER_CENTER,
            corners: CornerRadius::same(22),
            width: w,
            inner_width: (w - 40.0).max(280.0),
            show_grab_handle: false,
            top_margin: 18,
            bottom_pad: 18.0,
            shadow: egui::Shadow {
                offset: [0, 12],
                blur: 32,
                spread: 0,
                color: Color32::from_black_alpha(150),
            },
        }
    }
}

const ANDROID_REOPEN_IME_KEY: &str = "simpan_android_reopen_ime";

/// Mengambil dan mereset permintaan buka-ulang keyboard saat input teks diketuk ulang di Android.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub fn take_android_reopen_ime_request(ctx: &Context) -> bool {
    ctx.data_mut(|d| {
        let id = Id::new(ANDROID_REOPEN_IME_KEY);
        let requested = d.get_temp::<bool>(id).unwrap_or(false);
        if requested {
            d.insert_temp(id, false);
        }
        requested
    })
}

/// Status internal mesin scroll kinetik eksponensial 60 FPS khusus sentuhan Android.
#[derive(Clone, Copy)]
struct SmoothScrollState {
    offset: f32,
    vel: f32,
    max_offset: f32,
    viewport_rect: Rect,
    tracking_press: bool,
    dragging: bool,
    start_pos: Pos2,
    last_pos: Pos2,
    last_move_time: f64,
    last_frame_time: f64,
}

impl Default for SmoothScrollState {
    fn default() -> Self {
        Self {
            offset: 0.0,
            vel: 0.0,
            max_offset: 0.0,
            viewport_rect: Rect::NOTHING,
            tracking_press: false,
            dragging: false,
            start_pos: Pos2::ZERO,
            last_pos: Pos2::ZERO,
            last_move_time: 0.0,
            last_frame_time: 0.0,
        }
    }
}

/// Melangkahkan fisika luncuran eksponensial halus (mirip Android OverScroller / iOS)
/// satu frame `dt` tanpa rem mendadak linear.
pub fn step_kinetic_scroll(offset: f32, vel: f32, max_offset: f32, dt_secs: f32) -> (f32, f32) {
    if vel.abs() < 12.0 || max_offset <= 0.0 {
        return (offset.clamp(0.0, max_offset.max(0.0)), 0.0);
    }
    const DECEL_RATE: f32 = 3.4;
    let dt = dt_secs.clamp(0.001, 0.05);
    let decay = (-dt * DECEL_RATE).exp();
    let delta = vel * (1.0 - decay) / DECEL_RATE;
    let next = (offset + delta).clamp(0.0, max_offset);
    if (next <= 0.0 && vel < 0.0) || (next >= max_offset && vel > 0.0) {
        (next, 0.0)
    } else {
        let next_vel = vel * decay;
        if next_vel.abs() < 12.0 {
            (next, 0.0)
        } else {
            (next, next_vel)
        }
    }
}

fn update_smooth_scroll_physics(
    ctx: &Context,
    layer_id: LayerId,
    state: &mut SmoothScrollState,
    is_vertical: bool,
    full_width_desktop_hit: bool,
) {
    let is_desktop = !cfg!(target_os = "android");
    let (now, dt, pressed, down, press_origin, cur_pos, wheel_active) = ctx.input(|i| {
        let p = &i.pointer;
        let wheel = if is_vertical {
            i.raw_scroll_delta.y.abs() > 0.1 || i.smooth_scroll_delta.y.abs() > 0.1
        } else {
            i.raw_scroll_delta.x.abs() > 0.1 || i.smooth_scroll_delta.x.abs() > 0.1
        };
        if is_desktop {
            // Di desktop, klik kiri tahan + geser menggerakkan daftar dengan inersia halus
            // (serupa sentuhan layar) tanpa mengganggu klik singkat, roda mouse, maupun TextEdit.
            (
                i.time,
                i.stable_dt.clamp(0.001, 0.05),
                p.primary_pressed(),
                p.primary_down(),
                p.press_origin()
                    .or_else(|| p.interact_pos())
                    .or_else(|| p.latest_pos()),
                p.latest_pos().or_else(|| p.interact_pos()),
                wheel,
            )
        } else {
            (
                i.time,
                i.stable_dt.clamp(0.001, 0.05),
                p.any_pressed(),
                p.primary_down(),
                p.press_origin().or_else(|| p.latest_pos()),
                p.latest_pos().or_else(|| p.interact_pos()),
                wheel,
            )
        }
    });

    if wheel_active && !state.dragging {
        state.vel = 0.0;
    }

    // Jika widget aktif (misalnya TextEdit saat memblok teks) memegang drag,
    // serahkan penuh gestur kiri ke widget tersebut agar seleksi teks tetap normal.
    if is_desktop && ctx.dragged_id().is_some() {
        state.tracking_press = false;
        state.dragging = false;
        return;
    }

    // Jika kontainer sempat tidak aktif > 0,35 detik, bersihkan status drag & inersia lama
    if state.last_frame_time > 0.0 && (now - state.last_frame_time) > 0.35 {
        state.tracking_press = false;
        state.dragging = false;
        state.vel = 0.0;
    }
    state.last_frame_time = now;

    let hit_rect = if is_desktop && full_width_desktop_hit && state.viewport_rect.is_positive() {
        let screen = ctx.content_rect();
        Rect::from_min_max(
            pos2(screen.left(), state.viewport_rect.top()),
            pos2(screen.right(), state.viewport_rect.bottom()),
        )
    } else {
        state.viewport_rect
    };

    if pressed && state.max_offset > 0.5 {
        if let Some(origin) = press_origin {
            let on_top_layer = ctx.layer_id_at(origin).is_none_or(|top| top == layer_id);
            if on_top_layer && hit_rect.contains(origin) {
                // Tangkap luncuran inersia seketika saat klik kiri / jari menekan area gulir
                state.vel = 0.0;
                state.tracking_press = true;
                state.dragging = false;
                state.start_pos = origin;
                state.last_pos = origin;
                state.last_move_time = now;
            }
        }
    }

    let drag_threshold = if is_desktop { 5.0 } else { 6.5 };
    let grab_gain = if is_desktop { 1.5 } else { 1.0 };
    let max_vel = if is_desktop { 6500.0 } else { 3800.0 };

    if state.tracking_press && down {
        if let Some(pos) = cur_pos {
            let total = pos - state.start_pos;
            let step_vec = pos - state.last_pos;
            let (primary_total, cross_total, step) = if is_vertical {
                (total.y, total.x, step_vec.y)
            } else {
                (total.x, total.y, step_vec.x)
            };

            if !state.dragging {
                if primary_total.abs() >= drag_threshold
                    && primary_total.abs() >= cross_total.abs() * 0.95
                {
                    state.dragging = true;
                } else if cross_total.abs() >= 8.0 && cross_total.abs() > primary_total.abs() * 1.25
                {
                    // Lepas pelacakan agar scroll sumbu silang (nested horizontal/vertikal) mulus
                    state.tracking_press = false;
                }
            }

            if state.dragging {
                let eff_step = step * grab_gain;
                state.offset = (state.offset - eff_step).clamp(0.0, state.max_offset);
                if eff_step.abs() > 0.05 {
                    let inst_vel = (-eff_step / dt).clamp(-max_vel, max_vel);
                    state.vel = state.vel * 0.45 + inst_vel * 0.55;
                    state.last_move_time = now;
                } else if now - state.last_move_time > 0.055 {
                    state.vel *= 0.35;
                }
                if is_desktop {
                    ctx.set_cursor_icon(egui::CursorIcon::Grabbing);
                }
                ctx.request_repaint();
            }

            state.last_pos = pos;
        }
    } else if state.tracking_press && !down {
        state.tracking_press = false;
        if state.dragging {
            state.dragging = false;
            if (now - state.last_move_time) > 0.085 || state.vel.abs() < 65.0 {
                state.vel = 0.0;
            } else {
                ctx.request_repaint();
            }
        }
    }

    if !state.dragging && state.vel.abs() > 0.0 {
        let (next_offset, next_vel) =
            step_kinetic_scroll(state.offset, state.vel, state.max_offset, dt);
        state.offset = next_offset;
        state.vel = next_vel;
        if state.vel.abs() > 0.0 {
            ctx.request_repaint();
        }
    }
}

/// Kontainer gulir vertikal modern lintas platform:
/// - Android: sentuh-geser 1:1 dengan momentum kinetik 60 FPS tanpa garis scrollbar visual.
/// - Desktop: roda mouse sekaligus klik kiri tahan + geser dengan momentum halus.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub fn android_smooth_scroll_vertical<R>(
    ui: &mut Ui,
    id_salt: &str,
    max_height: Option<f32>,
    auto_shrink: [bool; 2],
    opaque_bg: Option<Color32>,
    add_contents: impl FnOnce(&mut Ui) -> R,
) -> R {
    let state_id = ui.make_persistent_id(format!("{id_salt}_smooth_v"));
    let mut state = ui
        .ctx()
        .data_mut(|d| d.get_temp::<SmoothScrollState>(state_id))
        .unwrap_or_default();

    let full_width_hit = id_salt == "simpan_android_downloads_scroll";
    update_smooth_scroll_physics(ui.ctx(), ui.layer_id(), &mut state, true, full_width_hit);

    let mut area = ScrollArea::vertical()
        .id_salt(id_salt)
        .scroll_bar_visibility(ScrollBarVisibility::AlwaysHidden)
        .scroll_source(ScrollSource {
            scroll_bar: false,
            drag: false,
            mouse_wheel: true,
        })
        .auto_shrink(auto_shrink)
        .vertical_scroll_offset(state.offset);
    if let Some(mh) = max_height {
        area = area.max_height(mh);
    }

    let out = area.show(ui, |ui| {
        // Nonaktifkan seleksi teks pasif pada label di dalam daftar gulir agar geser klik kiri
        // di atas kartu/teks selalu mulus tanpa sorotan teks biru (TextEdit tetap bisa diseleksi).
        ui.style_mut().interaction.selectable_labels = false;
        if let Some(bg) = opaque_bg {
            // Kunci clip rect tepat ke lebar konten dan emit quad 4-vertex/6-indeks tanpa
            // feathering (+4 dp di luar clip) agar `last_opaque_quad_covering_region` selalu
            // cocok 100% meski kotak kotor diberi bantalan +-2 px, melewati wallpaper/scrim/sheet.
            let clip = ui.clip_rect();
            let max_r = ui.max_rect();
            let inner_clip = Rect::from_min_max(
                pos2(max_r.min.x.max(clip.min.x), clip.min.y),
                pos2(max_r.max.x.min(clip.max.x), clip.max.y),
            );
            ui.set_clip_rect(inner_clip);
            let r = inner_clip.expand(4.0);
            let m = egui::epaint::Mesh {
                vertices: vec![
                    egui::epaint::Vertex {
                        pos: r.left_top(),
                        uv: pos2(0.0, 0.0),
                        color: bg,
                    },
                    egui::epaint::Vertex {
                        pos: r.right_top(),
                        uv: pos2(0.0, 0.0),
                        color: bg,
                    },
                    egui::epaint::Vertex {
                        pos: r.left_bottom(),
                        uv: pos2(0.0, 0.0),
                        color: bg,
                    },
                    egui::epaint::Vertex {
                        pos: r.right_bottom(),
                        uv: pos2(0.0, 0.0),
                        color: bg,
                    },
                ],
                indices: vec![0, 1, 2, 1, 3, 2],
                ..Default::default()
            };
            ui.painter().add(egui::Shape::mesh(m));
        }
        add_contents(ui)
    });
    let viewport_h = out.inner_rect.height().max(1.0);
    let content_h = out.content_size.y.max(viewport_h);
    state.viewport_rect = out.inner_rect;
    state.max_offset = (content_h - viewport_h).max(0.0);
    state.offset = out.state.offset.y.clamp(0.0, state.max_offset);

    ui.ctx().data_mut(|d| d.insert_temp(state_id, state));
    out.inner
}

/// Kontainer gulir horizontal modern lintas platform (chip platform, kecepatan, bahasa subtitle):
/// mengunci sumbu horizontal dengan momentum kinetik 60 FPS tanpa bentrok scroll vertikal.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub fn android_smooth_scroll_horizontal<R>(
    ui: &mut Ui,
    id_salt: &str,
    add_contents: impl FnOnce(&mut Ui) -> R,
) -> R {
    let state_id = ui.make_persistent_id(format!("{id_salt}_smooth_h"));
    let mut state = ui
        .ctx()
        .data_mut(|d| d.get_temp::<SmoothScrollState>(state_id))
        .unwrap_or_default();

    update_smooth_scroll_physics(ui.ctx(), ui.layer_id(), &mut state, false, false);

    let out = ScrollArea::horizontal()
        .id_salt(id_salt)
        .scroll_bar_visibility(ScrollBarVisibility::AlwaysHidden)
        .scroll_source(ScrollSource {
            scroll_bar: false,
            drag: false,
            mouse_wheel: true,
        })
        .horizontal_scroll_offset(state.offset)
        .show(ui, |ui| {
            ui.style_mut().interaction.selectable_labels = false;
            add_contents(ui)
        });

    let viewport_w = out.inner_rect.width().max(1.0);
    let content_w = out.content_size.x.max(viewport_w);
    state.viewport_rect = out.inner_rect;
    state.max_offset = (content_w - viewport_w).max(0.0);
    state.offset = out.state.offset.x.clamp(0.0, state.max_offset);

    ui.ctx().data_mut(|d| d.insert_temp(state_id, state));
    out.inner
}

/// Membaca tinggi inset atas layar terakhir (status bar Android, 0 di desktop).
pub fn android_safe_top(ctx: &Context) -> f32 {
    if cfg!(target_os = "android") {
        ctx.data(|d| d.get_temp::<f32>(Id::new("simpan_android_safe_top")))
            .unwrap_or(28.0)
    } else {
        0.0
    }
}

/// Membaca tinggi inset bawah layar terakhir (navigasi/keyboard Android, 0 di desktop).
pub fn android_safe_bottom(ctx: &Context) -> f32 {
    if cfg!(target_os = "android") {
        ctx.data(|d| d.get_temp::<f32>(Id::new("simpan_android_safe_bottom")))
            .unwrap_or(24.0)
    } else {
        0.0
    }
}

/// Membaca posisi Y tepi atas bilah bawah Android terakhir agar pil notifikasi snackbar
/// melayang tepat di atas chip platform tanpa pernah menindih kartu unduhan atau keyboard.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub fn android_composer_top_y(ctx: &Context) -> f32 {
    ctx.data(|d| d.get_temp::<f32>(Id::new("simpan_android_composer_top_y")))
        .unwrap_or_else(|| ctx.content_rect().bottom() - 150.0)
}

/// Merender seluruh layar utama Android: latar doodle penuh, stage tengah (orbit berputar
/// atau daftar kartu unduhan ringkas), dan bilah input mengambang di bagian bawah.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub fn show_android_stage(
    ctx: &Context,
    visual: &mut AndroidVisualState,
    props: AndroidStageProps<'_>,
) -> AndroidStageOutput {
    let colors = AndroidColors::for_mode(props.theme_mode);
    let [safe_top, safe_bottom, safe_left, safe_right] = props.safe_insets;
    ctx.data_mut(|d| {
        d.insert_temp(Id::new("simpan_android_safe_top"), safe_top);
        d.insert_temp(Id::new("simpan_android_safe_bottom"), safe_bottom);
    });
    let screen = ctx.content_rect();

    // 1. Lapisan 0: Latar belakang pola doodle tepi-ke-tepi (persis aplikasi `See`)
    let wp_id = visual.ensure_wallpaper(ctx, props.theme_mode).id();
    let uv = Rect::from_min_max(
        pos2(0.0, 0.0),
        pos2(
            (screen.width() / WALLPAPER_W as f32).max(0.01),
            (screen.height() / WALLPAPER_H as f32).max(0.01),
        ),
    );
    ctx.layer_painter(LayerId::background())
        .add(egui::Shape::Rect(
            RectShape::filled(screen, CornerRadius::ZERO, Color32::WHITE).with_texture(wp_id, uv),
        ));

    if props.modal_blocking_orbit
        || (visual.edge_dock_open && ctx.input(|i| i.key_pressed(Key::Escape)))
    {
        visual.edge_dock_open = false;
        visual.edge_dock_dragging = false;
        if props.modal_blocking_orbit {
            visual.edge_dock_progress = 0.0;
        }
    }

    let pad_l = (12.0 + safe_left).round().clamp(10.0, 64.0) as i8;
    let pad_r = (12.0 + safe_right).round().clamp(10.0, 64.0) as i8;

    let mut toolbar_action = ToolbarAction::None;
    let mut row_action = DownloadRowAction::None;
    let save_bar_action = SaveBarAction::None;
    let mut clipboard_action = DesktopClipboardBannerAction::None;

    let is_desktop = !cfg!(target_os = "android");
    let desktop_col_cap = 760.0_f32;

    // 2. Panel bawah mengambang: Banner error / status + Chip Platform + Kartu Input Bersih
    //    Di desktop, lebar kolom dipusatkan (maks 760 px) agar proporsional pada monitor lebar.
    let bottom_panel_resp = egui::TopBottomPanel::bottom("simpan_android_bottom_composer")
        .frame(Frame::NONE.fill(Color32::TRANSPARENT).inner_margin(Margin {
            left: pad_l,
            right: pad_r,
            top: 4,
            bottom: 0,
        }))
        .show_separator_line(false)
        .show(ctx, |ui| {
            let full_w = (screen.width() - f32::from(pad_l) - f32::from(pad_r)).max(200.0);
            let panel_w = if is_desktop {
                full_w.min(desktop_col_cap)
            } else {
                full_w
            };
            let side_pad = ((full_w - panel_w) * 0.5).max(0.0);

            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 0.0;
                if side_pad > 0.5 {
                    ui.add_space(side_pad);
                }
                ui.vertical(|ui| {
                    ui.set_width(panel_w);
                    ui.set_max_width(panel_w);
                    ui.spacing_mut().item_spacing.y = 8.0;

                    if let Some(err_text) = props.url_error {
                        show_android_error_banner(
                            ui,
                            &colors,
                            panel_w,
                            err_text,
                            &mut toolbar_action,
                        );
                    }

                    show_persistent_composer(
                        ui,
                        &colors,
                        visual,
                        props.url_text,
                        props.is_inspecting,
                        props.focus_url_requested,
                        props.live_detected,
                        props.prefetch_state,
                        props.playlist_preview_count,
                        &mut toolbar_action,
                    );

                    let bottom_clearance = if is_desktop {
                        18.0
                    } else {
                        (safe_bottom + 14.0).max(20.0)
                    };
                    ui.add_space(bottom_clearance);
                });
            });
        });

    let composer_top_y = bottom_panel_resp.response.rect.top();
    ctx.data_mut(|d| d.insert_temp(Id::new("simpan_android_composer_top_y"), composer_top_y));

    // 3. Stage tengah: Orbit 7 kelopak berputar (saat kosong) ATAU Daftar Kartu Unduhan ringkas
    //    Di desktop saat daftar terisi, area gulir penuh sampai tepi atas (top = 0) agar kartu
    //    tidak pernah terpotong mendadak di tengah layar saat digulir ke atas.
    let top_inset_pad = if is_desktop {
        if props.tasks.is_empty() {
            16
        } else {
            0
        }
    } else {
        (safe_top + 8.0).round().clamp(12.0, 96.0) as i8
    };
    let bottom_inset_pad = if is_desktop { 0 } else { 4 };
    egui::CentralPanel::default()
        .frame(Frame::NONE.fill(Color32::TRANSPARENT).inner_margin(Margin {
            left: pad_l,
            right: pad_r,
            top: top_inset_pad,
            bottom: bottom_inset_pad,
        }))
        .show(ctx, |ui| {
            if props.tasks.is_empty() {
                show_android_empty_orbit_stage(
                    ui,
                    ctx,
                    visual,
                    &colors,
                    props.is_inspecting,
                    props.modal_blocking_orbit || visual.edge_dock_open,
                );
            } else if is_desktop {
                let full_w = ui.available_width().max(200.0);
                let col_w = full_w.min(desktop_col_cap);
                let side_pad = ((full_w - col_w) * 0.5).max(0.0);
                let right_margin_total = side_pad + f32::from(pad_r);
                let left_margin_total = side_pad + f32::from(pad_l);
                let right_capsule_w = if props.finished_count > 0 {
                    290.0
                } else {
                    152.0
                };
                let left_pill_overlaps = (props.auto_install_label.is_some()
                    || props.clipboard_suggestion.is_some())
                    && left_margin_total < 320.0;
                let top_content_pad = if right_margin_total < right_capsule_w || left_pill_overlaps
                {
                    68.0
                } else {
                    16.0
                };
                let avail_h = ui.available_height();
                ui.horizontal_top(|ui| {
                    ui.spacing_mut().item_spacing.x = 0.0;
                    if side_pad > 0.5 {
                        ui.add_space(side_pad);
                    }
                    ui.allocate_ui_with_layout(
                        vec2(col_w, avail_h),
                        Layout::top_down(Align::LEFT),
                        |ui| {
                            ui.set_width(col_w);
                            show_android_downloads_stage(
                                ui,
                                &colors,
                                props.palette,
                                props.tasks,
                                &mut visual.selected_platform,
                                props.postprocessors,
                                props.thumbnails,
                                props.proxy_url,
                                props.download_dir,
                                props.runtime,
                                top_content_pad,
                                &mut row_action,
                            );
                        },
                    );
                });
            } else {
                show_android_downloads_stage(
                    ui,
                    &colors,
                    props.palette,
                    props.tasks,
                    &mut visual.selected_platform,
                    props.postprocessors,
                    props.thumbnails,
                    props.proxy_url,
                    props.download_dir,
                    props.runtime,
                    0.0,
                    &mut row_action,
                );
            }
        });

    // 4. Navigasi aksi: laci tepi kanan di Android, kapsul pojok kanan atas di Desktop
    if !props.modal_blocking_orbit {
        if is_desktop {
            show_desktop_top_controls(
                ctx,
                &colors,
                props.finished_count,
                props.has_attention_badge,
                props.auto_install_label,
                props.clipboard_suggestion,
                &mut toolbar_action,
                &mut clipboard_action,
            );
        } else {
            show_android_right_edge_dock(
                ctx,
                screen,
                safe_top,
                safe_right,
                composer_top_y,
                &colors,
                visual,
                props.finished_count,
                &mut toolbar_action,
            );
        }
    }

    AndroidStageOutput {
        toolbar_action,
        row_action,
        save_bar_action,
        clipboard_action,
    }
}

/// Kapsul aksi mengambang pojok kanan atas khusus Desktop (Riwayat, Unduh Massal, Pengaturan)
/// serta pil status auto-install atau deteksi clipboard yang hanya muncul saat aktif.
#[allow(clippy::too_many_arguments)]
fn show_desktop_top_controls(
    ctx: &Context,
    colors: &AndroidColors,
    finished_count: usize,
    has_attention_badge: bool,
    auto_install_label: Option<&str>,
    clipboard_suggestion: Option<&ParsedPlatformUrl>,
    toolbar_action: &mut ToolbarAction,
    clipboard_action: &mut DesktopClipboardBannerAction,
) {
    let capsule_bg = Color32::from_rgb(0x14, 0x18, 0x20);
    let capsule_rim = Color32::from_rgb(0x3D, 0x46, 0x57);
    let capsule_shadow = egui::Shadow {
        offset: [0, 6],
        blur: 18,
        spread: 0,
        color: Color32::from_black_alpha(155),
    };

    Area::new(Id::new("simpan_desktop_top_right_capsule"))
        .order(Order::Middle)
        .anchor(egui::Align2::RIGHT_TOP, vec2(-16.0, 14.0))
        .show(ctx, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;

                if finished_count > 0 {
                    let label = format!("Bersihkan ({finished_count})");
                    let galley = ui.painter().layout_no_wrap(
                        label.clone(),
                        FontId::proportional(12.5),
                        colors.text_primary,
                    );
                    let pill_w = 12.0 + 15.0 + 6.0 + galley.size().x + 12.0;
                    Frame::NONE
                        .fill(capsule_bg)
                        .stroke(Stroke::new(1.0_f32, capsule_rim))
                        .corner_radius(CornerRadius::same(19))
                        .shadow(capsule_shadow)
                        .show(ui, |ui| {
                            let (rect, resp) =
                                ui.allocate_exact_size(vec2(pill_w, 38.0), Sense::click());
                            if ui.is_rect_visible(rect) {
                                if resp.is_pointer_button_down_on() {
                                    ui.painter().rect_filled(
                                        rect,
                                        CornerRadius::same(19),
                                        colors.circle_pressed,
                                    );
                                } else if resp.hovered() {
                                    ui.painter().rect_filled(
                                        rect,
                                        CornerRadius::same(19),
                                        Color32::from_rgb(0x23, 0x29, 0x36),
                                    );
                                }
                                let icon_r = Rect::from_center_size(
                                    pos2(rect.left() + 12.0 + 7.5, rect.center().y),
                                    vec2(15.0, 15.0),
                                );
                                paint_icon(
                                    ui.painter(),
                                    icon_r,
                                    IconKind::Trash,
                                    colors.text_secondary,
                                );
                                ui.painter().galley(
                                    pos2(
                                        icon_r.right() + 6.0,
                                        rect.center().y - galley.size().y * 0.5,
                                    ),
                                    galley,
                                    colors.text_primary,
                                );
                            }
                            if resp
                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                .on_hover_text("Bersihkan daftar unduhan yang sudah selesai")
                                .clicked()
                            {
                                *toolbar_action = ToolbarAction::ClearFinished;
                            }
                        });
                }

                Frame::NONE
                    .fill(capsule_bg)
                    .stroke(Stroke::new(1.0_f32, capsule_rim))
                    .corner_radius(CornerRadius::same(20))
                    .inner_margin(Margin::symmetric(5, 3))
                    .shadow(capsule_shadow)
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 4.0;

                            if desktop_capsule_icon_btn(
                                ui,
                                colors,
                                IconKind::History,
                                "Riwayat unduhan (Ctrl+H)",
                                false,
                            ) {
                                *toolbar_action = ToolbarAction::ToggleHistory;
                            }
                            if desktop_capsule_icon_btn(
                                ui,
                                colors,
                                IconKind::BatchList,
                                "Unduh massal (Ctrl+B)",
                                false,
                            ) {
                                *toolbar_action = ToolbarAction::OpenBatch;
                            }
                            if desktop_capsule_icon_btn(
                                ui,
                                colors,
                                IconKind::Settings,
                                if has_attention_badge {
                                    "Pengaturan (Ctrl+,) · Perlu perhatian dependensi"
                                } else {
                                    "Pengaturan (Ctrl+,)"
                                },
                                has_attention_badge,
                            ) {
                                *toolbar_action = ToolbarAction::OpenSettings {
                                    expand_advanced: has_attention_badge,
                                };
                            }
                        });
                    });
            });
        });

    if let Some(status_text) = auto_install_label {
        Area::new(Id::new("simpan_desktop_autoinstall_pill"))
            .order(Order::Middle)
            .anchor(egui::Align2::LEFT_TOP, vec2(16.0, 16.0))
            .show(ctx, |ui| {
                Frame::NONE
                    .fill(colors.card_bg)
                    .stroke(Stroke::new(1.0_f32, colors.accent_text))
                    .corner_radius(CornerRadius::same(18))
                    .inner_margin(Margin::symmetric(12, 8))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 8.0;
                            let (spin_r, _) =
                                ui.allocate_exact_size(vec2(15.0, 15.0), Sense::hover());
                            let angle = (ctx.input(|i| i.time) * 4.5) as f32;
                            paint_refresh_icon(ui.painter(), spin_r, colors.accent_text, angle);
                            ctx.request_repaint_after(Duration::from_millis(24));
                            ui.label(
                                RichText::new(status_text)
                                    .size(12.5)
                                    .color(colors.text_primary),
                            );
                        });
                    });
            });
    } else if let Some(parsed) = clipboard_suggestion {
        Area::new(Id::new("simpan_desktop_clipboard_pill"))
            .order(Order::Middle)
            .anchor(egui::Align2::LEFT_TOP, vec2(16.0, 14.0))
            .show(ctx, |ui| {
                Frame::NONE
                    .fill(colors.card_bg)
                    .stroke(Stroke::new(1.0_f32, colors.accent))
                    .corner_radius(CornerRadius::same(19))
                    .inner_margin(Margin {
                        left: 12,
                        right: 6,
                        top: 4,
                        bottom: 4,
                    })
                    .shadow(egui::Shadow {
                        offset: [0, 4],
                        blur: 14,
                        spread: 0,
                        color: Color32::from_black_alpha(95),
                    })
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 8.0;
                            ui.label(
                                RichText::new(format!(
                                    "Tautan {} di clipboard",
                                    parsed.platform.display_name()
                                ))
                                .size(12.5)
                                .color(colors.text_primary),
                            );
                            let open_btn = egui::Button::new(
                                RichText::new("Buka")
                                    .size(12.0)
                                    .strong()
                                    .color(colors.accent_fg),
                            )
                            .fill(colors.accent)
                            .stroke(Stroke::NONE)
                            .corner_radius(CornerRadius::same(13))
                            .min_size(vec2(52.0, 28.0));
                            if ui
                                .add(open_btn)
                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                .clicked()
                            {
                                *clipboard_action = DesktopClipboardBannerAction::Inspect(
                                    parsed.normalized_url.clone(),
                                );
                            }
                            let (close_r, close_resp) =
                                ui.allocate_exact_size(vec2(28.0, 28.0), Sense::click());
                            if ui.is_rect_visible(close_r) {
                                if close_resp.hovered() {
                                    ui.painter().circle_filled(
                                        close_r.center(),
                                        13.0,
                                        colors.circle_pressed,
                                    );
                                }
                                paint_icon(
                                    ui.painter(),
                                    Rect::from_center_size(close_r.center(), vec2(12.0, 12.0)),
                                    IconKind::Close,
                                    colors.text_secondary,
                                );
                            }
                            if close_resp
                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                .on_hover_text("Abaikan tautan clipboard ini")
                                .clicked()
                            {
                                *clipboard_action = DesktopClipboardBannerAction::Dismiss;
                            }
                        });
                    });
            });
    }
}

fn desktop_capsule_icon_btn(
    ui: &mut Ui,
    colors: &AndroidColors,
    icon: IconKind,
    tooltip: &str,
    attention_dot: bool,
) -> bool {
    let (rect, resp) = ui.allocate_exact_size(vec2(34.0, 34.0), Sense::click());
    if ui.is_rect_visible(rect) {
        if resp.is_pointer_button_down_on() {
            ui.painter()
                .circle_filled(rect.center(), 16.0, colors.circle_pressed);
        } else if resp.hovered() {
            ui.painter()
                .circle_filled(rect.center(), 16.0, Color32::from_rgb(0x27, 0x2C, 0x38));
        }
        let fg = if resp.hovered() {
            colors.text_primary
        } else {
            colors.chip_fg
        };
        paint_icon(
            ui.painter(),
            Rect::from_center_size(rect.center(), vec2(17.0, 17.0)),
            icon,
            fg,
        );
        if attention_dot {
            ui.painter().circle_filled(
                pos2(rect.right() - 7.0, rect.top() + 7.0),
                3.5,
                Color32::from_rgb(0xFB, 0xBF, 0x24),
            );
        }
    }
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_text(tooltip)
        .clicked()
}

/// Bilah geser tepi kanan bergaya `See`:
/// - Tertutup: pegangan pil vertikal tipis transparan di tepi kanan di atas chip platform.
/// - Digeser ke kiri (atau diketuk): kapsul mengambang gelap meluncur halus 60 FPS berisi
///   `Unduh massal`, pemisah tipis, dan `Pengaturan` di bawah (ringkas tanpa tombol Riwayat
///   maupun duplikasi `Folder`), ditambah tombol bulat `Bersihkan` terpisah di atas kapsul bila
///   ada unduhan selesai.
#[allow(clippy::too_many_arguments)]
fn show_android_right_edge_dock(
    ctx: &Context,
    screen: Rect,
    safe_top: f32,
    safe_right: f32,
    composer_top_y: f32,
    colors: &AndroidColors,
    visual: &mut AndroidVisualState,
    finished_count: usize,
    toolbar_action: &mut ToolbarAction,
) {
    let now = Instant::now();
    let dt = now
        .saturating_duration_since(visual.edge_dock_last_tick)
        .as_secs_f32()
        .clamp(0.001, 0.05);
    visual.edge_dock_last_tick = now;

    if !visual.edge_dock_dragging {
        let target = if visual.edge_dock_open { 1.0 } else { 0.0 };
        let diff = target - visual.edge_dock_progress;
        if diff.abs() <= 0.006 {
            visual.edge_dock_progress = target;
        } else {
            let alpha = 1.0 - (-dt * 24.0).exp();
            visual.edge_dock_progress = (visual.edge_dock_progress + diff * alpha).clamp(0.0, 1.0);
            ctx.request_repaint();
        }
    }

    let progress = visual.edge_dock_progress;
    let dock_bottom_y = (composer_top_y - 12.0)
        .max(safe_top + 260.0)
        .min(screen.bottom() - 160.0);

    // 1. Lapisan ketuk/geser-tutup latar belakang saat bilah terbuka
    if progress > 0.05 {
        let scrim_alpha = (38.0 * progress).round() as u8;
        Area::new(Id::new("simpan_android_edge_dock_scrim"))
            .order(Order::Middle)
            .fixed_pos(screen.min)
            .interactable(true)
            .show(ctx, |ui| {
                let (rect, resp) = ui.allocate_exact_size(screen.size(), Sense::click_and_drag());
                ui.painter().rect_filled(
                    rect,
                    CornerRadius::ZERO,
                    Color32::from_black_alpha(scrim_alpha),
                );
                if resp.drag_started() {
                    visual.edge_dock_dragging = true;
                }
                if resp.dragged() {
                    let dx = resp.drag_delta().x;
                    if dx > 0.0 || visual.edge_dock_progress < 0.99 {
                        visual.edge_dock_progress =
                            (visual.edge_dock_progress - dx / 64.0).clamp(0.0, 1.0);
                        ctx.request_repaint();
                    }
                }
                if resp.drag_stopped() {
                    visual.edge_dock_dragging = false;
                    visual.edge_dock_open = visual.edge_dock_progress >= 0.72;
                    ctx.request_repaint();
                } else if resp.clicked() {
                    visual.edge_dock_open = false;
                    visual.edge_dock_dragging = false;
                    ctx.request_repaint();
                }
            });
    }

    // 2. Pegangan pil tipis di tepi kanan (tampil halus saat bilah tertutup / hampir tertutup)
    if progress < 0.85 {
        let handle_zone_w = 34.0_f32;
        let handle_zone_h = 160.0_f32;
        let handle_center_y = (dock_bottom_y - 96.0).clamp(
            safe_top + 110.0,
            (screen.bottom() - 190.0).max(safe_top + 110.0),
        );
        let zone_pos = pos2(
            screen.right() - handle_zone_w,
            handle_center_y - handle_zone_h * 0.5,
        );

        Area::new(Id::new("simpan_android_edge_handle"))
            .order(Order::Foreground)
            .fixed_pos(zone_pos)
            .show(ctx, |ui| {
                let (zone_rect, resp) = ui.allocate_exact_size(
                    vec2(handle_zone_w, handle_zone_h),
                    Sense::click_and_drag(),
                );

                if resp.drag_started() {
                    visual.edge_dock_dragging = true;
                    if let Some(input_id) = visual.url_input_id {
                        ctx.memory_mut(|m| m.surrender_focus(input_id));
                    }
                }
                if resp.dragged() {
                    let dx = resp.drag_delta().x;
                    visual.edge_dock_progress =
                        (visual.edge_dock_progress - dx / 64.0).clamp(0.0, 1.0);
                    ctx.request_repaint();
                }
                if resp.drag_stopped() {
                    visual.edge_dock_dragging = false;
                    visual.edge_dock_open = visual.edge_dock_progress >= 0.22;
                    ctx.request_repaint();
                } else if resp.clicked() {
                    visual.edge_dock_dragging = false;
                    visual.edge_dock_open = true;
                    if let Some(input_id) = visual.url_input_id {
                        ctx.memory_mut(|m| m.surrender_focus(input_id));
                    }
                    ctx.request_repaint();
                }

                // Gambar pil tipis vertikal di tepi kanan persis gaya `See`
                let fade = (1.0 - progress * 1.4).clamp(0.0, 1.0);
                if fade > 0.02 {
                    let pill_w = 4.5_f32;
                    let pill_h = 72.0_f32;
                    let pill_rect = Rect::from_center_size(
                        pos2(zone_rect.right() - 6.0, zone_rect.center().y),
                        vec2(pill_w, pill_h),
                    );
                    let base_alpha = if resp.is_pointer_button_down_on() || resp.dragged() {
                        215.0
                    } else {
                        128.0
                    };
                    let pill_col = Color32::from_rgba_unmultiplied(
                        0xC4,
                        0xCC,
                        0xDA,
                        (base_alpha * fade).round() as u8,
                    );
                    ui.painter()
                        .rect_filled(pill_rect, CornerRadius::same(3), pill_col);
                }
            });
    }

    // 3. Kapsul vertikal mengambang tepi kanan (meluncur mulus dari kanan saat digeser)
    if progress > 0.01 {
        let dock_w = 54.0_f32;
        let has_clear = finished_count > 0;
        let capsule_h = 124.0_f32;
        let top_btn_extra = if has_clear { 60.0 } else { 0.0 };
        let total_h = capsule_h + top_btn_extra;

        let x_shown = screen.right() - (10.0 + safe_right) - dock_w;
        let x_hidden = screen.right() + 6.0;
        let dock_x = x_hidden + (x_shown - x_hidden) * progress;
        let dock_y = (dock_bottom_y - total_h).max(safe_top + 14.0);
        let dock_rect = Rect::from_min_size(pos2(dock_x, dock_y), vec2(dock_w, total_h));

        // Pelacakan geser kanan pasif pada seluruh kotak kapsul (mencakup sela antar tombol & pinggir)
        let (ptr_pressed, ptr_down, ptr_origin, ptr_delta_x) = ctx.input(|i| {
            (
                i.pointer.any_pressed(),
                i.pointer.primary_down(),
                i.pointer.press_origin().or_else(|| i.pointer.latest_pos()),
                i.pointer.delta().x,
            )
        });
        let press_in_dock = ptr_origin.is_some_and(|o| dock_rect.expand(6.0).contains(o));
        if ptr_pressed && press_in_dock {
            visual.edge_dock_dragging = false;
        }
        if ptr_down && press_in_dock && ptr_delta_x > 0.5 {
            visual.edge_dock_dragging = true;
            visual.edge_dock_progress =
                (visual.edge_dock_progress - ptr_delta_x / 64.0).clamp(0.0, 1.0);
            ctx.request_repaint();
        } else if !ptr_down && visual.edge_dock_dragging && press_in_dock {
            visual.edge_dock_dragging = false;
            visual.edge_dock_open = visual.edge_dock_progress >= 0.72;
            ctx.request_repaint();
        }

        Area::new(Id::new("simpan_android_edge_dock_panel"))
            .order(Order::Foreground)
            .fixed_pos(pos2(dock_x, dock_y))
            .show(ctx, |ui| {
                ui.set_width(dock_w);
                ui.spacing_mut().item_spacing.y = 8.0;

                // Tombol bulat terpisah di atas kapsul: `Bersihkan` (muncul saat ada unduhan selesai)
                let mut dock_drag_started = false;
                let mut dock_drag_dx = 0.0_f32;
                let mut dock_drag_stopped = false;
                if has_clear {
                    let (outer_rect, clear_resp) =
                        ui.allocate_exact_size(vec2(dock_w, 52.0), Sense::click_and_drag());
                    dock_drag_started |= clear_resp.drag_started();
                    if clear_resp.dragged() {
                        dock_drag_dx += clear_resp.drag_delta().x;
                    }
                    dock_drag_stopped |= clear_resp.drag_stopped();
                    if ui.is_rect_visible(outer_rect) {
                        let center = outer_rect.center();
                        ui.painter().circle(
                            center,
                            25.0,
                            Color32::from_rgb(0x16, 0x1A, 0x22),
                            Stroke::new(1.0_f32, Color32::from_rgb(0x2F, 0x36, 0x45)),
                        );
                        let inner_fill = if clear_resp.is_pointer_button_down_on() {
                            Color32::from_rgb(0x34, 0x3C, 0x4C)
                        } else {
                            Color32::from_rgb(0x23, 0x28, 0x33)
                        };
                        ui.painter().circle_filled(center, 19.0, inner_fill);
                        paint_icon(
                            ui.painter(),
                            Rect::from_center_size(center, vec2(18.0, 18.0)),
                            IconKind::Trash,
                            Color32::from_rgb(0xFB, 0x71, 0x85),
                        );
                    }
                    if clear_resp
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .on_hover_text("Bersihkan unduhan selesai")
                        .clicked()
                    {
                        visual.edge_dock_open = false;
                        *toolbar_action = ToolbarAction::ClearFinished;
                    }
                }

                // Kapsul utama vertikal gelap bergaya `See` (Unduh massal + pemisah + Pengaturan)
                Frame::NONE
                    .fill(Color32::from_rgb(0x16, 0x1A, 0x22))
                    .stroke(Stroke::new(1.0_f32, Color32::from_rgb(0x2F, 0x36, 0x45)))
                    .corner_radius(CornerRadius::same(27))
                    .inner_margin(Margin::symmetric(5, 8))
                    .show(ui, |ui| {
                        ui.set_width(dock_w - 10.0);
                        ui.spacing_mut().item_spacing.y = 6.0;

                        let r = android_dock_circle_btn(
                            ui,
                            colors,
                            IconKind::BatchList,
                            "Unduh massal",
                            false,
                        );
                        dock_drag_started |= r.drag_started();
                        if r.dragged() {
                            dock_drag_dx += r.drag_delta().x;
                        }
                        dock_drag_stopped |= r.drag_stopped();
                        if r.clicked() {
                            visual.edge_dock_open = false;
                            *toolbar_action = ToolbarAction::OpenBatch;
                        }

                        // Garis pemisah tipis persis kapsul `See` sebelum tombol Pengaturan
                        let (div_rect, div_resp) =
                            ui.allocate_exact_size(vec2(dock_w - 10.0, 4.0), Sense::drag());
                        dock_drag_started |= div_resp.drag_started();
                        if div_resp.dragged() {
                            dock_drag_dx += div_resp.drag_delta().x;
                        }
                        dock_drag_stopped |= div_resp.drag_stopped();
                        ui.painter().line_segment(
                            [
                                pos2(div_rect.left() + 8.0, div_rect.center().y),
                                pos2(div_rect.right() - 8.0, div_rect.center().y),
                            ],
                            Stroke::new(1.0_f32, Color32::from_rgb(0x2C, 0x33, 0x42)),
                        );

                        let r = android_dock_circle_btn(
                            ui,
                            colors,
                            IconKind::Settings,
                            "Pengaturan",
                            false,
                        );
                        dock_drag_started |= r.drag_started();
                        if r.dragged() {
                            dock_drag_dx += r.drag_delta().x;
                        }
                        dock_drag_stopped |= r.drag_stopped();
                        if r.clicked() {
                            visual.edge_dock_open = false;
                            *toolbar_action = ToolbarAction::OpenSettings {
                                expand_advanced: false,
                            };
                        }
                    });

                if dock_drag_started {
                    visual.edge_dock_dragging = true;
                }
                if dock_drag_dx.abs() > 0.0 {
                    visual.edge_dock_progress =
                        (visual.edge_dock_progress - dock_drag_dx / 64.0).clamp(0.0, 1.0);
                    ctx.request_repaint();
                }
                if dock_drag_stopped {
                    visual.edge_dock_dragging = false;
                    visual.edge_dock_open = visual.edge_dock_progress >= 0.72;
                    ctx.request_repaint();
                }
            });
    }
}

/// Tombol ikon bundar 44x44 dp di dalam kapsul geser tepi kanan bergaya `See`.
fn android_dock_circle_btn(
    ui: &mut Ui,
    colors: &AndroidColors,
    icon: IconKind,
    tooltip: &str,
    active: bool,
) -> egui::Response {
    let (hit_rect, resp) = ui.allocate_exact_size(vec2(44.0, 44.0), Sense::click_and_drag());
    if ui.is_rect_visible(hit_rect) {
        let center = hit_rect.center();
        let radius = 19.0_f32;
        let fill = if resp.is_pointer_button_down_on() {
            Color32::from_rgb(0x34, 0x3C, 0x4C)
        } else if active {
            colors.chip_active_bg
        } else {
            Color32::from_rgb(0x23, 0x28, 0x33)
        };
        ui.painter().circle_filled(center, radius, fill);
        if active {
            ui.painter().circle_stroke(
                center,
                radius,
                Stroke::new(1.4_f32, colors.chip_active_border),
            );
        }
        let icon_fg = if active {
            colors.chip_active_fg
        } else {
            colors.text_primary
        };
        paint_icon(
            ui.painter(),
            Rect::from_center_size(center, vec2(18.0, 18.0)),
            icon,
            icon_fg,
        );
    }
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_text(tooltip)
}

/// Tombol ikon bundar 36 dp dengan kotak sentuh penuh `44x44 dp` (ramah ibu jari, WCAG R-03).
#[allow(clippy::too_many_arguments)]
fn android_circle_button(
    ui: &mut Ui,
    colors: &AndroidColors,
    icon: IconKind,
    tooltip: &str,
    active: bool,
    enabled: bool,
    accent_fill: bool,
) -> egui::Response {
    let sense = if enabled {
        Sense::click()
    } else {
        Sense::hover()
    };
    let (hit_rect, resp) = ui.allocate_exact_size(vec2(44.0, 44.0), sense);

    if ui.is_rect_visible(hit_rect) {
        let center = hit_rect.center();
        let radius = 18.0;
        let fill = if accent_fill {
            if !enabled {
                colors.accent.gamma_multiply(0.55)
            } else if resp.is_pointer_button_down_on() {
                colors.accent_active
            } else {
                colors.accent
            }
        } else if resp.is_pointer_button_down_on() && enabled {
            colors.circle_pressed
        } else {
            colors.circle_bg
        };

        ui.painter().circle_filled(center, radius, fill);
        if active && !accent_fill {
            ui.painter().circle_stroke(
                center,
                radius,
                Stroke::new(1.5_f32, colors.circle_active_ring),
            );
        }

        let icon_color = if accent_fill {
            colors.accent_fg
        } else if !enabled {
            colors.text_secondary.gamma_multiply(0.45)
        } else {
            colors.text_primary
        };
        let icon_rect = Rect::from_center_size(center, vec2(18.0, 18.0));
        paint_icon(ui.painter(), icon_rect, icon, icon_color);
    }

    let resp = if enabled {
        resp.on_hover_cursor(egui::CursorIcon::PointingHand)
    } else {
        resp
    };
    resp.on_hover_text(tooltip)
}

/// Daftar chip platform berurutan mengikuti referensi pengguna (`Auto` + 7 platform publik Simpan).
const PLATFORM_CHIPS: [(Option<Platform>, &str); 8] = [
    (None, "Auto"),
    (Some(Platform::TikTok), "TikTok"),
    (Some(Platform::YouTube), "YouTube"),
    (Some(Platform::Facebook), "Facebook"),
    (Some(Platform::Instagram), "Instagram"),
    (Some(Platform::Threads), "Threads"),
    (Some(Platform::X), "X"),
    (Some(Platform::Pinterest), "Pinterest"),
];

/// Menentukan placeholder kolom tautan sesuai chip platform yang aktif.
pub fn platform_placeholder(selected: Option<Platform>) -> &'static str {
    match selected {
        None => "Tempel tautan video di sini...",
        Some(Platform::TikTok) => "Tempel tautan TikTok di sini...",
        Some(Platform::YouTube) => "Tempel tautan YouTube di sini...",
        Some(Platform::Facebook) => "Tempel tautan Facebook di sini...",
        Some(Platform::Instagram) => "Tempel tautan Instagram di sini...",
        Some(Platform::Threads) => "Tempel tautan Threads di sini...",
        Some(Platform::X) => "Tempel tautan X di sini...",
        Some(Platform::Pinterest) => "Tempel tautan Pinterest di sini...",
    }
}

/// Memeriksa apakah satu tugas unduhan cocok dengan filter platform aktif (`None` = semua).
pub fn task_matches_platform_filter(task_platform: Platform, filter: Option<Platform>) -> bool {
    filter.is_none_or(|p| p == task_platform)
}

/// Menggambar ikon rantai tautan di sisi kiri kotak input URL.
fn paint_link_icon(painter: &Painter, rect: Rect, color: Color32) {
    let s = rect.width().min(rect.height());
    let stroke = Stroke::new((s * 0.115).clamp(1.3, 1.8), color);
    let p = |nx: f32, ny: f32| {
        pos2(
            rect.left() + nx * rect.width(),
            rect.top() + ny * rect.height(),
        )
    };
    // Dua lengkungan kapsul miring 45 derajat + penghubung tengah
    let left_loop = vec![
        p(0.46, 0.72),
        p(0.32, 0.86),
        p(0.20, 0.86),
        p(0.14, 0.80),
        p(0.14, 0.68),
        p(0.28, 0.54),
    ];
    let right_loop = vec![
        p(0.54, 0.28),
        p(0.68, 0.14),
        p(0.80, 0.14),
        p(0.86, 0.20),
        p(0.86, 0.32),
        p(0.72, 0.46),
    ];
    painter.add(egui::Shape::Path(egui::epaint::PathShape::line(
        left_loop, stroke,
    )));
    painter.add(egui::Shape::Path(egui::epaint::PathShape::line(
        right_loop, stroke,
    )));
    painter.line_segment([p(0.36, 0.64), p(0.64, 0.36)], stroke);
}

/// Mendekode atlas PNG 7 logo resmi brand (`448x64`) menjadi `ColorImage` premultiplied
/// tajam untuk bilah chip platform Android.
pub fn decode_platform_logos_atlas() -> ColorImage {
    match crate::ui::image_decode::decode_rgba_image(PLATFORM_LOGOS_PNG, None) {
        Ok((w, h, rgba)) => ColorImage::from_rgba_unmultiplied([w as usize, h as usize], &rgba),
        Err(_) => ColorImage::filled([PLATFORM_LOGO_SLOTS, 1], Color32::TRANSPARENT),
    }
}

/// Indeks slot atlas (`0..7`) pada `assets/platform_logos.png` untuk tiap platform.
const fn platform_logo_slot(platform: Platform) -> usize {
    match platform {
        Platform::TikTok => 0,
        Platform::YouTube => 1,
        Platform::Facebook => 2,
        Platform::Instagram => 3,
        Platform::Threads => 4,
        Platform::X => 5,
        Platform::Pinterest => 6,
    }
}

/// Menggambar ikon petir geometris khusus chip `Auto`.
fn paint_auto_bolt_icon(painter: &Painter, rect: Rect, color: Color32) {
    let p = |nx: f32, ny: f32| {
        pos2(
            rect.left() + nx * rect.width(),
            rect.top() + ny * rect.height(),
        )
    };
    let upper = vec![p(0.58, 0.08), p(0.20, 0.54), p(0.52, 0.54)];
    let lower = vec![p(0.48, 0.46), p(0.80, 0.46), p(0.42, 0.92)];
    painter.add(egui::Shape::convex_polygon(upper, color, Stroke::NONE));
    painter.add(egui::Shape::convex_polygon(lower, color, Stroke::NONE));
}

/// Bilah gulir horizontal pemilih platform (`Auto` + 7 logo resmi berwarna asli)
/// dengan target sentuh 44 dp tinggi.
fn show_platform_chip_strip(
    ui: &mut Ui,
    colors: &AndroidColors,
    logos_tex_id: egui::TextureId,
    selected_platform: &mut Option<Platform>,
    live_detected: Option<&ParsedPlatformUrl>,
) {
    let active_display = live_detected
        .map(|d| Some(d.platform))
        .unwrap_or(*selected_platform);

    let mut render_chips = |ui: &mut Ui| {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            for (platform_opt, label) in PLATFORM_CHIPS {
                let is_active = active_display == platform_opt;
                let font = FontId::proportional(13.0);
                let fg = if is_active {
                    colors.chip_active_fg
                } else {
                    colors.chip_fg
                };
                let galley = ui.painter().layout_no_wrap(label.to_string(), font, fg);
                let icon_dim = if platform_opt.is_some() { 16.0 } else { 14.0 };
                let pill_w = 11.0 + icon_dim + 6.0 + galley.size().x + 12.0;

                let (hit_rect, resp) = ui.allocate_exact_size(vec2(pill_w, 44.0), Sense::click());
                if ui.is_rect_visible(hit_rect) {
                    let pill_rect = Rect::from_center_size(hit_rect.center(), vec2(pill_w, 36.0));
                    let fill = if is_active {
                        colors.chip_active_bg
                    } else if resp.is_pointer_button_down_on() {
                        colors.circle_pressed
                    } else if resp.hovered() {
                        Color32::from_rgb(0x21, 0x26, 0x30)
                    } else {
                        colors.chip_bg
                    };
                    let border = if is_active {
                        Stroke::new(1.3_f32, colors.chip_active_border)
                    } else {
                        Stroke::new(1.0_f32, colors.chip_border)
                    };
                    ui.painter().rect(
                        pill_rect,
                        CornerRadius::same(11),
                        fill,
                        border,
                        StrokeKind::Inside,
                    );

                    let icon_rect = Rect::from_center_size(
                        pos2(
                            pill_rect.left() + 11.0 + icon_dim * 0.5,
                            pill_rect.center().y,
                        ),
                        vec2(icon_dim, icon_dim),
                    );
                    match platform_opt {
                        None => paint_auto_bolt_icon(ui.painter(), icon_rect, fg),
                        Some(platform) => {
                            let slot = platform_logo_slot(platform) as f32;
                            let step = 1.0 / PLATFORM_LOGO_SLOTS as f32;
                            let pad_u = 0.0015;
                            let uv = Rect::from_min_max(
                                pos2(slot * step + pad_u, 0.0),
                                pos2((slot + 1.0) * step - pad_u, 1.0),
                            );
                            ui.painter().add(egui::Shape::Rect(
                                RectShape::filled(icon_rect, CornerRadius::ZERO, Color32::WHITE)
                                    .with_texture(logos_tex_id, uv),
                            ));
                        }
                    }

                    let text_pos = pos2(
                        icon_rect.right() + 6.0,
                        pill_rect.center().y - galley.size().y * 0.5,
                    );
                    ui.painter().galley(text_pos, galley.clone(), fg);
                    if is_active {
                        ui.painter()
                            .galley(pos2(text_pos.x + 0.35, text_pos.y), galley, fg);
                    }
                }

                if resp
                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                    .on_hover_text(match platform_opt {
                        None => "Deteksi otomatis semua platform",
                        Some(p) => p.display_name(),
                    })
                    .clicked()
                {
                    *selected_platform = platform_opt;
                }
            }
        });
    };

    // Di desktop lebar, pusatkan seluruh 8 pil resmi dalam 1 baris tanpa gulir horizontal.
    if !cfg!(target_os = "android") && ui.available_width() >= 710.0 {
        let mut total_w = 0.0_f32;
        for (i, (platform_opt, label)) in PLATFORM_CHIPS.iter().enumerate() {
            let g = ui.painter().layout_no_wrap(
                (*label).to_string(),
                FontId::proportional(13.0),
                colors.chip_fg,
            );
            let icon_dim = if platform_opt.is_some() { 16.0 } else { 14.0 };
            total_w += 11.0 + icon_dim + 6.0 + g.size().x + 12.0;
            if i > 0 {
                total_w += 6.0;
            }
        }
        let left_pad = ((ui.available_width() - total_w) * 0.5).max(0.0);
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 0.0;
            if left_pad > 0.5 {
                ui.add_space(left_pad);
            }
            render_chips(ui);
        });
    } else {
        android_smooth_scroll_horizontal(ui, "simpan_android_platform_chips", render_chips);
    }
}

/// Bilah input bawah permanen dengan dua blok terpisah:
/// 1) Baris chip pemilih platform (`Auto`, `TikTok`, `YouTube`, `Facebook`, `Instagram`,
///    `Threads`, `X`, `Pinterest`) mengambang lepas di atas latar doodle.
/// 2) Kapsul kotak input satu baris yang ramping di bawahnya (ikon tautan + input +
///    tombol `Tempel` sejajar di kanan yang langsung menempel & membuka opsi unduhan).
#[allow(clippy::too_many_arguments)]
fn show_persistent_composer(
    ui: &mut Ui,
    colors: &AndroidColors,
    visual: &mut AndroidVisualState,
    url_text: &mut String,
    is_inspecting: bool,
    focus_url_requested: &mut bool,
    live_detected: Option<&ParsedPlatformUrl>,
    prefetch_state: PrefetchBadgeState,
    playlist_preview_count: Option<usize>,
    toolbar_action: &mut ToolbarAction,
) {
    // 1. Bilah chip pemilih platform terpisah mengambang di atas kotak input
    let logos_tex_id = visual.ensure_platform_logos(ui.ctx());
    show_platform_chip_strip(
        ui,
        colors,
        logos_tex_id,
        &mut visual.selected_platform,
        live_detected,
    );

    let input_focused = visual
        .url_input_id
        .is_some_and(|id| ui.ctx().memory(|m| m.has_focus(id)));
    let border_stroke = if input_focused {
        Stroke::new(1.3_f32, colors.composer_border_focus)
    } else {
        Stroke::new(1.0_f32, colors.composer_border)
    };

    // 2. Kapsul composer satu baris ramping di bawah chip platform
    let card_radius = if live_detected.is_some() { 22 } else { 28 };
    Frame::NONE
        .fill(colors.composer_bg)
        .stroke(border_stroke)
        .corner_radius(CornerRadius::same(card_radius))
        .inner_margin(Margin {
            left: 12,
            right: 6,
            top: 6,
            bottom: 6,
        })
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 4.0;

            // Baris tunggal: Ikon tautan + kolom input + tombol bersihkan opsional + tombol Tempel kanan
            let hint_str = platform_placeholder(visual.selected_platform);
            let paste_btn_w = 76.0_f32;
            let clear_reserve = if url_text.is_empty() { 0.0 } else { 50.0 };
            let right_reserve = paste_btn_w + clear_reserve + 6.0;

            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                let (link_rect, _) = ui.allocate_exact_size(vec2(18.0, 44.0), Sense::hover());
                paint_link_icon(
                    ui.painter(),
                    Rect::from_center_size(link_rect.center(), vec2(16.0, 16.0)),
                    colors.placeholder,
                );

                let edit_w = (ui.available_width() - right_reserve).max(96.0);
                let prev_len = url_text.len();
                let resp = ui.add(
                    TextEdit::singleline(url_text)
                        .id_salt("simpan_android_url_input")
                        .font(FontId::proportional(14.5))
                        .text_color(colors.text_primary)
                        .hint_text(RichText::new(hint_str).size(14.5).color(colors.placeholder))
                        .frame(false)
                        .vertical_align(Align::Center)
                        .min_size(vec2(edit_w, 44.0))
                        .desired_width(edit_w),
                );
                visual.url_input_id = Some(resp.id);

                if *focus_url_requested {
                    resp.request_focus();
                    *focus_url_requested = false;
                }

                #[cfg(target_os = "android")]
                if resp.clicked() || resp.gained_focus() {
                    ui.ctx()
                        .data_mut(|d| d.insert_temp(Id::new(ANDROID_REOPEN_IME_KEY), true));
                }

                if resp.changed() {
                    if has_multiple_url_lines(url_text) {
                        let captured = std::mem::take(url_text);
                        *toolbar_action = ToolbarAction::OpenBatchWithText(captured);
                    } else if !is_inspecting
                        && url_text.len() >= prev_len.saturating_add(8)
                        && crate::core::platform::parse_supported_url(url_text).is_some()
                    {
                        // Tautan valid ditempel langsung dari keyboard: buka opsi unduhan otomatis
                        *toolbar_action = ToolbarAction::InspectUrl;
                    }
                }

                if resp.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) && !is_inspecting {
                    *toolbar_action = ToolbarAction::InspectUrl;
                }

                if !url_text.is_empty()
                    && android_circle_button(
                        ui,
                        colors,
                        IconKind::Close,
                        "Bersihkan tautan",
                        false,
                        true,
                        false,
                    )
                    .clicked()
                {
                    *toolbar_action = ToolbarAction::ClearUrl;
                }

                // Tombol Tempel sejajar di sisi kanan (target sentuh 76x44 dp, pil konsentris 38 dp)
                let (paste_hit, paste_resp) = ui.allocate_exact_size(
                    vec2(paste_btn_w, 44.0),
                    if is_inspecting {
                        Sense::hover()
                    } else {
                        Sense::click()
                    },
                );
                if ui.is_rect_visible(paste_hit) {
                    let pill = Rect::from_center_size(paste_hit.center(), vec2(paste_btn_w, 38.0));
                    let fill = if !is_inspecting && paste_resp.is_pointer_button_down_on() {
                        colors.circle_pressed
                    } else if !is_inspecting && paste_resp.hovered() {
                        Color32::from_rgb(0x3D, 0x3C, 0x40)
                    } else {
                        colors.circle_bg
                    };
                    let stroke = if is_inspecting {
                        Stroke::new(1.0_f32, colors.accent_text)
                    } else {
                        Stroke::new(1.0_f32, colors.composer_border)
                    };
                    ui.painter().rect(
                        pill,
                        CornerRadius::same(19),
                        fill,
                        stroke,
                        StrokeKind::Inside,
                    );

                    if is_inspecting {
                        let angle = (ui.ctx().input(|i| i.time) * 5.0) as f32;
                        paint_refresh_icon(
                            ui.painter(),
                            Rect::from_center_size(pill.center(), vec2(17.0, 17.0)),
                            colors.accent_text,
                            angle,
                        );
                        ui.ctx().request_repaint();
                    } else {
                        let galley = ui.painter().layout_no_wrap(
                            "Tempel".to_string(),
                            FontId::proportional(13.5),
                            colors.text_primary,
                        );
                        let tpos = pos2(
                            pill.center().x - galley.size().x * 0.5,
                            pill.center().y - galley.size().y * 0.5,
                        );
                        ui.painter()
                            .galley(tpos, galley.clone(), colors.text_primary);
                        ui.painter().galley(
                            pos2(tpos.x + 0.35, tpos.y),
                            galley,
                            colors.text_primary,
                        );
                    }
                }
                if !is_inspecting
                    && paste_resp
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .on_hover_text("Tempel tautan dari clipboard")
                        .clicked()
                {
                    *toolbar_action = ToolbarAction::PasteClipboard;
                }
            });

            // Baris info platform terdeteksi (muncul saat tautan valid terisi; ketuk untuk buka opsi)
            if let Some(parsed) = live_detected {
                let tap_verb = if cfg!(target_os = "android") {
                    "Ketuk"
                } else {
                    "Klik"
                };
                let status_suffix = match prefetch_state {
                    PrefetchBadgeState::Ready => {
                        if parsed.kind_hint == MediaKind::Playlist {
                            match playlist_preview_count {
                                Some(n) => format!("Playlist ({n} video) · Siap"),
                                None => "Playlist · Siap".to_string(),
                            }
                        } else {
                            format!("Siap instan · {tap_verb} untuk pilih format")
                        }
                    }
                    PrefetchBadgeState::Loading => "Menyiapkan...".to_string(),
                    PrefetchBadgeState::Idle => {
                        if parsed.kind_hint == MediaKind::Playlist {
                            format!("Playlist · {tap_verb} untuk buka")
                        } else if parsed.kind_hint == MediaKind::Carousel {
                            format!("Foto & media publik · {tap_verb} untuk pilih")
                        } else {
                            format!("Media publik · {tap_verb} untuk pilih format")
                        }
                    }
                };
                ui.horizontal(|ui| {
                    ui.add_space(24.0);
                    let status_resp = ui.add(
                        egui::Label::new(
                            RichText::new(format!(
                                "{} · {status_suffix}",
                                parsed.platform.display_name()
                            ))
                            .size(12.5)
                            .strong()
                            .color(colors.accent_text),
                        )
                        .sense(Sense::click()),
                    );
                    if !is_inspecting
                        && status_resp
                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                            .clicked()
                    {
                        *toolbar_action = ToolbarAction::InspectUrl;
                    }
                });
            }
        });
}

/// Banner kesalahan terstruktur dengan ikon + teks kontras tinggi + tombol tutup 44x44 dp.
fn show_android_error_banner(
    ui: &mut Ui,
    colors: &AndroidColors,
    panel_w: f32,
    err_text: &str,
    toolbar_action: &mut ToolbarAction,
) {
    let inner_w = (panel_w - 20.0).max(160.0);
    Frame::NONE
        .fill(colors.card_bg)
        .stroke(Stroke::new(1.2_f32, colors.danger))
        .corner_radius(CornerRadius::same(14))
        .inner_margin(Margin {
            left: 12,
            right: 6,
            top: 8,
            bottom: 8,
        })
        .show(ui, |ui| {
            ui.set_width(inner_w);
            ui.set_max_width(inner_w);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                let (icon_rect, _) = ui.allocate_exact_size(vec2(18.0, 18.0), Sense::hover());
                paint_icon(
                    ui.painter(),
                    icon_rect,
                    IconKind::AlertTriangle,
                    colors.danger,
                );

                let text_w = (inner_w - 18.0 - 44.0 - 18.0).max(100.0);
                ui.allocate_ui_with_layout(
                    vec2(text_w, 0.0),
                    Layout::top_down(Align::LEFT),
                    |ui| {
                        ui.set_width(text_w);
                        ui.set_max_width(text_w);
                        ui.add(
                            egui::Label::new(
                                RichText::new(err_text)
                                    .size(13.0)
                                    .color(colors.text_primary),
                            )
                            .wrap(),
                        );
                    },
                );

                if android_circle_button(
                    ui,
                    colors,
                    IconKind::Close,
                    "Tutup pesan kesalahan",
                    false,
                    true,
                    false,
                )
                .clicked()
                {
                    *toolbar_action = ToolbarAction::DismissError;
                }
            });
        });
}

/// Stage kosong Android: orbit 7 kelopak berputar di tengah layar (1:1 persis `See`,
/// tanpa teks pengganggu di bawahnya, ketuk orbit untuk jeda/lanjut per R-39).
fn show_android_empty_orbit_stage(
    ui: &mut Ui,
    ctx: &Context,
    visual: &mut AndroidVisualState,
    _colors: &AndroidColors,
    is_inspecting: bool,
    modal_blocking_orbit: bool,
) {
    let stage_rect = ui.available_rect_before_wrap();

    // Ketuk area latar belakang kosong untuk menurunkan keyboard lunak (composer tetap terbuka)
    if let Some(input_id) = visual.url_input_id {
        if ctx.memory(|m| m.has_focus(input_id)) {
            let bg_resp = ui.interact(
                stage_rect,
                Id::new("simpan_android_empty_bg_tap"),
                Sense::click(),
            );
            if bg_resp.clicked() {
                ctx.memory_mut(|m| m.surrender_focus(input_id));
            }
        }
    }

    let orbit_center = stage_rect.center();
    let orbit_rect = Rect::from_center_size(orbit_center, vec2(ORBIT_DISPLAY_DP, ORBIT_DISPLAY_DP));

    // Hentikan tick animasi saat modal menutup stage agar hemat baterai & 0% CPU latar
    let tex_id = if modal_blocking_orbit {
        if let Some(existing) = visual.orbit_tex.as_ref() {
            existing.id()
        } else {
            visual.update_and_get_orbit(ctx, is_inspecting).id()
        }
    } else {
        visual.update_and_get_orbit(ctx, is_inspecting).id()
    };

    let full_uv = Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0));
    let tint = if visual.orbit_paused {
        Color32::from_white_alpha(150)
    } else {
        Color32::WHITE
    };
    ui.painter().add(egui::Shape::Rect(
        RectShape::filled(orbit_rect, CornerRadius::ZERO, tint).with_texture(tex_id, full_uv),
    ));

    // Target ketuk pada orbit untuk jeda/lanjut animasi (aksesibilitas gerak > 5 detik, R-39)
    let orbit_resp = ui
        .interact(
            orbit_rect,
            Id::new("simpan_android_orbit_tap"),
            Sense::click(),
        )
        .on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_text(if visual.orbit_paused {
            if cfg!(target_os = "android") {
                "Ketuk untuk melanjutkan animasi"
            } else {
                "Klik untuk melanjutkan animasi"
            }
        } else if cfg!(target_os = "android") {
            "Ketuk untuk menjeda animasi"
        } else {
            "Klik untuk menjeda animasi"
        });
    if orbit_resp.clicked() {
        visual.toggle_orbit_pause();
    }
}

/// Stage daftar kartu unduhan Android yang bersih langsung dari atas tanpa kotak header
/// berulang, dengan filter platform aktif dan gulir kinetik modern.
#[allow(clippy::too_many_arguments)]
fn show_android_downloads_stage(
    ui: &mut Ui,
    colors: &AndroidColors,
    palette: &SimpanPalette,
    tasks: &[DownloadTask],
    selected_platform: &mut Option<Platform>,
    postprocessors: &HashMap<String, String>,
    thumbnails: &mut ThumbnailCache,
    proxy_url: Option<&str>,
    download_dir: &str,
    runtime: &tokio::runtime::Handle,
    top_content_pad: f32,
    row_action: &mut DownloadRowAction,
) {
    ui.spacing_mut().item_spacing.y = 10.0;

    let filtered_tasks: Vec<&DownloadTask> = tasks
        .iter()
        .rev()
        .filter(|t| task_matches_platform_filter(t.request.platform, *selected_platform))
        .collect();

    if filtered_tasks.is_empty() {
        if top_content_pad > 0.0 {
            ui.add_space(top_content_pad);
        }
        if let Some(p) = *selected_platform {
            Frame::NONE
                .fill(colors.card_bg)
                .stroke(Stroke::new(1.0_f32, colors.card_border))
                .corner_radius(CornerRadius::same(14))
                .inner_margin(Margin::symmetric(16, 18))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.vertical_centered(|ui| {
                        ui.spacing_mut().item_spacing.y = 10.0;
                        ui.label(
                            RichText::new(format!("Belum ada unduhan {}", p.display_name()))
                                .size(14.5)
                                .strong()
                                .color(colors.text_primary),
                        );
                        let reset_btn = egui::Button::new(
                            RichText::new("Tampilkan semua (Auto)")
                                .size(13.5)
                                .strong()
                                .color(colors.accent_fg),
                        )
                        .fill(colors.accent)
                        .corner_radius(CornerRadius::same(12))
                        .min_size(vec2(170.0, 44.0));
                        if ui
                            .add(reset_btn)
                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                            .clicked()
                        {
                            *selected_platform = None;
                        }
                    });
                });
        }
        return;
    }

    android_smooth_scroll_vertical(
        ui,
        "simpan_android_downloads_scroll",
        None,
        [false, false],
        None,
        |ui| {
            ui.spacing_mut().item_spacing.y = 10.0;
            if top_content_pad > 0.0 {
                ui.add_space(top_content_pad);
            }
            for task in filtered_tasks {
                let act = show_android_download_card(
                    ui,
                    colors,
                    palette,
                    task,
                    postprocessors.get(&task.id).map(String::as_str),
                    thumbnails,
                    proxy_url,
                    download_dir,
                    runtime,
                );
                if act != DownloadRowAction::None {
                    *row_action = act;
                }
            }
            // Ruang napas bawah agar kartu terakhir tidak pernah tertutup bilah input
            ui.add_space(12.0);
        },
    );
}

/// Menurunkan label ekstensi & resolusi bersih untuk kartu Android.
fn derive_android_badges(task: &DownloadTask) -> (String, Option<String>) {
    let ext = task
        .file_ext
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase)
        .or_else(|| {
            task.output_path
                .as_deref()
                .and_then(|p| Path::new(p).extension())
                .and_then(|e| e.to_str())
                .map(str::to_ascii_lowercase)
        })
        .unwrap_or_else(|| {
            match &task.request.preset {
                DownloadQualityPreset::AudioMp3 => "mp3",
                DownloadQualityPreset::AudioM4a => "m4a",
                DownloadQualityPreset::SubtitleOnly => "srt",
                _ => "mp4",
            }
            .to_string()
        });

    let fmt = task
        .format_display
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .or_else(|| match &task.request.preset {
            DownloadQualityPreset::Best => Some("HD".to_string()),
            DownloadQualityPreset::P1080 => Some("1920x1080".to_string()),
            DownloadQualityPreset::P720 => Some("1280x720".to_string()),
            DownloadQualityPreset::P480 => Some("854x480".to_string()),
            DownloadQualityPreset::AudioMp3 => Some("MP3".to_string()),
            DownloadQualityPreset::AudioM4a => Some("AAC".to_string()),
            DownloadQualityPreset::SubtitleOnly => Some("SRT".to_string()),
            DownloadQualityPreset::Custom(_) => Some("HD".to_string()),
        });

    (ext, fmt)
}

/// Merender 1 kartu unduhan Android yang ringkas (~134 dp), padat informasi, dan bebas melar.
#[allow(clippy::too_many_arguments)]
fn show_android_download_card(
    ui: &mut Ui,
    colors: &AndroidColors,
    _palette: &SimpanPalette,
    task: &DownloadTask,
    postprocessor: Option<&str>,
    thumbnails: &mut ThumbnailCache,
    proxy_url: Option<&str>,
    download_dir: &str,
    runtime: &tokio::runtime::Handle,
) -> DownloadRowAction {
    let mut action = DownloadRowAction::None;

    let is_completed = task.status == DownloadStatus::Completed;
    let is_failed = task.status == DownloadStatus::Failed;
    let is_cancelled = task.status == DownloadStatus::Cancelled;
    let is_terminal = is_completed || is_failed || is_cancelled;
    let is_connecting = task.status == DownloadStatus::Downloading
        && task
            .progress
            .as_ref()
            .is_none_or(|p| p.downloaded_bytes == 0 && p.percent <= 0.0);
    let is_indeterminate = is_connecting
        || matches!(
            task.status,
            DownloadStatus::Queued | DownloadStatus::Inspecting | DownloadStatus::Muxing
        );
    let show_progress = !is_terminal;
    let percent = if is_completed {
        100.0
    } else {
        task.progress
            .as_ref()
            .map(|p| p.percent.clamp(0.0, 100.0))
            .unwrap_or(0.0)
    };

    let is_photo_task = task.file_ext.as_deref().is_some_and(|ext| {
        matches!(
            ext.trim().to_ascii_lowercase().as_str(),
            "jpg" | "jpeg" | "png" | "webp"
        )
    });

    Frame::NONE
        .fill(colors.card_bg)
        .stroke(Stroke::new(1.0_f32, colors.card_border))
        .corner_radius(CornerRadius::same(16))
        .inner_margin(Margin::same(10))
        .show(ui, |ui| {
            let card_w = ui.available_width();
            ui.set_width(card_w);

            let clip = ui.clip_rect();
            let card_top = ui.cursor().top();
            // Hanya muat/promosikan thumbnail kartu yang berada di area pandang (+260 px buffer)
            // agar antrean playlist 45-500 video tidak saling menggusur cache LRU dan berkedip.
            let card_near_viewport =
                card_top + 220.0 >= clip.top() - 260.0 && card_top <= clip.bottom() + 260.0;
            let loaded_tex = task
                .thumbnail_url
                .as_deref()
                .and_then(|url| {
                    if card_near_viewport {
                        thumbnails.get_or_request(url, proxy_url, runtime, ui.ctx())
                    } else {
                        thumbnails.get_cached(url)
                    }
                })
                .map(|h| (h.id(), h.size()));
            let prefer_portrait = task.request.platform == Platform::TikTok || is_photo_task;
            let (base_thumb_w, base_thumb_h) =
                adaptive_thumbnail_size(loaded_tex.map(|(_, sz)| sz), prefer_portrait, true);
            let is_landscape_thumb = loaded_tex.map_or(!prefer_portrait, |(_, [w, h])| {
                (w.max(1) as f32 / h.max(1) as f32) >= 1.22
            });

            // Hitung tinggi teks judul lebih dulu agar thumbnail potret memanjang presisi
            // dari puncak judul hingga dasar baris aksi tanpa menyisakan ruang kosong mati.
            let preliminary_info_w = (card_w - base_thumb_w - 12.0).max(120.0);
            let title = task
                .title
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(&task.request.url);

            let mut title_job = LayoutJob::default();
            title_job.wrap.max_width = preliminary_info_w;
            title_job.wrap.max_rows = 2;
            title_job.wrap.overflow_character = Some('…');
            title_job.append(
                title,
                0.0,
                TextFormat {
                    font_id: FontId::proportional(14.0),
                    color: colors.text_primary,
                    ..Default::default()
                },
            );
            let title_galley = ui.painter().layout_job(title_job);
            let title_h = title_galley.size().y;

            let progress_h = if show_progress { 8.0 } else { 0.0 };
            let right_needed_h = title_h + 3.0 + 16.0 + 5.0 + 22.0 + 6.0 + 44.0 + progress_h;
            let (thumb_w, thumb_h) = if !is_landscape_thumb {
                let target_h = right_needed_h.clamp(112.0, 132.0).round();
                let aspect =
                    loaded_tex.map_or(0.64, |(_, [w, h])| w.max(1) as f32 / h.max(1) as f32);
                let target_w = (target_h * aspect).clamp(66.0, 92.0).round();
                (target_w, target_h)
            } else {
                (base_thumb_w, base_thumb_h)
            };
            let row_h = right_needed_h.max(thumb_h);
            let info_w = (card_w - thumb_w - 12.0).max(120.0);

            // Re-layout judul jika lebar kolom info berubah dari estimasi awal
            let title_galley = if (info_w - preliminary_info_w).abs() > 1.0 {
                let mut job = LayoutJob::default();
                job.wrap.max_width = info_w;
                job.wrap.max_rows = 2;
                job.wrap.overflow_character = Some('…');
                job.append(
                    title,
                    0.0,
                    TextFormat {
                        font_id: FontId::proportional(14.0),
                        color: colors.text_primary,
                        ..Default::default()
                    },
                );
                ui.painter().layout_job(job)
            } else {
                title_galley
            };
            let title_h = title_galley.size().y;

            let size_lbl = format_bytes(
                task.progress
                    .as_ref()
                    .and_then(|p| p.total_bytes.or(Some(p.downloaded_bytes)))
                    .filter(|&b| b > 0),
            );

            ui.horizontal_top(|ui| {
                ui.spacing_mut().item_spacing.x = 12.0;

                // Kolom kiri: Thumbnail memanjang penuh (potret) atau terpusat rapi (lanskap 16:9)
                let (thumb_slot, thumb_resp) =
                    ui.allocate_exact_size(vec2(thumb_w, row_h), Sense::click());
                let thumb_rect = if is_landscape_thumb && thumb_h < row_h {
                    Rect::from_center_size(thumb_slot.center(), vec2(thumb_w, thumb_h))
                } else {
                    Rect::from_min_size(thumb_slot.min, vec2(thumb_w, thumb_h.min(row_h)))
                };

                ui.painter()
                    .rect_filled(thumb_rect, CornerRadius::same(10), colors.badge_bg);

                if let Some((tex_id, tex_size)) = loaded_tex {
                    let uv = cover_uv_rect(tex_size, thumb_rect.width(), thumb_rect.height());
                    ui.painter().add(egui::Shape::Rect(
                        RectShape::filled(thumb_rect, CornerRadius::same(10), Color32::WHITE)
                            .with_texture(tex_id, uv),
                    ));
                } else {
                    let fallback = if is_photo_task {
                        IconKind::Photo
                    } else if task.request.preset == DownloadQualityPreset::SubtitleOnly {
                        IconKind::Subtitles
                    } else if is_audio_preset(&task.request.preset) {
                        IconKind::Music
                    } else {
                        IconKind::Film
                    };
                    paint_icon(
                        ui.painter(),
                        Rect::from_center_size(thumb_rect.center(), vec2(22.0, 22.0)),
                        fallback,
                        colors.text_secondary,
                    );
                }
                ui.painter().rect_stroke(
                    thumb_rect,
                    CornerRadius::same(10),
                    Stroke::new(1.0_f32, Color32::from_white_alpha(18)),
                    StrokeKind::Inside,
                );

                // Pil durasi pojok kanan bawah thumbnail (hanya untuk video/audio berdurasi nyata,
                // bukan untuk foto `.jpg` agar tidak muncul lencana `00:00` palsu)
                if !is_photo_task && task.request.preset != DownloadQualityPreset::SubtitleOnly {
                    if let Some(dur) = task
                        .duration_seconds
                        .filter(|&d| d > 0)
                        .and_then(|d| format_duration(Some(d)))
                    {
                        let dur_galley = ui.painter().layout_no_wrap(
                            dur,
                            FontId::proportional(10.5),
                            Color32::WHITE,
                        );
                        let min_bw = if thumb_w < 70.0 { 34.0 } else { 38.0 };
                        let max_bw = (thumb_rect.width() - 6.0).max(min_bw);
                        let bw = (dur_galley.size().x + 8.0).clamp(min_bw, max_bw);
                        let bh = 18.0;
                        let bx = (thumb_rect.right() - bw - 4.0).max(thumb_rect.left() + 3.0);
                        let brect = Rect::from_min_size(
                            pos2(bx, thumb_rect.bottom() - bh - 4.0),
                            vec2(bw, bh),
                        );
                        ui.painter().rect_filled(
                            brect,
                            CornerRadius::same(4),
                            Color32::from_rgba_unmultiplied(10, 12, 16, 220),
                        );
                        ui.painter().galley(
                            pos2(
                                brect.center().x - dur_galley.size().x * 0.5,
                                brect.center().y - dur_galley.size().y * 0.5,
                            ),
                            dur_galley,
                            Color32::WHITE,
                        );
                    }
                }

                let is_gallery_photo_card = is_photo_task || !task.gallery_items.is_empty();
                let is_subtitle_card = task.request.preset == DownloadQualityPreset::SubtitleOnly
                    || task.file_ext.as_deref().is_some_and(|e| {
                        matches!(e.trim().to_ascii_lowercase().as_str(), "srt" | "vtt")
                    });
                let is_audio_card = is_audio_preset(&task.request.preset)
                    || task.file_ext.as_deref().is_some_and(|e| {
                        matches!(
                            e.trim().to_ascii_lowercase().as_str(),
                            "mp3" | "m4a" | "ogg" | "opus"
                        )
                    });
                let make_gallery_action = || {
                    let mut items = task.gallery_items.clone();
                    if items.is_empty()
                        && (task.output_path.is_some() || task.thumbnail_url.is_some())
                    {
                        items.push(GalleryPhotoItem {
                            local_path: task.output_path.clone(),
                            remote_url: task.thumbnail_url.clone(),
                        });
                    }
                    (!items.is_empty()).then(|| DownloadRowAction::OpenGallery {
                        title: title.to_string(),
                        items,
                        start_index: 0,
                        origin_rect: Some(thumb_rect),
                    })
                };
                let make_video_or_file_action = |path: &str| {
                    if !cfg!(target_os = "android") || is_subtitle_card {
                        DownloadRowAction::OpenFile(path.to_string())
                    } else {
                        DownloadRowAction::OpenVideo {
                            title: title.to_string(),
                            path: path.to_string(),
                            thumbnail_url: task.thumbnail_url.clone(),
                            duration_seconds: task.duration_seconds,
                            is_audio_only: is_audio_card,
                            origin_rect: Some(thumb_rect),
                        }
                    }
                };

                let thumb_clickable =
                    is_gallery_photo_card || (is_completed && task.output_path.is_some());
                let thumb_resp = if thumb_clickable {
                    thumb_resp.on_hover_cursor(egui::CursorIcon::PointingHand)
                } else {
                    thumb_resp
                };
                if thumb_resp.clicked() {
                    if is_gallery_photo_card {
                        if let Some(open_gal) = make_gallery_action() {
                            action = open_gal;
                        }
                    } else if is_completed {
                        if let Some(path) = task.output_path.as_ref() {
                            action = make_video_or_file_action(path);
                        }
                    }
                }

                // Kolom info kanan: Judul, URL, Metadata + Ukuran, lalu baris Status & Aksi di dasar
                ui.allocate_ui_with_layout(
                    vec2(info_w, row_h),
                    Layout::top_down(Align::LEFT),
                    |ui| {
                        ui.set_min_height(row_h);
                        ui.spacing_mut().item_spacing.y = 0.0;

                        let (trect, title_resp) =
                            ui.allocate_exact_size(vec2(info_w, title_h), Sense::click());
                        ui.painter()
                            .galley(trect.min, title_galley.clone(), colors.text_primary);
                        ui.painter().galley(
                            pos2(trect.min.x + 0.3, trect.min.y),
                            title_galley,
                            colors.text_primary,
                        );
                        let title_resp = if thumb_clickable {
                            title_resp.on_hover_cursor(egui::CursorIcon::PointingHand)
                        } else {
                            title_resp
                        };
                        if title_resp.clicked() {
                            if is_gallery_photo_card {
                                if let Some(open_gal) = make_gallery_action() {
                                    action = open_gal;
                                }
                            } else if is_completed {
                                if let Some(path) = task.output_path.as_ref() {
                                    action = make_video_or_file_action(path);
                                }
                            }
                        }

                        ui.add_space(3.0);
                        ui.add(
                            egui::Label::new(
                                RichText::new(&task.request.url)
                                    .size(12.0)
                                    .color(colors.text_secondary),
                            )
                            .truncate(),
                        );

                        ui.add_space(5.0);
                        let (ext_lbl, fmt_lbl) = derive_android_badges(task);
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 6.0;

                            Frame::NONE
                                .fill(colors.badge_bg)
                                .corner_radius(CornerRadius::same(6))
                                .inner_margin(Margin::symmetric(7, 2))
                                .show(ui, |ui| {
                                    ui.label(
                                        RichText::new(&ext_lbl)
                                            .size(11.5)
                                            .strong()
                                            .color(colors.badge_fg),
                                    );
                                });

                            if let Some(ref fmt) = fmt_lbl {
                                Frame::NONE
                                    .fill(colors.badge_bg)
                                    .corner_radius(CornerRadius::same(6))
                                    .inner_margin(Margin::symmetric(7, 2))
                                    .show(ui, |ui| {
                                        ui.label(
                                            RichText::new(fmt)
                                                .size(11.5)
                                                .strong()
                                                .color(colors.badge_fg),
                                        );
                                    });
                            }

                            if let Some(ref sz) = size_lbl {
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(format!("· {sz}"))
                                            .size(12.0)
                                            .color(colors.text_secondary),
                                    )
                                    .truncate(),
                                );
                            }
                        });

                        // Dorong baris status + aksi rata dasar sejajar penuh dengan thumbnail kiri
                        let reserved_bottom = 44.0 + progress_h;
                        let used_top = title_h + 3.0 + 16.0 + 5.0 + 22.0;
                        let flex_gap = (row_h - used_top - reserved_bottom).max(4.0);
                        ui.add_space(flex_gap);

                        ui.allocate_ui_with_layout(
                            vec2(info_w, 44.0),
                            Layout::right_to_left(Align::Center),
                            |ui| {
                                ui.spacing_mut().item_spacing.x = 2.0;

                                // Hapus / Batalkan (44x44 dp)
                                let trash_tip = if is_terminal {
                                    "Hapus dari daftar"
                                } else {
                                    "Batalkan unduhan"
                                };
                                if android_tinted_action_button(
                                    ui,
                                    IconKind::Trash,
                                    colors.danger,
                                    colors.danger_soft,
                                    trash_tip,
                                    true,
                                )
                                .clicked()
                                {
                                    action = if is_terminal {
                                        DownloadRowAction::Remove(task.id.clone())
                                    } else {
                                        DownloadRowAction::Cancel(task.id.clone())
                                    };
                                }

                                // Putar / Selesai / Buka Folder (Desktop) / Lanjutkan / Spinner aktif
                                if is_completed {
                                    if !cfg!(target_os = "android")
                                        && android_tinted_action_button(
                                            ui,
                                            IconKind::FolderOutline,
                                            colors.text_secondary,
                                            colors.circle_bg,
                                            "Tampilkan di folder",
                                            true,
                                        )
                                        .clicked()
                                    {
                                        action = DownloadRowAction::RevealInFolder {
                                            output_path: task.output_path.clone(),
                                            fallback_dir: download_dir.to_string(),
                                        };
                                    }
                                    let can_open =
                                        task.output_path.is_some() || is_gallery_photo_card;
                                    if android_tinted_action_button(
                                        ui,
                                        IconKind::CheckCircle,
                                        colors.success,
                                        colors.success_soft,
                                        if is_gallery_photo_card {
                                            "Selesai · Klik untuk melihat foto"
                                        } else if can_open {
                                            "Selesai · Klik untuk memutar"
                                        } else {
                                            "Selesai diunduh"
                                        },
                                        can_open,
                                    )
                                    .clicked()
                                    {
                                        if is_gallery_photo_card {
                                            if let Some(open_gal) = make_gallery_action() {
                                                action = open_gal;
                                            }
                                        } else if let Some(path) = task.output_path.as_ref() {
                                            action = make_video_or_file_action(path);
                                        }
                                    }
                                } else if is_failed || is_cancelled {
                                    if android_tinted_action_button(
                                        ui,
                                        IconKind::Play,
                                        colors.text_primary,
                                        colors.circle_bg,
                                        "Coba unduh ulang",
                                        true,
                                    )
                                    .clicked()
                                    {
                                        action = DownloadRowAction::Retry(task.id.clone());
                                    }
                                } else {
                                    let (spin_rect, _) =
                                        ui.allocate_exact_size(vec2(40.0, 44.0), Sense::hover());
                                    let angle = (ui.ctx().input(|i| i.time) * 4.5) as f32;
                                    paint_refresh_icon(
                                        ui.painter(),
                                        Rect::from_center_size(
                                            spin_rect.center(),
                                            vec2(17.0, 17.0),
                                        ),
                                        colors.accent_text,
                                        angle,
                                    );
                                    ui.ctx().request_repaint();
                                }

                                // Status sejajar kiri di baris aksi bawah (terpotong rapi tanpa tabrakan)
                                let status_w = ui.available_width().max(48.0);
                                ui.allocate_ui_with_layout(
                                    vec2(status_w, 44.0),
                                    Layout::left_to_right(Align::Center),
                                    |ui| match task.status {
                                        DownloadStatus::Completed => {
                                            ui.label(
                                                RichText::new("Selesai")
                                                    .size(12.5)
                                                    .strong()
                                                    .color(colors.success),
                                            );
                                        }
                                        DownloadStatus::Failed => {
                                            let err = task
                                                .error_message
                                                .as_deref()
                                                .unwrap_or("Unduhan gagal");
                                            ui.add(
                                                egui::Label::new(
                                                    RichText::new(err)
                                                        .size(12.0)
                                                        .strong()
                                                        .color(colors.danger),
                                                )
                                                .truncate(),
                                            );
                                        }
                                        DownloadStatus::Cancelled => {
                                            ui.label(
                                                RichText::new("Dibatalkan")
                                                    .size(12.0)
                                                    .color(colors.text_secondary),
                                            );
                                        }
                                        DownloadStatus::Queued => {
                                            ui.label(
                                                RichText::new("Menunggu...")
                                                    .size(12.0)
                                                    .color(colors.text_secondary),
                                            );
                                        }
                                        DownloadStatus::Inspecting => {
                                            ui.label(
                                                RichText::new("Menyiapkan...")
                                                    .size(12.0)
                                                    .color(colors.text_secondary),
                                            );
                                        }
                                        DownloadStatus::Muxing => {
                                            let lbl = match postprocessor {
                                                Some(pp) => format!("Menggabungkan ({pp})..."),
                                                None => "Menggabungkan...".to_string(),
                                            };
                                            ui.add(
                                                egui::Label::new(
                                                    RichText::new(lbl)
                                                        .size(12.0)
                                                        .strong()
                                                        .color(colors.accent_text),
                                                )
                                                .truncate(),
                                            );
                                        }
                                        DownloadStatus::Downloading => {
                                            if is_connecting {
                                                ui.label(
                                                    RichText::new("Menghubungkan...")
                                                        .size(12.0)
                                                        .strong()
                                                        .color(colors.accent_text),
                                                );
                                            } else {
                                                let spd = format_speed(
                                                    task.progress
                                                        .as_ref()
                                                        .and_then(|p| p.speed_bytes_per_sec),
                                                );
                                                let mut parts = vec![format_percent(Some(percent))];
                                                if let Some(s) = spd {
                                                    parts.push(s);
                                                }
                                                ui.add(
                                                    egui::Label::new(
                                                        RichText::new(parts.join(" · "))
                                                            .size(12.0)
                                                            .color(colors.text_secondary),
                                                    )
                                                    .truncate(),
                                                );
                                            }
                                        }
                                    },
                                );
                            },
                        );

                        if show_progress {
                            ui.add_space(4.0);
                            let (track_rect, _) =
                                ui.allocate_exact_size(vec2(info_w, 4.0), Sense::hover());
                            ui.painter().rect_filled(
                                track_rect,
                                CornerRadius::same(2),
                                colors.progress_track,
                            );
                            if is_indeterminate {
                                let t = (ui.ctx().input(|i| i.time) % 1.35) as f32 / 1.35;
                                let seg_w = track_rect.width() * 0.34;
                                let x0 =
                                    (track_rect.left() - seg_w) + t * (track_rect.width() + seg_w);
                                let fill_rect = Rect::from_min_max(
                                    pos2(x0.max(track_rect.left()), track_rect.top()),
                                    pos2((x0 + seg_w).min(track_rect.right()), track_rect.bottom()),
                                );
                                if fill_rect.width() > 0.5 {
                                    ui.painter().rect_filled(
                                        fill_rect,
                                        CornerRadius::same(2),
                                        colors.accent,
                                    );
                                }
                                ui.ctx().request_repaint();
                            } else {
                                let ratio = (percent as f32 / 100.0).clamp(0.0, 1.0);
                                let fill_w = track_rect.width() * ratio;
                                if fill_w > 0.5 {
                                    ui.painter().rect_filled(
                                        Rect::from_min_size(track_rect.min, vec2(fill_w, 4.0)),
                                        CornerRadius::same(2),
                                        colors.accent,
                                    );
                                }
                            }
                        }
                    },
                );
            });
        });

    action
}

/// Tombol aksi kartu unduhan berukuran sentuh `44x44 dp` dengan umpan balik sentuh jelas.
fn android_tinted_action_button(
    ui: &mut Ui,
    icon: IconKind,
    color: Color32,
    pressed_bg: Color32,
    tooltip: &str,
    enabled: bool,
) -> egui::Response {
    let sense = if enabled {
        Sense::click()
    } else {
        Sense::hover()
    };
    let (rect, resp) = ui.allocate_exact_size(vec2(44.0, 44.0), sense);
    if ui.is_rect_visible(rect) {
        if enabled && (resp.is_pointer_button_down_on() || resp.hovered()) {
            ui.painter().circle_filled(rect.center(), 18.0, pressed_bg);
        }
        let fg = if enabled {
            color
        } else {
            color.gamma_multiply(0.45)
        };
        paint_icon(
            ui.painter(),
            Rect::from_center_size(rect.center(), vec2(18.5, 18.5)),
            icon,
            fg,
        );
    }
    let resp = if enabled {
        resp.on_hover_cursor(egui::CursorIcon::PointingHand)
    } else {
        resp
    };
    resp.on_hover_text(tooltip)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn doodle_wallpaper_decodes_see_zbin_for_dark_and_light_modes() {
        let dark = decode_doodle_wallpaper(ThemeMode::Dark);
        assert_eq!(dark.size, [WALLPAPER_W, WALLPAPER_H]);
        let has_base = dark
            .pixels
            .iter()
            .any(|&p| p == Color32::from_rgb(11, 20, 26));
        let has_doodle = dark.pixels.iter().any(|&p| p.r() > 14);
        assert!(
            has_base,
            "wallpaper gelap harus memiliki warna dasar #0B141A"
        );
        assert!(
            has_doodle,
            "wallpaper gelap harus memiliki garis doodle halus"
        );

        let light = decode_doodle_wallpaper(ThemeMode::Light);
        assert_eq!(light.size, [WALLPAPER_W, WALLPAPER_H]);
        assert!(light.pixels.iter().any(|&p| p.r() < 232));
    }

    #[test]
    fn see_orbit_renders_non_empty_gradient_petals_in_idle_and_busy_modes() {
        let mut buf = vec![Color32::TRANSPARENT; ORBIT_TEX_DIM * ORBIT_TEX_DIM];
        render_orbit_pixels(0.5, false, &mut buf);
        let idle_opaque = buf.iter().filter(|p| p.a() > 200).count();
        assert!(
            idle_opaque > 1500,
            "orbit idle harus merender 7 kelopak jelas"
        );

        render_orbit_pixels(0.5, true, &mut buf);
        let busy_visible = buf.iter().filter(|p| p.a() > 40).count();
        assert!(
            busy_visible > 1500,
            "orbit busy harus merender animasi komet 7 kelopak"
        );
    }

    #[test]
    fn platform_chips_update_placeholder_and_filter_downloads() {
        assert_eq!(platform_placeholder(None), "Tempel tautan video di sini...");
        assert_eq!(
            platform_placeholder(Some(Platform::TikTok)),
            "Tempel tautan TikTok di sini..."
        );
        assert_eq!(
            platform_placeholder(Some(Platform::YouTube)),
            "Tempel tautan YouTube di sini..."
        );
        assert!(task_matches_platform_filter(Platform::YouTube, None));
        assert!(task_matches_platform_filter(
            Platform::YouTube,
            Some(Platform::YouTube)
        ));
        assert!(!task_matches_platform_filter(
            Platform::YouTube,
            Some(Platform::TikTok)
        ));
    }

    #[test]
    fn official_platform_logos_atlas_decodes_all_seven_brand_slots() {
        let atlas = decode_platform_logos_atlas();
        assert_eq!(atlas.size, [448, 64]);
        assert_eq!(atlas.pixels[0].a(), 0, "latar atlas harus transparan");
        for slot in 0..PLATFORM_LOGO_SLOTS {
            let x0 = slot * 64;
            let mut opaque = 0usize;
            for y in 0..64 {
                for x in x0..x0 + 64 {
                    if atlas.pixels[y * 448 + x].a() > 200 {
                        opaque += 1;
                    }
                }
            }
            assert!(
                opaque > 400,
                "slot logo brand #{slot} harus berisi piksel logo yang jelas"
            );
        }
    }

    #[test]
    fn kinetic_scroll_glides_exponentially_and_clamps_to_bounds() {
        let mut offset = 0.0_f32;
        let mut vel = 900.0_f32;
        for _ in 0..90 {
            let (next_o, next_v) = step_kinetic_scroll(offset, vel, 1000.0, 1.0 / 60.0);
            assert!(next_o >= offset);
            assert!(next_v <= vel);
            offset = next_o;
            vel = next_v;
        }
        assert!(offset > 200.0 && offset < 300.0, "offset={offset}");
        assert!(
            vel < 12.0,
            "harus melambat halus hingga berhenti: vel={vel}"
        );

        // Pastikan tepi atas/bawah tertahan rapat tanpa overshoot keluar batas
        let (clamped, v_end) = step_kinetic_scroll(995.0, 800.0, 1000.0, 1.0 / 60.0);
        assert_eq!(clamped, 1000.0);
        assert_eq!(v_end, 0.0);
    }

    #[cfg(not(target_os = "android"))]
    #[test]
    fn desktop_left_click_drag_scrolls_smoothly_with_inertia_and_ignores_right_drag() {
        let ctx = Context::default();
        let layer = LayerId::background();
        let mut state = SmoothScrollState {
            offset: 0.0,
            vel: 0.0,
            max_offset: 2000.0,
            viewport_rect: Rect::from_min_max(pos2(100.0, 50.0), pos2(860.0, 650.0)),
            ..Default::default()
        };

        // 1. Klik kanan + geser di desktop tidak menggeser scroll (hanya klik kiri)
        let mut t = 1.0_f64;
        for (ev, next_t) in [
            (
                egui::Event::PointerButton {
                    pos: pos2(400.0, 400.0),
                    button: egui::PointerButton::Secondary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
                1.016,
            ),
            (egui::Event::PointerMoved(pos2(400.0, 260.0)), 1.032),
            (
                egui::Event::PointerButton {
                    pos: pos2(400.0, 260.0),
                    button: egui::PointerButton::Secondary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                },
                1.048,
            ),
        ] {
            let mut input = egui::RawInput {
                time: Some(t),
                predicted_dt: 1.0 / 60.0,
                screen_rect: Some(Rect::from_min_max(pos2(0.0, 0.0), pos2(1000.0, 700.0))),
                ..Default::default()
            };
            input.events.push(ev);
            let _ = ctx.run(input, |c| {
                update_smooth_scroll_physics(c, layer, &mut state, true, true);
            });
            t = next_t;
        }
        assert_eq!(state.offset, 0.0, "klik kanan tidak boleh menggeser scroll");

        // 2. Klik kiri tahan di area tepi wallpaper (x=20) + geser ke atas -> daftar bergulir turun
        let mut press_in = egui::RawInput {
            time: Some(t),
            predicted_dt: 1.0 / 60.0,
            screen_rect: Some(Rect::from_min_max(pos2(0.0, 0.0), pos2(1000.0, 700.0))),
            ..Default::default()
        };
        press_in
            .events
            .push(egui::Event::PointerMoved(pos2(20.0, 420.0)));
        press_in.events.push(egui::Event::PointerButton {
            pos: pos2(20.0, 420.0),
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: egui::Modifiers::NONE,
        });
        let _ = ctx.run(press_in, |c| {
            update_smooth_scroll_physics(c, layer, &mut state, true, true);
        });
        t += 1.0 / 60.0;

        let mut drag_in = egui::RawInput {
            time: Some(t),
            predicted_dt: 1.0 / 60.0,
            screen_rect: Some(Rect::from_min_max(pos2(0.0, 0.0), pos2(1000.0, 700.0))),
            ..Default::default()
        };
        drag_in
            .events
            .push(egui::Event::PointerMoved(pos2(20.0, 300.0)));
        let drag_out = ctx.run(drag_in, |c| {
            update_smooth_scroll_physics(c, layer, &mut state, true, true);
        });
        assert!(
            state.dragging,
            "seret klik kiri harus mengaktifkan mode drag"
        );
        assert!(
            (state.offset - 180.0).abs() < 1.0,
            "geser 120 px dengan gain 1.5x harus menggulir ~180 px, aktual={}",
            state.offset
        );
        assert_eq!(
            drag_out.platform_output.cursor_icon,
            egui::CursorIcon::Grabbing
        );
        t += 1.0 / 60.0;

        // 3. Lepas klik kiri -> inersia kinetik meluncur maju mulus
        let offset_on_release = state.offset;
        let mut release_in = egui::RawInput {
            time: Some(t),
            predicted_dt: 1.0 / 60.0,
            screen_rect: Some(Rect::from_min_max(pos2(0.0, 0.0), pos2(1000.0, 700.0))),
            ..Default::default()
        };
        release_in.events.push(egui::Event::PointerButton {
            pos: pos2(20.0, 300.0),
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        });
        let _ = ctx.run(release_in, |c| {
            update_smooth_scroll_physics(c, layer, &mut state, true, true);
        });
        assert!(!state.dragging);
        assert!(
            state.offset > offset_on_release && state.vel > 100.0,
            "pelepasan setelah seret cepat harus melanjutkan luncuran inersia"
        );
        t += 1.0 / 60.0;

        // 4. Roda mouse saat meluncur langsung menghentikan inersia agar tidak saling bertabrakan
        let mut wheel_in = egui::RawInput {
            time: Some(t),
            predicted_dt: 1.0 / 60.0,
            screen_rect: Some(Rect::from_min_max(pos2(0.0, 0.0), pos2(1000.0, 700.0))),
            ..Default::default()
        };
        wheel_in.events.push(egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Point,
            delta: vec2(0.0, -40.0),
            modifiers: egui::Modifiers::NONE,
        });
        let _ = ctx.run(wheel_in, |c| {
            update_smooth_scroll_physics(c, layer, &mut state, true, true);
        });
        assert_eq!(state.vel, 0.0, "roda mouse wajib membatalkan inersia sisa");
    }

    #[cfg(not(target_os = "android"))]
    #[test]
    fn desktop_left_click_drag_preserves_button_clicks_and_text_edit_selection() {
        let ctx = Context::default();
        crate::ui::theme::apply_simpan_theme(&ctx, ThemeMode::Dark);
        let screen = Rect::from_min_max(pos2(0.0, 0.0), pos2(800.0, 400.0));
        let mut text = "https://youtube.com/watch?v=test123".to_string();
        let mut t = 1.0_f64;

        let mut step = |events: Vec<egui::Event>| -> (f32, Rect, Rect, bool) {
            let mut input = egui::RawInput {
                time: Some(t),
                predicted_dt: 1.0 / 60.0,
                screen_rect: Some(screen),
                ..Default::default()
            };
            input.events = events;
            let mut cur_offset = 0.0_f32;
            let mut b_rect = Rect::NOTHING;
            let mut e_rect = Rect::NOTHING;
            let mut clicked = false;
            let _ = ctx.run(input, |c| {
                egui::CentralPanel::default().show(c, |ui| {
                    android_smooth_scroll_vertical(
                        ui,
                        "simpan_android_downloads_scroll",
                        None,
                        [false, false],
                        None,
                        |ui| {
                            let b = ui.add_sized(vec2(220.0, 44.0), egui::Button::new("Aksi"));
                            b_rect = b.rect;
                            if b.clicked() {
                                clicked = true;
                            }
                            let e =
                                ui.add_sized(vec2(320.0, 34.0), TextEdit::singleline(&mut text));
                            e_rect = e.rect;
                            for i in 0..30 {
                                ui.add_sized(
                                    vec2(400.0, 40.0),
                                    egui::Label::new(format!("Item unduhan {i}")),
                                );
                            }
                        },
                    );
                    let sid = ui.make_persistent_id("simpan_android_downloads_scroll_smooth_v");
                    cur_offset = c
                        .data(|d| d.get_temp::<SmoothScrollState>(sid))
                        .map(|s| s.offset)
                        .unwrap_or(0.0);
                });
            });
            t += 1.0 / 60.0;
            (cur_offset, b_rect, e_rect, clicked)
        };

        // Frame awal untuk mengisi layout & max_offset
        let _ = step(vec![]);
        let (_, btn_rect, edit_rect, _) = step(vec![]);
        assert!(btn_rect.is_positive() && edit_rect.is_positive());

        // 1. Klik kiri singkat pada tombol -> memicu klik normal, tanpa scroll
        let bc = btn_rect.center();
        let _ = step(vec![
            egui::Event::PointerMoved(bc),
            egui::Event::PointerButton {
                pos: bc,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            },
        ]);
        let (off_after_click, _, _, clicked_once) = step(vec![egui::Event::PointerButton {
            pos: bc,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        }]);
        assert!(clicked_once, "klik singkat tombol harus tetap bekerja");
        assert_eq!(off_after_click, 0.0);

        // 2. Klik kiri + geser di dalam TextEdit -> diserahkan ke TextEdit, daftar tidak bergulir
        let ec = edit_rect.center();
        let _ = step(vec![
            egui::Event::PointerMoved(ec),
            egui::Event::PointerButton {
                pos: ec,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            },
        ]);
        let (off_after_text_drag, _, _, _) = step(vec![egui::Event::PointerMoved(pos2(
            ec.x + 40.0,
            ec.y - 30.0,
        ))]);
        let _ = step(vec![egui::Event::PointerButton {
            pos: pos2(ec.x + 40.0, ec.y - 30.0),
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        }]);
        assert_eq!(
            off_after_text_drag, 0.0,
            "menyeret teks di dalam TextEdit tidak boleh dibajak scroll"
        );

        // 3. Klik kiri tahan di atas tombol + geser jauh ke atas -> daftar bergulir, tombol TIDAK terklik
        let _ = step(vec![
            egui::Event::PointerMoved(bc),
            egui::Event::PointerButton {
                pos: bc,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            },
        ]);
        let (off_during_drag, _, _, _) =
            step(vec![egui::Event::PointerMoved(pos2(bc.x, bc.y - 90.0))]);
        let (_, _, _, clicked_on_drag_release) = step(vec![egui::Event::PointerButton {
            pos: pos2(bc.x, bc.y - 90.0),
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        }]);
        assert!(
            off_during_drag > 100.0,
            "seret klik kiri 90 px harus menggulir daftar secara responsif, aktual={off_during_drag}"
        );
        assert!(
            !clicked_on_drag_release,
            "melepas seret klik kiri tidak boleh memicu klik tombol tak sengaja"
        );
    }
}
