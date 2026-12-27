//! Penampil galeri foto layar penuh bawaan Simpan (murni Rust + `egui`).
//!
//! Fitur utama:
//! - Tampilan layar penuh gelap (`#000000`) bergaya Galeri HP dengan foto HD tajam (`1600 px`).
//! - Pre-dekode HD asinkron di latar belakang sejak modal `Opsi Unduhan` terbuka sehingga ketuk
//!   thumbnail langsung tampil realtime 0 ms tanpa membekukan thread UI.
//! - Transisi *Hero Expand* & *Hero Close* 60 FPS yang mengembang mulus dari kotak thumbnail asli
//!   (interpolasi posisi, ukuran, dan UV center-crop -> utuh) serta gestur tarik ke bawah
//!   (*swipe down*) untuk menutup foto seperti Galeri modern.
//! - Preload paralel jendela geser (`-2..=+4`, hingga 7 tekstur HD aktif) agar perpindahan slide
//!   kiri/kanan selalu instan tanpa layar hitam.
//! - Animasi klik `<` / `>` memakai kurva waktu *ease-out quartic* 280 ms (bebas lompatan frame
//!   awal), sementara geser jari memakai pegas redaman kritis (*critically damped spring*) yang
//!   meneruskan kecepatan ayunan jari secara natural di 60 FPS.
//! - Pinch-to-zoom 2 jari hingga 5x terkunci di titik tengah jari, ketuk 2x (`1x <-> 2,6x`),
//!   pan bebas 60 FPS saat diperbesar, serta ceklis `Pilih` / `Dipilih` tersinkronisasi 2 arah.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{mpsc, Arc};
use std::time::Duration;

use egui::epaint::Mesh;
use egui::{
    pos2, vec2, Align2, Area, Color32, ColorImage, Context, CornerRadius, FontId, Id, Key, Order,
    Painter, Pos2, Rect, Sense, Stroke, StrokeKind, TextureHandle, TextureId, TextureOptions, Vec2,
};

use crate::core::http::{fetch_image_bytes_cached, get_cached_image_bytes};
use crate::core::models::GalleryPhotoItem;
#[cfg(target_os = "android")]
use crate::ui::android_ui::{android_safe_bottom, android_safe_top};
use crate::ui::icons::{paint_icon, paint_refresh_icon, IconKind};
use crate::ui::image_decode::decode_rgba_image;
use crate::ui::thumbnails::{cover_uv_rect, ThumbnailCache};

/// Sisi terpanjang tekstur HD di penampil layar penuh:
/// - Android: 1280 px (foto 3:4 menjadi 960x1280 = 1,33x supersampled di atas framebuffer 720 px,
///   tajam hingga 3x zoom sekaligus ~40% lebih cepat didekode & lebih hemat RAM).
/// - Desktop: 1600 px untuk monitor resolusi tinggi.
#[cfg(target_os = "android")]
const LIGHTBOX_MAX_EDGE: u32 = 1280;
#[cfg(not(target_os = "android"))]
const LIGHTBOX_MAX_EDGE: u32 = 1600;
/// Batas ukuran berkas gambar HD maksimum yang aman dibaca ke memori (16 MB).
const LIGHTBOX_MAX_BYTES: usize = 16 * 1024 * 1024;
const LIGHTBOX_TIMEOUT: Duration = Duration::from_secs(12);
/// Jarak antar foto saat menggeser kiri/kanan.
const SLIDE_GUTTER: f32 = 18.0;
/// Jendela preload slide di sekitar foto aktif (`-2..=+4` = maks 7 tekstur HD siap instan).
const PRELOAD_BEHIND: usize = 2;
const PRELOAD_AHEAD: usize = 4;
/// Maksimal 3 worker dekode HD paralel agar slide 2, 3, & 4 cepat siap tanpa memacetkan 60 FPS.
const MAX_PARALLEL_HD_LOADS: usize = 3;
/// Maksimal tekstur HD pra-dekode saat modal `Opsi Unduhan` terbuka (hemat RAM, 0 ms saat klik).
const MAX_PREWARM_TEXTURES: usize = 3;

/// Durasi transisi 60 FPS bergaya Galeri modern.
const OPEN_ANIM_SECS: f64 = 0.21;
const CLOSE_ANIM_SECS: f64 = 0.18;
/// Durasi luncuran cekatan tombol `<` / `>` (155 ms untuk ketuk normal, 105 ms untuk tap cepat).
const SLIDE_ANIM_SECS: f64 = 0.155;
const RAPID_SLIDE_ANIM_SECS: f64 = 0.105;
const RAPID_TAP_WINDOW_SECS: f64 = 0.24;
/// Jendela prefetch thumbnail ringan di depan slide aktif agar tap cepat beruntun di album
/// panjang (25 slide) tidak pernah menemui layar hitam.
const THUMB_AHEAD_PREFETCH: usize = 8;
/// Konstanta pegas redaman kritis (`damping = 2 * sqrt(stiffness)`) untuk pelepasan geser jari.
const SWIPE_SPRING_K: f32 = 420.0;
const SWIPE_SPRING_DAMP: f32 = 41.0;

/// Batas skala zoom interaktif bergaya Galeri HP (dengan elastisitas pegas saat pinch).
const ZOOM_MIN: f32 = 1.0;
const ZOOM_MAX: f32 = 5.0;
const ZOOM_RUBBER_MIN: f32 = 0.78;
const ZOOM_RUBBER_MAX: f32 = 5.8;
const DOUBLE_TAP_ZOOM: f32 = 2.6;
const DOUBLE_TAP_MAX_DELAY_SECS: f64 = 0.30;
const DOUBLE_TAP_MAX_DIST_DP: f32 = 38.0;

/// Aksi keluar dari penampil galeri foto layar penuh.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PhotoViewerAction {
    None,
    Closed {
        selectable: bool,
        selected_indexes: HashSet<usize>,
        current_index: usize,
    },
    SelectionChanged {
        selected_indexes: HashSet<usize>,
        current_index: usize,
    },
}

enum LightboxLoadResult {
    Loaded {
        session_id: u64,
        index: usize,
        image: ColorImage,
    },
    Failed {
        session_id: u64,
        index: usize,
    },
}

enum PrewarmLoadResult {
    Loaded { url: String, image: ColorImage },
    Failed { url: String },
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

#[derive(Debug, Clone, Copy, PartialEq)]
struct TimedSlide {
    start_time: Option<f64>,
    from_x: f32,
    duration: f64,
    current_x: f32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DragAxis {
    Undecided,
    Horizontal,
    DismissVertical,
}

/// State penampil galeri foto layar penuh dalam aplikasi.
pub struct PhotoViewerState {
    pub open: bool,
    pub title: String,
    pub items: Vec<GalleryPhotoItem>,
    pub current_index: usize,
    pub selectable: bool,
    pub selected_indexes: HashSet<usize>,

    session_id: u64,
    textures: HashMap<usize, TextureHandle>,
    in_flight: HashSet<usize>,
    failed: HashSet<usize>,
    tx: mpsc::Sender<LightboxLoadResult>,
    rx: mpsc::Receiver<LightboxLoadResult>,

    // Cache tekstur HD pra-dekode latar belakang saat modal `Opsi Unduhan` terbuka
    prewarm_textures: HashMap<String, TextureHandle>,
    prewarm_order: VecDeque<String>,
    prewarm_in_flight: HashSet<String>,
    prewarm_tx: mpsc::Sender<PrewarmLoadResult>,
    prewarm_rx: mpsc::Receiver<PrewarmLoadResult>,

    // Transisi Hero buka/tutup mulus 60 FPS
    origin_rect: Option<Rect>,
    transition: TransitionPhase,
    last_active_rect: Option<Rect>,
    last_active_uv: Rect,
    last_backdrop_alpha: f32,

    // State pager geser horizontal (tombol ease-out & pegas geser jari)
    drag_axis: DragAxis,
    drag_accum: Vec2,
    drag_offset_x: f32,
    drag_vel_x: f32,
    is_dragging: bool,
    anim_offset_x: f32,
    anim_vel_x: f32,
    slide_anim: Option<TimedSlide>,
    last_frame_time: Option<f64>,
    was_animating: bool,
    last_nav_tap_time: Option<f64>,
    nav_flash_left_until: Option<f64>,
    nav_flash_right_until: Option<f64>,

    // State gestur tarik ke bawah (*swipe down*) untuk menutup foto
    dismiss_drag: Vec2,
    dismiss_vel_y: f32,
    dismiss_returning: bool,

    // State pinch-to-zoom 2 jari, double-tap zoom, & pan 60 FPS
    zoom: f32,
    pan: Vec2,
    target_zoom: Option<f32>,
    target_pan: Option<Vec2>,
    is_pinching: bool,
    block_swipe_until_release: bool,
    is_panning_zoomed: bool,
    pan_vel: Vec2,
    last_tap_time: Option<f64>,
    last_tap_pos: Option<Pos2>,
    active_base_rect: Option<Rect>,
}

impl Default for PhotoViewerState {
    fn default() -> Self {
        Self::new()
    }
}

impl PhotoViewerState {
    pub fn new() -> Self {
        let (tx, rx) = mpsc::channel();
        let (prewarm_tx, prewarm_rx) = mpsc::channel();
        Self {
            open: false,
            title: String::new(),
            items: Vec::new(),
            current_index: 0,
            selectable: false,
            selected_indexes: HashSet::new(),
            session_id: 0,
            textures: HashMap::new(),
            in_flight: HashSet::new(),
            failed: HashSet::new(),
            tx,
            rx,
            prewarm_textures: HashMap::new(),
            prewarm_order: VecDeque::new(),
            prewarm_in_flight: HashSet::new(),
            prewarm_tx,
            prewarm_rx,
            origin_rect: None,
            transition: TransitionPhase::Open,
            last_active_rect: None,
            last_active_uv: Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)),
            last_backdrop_alpha: 1.0,
            drag_axis: DragAxis::Undecided,
            drag_accum: Vec2::ZERO,
            drag_offset_x: 0.0,
            drag_vel_x: 0.0,
            is_dragging: false,
            anim_offset_x: 0.0,
            anim_vel_x: 0.0,
            slide_anim: None,
            last_frame_time: None,
            was_animating: false,
            last_nav_tap_time: None,
            nav_flash_left_until: None,
            nav_flash_right_until: None,
            dismiss_drag: Vec2::ZERO,
            dismiss_vel_y: 0.0,
            dismiss_returning: false,
            zoom: ZOOM_MIN,
            pan: Vec2::ZERO,
            target_zoom: None,
            target_pan: None,
            is_pinching: false,
            block_swipe_until_release: false,
            is_panning_zoomed: false,
            pan_vel: Vec2::ZERO,
            last_tap_time: None,
            last_tap_pos: None,
            active_base_rect: None,
        }
    }

    /// Memproses tekstur HD pra-dekode yang sudah rampung dari thread latar belakang.
    pub fn poll_prewarm(&mut self, ctx: &Context) {
        while let Ok(msg) = self.prewarm_rx.try_recv() {
            match msg {
                PrewarmLoadResult::Loaded { url, image } => {
                    self.prewarm_in_flight.remove(&url);
                    let handle = ctx.load_texture(
                        format!("lightbox_prewarm:{url}"),
                        image,
                        TextureOptions::LINEAR,
                    );
                    if !self.prewarm_textures.contains_key(&url) {
                        self.prewarm_order.push_back(url.clone());
                    }
                    self.prewarm_textures.insert(url, handle);
                    while self.prewarm_textures.len() > MAX_PREWARM_TEXTURES {
                        if let Some(oldest) = self.prewarm_order.pop_front() {
                            self.prewarm_textures.remove(&oldest);
                        } else {
                            break;
                        }
                    }
                }
                PrewarmLoadResult::Failed { url } => {
                    self.prewarm_in_flight.remove(&url);
                }
            }
        }
    }

    /// Mendekode lebih dulu hingga 3 URL slide foto ke tekstur HD pada thread latar belakang
    /// (tanpa memblokir UI) sehingga mengetuk thumbnail langsung membuka foto HD dalam 0 ms.
    pub fn prewarm_urls(
        &mut self,
        urls: &[&str],
        proxy_url: Option<&str>,
        runtime: &tokio::runtime::Handle,
        ctx: &Context,
    ) {
        for &raw in urls.iter().take(MAX_PREWARM_TEXTURES) {
            if self.prewarm_in_flight.len() >= MAX_PREWARM_TEXTURES {
                break;
            }
            let trimmed = raw.trim();
            if trimmed.is_empty()
                || self.prewarm_textures.contains_key(trimmed)
                || self.prewarm_in_flight.contains(trimmed)
            {
                continue;
            }
            self.prewarm_in_flight.insert(trimmed.to_string());
            let url_owned = trimmed.to_string();
            let proxy_owned = proxy_url.map(ToString::to_string);
            let tx = self.prewarm_tx.clone();
            let ctx_clone = ctx.clone();

            runtime.spawn_blocking(move || {
                let item = GalleryPhotoItem {
                    local_path: None,
                    remote_url: Some(url_owned.clone()),
                };
                let outcome = match load_hd_photo_item(&item, proxy_owned.as_deref()) {
                    Ok(image) => PrewarmLoadResult::Loaded {
                        url: url_owned,
                        image,
                    },
                    Err(_) => PrewarmLoadResult::Failed { url: url_owned },
                };
                let _ = tx.send(outcome);
                ctx_clone.request_repaint();
            });
        }
    }

    /// Melepas seluruh tekstur HD pra-dekode saat modal `Opsi Unduhan` ditutup atau menganggur.
    pub fn clear_prewarm(&mut self) {
        self.prewarm_textures.clear();
        self.prewarm_textures.shrink_to_fit();
        self.prewarm_order.clear();
        self.prewarm_order.shrink_to_fit();
        self.prewarm_in_flight.clear();
    }

    /// Membuka penampil galeri hanya-baca (mis. dari kartu hasil unduhan di beranda).
    pub fn open_gallery(
        &mut self,
        title: String,
        items: Vec<GalleryPhotoItem>,
        start_index: usize,
        origin_rect: Option<Rect>,
    ) {
        self.open_internal(
            title,
            items,
            start_index,
            false,
            HashSet::new(),
            origin_rect,
        );
    }

    /// Membuka penampil galeri dengan mode ceklis aktif (dari modal `Opsi Unduhan`) sehingga
    /// pengguna bisa melihat gambar layar penuh sambil menandai foto yang ingin diunduh.
    pub fn open_gallery_selectable(
        &mut self,
        title: String,
        items: Vec<GalleryPhotoItem>,
        start_index: usize,
        selected_indexes: HashSet<usize>,
        origin_rect: Option<Rect>,
    ) {
        self.open_internal(
            title,
            items,
            start_index,
            true,
            selected_indexes,
            origin_rect,
        );
    }

    fn open_internal(
        &mut self,
        title: String,
        items: Vec<GalleryPhotoItem>,
        start_index: usize,
        selectable: bool,
        selected_indexes: HashSet<usize>,
        origin_rect: Option<Rect>,
    ) {
        if items.is_empty() {
            return;
        }
        let max_len = items.len();
        self.session_id = self.session_id.wrapping_add(1);
        self.title = title;
        self.current_index = start_index.min(max_len - 1);
        self.items = items;
        self.selectable = selectable;
        self.selected_indexes = selected_indexes
            .into_iter()
            .filter(|&idx| idx < max_len)
            .collect();
        self.textures.clear();
        self.in_flight.clear();
        self.failed.clear();

        // Pindahkan tekstur HD yang sudah dipra-dekode di latar belakang dalam 0,001 ms (Arc clone)
        // agar frame 0 langsung tajam HD tanpa pernah membekukan thread UI!
        let preload_indices = self.prioritized_preload_indices();
        for idx in preload_indices {
            if let Some(url) = self
                .items
                .get(idx)
                .and_then(|it| it.remote_url.as_deref())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                if let Some(handle) = self.prewarm_textures.get(url) {
                    self.textures.insert(idx, handle.clone());
                }
            }
        }

        self.origin_rect = origin_rect;
        self.transition = TransitionPhase::Opening { start_time: None };
        self.last_active_rect = origin_rect;
        self.last_active_uv = Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0));
        self.last_backdrop_alpha = 0.0;

        self.drag_axis = DragAxis::Undecided;
        self.drag_accum = Vec2::ZERO;
        self.drag_offset_x = 0.0;
        self.drag_vel_x = 0.0;
        self.is_dragging = false;
        self.anim_offset_x = 0.0;
        self.anim_vel_x = 0.0;
        self.slide_anim = None;
        self.last_frame_time = None;
        self.was_animating = false;
        self.last_nav_tap_time = None;
        self.nav_flash_left_until = None;
        self.nav_flash_right_until = None;
        self.dismiss_drag = Vec2::ZERO;
        self.dismiss_vel_y = 0.0;
        self.dismiss_returning = false;
        self.reset_zoom();
        self.open = true;
    }

    /// Memulai transisi penutupan mulus (*Hero Close*) kembali menuju kotak thumbnail asal.
    pub fn begin_close(&mut self) -> bool {
        if !self.open || self.is_closing() {
            return false;
        }
        let from_rect = self
            .last_active_rect
            .or(self.active_base_rect)
            .or(self.origin_rect)
            .unwrap_or_else(|| Rect::from_center_size(pos2(180.0, 400.0), vec2(320.0, 420.0)));
        let from_uv = self.last_active_uv;
        let from_backdrop_alpha = self.last_backdrop_alpha.clamp(0.05, 1.0);
        self.transition = TransitionPhase::Closing {
            start_time: None,
            from_rect,
            from_uv,
            from_backdrop_alpha,
        };
        self.is_dragging = false;
        self.drag_axis = DragAxis::Undecided;
        self.drag_offset_x = 0.0;
        self.drag_vel_x = 0.0;
        self.anim_offset_x = 0.0;
        self.anim_vel_x = 0.0;
        self.slide_anim = None;
        self.dismiss_drag = Vec2::ZERO;
        self.dismiss_vel_y = 0.0;
        self.dismiss_returning = false;
        self.reset_zoom();
        true
    }

    /// Mengembalikan `true` apabila penampil sedang berada dalam transisi animasi menutup.
    pub fn is_closing(&self) -> bool {
        matches!(self.transition, TransitionPhase::Closing { .. })
    }

    /// Menutup penampil seketika dan melepas seluruh tekstur HD dari RAM.
    pub fn close(&mut self) {
        self.open = false;
        self.session_id = self.session_id.wrapping_add(1);
        self.items.clear();
        self.selectable = false;
        self.selected_indexes.clear();
        self.textures.clear();
        self.textures.shrink_to_fit();
        self.in_flight.clear();
        self.failed.clear();
        self.origin_rect = None;
        self.transition = TransitionPhase::Open;
        self.last_active_rect = None;
        self.last_active_uv = Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0));
        self.last_backdrop_alpha = 0.0;
        self.drag_axis = DragAxis::Undecided;
        self.drag_accum = Vec2::ZERO;
        self.drag_offset_x = 0.0;
        self.drag_vel_x = 0.0;
        self.is_dragging = false;
        self.anim_offset_x = 0.0;
        self.anim_vel_x = 0.0;
        self.slide_anim = None;
        self.last_frame_time = None;
        self.was_animating = false;
        self.last_nav_tap_time = None;
        self.nav_flash_left_until = None;
        self.nav_flash_right_until = None;
        self.dismiss_drag = Vec2::ZERO;
        self.dismiss_vel_y = 0.0;
        self.dismiss_returning = false;
        self.reset_zoom();
    }

    /// Mengembalikan skala zoom & posisi pan foto aktif ke 1x terpusat.
    pub fn reset_zoom(&mut self) {
        self.zoom = ZOOM_MIN;
        self.pan = Vec2::ZERO;
        self.target_zoom = None;
        self.target_pan = None;
        self.is_pinching = false;
        self.block_swipe_until_release = false;
        self.is_panning_zoomed = false;
        self.pan_vel = Vec2::ZERO;
        self.last_tap_time = None;
        self.last_tap_pos = None;
        self.active_base_rect = None;
    }

    /// Mengembalikan `true` apabila foto sedang diperbesar (> 1,02x) atau menuju skala diperbesar.
    pub fn is_zoomed(&self) -> bool {
        self.zoom > 1.02 || self.target_zoom.is_some_and(|z| z > 1.02)
    }

    /// Mengembalikan offset horizontal aktual slide (gabungan geser jari, kurva tombol, atau pegas).
    pub fn visual_horizontal_offset(&self) -> f32 {
        if self.is_dragging && self.drag_axis == DragAxis::Horizontal {
            self.drag_offset_x
        } else if let Some(anim) = self.slide_anim {
            anim.current_x
        } else {
            self.anim_offset_x
        }
    }

    /// Menjalankan animasi zoom ketuk 2x (1x -> 2,6x tepat di titik ketukan, atau 2,6x -> 1x).
    pub fn trigger_double_tap_zoom(&mut self, tap_pos: Pos2, base_rect: Rect, viewport: Rect) {
        self.pan_vel = Vec2::ZERO;
        self.is_panning_zoomed = false;
        self.is_dragging = false;
        self.drag_axis = DragAxis::Undecided;
        self.drag_offset_x = 0.0;
        self.drag_vel_x = 0.0;
        self.slide_anim = None;
        self.anim_offset_x = 0.0;
        self.anim_vel_x = 0.0;

        if self.zoom > 1.08 {
            self.target_zoom = Some(ZOOM_MIN);
            self.target_pan = Some(Vec2::ZERO);
        } else {
            let (next_z, raw_pan) = apply_focal_zoom(
                base_rect,
                self.zoom,
                self.pan,
                DOUBLE_TAP_ZOOM / self.zoom.max(0.1),
                tap_pos,
                Vec2::ZERO,
                ZOOM_MIN,
                ZOOM_MAX,
            );
            let clamped = clamp_zoom_pan(base_rect, next_z, raw_pan, viewport);
            self.target_zoom = Some(next_z);
            self.target_pan = Some(clamped);
        }
    }

    /// Menandai atau melepas ceklis foto yang sedang ditampilkan (khusus mode `selectable`).
    pub fn toggle_current_selection(&mut self) -> bool {
        if !self.selectable || self.current_index >= self.items.len() {
            return false;
        }
        if !self.selected_indexes.remove(&self.current_index) {
            self.selected_indexes.insert(self.current_index);
        }
        true
    }

    /// Berpindah ke foto sebelumnya lewat tombol `<` / keyboard (responsif 0 ms, anti-tumpuk).
    pub fn go_prev(&mut self, viewport_w: f32) -> bool {
        self.go_prev_at(viewport_w, None)
    }

    /// Berpindah ke foto sebelumnya pada cap waktu `now` agar tap cepat beruntun langsung tampil
    /// realtime di frame pertama tanpa menumpuk jarak geser melewati lebar layar.
    pub fn go_prev_at(&mut self, viewport_w: f32, now: Option<f64>) -> bool {
        if self.current_index == 0 {
            return false;
        }
        let stride = viewport_w.max(240.0) + SLIDE_GUTTER;
        let rapid = self.slide_anim.is_some()
            || now
                .zip(self.last_nav_tap_time)
                .is_some_and(|(t, prev)| (t - prev) <= RAPID_TAP_WINDOW_SECS);
        if let Some(t) = now {
            self.last_nav_tap_time = Some(t);
        }
        let (from_x, duration) = if rapid {
            (-stride * 0.42, RAPID_SLIDE_ANIM_SECS)
        } else {
            (-stride * 0.88, SLIDE_ANIM_SECS)
        };
        let start_time = now.map(|t| t - 0.012);
        self.current_index -= 1;
        self.slide_anim = Some(TimedSlide {
            start_time,
            from_x,
            duration,
            current_x: from_x,
        });
        self.anim_offset_x = 0.0;
        self.anim_vel_x = 0.0;
        self.drag_offset_x = 0.0;
        self.drag_vel_x = 0.0;
        self.is_dragging = false;
        self.reset_zoom();
        self.evict_distant_textures();
        true
    }

    /// Berpindah ke foto berikutnya lewat tombol `>` / keyboard (responsif 0 ms, anti-tumpuk).
    pub fn go_next(&mut self, viewport_w: f32) -> bool {
        self.go_next_at(viewport_w, None)
    }

    /// Berpindah ke foto berikutnya pada cap waktu `now` agar tap cepat beruntun langsung tampil
    /// realtime di frame pertama tanpa menumpuk jarak geser melewati lebar layar.
    pub fn go_next_at(&mut self, viewport_w: f32, now: Option<f64>) -> bool {
        if self.current_index + 1 >= self.items.len() {
            return false;
        }
        let stride = viewport_w.max(240.0) + SLIDE_GUTTER;
        let rapid = self.slide_anim.is_some()
            || now
                .zip(self.last_nav_tap_time)
                .is_some_and(|(t, prev)| (t - prev) <= RAPID_TAP_WINDOW_SECS);
        if let Some(t) = now {
            self.last_nav_tap_time = Some(t);
        }
        let (from_x, duration) = if rapid {
            (stride * 0.42, RAPID_SLIDE_ANIM_SECS)
        } else {
            (stride * 0.88, SLIDE_ANIM_SECS)
        };
        let start_time = now.map(|t| t - 0.012);
        self.current_index += 1;
        self.slide_anim = Some(TimedSlide {
            start_time,
            from_x,
            duration,
            current_x: from_x,
        });
        self.anim_offset_x = 0.0;
        self.anim_vel_x = 0.0;
        self.drag_offset_x = 0.0;
        self.drag_vel_x = 0.0;
        self.is_dragging = false;
        self.reset_zoom();
        self.evict_distant_textures();
        true
    }

    /// Melanjutkan pelepasan geser jari ke slide sebelumnya lewat pegas redaman kritis.
    fn commit_swipe_prev(&mut self, viewport_w: f32) {
        if self.current_index == 0 {
            return;
        }
        let stride = viewport_w.max(240.0) + SLIDE_GUTTER;
        self.current_index -= 1;
        self.anim_offset_x = self.drag_offset_x - stride;
        self.anim_vel_x = self.drag_vel_x.clamp(-2400.0, 2400.0);
        self.slide_anim = None;
        self.drag_offset_x = 0.0;
        self.drag_vel_x = 0.0;
        self.reset_zoom();
        self.evict_distant_textures();
    }

    /// Melanjutkan pelepasan geser jari ke slide berikutnya lewat pegas redaman kritis.
    fn commit_swipe_next(&mut self, viewport_w: f32) {
        if self.current_index + 1 >= self.items.len() {
            return;
        }
        let stride = viewport_w.max(240.0) + SLIDE_GUTTER;
        self.current_index += 1;
        self.anim_offset_x = self.drag_offset_x + stride;
        self.anim_vel_x = self.drag_vel_x.clamp(-2400.0, 2400.0);
        self.slide_anim = None;
        self.drag_offset_x = 0.0;
        self.drag_vel_x = 0.0;
        self.reset_zoom();
        self.evict_distant_textures();
    }

    fn is_within_cache_window(&self, idx: usize) -> bool {
        let cur = self.current_index;
        let min_i = cur.saturating_sub(PRELOAD_BEHIND);
        let max_i = cur.saturating_add(PRELOAD_AHEAD);
        idx >= min_i && idx <= max_i
    }

    /// Urutan prioritas preload slide HD: aktif dulu, lalu +1, -1, +2, +3, -2, +4
    /// agar menggeser maju/mundur selalu 0 ms tanpa layar hitam.
    pub fn prioritized_preload_indices(&self) -> Vec<usize> {
        let total = self.items.len();
        if total == 0 {
            return Vec::new();
        }
        let cur = self.current_index.min(total - 1);
        let offsets: [isize; 7] = [0, 1, -1, 2, 3, -2, 4];
        let mut out = Vec::with_capacity(offsets.len());
        for off in offsets {
            let target = cur as isize + off;
            if target >= 0 && (target as usize) < total {
                out.push(target as usize);
            }
        }
        out
    }

    fn poll_loads(&mut self, ctx: &Context) {
        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                LightboxLoadResult::Loaded {
                    session_id,
                    index,
                    image,
                } => {
                    if session_id != self.session_id || !self.open {
                        continue;
                    }
                    self.in_flight.remove(&index);
                    self.failed.remove(&index);
                    if self.is_within_cache_window(index) {
                        let handle = ctx.load_texture(
                            format!("lightbox:{session_id}:{index}"),
                            image,
                            TextureOptions::LINEAR,
                        );
                        self.textures.insert(index, handle);
                    }
                }
                LightboxLoadResult::Failed { session_id, index } => {
                    if session_id != self.session_id {
                        continue;
                    }
                    self.in_flight.remove(&index);
                    self.failed.insert(index);
                }
            }
        }
    }

    fn evict_distant_textures(&mut self) {
        let cur = self.current_index;
        let min_i = cur.saturating_sub(PRELOAD_BEHIND);
        let max_i = cur.saturating_add(PRELOAD_AHEAD);
        self.textures.retain(|&idx, _| idx >= min_i && idx <= max_i);
    }

    fn ensure_neighbor_loads(
        &mut self,
        proxy_url: Option<&str>,
        runtime: &tokio::runtime::Handle,
        ctx: &Context,
    ) {
        let targets = self.prioritized_preload_indices();
        for idx in targets {
            if self.in_flight.len() >= MAX_PARALLEL_HD_LOADS {
                break;
            }
            if self.textures.contains_key(&idx)
                || self.in_flight.contains(&idx)
                || self.failed.contains(&idx)
            {
                continue;
            }
            let Some(item) = self.items.get(idx).cloned() else {
                continue;
            };
            // Jika sudah ada di cache pra-dekode, salin handle seketika dalam 0 ms!
            if let Some(url) = item
                .remote_url
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                if let Some(handle) = self.prewarm_textures.get(url) {
                    self.textures.insert(idx, handle.clone());
                    continue;
                }
            }
            self.in_flight.insert(idx);
            let session_id = self.session_id;
            let proxy_owned = proxy_url.map(ToString::to_string);
            let tx = self.tx.clone();
            let ctx_clone = ctx.clone();

            runtime.spawn_blocking(move || {
                let outcome = match load_hd_photo_item(&item, proxy_owned.as_deref()) {
                    Ok(image) => LightboxLoadResult::Loaded {
                        session_id,
                        index: idx,
                        image,
                    },
                    Err(_) => LightboxLoadResult::Failed {
                        session_id,
                        index: idx,
                    },
                };
                let _ = tx.send(outcome);
                ctx_clone.request_repaint();
            });
        }
    }
}

/// Kurva *ease-out quartic* mulus (`1 - (1 - t)^4`): cepat responsif di awal, mendarat empuk.
#[inline]
pub fn ease_out_quart(t: f32) -> f32 {
    let u = 1.0 - t.clamp(0.0, 1.0);
    1.0 - u * u * u * u
}

/// Kurva *ease-out cubic* (`1 - (1 - t)^3`) untuk transisi menutup yang ringan & mantap.
#[inline]
pub fn ease_out_cubic(t: f32) -> f32 {
    let u = 1.0 - t.clamp(0.0, 1.0);
    1.0 - u * u * u
}

/// Interpolasi linear dua kotak `Rect` (`min` dan `max`).
#[inline]
pub fn lerp_rect(a: Rect, b: Rect, t: f32) -> Rect {
    let k = t.clamp(0.0, 1.0);
    Rect::from_min_max(
        pos2(
            a.min.x + (b.min.x - a.min.x) * k,
            a.min.y + (b.min.y - a.min.y) * k,
        ),
        pos2(
            a.max.x + (b.max.x - a.max.x) * k,
            a.max.y + (b.max.y - a.max.y) * k,
        ),
    )
}

/// Menghitung kotak proporsional (`aspect-fit`) yang memaksimalkan ukuran gambar di dalam
/// `bounds` tanpa memotong atau menarik rasio asli foto.
pub fn aspect_fit_rect(tex_size: [usize; 2], bounds: Rect) -> Rect {
    let tw = tex_size[0].max(1) as f32;
    let th = tex_size[1].max(1) as f32;
    let bw = bounds.width().max(1.0);
    let bh = bounds.height().max(1.0);
    let scale = (bw / tw).min(bh / th);
    let w = (tw * scale).min(bw);
    let h = (th * scale).min(bh);
    Rect::from_center_size(bounds.center(), vec2(w, h))
}

/// Menghitung kotak gambar setelah diterapkan skala `zoom` dan geseran `pan` terhadap `base_rect`.
pub fn compute_zoomed_rect(base_rect: Rect, zoom: f32, pan: Vec2) -> Rect {
    let center = base_rect.center() + pan;
    let size = base_rect.size() * zoom.max(0.1);
    Rect::from_center_size(center, size)
}

/// Membatasi posisi `pan` agar foto yang diperbesar tidak menyisakan celah hitam berlebih di
/// tepi layar, sekaligus menjaga foto tetap terpusat pada sumbu yang lebih kecil dari layar.
pub fn clamp_zoom_pan(base_rect: Rect, zoom: f32, pan: Vec2, viewport: Rect) -> Vec2 {
    if zoom <= 1.001 {
        return Vec2::ZERO;
    }
    let scaled_w = base_rect.width() * zoom;
    let scaled_h = base_rect.height() * zoom;
    let base_c = base_rect.center();
    let vp_c = viewport.center();

    let clamped_cx = if scaled_w > viewport.width() {
        let half = scaled_w * 0.5;
        (base_c.x + pan.x).clamp(viewport.right() - half, viewport.left() + half)
    } else {
        vp_c.x
    };

    let clamped_cy = if scaled_h > viewport.height() {
        let half = scaled_h * 0.5;
        (base_c.y + pan.y).clamp(viewport.bottom() - half, viewport.top() + half)
    } else {
        vp_c.y
    };

    vec2(clamped_cx - base_c.x, clamped_cy - base_c.y)
}

/// Menerapkan perubahan skala pinch/zoom terkunci tepat pada titik fokus `focal_pos`
/// (titik tengah kedua jari) ditambah translasi dua jari secara simultan.
#[allow(clippy::too_many_arguments)]
pub fn apply_focal_zoom(
    base_rect: Rect,
    old_zoom: f32,
    old_pan: Vec2,
    zoom_delta: f32,
    focal_pos: Pos2,
    translation: Vec2,
    min_zoom: f32,
    max_zoom: f32,
) -> (f32, Vec2) {
    let safe_old = old_zoom.max(0.1);
    let safe_delta = if zoom_delta.is_finite() && zoom_delta > 0.0 {
        zoom_delta
    } else {
        1.0
    };
    let next_zoom = (safe_old * safe_delta).clamp(min_zoom, max_zoom);
    let scale_ratio = next_zoom / safe_old;
    let focal_rel = focal_pos - base_rect.center();
    let next_pan = (old_pan - focal_rel) * scale_ratio + focal_rel + translation;
    (next_zoom, next_pan)
}

/// Memotong kotak gambar terhadap `clip_bounds` (layar) sekaligus memetakan ulang sub-UV
/// dari `base_uv` secara presisi agar rasterizer hanya menggambar piksel yang tampak.
pub fn compute_clipped_photo_rect_and_uv(
    img_rect: Rect,
    base_uv: Rect,
    clip_bounds: Rect,
) -> Option<(Rect, Rect)> {
    let vis = img_rect.intersect(clip_bounds);
    if vis.width() <= 0.5 || vis.height() <= 0.5 {
        return None;
    }
    let inv_w = 1.0 / img_rect.width().max(1.0);
    let inv_h = 1.0 / img_rect.height().max(1.0);
    let u0 = ((vis.left() - img_rect.left()) * inv_w).clamp(0.0, 1.0);
    let v0 = ((vis.top() - img_rect.top()) * inv_h).clamp(0.0, 1.0);
    let u1 = ((vis.right() - img_rect.left()) * inv_w).clamp(0.0, 1.0);
    let v1 = ((vis.bottom() - img_rect.top()) * inv_h).clamp(0.0, 1.0);
    let uv = Rect::from_min_max(
        pos2(
            base_uv.left() + (base_uv.right() - base_uv.left()) * u0,
            base_uv.top() + (base_uv.bottom() - base_uv.top()) * v0,
        ),
        pos2(
            base_uv.left() + (base_uv.right() - base_uv.left()) * u1,
            base_uv.top() + (base_uv.bottom() - base_uv.top()) * v1,
        ),
    );
    Some((vis, uv))
}

fn paint_clipped_photo(
    painter: &Painter,
    tex_id: TextureId,
    img_rect: Rect,
    base_uv: Rect,
    clip_bounds: Rect,
    tint: Color32,
) {
    if let Some((vis, uv)) = compute_clipped_photo_rect_and_uv(img_rect, base_uv, clip_bounds) {
        // Bangun langsung `Mesh` 2-segitiga murni (tanpa pinggiran feathering `RectShape`)
        // agar selalu masuk jalur cepat quad sejajar sumbu 4-inti di `SoftwareRenderer`.
        let mut mesh = Mesh::with_texture(tex_id);
        mesh.add_rect_with_uv(vis, uv, tint);
        painter.add(egui::Shape::mesh(mesh));
    }
}

fn try_read_item_fast_bytes(item: &GalleryPhotoItem) -> Option<Arc<Vec<u8>>> {
    if let Some(url) = item
        .remote_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if let Some(cached) = get_cached_image_bytes(url) {
            return Some(cached);
        }
    }

    if let Some(local) = item
        .local_path
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        #[cfg(target_os = "android")]
        if local.starts_with("content://") {
            if let Ok(b) =
                crate::core::android_bridge::android_read_uri_bytes(local, LIGHTBOX_MAX_BYTES)
            {
                return Some(Arc::new(b));
            }
        }
        if !local.starts_with("content://") {
            if let Ok(meta) = std::fs::metadata(local) {
                if meta.len() > 0 && meta.len() <= LIGHTBOX_MAX_BYTES as u64 {
                    if let Ok(b) = std::fs::read(local) {
                        return Some(Arc::new(b));
                    }
                }
            }
        }
    }

    None
}

fn load_hd_photo_item(
    item: &GalleryPhotoItem,
    proxy_url: Option<&str>,
) -> Result<ColorImage, String> {
    let bytes = match try_read_item_fast_bytes(item) {
        Some(b) => b,
        None => {
            let url = item
                .remote_url
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "Sumber gambar tidak tersedia.".to_string())?;
            fetch_image_bytes_cached(url, proxy_url, LIGHTBOX_TIMEOUT, LIGHTBOX_MAX_BYTES)?
        }
    };

    let (w, h, rgba) = decode_rgba_image(&bytes, Some(LIGHTBOX_MAX_EDGE))?;
    Ok(ColorImage::from_rgba_unmultiplied(
        [w as usize, h as usize],
        &rgba,
    ))
}

/// Merender penampil galeri foto layar penuh di atas seluruh layar aplikasi.
pub fn show_photo_viewer_modal(
    ctx: &Context,
    state: &mut PhotoViewerState,
    thumbnails: &mut ThumbnailCache,
    proxy_url: Option<&str>,
    runtime: &tokio::runtime::Handle,
) -> PhotoViewerAction {
    if !state.open || state.items.is_empty() {
        return PhotoViewerAction::None;
    }

    state.poll_loads(ctx);

    let screen = ctx.content_rect();
    let viewport_w = screen.width().max(240.0);
    let stride = viewport_w + SLIDE_GUTTER;
    let total = state.items.len();

    // Pengaman `dt`: hanya kunci ke 1/60 dtk pada frame pertama bangun dari diam agar tidak
    // melompat di awal animasi, namun tetap ikuti waktu nyata saat animasi berjalan (bebas slow-mo).
    let now = ctx.input(|i| i.time);
    let raw_dt = state
        .last_frame_time
        .map(|prev| now - prev)
        .unwrap_or(1.0 / 60.0);
    let dt = if !state.was_animating || raw_dt <= 0.0 {
        1.0 / 60.0
    } else {
        (raw_dt as f32).clamp(0.001, 0.05)
    };
    state.last_frame_time = Some(now);

    // Hitung zona sentuh tombol `<` / `>` dan proses sentuhan SEBELUM render foto pada frame
    // yang sama agar ketukan cepat beruntun langsung pindah realtime 0 ms tanpa menunggu jari
    // diangkat ataupun tercuri oleh gestur geser layar penuh!
    let nav_y = screen.center().y;
    let left_nav_hit = Rect::from_center_size(pos2(screen.left() + 34.0, nav_y), vec2(58.0, 68.0));
    let right_nav_hit =
        Rect::from_center_size(pos2(screen.right() - 34.0, nav_y), vec2(58.0, 68.0));

    if matches!(state.transition, TransitionPhase::Open)
        && total > 1
        && state.zoom <= 1.06
        && !state.is_pinching
        && state.dismiss_drag.y <= 1.0
    {
        let (just_pressed, press_pos) = ctx.input(|i| {
            (
                i.pointer.primary_pressed(),
                i.pointer
                    .press_origin()
                    .or_else(|| i.pointer.interact_pos()),
            )
        });
        if just_pressed {
            if let Some(pos) = press_pos {
                if left_nav_hit.contains(pos)
                    && state.current_index > 0
                    && state.go_prev_at(viewport_w, Some(now))
                {
                    state.nav_flash_left_until = Some(now + 0.11);
                    state.block_swipe_until_release = true;
                    state.last_tap_time = None;
                    state.last_tap_pos = None;
                    ctx.request_repaint();
                } else if right_nav_hit.contains(pos)
                    && state.current_index + 1 < total
                    && state.go_next_at(viewport_w, Some(now))
                {
                    state.nav_flash_right_until = Some(now + 0.11);
                    state.block_swipe_until_release = true;
                    state.last_tap_time = None;
                    state.last_tap_pos = None;
                    ctx.request_repaint();
                }
            }
        }
    }

    // Navigasi keyboard (Escape / Panah Kiri / Panah Kanan)
    if !state.is_closing() {
        if ctx.input(|i| i.key_pressed(Key::Escape)) {
            let sync = state
                .selectable
                .then(|| PhotoViewerAction::SelectionChanged {
                    selected_indexes: state.selected_indexes.clone(),
                    current_index: state.current_index,
                });
            state.begin_close();
            ctx.request_repaint();
            return sync.unwrap_or(PhotoViewerAction::None);
        }
        if ctx.input(|i| i.key_pressed(Key::ArrowLeft)) && state.go_prev_at(viewport_w, Some(now)) {
            ctx.request_repaint();
        }
        if ctx.input(|i| i.key_pressed(Key::ArrowRight)) && state.go_next_at(viewport_w, Some(now))
        {
            ctx.request_repaint();
        }
    }

    // Setelah `current_index` terbaru siap, segera preload jendela HD (`-2..=+4`) serta
    // thumbnail ringan hingga `+8` slide di depan agar tap cepat di album 25 slide tetap instan!
    if !state.is_closing() {
        state.ensure_neighbor_loads(proxy_url, runtime, ctx);
        let cur = state.current_index;
        let mut ahead_urls: Vec<String> = Vec::with_capacity(THUMB_AHEAD_PREFETCH + 2);
        for offset in 1..=THUMB_AHEAD_PREFETCH {
            if let Some(url) = state
                .items
                .get(cur + offset)
                .and_then(|it| it.remote_url.as_deref())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                ahead_urls.push(url.to_string());
            }
        }
        for offset in 1..=2usize {
            if let Some(idx) = cur.checked_sub(offset) {
                if let Some(url) = state
                    .items
                    .get(idx)
                    .and_then(|it| it.remote_url.as_deref())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    ahead_urls.push(url.to_string());
                }
            }
        }
        if !ahead_urls.is_empty() {
            let refs: Vec<&str> = ahead_urls.iter().map(String::as_str).collect();
            thumbnails.prefetch_urls(&refs, 3, proxy_url, runtime, ctx);
        }
    }

    // 1. Evaluasi fase transisi Hero buka / tutup (berbasis waktu murni 60 FPS)
    let mut opening_progress: Option<f32> = None;
    let mut closing_state: Option<(f32, Rect, Rect, f32)> = None;
    match state.transition {
        TransitionPhase::Opening { start_time } => {
            let t0 = match start_time {
                Some(t) => t,
                None => {
                    state.transition = TransitionPhase::Opening {
                        start_time: Some(now),
                    };
                    now
                }
            };
            let raw_t = ((now - t0) / OPEN_ANIM_SECS).clamp(0.0, 1.0) as f32;
            if raw_t >= 1.0 {
                state.transition = TransitionPhase::Open;
            } else {
                opening_progress = Some(ease_out_quart(raw_t));
                ctx.request_repaint();
            }
        }
        TransitionPhase::Closing {
            start_time,
            from_rect,
            from_uv,
            from_backdrop_alpha,
        } => {
            let t0 = match start_time {
                Some(t) => t,
                None => {
                    state.transition = TransitionPhase::Closing {
                        start_time: Some(now),
                        from_rect,
                        from_uv,
                        from_backdrop_alpha,
                    };
                    now
                }
            };
            let raw_t = ((now - t0) / CLOSE_ANIM_SECS).clamp(0.0, 1.0) as f32;
            if raw_t >= 1.0 {
                let closed = PhotoViewerAction::Closed {
                    selectable: state.selectable,
                    selected_indexes: state.selected_indexes.clone(),
                    current_index: state.current_index,
                };
                state.close();
                return closed;
            }
            closing_state = Some((
                ease_out_cubic(raw_t),
                from_rect,
                from_uv,
                from_backdrop_alpha,
            ));
            ctx.request_repaint();
        }
        TransitionPhase::Open => {}
    }

    // 2. Evaluasi animasi perpindahan slide (tombol `<`/`>` ease-out atau pegas redaman kritis)
    if matches!(state.transition, TransitionPhase::Open) && !state.is_dragging {
        if let Some(mut anim) = state.slide_anim {
            let t0 = *anim.start_time.get_or_insert(now);
            let raw_t = ((now - t0) / anim.duration).clamp(0.0, 1.0) as f32;
            if raw_t >= 1.0 {
                state.slide_anim = None;
            } else {
                anim.current_x = anim.from_x * (1.0 - ease_out_quart(raw_t));
                state.slide_anim = Some(anim);
                ctx.request_repaint();
            }
        } else if state.anim_offset_x.abs() > 0.35 || state.anim_vel_x.abs() > 6.0 {
            let accel =
                -SWIPE_SPRING_K * state.anim_offset_x - SWIPE_SPRING_DAMP * state.anim_vel_x;
            state.anim_vel_x += accel * dt;
            state.anim_offset_x += state.anim_vel_x * dt;
            if state.anim_offset_x.abs() <= 0.35 && state.anim_vel_x.abs() <= 6.0 {
                state.anim_offset_x = 0.0;
                state.anim_vel_x = 0.0;
            } else {
                ctx.request_repaint();
            }
        }
    }

    // 3. Evaluasi pegas kembali dari gestur tarik ke bawah (*swipe down*) yang dibatalkan
    if state.dismiss_returning && !state.is_dragging {
        let spring = 1.0 - (-18.0 * dt).exp();
        state.dismiss_drag *= 1.0 - spring;
        if state.dismiss_drag.length() <= 0.5 {
            state.dismiss_drag = Vec2::ZERO;
            state.dismiss_vel_y = 0.0;
            state.dismiss_returning = false;
        } else {
            ctx.request_repaint();
        }
    }

    #[cfg(target_os = "android")]
    let safe_top = android_safe_top(ctx).max(28.0);
    #[cfg(not(target_os = "android"))]
    let safe_top = 12.0_f32;

    #[cfg(target_os = "android")]
    let safe_bottom = android_safe_bottom(ctx).max(16.0);
    #[cfg(not(target_os = "android"))]
    let safe_bottom = 16.0_f32;

    let mut action = PhotoViewerAction::None;

    Area::new(Id::new("simpan_fullscreen_photo_viewer"))
        .order(Order::Tooltip)
        .fixed_pos(screen.min)
        .fade_in(false)
        .interactable(true)
        .show(ctx, |ui| {
            let (stage_rect, stage_resp) =
                ui.allocate_exact_size(screen.size(), Sense::click_and_drag());
            let painter = ui.painter_at(stage_rect);

            let top_bar_h = safe_top + 56.0;
            let bottom_bar_h = safe_bottom + if total > 1 { 56.0 } else { 42.0 };
            let photo_bounds = Rect::from_min_max(
                pos2(stage_rect.left(), stage_rect.top() + top_bar_h * 0.65),
                pos2(
                    stage_rect.right(),
                    stage_rect.bottom() - bottom_bar_h * 0.65,
                ),
            );
            let top_rect = Rect::from_min_max(
                stage_rect.min,
                pos2(stage_rect.right(), stage_rect.top() + top_bar_h),
            );
            let bottom_rect = Rect::from_min_max(
                pos2(stage_rect.left(), stage_rect.bottom() - bottom_bar_h),
                stage_rect.max,
            );

            // Hitung kotak dasar (skala 1x) foto aktif untuk titik tumpu pinch-zoom, pan, & hero
            let active_tex_size = state
                .textures
                .get(&state.current_index)
                .or_else(|| {
                    state
                        .items
                        .get(state.current_index)
                        .and_then(|item| item.remote_url.as_deref())
                        .and_then(|url| thumbnails.get_cached(url))
                })
                .map(TextureHandle::size);
            let base_rect = active_tex_size
                .map(|sz| aspect_fit_rect(sz, photo_bounds))
                .or(state.active_base_rect)
                .unwrap_or(photo_bounds);
            state.active_base_rect = Some(base_rect);

            let in_interactive_mode = matches!(state.transition, TransitionPhase::Open);

            // Prioritas 1: Pinch-to-zoom 2 jari (terkunci tepat di titik tengah kedua jari)
            if in_interactive_mode {
                let multi_touch = ctx.input(|i| i.multi_touch());
                if let Some(mt) = multi_touch {
                    state.is_pinching = true;
                    state.block_swipe_until_release = true;
                    state.is_dragging = false;
                    state.drag_axis = DragAxis::Undecided;
                    state.drag_offset_x = 0.0;
                    state.drag_vel_x = 0.0;
                    state.anim_offset_x = 0.0;
                    state.anim_vel_x = 0.0;
                    state.slide_anim = None;
                    state.dismiss_drag = Vec2::ZERO;
                    state.dismiss_returning = false;
                    state.is_panning_zoomed = false;
                    state.pan_vel = Vec2::ZERO;
                    state.target_zoom = None;
                    state.target_pan = None;
                    state.last_tap_time = None;
                    state.last_tap_pos = None;

                    let mut eff_delta = if mt.zoom_delta.is_finite() && mt.zoom_delta > 0.0 {
                        mt.zoom_delta.clamp(0.5, 2.0)
                    } else {
                        1.0
                    };
                    if (state.zoom < ZOOM_MIN && eff_delta < 1.0)
                        || (state.zoom > ZOOM_MAX && eff_delta > 1.0)
                    {
                        eff_delta = 1.0 + (eff_delta - 1.0) * 0.35;
                    }
                    let (next_z, next_p) = apply_focal_zoom(
                        base_rect,
                        state.zoom,
                        state.pan,
                        eff_delta,
                        mt.center_pos,
                        mt.translation_delta,
                        ZOOM_RUBBER_MIN,
                        ZOOM_RUBBER_MAX,
                    );
                    state.zoom = next_z;
                    state.pan = next_p;
                    ctx.request_repaint();
                } else if state.is_pinching {
                    state.is_pinching = false;
                    if state.zoom < 1.03 {
                        state.target_zoom = Some(ZOOM_MIN);
                        state.target_pan = Some(Vec2::ZERO);
                    } else if state.zoom > ZOOM_MAX {
                        let clamped = clamp_zoom_pan(base_rect, ZOOM_MAX, state.pan, stage_rect);
                        state.target_zoom = Some(ZOOM_MAX);
                        state.target_pan = Some(clamped);
                    } else {
                        let clamped = clamp_zoom_pan(base_rect, state.zoom, state.pan, stage_rect);
                        if (clamped - state.pan).length() > 0.5 {
                            state.target_pan = Some(clamped);
                        }
                    }
                    ctx.request_repaint();
                } else {
                    let wheel_zoom = ctx.input(|i| {
                        let z = i.zoom_delta();
                        if (z - 1.0).abs() > 0.001 {
                            z
                        } else if !cfg!(target_os = "android") {
                            let sy = i.smooth_scroll_delta.y;
                            if sy.abs() > 0.1 {
                                (1.0 + sy * 0.0025).clamp(0.75, 1.35)
                            } else {
                                1.0
                            }
                        } else {
                            1.0
                        }
                    });
                    if (wheel_zoom - 1.0).abs() > 0.001 {
                        let focal = ctx
                            .input(|i| i.pointer.hover_pos())
                            .unwrap_or(stage_rect.center());
                        let (nz, np) = apply_focal_zoom(
                            base_rect,
                            state.zoom,
                            state.pan,
                            wheel_zoom,
                            focal,
                            Vec2::ZERO,
                            ZOOM_MIN,
                            ZOOM_MAX,
                        );
                        state.zoom = nz;
                        state.pan = clamp_zoom_pan(base_rect, nz, np, stage_rect);
                        state.target_zoom = None;
                        state.target_pan = None;
                        state.pan_vel = Vec2::ZERO;
                        ctx.request_repaint();
                    }
                    if !cfg!(target_os = "android")
                        && state.zoom > 1.02
                        && ctx.input(|i| i.key_pressed(Key::Num0) || i.key_pressed(Key::R))
                    {
                        state.target_zoom = Some(ZOOM_MIN);
                        state.target_pan = Some(Vec2::ZERO);
                        ctx.request_repaint();
                    }
                }

                let any_pointer_down = ctx.input(|i| i.any_touches() || i.pointer.any_down());
                if !any_pointer_down && !stage_resp.dragged() {
                    state.block_swipe_until_release = false;
                }

                // Prioritas 2: Gestur 1 jari (pan saat zoom > 1x, atau geser slide / tarik bawah tutup saat 1x)
                if !state.is_pinching && !state.block_swipe_until_release {
                    if state.zoom > 1.02 {
                        if stage_resp.drag_started() {
                            state.is_panning_zoomed = true;
                            state.target_zoom = None;
                            state.target_pan = None;
                            state.pan_vel = Vec2::ZERO;
                            state.is_dragging = false;
                            state.drag_axis = DragAxis::Undecided;
                            state.drag_offset_x = 0.0;
                        }
                        if stage_resp.dragged() && state.is_panning_zoomed {
                            let delta = stage_resp.drag_delta();
                            let clamped =
                                clamp_zoom_pan(base_rect, state.zoom, state.pan, stage_rect);
                            let resist_x = if (state.pan.x > clamped.x && delta.x > 0.0)
                                || (state.pan.x < clamped.x && delta.x < 0.0)
                            {
                                0.32
                            } else {
                                1.0
                            };
                            let resist_y = if (state.pan.y > clamped.y && delta.y > 0.0)
                                || (state.pan.y < clamped.y && delta.y < 0.0)
                            {
                                0.32
                            } else {
                                1.0
                            };
                            let eff = vec2(delta.x * resist_x, delta.y * resist_y);
                            state.pan += eff;
                            let inst_vel = eff / dt.max(0.004);
                            state.pan_vel = state.pan_vel * 0.55 + inst_vel * 0.45;
                            ctx.request_repaint();
                        }
                        if stage_resp.drag_stopped() && state.is_panning_zoomed {
                            state.is_panning_zoomed = false;
                            let clamped =
                                clamp_zoom_pan(base_rect, state.zoom, state.pan, stage_rect);
                            if (state.pan.x - clamped.x).abs() > 0.5 {
                                state.pan_vel.x = 0.0;
                            }
                            if (state.pan.y - clamped.y).abs() > 0.5 {
                                state.pan_vel.y = 0.0;
                            }
                            ctx.request_repaint();
                        }
                    } else {
                        state.is_panning_zoomed = false;
                        if stage_resp.drag_started() {
                            let cur_x = state.visual_horizontal_offset();
                            state.is_dragging = true;
                            state.drag_axis = if cur_x.abs() > 14.0 && total > 1 {
                                DragAxis::Horizontal
                            } else {
                                DragAxis::Undecided
                            };
                            state.drag_accum = Vec2::ZERO;
                            state.drag_offset_x = cur_x;
                            state.drag_vel_x = 0.0;
                            state.anim_offset_x = 0.0;
                            state.anim_vel_x = 0.0;
                            state.slide_anim = None;
                            state.dismiss_returning = false;
                            state.dismiss_vel_y = 0.0;
                        }
                        if stage_resp.dragged() && state.is_dragging {
                            let delta = stage_resp.drag_delta();
                            if state.drag_axis == DragAxis::Undecided {
                                state.drag_accum += delta;
                                if state.drag_accum.length() >= 6.0 {
                                    if total > 1
                                        && state.drag_accum.x.abs()
                                            >= state.drag_accum.y.abs() * 0.85
                                    {
                                        state.drag_axis = DragAxis::Horizontal;
                                        state.drag_offset_x += state.drag_accum.x;
                                    } else if state.drag_accum.y > 0.0
                                        && state.drag_accum.y > state.drag_accum.x.abs()
                                    {
                                        state.drag_axis = DragAxis::DismissVertical;
                                        state.dismiss_drag += state.drag_accum;
                                    } else if total > 1 {
                                        state.drag_axis = DragAxis::Horizontal;
                                        state.drag_offset_x += state.drag_accum.x;
                                    }
                                    ctx.request_repaint();
                                }
                            } else if state.drag_axis == DragAxis::Horizontal && total > 1 {
                                let dx = delta.x;
                                let at_left_edge =
                                    state.current_index == 0 && state.drag_offset_x + dx > 0.0;
                                let at_right_edge = state.current_index + 1 >= total
                                    && state.drag_offset_x + dx < 0.0;
                                let scale = if at_left_edge || at_right_edge {
                                    0.28
                                } else {
                                    1.0
                                };
                                state.drag_offset_x += dx * scale;
                                let inst_vel = dx / dt.max(0.004);
                                state.drag_vel_x = state.drag_vel_x * 0.55 + inst_vel * 0.45;
                                ctx.request_repaint();
                            } else if state.drag_axis == DragAxis::DismissVertical {
                                let dy_scale = if state.dismiss_drag.y + delta.y < 0.0 {
                                    0.25
                                } else {
                                    1.0
                                };
                                state.dismiss_drag.x += delta.x * 0.85;
                                state.dismiss_drag.y += delta.y * dy_scale;
                                let inst_vy = delta.y / dt.max(0.004);
                                state.dismiss_vel_y = state.dismiss_vel_y * 0.55 + inst_vy * 0.45;
                                ctx.request_repaint();
                            }
                        }
                        if stage_resp.drag_stopped() && state.is_dragging {
                            let axis = state.drag_axis;
                            state.is_dragging = false;
                            state.drag_axis = DragAxis::Undecided;
                            state.drag_accum = Vec2::ZERO;

                            if axis == DragAxis::Horizontal && total > 1 {
                                let threshold = viewport_w * 0.20;
                                let moved_prev = (state.drag_offset_x > threshold
                                    || (state.drag_vel_x > 320.0 && state.drag_offset_x > 20.0))
                                    && state.current_index > 0;
                                let moved_next = (state.drag_offset_x < -threshold
                                    || (state.drag_vel_x < -320.0 && state.drag_offset_x < -20.0))
                                    && state.current_index + 1 < total;
                                if moved_prev {
                                    state.commit_swipe_prev(viewport_w);
                                } else if moved_next {
                                    state.commit_swipe_next(viewport_w);
                                } else {
                                    state.anim_offset_x = state.drag_offset_x;
                                    state.anim_vel_x = state.drag_vel_x.clamp(-1800.0, 1800.0);
                                    state.drag_offset_x = 0.0;
                                    state.drag_vel_x = 0.0;
                                }
                                ctx.request_repaint();
                            } else if axis == DragAxis::DismissVertical {
                                if state.dismiss_drag.y > 105.0 || state.dismiss_vel_y > 460.0 {
                                    if state.selectable {
                                        action = PhotoViewerAction::SelectionChanged {
                                            selected_indexes: state.selected_indexes.clone(),
                                            current_index: state.current_index,
                                        };
                                    }
                                    state.begin_close();
                                    if let TransitionPhase::Closing {
                                        from_rect,
                                        from_uv,
                                        from_backdrop_alpha,
                                        ..
                                    } = state.transition
                                    {
                                        closing_state =
                                            Some((0.0, from_rect, from_uv, from_backdrop_alpha));
                                    }
                                } else {
                                    state.dismiss_returning = true;
                                }
                                ctx.request_repaint();
                            }
                        }
                    }

                    // Prioritas 3: Ketuk 2x pada kanvas foto untuk zoom cepat (1x <-> 2,6x).
                    // Selalu kecualikan zona tepi kiri/kanan pada skala 1x agar tap cepat `>` / `<`
                    // yang mencapai slide terakhir/pertama tidak memicu zoom tak sengaja.
                    if stage_resp.clicked() {
                        if let Some(tap_pos) = stage_resp.interact_pointer_pos() {
                            let on_nav_edge = total > 1
                                && state.zoom <= 1.06
                                && (left_nav_hit.contains(tap_pos)
                                    || right_nav_hit.contains(tap_pos));
                            let in_canvas = !top_rect.contains(tap_pos)
                                && !(state.zoom <= 1.06 && bottom_rect.contains(tap_pos))
                                && !on_nav_edge;

                            if in_canvas {
                                let is_double = state
                                    .last_tap_time
                                    .zip(state.last_tap_pos)
                                    .is_some_and(|(prev_t, prev_p)| {
                                        (now - prev_t) <= DOUBLE_TAP_MAX_DELAY_SECS
                                            && (tap_pos - prev_p).length() <= DOUBLE_TAP_MAX_DIST_DP
                                    });
                                if is_double {
                                    state.trigger_double_tap_zoom(tap_pos, base_rect, stage_rect);
                                    state.last_tap_time = None;
                                    state.last_tap_pos = None;
                                    ctx.request_repaint();
                                } else {
                                    state.last_tap_time = Some(now);
                                    state.last_tap_pos = Some(tap_pos);
                                }
                            }
                        }
                    }
                }

                // Langkah fisika 60 FPS: animasi zoom ketuk 2x, pegas batas pinch, & inersia pan
                if !state.is_pinching && (state.target_zoom.is_some() || state.target_pan.is_some())
                {
                    let alpha = 1.0 - (-18.0 * dt).exp();
                    let mut animating = false;
                    if let Some(tz) = state.target_zoom {
                        state.zoom += (tz - state.zoom) * alpha;
                        if (tz - state.zoom).abs() <= 0.004 {
                            state.zoom = tz;
                            state.target_zoom = None;
                        } else {
                            animating = true;
                        }
                    }
                    if let Some(tp) = state.target_pan {
                        state.pan += (tp - state.pan) * alpha;
                        if (tp - state.pan).length() <= 0.4 {
                            state.pan = tp;
                            state.target_pan = None;
                        } else {
                            animating = true;
                        }
                    }
                    if state.target_zoom.is_none() && state.zoom <= 1.005 {
                        state.zoom = ZOOM_MIN;
                        state.pan = Vec2::ZERO;
                        state.target_pan = None;
                    }
                    if animating {
                        ctx.request_repaint();
                    }
                } else if !state.is_pinching && !state.is_panning_zoomed && state.zoom > 1.02 {
                    let mut animating = false;
                    if state.pan_vel.length() > 8.0 {
                        state.pan += state.pan_vel * dt;
                        state.pan_vel *= (-10.5 * dt).exp();
                        animating = true;
                    } else {
                        state.pan_vel = Vec2::ZERO;
                    }
                    let clamped = clamp_zoom_pan(base_rect, state.zoom, state.pan, stage_rect);
                    if (clamped - state.pan).length() > 0.4 {
                        let spring = 1.0 - (-18.0 * dt).exp();
                        state.pan += (clamped - state.pan) * spring;
                        if (state.pan.x - clamped.x).abs() > 0.5 {
                            state.pan_vel.x *= 0.4;
                        }
                        if (state.pan.y - clamped.y).abs() > 0.5 {
                            state.pan_vel.y *= 0.4;
                        }
                        animating = true;
                    } else {
                        state.pan = clamped;
                    }
                    if animating {
                        ctx.request_repaint();
                    }
                }
            }

            // Hitung opasitas latar belakang & kontrol untuk setiap fase (buka/tutup/tarik-bawah)
            let dismiss_p = (state.dismiss_drag.y.max(0.0) / 260.0).clamp(0.0, 1.0);
            let backdrop_alpha = if let Some(open_p) = opening_progress {
                open_p
            } else if let Some((close_p, _, _, from_bg_a)) = closing_state {
                (from_bg_a * (1.0 - close_p)).clamp(0.0, 1.0)
            } else if dismiss_p > 0.001 {
                (1.0 - dismiss_p * 0.72).clamp(0.15, 1.0)
            } else {
                1.0
            };
            state.last_backdrop_alpha = backdrop_alpha;

            // Latar belakang hitam pekat penuh lewat `Mesh` 2-segitiga murni pada `clip_rect`
            // terpisah (`expand(1.0)`) agar `egui` tidak menggabungkannya dengan mesh modal di
            // belakangnya, sehingga saat 100% buram langsung memicu occluder skip -> 60 FPS!
            let bg_a = (backdrop_alpha * 255.0).round().clamp(0.0, 255.0) as u8;
            if bg_a > 0 {
                let bg_painter = painter.with_clip_rect(stage_rect.expand(1.0));
                let mut bg_mesh = Mesh::default();
                bg_mesh.add_rect_with_uv(
                    stage_rect.expand(2.0),
                    Rect::from_min_max(pos2(0.0, 0.0), pos2(0.0, 0.0)),
                    Color32::from_rgba_unmultiplied(0, 0, 0, bg_a),
                );
                bg_painter.add(egui::Shape::mesh(bg_mesh));
            }

            let offset_x = state.visual_horizontal_offset();
            let zooming_active =
                state.is_zoomed() || state.is_pinching || (state.zoom - ZOOM_MIN).abs() > 0.005;
            let full_uv = Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0));

            // Render foto: fase Opening / Closing / Tarik-bawah / Zoom / Pager 3-slide
            if let Some((close_p, from_rect, from_uv, _)) = closing_state {
                let idx = state.current_index;
                let tex = state.textures.get(&idx).or_else(|| {
                    state
                        .items
                        .get(idx)
                        .and_then(|item| item.remote_url.as_deref())
                        .and_then(|url| thumbnails.get_cached(url))
                });
                if let Some(tex) = tex {
                    let (cur_rect, cur_uv, tint) = if let Some(orig) = state.origin_rect {
                        let to_uv = cover_uv_rect(tex.size(), orig.width(), orig.height());
                        (
                            lerp_rect(from_rect, orig, close_p),
                            lerp_rect(from_uv, to_uv, close_p),
                            Color32::WHITE,
                        )
                    } else {
                        let scale = 1.0 - close_p * 0.14;
                        let shrunk =
                            Rect::from_center_size(from_rect.center(), from_rect.size() * scale);
                        (
                            shrunk,
                            from_uv,
                            Color32::WHITE.gamma_multiply(1.0 - close_p),
                        )
                    };
                    paint_clipped_photo(&painter, tex.id(), cur_rect, cur_uv, stage_rect, tint);
                }
            } else if let Some(open_p) = opening_progress {
                let idx = state.current_index;
                let tex = state.textures.get(&idx).or_else(|| {
                    state
                        .items
                        .get(idx)
                        .and_then(|item| item.remote_url.as_deref())
                        .and_then(|url| thumbnails.get_cached(url))
                });
                if let Some(tex) = tex {
                    let fit_rect = aspect_fit_rect(tex.size(), photo_bounds);
                    let (cur_rect, cur_uv, tint) = if let Some(orig) = state.origin_rect {
                        let from_uv = cover_uv_rect(tex.size(), orig.width(), orig.height());
                        (
                            lerp_rect(orig, fit_rect, open_p),
                            lerp_rect(from_uv, full_uv, open_p),
                            Color32::WHITE,
                        )
                    } else {
                        let scale = 0.90 + 0.10 * open_p;
                        let grown =
                            Rect::from_center_size(fit_rect.center(), fit_rect.size() * scale);
                        (
                            grown,
                            full_uv,
                            Color32::WHITE.gamma_multiply((0.35 + 0.65 * open_p).min(1.0)),
                        )
                    };
                    state.last_active_rect = Some(cur_rect);
                    state.last_active_uv = cur_uv;
                    paint_clipped_photo(&painter, tex.id(), cur_rect, cur_uv, stage_rect, tint);
                }
            } else {
                let single_slide_mode =
                    zooming_active || dismiss_p > 0.001 || state.dismiss_returning;
                let slide_rels: &[isize] = if single_slide_mode { &[0] } else { &[-1, 0, 1] };

                for &rel in slide_rels {
                    let target_i = state.current_index as isize + rel;
                    if target_i < 0 || target_i >= total as isize {
                        continue;
                    }
                    let idx = target_i as usize;
                    let slide_shift = if single_slide_mode {
                        0.0
                    } else {
                        rel as f32 * stride + offset_x
                    };
                    if slide_shift.abs() > viewport_w + SLIDE_GUTTER + 8.0 {
                        continue;
                    }
                    let slide_bounds = photo_bounds.translate(vec2(slide_shift, 0.0));
                    let hd_tex = state.textures.get(&idx);
                    let fallback_thumb = state
                        .items
                        .get(idx)
                        .and_then(|item| item.remote_url.as_deref())
                        .and_then(|url| thumbnails.get_cached(url));

                    if let Some(tex) = hd_tex.or(fallback_thumb) {
                        let fit_rect = aspect_fit_rect(tex.size(), slide_bounds);
                        let img_rect = if rel == 0 && zooming_active {
                            compute_zoomed_rect(fit_rect, state.zoom, state.pan)
                        } else if rel == 0 && (dismiss_p > 0.001 || state.dismiss_returning) {
                            let s = 1.0 - dismiss_p * 0.26;
                            Rect::from_center_size(
                                fit_rect.center() + state.dismiss_drag,
                                fit_rect.size() * s,
                            )
                        } else {
                            fit_rect
                        };
                        if rel == 0 {
                            state.last_active_rect = Some(img_rect);
                            state.last_active_uv = full_uv;
                        }
                        paint_clipped_photo(
                            &painter,
                            tex.id(),
                            img_rect,
                            full_uv,
                            stage_rect,
                            Color32::WHITE,
                        );
                    } else if state.failed.contains(&idx) {
                        painter.text(
                            slide_bounds.center(),
                            Align2::CENTER_CENTER,
                            "Gagal memuat gambar",
                            FontId::proportional(14.0),
                            Color32::from_rgb(0xA1, 0xAB, 0xB8),
                        );
                    } else {
                        let angle = (now * 5.0) as f32;
                        paint_refresh_icon(
                            &painter,
                            Rect::from_center_size(slide_bounds.center(), vec2(26.0, 26.0)),
                            Color32::from_rgb(0x00, 0xC1, 0xCD),
                            angle,
                        );
                        ctx.request_repaint();
                    }
                }
            }

            // Opasitas mulus elemen kontrol (top bar, tombol panah `<`/`>`, bilah bawah)
            let chrome_alpha = if let Some(open_p) = opening_progress {
                ((open_p - 0.22) / 0.78).clamp(0.0, 1.0)
            } else if closing_state.is_some() {
                0.0
            } else if dismiss_p > 0.001 {
                (1.0 - dismiss_p * 3.5).clamp(0.0, 1.0)
            } else {
                1.0
            };

            let hide_side_and_bottom =
                state.zoom > 1.06 || state.is_pinching || chrome_alpha <= 0.02;
            let hide_top_bar = state.is_pinching || chrome_alpha <= 0.02;
            let arrow_drag_fade = if state.is_dragging && state.drag_axis == DragAxis::Horizontal {
                (1.0 - (state.drag_offset_x.abs() / 64.0)).clamp(0.0, 1.0)
            } else {
                1.0
            };

            // 2. Bilah atas transparan gelap: tombol kembali (<), penghitung 1/N, dan ceklis Pilih
            if !hide_top_bar {
                painter.rect_filled(
                    top_rect,
                    CornerRadius::ZERO,
                    Color32::from_rgba_unmultiplied(0, 0, 0, (175.0 * chrome_alpha).round() as u8),
                );

                let bar_center_y = stage_rect.top() + safe_top + 28.0;
                let back_rect = Rect::from_center_size(
                    pos2(stage_rect.left() + 30.0, bar_center_y),
                    vec2(44.0, 44.0),
                );
                let back_resp = ui.interact(
                    back_rect,
                    Id::new("simpan_photo_viewer_back"),
                    Sense::click(),
                );
                if back_resp.is_pointer_button_down_on() {
                    painter.circle_filled(
                        back_rect.center(),
                        20.0,
                        Color32::from_rgba_unmultiplied(255, 255, 255, 36),
                    );
                }
                paint_chevron_icon(
                    &painter,
                    back_rect.center(),
                    10.0,
                    true,
                    Color32::WHITE.gamma_multiply(chrome_alpha),
                );
                if back_resp.clicked() && in_interactive_mode {
                    if state.selectable {
                        action = PhotoViewerAction::SelectionChanged {
                            selected_indexes: state.selected_indexes.clone(),
                            current_index: state.current_index,
                        };
                    }
                    state.begin_close();
                    ctx.request_repaint();
                    return;
                }

                let header_label = if total > 1 {
                    format!("{}/{total}", state.current_index + 1)
                } else if !state.title.trim().is_empty() {
                    state.title.trim().to_string()
                } else {
                    "Foto".to_string()
                };

                let right_reserved = if state.selectable { 116.0 } else { 20.0 };
                let title_clip = Rect::from_min_max(
                    pos2(back_rect.right() + 6.0, top_rect.top() + safe_top),
                    pos2(
                        (stage_rect.right() - right_reserved).max(back_rect.right() + 60.0),
                        top_rect.bottom(),
                    ),
                );
                painter.with_clip_rect(title_clip).text(
                    pos2(back_rect.right() + 8.0, bar_center_y),
                    Align2::LEFT_CENTER,
                    &header_label,
                    FontId::proportional(17.0),
                    Color32::from_rgb(0xF3, 0xF4, 0xF6).gamma_multiply(chrome_alpha),
                );

                // Tombol ceklis "Pilih" / "Dipilih" (hanya saat dibuka dari modal Opsi Unduhan)
                if state.selectable {
                    let is_checked = state.selected_indexes.contains(&state.current_index);
                    let pill_label = if is_checked { "Dipilih" } else { "Pilih" };
                    let pill_w = if is_checked { 92.0 } else { 82.0 };
                    let check_hit = Rect::from_center_size(
                        pos2(stage_rect.right() - pill_w * 0.5 - 14.0, bar_center_y),
                        vec2(pill_w + 8.0, 44.0),
                    );
                    let check_resp = ui.interact(
                        check_hit,
                        Id::new("simpan_photo_viewer_select_toggle"),
                        Sense::click(),
                    );
                    let pill_rect = Rect::from_center_size(check_hit.center(), vec2(pill_w, 34.0));
                    let (pill_fill, fg_col) = if is_checked {
                        let bg = if check_resp.is_pointer_button_down_on() {
                            Color32::from_rgb(0x00, 0xA5, 0xB0)
                        } else {
                            Color32::from_rgb(0x00, 0xC1, 0xCD)
                        };
                        (
                            bg.gamma_multiply(chrome_alpha),
                            Color32::from_rgb(0x06, 0x13, 0x17).gamma_multiply(chrome_alpha),
                        )
                    } else {
                        let bg = if check_resp.is_pointer_button_down_on() {
                            Color32::from_rgb(0x32, 0x39, 0x48)
                        } else {
                            Color32::from_rgba_unmultiplied(37, 42, 53, 225)
                        };
                        (
                            bg.gamma_multiply(chrome_alpha),
                            Color32::from_rgb(0xF3, 0xF4, 0xF6).gamma_multiply(chrome_alpha),
                        )
                    };
                    painter.rect_filled(pill_rect, CornerRadius::same(17), pill_fill);
                    if !is_checked {
                        painter.rect_stroke(
                            pill_rect,
                            CornerRadius::same(17),
                            Stroke::new(
                                1.0_f32,
                                Color32::from_rgba_unmultiplied(255, 255, 255, 50)
                                    .gamma_multiply(chrome_alpha),
                            ),
                            StrokeKind::Inside,
                        );
                    }

                    let box_rect = Rect::from_center_size(
                        pos2(pill_rect.left() + 17.0, pill_rect.center().y),
                        vec2(16.0, 16.0),
                    );
                    if is_checked {
                        painter.rect_stroke(
                            box_rect,
                            CornerRadius::same(4),
                            Stroke::new(1.4_f32, fg_col),
                            StrokeKind::Inside,
                        );
                        paint_icon(
                            &painter,
                            Rect::from_center_size(box_rect.center(), vec2(11.0, 11.0)),
                            IconKind::Check,
                            fg_col,
                        );
                    } else {
                        painter.rect_stroke(
                            box_rect,
                            CornerRadius::same(4),
                            Stroke::new(
                                1.5_f32,
                                Color32::from_rgb(0xA1, 0xAB, 0xB8).gamma_multiply(chrome_alpha),
                            ),
                            StrokeKind::Inside,
                        );
                    }
                    painter.text(
                        pos2(box_rect.right() + 7.0, pill_rect.center().y),
                        Align2::LEFT_CENTER,
                        pill_label,
                        FontId::proportional(13.0),
                        fg_col,
                    );

                    if check_resp.clicked()
                        && in_interactive_mode
                        && state.toggle_current_selection()
                    {
                        action = PhotoViewerAction::SelectionChanged {
                            selected_indexes: state.selected_indexes.clone(),
                            current_index: state.current_index,
                        };
                    }
                }
            }

            // 3. Tombol panah kiri & kanan sebagai petunjuk navigasi antar gambar (58x68 dp responsif)
            let side_alpha = chrome_alpha * arrow_drag_fade;
            if total > 1 && !hide_side_and_bottom && side_alpha > 0.02 {
                if state.current_index > 0 {
                    let left_pressed = state.nav_flash_left_until.is_some_and(|t| now < t);
                    if left_pressed {
                        ctx.request_repaint();
                    }
                    paint_nav_arrow_circle(
                        &painter,
                        left_nav_hit.center(),
                        true,
                        left_pressed,
                        side_alpha,
                    );
                }

                if state.current_index + 1 < total {
                    let right_pressed = state.nav_flash_right_until.is_some_and(|t| now < t);
                    if right_pressed {
                        ctx.request_repaint();
                    }
                    paint_nav_arrow_circle(
                        &painter,
                        right_nav_hit.center(),
                        false,
                        right_pressed,
                        side_alpha,
                    );
                }
            }

            // 4. Bilah indikator bawah (titik halaman atau bar posisi + jumlah foto dipilih)
            if !hide_side_and_bottom {
                painter.rect_filled(
                    bottom_rect,
                    CornerRadius::ZERO,
                    Color32::from_rgba_unmultiplied(0, 0, 0, (155.0 * chrome_alpha).round() as u8),
                );

                let indicator_y = stage_rect.bottom() - safe_bottom - 24.0;
                let selected_count = state.selected_indexes.len();

                if total > 1 && total <= 12 {
                    let dots_y = if state.selectable && selected_count > 0 {
                        indicator_y + 6.0
                    } else {
                        indicator_y
                    };
                    if state.selectable && selected_count > 0 {
                        painter.text(
                            pos2(stage_rect.center().x, indicator_y - 12.0),
                            Align2::CENTER_CENTER,
                            format!("{selected_count} foto dipilih"),
                            FontId::proportional(12.5),
                            Color32::from_rgb(0x22, 0xD3, 0xEE).gamma_multiply(chrome_alpha),
                        );
                    }
                    let gap = 7.0_f32;
                    let active_w = 18.0_f32;
                    let dot_w = 6.0_f32;
                    let total_w = active_w + (total - 1) as f32 * dot_w + (total - 1) as f32 * gap;
                    let mut x = stage_rect.center().x - total_w * 0.5;
                    for idx in 0..total {
                        let is_cur = idx == state.current_index;
                        let is_sel = state.selectable && state.selected_indexes.contains(&idx);
                        let w = if is_cur { active_w } else { dot_w };
                        let r = Rect::from_min_size(pos2(x, dots_y - 3.0), vec2(w, 6.0));
                        let col = if is_cur {
                            Color32::from_rgb(0x00, 0xC1, 0xCD)
                        } else if is_sel {
                            Color32::from_rgba_unmultiplied(0, 193, 205, 175)
                        } else {
                            Color32::from_rgba_unmultiplied(255, 255, 255, 115)
                        };
                        painter.rect_filled(
                            r,
                            CornerRadius::same(3),
                            col.gamma_multiply(chrome_alpha),
                        );
                        x += w + gap;
                    }
                } else if total > 12 {
                    let track_w = 160.0_f32;
                    let track = Rect::from_center_size(
                        pos2(stage_rect.center().x, indicator_y + 6.0),
                        vec2(track_w, 4.0),
                    );
                    painter.rect_filled(
                        track,
                        CornerRadius::same(2),
                        Color32::from_rgba_unmultiplied(255, 255, 255, 65)
                            .gamma_multiply(chrome_alpha),
                    );
                    let frac = (state.current_index + 1) as f32 / total as f32;
                    let fill = Rect::from_min_size(track.min, vec2((track_w * frac).max(8.0), 4.0));
                    painter.rect_filled(
                        fill,
                        CornerRadius::same(2),
                        Color32::from_rgb(0x00, 0xC1, 0xCD).gamma_multiply(chrome_alpha),
                    );
                    let caption = if state.selectable && selected_count > 0 {
                        format!(
                            "Slide {} dari {total} · {selected_count} dipilih",
                            state.current_index + 1
                        )
                    } else {
                        format!("Slide {} dari {total}", state.current_index + 1)
                    };
                    painter.text(
                        pos2(stage_rect.center().x, indicator_y - 10.0),
                        Align2::CENTER_CENTER,
                        caption,
                        FontId::proportional(12.5),
                        Color32::from_rgb(0xD1, 0xD5, 0xDB).gamma_multiply(chrome_alpha),
                    );
                } else if !state.title.trim().is_empty() {
                    let cap_clip = Rect::from_min_max(
                        pos2(stage_rect.left() + 20.0, bottom_rect.top()),
                        pos2(stage_rect.right() - 20.0, stage_rect.bottom() - safe_bottom),
                    );
                    painter.with_clip_rect(cap_clip).text(
                        pos2(stage_rect.center().x, indicator_y),
                        Align2::CENTER_CENTER,
                        state.title.trim(),
                        FontId::proportional(13.0),
                        Color32::from_rgb(0xD1, 0xD5, 0xDB).gamma_multiply(chrome_alpha),
                    );
                }
            }
        });

    state.was_animating = !matches!(state.transition, TransitionPhase::Open)
        || state.is_dragging
        || state.is_pinching
        || state.is_panning_zoomed
        || state.slide_anim.is_some()
        || state.anim_offset_x.abs() > 0.35
        || state.anim_vel_x.abs() > 6.0
        || state.dismiss_returning
        || state.target_zoom.is_some()
        || state.target_pan.is_some()
        || state.pan_vel.length() > 8.0;

    action
}

fn paint_nav_arrow_circle(painter: &Painter, center: Pos2, left: bool, pressed: bool, alpha: f32) {
    let fill = if pressed {
        Color32::from_rgba_unmultiplied(45, 52, 66, 225)
    } else {
        Color32::from_rgba_unmultiplied(18, 22, 30, 185)
    };
    painter.circle_filled(center, 21.0, fill.gamma_multiply(alpha));
    painter.circle_stroke(
        center,
        21.0,
        Stroke::new(
            1.0_f32,
            Color32::from_rgba_unmultiplied(255, 255, 255, 55).gamma_multiply(alpha),
        ),
    );
    paint_chevron_icon(
        painter,
        center,
        8.5,
        left,
        Color32::from_rgb(0xF3, 0xF4, 0xF6).gamma_multiply(alpha),
    );
}

fn paint_chevron_icon(painter: &Painter, center: Pos2, half: f32, left: bool, color: Color32) {
    let dx = half * 0.52;
    let pts = if left {
        vec![
            pos2(center.x + dx, center.y - half),
            pos2(center.x - dx, center.y),
            pos2(center.x + dx, center.y + half),
        ]
    } else {
        vec![
            pos2(center.x - dx, center.y - half),
            pos2(center.x + dx, center.y),
            pos2(center.x - dx, center.y + half),
        ]
    };
    painter.add(egui::Shape::Path(egui::epaint::PathShape::line(
        pts,
        Stroke::new(2.2_f32, color),
    )));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_items(n: usize) -> Vec<GalleryPhotoItem> {
        (1..=n)
            .map(|i| GalleryPhotoItem {
                local_path: Some(format!("content://media/external/downloads/{i}")),
                remote_url: Some(format!("https://cdn.example/slide_{i}.jpg")),
            })
            .collect()
    }

    #[test]
    fn photo_viewer_navigation_clamps_at_edges_and_resets_on_close() {
        let mut viewer = PhotoViewerState::new();
        let origin = Rect::from_min_size(pos2(16.0, 200.0), vec2(68.0, 92.0));
        viewer.open_gallery("Album Gunung".to_string(), sample_items(3), 0, Some(origin));
        assert!(viewer.open);
        assert_eq!(viewer.current_index, 0);
        assert_eq!(viewer.origin_rect, Some(origin));
        assert!(!viewer.go_prev(360.0));

        assert!(viewer.go_next(360.0));
        assert_eq!(viewer.current_index, 1);
        assert!(viewer.visual_horizontal_offset() > 100.0);
        assert!(viewer.visual_horizontal_offset() < 378.0);

        // Tap cepat beruntun tidak boleh menumpuk offset melebihi 1x lebar layar (bebas layar hitam)
        assert!(viewer.go_next_at(360.0, Some(1.0)));
        assert_eq!(viewer.current_index, 2);
        assert!(viewer.visual_horizontal_offset() > 0.0);
        assert!(viewer.visual_horizontal_offset() < 200.0);
        assert!(!viewer.go_next(360.0));

        assert!(viewer.go_prev(360.0));
        assert_eq!(viewer.current_index, 1);

        assert!(viewer.begin_close());
        assert!(viewer.is_closing());
        assert!(!viewer.begin_close());

        viewer.close();
        assert!(!viewer.open);
        assert!(viewer.items.is_empty());
        assert!(viewer.textures.is_empty());
    }

    #[test]
    fn selectable_viewer_toggles_favorites_and_prioritizes_wide_preload_window() {
        let mut viewer = PhotoViewerState::new();
        viewer.open_gallery_selectable(
            "Album 10 Slide".to_string(),
            sample_items(10),
            2,
            HashSet::from([0]),
            None,
        );
        assert!(viewer.selectable);
        assert_eq!(viewer.current_index, 2);
        assert_eq!(
            viewer.prioritized_preload_indices(),
            vec![2, 3, 1, 4, 5, 0, 6]
        );

        assert!(viewer.toggle_current_selection());
        assert!(viewer.selected_indexes.contains(&2));
        viewer.go_next(360.0);
        viewer.go_next(360.0);
        viewer.go_next(360.0);
        assert_eq!(viewer.current_index, 5);
        assert!(viewer.toggle_current_selection());
        assert_eq!(viewer.selected_indexes, HashSet::from([0, 2, 5]));

        assert!(viewer.toggle_current_selection());
        assert_eq!(viewer.selected_indexes, HashSet::from([0, 2]));
    }

    #[test]
    fn aspect_fit_rect_preserves_portrait_and_landscape_without_cropping() {
        let screen = Rect::from_min_size(pos2(0.0, 0.0), vec2(360.0, 640.0));
        let portrait = aspect_fit_rect([1080, 1920], screen);
        assert!((portrait.width() - 360.0).abs() < 0.5);
        assert!((portrait.height() - 640.0).abs() < 0.5);

        let landscape = aspect_fit_rect([1920, 1080], screen);
        assert!((landscape.width() - 360.0).abs() < 0.5);
        assert!((landscape.height() - 202.5).abs() < 0.5);
    }

    #[test]
    fn focal_pinch_zoom_pins_finger_midpoint_and_clamps_pan_edges() {
        let viewport = Rect::from_min_size(pos2(0.0, 0.0), vec2(360.0, 796.0));
        let base_rect = Rect::from_center_size(pos2(180.0, 398.0), vec2(360.0, 480.0));
        let focal = pos2(100.0, 298.0);

        let (z2, p2) = apply_focal_zoom(
            base_rect,
            1.0,
            Vec2::ZERO,
            2.0,
            focal,
            Vec2::ZERO,
            ZOOM_MIN,
            ZOOM_MAX,
        );
        assert!((z2 - 2.0).abs() < 0.001);
        let zoomed_rect = compute_zoomed_rect(base_rect, z2, p2);
        let orig_u = (focal.x - base_rect.left()) / base_rect.width();
        let orig_v = (focal.y - base_rect.top()) / base_rect.height();
        let mapped_x = zoomed_rect.left() + orig_u * zoomed_rect.width();
        let mapped_y = zoomed_rect.top() + orig_v * zoomed_rect.height();
        assert!((mapped_x - focal.x).abs() < 0.01);
        assert!((mapped_y - focal.y).abs() < 0.01);

        let clamped_far = clamp_zoom_pan(base_rect, 2.0, vec2(999.0, -999.0), viewport);
        let clamped_rect = compute_zoomed_rect(base_rect, 2.0, clamped_far);
        assert!((clamped_rect.left() - viewport.left()).abs() < 0.05);
        assert!((clamped_rect.bottom() - viewport.bottom()).abs() < 0.05);
    }

    #[test]
    fn double_tap_zoom_toggles_and_slide_switch_resets_zoom() {
        let viewport = Rect::from_min_size(pos2(0.0, 0.0), vec2(360.0, 796.0));
        let base_rect = Rect::from_center_size(pos2(180.0, 398.0), vec2(360.0, 480.0));
        let mut viewer = PhotoViewerState::new();
        viewer.open_gallery("Album".to_string(), sample_items(3), 0, None);

        viewer.trigger_double_tap_zoom(pos2(90.0, 300.0), base_rect, viewport);
        assert_eq!(viewer.target_zoom, Some(DOUBLE_TAP_ZOOM));
        assert!(viewer.is_zoomed());

        viewer.zoom = DOUBLE_TAP_ZOOM;
        viewer.pan = viewer.target_pan.unwrap_or(Vec2::ZERO);
        viewer.target_zoom = None;
        viewer.target_pan = None;
        viewer.trigger_double_tap_zoom(pos2(180.0, 400.0), base_rect, viewport);
        assert_eq!(viewer.target_zoom, Some(ZOOM_MIN));
        assert_eq!(viewer.target_pan, Some(Vec2::ZERO));

        viewer.zoom = 3.2;
        viewer.pan = vec2(80.0, -60.0);
        assert!(viewer.go_next(360.0));
        assert!((viewer.zoom - ZOOM_MIN).abs() < 0.001);
        assert_eq!(viewer.pan, Vec2::ZERO);
    }

    #[test]
    fn clipped_photo_uv_and_hero_curves_interpolate_smoothly() {
        let viewport = Rect::from_min_size(pos2(0.0, 0.0), vec2(360.0, 796.0));
        let zoomed = Rect::from_center_size(pos2(180.0, 398.0), vec2(1440.0, 1920.0));
        let full_uv = Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0));
        let (vis, uv) = compute_clipped_photo_rect_and_uv(zoomed, full_uv, viewport)
            .expect("iris layar harus tersedia");
        assert_eq!(vis, viewport);
        assert!((uv.left() - 0.375).abs() < 0.002);
        assert!((uv.right() - 0.625).abs() < 0.002);
        assert!(uv.top() > 0.25 && uv.bottom() < 0.75);

        assert_eq!(ease_out_quart(0.0), 0.0);
        assert_eq!(ease_out_quart(1.0), 1.0);
        assert!(ease_out_quart(0.5) > 0.9);
        assert_eq!(ease_out_cubic(0.0), 0.0);
        assert_eq!(ease_out_cubic(1.0), 1.0);

        let a = Rect::from_min_size(pos2(10.0, 20.0), vec2(60.0, 80.0));
        let b = Rect::from_min_size(pos2(0.0, 100.0), vec2(360.0, 480.0));
        let mid = lerp_rect(a, b, 0.5);
        assert!((mid.min.x - 5.0).abs() < 0.01);
        assert!((mid.max.x - 215.0).abs() < 0.01);
    }
}
