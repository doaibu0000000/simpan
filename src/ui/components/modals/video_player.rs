//! Pemutar video & audio layar penuh bawaan di dalam Simpan (Android native hardware NDK).
//!
//! Dirancang menyatu dengan galeri foto Simpan:
//! - Membuka langsung dari kartu unduhan dengan animasi hero expand/close (210/180 ms) tanpa
//!   popup sistem Android `"Buka dengan..."`.
//! - Memanfaatkan `egui::Mesh` 2-segitiga murni untuk latar hitam `#000000` & kanvas video
//!   sehingga jalur cepat occluder 4-inti tetap mengunci 60 FPS.
//! - Kontrol ultra-bersih bergaya galeri modern yang otomatis tersembunyi saat menonton:
//!   tombol kembali `<`, judul 1 baris, 1 tombol bulat Putar/Jeda/Ulang di tengah, 1 baris
//!   seekbar ramping di bawah, ketuk 2x `-5/+5 dtk`, dan geser turun untuk tutup.

use egui::epaint::{Mesh, RectShape, Vertex};
use egui::{
    pos2, vec2, Align2, Area, Color32, Context, CornerRadius, FontId, Id, Key, Order, Painter,
    Pos2, Rect, Sense, Shape, Stroke, StrokeKind, TextureHandle, TextureId, TextureOptions, Vec2,
};

use crate::core::android_media_player::{NativeMediaPlayer, PlaybackSnapshot};
use crate::ui::thumbnails::{cover_uv_rect, ThumbnailCache};

const OPEN_ANIM_SECS: f32 = 0.21;
const CLOSE_ANIM_SECS: f32 = 0.18;
const CONTROLS_AUTO_HIDE_SECS: f64 = 3.6;
const DOUBLE_TAP_WINDOW_SECS: f64 = 0.28;
const SEEK_STEP_US: i64 = 5_000_000;
const SEEK_FEEDBACK_SECS: f64 = 0.65;
const DISMISS_DISTANCE_DP: f32 = 88.0;
const DISMISS_VELOCITY_DP: f32 = 620.0;

/// Aksi keluar dari pemutar video layar penuh ke `SimpanApp`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VideoPlayerAction {
    None,
    Closed,
    OpenExternalFallback(String),
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum TransitionPhase {
    Opening {
        start_time: Option<f64>,
    },
    Open,
    Closing {
        start_time: Option<f64>,
        from_rect: Rect,
        from_uv: Rect,
        from_backdrop_alpha: f32,
    },
}

/// Memformat posisi atau durasi mikrodetik menjadi label ringkas `MM:SS` atau `H:MM:SS`.
pub fn format_media_clock(us: i64) -> String {
    let total_secs = (us.max(0) / 1_000_000) as u64;
    let hours = total_secs / 3600;
    let mins = (total_secs % 3600) / 60;
    let secs = total_secs % 60;
    if hours > 0 {
        format!("{hours}:{mins:02}:{secs:02}")
    } else {
        format!("{mins:02}:{secs:02}")
    }
}

#[inline]
fn ease_out_cubic(t: f32) -> f32 {
    let inv = 1.0 - t.clamp(0.0, 1.0);
    1.0 - inv * inv * inv
}

#[inline]
fn lerp_rect(a: Rect, b: Rect, t: f32) -> Rect {
    let t = t.clamp(0.0, 1.0);
    Rect::from_min_max(
        pos2(
            a.min.x + (b.min.x - a.min.x) * t,
            a.min.y + (b.min.y - a.min.y) * t,
        ),
        pos2(
            a.max.x + (b.max.x - a.max.x) * t,
            a.max.y + (b.max.y - a.max.y) * t,
        ),
    )
}

/// Menghitung kotak gambar video & UV (mode `fit` utuh rasio asli atau `fill` memenuhi layar).
pub fn compute_video_quad(bounds: Rect, video_size: [usize; 2], fill_screen: bool) -> (Rect, Rect) {
    let vw = video_size[0].max(1) as f32;
    let vh = video_size[1].max(1) as f32;
    if fill_screen {
        let uv = cover_uv_rect(
            video_size,
            bounds.width().max(1.0),
            bounds.height().max(1.0),
        );
        return (bounds, uv);
    }
    let scale = (bounds.width() / vw).min(bounds.height() / vh);
    let draw_size = vec2((vw * scale).max(1.0), (vh * scale).max(1.0));
    let rect = Rect::from_center_size(bounds.center(), draw_size);
    (rect, Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)))
}

/// Menggambar segiempat solid 2-segitiga murni agar fast-path occluder 4-inti aktif.
fn paint_solid_quad(painter: &Painter, rect: Rect, color: Color32) {
    let mut mesh = Mesh::default();
    mesh.add_colored_rect(rect, color);
    painter.add(Shape::mesh(mesh));
}

/// Menggambar gradasi vertikal scrim halus (2 segitiga, 4 warna sudut) agar teks kontrol tetap
/// memenuhi kontras WCAG AA >= 4,5:1 di atas langit putih atau adegan terang.
fn paint_vertical_scrim(painter: &Painter, rect: Rect, top_color: Color32, bottom_color: Color32) {
    let mut mesh = Mesh::default();
    let white_uv = egui::epaint::WHITE_UV;
    mesh.vertices = vec![
        Vertex {
            pos: rect.left_top(),
            uv: white_uv,
            color: top_color,
        },
        Vertex {
            pos: rect.right_top(),
            uv: white_uv,
            color: top_color,
        },
        Vertex {
            pos: rect.right_bottom(),
            uv: white_uv,
            color: bottom_color,
        },
        Vertex {
            pos: rect.left_bottom(),
            uv: white_uv,
            color: bottom_color,
        },
    ];
    mesh.indices = vec![0, 1, 2, 0, 2, 3];
    painter.add(Shape::mesh(mesh));
}

/// Menggambar tekstur video sebagai 2 segitiga murni (tanpa feathering 8-segitiga `RectShape`).
fn paint_textured_quad(painter: &Painter, rect: Rect, tex_id: TextureId, uv: Rect) {
    let mut mesh = Mesh::with_texture(tex_id);
    mesh.add_rect_with_uv(rect, uv, Color32::WHITE);
    painter.add(Shape::mesh(mesh));
}

/// State pemutar video layar penuh di dalam `SimpanApp`.
pub struct VideoPlayerState {
    pub open: bool,
    pub title: String,
    pub source_path: String,
    pub thumbnail_url: Option<String>,
    pub is_audio_only_hint: bool,
    player: Option<NativeMediaPlayer>,
    video_tex: Option<TextureHandle>,
    last_frame_seq: u64,
    origin_rect: Option<Rect>,
    transition: TransitionPhase,
    last_active_rect: Option<Rect>,
    last_active_uv: Rect,
    last_backdrop_alpha: f32,
    controls_visible: bool,
    controls_last_touch: f64,
    scrubbing: bool,
    scrub_target_us: i64,
    last_live_scrub_time: f64,
    dismiss_drag: Vec2,
    dismiss_vel_y: f32,
    dismiss_returning: bool,
    last_frame_time: Option<f64>,
    last_tap_time: Option<f64>,
    last_tap_pos: Option<Pos2>,
    pre_tap_controls_visible: bool,
    seek_feedback: Option<(i32, f64)>,
}

impl Default for VideoPlayerState {
    fn default() -> Self {
        Self::new()
    }
}

impl VideoPlayerState {
    pub fn new() -> Self {
        Self {
            open: false,
            title: String::new(),
            source_path: String::new(),
            thumbnail_url: None,
            is_audio_only_hint: false,
            player: None,
            video_tex: None,
            last_frame_seq: 0,
            origin_rect: None,
            transition: TransitionPhase::Open,
            last_active_rect: None,
            last_active_uv: Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)),
            last_backdrop_alpha: 1.0,
            controls_visible: true,
            controls_last_touch: 0.0,
            scrubbing: false,
            scrub_target_us: 0,
            last_live_scrub_time: 0.0,
            dismiss_drag: Vec2::ZERO,
            dismiss_vel_y: 0.0,
            dismiss_returning: false,
            last_frame_time: None,
            last_tap_time: None,
            last_tap_pos: None,
            pre_tap_controls_visible: true,
            seek_feedback: None,
        }
    }

    /// Membuka berkas video atau audio langsung di pemutar bawaan Simpan.
    #[allow(clippy::too_many_arguments)]
    pub fn open_media(
        &mut self,
        title: String,
        source_path: String,
        thumbnail_url: Option<String>,
        duration_seconds: Option<u64>,
        is_audio_only: bool,
        origin_rect: Option<Rect>,
        ctx: &Context,
    ) {
        self.stop_player_only();
        self.title = title;
        self.source_path = source_path.clone();
        self.thumbnail_url = thumbnail_url;
        self.is_audio_only_hint = is_audio_only;
        self.video_tex = None;
        self.last_frame_seq = 0;
        self.origin_rect = origin_rect;
        self.transition = TransitionPhase::Opening { start_time: None };
        self.last_active_rect = origin_rect;
        self.last_active_uv = Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0));
        self.last_backdrop_alpha = 0.0;
        self.controls_visible = true;
        self.controls_last_touch = ctx.input(|i| i.time);
        self.scrubbing = false;
        self.scrub_target_us = 0;
        self.last_live_scrub_time = 0.0;
        self.dismiss_drag = Vec2::ZERO;
        self.dismiss_vel_y = 0.0;
        self.dismiss_returning = false;
        self.last_frame_time = None;
        self.last_tap_time = None;
        self.last_tap_pos = None;
        self.pre_tap_controls_visible = true;
        self.seek_feedback = None;
        self.player = Some(NativeMediaPlayer::open(
            source_path,
            duration_seconds,
            ctx.clone(),
        ));
        self.open = true;
        ctx.request_repaint();
    }

    /// Menjeda pemutaran saat aplikasi masuk latar belakang (`suspended`).
    pub fn pause_playback(&self) {
        if let Some(ref p) = self.player {
            p.set_playing(false);
        }
    }

    /// Menunjukkan apakah pemutar sedang menjalankan animasi penutupan hero.
    pub fn is_closing(&self) -> bool {
        matches!(self.transition, TransitionPhase::Closing { .. })
    }

    /// Memulai animasi tutup hero yang mulus dan langsung menghentikan suara.
    pub fn begin_close(&mut self) {
        if !self.open {
            return;
        }
        // Hentikan audio & dekoder seketika agar suara tidak tertinggal selama 180 ms animasi tutup
        self.pause_playback();
        if matches!(self.transition, TransitionPhase::Closing { .. }) {
            return;
        }
        if let (Some(from_rect), Some(_)) = (self.last_active_rect, self.origin_rect) {
            self.transition = TransitionPhase::Closing {
                start_time: None,
                from_rect,
                from_uv: self.last_active_uv,
                from_backdrop_alpha: self.last_backdrop_alpha.clamp(0.15, 1.0),
            };
            self.dismiss_drag = Vec2::ZERO;
            self.dismiss_returning = false;
        } else {
            self.close_immediately();
        }
    }

    /// Menutup pemutar seketika dan melepas seluruh thread dekode, AudioTrack, dan tekstur.
    pub fn close_immediately(&mut self) {
        self.stop_player_only();
        self.open = false;
        self.video_tex = None;
        self.last_frame_seq = 0;
        self.origin_rect = None;
        self.transition = TransitionPhase::Open;
        self.dismiss_drag = Vec2::ZERO;
        self.dismiss_returning = false;
        self.scrubbing = false;
        self.seek_feedback = None;
    }

    fn stop_player_only(&mut self) {
        if let Some(mut p) = self.player.take() {
            p.stop();
        }
    }

    /// Mengambil frame video terdekode terbaru dan mengunggahnya ke slot `TextureHandle` tetap.
    fn poll_video_frame(&mut self, ctx: &Context) {
        let Some(frame) = self.player.as_ref().and_then(|p| p.take_latest_frame()) else {
            return;
        };
        if frame.frame_seq <= self.last_frame_seq {
            return;
        }
        self.last_frame_seq = frame.frame_seq;
        let opts = TextureOptions::LINEAR;
        if let Some(handle) = self.video_tex.as_mut() {
            handle.set(frame.image, opts);
        } else {
            self.video_tex = Some(ctx.load_texture("simpan_video_frame", frame.image, opts));
        }
    }
}

/// Merender overlay pemutar video & audio layar penuh di lapisan teratas `egui`.
pub fn show_video_player_modal(
    ctx: &Context,
    state: &mut VideoPlayerState,
    thumbnails: &mut ThumbnailCache,
    proxy_url: Option<&str>,
    runtime: &tokio::runtime::Handle,
) -> VideoPlayerAction {
    if !state.open {
        return VideoPlayerAction::None;
    }

    state.poll_video_frame(ctx);
    let snap: PlaybackSnapshot = state
        .player
        .as_ref()
        .map(NativeMediaPlayer::snapshot)
        .unwrap_or_default();

    let now = ctx.input(|i| i.time);
    let raw_dt = state
        .last_frame_time
        .map(|prev| (now - prev) as f32)
        .unwrap_or(1.0 / 60.0);
    let dt = raw_dt.clamp(0.001, 0.05);
    state.last_frame_time = Some(now);

    let screen = ctx.content_rect();
    #[cfg(target_os = "android")]
    let (safe_top, safe_bottom) = (
        crate::ui::android_ui::android_safe_top(ctx),
        crate::ui::android_ui::android_safe_bottom(ctx),
    );
    #[cfg(not(target_os = "android"))]
    let (safe_top, safe_bottom) = (0.0_f32, 0.0_f32);
    let is_audio_only =
        (snap.ready && !snap.has_video) || (!snap.ready && state.is_audio_only_hint);

    // Pintasan keyboard (R-32): Escape tutup, Space putar/jeda, panah kiri/kanan +-5 dtk, M bisu, L ulang
    let (key_esc, key_space, key_left, key_right, key_m, key_l) = ctx.input(|i| {
        (
            i.key_pressed(Key::Escape),
            i.key_pressed(Key::Space),
            i.key_pressed(Key::ArrowLeft),
            i.key_pressed(Key::ArrowRight),
            i.key_pressed(Key::M),
            i.key_pressed(Key::L),
        )
    });
    if key_esc {
        state.begin_close();
    }
    if key_space {
        if let Some(ref p) = state.player {
            p.toggle_playing();
        }
        state.controls_visible = true;
        state.controls_last_touch = now;
    }
    if key_left {
        if let Some(ref p) = state.player {
            p.seek_relative_us(-SEEK_STEP_US);
        }
        state.seek_feedback = Some((-5, now + SEEK_FEEDBACK_SECS));
    }
    if key_right {
        if let Some(ref p) = state.player {
            p.seek_relative_us(SEEK_STEP_US);
        }
        state.seek_feedback = Some((5, now + SEEK_FEEDBACK_SECS));
    }
    if key_m {
        if let Some(ref p) = state.player {
            p.set_muted(!snap.muted);
        }
        state.controls_visible = true;
        state.controls_last_touch = now;
    }
    if key_l {
        if let Some(ref p) = state.player {
            p.set_looping(!snap.looping);
        }
        state.controls_visible = true;
        state.controls_last_touch = now;
    }

    // Auto-hide kontrol setelah 3,2 detik ketika video aktif berputar
    let keep_controls_pinned =
        !snap.playing || snap.ended || state.scrubbing || is_audio_only || snap.error.is_some();
    if keep_controls_pinned {
        state.controls_visible = true;
        state.controls_last_touch = now;
    } else if state.controls_visible && (now - state.controls_last_touch) >= CONTROLS_AUTO_HIDE_SECS
    {
        state.controls_visible = false;
    }

    // Kembalikan drag swipe-down secara halus jika pengguna batal menutup
    if state.dismiss_returning {
        let decay = (-18.0 * dt).exp();
        state.dismiss_drag *= decay;
        if state.dismiss_drag.length() < 0.75 {
            state.dismiss_drag = Vec2::ZERO;
            state.dismiss_returning = false;
        } else {
            ctx.request_repaint();
        }
    }

    // Evaluasi animasi buka / tutup hero
    let mut open_t = 1.0_f32;
    let mut closing_state: Option<(f32, Rect, Rect, f32)> = None;
    let mut finished_closing = false;

    match state.transition {
        TransitionPhase::Opening { ref mut start_time } => {
            let st = *start_time.get_or_insert(now);
            let linear = ((now - st) as f32 / OPEN_ANIM_SECS).clamp(0.0, 1.0);
            open_t = ease_out_cubic(linear);
            if linear >= 1.0 {
                state.transition = TransitionPhase::Open;
            } else {
                ctx.request_repaint();
            }
        }
        TransitionPhase::Open => {}
        TransitionPhase::Closing {
            ref mut start_time,
            from_rect,
            from_uv,
            from_backdrop_alpha,
        } => {
            let st = *start_time.get_or_insert(now);
            let linear = ((now - st) as f32 / CLOSE_ANIM_SECS).clamp(0.0, 1.0);
            let eased = ease_out_cubic(linear);
            closing_state = Some((eased, from_rect, from_uv, from_backdrop_alpha));
            if linear >= 1.0 {
                finished_closing = true;
            } else {
                ctx.request_repaint();
            }
        }
    }

    if finished_closing {
        state.close_immediately();
        return VideoPlayerAction::Closed;
    }

    // Hitung transparansi latar & transformasi swipe-down
    let dismiss_frac = (state.dismiss_drag.y.max(0.0) / (screen.height() * 0.42)).clamp(0.0, 1.0);
    let backdrop_alpha = if let Some((ct, _, _, from_a)) = closing_state {
        from_a * (1.0 - ct)
    } else if state.origin_rect.is_some() && open_t < 1.0 {
        open_t * (1.0 - dismiss_frac * 0.82)
    } else {
        1.0 - dismiss_frac * 0.82
    };
    state.last_backdrop_alpha = backdrop_alpha;

    let poster_tex: Option<(TextureId, [usize; 2])> = state
        .thumbnail_url
        .as_deref()
        .and_then(|u| thumbnails.get_or_request(u, proxy_url, runtime, ctx))
        .map(|h| (h.id(), h.size()));
    let active_tex: Option<(TextureId, [usize; 2])> = state
        .video_tex
        .as_ref()
        .map(|h| (h.id(), h.size()))
        .or(poster_tex);

    let mut action = VideoPlayerAction::None;

    Area::new(Id::new("simpan_fullscreen_video_player"))
        .order(Order::Tooltip)
        .fixed_pos(screen.min)
        .interactable(true)
        .show(ctx, |ui| {
            ui.set_min_size(screen.size());
            ui.set_max_size(screen.size());

            // 1. Latar hitam pekat 2-segitiga murni (fast-path occluder 4-inti)
            let bg_alpha = (backdrop_alpha.clamp(0.0, 1.0) * 255.0).round() as u8;
            paint_solid_quad(ui.painter(), screen, Color32::from_black_alpha(bg_alpha));

            // 2. Zona gestur kanvas video (bukan bilah atas & seekbar bawah)
            let top_bar_h = safe_top + 56.0;
            let bottom_bar_h = safe_bottom + 66.0;
            let gesture_rect = Rect::from_min_max(
                pos2(screen.left(), screen.top() + top_bar_h),
                pos2(
                    screen.right(),
                    (screen.bottom() - bottom_bar_h).max(screen.top() + top_bar_h + 60.0),
                ),
            );

            let stage_resp = if closing_state.is_none() && snap.error.is_none() {
                Some(ui.interact(
                    screen,
                    Id::new("simpan_video_stage_gestures"),
                    Sense::click_and_drag(),
                ))
            } else {
                None
            };

            // 3. Render video (atau kartu poster audio-only / kartu galat R-27)
            if let Some(ref err_msg) = snap.error {
                let card_w = (screen.width() - 48.0).clamp(240.0, 360.0);
                let card_h = 188.0;
                let card_rect = Rect::from_center_size(screen.center(), vec2(card_w, card_h));
                ui.painter().rect(
                    card_rect,
                    CornerRadius::same(18),
                    Color32::from_rgb(0x16, 0x1A, 0x22),
                    Stroke::new(1.0_f32, Color32::from_rgb(0x2E, 0x35, 0x44)),
                    StrokeKind::Inside,
                );
                ui.painter().text(
                    pos2(card_rect.center().x, card_rect.top() + 34.0),
                    Align2::CENTER_CENTER,
                    "Video tidak dapat diputar",
                    FontId::proportional(16.0),
                    Color32::WHITE,
                );
                let mut err_job = egui::text::LayoutJob::default();
                err_job.wrap.max_width = card_w - 36.0;
                err_job.wrap.max_rows = 3;
                err_job.wrap.overflow_character = Some('…');
                err_job.halign = egui::Align::Center;
                err_job.append(
                    err_msg,
                    0.0,
                    egui::text::TextFormat {
                        font_id: FontId::proportional(13.0),
                        color: Color32::from_rgb(0xB8, 0xC0, 0xCC),
                        ..Default::default()
                    },
                );
                let err_galley = ui.painter().layout_job(err_job);
                ui.painter().galley(
                    pos2(
                        card_rect.center().x - err_galley.size().x * 0.5,
                        card_rect.top() + 58.0,
                    ),
                    err_galley,
                    Color32::from_rgb(0xB8, 0xC0, 0xCC),
                );

                // Dua tombol aksi nyata: Buka di aplikasi lain & Tutup (tinggi 44 dp)
                let btn_y = card_rect.bottom() - 58.0;
                let gap = 10.0;
                let btn_w = (card_w - 36.0 - gap) * 0.5;
                let ext_rect =
                    Rect::from_min_size(pos2(card_rect.left() + 18.0, btn_y), vec2(btn_w, 44.0));
                let close_rect =
                    Rect::from_min_size(pos2(ext_rect.right() + gap, btn_y), vec2(btn_w, 44.0));

                let ext_resp =
                    ui.interact(ext_rect, Id::new("simpan_video_err_ext"), Sense::click());
                ui.painter().rect_filled(
                    ext_rect,
                    CornerRadius::same(12),
                    if ext_resp.is_pointer_button_down_on() {
                        Color32::from_rgb(0x00, 0xA5, 0xB0)
                    } else {
                        Color32::from_rgb(0x00, 0xC1, 0xCD)
                    },
                );
                ui.painter().text(
                    ext_rect.center(),
                    Align2::CENTER_CENTER,
                    "Aplikasi lain",
                    FontId::proportional(13.5),
                    Color32::from_rgb(0x07, 0x15, 0x18),
                );
                if ext_resp.clicked() {
                    let uri = state.source_path.clone();
                    state.close_immediately();
                    action = VideoPlayerAction::OpenExternalFallback(uri);
                }

                let cls_resp = ui.interact(
                    close_rect,
                    Id::new("simpan_video_err_close"),
                    Sense::click(),
                );
                ui.painter().rect(
                    close_rect,
                    CornerRadius::same(12),
                    if cls_resp.is_pointer_button_down_on() {
                        Color32::from_rgb(0x30, 0x36, 0x44)
                    } else {
                        Color32::from_rgb(0x23, 0x28, 0x33)
                    },
                    Stroke::new(1.0_f32, Color32::from_rgb(0x3B, 0x43, 0x54)),
                    StrokeKind::Inside,
                );
                ui.painter().text(
                    close_rect.center(),
                    Align2::CENTER_CENTER,
                    "Tutup",
                    FontId::proportional(13.5),
                    Color32::WHITE,
                );
                if cls_resp.clicked() {
                    state.close_immediately();
                    action = VideoPlayerAction::Closed;
                }
            } else if is_audio_only {
                // Tampilan pemutar audio murni yang bersih dan terpusat
                let art_dim = (screen.width() * 0.56).clamp(180.0, 240.0);
                let art_center = pos2(
                    screen.center().x,
                    screen.center().y - 36.0 + state.dismiss_drag.y,
                );
                let art_rect = Rect::from_center_size(art_center, vec2(art_dim, art_dim));
                state.last_active_rect = Some(art_rect);

                ui.painter().rect_filled(
                    art_rect,
                    CornerRadius::same(20),
                    Color32::from_rgb(0x18, 0x1D, 0x26),
                );
                if let Some((tex_id, tex_size)) = poster_tex {
                    let uv = cover_uv_rect(tex_size, art_rect.width(), art_rect.height());
                    ui.painter().add(Shape::Rect(
                        RectShape::filled(art_rect, CornerRadius::same(20), Color32::WHITE)
                            .with_texture(tex_id, uv),
                    ));
                } else {
                    paint_music_note_icon(
                        ui.painter(),
                        Rect::from_center_size(art_rect.center(), vec2(56.0, 56.0)),
                        Color32::from_rgb(0x00, 0xC1, 0xCD),
                    );
                }
                ui.painter().rect_stroke(
                    art_rect,
                    CornerRadius::same(20),
                    Stroke::new(1.0_f32, Color32::from_white_alpha(28)),
                    StrokeKind::Inside,
                );

                ui.painter().text(
                    pos2(screen.center().x, art_rect.bottom() + 26.0),
                    Align2::CENTER_CENTER,
                    "Audio lokal",
                    FontId::proportional(13.0),
                    Color32::from_rgb(0x94, 0xA3, 0xB8),
                );
            } else if let Some((tex_id, tex_size)) = active_tex {
                let (base_rect, base_uv) = compute_video_quad(screen, tex_size, false);
                let (draw_rect, draw_uv) = if let Some((ct, from_rect, from_uv, _)) = closing_state
                {
                    if let Some(origin) = state.origin_rect {
                        let target_uv = cover_uv_rect(tex_size, origin.width(), origin.height());
                        (
                            lerp_rect(from_rect, origin, ct),
                            lerp_rect(from_uv, target_uv, ct),
                        )
                    } else {
                        (from_rect, from_uv)
                    }
                } else if let Some(origin) = state.origin_rect.filter(|_| open_t < 1.0) {
                    let start_uv = cover_uv_rect(tex_size, origin.width(), origin.height());
                    (
                        lerp_rect(origin, base_rect, open_t),
                        lerp_rect(start_uv, base_uv, open_t),
                    )
                } else {
                    let scale = 1.0 - dismiss_frac * 0.24;
                    let sz = base_rect.size() * scale;
                    let center = base_rect.center() + state.dismiss_drag;
                    (Rect::from_center_size(center, sz), base_uv)
                };

                state.last_active_rect = Some(draw_rect);
                state.last_active_uv = draw_uv;
                paint_textured_quad(ui.painter(), draw_rect, tex_id, draw_uv);
            } else {
                // Indikator singkat saat frame pertama sedang didekode tanpa thumbnail cache
                let center = screen.center();
                let angle = (now * 5.2) as f32;
                crate::ui::icons::paint_refresh_icon(
                    ui.painter(),
                    Rect::from_center_size(center, vec2(28.0, 28.0)),
                    Color32::from_rgb(0x00, 0xC1, 0xCD),
                    angle,
                );
                ctx.request_repaint();
            }

            // 4. Lencana umpan balik lompat cepat `-5 dtk` / `+5 dtk`
            if let Some((delta_s, until)) = state.seek_feedback {
                if now < until {
                    let fade = ((until - now) as f32 / 0.22).clamp(0.0, 1.0);
                    let x = if delta_s < 0 {
                        screen.left() + screen.width() * 0.24
                    } else {
                        screen.left() + screen.width() * 0.76
                    };
                    let badge_rect =
                        Rect::from_center_size(pos2(x, screen.center().y), vec2(78.0, 38.0));
                    ui.painter().rect_filled(
                        badge_rect,
                        CornerRadius::same(19),
                        Color32::from_rgba_unmultiplied(14, 18, 26, (210.0 * fade) as u8),
                    );
                    let lbl = if delta_s < 0 { "-5 dtk" } else { "+5 dtk" };
                    ui.painter().text(
                        badge_rect.center(),
                        Align2::CENTER_CENTER,
                        lbl,
                        FontId::proportional(13.5),
                        Color32::from_rgba_unmultiplied(255, 255, 255, (255.0 * fade) as u8),
                    );
                    ctx.request_repaint();
                } else {
                    state.seek_feedback = None;
                }
            }

            // 5. Overlay kontrol (Bilah atas, tombol tengah, bilah bawah) saat terlihat & tidak sedang tutup
            let show_chrome = state.controls_visible
                && closing_state.is_none()
                && dismiss_frac < 0.08
                && snap.error.is_none()
                && open_t > 0.75;

            let mut chrome_consumed_pointer = false;

            if show_chrome {
                // --- BILAH ATAS: Scrim + Tombol `<` Kembali + Judul 1 baris ---
                let top_rect = Rect::from_min_max(
                    screen.min,
                    pos2(screen.right(), screen.top() + top_bar_h + 16.0),
                );
                paint_vertical_scrim(
                    ui.painter(),
                    top_rect,
                    Color32::from_black_alpha(205),
                    Color32::from_black_alpha(0),
                );

                let bar_cy = screen.top() + safe_top + 28.0;
                let back_rect =
                    Rect::from_center_size(pos2(screen.left() + 28.0, bar_cy), vec2(44.0, 44.0));
                let back_resp =
                    ui.interact(back_rect, Id::new("simpan_video_back_btn"), Sense::click());
                if back_resp.is_pointer_button_down_on() {
                    ui.painter().circle_filled(
                        back_rect.center(),
                        20.0,
                        Color32::from_white_alpha(32),
                    );
                }
                paint_chevron_left(
                    ui.painter(),
                    Rect::from_center_size(back_rect.center(), vec2(20.0, 20.0)),
                    Color32::WHITE,
                );
                if back_resp.clicked() {
                    chrome_consumed_pointer = true;
                    state.begin_close();
                    ctx.request_repaint();
                }

                let title_left = back_rect.right() + 6.0;
                let title_w = (screen.right() - title_left - 16.0).max(80.0);
                let mut title_job = egui::text::LayoutJob::default();
                title_job.wrap.max_width = title_w;
                title_job.wrap.max_rows = 1;
                title_job.wrap.overflow_character = Some('…');
                title_job.append(
                    &state.title,
                    0.0,
                    egui::text::TextFormat {
                        font_id: FontId::proportional(15.5),
                        color: Color32::WHITE,
                        ..Default::default()
                    },
                );
                let title_galley = ui.painter().layout_job(title_job);
                ui.painter().galley(
                    pos2(title_left, bar_cy - title_galley.size().y * 0.5),
                    title_galley,
                    Color32::WHITE,
                );

                // --- TOMBOL PUTAR / JEDA / ULANG TUNGGAL DI TENGAH ---
                // Pada video tampil tepat di tengah layar; pada audio murni di bawah sampul audio.
                let play_center = if is_audio_only {
                    let art_dim = (screen.width() * 0.56).clamp(180.0, 240.0);
                    let art_bottom =
                        screen.center().y - 36.0 + state.dismiss_drag.y + art_dim * 0.5;
                    let seek_y = screen.bottom() - safe_bottom - 30.0;
                    let y = ((art_bottom + 42.0 + seek_y - 32.0) * 0.5)
                        .clamp(art_bottom + 64.0, seek_y - 56.0);
                    pos2(screen.center().x, y)
                } else {
                    screen.center()
                };
                let center_btn_rect = Rect::from_center_size(play_center, vec2(60.0, 60.0));
                let center_resp = ui.interact(
                    center_btn_rect,
                    Id::new("simpan_video_center_play"),
                    Sense::click(),
                );
                let circle_fill = if center_resp.is_pointer_button_down_on() {
                    Color32::from_rgba_unmultiplied(28, 34, 46, 224)
                } else {
                    Color32::from_rgba_unmultiplied(14, 18, 26, 178)
                };
                ui.painter().circle(
                    center_btn_rect.center(),
                    29.0,
                    circle_fill,
                    Stroke::new(1.0_f32, Color32::from_white_alpha(48)),
                );
                let icon_rect = Rect::from_center_size(center_btn_rect.center(), vec2(26.0, 26.0));
                if snap.ended {
                    paint_replay_icon(ui.painter(), icon_rect, Color32::WHITE);
                } else if snap.playing {
                    paint_pause_icon(ui.painter(), icon_rect, Color32::WHITE);
                } else {
                    paint_play_icon(ui.painter(), icon_rect, Color32::WHITE);
                }
                if center_resp.clicked() {
                    chrome_consumed_pointer = true;
                    if let Some(ref p) = state.player {
                        p.toggle_playing();
                    }
                    state.controls_last_touch = now;
                    ctx.request_repaint();
                }

                // --- BILAH BAWAH RINGKAS: Scrim halus + 1 baris Seekbar ---
                let bottom_rect = Rect::from_min_max(
                    pos2(screen.left(), screen.bottom() - bottom_bar_h - 18.0),
                    screen.max,
                );
                paint_vertical_scrim(
                    ui.painter(),
                    bottom_rect,
                    Color32::from_black_alpha(0),
                    Color32::from_black_alpha(215),
                );

                let pad_x = 16.0;
                let seek_cy = screen.bottom() - safe_bottom - 30.0;

                // Satu baris bersih: Waktu kiri + Seekbar cyan + Waktu kanan
                let dur_us = snap.duration_us.max(1);
                let display_pos_us = if state.scrubbing {
                    state.scrub_target_us
                } else {
                    snap.position_us
                };
                let frac = (display_pos_us as f64 / dur_us as f64).clamp(0.0, 1.0) as f32;

                let left_time = format_media_clock(display_pos_us);
                let right_time = format_media_clock(snap.duration_us);
                let time_w = 46.0;

                ui.painter().text(
                    pos2(screen.left() + pad_x, seek_cy),
                    Align2::LEFT_CENTER,
                    &left_time,
                    FontId::proportional(12.5),
                    Color32::WHITE,
                );
                ui.painter().text(
                    pos2(screen.right() - pad_x, seek_cy),
                    Align2::RIGHT_CENTER,
                    &right_time,
                    FontId::proportional(12.5),
                    Color32::from_rgb(0xCB, 0xD5, 0xE1),
                );

                let track_left = screen.left() + pad_x + time_w + 8.0;
                let track_right = (screen.right() - pad_x - time_w - 8.0).max(track_left + 40.0);
                let track_hit = Rect::from_min_max(
                    pos2(track_left - 8.0, seek_cy - 22.0),
                    pos2(track_right + 8.0, seek_cy + 22.0),
                );
                let seek_resp = ui.interact(
                    track_hit,
                    Id::new("simpan_video_seekbar"),
                    Sense::click_and_drag(),
                );

                if seek_resp.is_pointer_button_down_on() || seek_resp.dragged() {
                    chrome_consumed_pointer = true;
                    state.controls_last_touch = now;
                    if let Some(pos) = ctx.pointer_interact_pos() {
                        let t = ((pos.x - track_left) / (track_right - track_left)).clamp(0.0, 1.0);
                        let target = (t as f64 * dur_us as f64).round() as i64;
                        state.scrubbing = true;
                        state.scrub_target_us = target;
                        if now - state.last_live_scrub_time >= 0.08 {
                            state.last_live_scrub_time = now;
                            if let Some(ref p) = state.player {
                                p.seek_to_us(target);
                            }
                        }
                    }
                } else if state.scrubbing {
                    chrome_consumed_pointer = true;
                    let target = state.scrub_target_us;
                    state.scrubbing = false;
                    state.controls_last_touch = now;
                    if let Some(ref p) = state.player {
                        p.seek_to_us(target);
                    }
                } else if seek_resp.clicked() {
                    chrome_consumed_pointer = true;
                    if let Some(pos) = seek_resp.interact_pointer_pos() {
                        let t = ((pos.x - track_left) / (track_right - track_left)).clamp(0.0, 1.0);
                        let target = (t as f64 * dur_us as f64).round() as i64;
                        if let Some(ref p) = state.player {
                            p.seek_to_us(target);
                        }
                        state.controls_last_touch = now;
                    }
                }

                let track_h = if state.scrubbing { 5.0 } else { 3.5 };
                let track_bg = Rect::from_min_max(
                    pos2(track_left, seek_cy - track_h * 0.5),
                    pos2(track_right, seek_cy + track_h * 0.5),
                );
                let fill_x = track_left + (track_right - track_left) * frac;
                let track_fg = Rect::from_min_max(
                    pos2(track_left, seek_cy - track_h * 0.5),
                    pos2(fill_x, seek_cy + track_h * 0.5),
                );
                ui.painter().rect_filled(
                    track_bg,
                    CornerRadius::same(3),
                    Color32::from_white_alpha(68),
                );
                ui.painter().rect_filled(
                    track_fg,
                    CornerRadius::same(3),
                    Color32::from_rgb(0x00, 0xC1, 0xCD),
                );
                let knob_r = if state.scrubbing { 8.0 } else { 6.0 };
                ui.painter()
                    .circle_filled(pos2(fill_x, seek_cy), knob_r, Color32::WHITE);
            }

            // 6. Proses gestur kanvas (ketuk 1x tampil/sembunyi, ketuk 2x +-5 dtk, geser turun tutup)
            let press_in_chrome = show_chrome
                && ctx.input(|i| i.pointer.press_origin()).is_some_and(|p| {
                    p.y <= screen.top() + top_bar_h || p.y >= screen.bottom() - bottom_bar_h
                });
            if let Some(resp) = stage_resp {
                if !chrome_consumed_pointer && !state.scrubbing && !press_in_chrome {
                    if resp.dragged() {
                        let d = resp.drag_delta();
                        if d.y > 0.0 || state.dismiss_drag.y > 0.0 {
                            state.dismiss_returning = false;
                            state.dismiss_drag.x =
                                (state.dismiss_drag.x + d.x * 0.25).clamp(-60.0, 60.0);
                            state.dismiss_drag.y = (state.dismiss_drag.y + d.y).max(0.0);
                            state.dismiss_vel_y = d.y / dt;
                            ctx.request_repaint();
                        }
                    } else if resp.drag_stopped() && state.dismiss_drag.y > 0.0 {
                        if state.dismiss_drag.y >= DISMISS_DISTANCE_DP
                            || state.dismiss_vel_y >= DISMISS_VELOCITY_DP
                        {
                            state.begin_close();
                        } else {
                            state.dismiss_returning = true;
                            ctx.request_repaint();
                        }
                    } else if resp.clicked() {
                        if let Some(pos) = resp.interact_pointer_pos() {
                            let in_gesture_zone = !show_chrome || gesture_rect.contains(pos);
                            if in_gesture_zone {
                                let is_double_tap = state.last_tap_time.is_some_and(|t| {
                                    (now - t) <= DOUBLE_TAP_WINDOW_SECS
                                        && state
                                            .last_tap_pos
                                            .is_some_and(|p| p.distance(pos) <= 56.0)
                                });
                                let rel_x = ((pos.x - screen.left()) / screen.width().max(1.0))
                                    .clamp(0.0, 1.0);
                                if is_double_tap && (rel_x <= 0.35 || rel_x >= 0.65) {
                                    let delta_s = if rel_x <= 0.35 { -5 } else { 5 };
                                    if let Some(ref p) = state.player {
                                        p.seek_relative_us(delta_s as i64 * 1_000_000);
                                    }
                                    state.seek_feedback = Some((delta_s, now + SEEK_FEEDBACK_SECS));
                                    state.controls_visible = state.pre_tap_controls_visible;
                                    state.last_tap_time = None;
                                    state.last_tap_pos = None;
                                } else {
                                    state.pre_tap_controls_visible = state.controls_visible;
                                    state.controls_visible = !state.controls_visible;
                                    state.controls_last_touch = now;
                                    state.last_tap_time = Some(now);
                                    state.last_tap_pos = Some(pos);
                                }
                            }
                        }
                    }
                }
            }
        });

    // Jaga seekbar & jam waktu tetap mutakhir saat video/audio sedang berputar
    if snap.playing && !snap.ended {
        if is_audio_only {
            ctx.request_repaint_after(std::time::Duration::from_millis(120));
        } else if state.controls_visible {
            ctx.request_repaint_after(std::time::Duration::from_millis(100));
        } else {
            ctx.request_repaint_after(std::time::Duration::from_millis(250));
        }
    }

    action
}

// ---------------------------------------------------------------------------
// Ikon vektor khusus pemutar media (tajam, ringan, tanpa ketergantungan font)
// ---------------------------------------------------------------------------

fn paint_chevron_left(painter: &Painter, rect: Rect, color: Color32) {
    let stroke = Stroke::new(2.2_f32, color);
    let p = |nx: f32, ny: f32| {
        pos2(
            rect.left() + nx * rect.width(),
            rect.top() + ny * rect.height(),
        )
    };
    painter.line_segment([p(0.65, 0.16), p(0.32, 0.50)], stroke);
    painter.line_segment([p(0.32, 0.50), p(0.65, 0.84)], stroke);
}

fn paint_play_icon(painter: &Painter, rect: Rect, color: Color32) {
    let p = |nx: f32, ny: f32| {
        pos2(
            rect.left() + nx * rect.width(),
            rect.top() + ny * rect.height(),
        )
    };
    painter.add(Shape::convex_polygon(
        vec![p(0.28, 0.16), p(0.84, 0.50), p(0.28, 0.84)],
        color,
        Stroke::NONE,
    ));
}

fn paint_pause_icon(painter: &Painter, rect: Rect, color: Color32) {
    let w = rect.width() * 0.22;
    let h = rect.height() * 0.66;
    let left_bar = Rect::from_center_size(
        pos2(rect.left() + rect.width() * 0.34, rect.center().y),
        vec2(w, h),
    );
    let right_bar = Rect::from_center_size(
        pos2(rect.left() + rect.width() * 0.66, rect.center().y),
        vec2(w, h),
    );
    painter.rect_filled(left_bar, CornerRadius::same(2), color);
    painter.rect_filled(right_bar, CornerRadius::same(2), color);
}

fn paint_replay_icon(painter: &Painter, rect: Rect, color: Color32) {
    let c = rect.center();
    let r = rect.width().min(rect.height()) * 0.36;
    let stroke = Stroke::new(2.0_f32, color);
    let mut pts = Vec::with_capacity(20);
    let start = -2.2_f32;
    let end = 2.65_f32;
    for i in 0..=18 {
        let a = start + (end - start) * (i as f32 / 18.0);
        pts.push(pos2(c.x + a.cos() * r, c.y + a.sin() * r));
    }
    painter.add(Shape::Path(egui::epaint::PathShape::line(pts, stroke)));
    let tip = pos2(c.x + start.cos() * r, c.y + start.sin() * r);
    painter.add(Shape::convex_polygon(
        vec![
            tip + vec2(-5.0, -2.0),
            tip + vec2(3.0, -5.0),
            tip + vec2(3.0, 4.0),
        ],
        color,
        Stroke::NONE,
    ));
}

fn paint_music_note_icon(painter: &Painter, rect: Rect, color: Color32) {
    let stroke = Stroke::new(3.0_f32, color);
    let p = |nx: f32, ny: f32| {
        pos2(
            rect.left() + nx * rect.width(),
            rect.top() + ny * rect.height(),
        )
    };
    painter.line_segment([p(0.36, 0.72), p(0.36, 0.24)], stroke);
    painter.line_segment([p(0.76, 0.64), p(0.76, 0.16)], stroke);
    painter.line_segment([p(0.36, 0.24), p(0.76, 0.16)], Stroke::new(4.2_f32, color));
    let r = rect.width() * 0.11;
    painter.circle_filled(p(0.28, 0.74), r, color);
    painter.circle_filled(p(0.68, 0.66), r, color);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_media_clock_cleanly() {
        assert_eq!(format_media_clock(0), "00:00");
        assert_eq!(format_media_clock(5_400_000), "00:05");
        assert_eq!(format_media_clock(75_000_000), "01:15");
        assert_eq!(format_media_clock(3_661_000_000), "1:01:01");
    }

    #[test]
    fn compute_video_quad_preserves_aspect_in_fit_and_covers_in_fill() {
        let screen = Rect::from_min_size(pos2(0.0, 0.0), vec2(360.0, 800.0));
        // Video potret 576x1024 pada layar 360x800: fit lebar penuh 360x640
        let (fit_rect, fit_uv) = compute_video_quad(screen, [576, 1024], false);
        assert!((fit_rect.width() - 360.0).abs() < 0.5);
        assert!((fit_rect.height() - 640.0).abs() < 0.5);
        assert_eq!(fit_uv, Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)));

        // Fill memenuhi layar 360x800 penuh dengan UV terpotong proporsional
        let (fill_rect, fill_uv) = compute_video_quad(screen, [576, 1024], true);
        assert_eq!(fill_rect, screen);
        assert!(fill_uv.width() < 1.0);
        assert!((fill_uv.height() - 1.0).abs() < 0.01);
    }
}
