//! Pemuat dan cache thumbnail media asinkron murni Rust (`ureq` + `image` -> `egui::TextureHandle`).
//!
//! Seluruh unduhan & dekode gambar dijalankan pada thread worker Tokio tanpa memblokir
//! frame UI `egui`, dengan batas ukuran memori ketat (maksimal 64 tekstur tersimpan).

use std::collections::{HashMap, HashSet};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use egui::{pos2, ColorImage, Context, Rect, TextureFilter, TextureHandle, TextureOptions};

use crate::core::http::{fetch_image_bytes_cached, get_cached_image_bytes};
use crate::ui::image_decode::decode_rgba_image;

const MAX_CACHED_TEXTURES: usize = 32;
const MAX_THUMBNAIL_BYTES: usize = 4 * 1024 * 1024;
const THUMBNAIL_TIMEOUT: Duration = Duration::from_secs(12);
const THUMBNAIL_RETRY_COOLDOWN: Duration = Duration::from_secs(4);
const THUMBNAIL_MAX_RETRIES: u8 = 2;
/// Batas sisi terpanjang thumbnail tajam hemat memori (360 px):
/// potret 9:16 tetap `203×360` (> lebar kotak modal 166 px, super tajam tanpa buram) dan
/// lanskap 16:9 `360×203` (> 2× lebar kotak kartu 136 px), namun 4× lebih hemat RAM (`~285 KB` vs `1,11 MB`).
const THUMB_MAX_EDGE: u32 = 360;

/// Menghitung ukuran kotak thumbnail adaptif yang proporsional mengikuti rasio asli gambar
/// (lanskap 16:9, persegi 1:1/4:5, maupun potret 9:16/3:4) dalam batas tinggi yang rapi agar
/// wajah/teks foto vertikal tidak terpotong parah dan tata letak tetap profesional.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub fn adaptive_thumbnail_size(
    tex_size: Option<[usize; 2]>,
    preferred_portrait: bool,
    is_card: bool,
) -> (f32, f32) {
    let Some([w, h]) = tex_size else {
        return match (preferred_portrait, is_card) {
            (true, false) => (62.0, 92.0),
            (true, true) => (74.0, 118.0),
            (false, false) => (104.0, 58.0),
            (false, true) => (116.0, 66.0),
        };
    };

    let tw = w.max(1) as f32;
    let th = h.max(1) as f32;
    let aspect = tw / th;

    if is_card {
        if aspect >= 1.22 {
            (116.0, 66.0)
        } else if aspect >= 0.82 {
            let side_w = 92.0_f32;
            let side_h = (side_w / aspect).clamp(84.0, 112.0).round();
            (side_w, side_h)
        } else {
            let box_h = 118.0_f32;
            let box_w = (box_h * aspect).clamp(66.0, 90.0).round();
            (box_w, box_h)
        }
    } else if aspect >= 1.22 {
        (104.0, 58.0)
    } else if aspect >= 0.82 {
        let side_w = 74.0_f32;
        let side_h = (side_w / aspect).clamp(64.0, 86.0).round();
        (side_w, side_h)
    } else {
        let box_h = 92.0_f32;
        let box_w = (box_h * aspect).clamp(54.0, 74.0).round();
        (box_w, box_h)
    }
}

/// Menghitung koordinat UV center-crop (`UniformToFill`) agar thumbnail potret (9:16) maupun
/// lanskap (16:9) mengisi kotak target secara utuh tanpa distorsi gepeng/melar.
pub fn cover_uv_rect(tex_size: [usize; 2], target_w: f32, target_h: f32) -> Rect {
    let tw = tex_size[0].max(1) as f32;
    let th = tex_size[1].max(1) as f32;
    let tex_aspect = tw / th;
    let box_aspect = target_w / target_h;

    if (tex_aspect - box_aspect).abs() < 0.01 {
        Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0))
    } else if tex_aspect > box_aspect {
        let visible_u = box_aspect / tex_aspect;
        let margin = (1.0 - visible_u) * 0.5;
        Rect::from_min_max(pos2(margin, 0.0), pos2(1.0 - margin, 1.0))
    } else {
        let visible_v = tex_aspect / box_aspect;
        let margin = (1.0 - visible_v) * 0.5;
        Rect::from_min_max(pos2(0.0, margin), pos2(1.0, 1.0 - margin))
    }
}

enum ThumbnailResult {
    Loaded { url: String, image: ColorImage },
    Failed { url: String },
}

/// Cache tekstur thumbnail LRU ringan yang aman dipanggil setiap frame `egui`.
pub struct ThumbnailCache {
    textures: HashMap<String, TextureHandle>,
    last_used: HashMap<String, u64>,
    use_clock: u64,
    in_flight: HashSet<String>,
    failed: HashMap<String, (Instant, u8)>,
    tx: mpsc::Sender<ThumbnailResult>,
    rx: mpsc::Receiver<ThumbnailResult>,
}

impl Default for ThumbnailCache {
    fn default() -> Self {
        Self::new()
    }
}

impl ThumbnailCache {
    pub fn new() -> Self {
        let (tx, rx) = mpsc::channel();
        Self {
            textures: HashMap::new(),
            last_used: HashMap::new(),
            use_clock: 0,
            in_flight: HashSet::new(),
            failed: HashMap::new(),
            tx,
            rx,
        }
    }

    #[inline]
    fn next_tick(&mut self) -> u64 {
        self.use_clock = self.use_clock.wrapping_add(1);
        self.use_clock
    }

    #[inline]
    fn touch_existing(&mut self, url: &str) {
        let tick = self.next_tick();
        if let Some(slot) = self.last_used.get_mut(url) {
            *slot = tick;
        }
    }

    fn insert_texture(&mut self, url: String, handle: TextureHandle) {
        let tick = self.next_tick();
        self.last_used.insert(url.clone(), tick);
        self.textures.insert(url.clone(), handle);
        self.evict_if_needed(Some(&url));
    }

    /// Memproses hasil unduhan thumbnail yang sudah selesai dari thread latar belakang.
    pub fn poll(&mut self, ctx: &Context) {
        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                ThumbnailResult::Loaded { url, image } => {
                    self.in_flight.remove(&url);
                    self.failed.remove(&url);
                    let tex_opts = TextureOptions {
                        mipmap_mode: Some(TextureFilter::Linear),
                        ..TextureOptions::LINEAR
                    };
                    let handle = ctx.load_texture(format!("thumb:{url}"), image, tex_opts);
                    self.insert_texture(url, handle);
                }
                ThumbnailResult::Failed { url } => {
                    self.in_flight.remove(&url);
                    let prev_attempts = self.failed.get(&url).map_or(0, |(_, n)| *n);
                    self.failed
                        .insert(url, (Instant::now(), prev_attempts.saturating_add(1)));
                }
            }
        }
    }

    /// Memeriksa apakah thumbnail untuk `url` sudah tersedia di cache GPU tanpa memicu unduhan baru.
    #[cfg_attr(not(target_os = "android"), allow(dead_code))]
    pub fn get_cached(&self, url: &str) -> Option<&TextureHandle> {
        let trimmed = url.trim();
        if trimmed.is_empty() {
            return None;
        }
        self.textures.get(trimmed)
    }

    /// Mengembalikan `true` bila `url` sedang aktif diunduh di latar belakang.
    #[cfg_attr(not(target_os = "android"), allow(dead_code))]
    pub fn is_in_flight(&self, url: &str) -> bool {
        let trimmed = url.trim();
        !trimmed.is_empty() && self.in_flight.contains(trimmed)
    }

    /// Memuat lebih dulu beberapa URL thumbnail slide secara paralel (dibatasi `max_in_flight`)
    /// agar perpindahan antar slide di modal multi-foto langsung instan 0 ms.
    #[cfg_attr(not(target_os = "android"), allow(dead_code))]
    pub fn prefetch_urls(
        &mut self,
        urls: &[&str],
        max_in_flight: usize,
        proxy_url: Option<&str>,
        runtime: &tokio::runtime::Handle,
        ctx: &Context,
    ) {
        let limit = max_in_flight.max(1);
        for &raw_url in urls {
            if self.in_flight.len() >= limit {
                break;
            }
            let trimmed = raw_url.trim();
            if trimmed.is_empty()
                || self.textures.contains_key(trimmed)
                || self.in_flight.contains(trimmed)
            {
                continue;
            }
            if let Some((failed_at, attempts)) = self.failed.get(trimmed) {
                if *attempts > THUMBNAIL_MAX_RETRIES
                    || failed_at.elapsed() < THUMBNAIL_RETRY_COOLDOWN
                {
                    continue;
                }
            }
            self.spawn_thumbnail_load(trimmed, proxy_url, runtime, ctx);
        }
    }

    /// Mengembalikan `TextureHandle` bila sudah siap, mendekode seketika dari RAM cache bila
    /// byte gambar sudah dipanaskan sebelumnya, atau memicu unduhan latar belakang satu kali.
    pub fn get_or_request(
        &mut self,
        url: &str,
        proxy_url: Option<&str>,
        runtime: &tokio::runtime::Handle,
        ctx: &Context,
    ) -> Option<&TextureHandle> {
        let trimmed = url.trim();
        if trimmed.is_empty() {
            return None;
        }

        if self.textures.contains_key(trimmed) {
            self.touch_existing(trimmed);
            return self.textures.get(trimmed);
        }

        // Fast path 0-delay: bila byte gambar sudah dipanaskan di RAM cache (mis. saat
        // pengambilan metadata), dekode langsung dalam ~15 ms agar frame 0 tidak pernah kosong!
        if let Some(raw_bytes) = get_cached_image_bytes(trimmed) {
            if let Ok((width, height, rgba)) = decode_rgba_image(&raw_bytes, Some(THUMB_MAX_EDGE)) {
                let image =
                    ColorImage::from_rgba_unmultiplied([width as usize, height as usize], &rgba);
                let tex_opts = TextureOptions {
                    mipmap_mode: Some(TextureFilter::Linear),
                    ..TextureOptions::LINEAR
                };
                let handle = ctx.load_texture(format!("thumb:{trimmed}"), image, tex_opts);
                self.in_flight.remove(trimmed);
                self.failed.remove(trimmed);
                self.insert_texture(trimmed.to_string(), handle);
                return self.textures.get(trimmed);
            }
        }

        if self.in_flight.contains(trimmed) {
            return None;
        }

        if let Some((failed_at, attempts)) = self.failed.get(trimmed) {
            if *attempts > THUMBNAIL_MAX_RETRIES {
                return None;
            }
            let elapsed = failed_at.elapsed();
            if elapsed < THUMBNAIL_RETRY_COOLDOWN {
                ctx.request_repaint_after(THUMBNAIL_RETRY_COOLDOWN.saturating_sub(elapsed));
                return None;
            }
        }

        self.spawn_thumbnail_load(trimmed, proxy_url, runtime, ctx);
        None
    }

    fn spawn_thumbnail_load(
        &mut self,
        trimmed: &str,
        proxy_url: Option<&str>,
        runtime: &tokio::runtime::Handle,
        ctx: &Context,
    ) {
        self.in_flight.insert(trimmed.to_string());
        let url_owned = trimmed.to_string();
        let proxy_owned = proxy_url.map(str::to_string);
        let tx = self.tx.clone();
        let ctx_clone = ctx.clone();

        runtime.spawn_blocking(move || {
            let outcome = match fetch_and_decode_thumbnail(&url_owned, proxy_owned.as_deref()) {
                Ok(image) => ThumbnailResult::Loaded {
                    url: url_owned,
                    image,
                },
                Err(_) => ThumbnailResult::Failed { url: url_owned },
            };
            let _ = tx.send(outcome);
            ctx_clone.request_repaint();
        });
    }

    /// Melepas tekstur thumbnail yang sudah tidak ditampilkan di layar (mis. setelah daftar dibersihkan).
    /// Mengembalikan `true` apabila ada tekstur yang dibuang agar loop UI memicu 1 frame flush.
    pub fn retain_urls(&mut self, keep: &HashSet<String>) -> bool {
        let before = self.textures.len();
        self.textures.retain(|url, _| keep.contains(url));
        self.last_used.retain(|url, _| keep.contains(url));
        self.failed.retain(|url, _| keep.contains(url));
        let evicted = self.textures.len() < before;
        if evicted {
            self.textures.shrink_to_fit();
            self.last_used.shrink_to_fit();
            self.failed.shrink_to_fit();
        }
        evicted
    }

    fn evict_if_needed(&mut self, protected: Option<&str>) {
        while self.textures.len() > MAX_CACHED_TEXTURES {
            let victim = self
                .textures
                .keys()
                .filter(|k| protected.is_none_or(|p| k.as_str() != p))
                .min_by_key(|k| self.last_used.get(k.as_str()).copied().unwrap_or(0))
                .cloned();
            if let Some(oldest) = victim {
                self.textures.remove(&oldest);
                self.last_used.remove(&oldest);
            } else {
                break;
            }
        }
    }
}

fn fetch_and_decode_thumbnail(url: &str, proxy_url: Option<&str>) -> Result<ColorImage, String> {
    let bytes = fetch_image_bytes_cached(url, proxy_url, THUMBNAIL_TIMEOUT, MAX_THUMBNAIL_BYTES)?;
    let (width, height, rgba) = decode_rgba_image(&bytes, Some(THUMB_MAX_EDGE))?;
    Ok(ColorImage::from_rgba_unmultiplied(
        [width as usize, height as usize],
        &rgba,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::image_decode::compute_thumbnail_dimensions;

    #[test]
    fn lru_eviction_preserves_recently_visible_thumbnails_under_playlist_pressure() {
        let ctx = Context::default();
        let mut cache = ThumbnailCache::new();
        let img = ColorImage::filled([4, 4], egui::Color32::from_rgb(20, 40, 60));

        // Masukkan 60 item playlist sambil terus menyentuh 6 item yang sedang tampak di layar (0..6)
        for i in 0..60 {
            let url = format!("https://i.ytimg.com/vi/ep{i:02}/hqdefault.jpg");
            let handle =
                ctx.load_texture(format!("thumb:{url}"), img.clone(), TextureOptions::LINEAR);
            cache.insert_texture(url, handle);
            for vis in 0..6.min(i + 1) {
                let vis_url = format!("https://i.ytimg.com/vi/ep{vis:02}/hqdefault.jpg");
                cache.touch_existing(&vis_url);
            }
        }

        assert_eq!(cache.textures.len(), MAX_CACHED_TEXTURES);
        for vis in 0..6 {
            let vis_url = format!("https://i.ytimg.com/vi/ep{vis:02}/hqdefault.jpg");
            assert!(
                cache.get_cached(&vis_url).is_some(),
                "thumbnail tampak di layar ({vis_url}) tidak boleh tergusur dan berkedip"
            );
        }
    }

    #[test]
    fn portrait_thumbnail_preserves_hd_width_instead_of_crushing_to_76px() {
        let (w, h) = compute_thumbnail_dimensions(576, 1024, THUMB_MAX_EDGE);
        assert_eq!(w, 203);
        assert_eq!(h, 360);
    }

    #[test]
    fn adaptive_thumbnail_matches_landscape_square_and_portrait_ratios() {
        assert_eq!(
            adaptive_thumbnail_size(Some([1280, 720]), false, false),
            (104.0, 58.0)
        );
        assert_eq!(
            adaptive_thumbnail_size(Some([1080, 1080]), false, false),
            (74.0, 74.0)
        );
        assert_eq!(
            adaptive_thumbnail_size(Some([1080, 1920]), true, false),
            (54.0, 92.0)
        );
        assert_eq!(
            adaptive_thumbnail_size(Some([900, 1200]), true, false),
            (69.0, 92.0)
        );
        assert_eq!(
            adaptive_thumbnail_size(Some([1080, 1920]), true, true),
            (66.0, 118.0)
        );
        assert_eq!(
            adaptive_thumbnail_size(Some([1280, 720]), false, true),
            (116.0, 66.0)
        );
        assert_eq!(adaptive_thumbnail_size(None, true, false), (62.0, 92.0));
        assert_eq!(adaptive_thumbnail_size(None, true, true), (74.0, 118.0));
    }

    #[test]
    fn landscape_and_small_thumbnails_never_upscale_or_over_shrink() {
        assert_eq!(
            compute_thumbnail_dimensions(1280, 720, THUMB_MAX_EDGE),
            (360, 203)
        );
        assert_eq!(
            compute_thumbnail_dimensions(320, 240, THUMB_MAX_EDGE),
            (320, 240)
        );
    }

    #[tokio::test]
    #[ignore = "verifikasi langsung unduh & dekode thumbnail YouTube via WIC"]
    async fn live_verify_youtube_thumbnail_fetch_and_decode() {
        let raw = crate::core::engine::youtube_fast::fetch_youtube_metadata_fast(
            "kOsElFkZy1w",
            "https://youtu.be/kOsElFkZy1w",
            None,
        )
        .await
        .expect("youtube_fast wajib berhasil");
        let thumb_url = raw.thumbnail.expect("thumbnail URL wajib ada");
        eprintln!("THUMB URL: {thumb_url}");
        let img = fetch_and_decode_thumbnail(&thumb_url, None)
            .expect("fetch_and_decode_thumbnail wajib berhasil");
        eprintln!("DECODED THUMB: {}x{}", img.size[0], img.size[1]);
        assert!(img.size[0] > 0 && img.size[1] > 0);
    }
}
