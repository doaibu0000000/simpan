//! Penampil galeri foto layar penuh bawaan Simpan (murni Rust + `egui`).
//!
//! Fitur utama:
//! - Tampilan layar penuh gelap (`#000000`) bergaya Galeri HP dengan foto HD tajam (`1600 px`).
//! - Preload paralel jendela geser (`-2..=+4`, hingga 7 tekstur HD aktif) agar perpindahan slide
//!   kiri/kanan terasa instan realtime (0 ms) tanpa jeda layar hitam, lalu seluruh tekstur langsung
//!   dilepas seketika saat penampil ditutup.
//! - Membaca langsung berkas lokal (`content://` MediaStore via JNI atau path disk) secara offline
//!   dengan fallback otomatis ke URL HTTPS Keep-Alive bila belum selesai diunduh.
//! - Pinch-to-zoom 2 jari (hingga 5x) yang terkunci presisi di titik tengah kedua jari, ketuk 2x
//!   untuk zoom cepat (`1x <-> 2,6x`), pan/geser bebas 60 FPS saat diperbesar dengan inersia mulus
//!   dan pegas lembut di tepi, geser kiri/kanan antar slide pada skala 1x, tombol panah (`<` / `>`),
//!   counter `1/N`, indikator titik/bar, serta tombol ceklis `Pilih` / `Dipilih` yang tersinkronisasi
//!   langsung dengan daftar pilihan unduhan di modal `Opsi Unduhan`.

use std::collections::{HashMap, HashSet};
use std::sync::{mpsc, Arc};
use std::time::Duration;

use egui::epaint::RectShape;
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
use crate::ui::thumbnails::ThumbnailCache;

/// Sisi terpanjang tekstur HD di penampil layar penuh (1600 px: foto potret 3:4 menjadi
/// 1200x1600 yang melampaui lebar layar 1080 px sehingga tetap tajam meski di-zoom 2x-4x,
/// sekaligus tetap ringan didekode dan hemat RAM tanpa piramida mipmap CPU).
const LIGHTBOX_MAX_EDGE: u32 = 1600;
/// Batas ukuran berkas gambar HD maksimum yang aman dibaca ke memori (16 MB).
const LIGHTBOX_MAX_BYTES: usize = 16 * 1024 * 1024;
const LIGHTBOX_TIMEOUT: Duration = Duration::from_secs(12);
/// Jarak antar foto saat menggeser kiri/kanan.
const SLIDE_GUTTER: f32 = 18.0;
/// Jendela preload slide di sekitar foto aktif (`-2..=+4` = maks 7 tekstur HD siap instan).
const PRELOAD_BEHIND: usize = 2;
const PRELOAD_AHEAD: usize = 4;
const MAX_PARALLEL_HD_LOADS: usize = 6;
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

    drag_offset_x: f32,
    drag_vel_x: f32,
    is_dragging: bool,
    anim_offset_x: f32,
    last_frame_time: Option<f64>,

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
            drag_offset_x: 0.0,
            drag_vel_x: 0.0,
            is_dragging: false,
            anim_offset_x: 0.0,
            last_frame_time: None,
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

    /// Membuka penampil galeri hanya-baca (mis. dari kartu hasil unduhan di beranda).
    pub fn open_gallery(
        &mut self,
        title: String,
        items: Vec<GalleryPhotoItem>,
        start_index: usize,
    ) {
        self.open_internal(title, items, start_index, false, HashSet::new());
    }

    /// Membuka penampil galeri dengan mode ceklis aktif (dari modal `Opsi Unduhan`) sehingga
    /// pengguna bisa melihat gambar layar penuh sambil menandai foto yang ingin diunduh.
    pub fn open_gallery_selectable(
        &mut self,
        title: String,
        items: Vec<GalleryPhotoItem>,
        start_index: usize,
        selected_indexes: HashSet<usize>,
    ) {
        self.open_internal(title, items, start_index, true, selected_indexes);
    }

    fn open_internal(
        &mut self,
        title: String,
        items: Vec<GalleryPhotoItem>,
        start_index: usize,
        selectable: bool,
        selected_indexes: HashSet<usize>,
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
        self.drag_offset_x = 0.0;
        self.drag_vel_x = 0.0;
        self.is_dragging = false;
        self.anim_offset_x = 0.0;
        self.last_frame_time = None;
        self.reset_zoom();
        self.open = true;
    }

    /// Menutup penampil dan langsung melepas seluruh tekstur HD dari RAM GPU.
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
        self.drag_offset_x = 0.0;
        self.drag_vel_x = 0.0;
        self.is_dragging = false;
        self.anim_offset_x = 0.0;
        self.last_frame_time = None;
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

    /// Menjalankan animasi zoom ketuk 2x (1x -> 2,6x tepat di titik ketukan, atau 2,6x -> 1x).
    pub fn trigger_double_tap_zoom(&mut self, tap_pos: Pos2, base_rect: Rect, viewport: Rect) {
        self.pan_vel = Vec2::ZERO;
        self.is_panning_zoomed = false;
        self.is_dragging = false;
        self.drag_offset_x = 0.0;
        self.drag_vel_x = 0.0;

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

    /// Berpindah ke foto sebelumnya dengan animasi geser mulus.
    pub fn go_prev(&mut self, viewport_w: f32) -> bool {
        if self.current_index == 0 {
            return false;
        }
        let stride = viewport_w.max(240.0) + SLIDE_GUTTER;
        self.current_index -= 1;
        self.anim_offset_x = self.drag_offset_x - stride;
        self.drag_offset_x = 0.0;
        self.drag_vel_x = 0.0;
        self.reset_zoom();
        self.evict_distant_textures();
        true
    }

    /// Berpindah ke foto berikutnya dengan animasi geser mulus.
    pub fn go_next(&mut self, viewport_w: f32) -> bool {
        if self.current_index + 1 >= self.items.len() {
            return false;
        }
        let stride = viewport_w.max(240.0) + SLIDE_GUTTER;
        self.current_index += 1;
        self.anim_offset_x = self.drag_offset_x + stride;
        self.drag_offset_x = 0.0;
        self.drag_vel_x = 0.0;
        self.reset_zoom();
        self.evict_distant_textures();
        true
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

    /// Mendekode foto aktif secara instan (< 20 ms) sebelum frame pertama digambar apabila
    /// byte mentahnya sudah berada di RAM cache bersama atau penyimpanan lokal, sehingga
    /// penampil layar penuh langsung tampil jernih HD tanpa jeda gambar buram.
    fn try_decode_current_from_fast_source(&mut self, ctx: &Context) {
        let idx = self.current_index;
        if self.textures.contains_key(&idx) || self.failed.contains(&idx) {
            return;
        }
        let Some(item) = self.items.get(idx) else {
            return;
        };
        let Some(bytes) = try_read_item_fast_bytes(item) else {
            return;
        };
        if let Ok((w, h, rgba)) = decode_rgba_image(&bytes, Some(LIGHTBOX_MAX_EDGE)) {
            let image = ColorImage::from_rgba_unmultiplied([w as usize, h as usize], &rgba);
            let handle = ctx.load_texture(
                format!("lightbox:{}:{idx}", self.session_id),
                image,
                TextureOptions::LINEAR,
            );
            self.in_flight.remove(&idx);
            self.textures.insert(idx, handle);
        }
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

/// Memotong kotak gambar yang diperbesar terhadap `clip_bounds` (layar) sekaligus menghitung
/// koordinat sub-UV yang presisi agar rasterizer hanya menggambar piksel yang tampak.
pub fn compute_clipped_photo_rect_and_uv(
    img_rect: Rect,
    clip_bounds: Rect,
) -> Option<(Rect, Rect)> {
    let vis = img_rect.intersect(clip_bounds);
    if vis.width() <= 0.5 || vis.height() <= 0.5 {
        return None;
    }
    let inv_w = 1.0 / img_rect.width().max(1.0);
    let inv_h = 1.0 / img_rect.height().max(1.0);
    let uv = Rect::from_min_max(
        pos2(
            ((vis.left() - img_rect.left()) * inv_w).clamp(0.0, 1.0),
            ((vis.top() - img_rect.top()) * inv_h).clamp(0.0, 1.0),
        ),
        pos2(
            ((vis.right() - img_rect.left()) * inv_w).clamp(0.0, 1.0),
            ((vis.bottom() - img_rect.top()) * inv_h).clamp(0.0, 1.0),
        ),
    );
    Some((vis, uv))
}

fn paint_clipped_photo(painter: &Painter, tex_id: TextureId, img_rect: Rect, clip_bounds: Rect) {
    if let Some((vis, uv)) = compute_clipped_photo_rect_and_uv(img_rect, clip_bounds) {
        painter.add(egui::Shape::Rect(
            RectShape::filled(vis, CornerRadius::ZERO, Color32::WHITE).with_texture(tex_id, uv),
        ));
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
    thumbnails: &ThumbnailCache,
    proxy_url: Option<&str>,
    runtime: &tokio::runtime::Handle,
) -> PhotoViewerAction {
    if !state.open || state.items.is_empty() {
        return PhotoViewerAction::None;
    }

    state.poll_loads(ctx);
    state.try_decode_current_from_fast_source(ctx);
    state.ensure_neighbor_loads(proxy_url, runtime, ctx);

    let screen = ctx.content_rect();
    let viewport_w = screen.width().max(240.0);
    let stride = viewport_w + SLIDE_GUTTER;

    // Navigasi keyboard (Escape / Panah Kiri / Panah Kanan / Spasi untuk ceklis)
    if ctx.input(|i| i.key_pressed(Key::Escape)) {
        let closed = PhotoViewerAction::Closed {
            selectable: state.selectable,
            selected_indexes: state.selected_indexes.clone(),
            current_index: state.current_index,
        };
        state.close();
        return closed;
    }
    if ctx.input(|i| i.key_pressed(Key::ArrowLeft)) {
        state.go_prev(viewport_w);
    }
    if ctx.input(|i| i.key_pressed(Key::ArrowRight)) {
        state.go_next(viewport_w);
    }

    // Langkah animasi geser mulus 60 FPS saat tidak sedang ditarik jari
    let now = ctx.input(|i| i.time);
    let dt = state
        .last_frame_time
        .map(|prev| (now - prev).clamp(0.001, 0.05) as f32)
        .unwrap_or(1.0 / 60.0);
    state.last_frame_time = Some(now);

    if !state.is_dragging && state.anim_offset_x.abs() > 0.4 {
        state.anim_offset_x *= (-16.0 * dt).exp();
        if state.anim_offset_x.abs() <= 0.4 {
            state.anim_offset_x = 0.0;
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
    let total = state.items.len();

    Area::new(Id::new("simpan_fullscreen_photo_viewer"))
        .order(Order::Tooltip)
        .fixed_pos(screen.min)
        .fade_in(false)
        .interactable(true)
        .show(ctx, |ui| {
            // 1. Latar belakang hitam pekat penuh (identik Galeri HP) + layer zoom/pan/geser
            let (stage_rect, stage_resp) =
                ui.allocate_exact_size(screen.size(), Sense::click_and_drag());
            let painter = ui.painter_at(stage_rect);
            painter.rect_filled(stage_rect, CornerRadius::ZERO, Color32::BLACK);

            // Area tampilan foto melebar penuh (di antara bilah atas dan bilah indikator bawah)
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

            // Hitung kotak dasar (skala 1x) foto aktif untuk titik tumpu pinch-zoom & pan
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

            // Prioritas 1: Pinch-to-zoom 2 jari (terkunci tepat di titik tengah kedua jari)
            let multi_touch = ctx.input(|i| i.multi_touch());
            if let Some(mt) = multi_touch {
                state.is_pinching = true;
                state.block_swipe_until_release = true;
                state.is_dragging = false;
                state.drag_offset_x = 0.0;
                state.drag_vel_x = 0.0;
                state.anim_offset_x = 0.0;
                state.is_panning_zoomed = false;
                state.pan_vel = Vec2::ZERO;
                state.target_zoom = None;
                state.target_pan = None;
                state.last_tap_time = None;
                state.last_tap_pos = None;

                // Terapkan hambatan pegas lembut di luar batas [1,0x .. 5,0x] dan jaga dari lonjakan sensor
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
                // Jari pinch baru dilepas: pantulkan mulus ke batas [1,0x .. 5,0x] & batas tepi layar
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
                // Dukungan zoom desktop (Ctrl + Scroll / trackpad pinch)
                let wheel_zoom = ctx.input(|i| i.zoom_delta());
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
            }

            let any_pointer_down = ctx.input(|i| i.any_touches() || i.pointer.any_down());
            if !any_pointer_down && !stage_resp.dragged() {
                state.block_swipe_until_release = false;
            }

            // Prioritas 2: Gestur 1 jari (pan bebas saat zoom > 1x, atau geser slide saat 1x)
            if !state.is_pinching && !state.block_swipe_until_release {
                if state.zoom > 1.02 {
                    if stage_resp.drag_started() {
                        state.is_panning_zoomed = true;
                        state.target_zoom = None;
                        state.target_pan = None;
                        state.pan_vel = Vec2::ZERO;
                        state.is_dragging = false;
                        state.drag_offset_x = 0.0;
                    }
                    if stage_resp.dragged() && state.is_panning_zoomed {
                        let delta = stage_resp.drag_delta();
                        let clamped = clamp_zoom_pan(base_rect, state.zoom, state.pan, stage_rect);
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
                        let clamped = clamp_zoom_pan(base_rect, state.zoom, state.pan, stage_rect);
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
                    if total > 1 {
                        if stage_resp.drag_started() {
                            state.is_dragging = true;
                            state.drag_offset_x = state.anim_offset_x;
                            state.anim_offset_x = 0.0;
                            state.drag_vel_x = 0.0;
                        }
                        if stage_resp.dragged() && state.is_dragging {
                            let dx = stage_resp.drag_delta().x;
                            let at_left_edge =
                                state.current_index == 0 && state.drag_offset_x + dx > 0.0;
                            let at_right_edge =
                                state.current_index + 1 >= total && state.drag_offset_x + dx < 0.0;
                            let scale = if at_left_edge || at_right_edge {
                                0.28
                            } else {
                                1.0
                            };
                            state.drag_offset_x += dx * scale;
                            let inst_vel = dx / dt.max(0.004);
                            state.drag_vel_x = state.drag_vel_x * 0.55 + inst_vel * 0.45;
                            ctx.request_repaint();
                        }
                        if stage_resp.drag_stopped() && state.is_dragging {
                            state.is_dragging = false;
                            let threshold = viewport_w * 0.22;
                            let moved_prev = (state.drag_offset_x > threshold
                                || (state.drag_vel_x > 340.0 && state.drag_offset_x > 24.0))
                                && state.current_index > 0;
                            let moved_next = (state.drag_offset_x < -threshold
                                || (state.drag_vel_x < -340.0 && state.drag_offset_x < -24.0))
                                && state.current_index + 1 < total;
                            if moved_prev {
                                state.go_prev(viewport_w);
                            } else if moved_next {
                                state.go_next(viewport_w);
                            } else {
                                state.anim_offset_x = state.drag_offset_x;
                                state.drag_offset_x = 0.0;
                                state.drag_vel_x = 0.0;
                            }
                            ctx.request_repaint();
                        }
                    }
                }

                // Prioritas 3: Ketuk 2x pada kanvas foto untuk zoom cepat (1x <-> 2,6x)
                if stage_resp.clicked() {
                    if let Some(tap_pos) = stage_resp.interact_pointer_pos() {
                        let nav_y = stage_rect.center().y;
                        let on_left_nav = total > 1
                            && state.zoom <= 1.06
                            && state.current_index > 0
                            && Rect::from_center_size(
                                pos2(stage_rect.left() + 34.0, nav_y),
                                vec2(56.0, 56.0),
                            )
                            .contains(tap_pos);
                        let on_right_nav = total > 1
                            && state.zoom <= 1.06
                            && state.current_index + 1 < total
                            && Rect::from_center_size(
                                pos2(stage_rect.right() - 34.0, nav_y),
                                vec2(56.0, 56.0),
                            )
                            .contains(tap_pos);
                        let in_canvas = !top_rect.contains(tap_pos)
                            && !(state.zoom <= 1.06 && bottom_rect.contains(tap_pos))
                            && !on_left_nav
                            && !on_right_nav;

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
            if !state.is_pinching && (state.target_zoom.is_some() || state.target_pan.is_some()) {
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

            let offset_x = if state.is_dragging {
                state.drag_offset_x
            } else {
                state.anim_offset_x
            };

            let zooming_active =
                state.is_zoomed() || state.is_pinching || (state.zoom - ZOOM_MIN).abs() > 0.005;

            // Render slide: saat diperbesar gambar penuh ke seluruh layar (sub-UV presisi),
            // saat 1x render hingga 3 slide berdampingan agar geser kiri/kanan menyambung mulus.
            let slide_rels: &[isize] = if zooming_active { &[0] } else { &[-1, 0, 1] };
            for &rel in slide_rels {
                let target_i = state.current_index as isize + rel;
                if target_i < 0 || target_i >= total as isize {
                    continue;
                }
                let idx = target_i as usize;
                let slide_shift = if zooming_active {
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
                    } else {
                        fit_rect
                    };
                    paint_clipped_photo(&painter, tex.id(), img_rect, stage_rect);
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

            let hide_side_and_bottom = state.zoom > 1.06 || state.is_pinching;
            let hide_top_bar = state.is_pinching;

            // 2. Bilah atas transparan gelap: tombol kembali (<), penghitung 1/N, dan ceklis Pilih
            if !hide_top_bar {
                painter.rect_filled(
                    top_rect,
                    CornerRadius::ZERO,
                    Color32::from_rgba_unmultiplied(0, 0, 0, 175),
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
                paint_chevron_icon(&painter, back_rect.center(), 10.0, true, Color32::WHITE);
                if back_resp.clicked() {
                    let closed = PhotoViewerAction::Closed {
                        selectable: state.selectable,
                        selected_indexes: state.selected_indexes.clone(),
                        current_index: state.current_index,
                    };
                    state.close();
                    action = closed;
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
                    Color32::from_rgb(0xF3, 0xF4, 0xF6),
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
                        (bg, Color32::from_rgb(0x06, 0x13, 0x17))
                    } else {
                        let bg = if check_resp.is_pointer_button_down_on() {
                            Color32::from_rgb(0x32, 0x39, 0x48)
                        } else {
                            Color32::from_rgba_unmultiplied(37, 42, 53, 225)
                        };
                        (bg, Color32::from_rgb(0xF3, 0xF4, 0xF6))
                    };
                    painter.rect_filled(pill_rect, CornerRadius::same(17), pill_fill);
                    if !is_checked {
                        painter.rect_stroke(
                            pill_rect,
                            CornerRadius::same(17),
                            Stroke::new(
                                1.0_f32,
                                Color32::from_rgba_unmultiplied(255, 255, 255, 50),
                            ),
                            StrokeKind::Inside,
                        );
                    }

                    // Ikon kotak centang di sisi kiri pil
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
                            Stroke::new(1.5_f32, Color32::from_rgb(0xA1, 0xAB, 0xB8)),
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

                    if check_resp.clicked() && state.toggle_current_selection() {
                        action = PhotoViewerAction::SelectionChanged {
                            selected_indexes: state.selected_indexes.clone(),
                            current_index: state.current_index,
                        };
                    }
                }
            }

            // 3. Tombol panah kiri & kanan sebagai petunjuk navigasi antar gambar (48x48 dp)
            if total > 1 && !hide_side_and_bottom {
                let nav_y = stage_rect.center().y;
                if state.current_index > 0 {
                    let left_hit = Rect::from_center_size(
                        pos2(stage_rect.left() + 34.0, nav_y),
                        vec2(48.0, 48.0),
                    );
                    let left_resp = ui.interact(
                        left_hit,
                        Id::new("simpan_photo_viewer_prev"),
                        Sense::click(),
                    );
                    paint_nav_arrow_circle(
                        &painter,
                        left_hit.center(),
                        true,
                        left_resp.is_pointer_button_down_on(),
                    );
                    if left_resp.clicked() {
                        state.go_prev(viewport_w);
                        ctx.request_repaint();
                    }
                }

                if state.current_index + 1 < total {
                    let right_hit = Rect::from_center_size(
                        pos2(stage_rect.right() - 34.0, nav_y),
                        vec2(48.0, 48.0),
                    );
                    let right_resp = ui.interact(
                        right_hit,
                        Id::new("simpan_photo_viewer_next"),
                        Sense::click(),
                    );
                    paint_nav_arrow_circle(
                        &painter,
                        right_hit.center(),
                        false,
                        right_resp.is_pointer_button_down_on(),
                    );
                    if right_resp.clicked() {
                        state.go_next(viewport_w);
                        ctx.request_repaint();
                    }
                }
            }

            // 4. Bilah indikator bawah (titik halaman atau bar posisi + jumlah foto dipilih)
            if !hide_side_and_bottom {
                painter.rect_filled(
                    bottom_rect,
                    CornerRadius::ZERO,
                    Color32::from_rgba_unmultiplied(0, 0, 0, 155),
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
                            Color32::from_rgb(0x22, 0xD3, 0xEE),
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
                        painter.rect_filled(r, CornerRadius::same(3), col);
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
                        Color32::from_rgba_unmultiplied(255, 255, 255, 65),
                    );
                    let frac = (state.current_index + 1) as f32 / total as f32;
                    let fill = Rect::from_min_size(track.min, vec2((track_w * frac).max(8.0), 4.0));
                    painter.rect_filled(
                        fill,
                        CornerRadius::same(2),
                        Color32::from_rgb(0x00, 0xC1, 0xCD),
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
                        Color32::from_rgb(0xD1, 0xD5, 0xDB),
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
                        Color32::from_rgb(0xD1, 0xD5, 0xDB),
                    );
                }
            }
        });

    action
}

fn paint_nav_arrow_circle(painter: &Painter, center: Pos2, left: bool, pressed: bool) {
    let fill = if pressed {
        Color32::from_rgba_unmultiplied(45, 52, 66, 225)
    } else {
        Color32::from_rgba_unmultiplied(18, 22, 30, 185)
    };
    painter.circle_filled(center, 21.0, fill);
    painter.circle_stroke(
        center,
        21.0,
        Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(255, 255, 255, 55)),
    );
    paint_chevron_icon(
        painter,
        center,
        8.5,
        left,
        Color32::from_rgb(0xF3, 0xF4, 0xF6),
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
        viewer.open_gallery("Album Gunung".to_string(), sample_items(3), 0);
        assert!(viewer.open);
        assert_eq!(viewer.current_index, 0);
        assert!(!viewer.go_prev(360.0));

        assert!(viewer.go_next(360.0));
        assert_eq!(viewer.current_index, 1);
        assert!(viewer.anim_offset_x > 0.0);

        assert!(viewer.go_next(360.0));
        assert_eq!(viewer.current_index, 2);
        assert!(!viewer.go_next(360.0));

        assert!(viewer.go_prev(360.0));
        assert_eq!(viewer.current_index, 1);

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
        );
        assert!(viewer.selectable);
        assert_eq!(viewer.current_index, 2);
        // Prioritas preload mencakup 7 slide: 2, 3, 1, 4, 5, 0, 6
        assert_eq!(
            viewer.prioritized_preload_indices(),
            vec![2, 3, 1, 4, 5, 0, 6]
        );

        // Ceklis slide 2 (indeks 2), pindah ke slide 5, ceklis slide 5
        assert!(viewer.toggle_current_selection());
        assert!(viewer.selected_indexes.contains(&2));
        viewer.go_next(360.0);
        viewer.go_next(360.0);
        viewer.go_next(360.0);
        assert_eq!(viewer.current_index, 5);
        assert!(viewer.toggle_current_selection());
        assert_eq!(viewer.selected_indexes, HashSet::from([0, 2, 5]));

        // Lepas ceklis slide 5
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
        // Titik foto pada `focal` harus tetap terkunci di koordinat layar yang sama persis
        let zoomed_rect = compute_zoomed_rect(base_rect, z2, p2);
        let orig_u = (focal.x - base_rect.left()) / base_rect.width();
        let orig_v = (focal.y - base_rect.top()) / base_rect.height();
        let mapped_x = zoomed_rect.left() + orig_u * zoomed_rect.width();
        let mapped_y = zoomed_rect.top() + orig_v * zoomed_rect.height();
        assert!((mapped_x - focal.x).abs() < 0.01);
        assert!((mapped_y - focal.y).abs() < 0.01);

        // Batas pan 2x (720x960 pada layar 360x796) mengizinkan tepi kanan/kiri tepat di layar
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
        viewer.open_gallery("Album".to_string(), sample_items(3), 0);

        viewer.trigger_double_tap_zoom(pos2(90.0, 300.0), base_rect, viewport);
        assert_eq!(viewer.target_zoom, Some(DOUBLE_TAP_ZOOM));
        assert!(viewer.is_zoomed());

        // Simulasikan animasi selesai pada skala 2,6x lalu ketuk 2x lagi untuk kembali ke 1x
        viewer.zoom = DOUBLE_TAP_ZOOM;
        viewer.pan = viewer.target_pan.unwrap_or(Vec2::ZERO);
        viewer.target_zoom = None;
        viewer.target_pan = None;
        viewer.trigger_double_tap_zoom(pos2(180.0, 400.0), base_rect, viewport);
        assert_eq!(viewer.target_zoom, Some(ZOOM_MIN));
        assert_eq!(viewer.target_pan, Some(Vec2::ZERO));

        // Pindah slide selalu mereset skala zoom & pan kembali ke 1x
        viewer.zoom = 3.2;
        viewer.pan = vec2(80.0, -60.0);
        assert!(viewer.go_next(360.0));
        assert!((viewer.zoom - ZOOM_MIN).abs() < 0.001);
        assert_eq!(viewer.pan, Vec2::ZERO);
    }

    #[test]
    fn clipped_photo_uv_tightly_slices_zoomed_image_to_viewport() {
        let viewport = Rect::from_min_size(pos2(0.0, 0.0), vec2(360.0, 796.0));
        let zoomed = Rect::from_center_size(pos2(180.0, 398.0), vec2(1440.0, 1920.0));
        let (vis, uv) =
            compute_clipped_photo_rect_and_uv(zoomed, viewport).expect("iris layar harus tersedia");
        assert_eq!(vis, viewport);
        assert!((uv.left() - 0.375).abs() < 0.002);
        assert!((uv.right() - 0.625).abs() < 0.002);
        assert!(uv.top() > 0.25 && uv.bottom() < 0.75);
    }
}
