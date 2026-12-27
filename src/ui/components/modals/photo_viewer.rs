//! Penampil galeri foto layar penuh bawaan Simpan (murni Rust + `egui`).
//!
//! Fitur utama:
//! - Tampilan layar penuh gelap (`#000000`) bergaya Galeri HP dengan foto HD tajam (`1440 px`).
//! - Preload paralel jendela geser (`-2..=+4`, hingga 7 tekstur HD aktif) agar perpindahan slide
//!   kiri/kanan terasa instan realtime (0 ms) tanpa jeda layar hitam, lalu seluruh tekstur langsung
//!   dilepas seketika saat penampil ditutup.
//! - Membaca langsung berkas lokal (`content://` MediaStore via JNI atau path disk) secara offline
//!   dengan fallback otomatis ke URL HTTPS Keep-Alive bila belum selesai diunduh.
//! - Gestur geser kiri/kanan mulus 60 FPS, tombol panah kiri/kanan (`<` / `>`) sebagai petunjuk
//!   navigasi, counter `1/N`, indikator titik/bar, serta tombol ceklis `Pilih` / `Dipilih` yang
//!   tersinkronisasi langsung dengan daftar pilihan unduhan di modal `Opsi Unduhan`.

use std::collections::{HashMap, HashSet};
use std::sync::{mpsc, Arc};
use std::time::Duration;

use egui::epaint::RectShape;
use egui::{
    pos2, vec2, Align2, Area, Color32, ColorImage, Context, CornerRadius, FontId, Id, Key, Order,
    Painter, Pos2, Rect, Sense, Stroke, StrokeKind, TextureHandle, TextureOptions,
};

use crate::core::http::{fetch_image_bytes_cached, get_cached_image_bytes};
use crate::core::models::GalleryPhotoItem;
#[cfg(target_os = "android")]
use crate::ui::android_ui::{android_safe_bottom, android_safe_top};
use crate::ui::icons::{paint_icon, paint_refresh_icon, IconKind};
use crate::ui::image_decode::decode_rgba_image;
use crate::ui::thumbnails::ThumbnailCache;

/// Sisi terpanjang tekstur HD di penampil layar penuh (1440 px: foto potret 3:4 menjadi
/// tepat 1080x1440 sesuai lebar piksel layar FHD+ 1080 px sehingga tajam 1:1 penuh tanpa
/// downscale, lebih cepat didekode, serta lebih hemat RAM tanpa piramida mipmap CPU).
const LIGHTBOX_MAX_EDGE: u32 = 1440;
/// Batas ukuran berkas gambar HD maksimum yang aman dibaca ke memori (16 MB).
const LIGHTBOX_MAX_BYTES: usize = 16 * 1024 * 1024;
const LIGHTBOX_TIMEOUT: Duration = Duration::from_secs(12);
/// Jarak antar foto saat menggeser kiri/kanan.
const SLIDE_GUTTER: f32 = 18.0;
/// Jendela preload slide di sekitar foto aktif (`-2..=+4` = maks 7 tekstur HD siap instan).
const PRELOAD_BEHIND: usize = 2;
const PRELOAD_AHEAD: usize = 4;
const MAX_PARALLEL_HD_LOADS: usize = 6;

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
            // 1. Latar belakang hitam pekat penuh (identik Galeri HP) + layer geser horizontal
            let (stage_rect, stage_resp) =
                ui.allocate_exact_size(screen.size(), Sense::click_and_drag());
            let painter = ui.painter_at(stage_rect);
            painter.rect_filled(stage_rect, CornerRadius::ZERO, Color32::BLACK);

            // Proses gestur geser jari kiri/kanan pada seluruh layar foto
            if total > 1 {
                if stage_resp.drag_started() {
                    state.is_dragging = true;
                    state.drag_offset_x = state.anim_offset_x;
                    state.anim_offset_x = 0.0;
                    state.drag_vel_x = 0.0;
                }
                if stage_resp.dragged() {
                    let dx = stage_resp.drag_delta().x;
                    let at_left_edge = state.current_index == 0 && state.drag_offset_x + dx > 0.0;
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
                if stage_resp.drag_stopped() {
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

            let offset_x = if state.is_dragging {
                state.drag_offset_x
            } else {
                state.anim_offset_x
            };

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

            // Render hingga 3 slide berdampingan (prev, current, next) agar transisi geser menyambung mulus
            for rel in [-1isize, 0isize, 1isize] {
                let target_i = state.current_index as isize + rel;
                if target_i < 0 || target_i >= total as isize {
                    continue;
                }
                let idx = target_i as usize;
                let slide_shift = rel as f32 * stride + offset_x;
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
                    let img_rect = aspect_fit_rect(tex.size(), slide_bounds);
                    painter.add(egui::Shape::Rect(
                        RectShape::filled(img_rect, CornerRadius::ZERO, Color32::WHITE)
                            .with_texture(
                                tex.id(),
                                Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)),
                            ),
                    ));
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

            // 2. Bilah atas transparan gelap: tombol kembali (<), penghitung 1/N, dan ceklis Pilih (mode pratinjau)
            let top_rect = Rect::from_min_max(
                stage_rect.min,
                pos2(stage_rect.right(), stage_rect.top() + top_bar_h),
            );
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
                        Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(255, 255, 255, 50)),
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

            // 3. Tombol panah kiri & kanan sebagai petunjuk navigasi antar gambar (48x48 dp)
            if total > 1 {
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
            let bottom_rect = Rect::from_min_max(
                pos2(stage_rect.left(), stage_rect.bottom() - bottom_bar_h),
                stage_rect.max,
            );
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
}
