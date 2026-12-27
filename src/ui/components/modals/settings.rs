//! Modal Pengaturan lengkap (batas kecepatan, paralelisme, kualitas audio, tema,
//! pemantau clipboard, cookies browser/cookies.txt, template nama berkas, proxy,
//! status & pembaruan yt-dlp, FFmpeg, serta salin diagnostik ramah privasi).

use egui::{
    pos2, vec2, Align, Align2, Area, Color32, Context, CornerRadius, FontId, Frame, Id, Key,
    Layout, Margin, Order, Rect, RichText, Sense, Stroke, StrokeKind, TextEdit,
};

#[cfg(not(target_os = "android"))]
use crate::core::dependencies::{FFMPEG_BINARY, YT_DLP_BINARY};
use crate::core::engine::audio::AudioQuality;
use crate::core::engine::download::DEFAULT_OUTPUT_TEMPLATE;
use crate::core::engine::updater::YtDlpUpdateStatus;
use crate::core::service::DependencyHealthReport;
#[cfg(not(target_os = "android"))]
use crate::core::storage::settings::{validate_cookies_file, validate_filename_template};
use crate::core::storage::settings::{validate_proxy_url, validate_rate_limit, AppSettings};
use crate::ui::android_ui::{
    android_safe_bottom, android_smooth_scroll_horizontal, android_smooth_scroll_vertical,
    modern_dialog_layout,
};
use crate::ui::icons::{paint_icon, IconKind};
use crate::ui::theme::SimpanPalette;

/// Aksi hasil interaksi di modal Pengaturan.
pub enum SettingsAction {
    None,
    Close,
    Save(AppSettings),
    ResetDefaults,
    UpdateYtDlp,
    OpenInstallGuide,
    ChooseFolder,
    PickCookiesFile,
    CopyDiagnostics(AppSettings),
    OpenFolder,
    OpenPlatforms,
}

const SPEED_PRESETS: [(&str, &str); 7] = [
    ("Tanpa Batas (Kecepatan Penuh)", ""),
    ("500 KB/dtk", "500K"),
    ("1 MB/dtk", "1M"),
    ("2 MB/dtk", "2M"),
    ("5 MB/dtk", "5M"),
    ("10 MB/dtk", "10M"),
    ("Kustom...", "__custom__"),
];

#[cfg(not(target_os = "android"))]
const COOKIE_BROWSERS: [(&str, &str); 8] = [
    ("Tidak aktif", ""),
    ("Chrome", "chrome"),
    ("Edge", "edge"),
    ("Firefox", "firefox"),
    ("Brave", "brave"),
    ("Opera", "opera"),
    ("Vivaldi", "vivaldi"),
    ("Chromium", "chromium"),
];

/// State draf modal Pengaturan.
#[derive(Default)]
pub struct SettingsModalState {
    pub open: bool,
    pub expand_advanced: bool,
    pub draft: AppSettings,
    pub custom_speed_mode: bool,
    pub rate_limit_input: String,
    pub proxy_input: String,
    pub cookies_file_input: String,
}

impl SettingsModalState {
    pub fn open_with(&mut self, current: &AppSettings, expand_advanced: bool) {
        self.draft = current.clone();
        self.expand_advanced = expand_advanced;
        self.rate_limit_input = current.download_rate_limit.clone().unwrap_or_default();
        self.proxy_input = current.proxy_url.clone().unwrap_or_default();
        self.cookies_file_input = current.cookies_file.clone().unwrap_or_default();
        let is_known_preset = SPEED_PRESETS
            .iter()
            .any(|(_, v)| *v != "__custom__" && *v == self.rate_limit_input.as_str());
        self.custom_speed_mode = !self.rate_limit_input.is_empty() && !is_known_preset;
        self.open = true;
    }

    pub fn close(&mut self) {
        self.open = false;
        self.expand_advanced = false;
    }

    fn build_candidate(&self) -> AppSettings {
        let mut next = self.draft.clone();
        next.download_rate_limit = {
            let t = self.rate_limit_input.trim();
            if t.is_empty() {
                None
            } else {
                Some(t.to_string())
            }
        };
        next.proxy_url = {
            let t = self.proxy_input.trim();
            if t.is_empty() {
                None
            } else {
                Some(t.to_string())
            }
        };
        next.cookies_file = {
            let t = self.cookies_file_input.trim();
            if t.is_empty() {
                None
            } else {
                Some(t.to_string())
            }
        };
        if next.filename_template.trim().is_empty() {
            next.filename_template = DEFAULT_OUTPUT_TEMPLATE.to_string();
        }
        next
    }
}

const ANDROID_SPEED_CHIPS: [(&str, &str); 7] = [
    ("Tanpa batas", ""),
    ("500K", "500K"),
    ("1M", "1M"),
    ("2M", "2M"),
    ("5M", "5M"),
    ("10M", "10M"),
    ("Kustom", "__custom__"),
];

const ANDROID_AUDIO_SEGMENTS: [(AudioQuality, &str); 4] = [
    (AudioQuality::Best, "Terbaik"),
    (AudioQuality::Kbps320, "320k"),
    (AudioQuality::Kbps192, "192k"),
    (AudioQuality::Kbps128, "128k"),
];

/// Merender dialog Pengaturan modern terpadu (gelap eksklusif, kartu grup halus,
/// kontrol 1-klik tanpa dropdown jadul; Bottom Sheet di Android & Dialog Tengah di Desktop).
#[allow(clippy::too_many_arguments)]
pub fn show_settings_modal(
    ctx: &Context,
    _palette: &SimpanPalette,
    state: &mut SettingsModalState,
    download_dir: &str,
    dependencies: Option<&DependencyHealthReport>,
    yt_dlp_status: Option<&YtDlpUpdateStatus>,
    is_updating_ytdlp: bool,
) -> SettingsAction {
    if !state.open {
        return SettingsAction::None;
    }

    let mut action = SettingsAction::None;
    let rate_err = if state.rate_limit_input.trim().is_empty() {
        None
    } else {
        validate_rate_limit(&state.rate_limit_input).err()
    };
    let proxy_err = if state.proxy_input.trim().is_empty() {
        None
    } else {
        validate_proxy_url(&state.proxy_input).err()
    };
    #[cfg(not(target_os = "android"))]
    let cookies_file_err = if state.cookies_file_input.trim().is_empty() {
        None
    } else {
        validate_cookies_file(&state.cookies_file_input).err()
    };
    #[cfg(target_os = "android")]
    let cookies_file_err: Option<String> = None;
    #[cfg(not(target_os = "android"))]
    let template_err = validate_filename_template(&state.draft.filename_template).err();
    #[cfg(target_os = "android")]
    let template_err: Option<String> = None;
    let has_errors = rate_err.is_some()
        || proxy_err.is_some()
        || cookies_file_err.is_some()
        || template_err.is_some();

    #[cfg(target_os = "android")]
    let _ = (download_dir, dependencies, yt_dlp_status, is_updating_ytdlp);

    let sheet_bg = Color32::from_rgb(0x13, 0x16, 0x1C);
    let sheet_rim = Color32::from_rgb(0x5E, 0x68, 0x7C);
    let group_bg = Color32::from_rgb(0x1C, 0x20, 0x29);
    let tonal_bg = Color32::from_rgb(0x25, 0x2A, 0x35);
    let tonal_pressed = Color32::from_rgb(0x32, 0x39, 0x48);
    let divider_col = Color32::from_rgb(0x2A, 0x30, 0x3D);
    let border_interactive = Color32::from_rgb(0x64, 0x6E, 0x82);
    let chip_active_bg = Color32::from_rgb(0x22, 0x25, 0x3E);
    let chip_active_border = Color32::from_rgb(0x7C, 0x66, 0xFF);
    let text_primary = Color32::from_rgb(0xF3, 0xF4, 0xF6);
    let text_secondary = Color32::from_rgb(0xA1, 0xAB, 0xB8);
    let accent = Color32::from_rgb(0x00, 0xC1, 0xCD);
    let accent_active = Color32::from_rgb(0x00, 0xA5, 0xB0);
    let accent_link = Color32::from_rgb(0x22, 0xD3, 0xEE);
    let accent_fg = Color32::from_rgb(0x06, 0x13, 0x17);
    let danger_col = Color32::from_rgb(0xFB, 0x71, 0x85);

    let screen = ctx.content_rect();
    let safe_bottom = android_safe_bottom(ctx);

    Area::new(Id::new("simpan_settings_sheet_scrim"))
        .order(Order::Middle)
        .fixed_pos(screen.min)
        .interactable(true)
        .show(ctx, |ui| {
            let (rect, resp) = ui.allocate_exact_size(screen.size(), Sense::click());
            ui.painter()
                .rect_filled(rect, CornerRadius::ZERO, Color32::from_black_alpha(155));
            if resp.clicked() {
                action = SettingsAction::Close;
            }
        });

    if ctx.input(|i| i.key_pressed(Key::Escape)) {
        action = SettingsAction::Close;
    }

    let layout = modern_dialog_layout(screen, safe_bottom, 560.0);
    let inner_w = layout.inner_width;
    let pad_h = if cfg!(target_os = "android") { 16 } else { 20 };

    Area::new(Id::new("simpan_settings_sheet"))
        .order(Order::Foreground)
        .anchor(layout.anchor, vec2(0.0, 0.0))
        .show(ctx, |ui| {
            Frame::NONE
                .fill(sheet_bg)
                .stroke(Stroke::new(1.0_f32, sheet_rim))
                .corner_radius(layout.corners)
                .shadow(layout.shadow)
                .inner_margin(Margin {
                    left: pad_h,
                    right: pad_h,
                    top: layout.top_margin,
                    bottom: 0,
                })
                .show(ui, |ui| {
                    ui.set_width(inner_w);
                    ui.spacing_mut().item_spacing.y = 0.0;

                    if layout.show_grab_handle {
                        paint_sheet_grab_handle(ui, inner_w);
                        ui.add_space(10.0);
                    }

                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new("Pengaturan")
                                .size(18.5)
                                .strong()
                                .color(text_primary),
                        );
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if paint_sheet_close_btn(ui, tonal_bg, tonal_pressed, text_secondary) {
                                action = SettingsAction::Close;
                            }
                        });
                    });

                    ui.add_space(12.0);

                    let max_scroll_h = (screen.height() - safe_bottom - 185.0).clamp(180.0, 560.0);
                    android_smooth_scroll_vertical(
                        ui,
                        "simpan_android_settings_scroll",
                        Some(max_scroll_h),
                        [false, true],
                        Some(sheet_bg),
                        |ui| {
                            ui.set_width(inner_w);
                            ui.spacing_mut().item_spacing.y = 12.0;

                            // Grup 1: Unduhan (Chip kecepatan 1-ketuk, Stepper paralel, Segmen audio)
                            android_sheet_group(ui, group_bg, |ui| {
                                ui.label(
                                    RichText::new("Batas kecepatan")
                                        .size(13.5)
                                        .color(text_secondary),
                                );
                                ui.add_space(8.0);
                                let current_key = if state.custom_speed_mode {
                                    "__custom__"
                                } else {
                                    ANDROID_SPEED_CHIPS
                                        .iter()
                                        .find(|(_, v)| *v == state.rate_limit_input.as_str())
                                        .map(|(_, v)| *v)
                                        .unwrap_or("__custom__")
                                };
                                android_smooth_scroll_horizontal(
                                    ui,
                                    "settings_speed_chips_scroll",
                                    |ui| {
                                        ui.horizontal(|ui| {
                                            ui.spacing_mut().item_spacing.x = 6.0;
                                            for (lbl, val) in ANDROID_SPEED_CHIPS {
                                                let active = current_key == val;
                                                if android_pill_chip(
                                                    ui,
                                                    lbl,
                                                    active,
                                                    tonal_bg,
                                                    tonal_pressed,
                                                    chip_active_bg,
                                                    chip_active_border,
                                                    text_primary,
                                                ) {
                                                    if val == "__custom__" {
                                                        state.custom_speed_mode = true;
                                                    } else {
                                                        state.custom_speed_mode = false;
                                                        state.rate_limit_input = val.to_string();
                                                    }
                                                }
                                            }
                                        });
                                    },
                                );
                                if state.custom_speed_mode {
                                    ui.add_space(8.0);
                                    android_recessed_input(
                                        ui,
                                        sheet_bg,
                                        border_interactive,
                                        text_primary,
                                        text_secondary,
                                        &mut state.rate_limit_input,
                                        "Contoh: 2.5M atau 800K",
                                    );
                                }
                                if let Some(err) = &rate_err {
                                    ui.add_space(4.0);
                                    ui.label(RichText::new(err).size(12.0).color(danger_col));
                                }

                                ui.add_space(12.0);
                                paint_settings_divider(ui, divider_col);
                                ui.add_space(6.0);

                                ui.horizontal(|ui| {
                                    ui.set_min_height(42.0);
                                    ui.label(
                                        RichText::new("Paralel").size(14.5).color(text_primary),
                                    );
                                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                        android_parallel_stepper(
                                            ui,
                                            &mut state.draft.max_concurrent_downloads,
                                            sheet_bg,
                                            tonal_bg,
                                            tonal_pressed,
                                            text_primary,
                                            text_secondary,
                                        );
                                    });
                                });

                                ui.add_space(6.0);
                                paint_settings_divider(ui, divider_col);
                                ui.add_space(10.0);

                                ui.label(
                                    RichText::new("Kualitas audio")
                                        .size(13.5)
                                        .color(text_secondary),
                                );
                                ui.add_space(8.0);
                                android_segmented_bar(
                                    ui,
                                    &ANDROID_AUDIO_SEGMENTS,
                                    &mut state.draft.default_audio_quality,
                                    sheet_bg,
                                    chip_active_bg,
                                    chip_active_border,
                                    text_primary,
                                    text_secondary,
                                );
                            });

                            // Grup 2: Otomatisasi (Toggle Switch kapsul modern)
                            android_sheet_group(ui, group_bg, |ui| {
                                android_toggle_row(
                                    ui,
                                    "Deteksi clipboard",
                                    &mut state.draft.clipboard_watcher_enabled,
                                    text_primary,
                                    accent,
                                );
                                paint_settings_divider(ui, divider_col);
                                let mut embed_both =
                                    state.draft.embed_metadata && state.draft.embed_thumbnail;
                                if android_toggle_row(
                                    ui,
                                    "Metadata audio",
                                    &mut embed_both,
                                    text_primary,
                                    accent,
                                ) {
                                    state.draft.embed_metadata = embed_both;
                                    state.draft.embed_thumbnail = embed_both;
                                }
                            });

                            // Grup 3: Folder & Lanjutan (1 pintu terpadu di Desktop & Android)
                            android_sheet_group(ui, group_bg, |ui| {
                                #[cfg(target_os = "android")]
                                {
                                    if android_link_row(
                                        ui,
                                        "Folder",
                                        "Download/Simpan",
                                        text_primary,
                                        accent_link,
                                        tonal_pressed,
                                    ) {
                                        action = SettingsAction::OpenFolder;
                                    }
                                }
                                #[cfg(not(target_os = "android"))]
                                {
                                    ui.horizontal(|ui| {
                                        ui.set_min_height(42.0);
                                        let left_w = (ui.available_width() - 134.0).max(120.0);
                                        ui.vertical(|ui| {
                                            ui.set_width(left_w);
                                            ui.spacing_mut().item_spacing.y = 2.0;
                                            ui.label(
                                                RichText::new("Folder simpan")
                                                    .size(13.0)
                                                    .color(text_secondary),
                                            );
                                            ui.add(
                                                egui::Label::new(
                                                    RichText::new(download_dir)
                                                        .size(13.0)
                                                        .color(text_primary),
                                                )
                                                .truncate(),
                                            );
                                        });
                                        ui.with_layout(
                                            Layout::right_to_left(Align::Center),
                                            |ui| {
                                                ui.spacing_mut().item_spacing.x = 6.0;
                                                let open_btn = egui::Button::new(
                                                    RichText::new("Buka")
                                                        .size(12.5)
                                                        .color(accent_link),
                                                )
                                                .fill(tonal_bg)
                                                .stroke(Stroke::NONE)
                                                .corner_radius(CornerRadius::same(11))
                                                .min_size(vec2(58.0, 32.0));
                                                if ui
                                                    .add(open_btn)
                                                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                                                    .clicked()
                                                {
                                                    action = SettingsAction::OpenFolder;
                                                }
                                                let change_btn = egui::Button::new(
                                                    RichText::new("Ubah")
                                                        .size(12.5)
                                                        .color(text_primary),
                                                )
                                                .fill(tonal_bg)
                                                .stroke(Stroke::NONE)
                                                .corner_radius(CornerRadius::same(11))
                                                .min_size(vec2(58.0, 32.0));
                                                if ui
                                                    .add(change_btn)
                                                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                                                    .clicked()
                                                {
                                                    action = SettingsAction::ChooseFolder;
                                                }
                                            },
                                        );
                                    });
                                    ui.add_space(6.0);
                                }
                                paint_settings_divider(ui, divider_col);

                                let adv_w = ui.available_width();
                                let (adv_rect, adv_resp) =
                                    ui.allocate_exact_size(vec2(adv_w, 46.0), Sense::click());
                                if ui.is_rect_visible(adv_rect) {
                                    if adv_resp.is_pointer_button_down_on() || adv_resp.hovered() {
                                        ui.painter().rect_filled(
                                            adv_rect,
                                            CornerRadius::same(10),
                                            tonal_pressed,
                                        );
                                    }
                                    ui.painter().text(
                                        pos2(adv_rect.left() + 2.0, adv_rect.center().y),
                                        Align2::LEFT_CENTER,
                                        "Lanjutan",
                                        FontId::proportional(14.5),
                                        text_primary,
                                    );
                                    ui.painter().text(
                                        pos2(adv_rect.right() - 4.0, adv_rect.center().y),
                                        Align2::RIGHT_CENTER,
                                        if state.expand_advanced {
                                            "Tutup"
                                        } else if cfg!(target_os = "android") {
                                            "Proxy & info"
                                        } else {
                                            "Cookies, proxy & mesin"
                                        },
                                        FontId::proportional(13.0),
                                        text_secondary,
                                    );
                                }
                                if adv_resp
                                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                                    .clicked()
                                {
                                    state.expand_advanced = !state.expand_advanced;
                                }

                                if state.expand_advanced {
                                    ui.add_space(6.0);

                                    #[cfg(not(target_os = "android"))]
                                    {
                                        ui.label(
                                            RichText::new("Cookies browser")
                                                .size(12.5)
                                                .color(text_secondary),
                                        );
                                        ui.add_space(6.0);
                                        let cur_browser = state
                                            .draft
                                            .cookies_from_browser
                                            .clone()
                                            .unwrap_or_default();
                                        android_smooth_scroll_horizontal(
                                            ui,
                                            "settings_cookie_browsers_scroll",
                                            |ui| {
                                                ui.horizontal(|ui| {
                                                    ui.spacing_mut().item_spacing.x = 6.0;
                                                    for (lbl, val) in COOKIE_BROWSERS {
                                                        let active = cur_browser.as_str() == val;
                                                        if android_pill_chip(
                                                            ui,
                                                            lbl,
                                                            active,
                                                            tonal_bg,
                                                            tonal_pressed,
                                                            chip_active_bg,
                                                            chip_active_border,
                                                            text_primary,
                                                        ) {
                                                            state.draft.cookies_from_browser =
                                                                if val.is_empty() {
                                                                    None
                                                                } else {
                                                                    Some(val.to_string())
                                                                };
                                                        }
                                                    }
                                                });
                                            },
                                        );
                                        ui.add_space(10.0);

                                        ui.label(
                                            RichText::new("Berkas cookies.txt")
                                                .size(12.5)
                                                .color(text_secondary),
                                        );
                                        ui.add_space(6.0);
                                        ui.horizontal(|ui| {
                                            ui.spacing_mut().item_spacing.x = 6.0;
                                            let input_w = (ui.available_width() - 80.0).max(140.0);
                                            ui.allocate_ui_with_layout(
                                                vec2(input_w, 40.0),
                                                Layout::top_down(Align::LEFT),
                                                |ui| {
                                                    android_recessed_input(
                                                        ui,
                                                        sheet_bg,
                                                        border_interactive,
                                                        text_primary,
                                                        text_secondary,
                                                        &mut state.cookies_file_input,
                                                        "Path cookies.txt (opsional)",
                                                    );
                                                },
                                            );
                                            let pick_btn = egui::Button::new(
                                                RichText::new("Pilih")
                                                    .size(13.0)
                                                    .color(text_primary),
                                            )
                                            .fill(tonal_bg)
                                            .stroke(Stroke::NONE)
                                            .corner_radius(CornerRadius::same(12))
                                            .min_size(vec2(72.0, 40.0));
                                            if ui
                                                .add(pick_btn)
                                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                                .clicked()
                                            {
                                                action = SettingsAction::PickCookiesFile;
                                            }
                                        });
                                        if let Some(err) = &cookies_file_err {
                                            ui.add_space(4.0);
                                            ui.label(
                                                RichText::new(err).size(12.0).color(danger_col),
                                            );
                                        }
                                        ui.add_space(10.0);

                                        ui.label(
                                            RichText::new("Template nama berkas")
                                                .size(12.5)
                                                .color(text_secondary),
                                        );
                                        ui.add_space(6.0);
                                        android_recessed_input(
                                            ui,
                                            sheet_bg,
                                            border_interactive,
                                            text_primary,
                                            text_secondary,
                                            &mut state.draft.filename_template,
                                            DEFAULT_OUTPUT_TEMPLATE,
                                        );
                                        if let Some(err) = &template_err {
                                            ui.add_space(4.0);
                                            ui.label(
                                                RichText::new(err).size(12.0).color(danger_col),
                                            );
                                        }
                                        ui.add_space(10.0);
                                    }

                                    android_recessed_input(
                                        ui,
                                        sheet_bg,
                                        border_interactive,
                                        text_primary,
                                        text_secondary,
                                        &mut state.proxy_input,
                                        "Proxy: http://127.0.0.1:8080",
                                    );
                                    if let Some(err) = &proxy_err {
                                        ui.add_space(4.0);
                                        ui.label(RichText::new(err).size(12.0).color(danger_col));
                                    }

                                    #[cfg(not(target_os = "android"))]
                                    {
                                        ui.add_space(10.0);
                                        paint_settings_divider(ui, divider_col);
                                        ui.add_space(10.0);

                                        let yt_dep = dependencies.and_then(|d| {
                                            d.dependencies
                                                .iter()
                                                .find(|item| item.name == YT_DLP_BINARY)
                                        });
                                        let ffmpeg_dep = dependencies.and_then(|d| {
                                            d.dependencies
                                                .iter()
                                                .find(|item| item.name == FFMPEG_BINARY)
                                        });
                                        let yt_text = if yt_dep.is_some_and(|d| d.installed) {
                                            let ver = yt_dlp_status
                                                .and_then(|s| s.current_version.as_deref())
                                                .or_else(|| {
                                                    yt_dep.and_then(|d| d.version.as_deref())
                                                })
                                                .unwrap_or("terpasang");
                                            format!("yt-dlp v{ver}")
                                        } else {
                                            "yt-dlp belum terpasang".to_string()
                                        };
                                        let ff_text = if ffmpeg_dep.is_some_and(|d| d.installed) {
                                            let ver = ffmpeg_dep
                                                .and_then(|d| d.version.as_deref())
                                                .unwrap_or("terpasang");
                                            format!("FFmpeg v{ver}")
                                        } else {
                                            "FFmpeg belum terpasang".to_string()
                                        };

                                        ui.label(
                                            RichText::new(format!("{yt_text} · {ff_text}"))
                                                .size(12.5)
                                                .color(text_secondary),
                                        );
                                        ui.add_space(8.0);
                                    }

                                    #[cfg(target_os = "android")]
                                    ui.add_space(8.0);

                                    ui.horizontal_wrapped(|ui| {
                                        ui.spacing_mut().item_spacing = vec2(8.0, 6.0);

                                        #[cfg(not(target_os = "android"))]
                                        {
                                            let upd_lbl = if is_updating_ytdlp {
                                                "Memperbarui..."
                                            } else {
                                                "Perbarui yt-dlp"
                                            };
                                            let upd_btn = egui::Button::new(
                                                RichText::new(upd_lbl).size(12.5).color(
                                                    if is_updating_ytdlp {
                                                        text_secondary
                                                    } else {
                                                        text_primary
                                                    },
                                                ),
                                            )
                                            .fill(tonal_bg)
                                            .stroke(Stroke::NONE)
                                            .corner_radius(CornerRadius::same(12))
                                            .min_size(vec2(118.0, 36.0));
                                            if !is_updating_ytdlp
                                                && ui
                                                    .add(upd_btn)
                                                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                                                    .clicked()
                                            {
                                                action = SettingsAction::UpdateYtDlp;
                                            }

                                            let guide_btn = egui::Button::new(
                                                RichText::new("Panduan mesin")
                                                    .size(12.5)
                                                    .color(text_primary),
                                            )
                                            .fill(tonal_bg)
                                            .stroke(Stroke::NONE)
                                            .corner_radius(CornerRadius::same(12))
                                            .min_size(vec2(110.0, 36.0));
                                            if ui
                                                .add(guide_btn)
                                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                                .clicked()
                                            {
                                                action = SettingsAction::OpenInstallGuide;
                                            }
                                        }

                                        let diag_btn = egui::Button::new(
                                            RichText::new("Salin diagnostik")
                                                .size(12.5)
                                                .color(text_primary),
                                        )
                                        .fill(tonal_bg)
                                        .stroke(Stroke::NONE)
                                        .corner_radius(CornerRadius::same(12))
                                        .min_size(vec2(126.0, 36.0));
                                        if ui
                                            .add(diag_btn)
                                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                                            .clicked()
                                        {
                                            let mut cand = state.build_candidate();
                                            cand.theme = Some("dark".to_string());
                                            action = SettingsAction::CopyDiagnostics(cand);
                                        }
                                    });
                                    ui.add_space(4.0);
                                }
                            });
                        },
                    );

                    ui.add_space(14.0);

                    ui.horizontal(|ui| {
                        let reset_btn = egui::Button::new(
                            RichText::new("Reset").size(14.0).color(text_secondary),
                        )
                        .fill(Color32::TRANSPARENT)
                        .stroke(Stroke::NONE)
                        .corner_radius(CornerRadius::same(14))
                        .min_size(vec2(64.0, 44.0));
                        if ui
                            .add(reset_btn)
                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                            .clicked()
                        {
                            action = SettingsAction::ResetDefaults;
                        }

                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.spacing_mut().item_spacing.x = 8.0;

                            let save_enabled = !has_errors;
                            let (save_rect, save_resp) = ui.allocate_exact_size(
                                vec2(114.0, 44.0),
                                if save_enabled {
                                    Sense::click()
                                } else {
                                    Sense::hover()
                                },
                            );
                            if ui.is_rect_visible(save_rect) {
                                let fill = if !save_enabled {
                                    tonal_bg
                                } else if save_resp.is_pointer_button_down_on() {
                                    accent_active
                                } else {
                                    accent
                                };
                                let fg = if save_enabled {
                                    accent_fg
                                } else {
                                    text_secondary
                                };
                                ui.painter()
                                    .rect_filled(save_rect, CornerRadius::same(22), fill);
                                let galley = ui.painter().layout_no_wrap(
                                    "Simpan".to_string(),
                                    FontId::proportional(14.5),
                                    fg,
                                );
                                let tp = pos2(
                                    save_rect.center().x - galley.size().x * 0.5,
                                    save_rect.center().y - galley.size().y * 0.5,
                                );
                                ui.painter().galley(tp, galley.clone(), fg);
                                ui.painter().galley(pos2(tp.x + 0.35, tp.y), galley, fg);
                            }
                            if save_enabled
                                && save_resp
                                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                                    .clicked()
                            {
                                let mut next = state.build_candidate();
                                next.theme = Some("dark".to_string());
                                action = SettingsAction::Save(next);
                            }

                            let cancel_btn = egui::Button::new(
                                RichText::new("Batal").size(14.0).color(text_primary),
                            )
                            .fill(tonal_bg)
                            .stroke(Stroke::NONE)
                            .corner_radius(CornerRadius::same(22))
                            .min_size(vec2(84.0, 44.0));
                            if ui
                                .add(cancel_btn)
                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                .clicked()
                            {
                                action = SettingsAction::Close;
                            }
                        });
                    });

                    ui.add_space(layout.bottom_pad);
                });
        });

    action
}

fn paint_sheet_grab_handle(ui: &mut egui::Ui, width: f32) {
    let (r, _) = ui.allocate_exact_size(vec2(width, 6.0), Sense::hover());
    let bar = Rect::from_center_size(r.center(), vec2(38.0, 4.0));
    ui.painter().rect_filled(
        bar,
        CornerRadius::same(2),
        Color32::from_rgb(0x52, 0x5A, 0x6C),
    );
}

fn paint_sheet_close_btn(
    ui: &mut egui::Ui,
    bg: Color32,
    pressed: Color32,
    icon_fg: Color32,
) -> bool {
    let (hit, resp) = ui.allocate_exact_size(vec2(40.0, 40.0), Sense::click());
    if ui.is_rect_visible(hit) {
        let fill = if resp.is_pointer_button_down_on() || resp.hovered() {
            pressed
        } else {
            bg
        };
        ui.painter().circle_filled(hit.center(), 17.0, fill);
        paint_icon(
            ui.painter(),
            Rect::from_center_size(hit.center(), vec2(14.5, 14.5)),
            IconKind::Close,
            icon_fg,
        );
    }
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_text("Tutup")
        .clicked()
}

fn android_sheet_group(ui: &mut egui::Ui, bg: Color32, add_contents: impl FnOnce(&mut egui::Ui)) {
    Frame::NONE
        .fill(bg)
        .corner_radius(CornerRadius::same(16))
        .inner_margin(Margin::symmetric(14, 12))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 0.0;
            add_contents(ui);
        });
}

fn android_recessed_input(
    ui: &mut egui::Ui,
    bg: Color32,
    border: Color32,
    fg: Color32,
    hint_fg: Color32,
    text: &mut String,
    hint: &str,
) {
    Frame::NONE
        .fill(bg)
        .stroke(Stroke::new(1.0_f32, border))
        .corner_radius(CornerRadius::same(12))
        .inner_margin(Margin::symmetric(12, 8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.add(
                TextEdit::singleline(text)
                    .font(FontId::proportional(14.5))
                    .text_color(fg)
                    .hint_text(RichText::new(hint).size(14.0).color(hint_fg))
                    .frame(false)
                    .desired_width(ui.available_width()),
            );
        });
}

#[allow(clippy::too_many_arguments)]
fn android_pill_chip(
    ui: &mut egui::Ui,
    label: &str,
    active: bool,
    idle_bg: Color32,
    pressed_bg: Color32,
    active_bg: Color32,
    active_border: Color32,
    fg: Color32,
) -> bool {
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_string(), FontId::proportional(13.0), fg);
    let w = (galley.size().x + 24.0).max(52.0);
    let (hit, resp) = ui.allocate_exact_size(vec2(w, 38.0), Sense::click());
    if ui.is_rect_visible(hit) {
        let pill = Rect::from_center_size(hit.center(), vec2(w, 34.0));
        let fill = if active {
            active_bg
        } else if resp.is_pointer_button_down_on() {
            pressed_bg
        } else {
            idle_bg
        };
        let stroke = if active {
            Stroke::new(1.3_f32, active_border)
        } else {
            Stroke::NONE
        };
        ui.painter().rect(
            pill,
            CornerRadius::same(11),
            fill,
            stroke,
            StrokeKind::Inside,
        );
        let tp = pos2(
            pill.center().x - galley.size().x * 0.5,
            pill.center().y - galley.size().y * 0.5,
        );
        ui.painter().galley(tp, galley.clone(), fg);
        if active {
            ui.painter().galley(pos2(tp.x + 0.35, tp.y), galley, fg);
        }
    }
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
        .clicked()
}

/// Stepper modern `-  N  +` (1-ketuk, menggantikan dropdown paralel jadul).
fn android_parallel_stepper(
    ui: &mut egui::Ui,
    value: &mut usize,
    track_bg: Color32,
    btn_bg: Color32,
    btn_pressed: Color32,
    fg: Color32,
    muted: Color32,
) {
    Frame::NONE
        .fill(track_bg)
        .corner_radius(CornerRadius::same(18))
        .inner_margin(Margin::symmetric(4, 3))
        .show(ui, |ui| {
            ui.allocate_ui_with_layout(
                vec2(112.0, 34.0),
                Layout::left_to_right(Align::Center),
                |ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    let can_dec = *value > 1;
                    let (dec_r, dec_resp) = ui.allocate_exact_size(
                        vec2(34.0, 34.0),
                        if can_dec {
                            Sense::click()
                        } else {
                            Sense::hover()
                        },
                    );
                    if ui.is_rect_visible(dec_r) {
                        let fill = if !can_dec {
                            Color32::TRANSPARENT
                        } else if dec_resp.is_pointer_button_down_on() {
                            btn_pressed
                        } else {
                            btn_bg
                        };
                        ui.painter().circle_filled(dec_r.center(), 15.0, fill);
                        let c = if can_dec {
                            fg
                        } else {
                            muted.gamma_multiply(0.45)
                        };
                        let cx = dec_r.center().x;
                        let cy = dec_r.center().y;
                        ui.painter().line_segment(
                            [pos2(cx - 5.0, cy), pos2(cx + 5.0, cy)],
                            Stroke::new(1.8_f32, c),
                        );
                    }
                    if can_dec
                        && dec_resp
                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                            .clicked()
                    {
                        *value = value.saturating_sub(1).max(1);
                    }

                    let (val_r, _) = ui.allocate_exact_size(vec2(32.0, 34.0), Sense::hover());
                    ui.painter().text(
                        val_r.center(),
                        Align2::CENTER_CENTER,
                        format!("{}", *value),
                        FontId::proportional(15.0),
                        fg,
                    );

                    let can_inc = *value < 6;
                    let (inc_r, inc_resp) = ui.allocate_exact_size(
                        vec2(34.0, 34.0),
                        if can_inc {
                            Sense::click()
                        } else {
                            Sense::hover()
                        },
                    );
                    if ui.is_rect_visible(inc_r) {
                        let fill = if !can_inc {
                            Color32::TRANSPARENT
                        } else if inc_resp.is_pointer_button_down_on() {
                            btn_pressed
                        } else {
                            btn_bg
                        };
                        ui.painter().circle_filled(inc_r.center(), 15.0, fill);
                        let c = if can_inc {
                            fg
                        } else {
                            muted.gamma_multiply(0.45)
                        };
                        let cx = inc_r.center().x;
                        let cy = inc_r.center().y;
                        ui.painter().line_segment(
                            [pos2(cx - 5.0, cy), pos2(cx + 5.0, cy)],
                            Stroke::new(1.8_f32, c),
                        );
                        ui.painter().line_segment(
                            [pos2(cx, cy - 5.0), pos2(cx, cy + 5.0)],
                            Stroke::new(1.8_f32, c),
                        );
                    }
                    if can_inc
                        && inc_resp
                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                            .clicked()
                    {
                        *value = (*value + 1).min(6);
                    }
                },
            );
        });
}

/// Bilah kontrol segmen kapsul 1-ketuk (gaya iOS / Material 3) untuk kualitas audio.
#[allow(clippy::too_many_arguments)]
fn android_segmented_bar<T: Copy + PartialEq>(
    ui: &mut egui::Ui,
    options: &[(T, &str)],
    current: &mut T,
    track_bg: Color32,
    active_bg: Color32,
    active_border: Color32,
    active_fg: Color32,
    idle_fg: Color32,
) {
    let total_w = ui.available_width();
    let count = options.len().max(1) as f32;
    Frame::NONE
        .fill(track_bg)
        .corner_radius(CornerRadius::same(13))
        .inner_margin(Margin::same(3))
        .show(ui, |ui| {
            let inner_w = (total_w - 6.0).max(120.0);
            let seg_w = ((inner_w - (count - 1.0) * 3.0) / count).max(40.0);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 3.0;
                for &(val, lbl) in options {
                    let selected = *current == val;
                    let (rect, resp) = ui.allocate_exact_size(vec2(seg_w, 36.0), Sense::click());
                    if ui.is_rect_visible(rect) {
                        if selected {
                            ui.painter().rect(
                                rect,
                                CornerRadius::same(10),
                                active_bg,
                                Stroke::new(1.2_f32, active_border),
                                StrokeKind::Inside,
                            );
                        }
                        let fg = if selected { active_fg } else { idle_fg };
                        let galley = ui.painter().layout_no_wrap(
                            lbl.to_string(),
                            FontId::proportional(13.0),
                            fg,
                        );
                        let tp = pos2(
                            rect.center().x - galley.size().x * 0.5,
                            rect.center().y - galley.size().y * 0.5,
                        );
                        ui.painter().galley(tp, galley.clone(), fg);
                        if selected {
                            ui.painter().galley(pos2(tp.x + 0.35, tp.y), galley, fg);
                        }
                    }
                    if resp
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .clicked()
                    {
                        *current = val;
                    }
                }
            });
        });
}

fn paint_settings_divider(ui: &mut egui::Ui, color: Color32) {
    let (r, _) = ui.allocate_exact_size(vec2(ui.available_width(), 1.0), Sense::hover());
    ui.painter().rect_filled(r, CornerRadius::ZERO, color);
}

/// Baris pengaturan Android dengan Toggle Switch kapsul modern di kanan (area sentuh penuh 46 dp).
fn android_toggle_row(
    ui: &mut egui::Ui,
    label: &str,
    value: &mut bool,
    text_color: Color32,
    accent: Color32,
) -> bool {
    let row_w = ui.available_width();
    let (rect, resp) = ui.allocate_exact_size(vec2(row_w, 46.0), Sense::click());
    let clicked = resp
        .on_hover_cursor(egui::CursorIcon::PointingHand)
        .clicked();
    if clicked {
        *value = !*value;
    }

    if ui.is_rect_visible(rect) {
        ui.painter().text(
            pos2(rect.left() + 2.0, rect.center().y),
            Align2::LEFT_CENTER,
            label,
            FontId::proportional(14.5),
            text_color,
        );

        let track_size = vec2(48.0, 28.0);
        let track_rect = Rect::from_center_size(
            pos2(rect.right() - track_size.x * 0.5 - 2.0, rect.center().y),
            track_size,
        );
        let (track_fill, track_stroke, thumb_fill, thumb_x) = if *value {
            (
                accent,
                Stroke::NONE,
                Color32::WHITE,
                track_rect.right() - 14.0,
            )
        } else {
            (
                Color32::from_rgb(0x2F, 0x35, 0x42),
                Stroke::new(1.0_f32, Color32::from_rgb(0x64, 0x6E, 0x82)),
                Color32::from_rgb(0xC6, 0xCD, 0xD6),
                track_rect.left() + 14.0,
            )
        };
        ui.painter().rect(
            track_rect,
            CornerRadius::same(14),
            track_fill,
            track_stroke,
            StrokeKind::Inside,
        );
        ui.painter()
            .circle_filled(pos2(thumb_x, track_rect.center().y), 10.0, thumb_fill);
    }

    clicked
}

/// Baris tautan 1-baris ringkas untuk Folder & Platform di Pengaturan Android (46 dp).
#[cfg(target_os = "android")]
fn android_link_row(
    ui: &mut egui::Ui,
    label: &str,
    value_label: &str,
    text_color: Color32,
    accent_text: Color32,
    pressed_bg: Color32,
) -> bool {
    let row_w = ui.available_width();
    let (rect, resp) = ui.allocate_exact_size(vec2(row_w, 46.0), Sense::click());
    if ui.is_rect_visible(rect) {
        if resp.is_pointer_button_down_on() || resp.hovered() {
            ui.painter()
                .rect_filled(rect, CornerRadius::same(10), pressed_bg);
        }
        ui.painter().text(
            pos2(rect.left() + 2.0, rect.center().y),
            Align2::LEFT_CENTER,
            label,
            FontId::proportional(14.5),
            text_color,
        );
        ui.painter().text(
            pos2(rect.right() - 4.0, rect.center().y),
            Align2::RIGHT_CENTER,
            format!("{value_label} ›"),
            FontId::proportional(13.5),
            accent_text,
        );
    }
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
        .clicked()
}
