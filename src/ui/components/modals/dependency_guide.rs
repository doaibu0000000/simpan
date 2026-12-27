//! Modal Dokter Dependensi — Panduan pemasangan `yt-dlp` dan `FFmpeg` per sistem operasi
//! (Windows, macOS, Linux) lengkap dengan tombol Salin satu klik & Periksa Ulang.

use std::time::{Duration, Instant};

use egui::{
    vec2, Align, Align2, Area, Color32, Context, CornerRadius, FontId, Frame, Id, Key, Layout,
    Margin, Order, Rect, RichText, Sense, Stroke, StrokeKind,
};

use crate::core::engine::auto_install::AutoInstallProgress;
use crate::ui::android_ui::{android_safe_bottom, modern_dialog_layout};
use crate::ui::icons::{paint_icon, IconKind};
use crate::ui::theme::SimpanPalette;

/// Aksi hasil interaksi di modal Panduan Pemasangan Dependensi.
pub enum DependencyGuideAction {
    None,
    Close,
    AutoInstall,
    CopyCommand {
        id: &'static str,
        command: &'static str,
    },
    Recheck,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetOs {
    Windows,
    MacOs,
    Linux,
}

impl TargetOs {
    pub fn detect_current() -> Self {
        match std::env::consts::OS {
            "windows" => TargetOs::Windows,
            "macos" => TargetOs::MacOs,
            _ => TargetOs::Linux,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            TargetOs::Windows => "Windows",
            TargetOs::MacOs => "macOS",
            TargetOs::Linux => "Linux",
        }
    }
}

struct InstallStep {
    id: &'static str,
    title: &'static str,
    command: &'static str,
    note: &'static str,
}

const WINDOWS_STEPS: [InstallStep; 2] = [
    InstallStep {
        id: "win-ytdlp",
        title: "Pasang yt-dlp (winget)",
        command: "winget install yt-dlp.yt-dlp",
        note: "Wajib: mengambil metadata publik & mengunduh media lintas 7 platform (sering diperbarui).",
    },
    InstallStep {
        id: "win-ffmpeg",
        title: "Pasang FFmpeg (winget)",
        command: "winget install Gyan.FFmpeg",
        note: "Disarankan: menggabungkan stream video+audio HD dan mengekstrak audio MP3/M4A beserta cover.",
    },
];

const MACOS_STEPS: [InstallStep; 1] = [InstallStep {
    id: "mac-all",
    title: "Pasang yt-dlp & FFmpeg (Homebrew)",
    command: "brew install yt-dlp ffmpeg",
    note: "Jalankan perintah ini di Terminal setelah Homebrew terpasang.",
}];

const LINUX_STEPS: [InstallStep; 2] = [
    InstallStep {
        id: "linux-ffmpeg",
        title: "Pasang FFmpeg (Debian / Ubuntu)",
        command: "sudo apt update && sudo apt install -y ffmpeg",
        note: "Untuk Fedora gunakan dnf, dan untuk Arch gunakan pacman.",
    },
    InstallStep {
        id: "linux-ytdlp",
        title: "Pasang yt-dlp (pipx)",
        command: "pipx install yt-dlp",
        note: "Menjaga yt-dlp selalu mutakhir untuk seluruh 7 platform media sosial.",
    },
];

/// State modal Dokter Dependensi.
pub struct DependencyGuideState {
    pub open: bool,
    pub selected_os: TargetOs,
    pub copied_step: Option<(&'static str, Instant)>,
}

impl Default for DependencyGuideState {
    fn default() -> Self {
        Self {
            open: false,
            selected_os: TargetOs::detect_current(),
            copied_step: None,
        }
    }
}

impl DependencyGuideState {
    pub fn open(&mut self) {
        self.selected_os = TargetOs::detect_current();
        self.open = true;
    }

    pub fn close(&mut self) {
        self.open = false;
    }

    pub fn mark_copied(&mut self, id: &'static str) {
        self.copied_step = Some((id, Instant::now()));
    }
}

/// Merender modal Dokter Dependensi.
pub fn show_dependency_guide_modal(
    ctx: &Context,
    palette: &SimpanPalette,
    state: &mut DependencyGuideState,
    missing: &[String],
    auto_install_status: Option<&AutoInstallProgress>,
) -> DependencyGuideAction {
    if !state.open {
        return DependencyGuideAction::None;
    }

    // Hapus status "Disalin" setelah 2 detik
    if let Some((_, ts)) = state.copied_step {
        if ts.elapsed() >= Duration::from_secs(2) {
            state.copied_step = None;
        } else {
            ctx.request_repaint_after(Duration::from_millis(300));
        }
    }

    let mut action = DependencyGuideAction::None;
    let _ = palette;

    let sheet_bg = Color32::from_rgb(0x13, 0x16, 0x1C);
    let sheet_rim = Color32::from_rgb(0x5E, 0x68, 0x7C);
    let group_bg = Color32::from_rgb(0x1C, 0x20, 0x29);
    let tonal_bg = Color32::from_rgb(0x25, 0x2A, 0x35);
    let tonal_pressed = Color32::from_rgb(0x32, 0x39, 0x48);
    let chip_active_bg = Color32::from_rgb(0x22, 0x25, 0x3E);
    let chip_active_border = Color32::from_rgb(0x7C, 0x66, 0xFF);
    let text_primary = Color32::from_rgb(0xF3, 0xF4, 0xF6);
    let text_secondary = Color32::from_rgb(0xA1, 0xAB, 0xB8);
    let accent = Color32::from_rgb(0x00, 0xC1, 0xCD);
    let accent_active = Color32::from_rgb(0x00, 0xA5, 0xB0);
    let accent_text = Color32::from_rgb(0x00, 0xD4, 0xE0);
    let accent_fg = Color32::from_rgb(0x06, 0x13, 0x17);

    let screen = ctx.content_rect();
    let safe_bottom = android_safe_bottom(ctx);
    let layout = modern_dialog_layout(screen, safe_bottom, 540.0);
    let inner_w = layout.inner_width;
    let pad_h = if cfg!(target_os = "android") { 16 } else { 20 };

    Area::new(Id::new("simpan_dep_guide_scrim"))
        .order(Order::Middle)
        .fixed_pos(screen.min)
        .interactable(true)
        .show(ctx, |ui| {
            let (rect, resp) = ui.allocate_exact_size(screen.size(), Sense::click());
            ui.painter()
                .rect_filled(rect, CornerRadius::ZERO, Color32::from_black_alpha(155));
            if resp.clicked() {
                action = DependencyGuideAction::Close;
            }
        });

    if ctx.input(|i| i.key_pressed(Key::Escape)) {
        action = DependencyGuideAction::Close;
    }

    Area::new(Id::new("simpan_dependency_guide_modal"))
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

                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new("Pasang yt-dlp & FFmpeg")
                                .size(18.5)
                                .strong()
                                .color(text_primary),
                        );
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            let (hit, resp) =
                                ui.allocate_exact_size(vec2(40.0, 40.0), Sense::click());
                            if ui.is_rect_visible(hit) {
                                let fill = if resp.is_pointer_button_down_on() || resp.hovered() {
                                    tonal_pressed
                                } else {
                                    tonal_bg
                                };
                                ui.painter().circle_filled(hit.center(), 17.0, fill);
                                paint_icon(
                                    ui.painter(),
                                    Rect::from_center_size(hit.center(), vec2(14.5, 14.5)),
                                    IconKind::Close,
                                    text_secondary,
                                );
                            }
                            if resp
                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                .on_hover_text("Tutup (Esc)")
                                .clicked()
                            {
                                action = DependencyGuideAction::Close;
                            }
                        });
                    });

                    ui.add_space(6.0);
                    let desc = if let Some(progress) = auto_install_status {
                        match progress.percent {
                            Some(pct) => format!("{} ({pct}%)", progress.stage_label),
                            None => progress.stage_label.clone(),
                        }
                    } else if missing.is_empty() {
                        "Seluruh dependensi (yt-dlp & FFmpeg) sudah siap dipakai.".to_string()
                    } else {
                        format!(
                            "Belum terpasang: {}. Klik Pasang otomatis atau salin perintah di bawah.",
                            missing.join(", ")
                        )
                    };
                    ui.label(RichText::new(desc).size(13.0).color(
                        if auto_install_status.is_some() {
                            accent_text
                        } else {
                            text_secondary
                        },
                    ));

                    ui.add_space(12.0);

                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        for os in [TargetOs::Windows, TargetOs::MacOs, TargetOs::Linux] {
                            let active = state.selected_os == os;
                            let fg = if active { text_primary } else { text_secondary };
                            let galley = ui.painter().layout_no_wrap(
                                os.label().to_string(),
                                FontId::proportional(13.0),
                                fg,
                            );
                            let (rect, resp) = ui.allocate_exact_size(
                                vec2(galley.size().x + 26.0, 34.0),
                                Sense::click(),
                            );
                            if ui.is_rect_visible(rect) {
                                let fill = if active {
                                    chip_active_bg
                                } else if resp.hovered() {
                                    tonal_pressed
                                } else {
                                    tonal_bg
                                };
                                ui.painter().rect_filled(rect, CornerRadius::same(11), fill);
                                if active {
                                    ui.painter().rect_stroke(
                                        rect,
                                        CornerRadius::same(11),
                                        Stroke::new(1.2_f32, chip_active_border),
                                        StrokeKind::Inside,
                                    );
                                }
                                ui.painter().text(
                                    rect.center(),
                                    Align2::CENTER_CENTER,
                                    os.label(),
                                    FontId::proportional(13.0),
                                    fg,
                                );
                            }
                            if resp
                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                .clicked()
                            {
                                state.selected_os = os;
                            }
                        }
                    });

                    ui.add_space(12.0);

                    let steps: &[InstallStep] = match state.selected_os {
                        TargetOs::Windows => &WINDOWS_STEPS,
                        TargetOs::MacOs => &MACOS_STEPS,
                        TargetOs::Linux => &LINUX_STEPS,
                    };

                    for (idx, step) in steps.iter().enumerate() {
                        if idx > 0 {
                            ui.add_space(10.0);
                        }
                        Frame::NONE
                            .fill(group_bg)
                            .corner_radius(CornerRadius::same(16))
                            .inner_margin(Margin::symmetric(14, 12))
                            .show(ui, |ui| {
                                ui.set_width((inner_w - 28.0).max(200.0));
                                ui.spacing_mut().item_spacing.y = 8.0;

                                ui.horizontal(|ui| {
                                    ui.label(
                                        RichText::new(step.title)
                                            .size(13.5)
                                            .strong()
                                            .color(text_primary),
                                    );
                                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                        let is_copied =
                                            state.copied_step.is_some_and(|(id, _)| id == step.id);
                                        let btn_lbl = if is_copied { "Disalin" } else { "Salin" };
                                        let btn = egui::Button::new(
                                            RichText::new(btn_lbl)
                                                .size(12.5)
                                                .color(if is_copied {
                                                    accent_text
                                                } else {
                                                    text_primary
                                                }),
                                        )
                                        .fill(tonal_bg)
                                        .stroke(Stroke::NONE)
                                        .corner_radius(CornerRadius::same(11))
                                        .min_size(vec2(64.0, 30.0));
                                        if ui
                                            .add(btn)
                                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                                            .clicked()
                                        {
                                            action = DependencyGuideAction::CopyCommand {
                                                id: step.id,
                                                command: step.command,
                                            };
                                        }
                                    });
                                });

                                Frame::NONE
                                    .fill(sheet_bg)
                                    .stroke(Stroke::new(1.0_f32, Color32::from_rgb(0x36, 0x3D, 0x4E)))
                                    .corner_radius(CornerRadius::same(10))
                                    .inner_margin(Margin::symmetric(10, 8))
                                    .show(ui, |ui| {
                                        ui.set_width(ui.available_width());
                                        ui.label(
                                            RichText::new(step.command)
                                                .monospace()
                                                .size(12.5)
                                                .color(accent_text),
                                        );
                                    });

                                ui.label(RichText::new(step.note).size(12.0).color(text_secondary));
                            });
                    }

                    ui.add_space(14.0);

                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 8.0;
                        if !missing.is_empty() {
                            let busy = auto_install_status.is_some();
                            let label = if busy {
                                "Memasang..."
                            } else {
                                "Pasang otomatis"
                            };
                            let (rect, resp) = ui.allocate_exact_size(
                                vec2(150.0, 42.0),
                                if busy { Sense::hover() } else { Sense::click() },
                            );
                            if ui.is_rect_visible(rect) {
                                let fill = if busy {
                                    tonal_bg
                                } else if resp.is_pointer_button_down_on() {
                                    accent_active
                                } else {
                                    accent
                                };
                                ui.painter()
                                    .rect_filled(rect, CornerRadius::same(21), fill);
                                ui.painter().text(
                                    rect.center(),
                                    Align2::CENTER_CENTER,
                                    label,
                                    FontId::proportional(13.5),
                                    if busy { text_secondary } else { accent_fg },
                                );
                            }
                            if !busy
                                && resp
                                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                                    .clicked()
                            {
                                action = DependencyGuideAction::AutoInstall;
                            }
                        }

                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.spacing_mut().item_spacing.x = 8.0;
                            let done_btn = egui::Button::new(
                                RichText::new("Selesai")
                                    .size(13.5)
                                    .strong()
                                    .color(accent_fg),
                            )
                            .fill(accent)
                            .stroke(Stroke::NONE)
                            .corner_radius(CornerRadius::same(21))
                            .min_size(vec2(96.0, 42.0));
                            if ui
                                .add(done_btn)
                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                .clicked()
                            {
                                action = DependencyGuideAction::Close;
                            }

                            let can_recheck = auto_install_status.is_none();
                            let recheck_btn = egui::Button::new(
                                RichText::new("Periksa ulang")
                                    .size(13.5)
                                    .color(if can_recheck {
                                        text_primary
                                    } else {
                                        text_secondary
                                    }),
                            )
                            .fill(tonal_bg)
                            .stroke(Stroke::NONE)
                            .corner_radius(CornerRadius::same(21))
                            .min_size(vec2(116.0, 42.0));
                            if can_recheck
                                && ui
                                    .add(recheck_btn)
                                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                                    .clicked()
                            {
                                action = DependencyGuideAction::Recheck;
                            }
                        });
                    });

                    ui.add_space(layout.bottom_pad);
                });
        });

    action
}
