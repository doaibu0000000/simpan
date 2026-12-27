//! Modal pemilihan kualitas unduhan terstruktur (Video · Audio · Subtitle):
//! - Header media bersih (thumbnail, kreator/platform, judul, pil durasi, tombol TONTON)
//! - Bar ringkasan pilihan aktif + tombol `SIMPAN` cepat
//! - Daftar terkelompok rapi: 1 opsi MP4 paling kompatibel per resolusi standar (`2160p`..`144p`),
//!   tier Audio bersih (`M4A 128 kbps`, `M4A 48 kbps`, `MP3 VBR`), dan bagian `Subtitle` (.SRT)
//! - Dukungan penuh pemilih Carousel Instagram/Threads dan Playlist YouTube.

use std::collections::HashSet;

use egui::epaint::RectShape;
use egui::{
    pos2, vec2, Align, Align2, Context, CornerRadius, FontId, Frame, Id, Key, Layout, Margin, Rect,
    RichText, Sense, Stroke, StrokeKind, TextEdit, Ui,
};
#[cfg(target_os = "android")]
use egui::{Area, Color32, Order};
#[cfg(not(target_os = "android"))]
use egui::{ComboBox, Modal, ScrollArea};

use crate::core::engine::carousel::CarouselMediaItem;
use crate::core::engine::fast_download::{AlbumPhotoItem, FastDownloadMode, FastDownloadPlan};
use crate::core::engine::formats::{
    build_structured_quality_catalog, QualityPresetOption, StructuredQualityCatalog,
};
use crate::core::engine::playlist::{PlaylistEntry, PlaylistInfo};
#[cfg(not(target_os = "android"))]
use crate::core::formatters::format_subtitle_mode_label;
use crate::core::formatters::{format_bytes, format_duration};
use crate::core::models::{
    DownloadQualityPreset, GalleryPhotoItem, MediaInfo, Platform, SubtitleDownloadMode,
};
use crate::core::platform::ParsedPlatformUrl;
#[cfg(target_os = "android")]
use crate::ui::android_ui::{
    android_safe_bottom, android_smooth_scroll_horizontal, android_smooth_scroll_vertical,
};
#[cfg(target_os = "android")]
use crate::ui::icons::paint_refresh_icon;
#[cfg(not(target_os = "android"))]
use crate::ui::icons::{close_circle_button, primary_action_button, secondary_button};
use crate::ui::icons::{paint_icon, IconKind};
use crate::ui::theme::SimpanPalette;
#[cfg(not(target_os = "android"))]
use crate::ui::theme::{modal_frame, subtle_box_frame};
#[cfg(target_os = "android")]
use crate::ui::thumbnails::adaptive_thumbnail_size;
use crate::ui::thumbnails::{cover_uv_rect, ThumbnailCache};

/// Pilihan format tunggal yang dipilih pengguna dari modal kualitas.
#[derive(Debug, Clone)]
pub struct SingleFormatChoice {
    pub preset: DownloadQualityPreset,
    pub subtitle_mode: SubtitleDownloadMode,
    pub subtitle_lang: Option<String>,
    pub include_auto_subtitles: bool,
    pub custom_filename_stem: Option<String>,
    pub file_ext: Option<String>,
    pub format_display: Option<String>,
    pub thumbnail_url: Option<String>,
    pub direct_plan: Option<FastDownloadPlan>,
}

/// Aksi hasil interaksi di dalam modal pemilihan kualitas.
pub enum DownloadOptionsAction {
    None,
    Close,
    WatchInBrowser(String),
    PreviewPhotos {
        title: String,
        items: Vec<GalleryPhotoItem>,
        start_index: usize,
        selected_indexes: HashSet<usize>,
        origin_rect: Option<Rect>,
    },
    LoadFullPlaylist,
    SelectSingle(Box<SingleFormatChoice>),
    SelectMultiple(Vec<SingleFormatChoice>),
    SelectCarousel {
        items: Vec<CarouselMediaItem>,
        preset: DownloadQualityPreset,
    },
    SelectPlaylist {
        entries: Vec<PlaylistEntry>,
        preset: DownloadQualityPreset,
        concurrency: usize,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SelectedOptionKey {
    Video(usize),
    Audio(usize),
    PrimarySubtitle(usize),
    ExtraSubtitle(usize),
}

/// Pilihan preset kualitas untuk mode multi-item (Carousel / Playlist).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MultiPresetKey {
    Best,
    P1080,
    P720,
    P480,
    AudioMp3,
    AudioM4a,
}

impl MultiPresetKey {
    pub const ALL: [MultiPresetKey; 6] = [
        MultiPresetKey::Best,
        MultiPresetKey::P1080,
        MultiPresetKey::P720,
        MultiPresetKey::P480,
        MultiPresetKey::AudioMp3,
        MultiPresetKey::AudioM4a,
    ];

    #[cfg_attr(target_os = "android", allow(dead_code))]
    pub const fn label(self) -> &'static str {
        match self {
            MultiPresetKey::Best => "Kualitas Terbaik (MP4)",
            MultiPresetKey::P1080 => "1080p Full HD",
            MultiPresetKey::P720 => "720p HD",
            MultiPresetKey::P480 => "480p SD",
            MultiPresetKey::AudioMp3 => "Audio MP3",
            MultiPresetKey::AudioM4a => "Audio M4A",
        }
    }

    #[cfg(target_os = "android")]
    const fn short_label(self) -> &'static str {
        match self {
            MultiPresetKey::Best => "Terbaik",
            MultiPresetKey::P1080 => "1080p",
            MultiPresetKey::P720 => "720p",
            MultiPresetKey::P480 => "480p",
            MultiPresetKey::AudioMp3 => "MP3",
            MultiPresetKey::AudioM4a => "M4A",
        }
    }

    pub fn to_preset(self) -> DownloadQualityPreset {
        match self {
            MultiPresetKey::Best => DownloadQualityPreset::Best,
            MultiPresetKey::P1080 => DownloadQualityPreset::P1080,
            MultiPresetKey::P720 => DownloadQualityPreset::P720,
            MultiPresetKey::P480 => DownloadQualityPreset::P480,
            MultiPresetKey::AudioMp3 => DownloadQualityPreset::AudioMp3,
            MultiPresetKey::AudioM4a => DownloadQualityPreset::AudioM4a,
        }
    }
}

/// State internal modal pemilihan kualitas.
pub struct DownloadOptionsState {
    pub open: bool,
    pub media: Option<MediaInfo>,
    pub presets: Vec<QualityPresetOption>,
    pub carousel_items: Vec<CarouselMediaItem>,
    pub playlist: Option<PlaylistInfo>,
    pub parsed_url: Option<ParsedPlatformUrl>,
    pub is_loading_playlist: bool,

    catalog: StructuredQualityCatalog,
    selected: Option<SelectedOptionKey>,
    selected_photo_indexes: HashSet<usize>,
    preview_photo_index: Option<usize>,
    #[cfg_attr(not(target_os = "android"), allow(dead_code))]
    last_loaded_thumb_url: Option<String>,
    show_extra_subtitles: bool,
    subtitle_filter: String,
    subtitle_mode: SubtitleDownloadMode,
    subtitle_lang: String,
    selected_carousel_indexes: HashSet<usize>,
    selected_playlist_ids: HashSet<String>,
    multi_preset: MultiPresetKey,
    playlist_concurrency: usize,
    playlist_filter: String,
}

impl Default for DownloadOptionsState {
    fn default() -> Self {
        Self {
            open: false,
            media: None,
            presets: Vec::new(),
            carousel_items: Vec::new(),
            playlist: None,
            parsed_url: None,
            is_loading_playlist: false,
            catalog: StructuredQualityCatalog::default(),
            selected: None,
            selected_photo_indexes: HashSet::new(),
            preview_photo_index: None,
            last_loaded_thumb_url: None,
            show_extra_subtitles: false,
            subtitle_filter: String::new(),
            subtitle_mode: SubtitleDownloadMode::None,
            subtitle_lang: "id,en".to_string(),
            selected_carousel_indexes: HashSet::new(),
            selected_playlist_ids: HashSet::new(),
            multi_preset: MultiPresetKey::Best,
            playlist_concurrency: 1,
            playlist_filter: String::new(),
        }
    }
}

impl DownloadOptionsState {
    pub fn open_media(
        &mut self,
        media: MediaInfo,
        presets: Vec<QualityPresetOption>,
        carousel_items: Vec<CarouselMediaItem>,
        parsed_url: Option<ParsedPlatformUrl>,
        default_sub_mode: SubtitleDownloadMode,
        default_sub_lang: &str,
    ) {
        let catalog = build_structured_quality_catalog(&media);
        self.selected = if !catalog.videos.is_empty() {
            Some(SelectedOptionKey::Video(0))
        } else if !catalog.audios.is_empty() {
            Some(SelectedOptionKey::Audio(0))
        } else if !catalog.primary_subtitles.is_empty() {
            Some(SelectedOptionKey::PrimarySubtitle(0))
        } else {
            None
        };
        let is_multi_photo = catalog.videos.len() > 1
            && catalog
                .videos
                .iter()
                .all(|v| v.quality_tag.as_deref() == Some("Foto"));
        self.selected_photo_indexes.clear();
        self.last_loaded_thumb_url = None;
        if is_multi_photo {
            self.selected_photo_indexes.insert(0);
            self.preview_photo_index = Some(0);
        } else {
            self.preview_photo_index = None;
        }
        self.catalog = catalog;
        self.show_extra_subtitles = false;
        self.subtitle_filter.clear();
        self.subtitle_mode = default_sub_mode;
        self.subtitle_lang = media
            .subtitles
            .first()
            .map(|s| s.lang.clone())
            .unwrap_or_else(|| default_sub_lang.to_string());
        self.selected_carousel_indexes = carousel_items.iter().map(|c| c.index).collect();
        self.media = Some(media);
        self.presets = presets;
        self.carousel_items = carousel_items;
        self.playlist = None;
        self.parsed_url = parsed_url;
        self.is_loading_playlist = false;
        self.multi_preset = MultiPresetKey::Best;
        self.playlist_filter.clear();
        self.open = true;
    }

    pub fn open_playlist(
        &mut self,
        playlist: PlaylistInfo,
        parsed_url: Option<ParsedPlatformUrl>,
        _current_concurrency: usize,
    ) {
        self.selected_playlist_ids = playlist
            .entries
            .iter()
            .filter(|e| e.is_available)
            .map(|e| e.id.clone())
            .collect();
        self.media = None;
        self.presets.clear();
        self.carousel_items.clear();
        self.playlist = Some(playlist);
        self.last_loaded_thumb_url = None;
        self.parsed_url = parsed_url;
        self.is_loading_playlist = false;
        self.multi_preset = MultiPresetKey::Best;
        // Bawaan 1 video (Fokus maks 100% bandwidth ISP lewat 16 worker paralel tanpa terpecah/kongesti)
        self.playlist_concurrency = 1;
        self.playlist_filter.clear();
        self.open = true;
    }

    pub fn close(&mut self) {
        self.open = false;
        self.is_loading_playlist = false;
    }

    /// Memperbarui `formats` & mengisi `direct_plan` secara diam-diam saat hidrasi latar belakang
    /// selesai sementara modal kualitas sedang terbuka, tanpa mengubah pilihan pengguna.
    pub fn hydrate_formats(
        &mut self,
        normalized_url: &str,
        formats: &[crate::core::models::FormatOption],
    ) {
        if !self.open {
            return;
        }
        let matches_open = self
            .parsed_url
            .as_ref()
            .is_some_and(|p| p.normalized_url == normalized_url)
            || self.media.as_ref().is_some_and(|m| m.url == normalized_url);
        if !matches_open {
            return;
        }
        if let Some(media) = self.media.as_mut() {
            media.formats = formats.to_vec();
            let refreshed = build_structured_quality_catalog(media);
            for video in &mut self.catalog.videos {
                if video.direct_plan.is_none() {
                    if let Some(m) = refreshed
                        .videos
                        .iter()
                        .find(|v| v.resolution_label == video.resolution_label)
                    {
                        video.direct_plan = m.direct_plan.clone();
                    }
                }
            }
            for audio in &mut self.catalog.audios {
                if audio.direct_plan.is_none() {
                    if let Some(m) = refreshed.audios.iter().find(|a| {
                        a.format_label == audio.format_label
                            && a.bitrate_label == audio.bitrate_label
                    }) {
                        audio.direct_plan = m.direct_plan.clone();
                    }
                }
            }
        }
    }

    #[cfg(not(target_os = "android"))]
    fn visible_keys(&self) -> Vec<SelectedOptionKey> {
        let mut keys = Vec::new();
        for i in 0..self.catalog.videos.len() {
            keys.push(SelectedOptionKey::Video(i));
        }
        for i in 0..self.catalog.audios.len() {
            keys.push(SelectedOptionKey::Audio(i));
        }
        for i in 0..self.catalog.primary_subtitles.len() {
            keys.push(SelectedOptionKey::PrimarySubtitle(i));
        }
        if self.show_extra_subtitles {
            let needle = self.subtitle_filter.trim().to_ascii_lowercase();
            for (i, sub) in self.catalog.extra_subtitles.iter().enumerate() {
                if needle.is_empty()
                    || sub.label.to_ascii_lowercase().contains(&needle)
                    || sub.lang.to_ascii_lowercase().contains(&needle)
                {
                    keys.push(SelectedOptionKey::ExtraSubtitle(i));
                }
            }
        }
        keys
    }

    pub fn is_multi_photo_mode(&self) -> bool {
        self.catalog.videos.len() > 1
            && self
                .catalog
                .videos
                .iter()
                .all(|v| v.quality_tag.as_deref() == Some("Foto"))
    }

    pub fn toggle_photo_selection(&mut self, idx: usize) {
        if idx >= self.catalog.videos.len() {
            return;
        }
        self.preview_photo_index = Some(idx);
        let was_other_kind = !matches!(self.selected, Some(SelectedOptionKey::Video(_)) | None);
        if was_other_kind {
            self.selected_photo_indexes.clear();
            self.selected_photo_indexes.insert(idx);
            self.selected = Some(SelectedOptionKey::Video(idx));
            return;
        }
        if !self.selected_photo_indexes.remove(&idx) {
            self.selected_photo_indexes.insert(idx);
        }
        if self.selected_photo_indexes.is_empty() {
            self.selected = None;
        } else if self.selected_photo_indexes.contains(&idx) {
            self.selected = Some(SelectedOptionKey::Video(idx));
        } else if let Some(&first_idx) = self.selected_photo_indexes.iter().min() {
            self.selected = Some(SelectedOptionKey::Video(first_idx));
        }
    }

    pub fn toggle_select_all_photos(&mut self) {
        let total = self.catalog.videos.len();
        if total == 0 {
            return;
        }
        let anchor = self.preview_photo_index.filter(|&i| i < total).unwrap_or(0);
        if self.selected_photo_indexes.len() == total {
            self.selected_photo_indexes.clear();
            self.selected_photo_indexes.insert(anchor);
            self.selected = Some(SelectedOptionKey::Video(anchor));
        } else {
            self.selected_photo_indexes = (0..total).collect();
            self.selected = Some(SelectedOptionKey::Video(anchor));
        }
    }

    /// Menyinkronkan foto-foto yang diceklis di penampil layar penuh langsung ke daftar
    /// pilihan modal `Opsi Unduhan` beserta slide terakhir yang dilihat pengguna.
    pub fn apply_viewer_photo_selection(&mut self, selected: HashSet<usize>, preview_idx: usize) {
        if !self.is_multi_photo_mode() {
            return;
        }
        let total = self.catalog.videos.len();
        self.preview_photo_index = Some(preview_idx.min(total - 1));
        self.selected_photo_indexes = selected.into_iter().filter(|&i| i < total).collect();
        if self.selected_photo_indexes.is_empty() {
            if matches!(self.selected, Some(SelectedOptionKey::Video(_))) {
                self.selected = None;
            }
        } else {
            let anchor = if self.selected_photo_indexes.contains(&preview_idx) {
                preview_idx
            } else {
                *self.selected_photo_indexes.iter().min().unwrap_or(&0)
            };
            self.selected = Some(SelectedOptionKey::Video(anchor));
        }
    }

    pub fn build_selected_photo_choices(&self) -> Vec<SingleFormatChoice> {
        let mut indexes: Vec<usize> = self
            .selected_photo_indexes
            .iter()
            .copied()
            .filter(|&i| i < self.catalog.videos.len())
            .collect();
        indexes.sort_unstable();
        indexes
            .into_iter()
            .filter_map(|idx| self.build_choice_for_key(SelectedOptionKey::Video(idx)))
            .collect()
    }

    /// Membungkus beberapa foto slide terpilih menjadi 1 pilihan album tunggal (`PhotoAlbum`)
    /// sehingga di beranda cukup muncul 1 kartu rapi sambil seluruh slide diunduh paralel.
    pub fn build_album_photo_choice(&self) -> Option<SingleFormatChoice> {
        let choices = self.build_selected_photo_choices();
        if choices.len() <= 1 {
            return choices.into_iter().next();
        }

        let count = choices.len();
        let first_thumb = choices.iter().find_map(|c| c.thumbnail_url.clone());
        let first_preset = choices[0].preset.clone();
        let mut album_items = Vec::with_capacity(count);
        for choice in &choices {
            if let Some(plan) = choice.direct_plan.as_ref() {
                if let FastDownloadMode::SingleStream { stream, output_ext } = &plan.mode {
                    album_items.push(AlbumPhotoItem {
                        stream: stream.clone(),
                        filename_stem: plan.filename_stem.clone(),
                        output_ext: output_ext.clone(),
                    });
                }
            }
        }

        if album_items.len() != count {
            return None;
        }

        let album_stem = self
            .media
            .as_ref()
            .map(|m| m.title.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "Album Foto".to_string());

        Some(SingleFormatChoice {
            preset: first_preset,
            subtitle_mode: SubtitleDownloadMode::None,
            subtitle_lang: None,
            include_auto_subtitles: false,
            custom_filename_stem: None,
            file_ext: Some("jpg".to_string()),
            format_display: Some(format!("{count} foto")),
            thumbnail_url: first_thumb,
            direct_plan: Some(FastDownloadPlan {
                filename_stem: album_stem,
                mode: FastDownloadMode::PhotoAlbum { items: album_items },
            }),
        })
    }

    /// Mengembalikan URL foto slide yang sedang aktif dipratinjau di modal (untuk pra-dekode HD).
    pub fn active_photo_preview_url(&self) -> Option<&str> {
        let idx = self.preview_photo_index.unwrap_or(0);
        self.resolve_photo_slide_url(idx)
    }

    fn resolve_photo_slide_url(&self, idx: usize) -> Option<&str> {
        let opt = self.catalog.videos.get(idx)?;
        if opt.quality_tag.as_deref() != Some("Foto") {
            return None;
        }
        match &opt.preset {
            DownloadQualityPreset::Custom(fmt_id) => self.media.as_ref().and_then(|m| {
                m.formats
                    .iter()
                    .find(|f| f.format_id == *fmt_id)
                    .and_then(|f| f.stream_url.as_deref())
            }),
            _ => None,
        }
    }

    fn build_choice_for_key(&self, key: SelectedOptionKey) -> Option<SingleFormatChoice> {
        match key {
            SelectedOptionKey::Video(idx) => {
                let opt = self.catalog.videos.get(idx)?;
                let is_photo = opt.quality_tag.as_deref() == Some("Foto");
                let is_multi_photo = self.is_multi_photo_mode();
                let is_auto_sub = self
                    .media
                    .as_ref()
                    .and_then(|m| m.subtitles.iter().find(|s| s.lang == self.subtitle_lang))
                    .is_some_and(|s| s.is_auto_generated);

                let slide_suffix = if is_photo && is_multi_photo {
                    let total = self.catalog.videos.len();
                    let num = idx + 1;
                    Some(if total >= 100 {
                        format!("Slide {num:03}")
                    } else {
                        format!("Slide {num:02}")
                    })
                } else {
                    None
                };

                let mut direct_plan =
                    if self.subtitle_mode == SubtitleDownloadMode::None || is_photo {
                        opt.direct_plan.clone()
                    } else {
                        None
                    };
                let custom_filename_stem = if let Some(ref suffix) = slide_suffix {
                    if let Some(plan) = direct_plan.as_mut() {
                        if !plan.filename_stem.contains(" - Slide ") {
                            plan.filename_stem = format!("{} - {suffix}", plan.filename_stem);
                        }
                        Some(plan.filename_stem.clone())
                    } else {
                        self.media
                            .as_ref()
                            .map(|m| format!("{} - {suffix}", m.title.trim()))
                    }
                } else {
                    None
                };

                let slide_thumb_url = self.resolve_photo_slide_url(idx).map(ToString::to_string);

                Some(SingleFormatChoice {
                    preset: opt.preset.clone(),
                    subtitle_mode: if is_photo {
                        SubtitleDownloadMode::None
                    } else {
                        self.subtitle_mode
                    },
                    subtitle_lang: if is_photo || self.subtitle_mode == SubtitleDownloadMode::None {
                        None
                    } else {
                        Some(self.subtitle_lang.clone())
                    },
                    include_auto_subtitles: if is_photo { false } else { is_auto_sub },
                    custom_filename_stem,
                    file_ext: Some(opt.container_label.to_ascii_lowercase()),
                    format_display: opt
                        .dimensions
                        .clone()
                        .or_else(|| Some(opt.resolution_label.clone())),
                    thumbnail_url: slide_thumb_url,
                    direct_plan,
                })
            }
            SelectedOptionKey::Audio(idx) => {
                let opt = self.catalog.audios.get(idx)?;
                Some(SingleFormatChoice {
                    preset: opt.preset.clone(),
                    subtitle_mode: SubtitleDownloadMode::None,
                    subtitle_lang: None,
                    include_auto_subtitles: false,
                    custom_filename_stem: None,
                    file_ext: Some(opt.format_label.to_ascii_lowercase()),
                    format_display: Some(opt.bitrate_label.clone()),
                    thumbnail_url: None,
                    direct_plan: opt.direct_plan.clone(),
                })
            }
            SelectedOptionKey::PrimarySubtitle(idx) => {
                let sub = self.catalog.primary_subtitles.get(idx)?;
                Some(SingleFormatChoice {
                    preset: DownloadQualityPreset::SubtitleOnly,
                    subtitle_mode: SubtitleDownloadMode::SrtFile,
                    subtitle_lang: Some(sub.lang.clone()),
                    include_auto_subtitles: sub.is_auto_generated,
                    custom_filename_stem: None,
                    file_ext: Some("srt".to_string()),
                    format_display: Some(sub.lang.to_ascii_uppercase()),
                    thumbnail_url: None,
                    direct_plan: None,
                })
            }
            SelectedOptionKey::ExtraSubtitle(idx) => {
                let sub = self.catalog.extra_subtitles.get(idx)?;
                Some(SingleFormatChoice {
                    preset: DownloadQualityPreset::SubtitleOnly,
                    subtitle_mode: SubtitleDownloadMode::SrtFile,
                    subtitle_lang: Some(sub.lang.clone()),
                    include_auto_subtitles: sub.is_auto_generated,
                    custom_filename_stem: None,
                    file_ext: Some("srt".to_string()),
                    format_display: Some(sub.lang.to_ascii_uppercase()),
                    thumbnail_url: None,
                    direct_plan: None,
                })
            }
        }
    }

    #[cfg(not(target_os = "android"))]
    fn summary_for_selected(&self) -> (IconKind, String, Option<String>) {
        match self.selected {
            Some(SelectedOptionKey::Video(idx)) => {
                if let Some(v) = self.catalog.videos.get(idx) {
                    return (
                        IconKind::Film,
                        format_video_row_text(
                            &v.resolution_label,
                            &v.container_label,
                            v.estimated_filesize_bytes,
                        ),
                        v.quality_tag.clone(),
                    );
                }
            }
            Some(SelectedOptionKey::Audio(idx)) => {
                if let Some(a) = self.catalog.audios.get(idx) {
                    return (
                        IconKind::Music,
                        format_audio_row_text(
                            &a.format_label,
                            &a.bitrate_label,
                            a.estimated_filesize_bytes,
                        ),
                        a.quality_tag.clone(),
                    );
                }
            }
            Some(SelectedOptionKey::PrimarySubtitle(idx)) => {
                if let Some(s) = self.catalog.primary_subtitles.get(idx) {
                    return (
                        IconKind::Subtitles,
                        format!("{}  ·  SRT", s.label),
                        Some(if s.is_auto_generated {
                            "Otomatis".to_string()
                        } else {
                            "Manual".to_string()
                        }),
                    );
                }
            }
            Some(SelectedOptionKey::ExtraSubtitle(idx)) => {
                if let Some(s) = self.catalog.extra_subtitles.get(idx) {
                    return (
                        IconKind::Subtitles,
                        format!("{}  ·  SRT", s.label),
                        Some(if s.is_auto_generated {
                            "Otomatis".to_string()
                        } else {
                            "Manual".to_string()
                        }),
                    );
                }
            }
            None => {}
        }

        (IconKind::Film, "Pilih kualitas unduhan".to_string(), None)
    }
}

fn format_video_row_text(res: &str, container: &str, bytes: Option<u64>) -> String {
    match format_bytes(bytes) {
        Some(size) => format!("{res}  ·  {container}  ·  {size}"),
        None => format!("{res}  ·  {container}"),
    }
}

fn format_audio_row_text(fmt: &str, bitrate: &str, bytes: Option<u64>) -> String {
    match format_bytes(bytes) {
        Some(size) => format!("{fmt}  ·  {bitrate}  ·  {size}"),
        None => format!("{fmt}  ·  {bitrate}"),
    }
}

/// Merender Bottom Sheet pemilihan kualitas modern khusus Android (gelap eksklusif, kartu
/// terkelompok halus, target sentuh 44 dp, chip 1-ketuk tanpa dropdown desktop lama).
#[cfg(target_os = "android")]
pub fn show_download_options_modal(
    ctx: &Context,
    palette: &SimpanPalette,
    state: &mut DownloadOptionsState,
    thumbnails: &mut ThumbnailCache,
    proxy_url: Option<&str>,
    runtime: &tokio::runtime::Handle,
) -> DownloadOptionsAction {
    if !state.open || (state.media.is_none() && state.playlist.is_none()) {
        return DownloadOptionsAction::None;
    }

    let mut action = DownloadOptionsAction::None;
    let sheet_bg = Color32::from_rgb(0x13, 0x16, 0x1C);
    let sheet_rim = Color32::from_rgb(0x5E, 0x68, 0x7C);
    let group_bg = Color32::from_rgb(0x1C, 0x20, 0x29);
    let tonal_bg = Color32::from_rgb(0x25, 0x2A, 0x35);
    let tonal_pressed = Color32::from_rgb(0x32, 0x39, 0x48);
    let divider_col = Color32::from_rgb(0x2A, 0x30, 0x3D);
    let selected_bg = Color32::from_rgb(0x10, 0x2D, 0x35);
    let chip_active_bg = Color32::from_rgb(0x22, 0x25, 0x3E);
    let chip_active_border = Color32::from_rgb(0x7C, 0x66, 0xFF);
    let text_primary = Color32::from_rgb(0xF3, 0xF4, 0xF6);
    let text_secondary = Color32::from_rgb(0xA1, 0xAB, 0xB8);
    let accent = Color32::from_rgb(0x00, 0xC1, 0xCD);
    let accent_active = Color32::from_rgb(0x00, 0xA5, 0xB0);
    let accent_fg = Color32::from_rgb(0x06, 0x13, 0x17);

    let screen = ctx.content_rect();
    let safe_bottom = android_safe_bottom(ctx);

    Area::new(Id::new("simpan_dl_options_sheet_scrim"))
        .order(Order::Middle)
        .fixed_pos(screen.min)
        .fade_in(false)
        .interactable(true)
        .show(ctx, |ui| {
            let (rect, resp) = ui.allocate_exact_size(screen.size(), Sense::click());
            ui.painter()
                .rect_filled(rect, CornerRadius::ZERO, Color32::from_black_alpha(155));
            if resp.clicked() {
                action = DownloadOptionsAction::Close;
            }
        });

    if ctx.input(|i| i.key_pressed(Key::Escape)) {
        action = DownloadOptionsAction::Close;
    }

    let sheet_w = screen.width().clamp(300.0, 520.0);
    let inner_w = (sheet_w - 32.0).max(268.0);
    let sheet_corners = CornerRadius {
        nw: 26,
        ne: 26,
        sw: 0,
        se: 0,
    };

    Area::new(Id::new("simpan_dl_options_sheet"))
        .order(Order::Foreground)
        .anchor(Align2::CENTER_BOTTOM, vec2(0.0, 0.0))
        .fade_in(false)
        .show(ctx, |ui| {
            Frame::NONE
                .fill(sheet_bg)
                .stroke(Stroke::new(1.0_f32, sheet_rim))
                .corner_radius(sheet_corners)
                .inner_margin(Margin {
                    left: 16,
                    right: 16,
                    top: 10,
                    bottom: 0,
                })
                .show(ui, |ui| {
                    ui.set_width(inner_w);
                    ui.spacing_mut().item_spacing.y = 0.0;

                    // Pegangan geser tengah khas Bottom Sheet modern
                    let (hrect, _) = ui.allocate_exact_size(vec2(inner_w, 6.0), Sense::hover());
                    ui.painter().rect_filled(
                        Rect::from_center_size(hrect.center(), vec2(38.0, 4.0)),
                        CornerRadius::same(2),
                        Color32::from_rgb(0x4E, 0x56, 0x66),
                    );
                    ui.add_space(10.0);

                    let is_playlist_mode = state.playlist.is_some();
                    let is_carousel_mode = !is_playlist_mode && state.carousel_items.len() > 1;
                    let is_photo_only_media = !is_playlist_mode
                        && !is_carousel_mode
                        && !state.catalog.videos.is_empty()
                        && state
                            .catalog
                            .videos
                            .iter()
                            .all(|v| v.quality_tag.as_deref() == Some("Foto"));

                    // Header media ringkas: thumbnail adaptif + kreator/judul + pil info + tombol tutup
                    ui.horizontal_top(|ui| {
                        ui.spacing_mut().item_spacing.x = 12.0;

                        // Prefetch paralel otomatis slide terdekat lewat pool HTTP Keep-Alive bersama
                        // agar berpindah antar foto di modal langsung terasa instan (0 ms).
                        if state.is_multi_photo_mode() {
                            let total = state.catalog.videos.len();
                            let center = state.preview_photo_index.unwrap_or(0).min(total - 1);
                            let mut ordered_urls: Vec<&str> = Vec::with_capacity(total.min(18));
                            if let Some(u) = state.resolve_photo_slide_url(center) {
                                ordered_urls.push(u);
                            }
                            for dist in 1..total {
                                if ordered_urls.len() >= 18 {
                                    break;
                                }
                                if center + dist < total {
                                    if let Some(u) = state.resolve_photo_slide_url(center + dist) {
                                        ordered_urls.push(u);
                                    }
                                }
                                if dist <= center && ordered_urls.len() < 18 {
                                    if let Some(u) = state.resolve_photo_slide_url(center - dist) {
                                        ordered_urls.push(u);
                                    }
                                }
                            }
                            thumbnails.prefetch_urls(
                                &ordered_urls,
                                6,
                                proxy_url,
                                runtime,
                                ui.ctx(),
                            );
                        }

                        let selected_photo_url = if state.is_multi_photo_mode() {
                            state
                                .preview_photo_index
                                .and_then(|idx| state.resolve_photo_slide_url(idx))
                        } else {
                            match state.selected {
                                Some(SelectedOptionKey::Video(idx)) => {
                                    state.resolve_photo_slide_url(idx)
                                }
                                _ => None,
                            }
                        };
                        let thumb_url = selected_photo_url
                            .or_else(|| {
                                state.media.as_ref().and_then(|m| {
                                    m.thumbnail_url.as_deref().or_else(|| {
                                        m.formats
                                            .iter()
                                            .find(|f| f.vcodec.as_deref() == Some("image"))
                                            .and_then(|f| f.stream_url.as_deref())
                                    })
                                })
                            })
                            .or_else(|| {
                                state.playlist.as_ref().and_then(|pl| {
                                    pl.entries.iter().find_map(|e| e.thumbnail_url.as_deref())
                                })
                            });
                        let fallback_slide_url = state.media.as_ref().and_then(|m| {
                            m.formats
                                .iter()
                                .find(|f| f.vcodec.as_deref() == Some("image"))
                                .and_then(|f| f.stream_url.as_deref())
                        });

                        let mut is_switching_slide = false;
                        let mut loaded_tex = thumb_url
                            .and_then(|url| {
                                thumbnails.get_or_request(url, proxy_url, runtime, ui.ctx())
                            })
                            .map(|h| (h.id(), h.size()));
                        if loaded_tex.is_some() {
                            if let Some(u) = thumb_url {
                                state.last_loaded_thumb_url = Some(u.to_string());
                            }
                        } else {
                            is_switching_slide =
                                thumb_url.is_some_and(|u| thumbnails.is_in_flight(u));
                            if let Some(prev_url) = state.last_loaded_thumb_url.as_deref() {
                                loaded_tex =
                                    thumbnails.get_cached(prev_url).map(|h| (h.id(), h.size()));
                            }
                            if loaded_tex.is_none() {
                                if let Some(url) =
                                    fallback_slide_url.filter(|u| Some(*u) != thumb_url)
                                {
                                    loaded_tex = thumbnails
                                        .get_or_request(url, proxy_url, runtime, ui.ctx())
                                        .map(|h| (h.id(), h.size()));
                                }
                            }
                        }

                        let prefer_portrait = state
                            .media
                            .as_ref()
                            .map(|m| m.platform == Platform::TikTok)
                            .unwrap_or(false)
                            || is_photo_only_media;
                        let (thumb_w, thumb_h) = adaptive_thumbnail_size(
                            loaded_tex.map(|(_, sz)| sz),
                            prefer_portrait,
                            false,
                        );
                        let (thumb_rect, thumb_resp) = ui.allocate_exact_size(
                            vec2(thumb_w, thumb_h),
                            if is_photo_only_media {
                                Sense::click()
                            } else {
                                Sense::hover()
                            },
                        );
                        ui.painter()
                            .rect_filled(thumb_rect, CornerRadius::same(10), group_bg);

                        if is_photo_only_media && thumb_resp.clicked() {
                            let items: Vec<GalleryPhotoItem> = (0..state.catalog.videos.len())
                                .filter_map(|idx| state.resolve_photo_slide_url(idx))
                                .map(|url| GalleryPhotoItem {
                                    local_path: None,
                                    remote_url: Some(url.to_string()),
                                })
                                .collect();
                            if !items.is_empty() {
                                let start_index =
                                    state.preview_photo_index.unwrap_or(0).min(items.len() - 1);
                                let preview_title = state
                                    .media
                                    .as_ref()
                                    .map(|m| m.title.clone())
                                    .unwrap_or_else(|| "Foto".to_string());
                                action = DownloadOptionsAction::PreviewPhotos {
                                    title: preview_title,
                                    items,
                                    start_index,
                                    selected_indexes: if state.is_multi_photo_mode() {
                                        state.selected_photo_indexes.clone()
                                    } else {
                                        HashSet::from([0])
                                    },
                                    origin_rect: Some(thumb_rect),
                                };
                            }
                        }

                        if let Some((tex_id, tex_size)) = loaded_tex {
                            let uv = cover_uv_rect(tex_size, thumb_w, thumb_h);
                            let tint = if is_switching_slide {
                                Color32::from_white_alpha(150)
                            } else {
                                Color32::WHITE
                            };
                            ui.painter().add(egui::Shape::Rect(
                                RectShape::filled(thumb_rect, CornerRadius::same(10), tint)
                                    .with_texture(tex_id, uv),
                            ));
                            if is_switching_slide {
                                let angle = (ui.ctx().input(|i| i.time) * 5.2) as f32;
                                paint_refresh_icon(
                                    ui.painter(),
                                    Rect::from_center_size(thumb_rect.center(), vec2(16.0, 16.0)),
                                    accent,
                                    angle,
                                );
                                ui.ctx().request_repaint();
                            }
                        } else {
                            paint_icon(
                                ui.painter(),
                                Rect::from_center_size(thumb_rect.center(), vec2(22.0, 22.0)),
                                if is_photo_only_media {
                                    IconKind::Photo
                                } else {
                                    IconKind::Film
                                },
                                text_secondary,
                            );
                        }
                        ui.painter().rect_stroke(
                            thumb_rect,
                            CornerRadius::same(10),
                            Stroke::new(1.0_f32, divider_col),
                            StrokeKind::Inside,
                        );

                        let right_w = (inner_w - thumb_w - 12.0).max(140.0);
                        ui.vertical(|ui| {
                            ui.set_width(right_w);
                            ui.spacing_mut().item_spacing = vec2(6.0, 4.0);

                            ui.horizontal(|ui| {
                                let meta_w = (right_w - 40.0).max(96.0);
                                ui.allocate_ui_with_layout(
                                    vec2(meta_w, 22.0),
                                    Layout::left_to_right(Align::Center),
                                    |ui| {
                                        ui.spacing_mut().item_spacing.x = 6.0;
                                        let platform = state
                                            .media
                                            .as_ref()
                                            .map(|m| m.platform)
                                            .or_else(|| {
                                                state.parsed_url.as_ref().map(|p| p.platform)
                                            })
                                            .unwrap_or(Platform::YouTube);
                                        let (dot_r, _) =
                                            ui.allocate_exact_size(vec2(8.0, 12.0), Sense::hover());
                                        ui.painter().circle_filled(
                                            dot_r.center(),
                                            4.0,
                                            palette.platform_color(platform),
                                        );

                                        let author_line = if let Some(pl) = &state.playlist {
                                            pl.uploader.clone().unwrap_or_else(|| {
                                                format!("Playlist {}", platform.display_name())
                                            })
                                        } else if let Some(media) = &state.media {
                                            match media.uploader.as_deref() {
                                                Some(up) => {
                                                    format!("{up} · {}", platform.display_name())
                                                }
                                                None => platform.display_name().to_string(),
                                            }
                                        } else {
                                            platform.display_name().to_string()
                                        };
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new(author_line)
                                                    .size(12.0)
                                                    .color(text_secondary),
                                            )
                                            .truncate(),
                                        );
                                    },
                                );

                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    let (hit, cresp) =
                                        ui.allocate_exact_size(vec2(36.0, 36.0), Sense::click());
                                    if ui.is_rect_visible(hit) {
                                        let fill = if cresp.is_pointer_button_down_on() {
                                            tonal_pressed
                                        } else {
                                            tonal_bg
                                        };
                                        ui.painter().circle_filled(hit.center(), 15.0, fill);
                                        paint_icon(
                                            ui.painter(),
                                            Rect::from_center_size(hit.center(), vec2(14.0, 14.0)),
                                            IconKind::Close,
                                            text_secondary,
                                        );
                                    }
                                    if cresp.clicked() {
                                        action = DownloadOptionsAction::Close;
                                    }
                                });
                            });

                            let title = if let Some(pl) = &state.playlist {
                                pl.title.as_str()
                            } else if let Some(media) = &state.media {
                                media.title.as_str()
                            } else {
                                "Media"
                            };
                            ui.add(
                                egui::Label::new(
                                    RichText::new(title).size(14.0).strong().color(text_primary),
                                )
                                .wrap(),
                            );

                            // Pil info ringkas: durasi, Tonton, atau muat Playlist
                            ui.horizontal_wrapped(|ui| {
                                ui.spacing_mut().item_spacing = vec2(6.0, 4.0);
                                if let Some(pl) = &state.playlist {
                                    android_dl_meta_pill(
                                        ui,
                                        tonal_bg,
                                        text_secondary,
                                        &format!("{} video", pl.available_count),
                                    );
                                } else if let Some(media) = &state.media {
                                    if !is_photo_only_media {
                                        if let Some(dur) = media
                                            .duration_seconds
                                            .filter(|&d| d > 0)
                                            .and_then(|d| format_duration(Some(d)))
                                        {
                                            android_dl_meta_pill(
                                                ui,
                                                tonal_bg,
                                                text_secondary,
                                                &dur,
                                            );
                                        }
                                    }
                                    if android_dl_action_pill(
                                        ui,
                                        tonal_bg,
                                        tonal_pressed,
                                        text_primary,
                                        if is_photo_only_media {
                                            "Lihat"
                                        } else {
                                            "Tonton"
                                        },
                                    )
                                    .clicked()
                                    {
                                        action = DownloadOptionsAction::WatchInBrowser(
                                            media.url.clone(),
                                        );
                                    }
                                }

                                let can_load_playlist = !is_playlist_mode
                                    && state.parsed_url.as_ref().is_some_and(|p| {
                                        p.platform == Platform::YouTube && p.has_playlist
                                    });
                                if can_load_playlist {
                                    let lbl = if state.is_loading_playlist {
                                        "Memuat..."
                                    } else {
                                        "Playlist"
                                    };
                                    if !state.is_loading_playlist
                                        && android_dl_action_pill(
                                            ui,
                                            chip_active_bg,
                                            tonal_pressed,
                                            text_primary,
                                            lbl,
                                        )
                                        .clicked()
                                    {
                                        action = DownloadOptionsAction::LoadFullPlaylist;
                                    }
                                }
                            });
                        });
                    });

                    ui.add_space(12.0);

                    // Isi utama terkelompok (gulir vertikal aman di atas navigasi sistem)
                    let max_scroll_h = (screen.height() - safe_bottom - 260.0).clamp(190.0, 440.0);

                    android_smooth_scroll_vertical(
                        ui,
                        "simpan_android_dl_options_scroll",
                        Some(max_scroll_h),
                        [false, true],
                        Some(sheet_bg),
                        |ui| {
                            ui.set_width(inner_w);
                            ui.spacing_mut().item_spacing.y = 10.0;

                            if is_playlist_mode {
                                show_android_playlist_sheet_body(
                                    ui,
                                    inner_w,
                                    group_bg,
                                    tonal_bg,
                                    tonal_pressed,
                                    divider_col,
                                    chip_active_bg,
                                    chip_active_border,
                                    text_primary,
                                    text_secondary,
                                    state,
                                );
                            } else if is_carousel_mode {
                                show_android_carousel_sheet_body(
                                    ui,
                                    inner_w,
                                    group_bg,
                                    tonal_bg,
                                    divider_col,
                                    chip_active_bg,
                                    chip_active_border,
                                    text_primary,
                                    text_secondary,
                                    state,
                                );
                            } else {
                                show_android_single_sheet_body(
                                    ui,
                                    inner_w,
                                    group_bg,
                                    tonal_bg,
                                    divider_col,
                                    selected_bg,
                                    chip_active_bg,
                                    chip_active_border,
                                    text_primary,
                                    text_secondary,
                                    accent,
                                    state,
                                );
                            }
                        },
                    );

                    ui.add_space(14.0);

                    // Bar aksi bawah bersih: Batal (tonal) + Unduh (Cyan primer)
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 10.0;
                        let cancel_w = 104.0_f32;
                        let primary_w = (inner_w - cancel_w - 10.0).max(140.0);

                        let (cancel_rect, cancel_resp) =
                            ui.allocate_exact_size(vec2(cancel_w, 44.0), Sense::click());
                        if ui.is_rect_visible(cancel_rect) {
                            let fill = if cancel_resp.is_pointer_button_down_on() {
                                tonal_pressed
                            } else {
                                tonal_bg
                            };
                            ui.painter()
                                .rect_filled(cancel_rect, CornerRadius::same(22), fill);
                            ui.painter().text(
                                cancel_rect.center(),
                                Align2::CENTER_CENTER,
                                "Batal",
                                FontId::proportional(14.5),
                                text_primary,
                            );
                        }
                        if cancel_resp.clicked() {
                            action = DownloadOptionsAction::Close;
                        }

                        let is_multi_photo = state.is_multi_photo_mode();
                        let selected_photo_count = state.selected_photo_indexes.len();
                        let total_photo_count = state.catalog.videos.len();
                        let other_selected = matches!(
                            state.selected,
                            Some(
                                SelectedOptionKey::Audio(_)
                                    | SelectedOptionKey::PrimarySubtitle(_)
                                    | SelectedOptionKey::ExtraSubtitle(_)
                            )
                        );
                        let (primary_label, primary_enabled) = if is_playlist_mode {
                            let n = state.selected_playlist_ids.len();
                            (format!("Unduh {n} video"), n > 0)
                        } else if is_carousel_mode {
                            let n = state.selected_carousel_indexes.len();
                            (format!("Unduh {n} item"), n > 0)
                        } else if is_multi_photo && !other_selected {
                            if selected_photo_count == 0 {
                                ("Pilih foto".to_string(), false)
                            } else if selected_photo_count == total_photo_count {
                                (format!("Unduh semua ({total_photo_count})"), true)
                            } else if selected_photo_count == 1 {
                                ("Unduh 1 foto".to_string(), true)
                            } else {
                                (format!("Unduh {selected_photo_count} foto"), true)
                            }
                        } else {
                            ("Unduh".to_string(), state.selected.is_some())
                        };

                        let (dl_rect, dl_resp) = ui.allocate_exact_size(
                            vec2(primary_w, 44.0),
                            if primary_enabled {
                                Sense::click()
                            } else {
                                Sense::hover()
                            },
                        );
                        if ui.is_rect_visible(dl_rect) {
                            let fill = if !primary_enabled {
                                tonal_bg
                            } else if dl_resp.is_pointer_button_down_on() {
                                accent_active
                            } else {
                                accent
                            };
                            let fg = if primary_enabled {
                                accent_fg
                            } else {
                                text_secondary
                            };
                            ui.painter()
                                .rect_filled(dl_rect, CornerRadius::same(22), fill);

                            let galley = ui.painter().layout_no_wrap(
                                primary_label.clone(),
                                FontId::proportional(14.5),
                                fg,
                            );
                            let content_w = 16.0 + 7.0 + galley.size().x;
                            let start_x = dl_rect.center().x - content_w * 0.5;
                            paint_icon(
                                ui.painter(),
                                Rect::from_center_size(
                                    pos2(start_x + 8.0, dl_rect.center().y),
                                    vec2(16.0, 16.0),
                                ),
                                IconKind::DownloadTray,
                                fg,
                            );
                            ui.painter().text(
                                pos2(start_x + 23.0, dl_rect.center().y),
                                Align2::LEFT_CENTER,
                                &primary_label,
                                FontId::proportional(14.5),
                                fg,
                            );
                        }

                        if primary_enabled && dl_resp.clicked() {
                            if is_playlist_mode {
                                if let Some(playlist) = state.playlist.clone() {
                                    let chosen: Vec<PlaylistEntry> = playlist
                                        .entries
                                        .into_iter()
                                        .filter(|e| {
                                            e.is_available
                                                && state.selected_playlist_ids.contains(&e.id)
                                        })
                                        .collect();
                                    action = DownloadOptionsAction::SelectPlaylist {
                                        entries: chosen,
                                        preset: state.multi_preset.to_preset(),
                                        concurrency: state.playlist_concurrency,
                                    };
                                }
                            } else if is_carousel_mode {
                                let chosen: Vec<CarouselMediaItem> = state
                                    .carousel_items
                                    .iter()
                                    .filter(|c| state.selected_carousel_indexes.contains(&c.index))
                                    .cloned()
                                    .collect();
                                action = DownloadOptionsAction::SelectCarousel {
                                    items: chosen,
                                    preset: state.multi_preset.to_preset(),
                                };
                            } else if is_multi_photo && !other_selected {
                                if let Some(album_or_single) = state.build_album_photo_choice() {
                                    action = DownloadOptionsAction::SelectSingle(Box::new(
                                        album_or_single,
                                    ));
                                } else {
                                    let mut choices = state.build_selected_photo_choices();
                                    if choices.len() == 1 {
                                        if let Some(only) = choices.pop() {
                                            action =
                                                DownloadOptionsAction::SelectSingle(Box::new(only));
                                        }
                                    } else if !choices.is_empty() {
                                        action = DownloadOptionsAction::SelectMultiple(choices);
                                    }
                                }
                            } else if let Some(choice) =
                                state.selected.and_then(|k| state.build_choice_for_key(k))
                            {
                                action = DownloadOptionsAction::SelectSingle(Box::new(choice));
                            }
                        }
                    });

                    ui.add_space((safe_bottom + 14.0).max(20.0));
                });
        });

    action
}

#[cfg(target_os = "android")]
fn android_dl_meta_pill(ui: &mut Ui, bg: Color32, fg: Color32, text: &str) {
    Frame::NONE
        .fill(bg)
        .corner_radius(CornerRadius::same(8))
        .inner_margin(Margin::symmetric(8, 3))
        .show(ui, |ui| {
            ui.label(RichText::new(text).size(11.5).strong().color(fg));
        });
}

#[cfg(target_os = "android")]
fn android_dl_action_pill(
    ui: &mut Ui,
    bg: Color32,
    pressed: Color32,
    fg: Color32,
    text: &str,
) -> egui::Response {
    let galley = ui
        .painter()
        .layout_no_wrap(text.to_string(), FontId::proportional(11.5), fg);
    let (rect, resp) = ui.allocate_exact_size(vec2(galley.size().x + 16.0, 24.0), Sense::click());
    if ui.is_rect_visible(rect) {
        let fill = if resp.is_pointer_button_down_on() {
            pressed
        } else {
            bg
        };
        ui.painter().rect_filled(rect, CornerRadius::same(8), fill);
        ui.painter().text(
            rect.center(),
            Align2::CENTER_CENTER,
            text,
            FontId::proportional(11.5),
            fg,
        );
    }
    resp
}

#[cfg(target_os = "android")]
#[allow(clippy::too_many_arguments)]
fn show_android_single_sheet_body(
    ui: &mut Ui,
    inner_w: f32,
    group_bg: Color32,
    tonal_bg: Color32,
    divider_col: Color32,
    selected_bg: Color32,
    chip_active_bg: Color32,
    chip_active_border: Color32,
    text_primary: Color32,
    text_secondary: Color32,
    accent: Color32,
    state: &mut DownloadOptionsState,
) {
    let card_inner_w = (inner_w - 16.0).max(200.0);

    // Kartu 1: Video atau Foto / Slideshow (judul bagian menyesuaikan konten aktual)
    if !state.catalog.videos.is_empty() {
        let all_photos = state
            .catalog
            .videos
            .iter()
            .all(|v| v.quality_tag.as_deref() == Some("Foto"));
        let is_multi_photo = state.is_multi_photo_mode();
        let total_photos = state.catalog.videos.len();
        let selected_photos = state.selected_photo_indexes.len();
        let section_title = if is_multi_photo {
            if selected_photos >= 2 {
                format!("Foto ({selected_photos}/{total_photos} dipilih)")
            } else {
                format!("Foto ({total_photos} slide)")
            }
        } else if all_photos {
            "Foto".to_string()
        } else {
            "Video".to_string()
        };

        Frame::NONE
            .fill(group_bg)
            .corner_radius(CornerRadius::same(16))
            .inner_margin(Margin::symmetric(8, 8))
            .show(ui, |ui| {
                ui.set_width(card_inner_w);
                ui.spacing_mut().item_spacing.y = if is_multi_photo { 4.0 } else { 2.0 };
                ui.horizontal(|ui| {
                    ui.add_space(8.0);
                    ui.label(
                        RichText::new(section_title)
                            .size(12.0)
                            .strong()
                            .color(text_secondary),
                    );
                    if is_multi_photo {
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            let all_selected = selected_photos == total_photos;
                            let btn_label = if all_selected {
                                "Pilih 1"
                            } else {
                                "Pilih semua"
                            };
                            let btn_fg = if all_selected {
                                text_primary
                            } else {
                                Color32::from_rgb(0x22, 0xD3, 0xEE)
                            };
                            let galley = ui.painter().layout_no_wrap(
                                btn_label.to_string(),
                                FontId::proportional(12.0),
                                btn_fg,
                            );
                            let (brect, bresp) = ui.allocate_exact_size(
                                vec2(galley.size().x + 24.0, 36.0),
                                Sense::click(),
                            );
                            if ui.is_rect_visible(brect) {
                                let pill_rect = Rect::from_center_size(
                                    brect.center(),
                                    vec2(brect.width(), 30.0),
                                );
                                let fill = if bresp.is_pointer_button_down_on() {
                                    Color32::from_rgb(0x32, 0x39, 0x48)
                                } else {
                                    tonal_bg
                                };
                                ui.painter()
                                    .rect_filled(pill_rect, CornerRadius::same(9), fill);
                                ui.painter().text(
                                    pill_rect.center(),
                                    Align2::CENTER_CENTER,
                                    btn_label,
                                    FontId::proportional(12.0),
                                    btn_fg,
                                );
                            }
                            if bresp.clicked() {
                                state.toggle_select_all_photos();
                            }
                        });
                    }
                });
                ui.add_space(4.0);

                for idx in 0..state.catalog.videos.len() {
                    let opt = &state.catalog.videos[idx];
                    let main_text = format_video_row_text(
                        &opt.resolution_label,
                        &opt.container_label,
                        opt.estimated_filesize_bytes,
                    );
                    if is_multi_photo {
                        let is_checked = state.selected_photo_indexes.contains(&idx);
                        if paint_android_photo_multi_row(
                            ui,
                            card_inner_w,
                            is_checked,
                            &main_text,
                            opt.quality_tag.as_deref(),
                            selected_bg,
                            accent,
                            text_primary,
                            text_secondary,
                        )
                        .clicked()
                        {
                            state.toggle_photo_selection(idx);
                        }
                    } else {
                        let key = SelectedOptionKey::Video(idx);
                        let is_sel = state.selected == Some(key);
                        if paint_android_format_row(
                            ui,
                            card_inner_w,
                            is_sel,
                            &main_text,
                            opt.quality_tag.as_deref(),
                            selected_bg,
                            accent,
                            text_primary,
                            text_secondary,
                        )
                        .clicked()
                        {
                            state.selected = Some(key);
                        }
                    }
                }
            });
    }

    // Kartu 2: Audio
    if !state.catalog.audios.is_empty() {
        Frame::NONE
            .fill(group_bg)
            .corner_radius(CornerRadius::same(16))
            .inner_margin(Margin::symmetric(8, 8))
            .show(ui, |ui| {
                ui.set_width(card_inner_w);
                ui.spacing_mut().item_spacing.y = 2.0;
                ui.horizontal(|ui| {
                    ui.add_space(8.0);
                    ui.label(
                        RichText::new("Audio")
                            .size(12.0)
                            .strong()
                            .color(text_secondary),
                    );
                });
                ui.add_space(4.0);

                for idx in 0..state.catalog.audios.len() {
                    let key = SelectedOptionKey::Audio(idx);
                    let is_sel = state.selected == Some(key);
                    let opt = &state.catalog.audios[idx];
                    let main_text = format_audio_row_text(
                        &opt.format_label,
                        &opt.bitrate_label,
                        opt.estimated_filesize_bytes,
                    );
                    if paint_android_format_row(
                        ui,
                        card_inner_w,
                        is_sel,
                        &main_text,
                        opt.quality_tag.as_deref(),
                        selected_bg,
                        accent,
                        text_primary,
                        text_secondary,
                    )
                    .clicked()
                    {
                        state.selected_photo_indexes.clear();
                        state.selected = Some(key);
                    }
                }
            });
    }

    // Kartu 3: Opsi subtitle tersemat (chip 1-ketuk modern tanpa ComboBox lama)
    let video_selected = matches!(state.selected, Some(SelectedOptionKey::Video(_)));
    if video_selected {
        let sub_list: Vec<(String, String)> = state
            .media
            .as_ref()
            .map(|m| {
                m.subtitles
                    .iter()
                    .take(12)
                    .map(|s| (s.lang.clone(), s.lang.to_ascii_uppercase()))
                    .collect()
            })
            .unwrap_or_default();
        if !sub_list.is_empty() {
            Frame::NONE
                .fill(group_bg)
                .corner_radius(CornerRadius::same(16))
                .inner_margin(Margin::symmetric(12, 10))
                .show(ui, |ui| {
                    ui.set_width((inner_w - 24.0).max(200.0));
                    ui.spacing_mut().item_spacing.y = 8.0;
                    ui.label(
                        RichText::new("Subtitle video")
                            .size(12.0)
                            .strong()
                            .color(text_secondary),
                    );

                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = vec2(6.0, 6.0);
                        for (mode, lbl) in [
                            (SubtitleDownloadMode::None, "Tanpa"),
                            (SubtitleDownloadMode::SrtFile, "Simpan .SRT"),
                            (SubtitleDownloadMode::Embed, "Tanam di video"),
                        ] {
                            let active = state.subtitle_mode == mode;
                            if android_dl_choice_chip(
                                ui,
                                lbl,
                                active,
                                tonal_bg,
                                chip_active_bg,
                                chip_active_border,
                                text_primary,
                                text_secondary,
                            )
                            .clicked()
                            {
                                state.subtitle_mode = mode;
                            }
                        }
                    });

                    if state.subtitle_mode != SubtitleDownloadMode::None {
                        let (drect, _) =
                            ui.allocate_exact_size(vec2(ui.available_width(), 1.0), Sense::hover());
                        ui.painter()
                            .rect_filled(drect, CornerRadius::ZERO, divider_col);

                        android_smooth_scroll_horizontal(ui, "simpan_android_sub_langs", |ui| {
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 6.0;
                                for (lang, badge) in &sub_list {
                                    let active = state.subtitle_lang == *lang;
                                    if android_dl_choice_chip(
                                        ui,
                                        badge,
                                        active,
                                        tonal_bg,
                                        chip_active_bg,
                                        chip_active_border,
                                        text_primary,
                                        text_secondary,
                                    )
                                    .clicked()
                                    {
                                        state.subtitle_lang = lang.clone();
                                    }
                                }
                            });
                        });
                    }
                });
        }
    }

    // Kartu 4: Unduh Subtitle terpisah (.SRT) jika tersedia
    let has_subs =
        !state.catalog.primary_subtitles.is_empty() || !state.catalog.extra_subtitles.is_empty();
    if has_subs {
        Frame::NONE
            .fill(group_bg)
            .corner_radius(CornerRadius::same(16))
            .inner_margin(Margin::symmetric(8, 8))
            .show(ui, |ui| {
                ui.set_width(card_inner_w);
                ui.spacing_mut().item_spacing.y = 2.0;
                ui.horizontal(|ui| {
                    ui.add_space(8.0);
                    ui.label(
                        RichText::new("Subtitle (.SRT)")
                            .size(12.0)
                            .strong()
                            .color(text_secondary),
                    );
                });
                ui.add_space(4.0);

                for idx in 0..state.catalog.primary_subtitles.len() {
                    let key = SelectedOptionKey::PrimarySubtitle(idx);
                    let is_sel = state.selected == Some(key);
                    let sub = &state.catalog.primary_subtitles[idx];
                    let main_text = format!("{}  ·  SRT", sub.label);
                    let tag = if sub.is_auto_generated {
                        "Otomatis"
                    } else {
                        "Manual"
                    };
                    if paint_android_format_row(
                        ui,
                        card_inner_w,
                        is_sel,
                        &main_text,
                        Some(tag),
                        selected_bg,
                        accent,
                        text_primary,
                        text_secondary,
                    )
                    .clicked()
                    {
                        state.selected = Some(key);
                    }
                }

                if !state.catalog.extra_subtitles.is_empty() {
                    let toggle_lbl = if state.show_extra_subtitles {
                        "Sembunyikan bahasa lainnya".to_string()
                    } else {
                        format!(
                            "Tampilkan {} bahasa lainnya",
                            state.catalog.extra_subtitles.len()
                        )
                    };
                    let (trect, tresp) =
                        ui.allocate_exact_size(vec2(card_inner_w, 38.0), Sense::click());
                    if ui.is_rect_visible(trect) {
                        ui.painter().text(
                            pos2(trect.left() + 12.0, trect.center().y),
                            Align2::LEFT_CENTER,
                            &toggle_lbl,
                            FontId::proportional(13.0),
                            accent,
                        );
                    }
                    if tresp.clicked() {
                        state.show_extra_subtitles = !state.show_extra_subtitles;
                        if !state.show_extra_subtitles {
                            state.subtitle_filter.clear();
                        }
                    }

                    if state.show_extra_subtitles {
                        ui.add(
                            TextEdit::singleline(&mut state.subtitle_filter)
                                .hint_text("Cari bahasa subtitle...")
                                .desired_width((card_inner_w - 16.0).max(160.0)),
                        );
                        ui.add_space(4.0);
                        let needle = state.subtitle_filter.trim().to_ascii_lowercase();
                        for idx in 0..state.catalog.extra_subtitles.len() {
                            let sub = &state.catalog.extra_subtitles[idx];
                            if !needle.is_empty()
                                && !sub.label.to_ascii_lowercase().contains(&needle)
                                && !sub.lang.to_ascii_lowercase().contains(&needle)
                            {
                                continue;
                            }
                            let key = SelectedOptionKey::ExtraSubtitle(idx);
                            let is_sel = state.selected == Some(key);
                            let main_text = format!("{}  ·  SRT", sub.label);
                            let tag = if sub.is_auto_generated {
                                "Otomatis"
                            } else {
                                "Manual"
                            };
                            if paint_android_format_row(
                                ui,
                                card_inner_w,
                                is_sel,
                                &main_text,
                                Some(tag),
                                selected_bg,
                                accent,
                                text_primary,
                                text_secondary,
                            )
                            .clicked()
                            {
                                state.selected = Some(key);
                            }
                        }
                    }
                }
            });
    }
}

#[cfg(target_os = "android")]
#[allow(clippy::too_many_arguments)]
fn show_android_carousel_sheet_body(
    ui: &mut Ui,
    inner_w: f32,
    group_bg: Color32,
    tonal_bg: Color32,
    divider_col: Color32,
    chip_active_bg: Color32,
    chip_active_border: Color32,
    text_primary: Color32,
    text_secondary: Color32,
    state: &mut DownloadOptionsState,
) {
    let total = state.carousel_items.len();
    let selected_count = state.selected_carousel_indexes.len();

    Frame::NONE
        .fill(group_bg)
        .corner_radius(CornerRadius::same(16))
        .inner_margin(Margin::symmetric(12, 10))
        .show(ui, |ui| {
            ui.set_width((inner_w - 24.0).max(200.0));
            ui.spacing_mut().item_spacing.y = 8.0;

            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(format!("{selected_count} dari {total} klip dipilih"))
                        .size(13.0)
                        .color(text_secondary),
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let lbl = if selected_count == total {
                        "Batal semua"
                    } else {
                        "Pilih semua"
                    };
                    if android_dl_choice_chip(
                        ui,
                        lbl,
                        false,
                        tonal_bg,
                        chip_active_bg,
                        chip_active_border,
                        text_primary,
                        text_secondary,
                    )
                    .clicked()
                    {
                        if selected_count == total {
                            state.selected_carousel_indexes.clear();
                        } else {
                            state.selected_carousel_indexes =
                                state.carousel_items.iter().map(|c| c.index).collect();
                        }
                    }
                });
            });

            for (i, item) in state.carousel_items.iter().enumerate() {
                if i > 0 {
                    let (drect, _) =
                        ui.allocate_exact_size(vec2(ui.available_width(), 1.0), Sense::hover());
                    ui.painter()
                        .rect_filled(drect, CornerRadius::ZERO, divider_col);
                }
                let mut checked = state.selected_carousel_indexes.contains(&item.index);
                ui.horizontal(|ui| {
                    if ui.checkbox(&mut checked, "").changed() {
                        if checked {
                            state.selected_carousel_indexes.insert(item.index);
                        } else {
                            state.selected_carousel_indexes.remove(&item.index);
                        }
                    }
                    ui.add(
                        egui::Label::new(
                            RichText::new(format!("#{} {}", item.index, item.title))
                                .size(13.5)
                                .color(text_primary),
                        )
                        .truncate(),
                    );
                });
            }
        });

    Frame::NONE
        .fill(group_bg)
        .corner_radius(CornerRadius::same(16))
        .inner_margin(Margin::symmetric(12, 10))
        .show(ui, |ui| {
            ui.set_width((inner_w - 24.0).max(200.0));
            ui.spacing_mut().item_spacing.y = 8.0;
            ui.label(
                RichText::new("Kualitas")
                    .size(12.0)
                    .strong()
                    .color(text_secondary),
            );
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = vec2(6.0, 6.0);
                for opt in MultiPresetKey::ALL {
                    if android_dl_choice_chip(
                        ui,
                        opt.short_label(),
                        state.multi_preset == opt,
                        tonal_bg,
                        chip_active_bg,
                        chip_active_border,
                        text_primary,
                        text_secondary,
                    )
                    .clicked()
                    {
                        state.multi_preset = opt;
                    }
                }
            });
        });
}

#[cfg(target_os = "android")]
#[allow(clippy::too_many_arguments)]
fn show_android_playlist_sheet_body(
    ui: &mut Ui,
    inner_w: f32,
    group_bg: Color32,
    tonal_bg: Color32,
    tonal_pressed: Color32,
    divider_col: Color32,
    chip_active_bg: Color32,
    chip_active_border: Color32,
    text_primary: Color32,
    text_secondary: Color32,
    state: &mut DownloadOptionsState,
) {
    let Some(playlist) = state.playlist.clone() else {
        return;
    };

    Frame::NONE
        .fill(group_bg)
        .corner_radius(CornerRadius::same(16))
        .inner_margin(Margin::symmetric(12, 10))
        .show(ui, |ui| {
            ui.set_width((inner_w - 24.0).max(200.0));
            ui.spacing_mut().item_spacing.y = 8.0;

            ui.horizontal(|ui| {
                let sw = (ui.available_width() - 104.0).max(120.0);
                ui.add(
                    TextEdit::singleline(&mut state.playlist_filter)
                        .hint_text("Cari video...")
                        .desired_width(sw),
                );
                let all_sel = state.selected_playlist_ids.len() == playlist.available_count
                    && playlist.available_count > 0;
                let lbl = if all_sel { "Batal" } else { "Semua" };
                if android_dl_choice_chip(
                    ui,
                    lbl,
                    all_sel,
                    tonal_bg,
                    chip_active_bg,
                    chip_active_border,
                    text_primary,
                    text_secondary,
                )
                .clicked()
                {
                    if all_sel {
                        state.selected_playlist_ids.clear();
                    } else {
                        state.selected_playlist_ids = playlist
                            .entries
                            .iter()
                            .filter(|e| e.is_available)
                            .map(|e| e.id.clone())
                            .collect();
                    }
                }
            });

            let needle = state.playlist_filter.trim().to_lowercase();
            let mut shown = 0usize;
            for entry in &playlist.entries {
                if !needle.is_empty() && !entry.title.to_lowercase().contains(&needle) {
                    continue;
                }
                if shown > 0 {
                    let (drect, _) =
                        ui.allocate_exact_size(vec2(ui.available_width(), 1.0), Sense::hover());
                    ui.painter()
                        .rect_filled(drect, CornerRadius::ZERO, divider_col);
                }
                shown += 1;
                let mut checked = state.selected_playlist_ids.contains(&entry.id);
                ui.horizontal(|ui| {
                    let cb = ui.add_enabled(
                        entry.is_available,
                        egui::Checkbox::without_text(&mut checked),
                    );
                    if cb.changed() {
                        if checked {
                            state.selected_playlist_ids.insert(entry.id.clone());
                        } else {
                            state.selected_playlist_ids.remove(&entry.id);
                        }
                    }
                    let col = if entry.is_available {
                        text_primary
                    } else {
                        text_secondary
                    };
                    ui.add(
                        egui::Label::new(
                            RichText::new(format!("{}. {}", entry.index, entry.title))
                                .size(13.0)
                                .color(col),
                        )
                        .truncate(),
                    );
                });
            }
        });

    Frame::NONE
        .fill(group_bg)
        .corner_radius(CornerRadius::same(16))
        .inner_margin(Margin::symmetric(12, 10))
        .show(ui, |ui| {
            ui.set_width((inner_w - 24.0).max(200.0));
            ui.spacing_mut().item_spacing.y = 10.0;

            ui.label(
                RichText::new("Kualitas")
                    .size(12.0)
                    .strong()
                    .color(text_secondary),
            );
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = vec2(6.0, 6.0);
                for opt in MultiPresetKey::ALL {
                    if android_dl_choice_chip(
                        ui,
                        opt.short_label(),
                        state.multi_preset == opt,
                        tonal_bg,
                        chip_active_bg,
                        chip_active_border,
                        text_primary,
                        text_secondary,
                    )
                    .clicked()
                    {
                        state.multi_preset = opt;
                    }
                }
            });

            let (drect, _) =
                ui.allocate_exact_size(vec2(ui.available_width(), 1.0), Sense::hover());
            ui.painter()
                .rect_filled(drect, CornerRadius::ZERO, divider_col);

            ui.horizontal(|ui| {
                ui.label(RichText::new("Paralel").size(14.0).color(text_primary));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.allocate_ui_with_layout(
                        vec2(112.0, 34.0),
                        Layout::left_to_right(Align::Center),
                        |ui| {
                            ui.spacing_mut().item_spacing.x = 0.0;
                            let (mr, mresp) =
                                ui.allocate_exact_size(vec2(34.0, 34.0), Sense::click());
                            ui.painter().circle_filled(
                                mr.center(),
                                15.0,
                                if mresp.is_pointer_button_down_on() {
                                    tonal_pressed
                                } else {
                                    tonal_bg
                                },
                            );
                            ui.painter().text(
                                mr.center(),
                                Align2::CENTER_CENTER,
                                "−",
                                FontId::proportional(16.0),
                                text_primary,
                            );
                            if mresp.clicked() && state.playlist_concurrency > 1 {
                                state.playlist_concurrency -= 1;
                            }

                            let (vr, _) = ui.allocate_exact_size(vec2(44.0, 34.0), Sense::hover());
                            ui.painter().text(
                                vr.center(),
                                Align2::CENTER_CENTER,
                                format!("{}", state.playlist_concurrency),
                                FontId::proportional(14.5),
                                text_primary,
                            );

                            let (pr, presp) =
                                ui.allocate_exact_size(vec2(34.0, 34.0), Sense::click());
                            ui.painter().circle_filled(
                                pr.center(),
                                15.0,
                                if presp.is_pointer_button_down_on() {
                                    tonal_pressed
                                } else {
                                    tonal_bg
                                },
                            );
                            ui.painter().text(
                                pr.center(),
                                Align2::CENTER_CENTER,
                                "+",
                                FontId::proportional(16.0),
                                text_primary,
                            );
                            if presp.clicked() && state.playlist_concurrency < 6 {
                                state.playlist_concurrency += 1;
                            }
                        },
                    );
                });
            });
        });
}

#[cfg(target_os = "android")]
#[allow(clippy::too_many_arguments)]
fn paint_android_photo_multi_row(
    ui: &mut Ui,
    width: f32,
    checked: bool,
    primary_text: &str,
    right_tag: Option<&str>,
    selected_bg: Color32,
    accent: Color32,
    text_primary: Color32,
    text_secondary: Color32,
) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(vec2(width, 44.0), Sense::click());
    if ui.is_rect_visible(rect) {
        if checked {
            ui.painter()
                .rect_filled(rect, CornerRadius::same(11), selected_bg);
            ui.painter().rect_stroke(
                rect,
                CornerRadius::same(11),
                Stroke::new(1.0_f32, accent.gamma_multiply(0.55)),
                StrokeKind::Inside,
            );
        } else if resp.is_pointer_button_down_on() {
            ui.painter().rect_filled(
                rect,
                CornerRadius::same(11),
                Color32::from_rgb(0x25, 0x2A, 0x35),
            );
        }

        // Kotak centang modern (18x18 dp, sudut membulat 5 dp)
        let box_rect =
            Rect::from_center_size(pos2(rect.left() + 20.0, rect.center().y), vec2(18.0, 18.0));
        if checked {
            ui.painter()
                .rect_filled(box_rect, CornerRadius::same(5), accent);
            let check_rect = Rect::from_center_size(box_rect.center(), vec2(12.0, 12.0));
            paint_icon(
                ui.painter(),
                check_rect,
                IconKind::Check,
                Color32::from_rgb(0x06, 0x13, 0x17),
            );
        } else {
            ui.painter().rect_stroke(
                box_rect,
                CornerRadius::same(5),
                Stroke::new(1.5_f32, Color32::from_rgb(0x5E, 0x68, 0x7C)),
                StrokeKind::Inside,
            );
        }

        let fg = if checked { accent } else { text_primary };
        let text_right = if right_tag.is_some() {
            rect.right() - 72.0
        } else {
            rect.right() - 12.0
        };
        let clip = Rect::from_min_max(
            pos2(rect.left() + 38.0, rect.top()),
            pos2(text_right.max(rect.left() + 80.0), rect.bottom()),
        );
        ui.painter().with_clip_rect(clip).text(
            pos2(rect.left() + 40.0, rect.center().y),
            Align2::LEFT_CENTER,
            primary_text,
            FontId::proportional(14.0),
            fg,
        );
        if let Some(tag) = right_tag {
            ui.painter().text(
                pos2(rect.right() - 12.0, rect.center().y),
                Align2::RIGHT_CENTER,
                tag,
                FontId::proportional(12.0),
                if checked { accent } else { text_secondary },
            );
        }
    }
    resp
}

#[cfg(target_os = "android")]
#[allow(clippy::too_many_arguments)]
fn paint_android_format_row(
    ui: &mut Ui,
    width: f32,
    selected: bool,
    primary_text: &str,
    right_tag: Option<&str>,
    selected_bg: Color32,
    accent: Color32,
    text_primary: Color32,
    text_secondary: Color32,
) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(vec2(width, 44.0), Sense::click());
    if ui.is_rect_visible(rect) {
        if selected {
            ui.painter()
                .rect_filled(rect, CornerRadius::same(11), selected_bg);
            ui.painter().rect_stroke(
                rect,
                CornerRadius::same(11),
                Stroke::new(1.0_f32, accent.gamma_multiply(0.55)),
                StrokeKind::Inside,
            );
            let check_rect =
                Rect::from_center_size(pos2(rect.left() + 18.0, rect.center().y), vec2(14.0, 14.0));
            paint_icon(ui.painter(), check_rect, IconKind::Check, accent);
        } else if resp.is_pointer_button_down_on() {
            ui.painter().rect_filled(
                rect,
                CornerRadius::same(11),
                Color32::from_rgb(0x25, 0x2A, 0x35),
            );
        }

        let fg = if selected { accent } else { text_primary };
        let text_right = if right_tag.is_some() {
            rect.right() - 88.0
        } else {
            rect.right() - 12.0
        };
        let clip = Rect::from_min_max(
            pos2(rect.left() + 34.0, rect.top()),
            pos2(text_right.max(rect.left() + 80.0), rect.bottom()),
        );
        ui.painter().with_clip_rect(clip).text(
            pos2(rect.left() + 36.0, rect.center().y),
            Align2::LEFT_CENTER,
            primary_text,
            FontId::proportional(14.0),
            fg,
        );
        if let Some(tag) = right_tag {
            ui.painter().text(
                pos2(rect.right() - 12.0, rect.center().y),
                Align2::RIGHT_CENTER,
                tag,
                FontId::proportional(12.0),
                if selected { accent } else { text_secondary },
            );
        }
    }
    resp
}

#[cfg(target_os = "android")]
#[allow(clippy::too_many_arguments)]
fn android_dl_choice_chip(
    ui: &mut Ui,
    label: &str,
    active: bool,
    tonal_bg: Color32,
    active_bg: Color32,
    active_border: Color32,
    text_primary: Color32,
    text_secondary: Color32,
) -> egui::Response {
    let fg = if active { text_primary } else { text_secondary };
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_string(), FontId::proportional(13.0), fg);
    let (rect, resp) = ui.allocate_exact_size(vec2(galley.size().x + 24.0, 34.0), Sense::click());
    if ui.is_rect_visible(rect) {
        ui.painter().rect_filled(
            rect,
            CornerRadius::same(11),
            if active { active_bg } else { tonal_bg },
        );
        if active {
            ui.painter().rect_stroke(
                rect,
                CornerRadius::same(11),
                Stroke::new(1.2_f32, active_border),
                StrokeKind::Inside,
            );
        }
        ui.painter().text(
            rect.center(),
            Align2::CENTER_CENTER,
            label,
            FontId::proportional(13.0),
            fg,
        );
    }
    resp
}

/// Merender modal pemilihan kualitas terstruktur bergaya bersih (Video · Audio · Subtitle).
#[cfg(not(target_os = "android"))]
pub fn show_download_options_modal(
    ctx: &Context,
    palette: &SimpanPalette,
    state: &mut DownloadOptionsState,
    thumbnails: &mut ThumbnailCache,
    proxy_url: Option<&str>,
    runtime: &tokio::runtime::Handle,
) -> DownloadOptionsAction {
    if !state.open || (state.media.is_none() && state.playlist.is_none()) {
        return DownloadOptionsAction::None;
    }

    let mut action = DownloadOptionsAction::None;

    let frame = modal_frame(palette)
        .corner_radius(CornerRadius::same(if cfg!(target_os = "android") {
            20
        } else {
            12
        }))
        .inner_margin(Margin::ZERO);

    let modal_resp = Modal::new(Id::new("simpan_download_options_modal"))
        .backdrop_color(palette.backdrop)
        .frame(frame)
        .show(ctx, |ui| {
            let max_w = if cfg!(target_os = "android") {
                (ctx.content_rect().width() - 32.0).clamp(292.0, 440.0)
            } else {
                (ctx.content_rect().width() - 24.0).clamp(300.0, 620.0)
            };
            ui.set_width(max_w);
            ui.spacing_mut().item_spacing = vec2(0.0, 0.0);

            let is_playlist_mode = state.playlist.is_some();
            let is_carousel_mode = !is_playlist_mode && state.carousel_items.len() > 1;

            // 1. Header media (thumbnail kiri + kreator/judul + pil durasi & TONTON + tombol tutup bundar)
            Frame::NONE
                .inner_margin(Margin {
                    left: 18,
                    right: 16,
                    top: 16,
                    bottom: 14,
                })
                .show(ui, |ui| {
                    ui.set_width(max_w - 34.0);
                    show_clean_media_header(
                        ui,
                        palette,
                        state,
                        is_playlist_mode,
                        thumbnails,
                        proxy_url,
                        runtime,
                        &mut action,
                    );
                });

            paint_full_divider(ui, max_w, palette.border);

            if is_playlist_mode {
                Frame::NONE
                    .inner_margin(Margin::symmetric(18, 14))
                    .show(ui, |ui| {
                        ui.set_width(max_w - 36.0);
                        ui.spacing_mut().item_spacing = vec2(8.0, 8.0);
                        show_playlist_picker(ui, palette, state, &mut action);
                    });
            } else if is_carousel_mode {
                Frame::NONE
                    .inner_margin(Margin::symmetric(18, 14))
                    .show(ui, |ui| {
                        ui.set_width(max_w - 36.0);
                        ui.spacing_mut().item_spacing = vec2(8.0, 8.0);
                        show_carousel_picker(ui, palette, state, &mut action);
                    });
            } else {
                show_single_media_structured_view(ui, max_w, palette, state, &mut action);
            }
        });

    if modal_resp.should_close() && matches!(action, DownloadOptionsAction::None) {
        action = DownloadOptionsAction::Close;
    }

    action
}

#[cfg(not(target_os = "android"))]
fn paint_full_divider(ui: &mut Ui, width: f32, color: egui::Color32) {
    let (rect, _) = ui.allocate_exact_size(vec2(width, 1.0), Sense::hover());
    ui.painter().line_segment(
        [
            pos2(rect.left(), rect.center().y),
            pos2(rect.right(), rect.center().y),
        ],
        Stroke::new(1.0_f32, color),
    );
}

#[cfg(not(target_os = "android"))]
#[allow(clippy::too_many_arguments)]
fn show_clean_media_header(
    ui: &mut Ui,
    palette: &SimpanPalette,
    state: &mut DownloadOptionsState,
    is_playlist_mode: bool,
    thumbnails: &mut ThumbnailCache,
    proxy_url: Option<&str>,
    runtime: &tokio::runtime::Handle,
    action: &mut DownloadOptionsAction,
) {
    ui.horizontal_top(|ui| {
        let compact_modal = ui.available_width() < 420.0;
        ui.spacing_mut().item_spacing.x = if compact_modal { 10.0 } else { 14.0 };

        // Thumbnail 16:9 proporsional di sisi kiri (responsif pada ponsel, tetap 166×96 di desktop)
        let (thumb_w, thumb_h) = if compact_modal {
            (108.0_f32, 62.0_f32)
        } else {
            (166.0_f32, 96.0_f32)
        };
        let (thumb_rect, _) = ui.allocate_exact_size(vec2(thumb_w, thumb_h), Sense::hover());
        ui.painter()
            .rect_filled(thumb_rect, CornerRadius::same(6), palette.surface_subtle);

        let thumb_url = state
            .media
            .as_ref()
            .and_then(|m| m.thumbnail_url.as_deref())
            .or_else(|| {
                state
                    .playlist
                    .as_ref()
                    .and_then(|pl| pl.entries.iter().find_map(|e| e.thumbnail_url.as_deref()))
            });

        if let Some(handle) =
            thumb_url.and_then(|url| thumbnails.get_or_request(url, proxy_url, runtime, ui.ctx()))
        {
            let uv = cover_uv_rect(handle.size(), thumb_w, thumb_h);
            ui.painter().add(egui::Shape::Rect(
                RectShape::filled(thumb_rect, CornerRadius::same(6), egui::Color32::WHITE)
                    .with_texture(handle.id(), uv),
            ));
        } else {
            paint_icon(
                ui.painter(),
                Rect::from_center_size(thumb_rect.center(), vec2(26.0, 26.0)),
                IconKind::Film,
                palette.text_muted,
            );
        }
        ui.painter().rect_stroke(
            thumb_rect,
            CornerRadius::same(6),
            Stroke::new(1.0_f32, palette.border),
            StrokeKind::Inside,
        );

        // Kolom kanan: Kreator/Platform + Judul + tombol tutup bundar + baris pil durasi & TONTON
        let right_w = ui.available_width().max(180.0);
        ui.vertical(|ui| {
            ui.set_width(right_w);
            ui.spacing_mut().item_spacing = vec2(6.0, 6.0);

            // Baris atas: Kreator/Platform di kiri + tombol tutup bundar kanan atas
            ui.horizontal(|ui| {
                let meta_w = (right_w - 34.0).max(120.0);
                ui.allocate_ui_with_layout(
                    vec2(meta_w, 22.0),
                    Layout::left_to_right(Align::Center),
                    |ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        let platform = state
                            .media
                            .as_ref()
                            .map(|m| m.platform)
                            .or_else(|| state.parsed_url.as_ref().map(|p| p.platform))
                            .unwrap_or(Platform::YouTube);
                        let (dot_r, _) = ui.allocate_exact_size(vec2(8.0, 12.0), Sense::hover());
                        ui.painter().circle_filled(
                            dot_r.center(),
                            4.0,
                            palette.platform_color(platform),
                        );

                        let author_line = if let Some(pl) = &state.playlist {
                            pl.uploader
                                .clone()
                                .unwrap_or_else(|| format!("Playlist {}", platform.display_name()))
                        } else if let Some(media) = &state.media {
                            match media.uploader.as_deref() {
                                Some(up) => format!("{up} · {}", platform.display_name()),
                                None => platform.display_name().to_string(),
                            }
                        } else {
                            platform.display_name().to_string()
                        };

                        ui.add(
                            egui::Label::new(
                                RichText::new(author_line)
                                    .size(12.0)
                                    .color(palette.text_muted),
                            )
                            .truncate(),
                        );
                    },
                );

                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if close_circle_button(ui, palette, 26.0, "Tutup (Esc)").clicked() {
                        *action = DownloadOptionsAction::Close;
                    }
                });
            });

            // Judul tebal
            let title = if let Some(pl) = &state.playlist {
                pl.title.as_str()
            } else if let Some(media) = &state.media {
                media.title.as_str()
            } else {
                "Media"
            };
            ui.add(
                egui::Label::new(
                    RichText::new(title)
                        .size(14.5)
                        .strong()
                        .color(palette.text_primary),
                )
                .wrap(),
            )
            .on_hover_text(title);

            // Baris pil ringkas: Durasi (`00:34`), tombol `TONTON`, dan `PLAYLIST` bila ada
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = vec2(8.0, 4.0);

                if let Some(pl) = &state.playlist {
                    info_chip(
                        ui,
                        palette,
                        IconKind::Film,
                        &format!("{} / {} video", pl.available_count, pl.total_count),
                    );
                } else if let Some(media) = &state.media {
                    if let Some(dur) = format_duration(media.duration_seconds) {
                        info_chip(ui, palette, IconKind::Clock, &dur);
                    }

                    if clickable_chip(
                        ui,
                        palette,
                        IconKind::WatchScreen,
                        "TONTON",
                        "Buka tautan video di browser",
                    )
                    .clicked()
                    {
                        *action = DownloadOptionsAction::WatchInBrowser(media.url.clone());
                    }
                }

                let can_load_playlist = !is_playlist_mode
                    && state
                        .parsed_url
                        .as_ref()
                        .is_some_and(|p| p.platform == Platform::YouTube && p.has_playlist);

                if can_load_playlist {
                    let lbl = if state.is_loading_playlist {
                        "Memuat..."
                    } else {
                        "PLAYLIST"
                    };
                    if !state.is_loading_playlist
                        && clickable_chip(
                            ui,
                            palette,
                            IconKind::BatchList,
                            lbl,
                            "Muat seluruh video di playlist ini",
                        )
                        .clicked()
                    {
                        *action = DownloadOptionsAction::LoadFullPlaylist;
                    }
                }
            });
        });
    });
}

#[cfg(not(target_os = "android"))]
fn info_chip(ui: &mut Ui, palette: &SimpanPalette, icon: IconKind, label: &str) {
    Frame::NONE
        .fill(palette.surface_subtle)
        .stroke(Stroke::new(1.0_f32, palette.border))
        .corner_radius(CornerRadius::same(6))
        .inner_margin(Margin::symmetric(8, 4))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 5.0;
                let (r, _) = ui.allocate_exact_size(vec2(13.0, 13.0), Sense::hover());
                paint_icon(ui.painter(), r, icon, palette.text_secondary);
                ui.label(
                    RichText::new(label)
                        .size(12.0)
                        .strong()
                        .color(palette.text_primary),
                );
            });
        });
}

#[cfg(not(target_os = "android"))]
fn clickable_chip(
    ui: &mut Ui,
    palette: &SimpanPalette,
    icon: IconKind,
    label: &str,
    tooltip: &str,
) -> egui::Response {
    let resp = Frame::NONE
        .fill(palette.surface_subtle)
        .stroke(Stroke::new(1.0_f32, palette.border))
        .corner_radius(CornerRadius::same(6))
        .inner_margin(Margin::symmetric(9, 4))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 5.0;
                let (r, _) = ui.allocate_exact_size(vec2(13.0, 13.0), Sense::hover());
                paint_icon(ui.painter(), r, icon, palette.text_secondary);
                ui.label(
                    RichText::new(label)
                        .size(11.5)
                        .strong()
                        .color(palette.text_primary),
                );
            });
        })
        .response
        .interact(Sense::click())
        .on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_text(tooltip);

    if resp.hovered() {
        ui.painter().rect_stroke(
            resp.rect,
            CornerRadius::same(6),
            Stroke::new(1.0_f32, palette.accent),
            StrokeKind::Inside,
        );
    }

    resp
}

#[cfg(not(target_os = "android"))]
fn show_single_media_structured_view(
    ui: &mut Ui,
    max_w: f32,
    palette: &SimpanPalette,
    state: &mut DownloadOptionsState,
    action: &mut DownloadOptionsAction,
) {
    // Navigasi keyboard halus (ArrowUp / ArrowDown / Enter) saat kotak pencarian tidak fokus
    let no_text_focus = !ui.ctx().wants_keyboard_input();
    if no_text_focus {
        let keys = state.visible_keys();
        if !keys.is_empty() {
            if ui.input(|i| i.key_pressed(Key::ArrowDown)) {
                let next_idx = state
                    .selected
                    .and_then(|s| keys.iter().position(|&k| k == s))
                    .map(|idx| (idx + 1) % keys.len())
                    .unwrap_or(0);
                state.selected = Some(keys[next_idx]);
            } else if ui.input(|i| i.key_pressed(Key::ArrowUp)) {
                let prev_idx = state
                    .selected
                    .and_then(|s| keys.iter().position(|&k| k == s))
                    .map(|idx| if idx == 0 { keys.len() - 1 } else { idx - 1 })
                    .unwrap_or(0);
                state.selected = Some(keys[prev_idx]);
            } else if ui.input(|i| i.key_pressed(Key::Enter)) {
                if let Some(choice) = state.selected.and_then(|k| state.build_choice_for_key(k)) {
                    *action = DownloadOptionsAction::SelectSingle(Box::new(choice));
                    return;
                }
            }
        }
    }

    let inner_w = max_w - 36.0;

    Frame::NONE
        .inner_margin(Margin {
            left: 18,
            right: 18,
            top: 14,
            bottom: 14,
        })
        .show(ui, |ui| {
            ui.set_width(inner_w);
            ui.spacing_mut().item_spacing = vec2(0.0, 10.0);

            // 2. Bar ringkasan pilihan aktif + tombol primer SIMPAN (persis gaya YTDown)
            let (summary_icon, summary_text, summary_tag) = state.summary_for_selected();
            let btn_w = 114.0;
            let bar_h = 38.0;
            let summary_w = (inner_w - btn_w - 10.0).max(200.0);

            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 10.0;

                let (sum_rect, _) = ui.allocate_exact_size(vec2(summary_w, bar_h), Sense::hover());
                let box_bg = if palette.mode == crate::ui::theme::ThemeMode::Dark {
                    palette.bg_canvas
                } else {
                    palette.surface_subtle
                };
                ui.painter()
                    .rect_filled(sum_rect, CornerRadius::same(8), box_bg);
                ui.painter().rect_stroke(
                    sum_rect,
                    CornerRadius::same(8),
                    Stroke::new(1.0_f32, palette.border_input),
                    StrokeKind::Inside,
                );

                let icon_rect = Rect::from_center_size(
                    pos2(sum_rect.left() + 20.0, sum_rect.center().y),
                    vec2(15.0, 15.0),
                );
                paint_icon(ui.painter(), icon_rect, summary_icon, palette.accent);

                let text_right_limit = if summary_tag.is_some() {
                    sum_rect.right() - 88.0
                } else {
                    sum_rect.right() - 12.0
                };
                let text_clip = Rect::from_min_max(
                    pos2(sum_rect.left() + 34.0, sum_rect.top()),
                    pos2(text_right_limit.max(sum_rect.left() + 80.0), sum_rect.bottom()),
                );
                ui.painter().with_clip_rect(text_clip).text(
                    pos2(sum_rect.left() + 36.0, sum_rect.center().y),
                    Align2::LEFT_CENTER,
                    &summary_text,
                    FontId::proportional(13.5),
                    palette.text_primary,
                );

                if let Some(tag) = summary_tag {
                    ui.painter().text(
                        pos2(sum_rect.right() - 12.0, sum_rect.center().y),
                        Align2::RIGHT_CENTER,
                        tag,
                        FontId::proportional(11.5),
                        palette.text_muted,
                    );
                }

                let can_download = state.selected.is_some();
                if primary_action_button(
                    ui,
                    palette,
                    IconKind::DownloadTray,
                    "SIMPAN",
                    btn_w,
                    bar_h,
                    can_download,
                    None,
                )
                .clicked()
                {
                    if let Some(choice) = state.selected.and_then(|k| state.build_choice_for_key(k))
                    {
                        *action = DownloadOptionsAction::SelectSingle(Box::new(choice));
                    }
                }
            });

            // 3. Kotak daftar terstruktur: Video · Audio · Subtitle
            let list_bg = if palette.mode == crate::ui::theme::ThemeMode::Dark {
                palette.bg_canvas
            } else {
                palette.surface_subtle
            };

            let scroll_max_h = (ui.ctx().content_rect().height() - 295.0).clamp(260.0, 410.0);
            let extra_sub_rows = if state.show_extra_subtitles {
                state.catalog.extra_subtitles.len().min(6) + 2
            } else {
                usize::from(!state.catalog.extra_subtitles.is_empty())
            };
            let total_rows = state.catalog.videos.len()
                + state.catalog.audios.len()
                + state.catalog.primary_subtitles.len()
                + extra_sub_rows;
            let section_count = usize::from(!state.catalog.videos.is_empty())
                + usize::from(!state.catalog.audios.is_empty())
                + usize::from(
                    !state.catalog.primary_subtitles.is_empty()
                        || !state.catalog.extra_subtitles.is_empty(),
                );
            let desired_h = ((total_rows as f32 * 37.0) + (section_count as f32 * 30.0) + 18.0)
                .clamp(120.0, scroll_max_h);

            Frame::NONE
                .fill(list_bg)
                .stroke(Stroke::new(1.0_f32, palette.border))
                .corner_radius(CornerRadius::same(9))
                .inner_margin(Margin::symmetric(8, 8))
                .show(ui, |ui| {
                    let list_inner_w = (inner_w - 18.0).max(200.0);
                    ui.set_width(list_inner_w);

                    ScrollArea::vertical()
                        .id_salt("simpan_structured_quality_scroll")
                        .min_scrolled_height(desired_h)
                        .max_height(scroll_max_h)
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            let row_w = (ui.available_width() - 4.0).max(180.0);
                            ui.spacing_mut().item_spacing = vec2(0.0, 2.0);

                            let mut rendered_any_section = false;
                            let mut trigger_download: Option<SelectedOptionKey> = None;

                            // --- BAGIAN 1: VIDEO ---
                            if !state.catalog.videos.is_empty() {
                                rendered_any_section = true;
                                paint_section_header(ui, palette, "Video");

                                for idx in 0..state.catalog.videos.len() {
                                    let key = SelectedOptionKey::Video(idx);
                                    let is_selected = state.selected == Some(key);
                                    let opt = &state.catalog.videos[idx];
                                    let main_text = format_video_row_text(
                                        &opt.resolution_label,
                                        &opt.container_label,
                                        opt.estimated_filesize_bytes,
                                    );

                                    let mut tip_parts = Vec::new();
                                    if let Some(dim) = &opt.dimensions {
                                        tip_parts.push(dim.clone());
                                    }
                                    if let Some(codec) = &opt.codec_hint {
                                        tip_parts.push(codec.clone());
                                    }
                                    tip_parts.push("Klik 2× untuk langsung unduh".to_string());
                                    let tooltip = tip_parts.join(" · ");

                                    let resp = paint_structured_row(
                                        ui,
                                        palette,
                                        row_w,
                                        is_selected,
                                        &main_text,
                                        opt.quality_tag.as_deref(),
                                        Some(&tooltip),
                                    );
                                    if resp.double_clicked() {
                                        state.selected = Some(key);
                                        trigger_download = Some(key);
                                    } else if resp.clicked() {
                                        state.selected = Some(key);
                                    }
                                }
                            }

                            // --- BAGIAN 2: AUDIO ---
                            if !state.catalog.audios.is_empty() {
                                if rendered_any_section {
                                    paint_section_divider(ui, row_w, palette.border);
                                }
                                rendered_any_section = true;
                                paint_section_header(ui, palette, "Audio");

                                for idx in 0..state.catalog.audios.len() {
                                    let key = SelectedOptionKey::Audio(idx);
                                    let is_selected = state.selected == Some(key);
                                    let opt = &state.catalog.audios[idx];
                                    let main_text = format_audio_row_text(
                                        &opt.format_label,
                                        &opt.bitrate_label,
                                        opt.estimated_filesize_bytes,
                                    );
                                    let tooltip = if opt.preset == DownloadQualityPreset::AudioMp3 {
                                        "Ekstraksi audio MP3 VBR terbaik via FFmpeg · Klik 2× untuk langsung unduh"
                                    } else {
                                        "Audio M4A (AAC) asli kualitas tinggi · Klik 2× untuk langsung unduh"
                                    };

                                    let resp = paint_structured_row(
                                        ui,
                                        palette,
                                        row_w,
                                        is_selected,
                                        &main_text,
                                        opt.quality_tag.as_deref(),
                                        Some(tooltip),
                                    );
                                    if resp.double_clicked() {
                                        state.selected = Some(key);
                                        trigger_download = Some(key);
                                    } else if resp.clicked() {
                                        state.selected = Some(key);
                                    }
                                }
                            }

                            // --- BAGIAN 3: SUBTITLE ---
                            let has_subs = !state.catalog.primary_subtitles.is_empty()
                                || !state.catalog.extra_subtitles.is_empty();
                            if has_subs {
                                if rendered_any_section {
                                    paint_section_divider(ui, row_w, palette.border);
                                }
                                paint_section_header(ui, palette, "Subtitle");

                                for idx in 0..state.catalog.primary_subtitles.len() {
                                    let key = SelectedOptionKey::PrimarySubtitle(idx);
                                    let is_selected = state.selected == Some(key);
                                    let sub = &state.catalog.primary_subtitles[idx];
                                    let main_text = format!("{}  ·  SRT", sub.label);
                                    let tag = if sub.is_auto_generated {
                                        "Otomatis"
                                    } else {
                                        "Manual"
                                    };
                                    let tooltip = format!(
                                        "Unduh berkas subtitle .SRT ({}) · Klik 2× untuk langsung unduh",
                                        sub.lang
                                    );

                                    let resp = paint_structured_row(
                                        ui,
                                        palette,
                                        row_w,
                                        is_selected,
                                        &main_text,
                                        Some(tag),
                                        Some(&tooltip),
                                    );
                                    if resp.double_clicked() {
                                        state.selected = Some(key);
                                        trigger_download = Some(key);
                                    } else if resp.clicked() {
                                        state.selected = Some(key);
                                    }
                                }

                                if !state.catalog.extra_subtitles.is_empty() {
                                    let extra_count = state.catalog.extra_subtitles.len();
                                    let toggle_text = if state.show_extra_subtitles {
                                        "− Sembunyikan bahasa lainnya".to_string()
                                    } else {
                                        format!("+ Tampilkan {extra_count} bahasa lainnya")
                                    };

                                    let (trect, tresp) = ui.allocate_exact_size(
                                        vec2(row_w, 30.0),
                                        Sense::click(),
                                    );
                                    if ui.is_rect_visible(trect) {
                                        if tresp.hovered() {
                                            ui.painter().rect_filled(
                                                trect,
                                                CornerRadius::same(6),
                                                palette.surface_hover.gamma_multiply(0.55),
                                            );
                                        }
                                        ui.painter().text(
                                            pos2(trect.left() + 30.0, trect.center().y),
                                            Align2::LEFT_CENTER,
                                            &toggle_text,
                                            FontId::proportional(12.0),
                                            palette.accent,
                                        );
                                    }
                                    if tresp
                                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                                        .clicked()
                                    {
                                        state.show_extra_subtitles = !state.show_extra_subtitles;
                                        if !state.show_extra_subtitles {
                                            state.subtitle_filter.clear();
                                        }
                                    }

                                    if state.show_extra_subtitles {
                                        ui.add_space(4.0);
                                        ui.horizontal(|ui| {
                                            ui.add_space(28.0);
                                            ui.add(
                                                TextEdit::singleline(&mut state.subtitle_filter)
                                                    .hint_text("Cari bahasa subtitle...")
                                                    .desired_width((row_w - 40.0).max(140.0)),
                                            );
                                        });
                                        ui.add_space(4.0);

                                        let needle =
                                            state.subtitle_filter.trim().to_ascii_lowercase();
                                        for idx in 0..state.catalog.extra_subtitles.len() {
                                            let sub = &state.catalog.extra_subtitles[idx];
                                            if !needle.is_empty()
                                                && !sub
                                                    .label
                                                    .to_ascii_lowercase()
                                                    .contains(&needle)
                                                && !sub
                                                    .lang
                                                    .to_ascii_lowercase()
                                                    .contains(&needle)
                                            {
                                                continue;
                                            }
                                            let key = SelectedOptionKey::ExtraSubtitle(idx);
                                            let is_selected = state.selected == Some(key);
                                            let main_text = format!("{}  ·  SRT", sub.label);
                                            let tag = if sub.is_auto_generated {
                                                "Otomatis"
                                            } else {
                                                "Manual"
                                            };
                                            let resp = paint_structured_row(
                                                ui,
                                                palette,
                                                row_w,
                                                is_selected,
                                                &main_text,
                                                Some(tag),
                                                None,
                                            );
                                            if resp.double_clicked() {
                                                state.selected = Some(key);
                                                trigger_download = Some(key);
                                            } else if resp.clicked() {
                                                state.selected = Some(key);
                                            }
                                        }
                                    }
                                }
                            }

                            if let Some(key) = trigger_download {
                                if let Some(choice) = state.build_choice_for_key(key) {
                                    *action = DownloadOptionsAction::SelectSingle(Box::new(choice));
                                }
                            }
                        });
                });

            // 4. Baris bawah ringkas: opsi sertakan subtitle di video (hanya jika Video terpilih & ada subtitle) + petunjuk singkat
            let video_selected = matches!(state.selected, Some(SelectedOptionKey::Video(_)));
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;

                if video_selected {
                    if let Some(media) = &state.media {
                        if !media.subtitles.is_empty() {
                            ui.label(
                                RichText::new("Subtitle video:")
                                    .size(12.0)
                                    .color(palette.text_muted),
                            );
                            ComboBox::from_id_salt("dl_opt_sub_mode_structured")
                                .selected_text(match state.subtitle_mode {
                                    SubtitleDownloadMode::None => "Tidak",
                                    SubtitleDownloadMode::SrtFile => "Simpan .SRT",
                                    SubtitleDownloadMode::Embed => "Tanam di video",
                                })
                                .width(114.0)
                                .show_ui(ui, |ui| {
                                    for mode in [
                                        SubtitleDownloadMode::None,
                                        SubtitleDownloadMode::SrtFile,
                                        SubtitleDownloadMode::Embed,
                                    ] {
                                        ui.selectable_value(
                                            &mut state.subtitle_mode,
                                            mode,
                                            format_subtitle_mode_label(mode),
                                        );
                                    }
                                });

                            if state.subtitle_mode != SubtitleDownloadMode::None {
                                let selected_lang_lbl = media
                                    .subtitles
                                    .iter()
                                    .find(|s| s.lang == state.subtitle_lang)
                                    .map(|s| s.lang.clone())
                                    .unwrap_or_else(|| state.subtitle_lang.clone());
                                ComboBox::from_id_salt("dl_opt_sub_lang_structured")
                                    .selected_text(selected_lang_lbl)
                                    .width(68.0)
                                    .show_ui(ui, |ui| {
                                        for sub in media.subtitles.iter().take(40) {
                                            let lbl = format!(
                                                "{} ({}){}",
                                                sub.label,
                                                sub.lang,
                                                if sub.is_auto_generated {
                                                    " · Auto"
                                                } else {
                                                    ""
                                                }
                                            );
                                            ui.selectable_value(
                                                &mut state.subtitle_lang,
                                                sub.lang.clone(),
                                                lbl,
                                            );
                                        }
                                    });
                            }
                        }
                    }
                }

                #[cfg(not(target_os = "android"))]
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.label(
                        RichText::new("Klik 2× atau Enter untuk unduh")
                            .size(11.5)
                            .color(palette.text_muted),
                    );
                });
            });
        });
}

#[cfg(not(target_os = "android"))]
fn paint_section_header(ui: &mut Ui, palette: &SimpanPalette, title: &str) {
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 24.0), Sense::hover());
    if ui.is_rect_visible(rect) {
        ui.painter().text(
            pos2(rect.left() + 10.0, rect.center().y + 1.0),
            Align2::LEFT_CENTER,
            title,
            FontId::proportional(11.5),
            palette.text_muted,
        );
    }
}

#[cfg(not(target_os = "android"))]
fn paint_section_divider(ui: &mut Ui, width: f32, color: egui::Color32) {
    let (rect, _) = ui.allocate_exact_size(vec2(width, 11.0), Sense::hover());
    if ui.is_rect_visible(rect) {
        ui.painter().line_segment(
            [
                pos2(rect.left() + 8.0, rect.center().y),
                pos2(rect.right() - 8.0, rect.center().y),
            ],
            Stroke::new(1.0_f32, color.gamma_multiply(0.85)),
        );
    }
}

#[cfg(not(target_os = "android"))]
fn paint_structured_row(
    ui: &mut Ui,
    palette: &SimpanPalette,
    width: f32,
    selected: bool,
    primary_text: &str,
    right_tag: Option<&str>,
    tooltip: Option<&str>,
) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(vec2(width, 35.0), Sense::click());

    if ui.is_rect_visible(rect) {
        if selected {
            ui.painter()
                .rect_filled(rect, CornerRadius::same(7), palette.accent_soft);
        } else if resp.hovered() {
            ui.painter().rect_filled(
                rect,
                CornerRadius::same(7),
                palette.surface_hover.gamma_multiply(0.65),
            );
        }

        // Slot centang di sisi kiri (20px) agar seluruh teks sejajar rapi secara vertikal
        if selected {
            let check_rect =
                Rect::from_center_size(pos2(rect.left() + 17.0, rect.center().y), vec2(13.0, 13.0));
            paint_icon(ui.painter(), check_rect, IconKind::Check, palette.accent);
        }

        let text_color = if selected {
            palette.accent
        } else {
            palette.text_primary
        };

        let text_right_limit = if right_tag.is_some() {
            rect.right() - 96.0
        } else {
            rect.right() - 16.0
        };
        let text_clip = Rect::from_min_max(
            pos2(rect.left() + 30.0, rect.top()),
            pos2(text_right_limit.max(rect.left() + 80.0), rect.bottom()),
        );
        ui.painter().with_clip_rect(text_clip).text(
            pos2(rect.left() + 32.0, rect.center().y),
            Align2::LEFT_CENTER,
            primary_text,
            FontId::proportional(13.5),
            text_color,
        );

        if let Some(tag) = right_tag {
            let tag_color = if selected {
                palette.accent
            } else {
                palette.text_muted
            };
            ui.painter().text(
                pos2(rect.right() - 16.0, rect.center().y),
                Align2::RIGHT_CENTER,
                tag,
                FontId::proportional(11.5),
                tag_color,
            );
        }
    }

    let resp = resp.on_hover_cursor(egui::CursorIcon::PointingHand);
    if let Some(tip) = tooltip {
        resp.on_hover_text(tip)
    } else {
        resp
    }
}

#[cfg(not(target_os = "android"))]
fn show_carousel_picker(
    ui: &mut Ui,
    palette: &SimpanPalette,
    state: &mut DownloadOptionsState,
    action: &mut DownloadOptionsAction,
) {
    let total = state.carousel_items.len();
    let selected_count = state.selected_carousel_indexes.len();

    ui.horizontal(|ui| {
        ui.label(
            RichText::new(format!("{selected_count} dari {total} klip dipilih"))
                .size(12.5)
                .color(palette.text_muted),
        );
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            let toggle_label = if selected_count == total {
                "Batal pilih semua"
            } else {
                "Pilih semua"
            };
            if secondary_button(ui, palette, toggle_label, true).clicked() {
                if selected_count == total {
                    state.selected_carousel_indexes.clear();
                } else {
                    state.selected_carousel_indexes =
                        state.carousel_items.iter().map(|c| c.index).collect();
                }
            }
        });
    });

    ScrollArea::vertical()
        .max_height(260.0)
        .auto_shrink([false, true])
        .show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 5.0;
            for item in &state.carousel_items {
                let mut checked = state.selected_carousel_indexes.contains(&item.index);
                subtle_box_frame(palette)
                    .inner_margin(Margin::symmetric(10, 7))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.horizontal(|ui| {
                            if ui.checkbox(&mut checked, "").changed() {
                                if checked {
                                    state.selected_carousel_indexes.insert(item.index);
                                } else {
                                    state.selected_carousel_indexes.remove(&item.index);
                                }
                            }
                            ui.add(
                                egui::Label::new(
                                    RichText::new(format!("#{} {}", item.index, item.title))
                                        .size(13.0)
                                        .color(palette.text_primary),
                                )
                                .truncate(),
                            );
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if let Some(dur) = format_duration(item.duration_seconds) {
                                    ui.label(
                                        RichText::new(dur).size(11.5).color(palette.text_muted),
                                    );
                                }
                                if let Some(res) = &item.resolution {
                                    ui.label(
                                        RichText::new(res)
                                            .size(11.0)
                                            .strong()
                                            .color(palette.text_secondary),
                                    );
                                }
                            });
                        });
                    });
            }
        });

    show_multi_preset_selector(ui, palette, "carousel_preset", &mut state.multi_preset);

    ui.horizontal(|ui| {
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            let count = state.selected_carousel_indexes.len();
            if primary_action_button(
                ui,
                palette,
                IconKind::DownloadTray,
                &format!("Simpan {count} item"),
                136.0,
                34.0,
                count > 0,
                None,
            )
            .clicked()
            {
                let chosen: Vec<CarouselMediaItem> = state
                    .carousel_items
                    .iter()
                    .filter(|c| state.selected_carousel_indexes.contains(&c.index))
                    .cloned()
                    .collect();
                *action = DownloadOptionsAction::SelectCarousel {
                    items: chosen,
                    preset: state.multi_preset.to_preset(),
                };
            }
            if secondary_button(ui, palette, "Batal", true).clicked() {
                *action = DownloadOptionsAction::Close;
            }
        });
    });
}

#[cfg(not(target_os = "android"))]
fn show_playlist_picker(
    ui: &mut Ui,
    palette: &SimpanPalette,
    state: &mut DownloadOptionsState,
    action: &mut DownloadOptionsAction,
) {
    let Some(playlist) = state.playlist.clone() else {
        return;
    };

    ui.horizontal(|ui| {
        let search_w = (ui.available_width() - 140.0).max(150.0);
        ui.add(
            TextEdit::singleline(&mut state.playlist_filter)
                .hint_text("Saring judul video playlist...")
                .desired_width(search_w),
        );

        let all_selected = state.selected_playlist_ids.len() == playlist.available_count
            && playlist.available_count > 0;
        let toggle_lbl = if all_selected {
            "Batal pilih semua"
        } else {
            "Pilih semua"
        };
        if secondary_button(ui, palette, toggle_lbl, playlist.available_count > 0).clicked() {
            if all_selected {
                state.selected_playlist_ids.clear();
            } else {
                state.selected_playlist_ids = playlist
                    .entries
                    .iter()
                    .filter(|e| e.is_available)
                    .map(|e| e.id.clone())
                    .collect();
            }
        }
    });

    let needle = state.playlist_filter.trim().to_lowercase();

    ScrollArea::vertical()
        .max_height(260.0)
        .auto_shrink([false, true])
        .show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 5.0;
            for entry in &playlist.entries {
                if !needle.is_empty() && !entry.title.to_lowercase().contains(&needle) {
                    continue;
                }
                let mut checked = state.selected_playlist_ids.contains(&entry.id);
                subtle_box_frame(palette)
                    .inner_margin(Margin::symmetric(10, 6))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.horizontal(|ui| {
                            let cb = ui.add_enabled(
                                entry.is_available,
                                egui::Checkbox::without_text(&mut checked),
                            );
                            if cb.changed() {
                                if checked {
                                    state.selected_playlist_ids.insert(entry.id.clone());
                                } else {
                                    state.selected_playlist_ids.remove(&entry.id);
                                }
                            }
                            let text_col = if entry.is_available {
                                palette.text_primary
                            } else {
                                palette.text_muted
                            };
                            ui.add(
                                egui::Label::new(
                                    RichText::new(format!("{}. {}", entry.index, entry.title))
                                        .size(12.5)
                                        .color(text_col),
                                )
                                .truncate(),
                            )
                            .on_hover_text(&entry.title);

                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if let Some(dur) = format_duration(entry.duration_seconds) {
                                    ui.label(
                                        RichText::new(dur).size(11.5).color(palette.text_muted),
                                    );
                                }
                            });
                        });
                    });
            }
        });

    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = vec2(12.0, 6.0);
        ui.horizontal(|ui| {
            ui.label(
                RichText::new("Preset:")
                    .size(13.0)
                    .color(palette.text_secondary),
            );
            ComboBox::from_id_salt("playlist_preset")
                .selected_text(state.multi_preset.label())
                .width(190.0)
                .show_ui(ui, |ui| {
                    for opt in MultiPresetKey::ALL {
                        ui.selectable_value(&mut state.multi_preset, opt, opt.label());
                    }
                });
        });

        ui.horizontal(|ui| {
            ui.label(
                RichText::new("Paralel:")
                    .size(13.0)
                    .color(palette.text_secondary),
            );
            let selected_lbl = match state.playlist_concurrency {
                1 => "1 video (Fokus maks)".to_string(),
                n => format!("{n} video sekaligus"),
            };
            ComboBox::from_id_salt("playlist_concurrency")
                .selected_text(selected_lbl)
                .width(162.0)
                .show_ui(ui, |ui| {
                    for n in [1usize, 2, 3, 4, 6] {
                        let lbl = match n {
                            1 => "1 video (Fokus 100% ISP)".to_string(),
                            6 => "6 video (Fiber 200+ Mbps)".to_string(),
                            _ => format!("{n} video sekaligus"),
                        };
                        ui.selectable_value(&mut state.playlist_concurrency, n, lbl);
                    }
                });
        });
    });

    ui.horizontal(|ui| {
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            let count = state.selected_playlist_ids.len();
            if primary_action_button(
                ui,
                palette,
                IconKind::DownloadTray,
                &format!("Simpan {count} video"),
                142.0,
                34.0,
                count > 0,
                None,
            )
            .clicked()
            {
                let chosen: Vec<PlaylistEntry> = playlist
                    .entries
                    .into_iter()
                    .filter(|e| e.is_available && state.selected_playlist_ids.contains(&e.id))
                    .collect();
                *action = DownloadOptionsAction::SelectPlaylist {
                    entries: chosen,
                    preset: state.multi_preset.to_preset(),
                    concurrency: state.playlist_concurrency,
                };
            }
            if secondary_button(ui, palette, "Batal", true).clicked() {
                *action = DownloadOptionsAction::Close;
            }
        });
    });
}

#[cfg(not(target_os = "android"))]
fn show_multi_preset_selector(
    ui: &mut Ui,
    palette: &SimpanPalette,
    id_salt: &str,
    selected: &mut MultiPresetKey,
) {
    ui.horizontal(|ui| {
        ui.label(
            RichText::new("Preset kualitas:")
                .size(13.0)
                .color(palette.text_secondary),
        );
        ComboBox::from_id_salt(id_salt)
            .selected_text(selected.label())
            .width(210.0)
            .show_ui(ui, |ui| {
                for opt in MultiPresetKey::ALL {
                    ui.selectable_value(selected, opt, opt.label());
                }
            });
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::models::{FormatOption, MediaInfo, MediaKind};

    fn make_multi_photo_media(count: usize) -> MediaInfo {
        let mut formats = Vec::new();
        for idx in 1..=count {
            formats.push(FormatOption {
                format_id: format!("tikwm-photo-{idx}"),
                label: format!("Foto {idx}/{count} (JPG)"),
                extension: "jpg".to_string(),
                resolution: Some(format!("Foto {idx}/{count}")),
                width: None,
                height: None,
                vcodec: Some("image".to_string()),
                acodec: Some("none".to_string()),
                bitrate_kbps: None,
                fps: None,
                filesize_bytes: None,
                exact_filesize_bytes: None,
                has_video: true,
                has_audio: false,
                is_audio_only: false,
                stream_url: Some(format!("https://cdn.example/slide_{idx}.jpg")),
                http_headers: Default::default(),
                is_direct_http: true,
            });
        }
        formats.push(FormatOption {
            format_id: "tikwm-music".to_string(),
            label: "M4A · 128 kbps".to_string(),
            extension: "m4a".to_string(),
            resolution: Some("audio only".to_string()),
            width: None,
            height: None,
            vcodec: Some("none".to_string()),
            acodec: Some("aac".to_string()),
            bitrate_kbps: Some(128),
            fps: None,
            filesize_bytes: None,
            exact_filesize_bytes: None,
            has_video: false,
            has_audio: true,
            is_audio_only: true,
            stream_url: Some("https://cdn.example/music.m4a".to_string()),
            http_headers: Default::default(),
            is_direct_http: true,
        });

        MediaInfo {
            id: "7723410605687835905".to_string(),
            url: "https://vt.tiktok.com/ZStLeyk7d".to_string(),
            platform: Platform::TikTok,
            kind: MediaKind::Video,
            title: "mendaki ke atap jateng".to_string(),
            uploader: Some("rifalwdryn".to_string()),
            duration_seconds: None,
            thumbnail_url: Some("https://cdn.example/slide_1.jpg".to_string()),
            formats,
            subtitles: Vec::new(),
        }
    }

    #[test]
    fn multi_photo_selection_supports_single_subset_and_select_all_ordered() {
        let mut state = DownloadOptionsState::default();
        state.open_media(
            make_multi_photo_media(4),
            Vec::new(),
            Vec::new(),
            None,
            SubtitleDownloadMode::None,
            "id",
        );

        assert!(state.is_multi_photo_mode());
        // Bawaan 1 foto pertama terpilih agar langsung bisa unduh 1 foto
        let initial = state.build_selected_photo_choices();
        assert_eq!(initial.len(), 1);
        assert_eq!(initial[0].format_display.as_deref(), Some("Foto 1/4"));
        assert_eq!(
            initial[0].thumbnail_url.as_deref(),
            Some("https://cdn.example/slide_1.jpg")
        );
        assert!(initial[0]
            .custom_filename_stem
            .as_deref()
            .is_some_and(|s| s.ends_with("- Slide 01") && !s.contains("Foto 01")));

        // Tambah pilih slide ke-3
        state.toggle_photo_selection(2);
        let pair = state.build_selected_photo_choices();
        assert_eq!(pair.len(), 2);
        assert_eq!(pair[0].format_display.as_deref(), Some("Foto 1/4"));
        assert_eq!(pair[1].format_display.as_deref(), Some("Foto 3/4"));
        assert_eq!(
            pair[1].thumbnail_url.as_deref(),
            Some("https://cdn.example/slide_3.jpg")
        );

        // Pilih semua -> 4 slide terurut 01..04 dengan thumbnail masing-masing
        state.toggle_select_all_photos();
        let all = state.build_selected_photo_choices();
        assert_eq!(all.len(), 4);
        assert_eq!(all[0].format_display.as_deref(), Some("Foto 1/4"));
        assert_eq!(all[3].format_display.as_deref(), Some("Foto 4/4"));
        assert!(all[3]
            .custom_filename_stem
            .as_deref()
            .is_some_and(|s| s.ends_with("- Slide 04") && !s.contains("Foto 04")));
        assert_eq!(
            all[3].thumbnail_url.as_deref(),
            Some("https://cdn.example/slide_4.jpg")
        );

        // Bundel album 1 kartu untuk 4 slide terpilih
        let album = state
            .build_album_photo_choice()
            .expect("album 4 slide harus terbentuk menjadi 1 tugas");
        assert_eq!(album.format_display.as_deref(), Some("4 foto"));
        assert_eq!(
            album.thumbnail_url.as_deref(),
            Some("https://cdn.example/slide_1.jpg")
        );
        match album.direct_plan.expect("direct_plan album").mode {
            FastDownloadMode::PhotoAlbum { items } => {
                assert_eq!(items.len(), 4);
                assert!(items[0].filename_stem.ends_with("- Slide 01"));
                assert!(items[3].filename_stem.ends_with("- Slide 04"));
            }
            other => panic!("Harus FastDownloadMode::PhotoAlbum, dapat {other:?}"),
        }

        // Ketuk Pilih 1 -> kembali ke 1 foto (slide terakhir yang dipratinjau: index 2)
        state.toggle_select_all_photos();
        let reset = state.build_selected_photo_choices();
        assert_eq!(reset.len(), 1);
        assert_eq!(reset[0].format_display.as_deref(), Some("Foto 3/4"));

        // Sinkronisasi ceklis dari penampil galeri layar penuh (slide 2 & 4 dipilih)
        state.apply_viewer_photo_selection(HashSet::from([1, 3]), 3);
        let synced = state.build_selected_photo_choices();
        assert_eq!(synced.len(), 2);
        assert_eq!(synced[0].format_display.as_deref(), Some("Foto 2/4"));
        assert_eq!(synced[1].format_display.as_deref(), Some("Foto 4/4"));
        assert_eq!(state.preview_photo_index, Some(3));
    }
}
