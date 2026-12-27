//! Mesin pemutar video & audio native 100% murni Rust untuk Android berbasis hardware NDK
//! (`libmediandk.so`: `AMediaExtractor` + `AMediaCodec` + `AImageReader`) dan `AudioTrack` JNI.
//!
//! Fitur inti:
//! - Dekode video berakselerasi hardware (`H.264`, `HEVC`, `VP9`, `AV1`, dll.) langsung dari
//!   URI `content://` MediaStore atau path lokal tanpa menyalin berkas dan tanpa popup OS.
//! - Jalur `AImageReader` (YUV_420_888 eksplisit independen vendor) dengan fallback otomatis ke
//!   mode `ByteBuffer` (`I420`/`NV12`) untuk kompatibilitas maksimal lintas merek HP.
//! - Konversi YUV420 ke RGBA 1-pass (sekaligus downscale ke <= 720 px & rotasi `0/90/180/270`
//!   derajat) paralel 4 inti CPU dengan matriks BT.601 / BT.709 presisi.
//! - Output audio `AudioTrack` native dengan `PlaybackParams` (`0,5x` hingga `2,0x` tetap natural),
//!   bisu/suara instan, sinkronisasi jam A/V adaptif, seek presisi, loop, dan dukungan berkas
//!   audio murni (`.mp3`/`.m4a`/`.ogg`/`.opus`).

use std::time::Instant;

use egui::{Color32, ColorImage};

/// Mode matriks warna YUV ke RGB sesuai metadata stream video.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum YuvColorSpace {
    Bt601Limited,
    Bt709Limited,
    Bt601Full,
    Bt709Full,
}

impl YuvColorSpace {
    /// Memilih matriks warna akurat dari `color-standard`, `color-range`, dan dimensi video.
    pub fn resolve(color_standard: Option<i32>, color_range: Option<i32>, w: u32, h: u32) -> Self {
        let is_full = color_range == Some(1);
        let is_bt709 = match color_standard {
            Some(1) => true,      // COLOR_STANDARD_BT709
            Some(2 | 4) => false, // COLOR_STANDARD_BT601_PAL / BT601_NTSC
            _ => w >= 1280 || h >= 720,
        };
        match (is_bt709, is_full) {
            (true, false) => Self::Bt709Limited,
            (false, false) => Self::Bt601Limited,
            (true, true) => Self::Bt709Full,
            (false, true) => Self::Bt601Full,
        }
    }
}

/// Metadata sumber media yang berhasil dibaca oleh `AMediaExtractor`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaStreamInfo {
    pub duration_us: i64,
    pub display_width: u32,
    pub display_height: u32,
    pub has_video: bool,
    pub has_audio: bool,
}

/// Satu frame video hasil dekode siap unggah ke tekstur `egui`.
pub struct DecodedVideoFrame {
    pub image: ColorImage,
    pub pts_us: i64,
    pub frame_seq: u64,
}

/// Snapshot status pemutar yang dibaca UI pada setiap frame tanpa memblokir thread dekode.
#[derive(Debug, Clone)]
pub struct PlaybackSnapshot {
    pub ready: bool,
    pub playing: bool,
    pub ended: bool,
    pub muted: bool,
    pub looping: bool,
    pub speed: f32,
    pub position_us: i64,
    pub duration_us: i64,
    pub has_video: bool,
    pub has_audio: bool,
    pub display_width: u32,
    pub display_height: u32,
    pub error: Option<String>,
}

impl Default for PlaybackSnapshot {
    fn default() -> Self {
        Self {
            ready: false,
            playing: true,
            ended: false,
            muted: false,
            looping: false,
            speed: 1.0,
            position_us: 0,
            duration_us: 0,
            has_video: true,
            has_audio: false,
            display_width: 0,
            display_height: 0,
            error: None,
        }
    }
}

/// Jam pemutaran terpadu untuk sinkronisasi video, audio, seek, jeda, dan kecepatan pemutaran.
#[derive(Debug, Clone)]
pub struct PlaybackClock {
    pub playing: bool,
    pub ended: bool,
    pub speed: f32,
    pub base_media_us: i64,
    pub anchor: Instant,
    pub duration_us: i64,
    pub generation: u64,
}

impl PlaybackClock {
    pub fn new(duration_us: i64) -> Self {
        Self {
            playing: true,
            ended: false,
            speed: 1.0,
            base_media_us: 0,
            anchor: Instant::now(),
            duration_us: duration_us.max(0),
            generation: 0,
        }
    }

    /// Posisi pemutaran terkini dalam mikrodetik pada waktu `now`.
    pub fn position_us_at(&self, now: Instant) -> i64 {
        let raw = if self.playing && !self.ended {
            let elapsed_us = now.saturating_duration_since(self.anchor).as_micros() as f64;
            self.base_media_us + (elapsed_us * self.speed as f64).round() as i64
        } else {
            self.base_media_us
        };
        if self.duration_us > 0 {
            raw.clamp(0, self.duration_us)
        } else {
            raw.max(0)
        }
    }

    /// Mengubah status putar/jeda sambil mengunci posisi terkini secara mulus.
    pub fn set_playing(&mut self, playing: bool, now: Instant) {
        let cur = self.position_us_at(now);
        self.base_media_us = cur;
        self.anchor = now;
        self.playing = playing;
        if playing {
            self.ended = false;
        }
    }

    /// Mengubah kecepatan pemutaran (`0,5x`..`2,0x`) tanpa lompatan waktu.
    pub fn set_speed(&mut self, speed: f32, now: Instant) {
        let cur = self.position_us_at(now);
        self.base_media_us = cur;
        self.anchor = now;
        self.speed = speed.clamp(0.5, 2.0);
    }

    /// Melompat ke posisi target `target_us` dan menaikkan `generation` untuk membangunkan dekoder.
    pub fn seek_to(&mut self, target_us: i64, now: Instant) -> u64 {
        let clamped = if self.duration_us > 0 {
            target_us.clamp(0, self.duration_us)
        } else {
            target_us.max(0)
        };
        self.base_media_us = clamped;
        self.anchor = now;
        self.ended = false;
        self.generation = self.generation.wrapping_add(1);
        self.generation
    }

    /// Menyelaraskan drift jam terhadap posisi hardware audio bila selisih melampaui ambang batas.
    pub fn sync_from_audio(&mut self, audio_heard_us: i64, now: Instant) {
        if !self.playing || self.ended {
            return;
        }
        let cur = self.position_us_at(now);
        if (audio_heard_us - cur).abs() > 65_000 {
            self.base_media_us = if self.duration_us > 0 {
                audio_heard_us.clamp(0, self.duration_us)
            } else {
                audio_heard_us.max(0)
            };
            self.anchor = now;
        }
    }

    /// Mengunci jangkar jam pemutaran pada PTS frame pertama agar awal video bebas lompatan.
    pub fn anchor_at(&mut self, media_us: i64, now: Instant) {
        self.base_media_us = if self.duration_us > 0 {
            media_us.clamp(0, self.duration_us)
        } else {
            media_us.max(0)
        };
        self.anchor = now;
    }

    /// Memperbarui posisi pratinjau selama pengguna menggeser seekbar secara realtime.
    pub fn set_scrub_preview(&mut self, target_us: i64, now: Instant) -> i64 {
        let clamped = if self.duration_us > 0 {
            target_us.clamp(0, self.duration_us)
        } else {
            target_us.max(0)
        };
        self.base_media_us = clamped;
        self.anchor = now;
        self.ended = false;
        clamped
    }

    /// Menandai pemutaran mencapai ujung durasi.
    pub fn mark_ended(&mut self, now: Instant) {
        self.base_media_us = if self.duration_us > 0 {
            self.duration_us
        } else {
            self.position_us_at(now)
        };
        self.anchor = now;
        self.playing = false;
        self.ended = true;
    }
}

/// Menghitung dimensi output frame video setelah rotasi & batas maks (`max_short` / `max_long`)
/// agar tajam di layar ponsel (<= 720 px sisi pendek) namun konversi YUV tetap < 1,5 ms.
pub fn compute_video_output_dims(
    crop_w: u32,
    crop_h: u32,
    rotation_degrees: i32,
    max_short: u32,
    max_long: u32,
) -> (u32, u32) {
    let rot = rotation_degrees.rem_euclid(360);
    let (rot_w, rot_h) = if rot == 90 || rot == 270 {
        (crop_h.max(2), crop_w.max(2))
    } else {
        (crop_w.max(2), crop_h.max(2))
    };

    let short = rot_w.min(rot_h) as f32;
    let long = rot_w.max(rot_h) as f32;
    let scale = (max_short as f32 / short)
        .min(max_long as f32 / long)
        .min(1.0);
    let out_w = ((rot_w as f32 * scale).round() as u32).max(2);
    let out_h = ((rot_h as f32 * scale).round() as u32).max(2);
    (out_w, out_h)
}

/// Deskripsi bidang Y/U/V hasil parsing header `MediaImage2` (`image-data` dari `AMediaCodec`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MediaImage2Plane {
    pub offset: usize,
    pub col_inc: usize,
    pub row_inc: usize,
}

/// Tata letak eksplisit 3 bidang YUV 8-bit hasil parsing `MediaImage2` Android (API 21+).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MediaImage2Layout {
    pub width: u32,
    pub height: u32,
    pub y: MediaImage2Plane,
    pub u: MediaImage2Plane,
    pub v: MediaImage2Plane,
}

/// Mem-parsing buffer biner `MediaImage2` dari kunci `AMediaFormat` `"image-data"` (AOSP stagefright).
/// Mendukung secara eksak I420 planar, YV12, NV12, maupun NV21 lintas seluruh vendor chipset Android.
pub fn parse_media_image2(raw: &[u8]) -> Option<MediaImage2Layout> {
    // Header 24 byte + minimal 3 PlaneInfo @ 20 byte = 84 byte
    if raw.len() < 84 {
        return None;
    }
    let u32_at = |off: usize| -> u32 {
        u32::from_ne_bytes([raw[off], raw[off + 1], raw[off + 2], raw[off + 3]])
    };
    let i32_at = |off: usize| -> i32 {
        i32::from_ne_bytes([raw[off], raw[off + 1], raw[off + 2], raw[off + 3]])
    };

    let img_type = u32_at(0); // 1 = MEDIA_IMAGE_TYPE_YUV
    let num_planes = u32_at(4);
    let width = u32_at(8);
    let height = u32_at(12);
    let bit_depth = u32_at(16);
    let bit_depth_alloc = u32_at(20);
    if img_type != 1
        || num_planes < 3
        || width < 2
        || height < 2
        || bit_depth != 8
        || bit_depth_alloc != 8
    {
        return None;
    }

    let read_plane = |idx: usize| -> Option<MediaImage2Plane> {
        let base = 24 + idx * 20;
        let offset = u32_at(base) as usize;
        let col_inc = i32_at(base + 4);
        let row_inc = i32_at(base + 8);
        if col_inc <= 0 || row_inc <= 0 {
            return None;
        }
        Some(MediaImage2Plane {
            offset,
            col_inc: col_inc as usize,
            row_inc: row_inc as usize,
        })
    };

    Some(MediaImage2Layout {
        width,
        height,
        y: read_plane(0)?,
        u: read_plane(1)?,
        v: read_plane(2)?,
    })
}

/// Deskripsi 3 bidang (Y, U, V) hasil dekode YUV 4:2:0 (planar I420 maupun semi-planar NV12/NV21).
pub struct Yuv420Planes<'a> {
    pub y: &'a [u8],
    pub y_row_stride: usize,
    pub u: &'a [u8],
    pub u_row_stride: usize,
    pub u_pixel_stride: usize,
    pub v: &'a [u8],
    pub v_row_stride: usize,
    pub v_pixel_stride: usize,
    pub crop_left: u32,
    pub crop_top: u32,
    pub crop_width: u32,
    pub crop_height: u32,
    pub rotation_degrees: i32,
    pub color_space: YuvColorSpace,
}

#[inline(always)]
fn yuv_pixel_to_color32(y: u8, u: u8, v: u8, cs: YuvColorSpace) -> Color32 {
    let d = u as i32 - 128;
    let e = v as i32 - 128;
    let (c, r_e, g_d, g_e, b_d) = match cs {
        YuvColorSpace::Bt601Limited => ((y as i32 - 16).max(0) * 1192, 1634, 401, 833, 2066),
        YuvColorSpace::Bt709Limited => ((y as i32 - 16).max(0) * 1192, 1836, 218, 546, 2163),
        YuvColorSpace::Bt601Full => ((y as i32) * 1024, 1436, 352, 731, 1815),
        YuvColorSpace::Bt709Full => ((y as i32) * 1024, 1613, 192, 479, 1901),
    };
    let r = ((c + r_e * e + 512) >> 10).clamp(0, 255) as u8;
    let g = ((c - g_d * d - g_e * e + 512) >> 10).clamp(0, 255) as u8;
    let b = ((c + b_d * d + 512) >> 10).clamp(0, 255) as u8;
    Color32::from_rgb(r, g, b)
}

/// Mensterilkan flag sampel `AMediaExtractor` sebelum dikirim ke `AMediaCodec_queueInputBuffer`.
/// `AMediaExtractor` memakai bit 2 (`ENCRYPTED`) dan bit 4 (`PARTIAL_FRAME`) yang bentrok dengan
/// `CODEC_CONFIG` (2) dan `END_OF_STREAM` (4) milik `AMediaCodec`. Hanya bit keyframe (1) yang diteruskan.
#[inline]
pub fn sanitize_extractor_flags_for_codec(extractor_flags: u32) -> u32 {
    if (extractor_flags & 1) != 0 {
        1
    } else {
        0
    }
}

/// Menentukan apakah target scrub lanjutan masih aman didekode maju tanpa flush di dalam GOP yang sama.
#[inline]
pub fn should_scrub_decode_forward(last_pts_us: Option<i64>, target_us: i64) -> bool {
    let Some(last) = last_pts_us else {
        return false;
    };
    let delta = target_us - last;
    delta > 0 && delta <= 1_800_000
}

#[inline(always)]
fn convert_yuv_band(
    planes: &Yuv420Planes<'_>,
    map_x: &[usize],
    map_y: &[usize],
    out_w_us: usize,
    band_y_start: usize,
    band_pixels: &mut [Color32],
) {
    let rot = planes.rotation_degrees.rem_euclid(360);
    let crop_l = planes.crop_left as usize;
    let crop_t = planes.crop_top as usize;
    let cw_us = planes.crop_width as usize;
    let ch_us = planes.crop_height as usize;
    let y_buf = planes.y;
    let u_buf = planes.u;
    let v_buf = planes.v;
    let y_stride = planes.y_row_stride;
    let u_stride = planes.u_row_stride;
    let u_pstride = planes.u_pixel_stride.max(1);
    let v_stride = planes.v_row_stride;
    let v_pstride = planes.v_pixel_stride.max(1);
    let cs = planes.color_space;
    let band_rows = band_pixels.len() / out_w_us;

    if rot == 0 {
        let max_sx = crop_l + cw_us.saturating_sub(1);
        let max_u_off = (max_sx >> 1) * u_pstride;
        let max_v_off = (max_sx >> 1) * v_pstride;
        for local_y in 0..band_rows {
            let oy = band_y_start + local_y;
            let sy = crop_t + map_y[oy];
            let y_row_off = sy * y_stride;
            let uv_y = sy >> 1;
            let u_row_off = uv_y * u_stride;
            let v_row_off = uv_y * v_stride;
            let dst_row = &mut band_pixels[local_y * out_w_us..(local_y + 1) * out_w_us];
            if y_row_off + max_sx < y_buf.len()
                && u_row_off + max_u_off < u_buf.len()
                && v_row_off + max_v_off < v_buf.len()
            {
                let y_row = &y_buf[y_row_off..];
                let u_row = &u_buf[u_row_off..];
                let v_row = &v_buf[v_row_off..];
                for (ox, dst) in dst_row.iter_mut().enumerate() {
                    let sx = crop_l + map_x[ox];
                    let uv_x = sx >> 1;
                    // SAFETY: batas maksimum baris `max_sx`, `max_u_off`, dan `max_v_off` sudah
                    // diverifikasi terhadap panjang buffer di atas sebelum loop horizontal.
                    let (yv, uv, vv) = unsafe {
                        (
                            *y_row.get_unchecked(sx),
                            *u_row.get_unchecked(uv_x * u_pstride),
                            *v_row.get_unchecked(uv_x * v_pstride),
                        )
                    };
                    *dst = yuv_pixel_to_color32(yv, uv, vv, cs);
                }
            } else {
                for (ox, dst) in dst_row.iter_mut().enumerate() {
                    let sx = crop_l + map_x[ox];
                    let uv_x = sx >> 1;
                    let yi = y_row_off + sx;
                    let ui = u_row_off + uv_x * u_pstride;
                    let vi = v_row_off + uv_x * v_pstride;
                    if yi < y_buf.len() && ui < u_buf.len() && vi < v_buf.len() {
                        *dst = yuv_pixel_to_color32(y_buf[yi], u_buf[ui], v_buf[vi], cs);
                    }
                }
            }
        }
    } else {
        for local_y in 0..band_rows {
            let oy = band_y_start + local_y;
            let ry = map_y[oy];
            let dst_row = &mut band_pixels[local_y * out_w_us..(local_y + 1) * out_w_us];
            for (ox, dst) in dst_row.iter_mut().enumerate() {
                let rx = map_x[ox];
                let (sx, sy) = match rot {
                    90 => (crop_l + ry, crop_t + (ch_us - 1 - rx)),
                    180 => (crop_l + (cw_us - 1 - rx), crop_t + (ch_us - 1 - ry)),
                    270 => (crop_l + (cw_us - 1 - ry), crop_t + rx),
                    _ => (crop_l + rx, crop_t + ry),
                };
                let uv_x = sx >> 1;
                let uv_y = sy >> 1;
                let yi = sy * y_stride + sx;
                let ui = uv_y * u_stride + uv_x * u_pstride;
                let vi = uv_y * v_stride + uv_x * v_pstride;
                if yi < y_buf.len() && ui < u_buf.len() && vi < v_buf.len() {
                    *dst = yuv_pixel_to_color32(y_buf[yi], u_buf[ui], v_buf[vi], cs);
                }
            }
        }
    }
}

/// Mengonversi frame YUV 4:2:0 menjadi `ColorImage` RGBA siap render dalam 1 pass
/// (sekaligus cropping, rotasi `0/90/180/270`, dan downscale adaptif dengan multithread 4 inti).
pub fn yuv420_to_rgba_rotated_scaled(
    planes: &Yuv420Planes<'_>,
    max_short: u32,
    max_long: u32,
) -> Option<ColorImage> {
    let cw = planes.crop_width;
    let ch = planes.crop_height;
    if cw < 2 || ch < 2 || planes.y.is_empty() || planes.u.is_empty() || planes.v.is_empty() {
        return None;
    }

    let rot = planes.rotation_degrees.rem_euclid(360);
    let (out_w, out_h) = compute_video_output_dims(cw, ch, rot, max_short, max_long);
    let out_w_us = out_w as usize;
    let out_h_us = out_h as usize;
    let mut pixels = vec![Color32::BLACK; out_w_us * out_h_us];

    let cw_us = cw as usize;
    let ch_us = ch as usize;
    let (rot_w, rot_h) = if rot == 90 || rot == 270 {
        (ch_us, cw_us)
    } else {
        (cw_us, ch_us)
    };
    let map_x: Vec<usize> = (0..out_w_us)
        .map(|ox| ((ox * rot_w + (out_w_us >> 1)) / out_w_us).min(rot_w - 1))
        .collect();
    let map_y: Vec<usize> = (0..out_h_us)
        .map(|oy| ((oy * rot_h + (out_h_us >> 1)) / out_h_us).min(rot_h - 1))
        .collect();

    if out_w_us * out_h_us >= 160_000 {
        let num_threads = 4usize.min(out_h_us);
        let rows_per = out_h_us.div_ceil(num_threads);
        std::thread::scope(|s| {
            let mut rest = pixels.as_mut_slice();
            let mut y_cursor = 0usize;
            for _ in 0..num_threads {
                if rest.is_empty() {
                    break;
                }
                let take_rows = rows_per.min(out_h_us - y_cursor);
                let (band, tail) = rest.split_at_mut(take_rows * out_w_us);
                rest = tail;
                let y0 = y_cursor;
                y_cursor += take_rows;
                let map_x_ref = &map_x;
                let map_y_ref = &map_y;
                s.spawn(move || convert_yuv_band(planes, map_x_ref, map_y_ref, out_w_us, y0, band));
            }
        });
    } else {
        convert_yuv_band(planes, &map_x, &map_y, out_w_us, 0, &mut pixels);
    }

    Some(ColorImage {
        size: [out_w_us, out_h_us],
        source_size: egui::vec2(out_w as f32, out_h as f32),
        pixels,
    })
}

/// Mengonversi buffer PCM float 32-bit atau multi-kanal (>2) ke PCM 16-bit mono/stereo siap `AudioTrack`.
pub fn normalize_pcm_to_i16_bytes(
    raw: &[u8],
    channels: usize,
    is_float_pcm: bool,
    out_bytes: &mut Vec<u8>,
) {
    out_bytes.clear();
    let ch = channels.max(1);
    if !is_float_pcm && ch <= 2 {
        out_bytes.extend_from_slice(raw);
        return;
    }

    if is_float_pcm {
        let sample_count = raw.len() / 4;
        let frames = sample_count / ch;
        let out_ch = ch.min(2);
        out_bytes.reserve(frames * out_ch * 2);
        for f in 0..frames {
            for c in 0..out_ch {
                let off = (f * ch + c) * 4;
                let sample =
                    f32::from_le_bytes([raw[off], raw[off + 1], raw[off + 2], raw[off + 3]]);
                let q = (sample.clamp(-1.0, 1.0) * 32767.0).round() as i16;
                out_bytes.extend_from_slice(&q.to_le_bytes());
            }
        }
    } else {
        // Downmix PCM 16-bit > 2 kanal ke stereo (ambil kanal FL/FR agar tetap bersih & cepat)
        let sample_count = raw.len() / 2;
        let frames = sample_count / ch;
        out_bytes.reserve(frames * 4);
        for f in 0..frames {
            let off_l = (f * ch) * 2;
            let off_r = (f * ch + 1) * 2;
            out_bytes.extend_from_slice(&raw[off_l..off_l + 2]);
            out_bytes.extend_from_slice(&raw[off_r..off_r + 2]);
        }
    }
}

/// Pemutar media native lintas-platform (aktif penuh di Android via NDK `libmediandk`, stub ringan di desktop).
#[cfg(target_os = "android")]
pub use android_imp::{extract_video_first_frame_hd, NativeMediaPlayer};

#[cfg(not(target_os = "android"))]
pub fn extract_video_first_frame_hd(_uri: &str) -> Option<ColorImage> {
    None
}

#[cfg(not(target_os = "android"))]
pub struct NativeMediaPlayer {
    snap: PlaybackSnapshot,
}

#[cfg(not(target_os = "android"))]
impl NativeMediaPlayer {
    pub fn open_with_mode(
        _source_uri: String,
        _fallback_duration_secs: Option<u64>,
        _start_paused: bool,
        _ctx: egui::Context,
    ) -> Self {
        Self {
            snap: PlaybackSnapshot {
                error: Some("Pemutar bawaan hanya dipakai pada perangkat Android.".to_string()),
                ..Default::default()
            },
        }
    }

    pub fn open(
        source_uri: String,
        fallback_duration_secs: Option<u64>,
        ctx: egui::Context,
    ) -> Self {
        Self::open_with_mode(source_uri, fallback_duration_secs, false, ctx)
    }

    pub fn snapshot(&self) -> PlaybackSnapshot {
        self.snap.clone()
    }

    pub fn take_latest_frame(&self) -> Option<DecodedVideoFrame> {
        None
    }

    pub fn set_playing(&self, _playing: bool) {}
    pub fn toggle_playing(&self) {}
    pub fn seek_to_us(&self, _target_us: i64) {}
    pub fn seek_relative_us(&self, _delta_us: i64) {}
    pub fn begin_or_update_scrub(&self, _target_us: i64) {}
    pub fn finish_scrub(&self, _target_us: i64, _resume_playing: bool) {}
    pub fn set_muted(&self, _muted: bool) {}
    pub fn set_looping(&self, _looping: bool) {}
    pub fn set_speed(&self, _speed: f32) {}
    pub fn stop(&mut self) {}
    pub fn stop_async(self) {}
}

#[cfg(target_os = "android")]
mod android_imp {
    use std::ffi::{c_char, c_int, c_long, c_void, CStr, CString};
    use std::fs::File;
    use std::os::fd::FromRawFd;
    use std::ptr;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::{Arc, Condvar, Mutex};
    use std::thread::{self, JoinHandle};
    use std::time::{Duration, Instant};

    use egui::Context;

    use super::{
        compute_video_output_dims, convert_yuv_band, normalize_pcm_to_i16_bytes,
        parse_media_image2, sanitize_extractor_flags_for_codec, should_scrub_decode_forward,
        yuv420_to_rgba_rotated_scaled, DecodedVideoFrame, MediaImage2Layout, MediaStreamInfo,
        PlaybackClock, PlaybackSnapshot, Yuv420Planes, YuvColorSpace,
    };
    use crate::core::android_bridge::{
        android_open_readonly_fd, attach_jni_thread_for_scope, AndroidAudioTrack,
    };

    // -----------------------------------------------------------------------
    // FFI NDK `libmediandk.so` (API 24/28+, 0 crate tambahan)
    // -----------------------------------------------------------------------

    type AMediaExtractor = c_void;
    type AMediaFormat = c_void;
    #[repr(C)]
    struct AMediaCodec {
        _unused: [u8; 0],
    }
    #[repr(C)]
    struct AImageReader {
        _unused: [u8; 0],
    }
    #[repr(C)]
    struct AImage {
        _unused: [u8; 0],
    }
    #[repr(C)]
    struct ANativeWindow {
        _unused: [u8; 0],
    }

    #[repr(C)]
    #[derive(Default)]
    struct AMediaCodecBufferInfo {
        offset: i32,
        size: i32,
        presentation_time_us: i64,
        flags: u32,
    }

    #[repr(C)]
    #[derive(Default)]
    struct AImageCropRect {
        left: i32,
        top: i32,
        right: i32,
        bottom: i32,
    }

    const AMEDIA_OK: i32 = 0;
    const AIMAGE_FORMAT_YUV_420_888: i32 = 0x23;
    const SEEK_PREVIOUS_SYNC: c_int = 0;
    const SEEK_CLOSEST_SYNC: c_int = 2;
    const BUFFER_FLAG_END_OF_STREAM: u32 = 4;
    const INFO_OUTPUT_BUFFERS_CHANGED: isize = -3;
    const INFO_OUTPUT_FORMAT_CHANGED: isize = -2;
    const INFO_TRY_AGAIN_LATER: isize = -1;
    const COLOR_FORMAT_YUV420_PLANAR: i32 = 19;
    const COLOR_FORMAT_YUV420_FLEXIBLE: i32 = 0x7F42_0888;
    const MAX_VIDEO_SHORT_PX: u32 = 720;
    const MAX_VIDEO_LONG_PX: u32 = 1024;

    #[link(name = "mediandk")]
    extern "C" {
        fn AMediaExtractor_new() -> *mut AMediaExtractor;
        fn AMediaExtractor_delete(ex: *mut AMediaExtractor) -> i32;
        fn AMediaExtractor_setDataSourceFd(
            ex: *mut AMediaExtractor,
            fd: c_int,
            offset: i64,
            length: i64,
        ) -> i32;
        fn AMediaExtractor_getTrackCount(ex: *mut AMediaExtractor) -> usize;
        fn AMediaExtractor_getTrackFormat(
            ex: *mut AMediaExtractor,
            idx: usize,
        ) -> *mut AMediaFormat;
        fn AMediaExtractor_selectTrack(ex: *mut AMediaExtractor, idx: usize) -> i32;
        fn AMediaExtractor_readSampleData(
            ex: *mut AMediaExtractor,
            buffer: *mut u8,
            capacity: usize,
        ) -> isize;
        fn AMediaExtractor_getSampleFlags(ex: *mut AMediaExtractor) -> u32;
        fn AMediaExtractor_getSampleTime(ex: *mut AMediaExtractor) -> i64;
        fn AMediaExtractor_advance(ex: *mut AMediaExtractor) -> bool;
        fn AMediaExtractor_seekTo(ex: *mut AMediaExtractor, seek_pos_us: i64, mode: c_int) -> i32;

        fn AMediaFormat_delete(fmt: *mut AMediaFormat) -> i32;
        fn AMediaFormat_getInt32(
            fmt: *mut AMediaFormat,
            name: *const c_char,
            out: *mut i32,
        ) -> bool;
        fn AMediaFormat_getInt64(
            fmt: *mut AMediaFormat,
            name: *const c_char,
            out: *mut i64,
        ) -> bool;
        fn AMediaFormat_getString(
            fmt: *mut AMediaFormat,
            name: *const c_char,
            out: *mut *const c_char,
        ) -> bool;
        fn AMediaFormat_getBuffer(
            fmt: *mut AMediaFormat,
            name: *const c_char,
            data: *mut *mut c_void,
            out_size: *mut usize,
        ) -> bool;
        fn AMediaFormat_setInt32(fmt: *mut AMediaFormat, name: *const c_char, value: i32);

        fn AMediaCodec_createDecoderByType(mime_type: *const c_char) -> *mut AMediaCodec;
        fn AMediaCodec_delete(codec: *mut AMediaCodec) -> i32;
        fn AMediaCodec_configure(
            codec: *mut AMediaCodec,
            format: *const AMediaFormat,
            surface: *mut ANativeWindow,
            crypto: *mut c_void,
            flags: u32,
        ) -> i32;
        fn AMediaCodec_start(codec: *mut AMediaCodec) -> i32;
        fn AMediaCodec_stop(codec: *mut AMediaCodec) -> i32;
        fn AMediaCodec_flush(codec: *mut AMediaCodec) -> i32;
        fn AMediaCodec_dequeueInputBuffer(codec: *mut AMediaCodec, timeout_us: i64) -> isize;
        fn AMediaCodec_getInputBuffer(
            codec: *mut AMediaCodec,
            idx: usize,
            out_size: *mut usize,
        ) -> *mut u8;
        fn AMediaCodec_queueInputBuffer(
            codec: *mut AMediaCodec,
            idx: usize,
            offset: c_long,
            size: usize,
            time: u64,
            flags: u32,
        ) -> i32;
        fn AMediaCodec_dequeueOutputBuffer(
            codec: *mut AMediaCodec,
            info: *mut AMediaCodecBufferInfo,
            timeout_us: i64,
        ) -> isize;
        fn AMediaCodec_getOutputBuffer(
            codec: *mut AMediaCodec,
            idx: usize,
            out_size: *mut usize,
        ) -> *mut u8;
        fn AMediaCodec_getOutputFormat(codec: *mut AMediaCodec) -> *mut AMediaFormat;
        fn AMediaCodec_releaseOutputBuffer(
            codec: *mut AMediaCodec,
            idx: usize,
            render: bool,
        ) -> i32;

        fn AImageReader_new(
            width: i32,
            height: i32,
            format: i32,
            max_images: i32,
            reader: *mut *mut AImageReader,
        ) -> i32;
        fn AImageReader_delete(reader: *mut AImageReader);
        fn AImageReader_getWindow(
            reader: *mut AImageReader,
            window: *mut *mut ANativeWindow,
        ) -> i32;
        fn AImageReader_acquireLatestImage(
            reader: *mut AImageReader,
            image: *mut *mut AImage,
        ) -> i32;

        fn AImage_delete(image: *mut AImage);
        fn AImage_getWidth(image: *const AImage, width: *mut i32) -> i32;
        fn AImage_getHeight(image: *const AImage, height: *mut i32) -> i32;
        fn AImage_getCropRect(image: *const AImage, rect: *mut AImageCropRect) -> i32;
        fn AImage_getPlanePixelStride(
            image: *const AImage,
            plane_idx: c_int,
            pixel_stride: *mut i32,
        ) -> i32;
        fn AImage_getPlaneRowStride(
            image: *const AImage,
            plane_idx: c_int,
            row_stride: *mut i32,
        ) -> i32;
        fn AImage_getPlaneData(
            image: *const AImage,
            plane_idx: c_int,
            data: *mut *mut u8,
            data_length: *mut c_int,
        ) -> i32;
    }

    unsafe fn fmt_get_i32(fmt: *mut AMediaFormat, key: &CStr) -> Option<i32> {
        let mut val = 0i32;
        if AMediaFormat_getInt32(fmt, key.as_ptr(), &mut val) {
            Some(val)
        } else {
            None
        }
    }

    unsafe fn fmt_get_i64(fmt: *mut AMediaFormat, key: &CStr) -> Option<i64> {
        let mut val = 0i64;
        if AMediaFormat_getInt64(fmt, key.as_ptr(), &mut val) {
            Some(val)
        } else {
            None
        }
    }

    unsafe fn fmt_get_str(fmt: *mut AMediaFormat, key: &CStr) -> Option<String> {
        let mut ptr_s: *const c_char = ptr::null();
        if AMediaFormat_getString(fmt, key.as_ptr(), &mut ptr_s) && !ptr_s.is_null() {
            CStr::from_ptr(ptr_s).to_str().ok().map(ToString::to_string)
        } else {
            None
        }
    }

    unsafe fn fmt_get_media_image2(fmt: *mut AMediaFormat) -> Option<MediaImage2Layout> {
        let mut data: *mut c_void = ptr::null_mut();
        let mut size: usize = 0;
        if AMediaFormat_getBuffer(fmt, c"image-data".as_ptr(), &mut data, &mut size)
            && !data.is_null()
            && size >= 84
        {
            let slice = std::slice::from_raw_parts(data.cast::<u8>(), size);
            parse_media_image2(slice)
        } else {
            None
        }
    }

    struct ExtractorGuard(*mut AMediaExtractor);
    // SAFETY: `ExtractorGuard` memegang kepemilikan eksklusif pointer `AMediaExtractor` yang
    // dipindahkan sekali dari thread probe ke thread dekode video tanpa akses konkuren.
    unsafe impl Send for ExtractorGuard {}
    impl Drop for ExtractorGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    let _ = AMediaExtractor_delete(self.0);
                }
            }
        }
    }

    struct FormatGuard(*mut AMediaFormat);
    impl Drop for FormatGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    let _ = AMediaFormat_delete(self.0);
                }
            }
        }
    }

    struct CodecGuard {
        raw: *mut AMediaCodec,
        started: bool,
    }
    impl CodecGuard {
        fn new(raw: *mut AMediaCodec) -> Self {
            Self {
                raw,
                started: false,
            }
        }
    }
    impl Drop for CodecGuard {
        fn drop(&mut self) {
            if !self.raw.is_null() {
                unsafe {
                    if self.started {
                        let _ = AMediaCodec_stop(self.raw);
                    }
                    let _ = AMediaCodec_delete(self.raw);
                }
            }
        }
    }

    // -----------------------------------------------------------------------
    // Pool 3 worker persisten untuk konversi YUV420->RGBA 4-inti tanpa `pthread_create` per frame
    // -----------------------------------------------------------------------

    #[derive(Clone, Copy, Default)]
    struct YuvBandJob {
        generation: u64,
        planes_ptr: usize,
        map_x_ptr: usize,
        map_x_len: usize,
        map_y_ptr: usize,
        map_y_len: usize,
        pixels_ptr: usize,
        out_w: usize,
        out_h: usize,
    }

    struct YuvPoolState {
        job: YuvBandJob,
        completed: usize,
        quit: bool,
    }

    struct YuvPoolInner {
        state: Mutex<YuvPoolState>,
        work_cond: Condvar,
        done_cond: Condvar,
    }

    struct YuvWorkerPool {
        inner: Arc<YuvPoolInner>,
        workers: Vec<JoinHandle<()>>,
        map_x_cache: Vec<usize>,
        map_y_cache: Vec<usize>,
        cached_dims: (usize, usize, usize, usize),
    }

    impl YuvWorkerPool {
        const HELPER_THREADS: usize = 3;

        fn new() -> Self {
            let inner = Arc::new(YuvPoolInner {
                state: Mutex::new(YuvPoolState {
                    job: YuvBandJob::default(),
                    completed: Self::HELPER_THREADS,
                    quit: false,
                }),
                work_cond: Condvar::new(),
                done_cond: Condvar::new(),
            });
            let mut workers = Vec::with_capacity(Self::HELPER_THREADS);
            for helper_idx in 0..Self::HELPER_THREADS {
                let inner_c = inner.clone();
                if let Ok(h) = thread::Builder::new()
                    .name(format!("simpan-yuv-{helper_idx}"))
                    .spawn(move || {
                        let mut last_gen = 0u64;
                        let band_idx = helper_idx + 1;
                        let total_bands = Self::HELPER_THREADS + 1;
                        loop {
                            let job = {
                                let mut st = inner_c.state.lock().unwrap();
                                while st.job.generation == last_gen && !st.quit {
                                    st = inner_c.work_cond.wait(st).unwrap();
                                }
                                if st.quit {
                                    return;
                                }
                                last_gen = st.job.generation;
                                st.job
                            };

                            let rows_per = job.out_h.div_ceil(total_bands);
                            let y0 = band_idx * rows_per;
                            if y0 < job.out_h {
                                let take = rows_per.min(job.out_h - y0);
                                unsafe {
                                    let planes = &*(job.planes_ptr as *const Yuv420Planes<'_>);
                                    let map_x = std::slice::from_raw_parts(
                                        job.map_x_ptr as *const usize,
                                        job.map_x_len,
                                    );
                                    let map_y = std::slice::from_raw_parts(
                                        job.map_y_ptr as *const usize,
                                        job.map_y_len,
                                    );
                                    let dst = std::slice::from_raw_parts_mut(
                                        (job.pixels_ptr as *mut egui::Color32).add(y0 * job.out_w),
                                        take * job.out_w,
                                    );
                                    convert_yuv_band(planes, map_x, map_y, job.out_w, y0, dst);
                                }
                            }

                            let mut st = inner_c.state.lock().unwrap();
                            st.completed += 1;
                            if st.completed >= Self::HELPER_THREADS {
                                inner_c.done_cond.notify_one();
                            }
                        }
                    })
                {
                    workers.push(h);
                }
            }
            Self {
                inner,
                workers,
                map_x_cache: Vec::new(),
                map_y_cache: Vec::new(),
                cached_dims: (0, 0, 0, 0),
            }
        }

        fn convert(
            &mut self,
            planes: &Yuv420Planes<'_>,
            max_short: u32,
            max_long: u32,
        ) -> Option<egui::ColorImage> {
            let cw = planes.crop_width;
            let ch = planes.crop_height;
            if cw < 2 || ch < 2 || planes.y.is_empty() || planes.u.is_empty() || planes.v.is_empty()
            {
                return None;
            }
            let rot = planes.rotation_degrees.rem_euclid(360);
            let (out_w, out_h) = compute_video_output_dims(cw, ch, rot, max_short, max_long);
            let out_w_us = out_w as usize;
            let out_h_us = out_h as usize;
            let (rot_w, rot_h) = if rot == 90 || rot == 270 {
                (ch as usize, cw as usize)
            } else {
                (cw as usize, ch as usize)
            };

            if self.cached_dims != (out_w_us, out_h_us, rot_w, rot_h) {
                self.map_x_cache.clear();
                self.map_x_cache.extend(
                    (0..out_w_us)
                        .map(|ox| ((ox * rot_w + (out_w_us >> 1)) / out_w_us).min(rot_w - 1)),
                );
                self.map_y_cache.clear();
                self.map_y_cache.extend(
                    (0..out_h_us)
                        .map(|oy| ((oy * rot_h + (out_h_us >> 1)) / out_h_us).min(rot_h - 1)),
                );
                self.cached_dims = (out_w_us, out_h_us, rot_w, rot_h);
            }

            let mut pixels = vec![egui::Color32::BLACK; out_w_us * out_h_us];
            let helper_count = self.workers.len();
            if helper_count == Self::HELPER_THREADS && out_w_us * out_h_us >= 120_000 {
                let total_bands = helper_count + 1;
                let rows_per = out_h_us.div_ceil(total_bands);
                let y0_rows = rows_per.min(out_h_us);
                {
                    let mut st = self.inner.state.lock().unwrap();
                    let next_gen = st.job.generation.wrapping_add(1).max(1);
                    st.completed = 0;
                    st.job = YuvBandJob {
                        generation: next_gen,
                        planes_ptr: (planes as *const Yuv420Planes<'_>) as usize,
                        map_x_ptr: self.map_x_cache.as_ptr() as usize,
                        map_x_len: self.map_x_cache.len(),
                        map_y_ptr: self.map_y_cache.as_ptr() as usize,
                        map_y_len: self.map_y_cache.len(),
                        pixels_ptr: pixels.as_mut_ptr() as usize,
                        out_w: out_w_us,
                        out_h: out_h_us,
                    };
                    self.inner.work_cond.notify_all();
                }

                // Jalankan pita 0 langsung di thread pemanggil paralel bersama 3 helper
                convert_yuv_band(
                    planes,
                    &self.map_x_cache,
                    &self.map_y_cache,
                    out_w_us,
                    0,
                    &mut pixels[..y0_rows * out_w_us],
                );

                let mut st = self.inner.state.lock().unwrap();
                while st.completed < helper_count {
                    st = self.inner.done_cond.wait(st).unwrap();
                }
            } else {
                convert_yuv_band(
                    planes,
                    &self.map_x_cache,
                    &self.map_y_cache,
                    out_w_us,
                    0,
                    &mut pixels,
                );
            }

            Some(egui::ColorImage {
                size: [out_w_us, out_h_us],
                source_size: egui::vec2(out_w as f32, out_h as f32),
                pixels,
            })
        }
    }

    impl Drop for YuvWorkerPool {
        fn drop(&mut self) {
            if let Ok(mut st) = self.inner.state.lock() {
                st.quit = true;
            }
            self.inner.work_cond.notify_all();
            for h in self.workers.drain(..) {
                let _ = h.join();
            }
        }
    }

    struct ImageReaderGuard(*mut AImageReader);
    impl Drop for ImageReaderGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    AImageReader_delete(self.0);
                }
            }
        }
    }

    fn open_extractor_for_uri(uri: &str) -> Result<ExtractorGuard, String> {
        let (fd, offset, len) = android_open_readonly_fd(uri)?;
        let ex = unsafe { AMediaExtractor_new() };
        if ex.is_null() {
            unsafe {
                let _ = File::from_raw_fd(fd);
            }
            return Err("Gagal membuat AMediaExtractor.".to_string());
        }
        let guard = ExtractorGuard(ex);
        let status = unsafe { AMediaExtractor_setDataSourceFd(ex, fd, offset, len) };
        // `AMediaExtractor_setDataSourceFd` menduplikasi fd secara internal; tutup fd asli agar nol leak.
        unsafe {
            let _ = File::from_raw_fd(fd);
        }
        if status != AMEDIA_OK {
            return Err(format!("Berkas media tidak dapat dibaca (kode {status})."));
        }
        Ok(guard)
    }

    struct SharedState {
        clock: PlaybackClock,
        muted: bool,
        looping: bool,
        ready: bool,
        info: MediaStreamInfo,
        error: Option<String>,
        video_eos: bool,
        audio_eos: bool,
        control_seq: u64,
        startup_anchored: bool,
        scrubbing: bool,
        scrub_target_us: i64,
        scrub_seq: u64,
    }

    struct PlayerShared {
        state: Mutex<SharedState>,
        cond: Condvar,
        stop: AtomicBool,
        latest_frame: Mutex<Option<DecodedVideoFrame>>,
        frame_seq: AtomicU64,
        ctx: Context,
    }

    impl PlayerShared {
        fn notify(&self) {
            self.cond.notify_all();
        }

        fn check_eos_locked(&self, st: &mut SharedState, now: Instant) -> bool {
            let video_done = !st.info.has_video || st.video_eos;
            let audio_done = !st.info.has_audio || st.audio_eos;
            if video_done && audio_done && !st.clock.ended {
                if st.looping {
                    st.video_eos = false;
                    st.audio_eos = false;
                    st.clock.seek_to(0, now);
                    st.clock.set_playing(true, now);
                    self.cond.notify_all();
                    return true;
                } else {
                    st.clock.mark_ended(now);
                    self.ctx.request_repaint();
                }
            }
            false
        }
    }

    pub struct NativeMediaPlayer {
        shared: Arc<PlayerShared>,
        workers: Vec<JoinHandle<()>>,
    }

    impl NativeMediaPlayer {
        pub fn open(source_uri: String, fallback_duration_secs: Option<u64>, ctx: Context) -> Self {
            Self::open_with_mode(source_uri, fallback_duration_secs, false, ctx)
        }

        pub fn open_with_mode(
            source_uri: String,
            fallback_duration_secs: Option<u64>,
            start_paused: bool,
            ctx: Context,
        ) -> Self {
            let fallback_us = fallback_duration_secs
                .map(|s| s.saturating_mul(1_000_000) as i64)
                .unwrap_or(0);
            let mut clock = PlaybackClock::new(fallback_us);
            if start_paused {
                clock.playing = false;
            }
            let shared = Arc::new(PlayerShared {
                state: Mutex::new(SharedState {
                    clock,
                    muted: false,
                    looping: false,
                    ready: false,
                    info: MediaStreamInfo {
                        duration_us: fallback_us,
                        display_width: 0,
                        display_height: 0,
                        has_video: true,
                        has_audio: false,
                    },
                    error: None,
                    video_eos: false,
                    audio_eos: false,
                    control_seq: 0,
                    startup_anchored: false,
                    scrubbing: false,
                    scrub_target_us: 0,
                    scrub_seq: 0,
                }),
                cond: Condvar::new(),
                stop: AtomicBool::new(false),
                latest_frame: Mutex::new(None),
                frame_seq: AtomicU64::new(0),
                ctx,
            });

            let mut workers = Vec::new();
            let shared_init = shared.clone();
            if let Ok(h) = thread::Builder::new()
                .name("simpan-media-coord".into())
                .spawn(move || coordinator_thread(source_uri, fallback_us, shared_init))
            {
                workers.push(h);
            }

            Self { shared, workers }
        }

        pub fn snapshot(&self) -> PlaybackSnapshot {
            let st = self.shared.state.lock().unwrap();
            let pos = st.clock.position_us_at(Instant::now());
            PlaybackSnapshot {
                ready: st.ready,
                playing: st.clock.playing,
                ended: st.clock.ended,
                muted: st.muted,
                looping: st.looping,
                speed: st.clock.speed,
                position_us: pos,
                duration_us: st.clock.duration_us.max(st.info.duration_us),
                has_video: st.info.has_video,
                has_audio: st.info.has_audio,
                display_width: st.info.display_width,
                display_height: st.info.display_height,
                error: st.error.clone(),
            }
        }

        pub fn take_latest_frame(&self) -> Option<DecodedVideoFrame> {
            self.shared.latest_frame.lock().ok()?.take()
        }

        pub fn set_playing(&self, playing: bool) {
            let now = Instant::now();
            let mut st = self.shared.state.lock().unwrap();
            if playing && st.clock.ended {
                st.video_eos = false;
                st.audio_eos = false;
                st.startup_anchored = false;
                st.clock.seek_to(0, now);
            }
            st.clock.set_playing(playing, now);
            st.control_seq = st.control_seq.wrapping_add(1);
            drop(st);
            self.shared.notify();
            self.shared.ctx.request_repaint();
        }

        pub fn toggle_playing(&self) {
            let playing_now = {
                let st = self.shared.state.lock().unwrap();
                st.clock.playing && !st.clock.ended
            };
            self.set_playing(!playing_now);
        }

        pub fn seek_to_us(&self, target_us: i64) {
            let now = Instant::now();
            let mut st = self.shared.state.lock().unwrap();
            st.scrubbing = false;
            st.video_eos = false;
            st.audio_eos = false;
            st.startup_anchored = false;
            st.clock.seek_to(target_us, now);
            st.control_seq = st.control_seq.wrapping_add(1);
            drop(st);
            self.shared.notify();
            self.shared.ctx.request_repaint();
        }

        pub fn seek_relative_us(&self, delta_us: i64) {
            let now = Instant::now();
            let mut st = self.shared.state.lock().unwrap();
            let cur = st.clock.position_us_at(now);
            st.scrubbing = false;
            st.video_eos = false;
            st.audio_eos = false;
            st.startup_anchored = false;
            st.clock.seek_to(cur + delta_us, now);
            st.control_seq = st.control_seq.wrapping_add(1);
            drop(st);
            self.shared.notify();
            self.shared.ctx.request_repaint();
        }

        /// Memperbarui target pratinjau realtime saat jari menggeser seekbar.
        /// Posisi terbaru selalu dikoalesensikan tanpa memblokir UI atau membunyikan audio.
        pub fn begin_or_update_scrub(&self, target_us: i64) {
            let now = Instant::now();
            let mut st = self.shared.state.lock().unwrap();
            let clamped = st.clock.set_scrub_preview(target_us, now);
            st.scrubbing = true;
            st.scrub_target_us = clamped;
            st.scrub_seq = st.scrub_seq.wrapping_add(1);
            st.video_eos = false;
            st.audio_eos = false;
            st.control_seq = st.control_seq.wrapping_add(1);
            drop(st);
            self.shared.notify();
            self.shared.ctx.request_repaint();
        }

        /// Mengakhiri mode scrub dengan 1 seek presisi pada posisi akhir dan memulihkan putar/jeda.
        pub fn finish_scrub(&self, target_us: i64, resume_playing: bool) {
            let now = Instant::now();
            let mut st = self.shared.state.lock().unwrap();
            st.scrubbing = false;
            st.video_eos = false;
            st.audio_eos = false;
            st.startup_anchored = false;
            st.clock.seek_to(target_us, now);
            st.clock.set_playing(resume_playing, now);
            st.control_seq = st.control_seq.wrapping_add(1);
            drop(st);
            self.shared.notify();
            self.shared.ctx.request_repaint();
        }

        pub fn set_muted(&self, muted: bool) {
            let mut st = self.shared.state.lock().unwrap();
            st.muted = muted;
            st.control_seq = st.control_seq.wrapping_add(1);
            drop(st);
            self.shared.notify();
        }

        pub fn set_looping(&self, looping: bool) {
            let mut st = self.shared.state.lock().unwrap();
            st.looping = looping;
            drop(st);
            self.shared.notify();
        }

        pub fn set_speed(&self, speed: f32) {
            let now = Instant::now();
            let mut st = self.shared.state.lock().unwrap();
            st.clock.set_speed(speed, now);
            st.control_seq = st.control_seq.wrapping_add(1);
            drop(st);
            self.shared.notify();
        }

        pub fn stop(&mut self) {
            self.shared.stop.store(true, Ordering::Release);
            self.shared.notify();
            for handle in self.workers.drain(..) {
                let _ = handle.join();
            }
        }

        /// Menghentikan pemutar secara instan tanpa memblokir thread UI (`android_main`),
        /// melepaskan dekoder hardware dan `AudioTrack` di thread bersih latar belakang.
        pub fn stop_async(mut self) {
            self.shared.stop.store(true, Ordering::Release);
            self.shared.notify();
            let workers = std::mem::take(&mut self.workers);
            if workers.is_empty() {
                return;
            }
            let _ = thread::Builder::new()
                .name("simpan-media-stop".into())
                .spawn(move || {
                    for h in workers {
                        let _ = h.join();
                    }
                });
        }
    }

    impl Drop for NativeMediaPlayer {
        fn drop(&mut self) {
            self.stop();
        }
    }

    struct TrackSummary {
        video_idx: Option<usize>,
        video_mime: Option<String>,
        video_width: u32,
        video_height: u32,
        video_rotation: i32,
        video_color_std: Option<i32>,
        video_color_range: Option<i32>,
        audio_idx: Option<usize>,
        audio_mime: Option<String>,
        audio_sample_rate: i32,
        audio_channels: i32,
        duration_us: i64,
    }

    fn probe_tracks(uri: &str, fallback_us: i64) -> Result<(TrackSummary, ExtractorGuard), String> {
        let ex = open_extractor_for_uri(uri)?;
        let count = unsafe { AMediaExtractor_getTrackCount(ex.0) };
        let mut summary = TrackSummary {
            video_idx: None,
            video_mime: None,
            video_width: 0,
            video_height: 0,
            video_rotation: 0,
            video_color_std: None,
            video_color_range: None,
            audio_idx: None,
            audio_mime: None,
            audio_sample_rate: 44100,
            audio_channels: 2,
            duration_us: fallback_us,
        };

        for idx in 0..count {
            let fmt_raw = unsafe { AMediaExtractor_getTrackFormat(ex.0, idx) };
            if fmt_raw.is_null() {
                continue;
            }
            let fmt = FormatGuard(fmt_raw);
            let mime = unsafe { fmt_get_str(fmt.0, c"mime") }.unwrap_or_default();
            if let Some(dur) = unsafe { fmt_get_i64(fmt.0, c"durationUs") } {
                if dur > summary.duration_us {
                    summary.duration_us = dur;
                }
            }
            if mime.starts_with("video/") && summary.video_idx.is_none() {
                summary.video_idx = Some(idx);
                summary.video_mime = Some(mime);
                summary.video_width =
                    unsafe { fmt_get_i32(fmt.0, c"width") }.unwrap_or(0).max(0) as u32;
                summary.video_height =
                    unsafe { fmt_get_i32(fmt.0, c"height") }.unwrap_or(0).max(0) as u32;
                summary.video_rotation =
                    unsafe { fmt_get_i32(fmt.0, c"rotation-degrees") }.unwrap_or(0);
                summary.video_color_std = unsafe { fmt_get_i32(fmt.0, c"color-standard") };
                summary.video_color_range = unsafe { fmt_get_i32(fmt.0, c"color-range") };
            } else if mime.starts_with("audio/") && summary.audio_idx.is_none() {
                summary.audio_idx = Some(idx);
                summary.audio_mime = Some(mime);
                summary.audio_sample_rate = unsafe { fmt_get_i32(fmt.0, c"sample-rate") }
                    .unwrap_or(44100)
                    .clamp(8000, 192000);
                summary.audio_channels = unsafe { fmt_get_i32(fmt.0, c"channel-count") }
                    .unwrap_or(2)
                    .clamp(1, 8);
            }
        }

        if summary.video_idx.is_none() && summary.audio_idx.is_none() {
            return Err("Berkas tidak memiliki trek video maupun audio yang didukung.".to_string());
        }
        Ok((summary, ex))
    }

    /// Mengekstrak 1 frame video pertama beresolusi penuh (hingga 720x1024 px) secara senyap
    /// dari berkas video lokal memakai dekoder hardware `AMediaCodec` agar saat pengguna
    /// mengetuk kartu video, Frame 0 langsung 100% tajam HD tanpa pernah tampil buram.
    pub fn extract_video_first_frame_hd(uri: &str) -> Option<egui::ColorImage> {
        let (summary, ex) = probe_tracks(uri, 0).ok()?;
        let v_idx = summary.video_idx?;
        let v_mime = summary.video_mime?;
        if unsafe { AMediaExtractor_selectTrack(ex.0, v_idx) } != AMEDIA_OK {
            return None;
        }
        unsafe {
            let _ = AMediaExtractor_seekTo(ex.0, 0, SEEK_PREVIOUS_SYNC);
        }
        let track_fmt_raw = unsafe { AMediaExtractor_getTrackFormat(ex.0, v_idx) };
        if track_fmt_raw.is_null() {
            return None;
        }
        let track_fmt = FormatGuard(track_fmt_raw);
        let c_mime = CString::new(v_mime.as_str()).ok()?;
        let codec_raw = unsafe { AMediaCodec_createDecoderByType(c_mime.as_ptr()) };
        if codec_raw.is_null() {
            return None;
        }
        let mut codec = CodecGuard::new(codec_raw);
        unsafe {
            AMediaFormat_setInt32(
                track_fmt.0,
                c"color-format".as_ptr(),
                COLOR_FORMAT_YUV420_FLEXIBLE,
            );
        }
        if unsafe {
            AMediaCodec_configure(codec.raw, track_fmt.0, ptr::null_mut(), ptr::null_mut(), 0)
        } != AMEDIA_OK
        {
            return None;
        }
        if unsafe { AMediaCodec_start(codec.raw) } != AMEDIA_OK {
            return None;
        }
        codec.started = true;

        let init_w = summary.video_width.max(2);
        let init_h = summary.video_height.max(2);
        let mut layout = ByteBufferLayout {
            width: init_w,
            height: init_h,
            stride: init_w as usize,
            slice_height: init_h as usize,
            crop_left: 0,
            crop_top: 0,
            crop_width: init_w,
            crop_height: init_h,
            color_format: COLOR_FORMAT_YUV420_FLEXIBLE,
            color_space: YuvColorSpace::resolve(
                summary.video_color_std,
                summary.video_color_range,
                init_w,
                init_h,
            ),
            image2: None,
        };

        let deadline = Instant::now() + Duration::from_millis(650);
        let mut input_eos = false;
        let mut packets_fed = 0u32;

        while Instant::now() < deadline {
            if !input_eos && packets_fed < 24 {
                let in_idx = unsafe { AMediaCodec_dequeueInputBuffer(codec.raw, 2_000) };
                if in_idx >= 0 {
                    let mut cap = 0usize;
                    let in_ptr =
                        unsafe { AMediaCodec_getInputBuffer(codec.raw, in_idx as usize, &mut cap) };
                    if !in_ptr.is_null() && cap > 0 {
                        let sample_size =
                            unsafe { AMediaExtractor_readSampleData(ex.0, in_ptr, cap) };
                        if sample_size < 0 {
                            unsafe {
                                let _ = AMediaCodec_queueInputBuffer(
                                    codec.raw,
                                    in_idx as usize,
                                    0,
                                    0,
                                    0,
                                    BUFFER_FLAG_END_OF_STREAM,
                                );
                            }
                            input_eos = true;
                        } else {
                            let pts = unsafe { AMediaExtractor_getSampleTime(ex.0) }.max(0) as u64;
                            let flags = sanitize_extractor_flags_for_codec(unsafe {
                                AMediaExtractor_getSampleFlags(ex.0)
                            });
                            unsafe {
                                let _ = AMediaCodec_queueInputBuffer(
                                    codec.raw,
                                    in_idx as usize,
                                    0,
                                    sample_size as usize,
                                    pts,
                                    flags,
                                );
                                let _ = AMediaExtractor_advance(ex.0);
                            }
                            packets_fed += 1;
                        }
                    }
                }
            }

            let mut info = AMediaCodecBufferInfo::default();
            let out_idx = unsafe { AMediaCodec_dequeueOutputBuffer(codec.raw, &mut info, 8_000) };
            if out_idx == INFO_OUTPUT_FORMAT_CHANGED {
                let fmt_raw = unsafe { AMediaCodec_getOutputFormat(codec.raw) };
                if !fmt_raw.is_null() {
                    let fmt = FormatGuard(fmt_raw);
                    layout = unsafe {
                        parse_output_layout(
                            fmt.0,
                            layout.width,
                            layout.height,
                            summary.video_color_std,
                            summary.video_color_range,
                        )
                    };
                }
            } else if out_idx >= 0 {
                let mut out_size = 0usize;
                let out_ptr = unsafe {
                    AMediaCodec_getOutputBuffer(codec.raw, out_idx as usize, &mut out_size)
                };
                let img = if !out_ptr.is_null() && info.size > 0 {
                    let off = info.offset.max(0) as usize;
                    let end = off.saturating_add(info.size as usize).min(out_size);
                    if end > off {
                        let slice =
                            unsafe { std::slice::from_raw_parts(out_ptr.add(off), end - off) };
                        decode_byte_buffer_frame(slice, layout, summary.video_rotation, None)
                    } else {
                        None
                    }
                } else {
                    None
                };
                unsafe {
                    let _ = AMediaCodec_releaseOutputBuffer(codec.raw, out_idx as usize, false);
                }
                if img.is_some() {
                    return img;
                }
                if (info.flags & BUFFER_FLAG_END_OF_STREAM) != 0 {
                    break;
                }
            }
        }
        None
    }

    fn coordinator_thread(source_uri: String, fallback_us: i64, shared: Arc<PlayerShared>) {
        let _jni_guard = attach_jni_thread_for_scope();
        if shared.stop.load(Ordering::Acquire) {
            return;
        }
        let (summary, probed_ex) = match probe_tracks(&source_uri, fallback_us) {
            Ok(pair) => pair,
            Err(err) => {
                if let Ok(mut st) = shared.state.lock() {
                    st.error = Some(err);
                    st.clock.playing = false;
                }
                shared.ctx.request_repaint();
                return;
            }
        };
        if shared.stop.load(Ordering::Acquire) {
            return;
        }
        let mut reusable_ex = Some(probed_ex);

        let rot = summary.video_rotation.rem_euclid(360);
        let (disp_w, disp_h) = if rot == 90 || rot == 270 {
            (summary.video_height, summary.video_width)
        } else {
            (summary.video_width, summary.video_height)
        };

        {
            let mut st = shared.state.lock().unwrap();
            st.info = MediaStreamInfo {
                duration_us: summary.duration_us,
                display_width: disp_w,
                display_height: disp_h,
                has_video: summary.video_idx.is_some(),
                has_audio: summary.audio_idx.is_some(),
            };
            st.clock.duration_us = summary.duration_us;
            st.clock.anchor = Instant::now();
            st.ready = true;
        }
        shared.ctx.request_repaint();

        let mut child_handles = Vec::new();

        if let (Some(v_idx), Some(v_mime)) = (summary.video_idx, summary.video_mime.clone()) {
            let uri_v = source_uri.clone();
            let sh_v = shared.clone();
            let v_w = summary.video_width;
            let v_h = summary.video_height;
            let v_rot = summary.video_rotation;
            let v_cs = summary.video_color_std;
            let v_cr = summary.video_color_range;
            let v_ex = reusable_ex.take();
            if let Ok(h) = thread::Builder::new()
                .name("simpan-video-dec".into())
                .spawn(move || {
                    video_decode_thread(
                        uri_v, v_ex, v_idx, v_mime, v_w, v_h, v_rot, v_cs, v_cr, sh_v,
                    );
                })
            {
                child_handles.push(h);
            }
        }

        if let (Some(a_idx), Some(a_mime)) = (summary.audio_idx, summary.audio_mime.clone()) {
            let uri_a = source_uri;
            let sh_a = shared.clone();
            let sr = summary.audio_sample_rate;
            let ch = summary.audio_channels;
            if let Ok(h) = thread::Builder::new()
                .name("simpan-audio-dec".into())
                .spawn(move || {
                    audio_decode_thread(uri_a, a_idx, a_mime, sr, ch, sh_a);
                })
            {
                child_handles.push(h);
            }
        }

        for h in child_handles {
            let _ = h.join();
        }
    }

    #[derive(Clone, Copy)]
    struct ByteBufferLayout {
        width: u32,
        height: u32,
        stride: usize,
        slice_height: usize,
        crop_left: u32,
        crop_top: u32,
        crop_width: u32,
        crop_height: u32,
        color_format: i32,
        color_space: YuvColorSpace,
        image2: Option<MediaImage2Layout>,
    }

    unsafe fn parse_output_layout(
        fmt: *mut AMediaFormat,
        fallback_w: u32,
        fallback_h: u32,
        fallback_std: Option<i32>,
        fallback_range: Option<i32>,
    ) -> ByteBufferLayout {
        let width = fmt_get_i32(fmt, c"width")
            .unwrap_or(fallback_w as i32)
            .max(2) as u32;
        let height = fmt_get_i32(fmt, c"height")
            .unwrap_or(fallback_h as i32)
            .max(2) as u32;
        let stride = fmt_get_i32(fmt, c"stride")
            .unwrap_or(width as i32)
            .max(width as i32) as usize;
        let slice_height = fmt_get_i32(fmt, c"slice-height")
            .unwrap_or(height as i32)
            .max(height as i32) as usize;
        let color_format =
            fmt_get_i32(fmt, c"color-format").unwrap_or(COLOR_FORMAT_YUV420_FLEXIBLE);
        let image2 = fmt_get_media_image2(fmt);

        let crop_l = fmt_get_i32(fmt, c"crop-left").unwrap_or(0).max(0) as u32;
        let crop_t = fmt_get_i32(fmt, c"crop-top").unwrap_or(0).max(0) as u32;
        let crop_r = fmt_get_i32(fmt, c"crop-right")
            .map(|r| (r + 1).max(crop_l as i32 + 2) as u32)
            .unwrap_or(width)
            .min(width);
        let crop_b = fmt_get_i32(fmt, c"crop-bottom")
            .map(|b| (b + 1).max(crop_t as i32 + 2) as u32)
            .unwrap_or(height)
            .min(height);
        let crop_w = crop_r.saturating_sub(crop_l).max(2);
        let crop_h = crop_b.saturating_sub(crop_t).max(2);

        let cs = YuvColorSpace::resolve(
            fmt_get_i32(fmt, c"color-standard").or(fallback_std),
            fmt_get_i32(fmt, c"color-range").or(fallback_range),
            crop_w,
            crop_h,
        );

        ByteBufferLayout {
            width,
            height,
            stride,
            slice_height,
            crop_left: crop_l,
            crop_top: crop_t,
            crop_width: crop_w,
            crop_height: crop_h,
            color_format,
            color_space: cs,
            image2,
        }
    }

    fn decode_image_reader_frame(
        reader: *mut AImageReader,
        rotation: i32,
        color_space: YuvColorSpace,
        pool: Option<&mut YuvWorkerPool>,
    ) -> Result<Option<egui::ColorImage>, ()> {
        let mut image: *mut AImage = ptr::null_mut();
        for attempt in 0..32 {
            let status = unsafe { AImageReader_acquireLatestImage(reader, &mut image) };
            if status == AMEDIA_OK && !image.is_null() {
                break;
            }
            if attempt < 31 {
                thread::sleep(Duration::from_micros(700));
            }
        }
        if image.is_null() {
            return Ok(None);
        }

        let converted = unsafe {
            let mut w = 0i32;
            let mut h = 0i32;
            let _ = AImage_getWidth(image, &mut w);
            let _ = AImage_getHeight(image, &mut h);
            let mut crop = AImageCropRect::default();
            let has_crop = AImage_getCropRect(image, &mut crop) == AMEDIA_OK
                && crop.right > crop.left
                && crop.bottom > crop.top;

            let (crop_l, crop_t, crop_w, crop_h) = if has_crop {
                (
                    crop.left.max(0) as u32,
                    crop.top.max(0) as u32,
                    (crop.right - crop.left).max(2) as u32,
                    (crop.bottom - crop.top).max(2) as u32,
                )
            } else {
                (0, 0, w.max(2) as u32, h.max(2) as u32)
            };

            let mut y_ptr: *mut u8 = ptr::null_mut();
            let mut y_len: c_int = 0;
            let mut y_stride = 0i32;
            let mut u_ptr: *mut u8 = ptr::null_mut();
            let mut u_len: c_int = 0;
            let mut u_stride = 0i32;
            let mut u_pstride = 1i32;
            let mut v_ptr: *mut u8 = ptr::null_mut();
            let mut v_len: c_int = 0;
            let mut v_stride = 0i32;
            let mut v_pstride = 1i32;

            let ok = AImage_getPlaneData(image, 0, &mut y_ptr, &mut y_len) == AMEDIA_OK
                && AImage_getPlaneRowStride(image, 0, &mut y_stride) == AMEDIA_OK
                && AImage_getPlaneData(image, 1, &mut u_ptr, &mut u_len) == AMEDIA_OK
                && AImage_getPlaneRowStride(image, 1, &mut u_stride) == AMEDIA_OK
                && AImage_getPlanePixelStride(image, 1, &mut u_pstride) == AMEDIA_OK
                && AImage_getPlaneData(image, 2, &mut v_ptr, &mut v_len) == AMEDIA_OK
                && AImage_getPlaneRowStride(image, 2, &mut v_stride) == AMEDIA_OK
                && AImage_getPlanePixelStride(image, 2, &mut v_pstride) == AMEDIA_OK
                && !y_ptr.is_null()
                && !u_ptr.is_null()
                && !v_ptr.is_null()
                && y_len > 0
                && u_len > 0
                && v_len > 0;

            let res = if ok {
                let planes = Yuv420Planes {
                    y: std::slice::from_raw_parts(y_ptr, y_len as usize),
                    y_row_stride: y_stride.max(1) as usize,
                    u: std::slice::from_raw_parts(u_ptr, u_len as usize),
                    u_row_stride: u_stride.max(1) as usize,
                    u_pixel_stride: u_pstride.max(1) as usize,
                    v: std::slice::from_raw_parts(v_ptr, v_len as usize),
                    v_row_stride: v_stride.max(1) as usize,
                    v_pixel_stride: v_pstride.max(1) as usize,
                    crop_left: crop_l,
                    crop_top: crop_t,
                    crop_width: crop_w,
                    crop_height: crop_h,
                    rotation_degrees: rotation,
                    color_space,
                };
                let img = if let Some(p) = pool {
                    p.convert(&planes, MAX_VIDEO_SHORT_PX, MAX_VIDEO_LONG_PX)
                } else {
                    yuv420_to_rgba_rotated_scaled(&planes, MAX_VIDEO_SHORT_PX, MAX_VIDEO_LONG_PX)
                };
                Ok(img)
            } else {
                Err(())
            };

            AImage_delete(image);
            res
        };

        converted
    }

    fn decode_byte_buffer_frame(
        buf: &[u8],
        layout: ByteBufferLayout,
        rotation: i32,
        pool: Option<&mut YuvWorkerPool>,
    ) -> Option<egui::ColorImage> {
        // Jalur primer eksak: gunakan header `MediaImage2` (`image-data`) bila disediakan Codec2
        if let Some(img2) = layout.image2 {
            if img2.y.offset < buf.len() && img2.u.offset < buf.len() && img2.v.offset < buf.len() {
                let planes = Yuv420Planes {
                    y: &buf[img2.y.offset..],
                    y_row_stride: img2.y.row_inc,
                    u: &buf[img2.u.offset..],
                    u_row_stride: img2.u.row_inc,
                    u_pixel_stride: img2.u.col_inc,
                    v: &buf[img2.v.offset..],
                    v_row_stride: img2.v.row_inc,
                    v_pixel_stride: img2.v.col_inc,
                    crop_left: layout.crop_left,
                    crop_top: layout.crop_top,
                    crop_width: layout.crop_width,
                    crop_height: layout.crop_height,
                    rotation_degrees: rotation,
                    color_space: layout.color_space,
                };
                return if let Some(p) = pool {
                    p.convert(&planes, MAX_VIDEO_SHORT_PX, MAX_VIDEO_LONG_PX)
                } else {
                    yuv420_to_rgba_rotated_scaled(&planes, MAX_VIDEO_SHORT_PX, MAX_VIDEO_LONG_PX)
                };
            }
        }

        let y_size = layout.stride.saturating_mul(layout.slice_height);
        if y_size >= buf.len() {
            return None;
        }
        let y_plane = &buf[..y_size];
        let rest = &buf[y_size..];

        // Fallback tanpa `image-data`: I420 planar (19 atau Flexible default Codec2) vs NV12 (21)
        let is_planar = layout.color_format == COLOR_FORMAT_YUV420_PLANAR
            || layout.color_format == COLOR_FORMAT_YUV420_FLEXIBLE;
        if is_planar {
            let uv_stride = (layout.stride / 2).max(1);
            let uv_rows = (layout.slice_height / 2).max(1);
            let u_size = uv_stride.saturating_mul(uv_rows);
            if u_size >= rest.len() {
                return None;
            }
            let planes = Yuv420Planes {
                y: y_plane,
                y_row_stride: layout.stride,
                u: &rest[..u_size],
                u_row_stride: uv_stride,
                u_pixel_stride: 1,
                v: &rest[u_size..],
                v_row_stride: uv_stride,
                v_pixel_stride: 1,
                crop_left: layout.crop_left,
                crop_top: layout.crop_top,
                crop_width: layout.crop_width,
                crop_height: layout.crop_height,
                rotation_degrees: rotation,
                color_space: layout.color_space,
            };
            if let Some(p) = pool {
                p.convert(&planes, MAX_VIDEO_SHORT_PX, MAX_VIDEO_LONG_PX)
            } else {
                yuv420_to_rgba_rotated_scaled(&planes, MAX_VIDEO_SHORT_PX, MAX_VIDEO_LONG_PX)
            }
        } else {
            if rest.len() < 2 {
                return None;
            }
            let planes = Yuv420Planes {
                y: y_plane,
                y_row_stride: layout.stride,
                u: rest,
                u_row_stride: layout.stride,
                u_pixel_stride: 2,
                v: &rest[1..],
                v_row_stride: layout.stride,
                v_pixel_stride: 2,
                crop_left: layout.crop_left,
                crop_top: layout.crop_top,
                crop_width: layout.crop_width,
                crop_height: layout.crop_height,
                rotation_degrees: rotation,
                color_space: layout.color_space,
            };
            if let Some(p) = pool {
                p.convert(&planes, MAX_VIDEO_SHORT_PX, MAX_VIDEO_LONG_PX)
            } else {
                yuv420_to_rgba_rotated_scaled(&planes, MAX_VIDEO_SHORT_PX, MAX_VIDEO_LONG_PX)
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn video_decode_thread(
        uri: String,
        initial_ex: Option<ExtractorGuard>,
        track_idx: usize,
        mime: String,
        init_w: u32,
        init_h: u32,
        rotation: i32,
        init_color_std: Option<i32>,
        init_color_range: Option<i32>,
        shared: Arc<PlayerShared>,
    ) {
        // Mulai langsung dengan Hardware ByteBuffer + `MediaImage2` (`image-data`) memakai
        // `AMediaExtractor` yang sudah terbuka dari probe (hemat 1x openFileDescriptor + parse moov).
        if run_video_loop(
            &uri,
            initial_ex,
            track_idx,
            &mime,
            init_w,
            init_h,
            rotation,
            init_color_std,
            init_color_range,
            false,
            &shared,
        )
        .is_err()
            && !shared.stop.load(Ordering::Acquire)
        {
            if let Err(err) = run_video_loop(
                &uri,
                None,
                track_idx,
                &mime,
                init_w,
                init_h,
                rotation,
                init_color_std,
                init_color_range,
                true,
                &shared,
            ) {
                if let Ok(mut st) = shared.state.lock() {
                    if st.error.is_none() && !st.info.has_audio {
                        st.error = Some(err);
                        st.clock.playing = false;
                    }
                }
                shared.ctx.request_repaint();
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn run_video_loop(
        uri: &str,
        initial_ex: Option<ExtractorGuard>,
        track_idx: usize,
        mime: &str,
        init_w: u32,
        init_h: u32,
        rotation: i32,
        init_color_std: Option<i32>,
        init_color_range: Option<i32>,
        use_image_reader: bool,
        shared: &Arc<PlayerShared>,
    ) -> Result<(), String> {
        let _jni_guard = attach_jni_thread_for_scope();
        if shared.stop.load(Ordering::Acquire) {
            return Ok(());
        }
        let ex = match initial_ex {
            Some(existing) => existing,
            None => open_extractor_for_uri(uri)?,
        };
        if shared.stop.load(Ordering::Acquire) {
            return Ok(());
        }
        if unsafe { AMediaExtractor_selectTrack(ex.0, track_idx) } != AMEDIA_OK {
            return Err("Gagal memilih trek video.".to_string());
        }
        unsafe {
            let _ = AMediaExtractor_seekTo(ex.0, 0, SEEK_PREVIOUS_SYNC);
        }
        let track_fmt_raw = unsafe { AMediaExtractor_getTrackFormat(ex.0, track_idx) };
        if track_fmt_raw.is_null() {
            return Err("Format trek video tidak terbaca.".to_string());
        }
        let track_fmt = FormatGuard(track_fmt_raw);

        let c_mime = CString::new(mime).map_err(|_| "MIME video tidak valid.".to_string())?;
        let codec_raw = unsafe { AMediaCodec_createDecoderByType(c_mime.as_ptr()) };
        if codec_raw.is_null() {
            return Err(format!(
                "Dekoder video '{mime}' tidak tersedia di perangkat ini."
            ));
        }
        let mut codec = CodecGuard::new(codec_raw);

        let mut reader_guard: Option<ImageReaderGuard> = None;
        let surface_ptr: *mut ANativeWindow = if use_image_reader {
            let mut reader: *mut AImageReader = ptr::null_mut();
            let st_r = unsafe {
                AImageReader_new(
                    init_w.max(16) as i32,
                    init_h.max(16) as i32,
                    AIMAGE_FORMAT_YUV_420_888,
                    4,
                    &mut reader,
                )
            };
            if st_r != AMEDIA_OK || reader.is_null() {
                return Err("AImageReader tidak didukung.".to_string());
            }
            let rg = ImageReaderGuard(reader);
            let mut win: *mut ANativeWindow = ptr::null_mut();
            if unsafe { AImageReader_getWindow(rg.0, &mut win) } != AMEDIA_OK || win.is_null() {
                return Err("Surface AImageReader gagal dibuat.".to_string());
            }
            reader_guard = Some(rg);
            win
        } else {
            unsafe {
                AMediaFormat_setInt32(
                    track_fmt.0,
                    c"color-format".as_ptr(),
                    COLOR_FORMAT_YUV420_FLEXIBLE,
                );
            }
            ptr::null_mut()
        };

        if shared.stop.load(Ordering::Acquire) {
            return Ok(());
        }
        if unsafe { AMediaCodec_configure(codec.raw, track_fmt.0, surface_ptr, ptr::null_mut(), 0) }
            != AMEDIA_OK
        {
            return Err("Konfigurasi dekoder video gagal.".to_string());
        }
        if unsafe { AMediaCodec_start(codec.raw) } != AMEDIA_OK {
            return Err("Gagal memulai dekoder video.".to_string());
        }
        codec.started = true;

        let mut yuv_pool = YuvWorkerPool::new();
        let mut layout = ByteBufferLayout {
            width: init_w.max(2),
            height: init_h.max(2),
            stride: init_w.max(2) as usize,
            slice_height: init_h.max(2) as usize,
            crop_left: 0,
            crop_top: 0,
            crop_width: init_w.max(2),
            crop_height: init_h.max(2),
            color_format: COLOR_FORMAT_YUV420_FLEXIBLE,
            color_space: YuvColorSpace::resolve(init_color_std, init_color_range, init_w, init_h),
            image2: None,
        };

        let mut seen_gen = { shared.state.lock().unwrap().clock.generation };
        let mut seen_scrub_seq = 0u64;
        let mut scrub_gop_sync_pts: Option<i64> = None;
        let mut scrub_last_pts: Option<i64> = None;
        let mut seek_skip_until_us: Option<i64> = None;
        let mut input_eos = false;
        let mut output_eos = false;
        let mut rendered_any_frame = false;
        let mut force_show_one_frame = true;

        enum LoopStep {
            Scrub {
                seq: u64,
                target_us: i64,
            },
            Play {
                gen: u64,
                playing: bool,
                pos_us: i64,
            },
        }

        let publish_frame = |image: egui::ColorImage, pts_us: i64| {
            let seq = shared.frame_seq.fetch_add(1, Ordering::Relaxed) + 1;
            if let Ok(mut slot) = shared.latest_frame.lock() {
                *slot = Some(DecodedVideoFrame {
                    image,
                    pts_us,
                    frame_seq: seq,
                });
            }
            shared.ctx.request_repaint();
        };

        while !shared.stop.load(Ordering::Acquire) {
            // 1. Cek mode scrub realtime, seek presisi, jeda, atau EOS
            let step = {
                let mut st = shared.state.lock().unwrap();
                loop {
                    if shared.stop.load(Ordering::Acquire) {
                        return Ok(());
                    }
                    if st.scrubbing {
                        if st.scrub_seq != seen_scrub_seq {
                            break LoopStep::Scrub {
                                seq: st.scrub_seq,
                                target_us: st.scrub_target_us,
                            };
                        }
                        st = shared.cond.wait(st).unwrap();
                        continue;
                    }
                    let now = Instant::now();
                    if st.clock.generation != seen_gen {
                        break LoopStep::Play {
                            gen: st.clock.generation,
                            playing: st.clock.playing,
                            pos_us: st.clock.position_us_at(now),
                        };
                    }
                    if (!st.clock.playing && !force_show_one_frame) || output_eos {
                        st = shared.cond.wait(st).unwrap();
                        continue;
                    }
                    break LoopStep::Play {
                        gen: st.clock.generation,
                        playing: st.clock.playing,
                        pos_us: st.clock.position_us_at(now),
                    };
                }
            };

            // -----------------------------------------------------------------
            // JALUR SCRUB REALTIME: keyframe 15 ms + maju mulus di dalam GOP sama
            // -----------------------------------------------------------------
            if let LoopStep::Scrub { seq, mut target_us } = step {
                seen_scrub_seq = seq;
                input_eos = false;
                output_eos = false;

                let forward_in_gop = should_scrub_decode_forward(scrub_last_pts, target_us);
                let mut jumped_to_keyframe = false;
                let mut keyframe_emitted = forward_in_gop;

                if !forward_in_gop {
                    // Pilih keyframe terdekat (SEEK_CLOSEST_SYNC) agar geser cepat 00:00..00:26
                    // langsung memunculkan frame baru tiap ~15-20 ms tanpa terhenti di GOP panjang.
                    unsafe {
                        let _ = AMediaExtractor_seekTo(ex.0, target_us, SEEK_CLOSEST_SYNC);
                    }
                    let closest_pts = unsafe { AMediaExtractor_getSampleTime(ex.0) }.max(0);
                    let need_prev_for_refine = closest_pts > target_us + 800_000;
                    let chosen_sync = if need_prev_for_refine {
                        unsafe {
                            let _ = AMediaExtractor_seekTo(ex.0, target_us, SEEK_PREVIOUS_SYNC);
                        }
                        let prev_pts = unsafe { AMediaExtractor_getSampleTime(ex.0) }.max(0);
                        // Jika prev keyframe terlalu jauh (> 2,4 dtk), tetap pakai closest keyframe instan!
                        if target_us - prev_pts > 2_400_000 {
                            unsafe {
                                let _ = AMediaExtractor_seekTo(ex.0, target_us, SEEK_CLOSEST_SYNC);
                            }
                            closest_pts
                        } else {
                            prev_pts
                        }
                    } else {
                        closest_pts
                    };

                    // Hindari flush ulang bila dekoder sudah berdiri tepat pada keyframe yang sama
                    if scrub_gop_sync_pts == Some(chosen_sync)
                        && scrub_last_pts
                            .is_some_and(|p| target_us >= p && target_us - p <= 2_400_000)
                    {
                        keyframe_emitted = true;
                    } else {
                        unsafe {
                            let _ = AMediaCodec_flush(codec.raw);
                        }
                        scrub_gop_sync_pts = Some(chosen_sync);
                        scrub_last_pts = None;
                        jumped_to_keyframe = true;
                        keyframe_emitted = false;
                    }
                }

                let scrub_deadline = Instant::now() + Duration::from_millis(160);
                let mut scrub_input_eos = false;
                let mut scrub_iters = 0u32;

                while !shared.stop.load(Ordering::Acquire)
                    && Instant::now() < scrub_deadline
                    && scrub_iters < 180
                {
                    scrub_iters += 1;

                    // Koalesensi target terbaru bila jari terus bergerak selama dekode scrub
                    let (still_scrub, latest_seq, latest_target) = {
                        let st = shared.state.lock().unwrap();
                        (st.scrubbing, st.scrub_seq, st.scrub_target_us)
                    };
                    if !still_scrub {
                        break;
                    }
                    if latest_seq != seen_scrub_seq {
                        // Jika jari bergerak maju dalam GOP yang sama, perbarui target tanpa flush!
                        if keyframe_emitted
                            && should_scrub_decode_forward(scrub_last_pts, latest_target)
                        {
                            seen_scrub_seq = latest_seq;
                            target_us = latest_target;
                        } else if keyframe_emitted {
                            // Sudah tampilkan 1 frame preview -> segera tangani lompatan baru!
                            break;
                        }
                    }

                    if !scrub_input_eos {
                        let in_idx = unsafe { AMediaCodec_dequeueInputBuffer(codec.raw, 1_500) };
                        if in_idx >= 0 {
                            let mut cap = 0usize;
                            let in_ptr = unsafe {
                                AMediaCodec_getInputBuffer(codec.raw, in_idx as usize, &mut cap)
                            };
                            if !in_ptr.is_null() && cap > 0 {
                                let sample_size =
                                    unsafe { AMediaExtractor_readSampleData(ex.0, in_ptr, cap) };
                                if sample_size < 0 {
                                    unsafe {
                                        let _ = AMediaCodec_queueInputBuffer(
                                            codec.raw,
                                            in_idx as usize,
                                            0,
                                            0,
                                            0,
                                            BUFFER_FLAG_END_OF_STREAM,
                                        );
                                    }
                                    scrub_input_eos = true;
                                } else {
                                    let pts = unsafe { AMediaExtractor_getSampleTime(ex.0) }.max(0)
                                        as u64;
                                    let flags = sanitize_extractor_flags_for_codec(unsafe {
                                        AMediaExtractor_getSampleFlags(ex.0)
                                    });
                                    unsafe {
                                        let _ = AMediaCodec_queueInputBuffer(
                                            codec.raw,
                                            in_idx as usize,
                                            0,
                                            sample_size as usize,
                                            pts,
                                            flags,
                                        );
                                        let _ = AMediaExtractor_advance(ex.0);
                                    }
                                }
                            }
                        }
                    }

                    let mut info = AMediaCodecBufferInfo::default();
                    let out_idx =
                        unsafe { AMediaCodec_dequeueOutputBuffer(codec.raw, &mut info, 2_500) };
                    if out_idx == INFO_OUTPUT_FORMAT_CHANGED {
                        let fmt_raw = unsafe { AMediaCodec_getOutputFormat(codec.raw) };
                        if !fmt_raw.is_null() {
                            let fmt = FormatGuard(fmt_raw);
                            layout = unsafe {
                                parse_output_layout(
                                    fmt.0,
                                    layout.width,
                                    layout.height,
                                    init_color_std,
                                    init_color_range,
                                )
                            };
                        }
                        continue;
                    } else if out_idx < 0 {
                        continue;
                    }

                    let is_eos_buf = (info.flags & BUFFER_FLAG_END_OF_STREAM) != 0;
                    if info.size <= 0 {
                        unsafe {
                            let _ =
                                AMediaCodec_releaseOutputBuffer(codec.raw, out_idx as usize, false);
                        }
                        if is_eos_buf {
                            break;
                        }
                        continue;
                    }

                    let pts_us = info.presentation_time_us;
                    scrub_last_pts = Some(pts_us);

                    let reached_target = pts_us + 25_000 >= target_us || is_eos_buf;
                    let emit_instant_keyframe = jumped_to_keyframe && !keyframe_emitted;
                    let should_convert = emit_instant_keyframe || reached_target;

                    if !should_convert {
                        unsafe {
                            let _ =
                                AMediaCodec_releaseOutputBuffer(codec.raw, out_idx as usize, false);
                        }
                        continue;
                    }

                    let decoded_img = if let Some(ref rg) = reader_guard {
                        unsafe {
                            let _ =
                                AMediaCodec_releaseOutputBuffer(codec.raw, out_idx as usize, true);
                        }
                        decode_image_reader_frame(
                            rg.0,
                            rotation,
                            layout.color_space,
                            Some(&mut yuv_pool),
                        )
                        .ok()
                        .flatten()
                    } else {
                        let mut out_size = 0usize;
                        let out_ptr = unsafe {
                            AMediaCodec_getOutputBuffer(codec.raw, out_idx as usize, &mut out_size)
                        };
                        let img = if !out_ptr.is_null() && info.size > 0 {
                            let off = info.offset.max(0) as usize;
                            let end = off.saturating_add(info.size as usize).min(out_size);
                            if end > off {
                                let slice = unsafe {
                                    std::slice::from_raw_parts(out_ptr.add(off), end - off)
                                };
                                decode_byte_buffer_frame(
                                    slice,
                                    layout,
                                    rotation,
                                    Some(&mut yuv_pool),
                                )
                            } else {
                                None
                            }
                        } else {
                            None
                        };
                        unsafe {
                            let _ =
                                AMediaCodec_releaseOutputBuffer(codec.raw, out_idx as usize, false);
                        }
                        img
                    };

                    if let Some(image) = decoded_img {
                        rendered_any_frame = true;
                        keyframe_emitted = true;
                        publish_frame(image, pts_us);
                    }

                    // Setelah keyframe instan tampil, hanya lanjut refine jika target di depan <= 2,4 dtk
                    // dan tidak ada scrubbing baru yang meminta lompatan ke GOP lain.
                    if reached_target
                        || target_us <= pts_us + 45_000
                        || target_us - pts_us > 2_400_000
                    {
                        break;
                    }
                    let newer_waiting = shared
                        .state
                        .lock()
                        .map(|st| !st.scrubbing || st.scrub_seq != seen_scrub_seq)
                        .unwrap_or(true);
                    if newer_waiting {
                        break;
                    }
                }
                continue;
            }

            // -----------------------------------------------------------------
            // JALUR PUTAR NORMAL: konversi SEBELUM tunggu PTS + jangkar awal 00:00
            // -----------------------------------------------------------------
            let LoopStep::Play {
                gen: cur_gen,
                playing,
                pos_us,
            } = step
            else {
                continue;
            };

            scrub_gop_sync_pts = None;
            scrub_last_pts = None;

            if cur_gen != seen_gen {
                seen_gen = cur_gen;
                unsafe {
                    let _ = AMediaExtractor_seekTo(ex.0, pos_us, SEEK_PREVIOUS_SYNC);
                    let _ = AMediaCodec_flush(codec.raw);
                }
                input_eos = false;
                output_eos = false;
                seek_skip_until_us = Some(pos_us);
                force_show_one_frame = true;
            }

            // 2. Suplai paket terkompresi ke dekoder dengan flag tersanitasi
            if !input_eos {
                let in_idx = unsafe { AMediaCodec_dequeueInputBuffer(codec.raw, 1_500) };
                if in_idx >= 0 {
                    let mut cap = 0usize;
                    let in_ptr =
                        unsafe { AMediaCodec_getInputBuffer(codec.raw, in_idx as usize, &mut cap) };
                    if !in_ptr.is_null() && cap > 0 {
                        let sample_size =
                            unsafe { AMediaExtractor_readSampleData(ex.0, in_ptr, cap) };
                        if sample_size < 0 {
                            unsafe {
                                let _ = AMediaCodec_queueInputBuffer(
                                    codec.raw,
                                    in_idx as usize,
                                    0,
                                    0,
                                    0,
                                    BUFFER_FLAG_END_OF_STREAM,
                                );
                            }
                            input_eos = true;
                        } else {
                            let pts = unsafe { AMediaExtractor_getSampleTime(ex.0) }.max(0) as u64;
                            let flags = sanitize_extractor_flags_for_codec(unsafe {
                                AMediaExtractor_getSampleFlags(ex.0)
                            });
                            unsafe {
                                let _ = AMediaCodec_queueInputBuffer(
                                    codec.raw,
                                    in_idx as usize,
                                    0,
                                    sample_size as usize,
                                    pts,
                                    flags,
                                );
                                let _ = AMediaExtractor_advance(ex.0);
                            }
                        }
                    }
                }
            }

            // 3. Ambil frame terdekode
            let mut info = AMediaCodecBufferInfo::default();
            let out_idx = unsafe { AMediaCodec_dequeueOutputBuffer(codec.raw, &mut info, 3_000) };
            if out_idx == INFO_OUTPUT_FORMAT_CHANGED {
                let fmt_raw = unsafe { AMediaCodec_getOutputFormat(codec.raw) };
                if !fmt_raw.is_null() {
                    let fmt = FormatGuard(fmt_raw);
                    layout = unsafe {
                        parse_output_layout(
                            fmt.0,
                            layout.width,
                            layout.height,
                            init_color_std,
                            init_color_range,
                        )
                    };
                }
                continue;
            } else if out_idx < 0 {
                let _ = (INFO_OUTPUT_BUFFERS_CHANGED, INFO_TRY_AGAIN_LATER);
                continue;
            }

            let is_eos_buf = (info.flags & BUFFER_FLAG_END_OF_STREAM) != 0;
            if info.size <= 0 {
                unsafe {
                    let _ = AMediaCodec_releaseOutputBuffer(codec.raw, out_idx as usize, false);
                }
                if is_eos_buf {
                    output_eos = true;
                    let mut st = shared.state.lock().unwrap();
                    st.video_eos = true;
                    if shared.check_eos_locked(&mut st, Instant::now()) {
                        output_eos = false;
                    }
                }
                continue;
            }

            let pts_us = info.presentation_time_us;

            // Lewati frame sebelum titik seek agar lompatan seekbar instan tanpa konversi sia-sia
            if let Some(target_us) = seek_skip_until_us {
                if pts_us + 20_000 < target_us && !is_eos_buf {
                    unsafe {
                        let _ = AMediaCodec_releaseOutputBuffer(codec.raw, out_idx as usize, false);
                    }
                    continue;
                }
                seek_skip_until_us = None;
            }

            // Jangan konversi frame yang sudah tertinggal jauh (> 120 ms di belakang jam) setelah start
            if playing && !force_show_one_frame && rendered_any_frame && !is_eos_buf {
                let (anchored, now_pos) = {
                    let st = shared.state.lock().unwrap();
                    (st.startup_anchored, st.clock.position_us_at(Instant::now()))
                };
                if anchored && now_pos - pts_us > 120_000 {
                    unsafe {
                        let _ = AMediaCodec_releaseOutputBuffer(codec.raw, out_idx as usize, false);
                    }
                    continue;
                }
            }

            // Konversi YUV->RGBA & kembalikan buffer hardware ke dekoder SEBELUM menunggu PTS
            // agar pipa dekoder MediaTek tidak pernah tersendat dan frame muncul tepat di VSync!
            let decoded_img = if let Some(ref rg) = reader_guard {
                unsafe {
                    let _ = AMediaCodec_releaseOutputBuffer(codec.raw, out_idx as usize, true);
                }
                match decode_image_reader_frame(
                    rg.0,
                    rotation,
                    layout.color_space,
                    Some(&mut yuv_pool),
                ) {
                    Ok(img) => img,
                    Err(()) => {
                        if !rendered_any_frame {
                            return Err("AImageReader tidak dapat mengunci piksel CPU.".to_string());
                        }
                        None
                    }
                }
            } else {
                let mut out_size = 0usize;
                let out_ptr = unsafe {
                    AMediaCodec_getOutputBuffer(codec.raw, out_idx as usize, &mut out_size)
                };
                let img = if !out_ptr.is_null() && info.size > 0 {
                    let off = info.offset.max(0) as usize;
                    let end = off.saturating_add(info.size as usize).min(out_size);
                    if end > off {
                        let slice =
                            unsafe { std::slice::from_raw_parts(out_ptr.add(off), end - off) };
                        decode_byte_buffer_frame(slice, layout, rotation, Some(&mut yuv_pool))
                    } else {
                        None
                    }
                } else {
                    None
                };
                unsafe {
                    let _ = AMediaCodec_releaseOutputBuffer(codec.raw, out_idx as usize, false);
                }
                img
            };

            // Jangkar jam pemutaran tepat saat frame pertama siap diputar agar 00:00..00:02 mulus
            if let Some(image) = decoded_img {
                let should_publish = if playing && !force_show_one_frame {
                    // Kunci jangkar pada frame aktif pertama setelah start/seek agar 0 frame jatuh
                    {
                        let mut st = shared.state.lock().unwrap();
                        if !st.startup_anchored && st.clock.generation == seen_gen && !st.scrubbing
                        {
                            st.clock.anchor_at(pts_us, Instant::now());
                            st.startup_anchored = true;
                        }
                    }

                    let mut aborted = false;
                    loop {
                        if shared.stop.load(Ordering::Acquire) {
                            return Ok(());
                        }
                        let (g, still_playing, is_scrub, now_pos, cur_speed) = {
                            let st = shared.state.lock().unwrap();
                            (
                                st.clock.generation,
                                st.clock.playing,
                                st.scrubbing,
                                st.clock.position_us_at(Instant::now()),
                                st.clock.speed,
                            )
                        };
                        if g != seen_gen || is_scrub {
                            aborted = true;
                            break;
                        }
                        if !still_playing {
                            break;
                        }
                        let ahead_us = pts_us - now_pos;
                        if ahead_us <= 4_000 {
                            break;
                        }
                        let wall_wait_us =
                            ((ahead_us as f64 / cur_speed.max(0.25) as f64) as u64).min(10_000);
                        let st = shared.state.lock().unwrap();
                        let _ = shared
                            .cond
                            .wait_timeout(st, Duration::from_micros(wall_wait_us.max(400)))
                            .unwrap();
                    }
                    !aborted
                } else {
                    if playing {
                        let mut st = shared.state.lock().unwrap();
                        if !st.startup_anchored && st.clock.generation == seen_gen && !st.scrubbing
                        {
                            st.clock.anchor_at(pts_us, Instant::now());
                            st.startup_anchored = true;
                        }
                    }
                    true
                };

                if should_publish {
                    rendered_any_frame = true;
                    force_show_one_frame = false;
                    publish_frame(image, pts_us);
                }
            }

            if is_eos_buf {
                output_eos = true;
                let mut st = shared.state.lock().unwrap();
                st.video_eos = true;
                if shared.check_eos_locked(&mut st, Instant::now()) {
                    output_eos = false;
                }
            }
        }

        Ok(())
    }

    fn audio_decode_thread(
        uri: String,
        track_idx: usize,
        mime: String,
        init_sr: i32,
        init_ch: i32,
        shared: Arc<PlayerShared>,
    ) {
        // Hubungkan thread ke JVM SEKALI saja untuk seluruh pemutaran (0 alokasi Thread/detik!)
        let _jni_guard = attach_jni_thread_for_scope();
        if shared.stop.load(Ordering::Acquire) {
            return;
        }

        let Ok(ex) = open_extractor_for_uri(&uri) else {
            return;
        };
        if shared.stop.load(Ordering::Acquire) {
            return;
        }
        if unsafe { AMediaExtractor_selectTrack(ex.0, track_idx) } != AMEDIA_OK {
            return;
        }
        unsafe {
            let _ = AMediaExtractor_seekTo(ex.0, 0, SEEK_PREVIOUS_SYNC);
        }
        let track_fmt_raw = unsafe { AMediaExtractor_getTrackFormat(ex.0, track_idx) };
        if track_fmt_raw.is_null() {
            return;
        }
        let track_fmt = FormatGuard(track_fmt_raw);

        let Ok(c_mime) = CString::new(mime.as_str()) else {
            return;
        };
        let codec_raw = unsafe { AMediaCodec_createDecoderByType(c_mime.as_ptr()) };
        if codec_raw.is_null() {
            return;
        }
        let mut codec = CodecGuard::new(codec_raw);
        if shared.stop.load(Ordering::Acquire) {
            return;
        }
        if unsafe {
            AMediaCodec_configure(codec.raw, track_fmt.0, ptr::null_mut(), ptr::null_mut(), 0)
        } != AMEDIA_OK
        {
            return;
        }
        if unsafe { AMediaCodec_start(codec.raw) } != AMEDIA_OK {
            return;
        }
        codec.started = true;

        let mut sample_rate = init_sr.clamp(8000, 192000) as u32;
        let mut channels = init_ch.clamp(1, 8) as usize;
        let mut is_float_pcm = false;
        // Buat AudioTrack secara malas tepat saat format akhir (termasuk HE-AAC 44100 Hz)
        // keluar dari dekoder agar tidak pernah membuat/menghapus AudioTrack 22050 Hz sia-sia!
        let mut audio_track: Option<AndroidAudioTrack> = None;
        let mut track_playing = false;
        let mut applied_muted = false;
        let mut applied_speed = 1.0_f32;
        let mut seen_gen = { shared.state.lock().unwrap().clock.generation };
        let mut skip_until_us: Option<i64> = None;
        let mut input_eos = false;
        let mut output_eos = false;
        let mut first_audio_pts_us: Option<i64> = None;
        let mut base_head_frames: u32 = 0;
        let mut pcm_scratch: Vec<u8> = Vec::with_capacity(16_384);
        let mut pending_prime_pcm: Option<(i64, Vec<u8>)> = None;

        while !shared.stop.load(Ordering::Acquire) {
            let (cur_gen, playing, scrubbing, pos_us, muted, speed) = {
                let mut st = shared.state.lock().unwrap();
                loop {
                    if shared.stop.load(Ordering::Acquire) {
                        return;
                    }
                    if st.scrubbing {
                        if track_playing {
                            if let Some(ref tr) = audio_track {
                                tr.pause();
                                tr.flush();
                            }
                            track_playing = false;
                        }
                        st = shared.cond.wait(st).unwrap();
                        continue;
                    }
                    let now = Instant::now();
                    if st.clock.generation != seen_gen {
                        break (
                            st.clock.generation,
                            st.clock.playing,
                            false,
                            st.clock.position_us_at(now),
                            st.muted,
                            st.clock.speed,
                        );
                    }
                    // Izinkan pra-pemanasan format HE-AAC & AudioTrack selama animasi buka awal
                    // (sebelum buffer pertama siap) agar saat play dimulai audio langsung 0 ms siap!
                    let need_preprime =
                        audio_track.is_none() && pending_prime_pcm.is_none() && !output_eos;
                    if (!st.clock.playing && !need_preprime) || output_eos {
                        if track_playing {
                            if let Some(ref tr) = audio_track {
                                tr.pause();
                            }
                            track_playing = false;
                        }
                        st = shared.cond.wait(st).unwrap();
                        continue;
                    }
                    break (
                        st.clock.generation,
                        st.clock.playing,
                        false,
                        st.clock.position_us_at(now),
                        st.muted,
                        st.clock.speed,
                    );
                }
            };

            if scrubbing {
                continue;
            }

            if cur_gen != seen_gen {
                seen_gen = cur_gen;
                pending_prime_pcm = None;
                if let Some(ref tr) = audio_track {
                    tr.pause();
                    tr.flush();
                    base_head_frames = tr.playback_head_frames();
                    track_playing = false;
                }
                unsafe {
                    let _ = AMediaExtractor_seekTo(ex.0, pos_us, SEEK_PREVIOUS_SYNC);
                    let _ = AMediaCodec_flush(codec.raw);
                }
                input_eos = false;
                output_eos = false;
                first_audio_pts_us = None;
                skip_until_us = Some(pos_us);
            }

            if let Some(ref tr) = audio_track {
                if muted != applied_muted {
                    tr.set_volume(if muted { 0.0 } else { 1.0 });
                    applied_muted = muted;
                }
                if (speed - applied_speed).abs() > 0.01 {
                    tr.set_speed(speed);
                    applied_speed = speed;
                }
                if playing && !track_playing {
                    tr.play();
                    track_playing = true;
                } else if !playing && track_playing {
                    tr.pause();
                    track_playing = false;
                }
            }

            // Kirim PCM pertama yang sempat dipra-dekode segera begitu status menjadi `playing`
            if playing {
                if let Some((prime_pts, prime_bytes)) = pending_prime_pcm.take() {
                    if audio_track.is_none() {
                        audio_track =
                            AndroidAudioTrack::new(sample_rate, channels.min(2) as u16).ok();
                        if let Some(ref tr) = audio_track {
                            tr.set_volume(if applied_muted { 0.0 } else { 1.0 });
                            if (applied_speed - 1.0).abs() > 0.01 {
                                tr.set_speed(applied_speed);
                            }
                            tr.play();
                            track_playing = true;
                            base_head_frames = tr.playback_head_frames();
                        }
                    }
                    if let Some(ref tr) = audio_track {
                        if first_audio_pts_us.is_none() {
                            first_audio_pts_us = Some(prime_pts);
                            base_head_frames = tr.playback_head_frames();
                        }
                        write_pcm_nonblocking_interruptible(tr, &prime_bytes, seen_gen, &shared);
                    }
                }
            }

            let prepriming = !playing;
            if prepriming && audio_track.is_some() && pending_prime_pcm.is_some() {
                continue;
            }

            if !input_eos {
                let in_idx = unsafe { AMediaCodec_dequeueInputBuffer(codec.raw, 2_000) };
                if in_idx >= 0 {
                    let mut cap = 0usize;
                    let in_ptr =
                        unsafe { AMediaCodec_getInputBuffer(codec.raw, in_idx as usize, &mut cap) };
                    if !in_ptr.is_null() && cap > 0 {
                        let sample_size =
                            unsafe { AMediaExtractor_readSampleData(ex.0, in_ptr, cap) };
                        if sample_size < 0 {
                            unsafe {
                                let _ = AMediaCodec_queueInputBuffer(
                                    codec.raw,
                                    in_idx as usize,
                                    0,
                                    0,
                                    0,
                                    BUFFER_FLAG_END_OF_STREAM,
                                );
                            }
                            input_eos = true;
                        } else {
                            let pts = unsafe { AMediaExtractor_getSampleTime(ex.0) }.max(0) as u64;
                            let flags = sanitize_extractor_flags_for_codec(unsafe {
                                AMediaExtractor_getSampleFlags(ex.0)
                            });
                            unsafe {
                                let _ = AMediaCodec_queueInputBuffer(
                                    codec.raw,
                                    in_idx as usize,
                                    0,
                                    sample_size as usize,
                                    pts,
                                    flags,
                                );
                                let _ = AMediaExtractor_advance(ex.0);
                            }
                        }
                    }
                }
            }

            let mut info = AMediaCodecBufferInfo::default();
            let out_idx = unsafe { AMediaCodec_dequeueOutputBuffer(codec.raw, &mut info, 3_000) };
            if out_idx == INFO_OUTPUT_FORMAT_CHANGED {
                let fmt_raw = unsafe { AMediaCodec_getOutputFormat(codec.raw) };
                if !fmt_raw.is_null() {
                    let fmt = FormatGuard(fmt_raw);
                    let new_sr = unsafe { fmt_get_i32(fmt.0, c"sample-rate") }
                        .unwrap_or(sample_rate as i32)
                        .clamp(8000, 192000) as u32;
                    let new_ch = unsafe { fmt_get_i32(fmt.0, c"channel-count") }
                        .unwrap_or(channels as i32)
                        .clamp(1, 8) as usize;
                    let pcm_enc = unsafe { fmt_get_i32(fmt.0, c"pcm-encoding") }.unwrap_or(2);
                    is_float_pcm = pcm_enc == 4;
                    if new_sr != sample_rate
                        || new_ch.min(2) != channels.min(2)
                        || audio_track.is_none()
                    {
                        sample_rate = new_sr;
                        channels = new_ch;
                        audio_track =
                            AndroidAudioTrack::new(sample_rate, channels.min(2) as u16).ok();
                        track_playing = false;
                        first_audio_pts_us = None;
                        if let Some(ref tr) = audio_track {
                            tr.set_volume(if applied_muted { 0.0 } else { 1.0 });
                            if (applied_speed - 1.0).abs() > 0.01 {
                                tr.set_speed(applied_speed);
                            }
                            if playing {
                                tr.play();
                                track_playing = true;
                            }
                            base_head_frames = tr.playback_head_frames();
                        }
                    } else {
                        channels = new_ch;
                    }
                }
                continue;
            } else if out_idx < 0 {
                let _ = (INFO_OUTPUT_BUFFERS_CHANGED, INFO_TRY_AGAIN_LATER);
                continue;
            }

            let is_eos_buf = (info.flags & BUFFER_FLAG_END_OF_STREAM) != 0;
            let pts_us = info.presentation_time_us;

            let should_skip = skip_until_us.is_some_and(|t| pts_us + 25_000 < t);
            if !should_skip && info.size > 0 {
                skip_until_us = None;
                let mut out_size = 0usize;
                let out_ptr = unsafe {
                    AMediaCodec_getOutputBuffer(codec.raw, out_idx as usize, &mut out_size)
                };
                if !out_ptr.is_null() {
                    let off = info.offset.max(0) as usize;
                    let end = off.saturating_add(info.size as usize).min(out_size);
                    if end > off {
                        let raw_pcm =
                            unsafe { std::slice::from_raw_parts(out_ptr.add(off), end - off) };
                        normalize_pcm_to_i16_bytes(
                            raw_pcm,
                            channels,
                            is_float_pcm,
                            &mut pcm_scratch,
                        );
                        if prepriming {
                            pending_prime_pcm = Some((pts_us, pcm_scratch.clone()));
                        } else {
                            if audio_track.is_none() {
                                audio_track =
                                    AndroidAudioTrack::new(sample_rate, channels.min(2) as u16)
                                        .ok();
                                if let Some(ref tr) = audio_track {
                                    tr.set_volume(if applied_muted { 0.0 } else { 1.0 });
                                    if (applied_speed - 1.0).abs() > 0.01 {
                                        tr.set_speed(applied_speed);
                                    }
                                    tr.play();
                                    track_playing = true;
                                    base_head_frames = tr.playback_head_frames();
                                }
                            }
                            if let Some(ref tr) = audio_track {
                                if first_audio_pts_us.is_none() {
                                    first_audio_pts_us = Some(pts_us);
                                    base_head_frames = tr.playback_head_frames();
                                }
                                write_pcm_nonblocking_interruptible(
                                    tr,
                                    &pcm_scratch,
                                    seen_gen,
                                    &shared,
                                );

                                // Hanya selaraskan jam dari AudioTrack setelah aliran audio stabil
                                // (>= 66 ms) & jangkar awal aktif agar jam tidak ditarik mundur!
                                if let Some(start_pts) = first_audio_pts_us {
                                    let head = tr.playback_head_frames();
                                    let played_frames = head.wrapping_sub(base_head_frames) as u64;
                                    let min_stable_frames = (sample_rate as u64 / 15).max(512);
                                    if played_frames >= min_stable_frames && sample_rate > 0 {
                                        let heard_us = start_pts
                                            + ((played_frames * 1_000_000) / sample_rate as u64)
                                                as i64;
                                        if let Ok(mut st) = shared.state.lock() {
                                            if st.clock.generation == seen_gen
                                                && !st.scrubbing
                                                && (st.startup_anchored || !st.info.has_video)
                                            {
                                                st.clock.sync_from_audio(heard_us, Instant::now());
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }

            unsafe {
                let _ = AMediaCodec_releaseOutputBuffer(codec.raw, out_idx as usize, false);
            }

            if is_eos_buf {
                output_eos = true;
                let mut st = shared.state.lock().unwrap();
                st.audio_eos = true;
                if shared.check_eos_locked(&mut st, Instant::now()) {
                    output_eos = false;
                }
            }
        }
    }

    fn write_pcm_nonblocking_interruptible(
        tr: &AndroidAudioTrack,
        pcm: &[u8],
        seen_gen: u64,
        shared: &Arc<PlayerShared>,
    ) {
        let mut offset = 0usize;
        while offset < pcm.len() && !shared.stop.load(Ordering::Acquire) {
            let (g_now, playing_now, scrubbing_now) = {
                let st = shared.state.lock().unwrap();
                (st.clock.generation, st.clock.playing, st.scrubbing)
            };
            if g_now != seen_gen || !playing_now || scrubbing_now {
                break;
            }
            let end = (offset + 4096).min(pcm.len());
            let written = tr.write_pcm16_nonblocking(&pcm[offset..end]);
            if written > 0 {
                offset += written as usize;
            } else if written == 0 {
                let st = shared.state.lock().unwrap();
                let _ = shared
                    .cond
                    .wait_timeout(st, Duration::from_millis(4))
                    .unwrap();
            } else {
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn playback_clock_tracks_speed_pause_seek_and_audio_sync() {
        let t0 = Instant::now();
        let mut clock = PlaybackClock::new(15_000_000);
        clock.anchor = t0;

        assert_eq!(clock.position_us_at(t0 + Duration::from_secs(2)), 2_000_000);

        clock.set_speed(2.0, t0 + Duration::from_secs(2));
        assert_eq!(clock.position_us_at(t0 + Duration::from_secs(4)), 6_000_000);

        clock.set_playing(false, t0 + Duration::from_secs(4));
        assert_eq!(
            clock.position_us_at(t0 + Duration::from_secs(10)),
            6_000_000
        );

        let g1 = clock.seek_to(12_000_000, t0 + Duration::from_secs(10));
        assert_eq!(g1, 1);
        assert_eq!(
            clock.position_us_at(t0 + Duration::from_secs(10)),
            12_000_000
        );

        // Clamp pada batas durasi maksimal
        clock.set_playing(true, t0 + Duration::from_secs(10));
        assert_eq!(
            clock.position_us_at(t0 + Duration::from_secs(20)),
            15_000_000
        );
    }

    #[test]
    fn compute_output_dims_rotates_and_caps_cleanly() {
        assert_eq!(
            compute_video_output_dims(1920, 1080, 90, 720, 1024),
            (576, 1024)
        );
        assert_eq!(
            compute_video_output_dims(576, 1024, 0, 720, 1024),
            (576, 1024)
        );
        assert_eq!(
            compute_video_output_dims(1920, 1080, 0, 720, 1024),
            (1024, 576)
        );
    }

    #[test]
    fn yuv420_converter_handles_all_rotations_and_nv12_and_i420() {
        // 4x2 frame dengan 4 kuadran luma berbeda:
        // kiri-atas = 235 (putih), kanan-atas = 16 (hitam), kiri-bawah = 128 (abu), kanan-bawah = 80
        let y: [u8; 8] = [235, 235, 16, 16, 128, 128, 80, 80];
        let u: [u8; 2] = [128, 128];
        let v: [u8; 2] = [128, 128];

        // 0 derajat (I420 planar)
        let img0 = yuv420_to_rgba_rotated_scaled(
            &Yuv420Planes {
                y: &y,
                y_row_stride: 4,
                u: &u,
                u_row_stride: 2,
                u_pixel_stride: 1,
                v: &v,
                v_row_stride: 2,
                v_pixel_stride: 1,
                crop_left: 0,
                crop_top: 0,
                crop_width: 4,
                crop_height: 2,
                rotation_degrees: 0,
                color_space: YuvColorSpace::Bt601Limited,
            },
            720,
            1024,
        )
        .expect("konversi 0 deg");
        assert_eq!(img0.size, [4, 2]);
        assert!(img0.pixels[0].r() > 245); // kiri-atas putih
        assert!(img0.pixels[3].r() < 10); // kanan-atas hitam

        // 90 derajat searah jarum jam: dimensi menjadi 2x4, kiri-atas putih pindah ke kanan-atas
        let img90 = yuv420_to_rgba_rotated_scaled(
            &Yuv420Planes {
                y: &y,
                y_row_stride: 4,
                u: &u,
                u_row_stride: 2,
                u_pixel_stride: 1,
                v: &v,
                v_row_stride: 2,
                v_pixel_stride: 1,
                crop_left: 0,
                crop_top: 0,
                crop_width: 4,
                crop_height: 2,
                rotation_degrees: 90,
                color_space: YuvColorSpace::Bt709Limited,
            },
            720,
            1024,
        )
        .expect("konversi 90 deg");
        assert_eq!(img90.size, [2, 4]);
        // (ox=1, oy=0) berasal dari (sx=0, sy=0) = putih!
        assert!(img90.pixels[1].r() > 245);

        // NV12 semi-planar interleaved (pixel_stride = 2)
        let uv_nv12: [u8; 4] = [128, 128, 128, 128];
        let img_nv12 = yuv420_to_rgba_rotated_scaled(
            &Yuv420Planes {
                y: &y,
                y_row_stride: 4,
                u: &uv_nv12,
                u_row_stride: 4,
                u_pixel_stride: 2,
                v: &uv_nv12[1..],
                v_row_stride: 4,
                v_pixel_stride: 2,
                crop_left: 0,
                crop_top: 0,
                crop_width: 4,
                crop_height: 2,
                rotation_degrees: 180,
                color_space: YuvColorSpace::Bt601Full,
            },
            720,
            1024,
        )
        .expect("konversi NV12 180 deg");
        assert_eq!(img_nv12.size, [4, 2]);
        // Setelah 180 derajat, kiri-atas (235) pindah ke kanan-bawah (indeks 7)
        assert!(img_nv12.pixels[7].r() > 220);
    }

    #[test]
    fn parse_media_image2_reads_planar_and_semiplanar_offsets() {
        let mut raw = Vec::with_capacity(104);
        // Header: type=1 (YUV), planes=3, width=576, height=1024, bit_depth=8, alloc=8
        for v in [1u32, 3, 576, 1024, 8, 8] {
            raw.extend_from_slice(&v.to_ne_bytes());
        }
        // Plane 0 (Y): offset=0, col=1, row=576, hsub=1, vsub=1
        raw.extend_from_slice(&0u32.to_ne_bytes());
        raw.extend_from_slice(&1i32.to_ne_bytes());
        raw.extend_from_slice(&576i32.to_ne_bytes());
        raw.extend_from_slice(&1u32.to_ne_bytes());
        raw.extend_from_slice(&1u32.to_ne_bytes());
        // Plane 1 (U): offset=589824, col=1, row=288, hsub=2, vsub=2
        raw.extend_from_slice(&589824u32.to_ne_bytes());
        raw.extend_from_slice(&1i32.to_ne_bytes());
        raw.extend_from_slice(&288i32.to_ne_bytes());
        raw.extend_from_slice(&2u32.to_ne_bytes());
        raw.extend_from_slice(&2u32.to_ne_bytes());
        // Plane 2 (V): offset=737280, col=1, row=288, hsub=2, vsub=2
        raw.extend_from_slice(&737280u32.to_ne_bytes());
        raw.extend_from_slice(&1i32.to_ne_bytes());
        raw.extend_from_slice(&288i32.to_ne_bytes());
        raw.extend_from_slice(&2u32.to_ne_bytes());
        raw.extend_from_slice(&2u32.to_ne_bytes());
        raw.resize(104, 0);

        let layout = parse_media_image2(&raw).expect("harus terbaca");
        assert_eq!(layout.width, 576);
        assert_eq!(layout.height, 1024);
        assert_eq!(
            layout.y,
            MediaImage2Plane {
                offset: 0,
                col_inc: 1,
                row_inc: 576
            }
        );
        assert_eq!(
            layout.u,
            MediaImage2Plane {
                offset: 589824,
                col_inc: 1,
                row_inc: 288
            }
        );
        assert_eq!(
            layout.v,
            MediaImage2Plane {
                offset: 737280,
                col_inc: 1,
                row_inc: 288
            }
        );
        assert!(parse_media_image2(&raw[..40]).is_none());
    }

    #[test]
    fn normalize_pcm_downmixes_multichannel_and_converts_float() {
        let mut out = Vec::new();
        let floats: Vec<u8> = [0.5_f32, -0.5_f32]
            .into_iter()
            .flat_map(f32::to_le_bytes)
            .collect();
        normalize_pcm_to_i16_bytes(&floats, 2, true, &mut out);
        assert_eq!(out.len(), 4);
        let l = i16::from_le_bytes([out[0], out[1]]);
        let r = i16::from_le_bytes([out[2], out[3]]);
        assert!(l > 16000 && r < -16000);
    }

    #[test]
    fn sanitize_extractor_flags_keeps_only_keyframe_bit() {
        assert_eq!(sanitize_extractor_flags_for_codec(0), 0);
        assert_eq!(sanitize_extractor_flags_for_codec(1), 1);
        // Bit 2 (ENCRYPTED) & bit 4 (PARTIAL_FRAME) tidak boleh lolos ke AMediaCodec!
        assert_eq!(sanitize_extractor_flags_for_codec(2), 0);
        assert_eq!(sanitize_extractor_flags_for_codec(4), 0);
        assert_eq!(sanitize_extractor_flags_for_codec(7), 1);
    }

    #[test]
    fn scrub_forward_decision_handles_gop_boundaries_cleanly() {
        assert!(!should_scrub_decode_forward(None, 500_000));
        assert!(should_scrub_decode_forward(Some(1_000_000), 1_500_000));
        assert!(should_scrub_decode_forward(Some(1_000_000), 2_800_000));
        // Mundur atau lompatan jauh (> 1,8 detik) wajib seek keyframe baru
        assert!(!should_scrub_decode_forward(Some(2_000_000), 1_500_000));
        assert!(!should_scrub_decode_forward(Some(1_000_000), 5_000_000));
    }

    #[test]
    fn playback_clock_anchor_and_scrub_preview_clamp_cleanly() {
        let t0 = Instant::now();
        let mut clock = PlaybackClock::new(10_000_000);
        clock.anchor_at(2_000_000, t0);
        assert_eq!(clock.position_us_at(t0), 2_000_000);
        assert_eq!(clock.set_scrub_preview(15_000_000, t0), 10_000_000);
        assert_eq!(clock.set_scrub_preview(-500, t0), 0);
        assert!(!clock.ended);
    }
}
