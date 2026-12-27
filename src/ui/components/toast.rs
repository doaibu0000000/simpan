//! Sistem notifikasi Toast melayang di pojok kanan bawah (desktop) atau pil snackbar
//! ramping satu baris di atas bilah bawah (Android) tanpa mengganggu konten utama.

use std::time::{Duration, Instant};

#[cfg(target_os = "android")]
use egui::{pos2, Align, Color32, FontId, Layout, Rect, Sense, StrokeKind};
use egui::{vec2, Align2, Area, CornerRadius, Frame, Id, Margin, Order, RichText, Shadow, Stroke};

#[cfg(target_os = "android")]
use crate::ui::android_ui::{android_composer_top_y, android_safe_top};
#[cfg(target_os = "android")]
use crate::ui::icons::paint_icon;
use crate::ui::icons::IconKind;
#[cfg(not(target_os = "android"))]
use crate::ui::icons::{accent_link_button, icon_button};
use crate::ui::theme::SimpanPalette;
#[cfg(not(target_os = "android"))]
use crate::ui::theme::ThemeMode;

#[cfg(not(target_os = "android"))]
const TOAST_LIFETIME: Duration = Duration::from_secs(5);
#[cfg(target_os = "android")]
const TOAST_LIFETIME: Duration = Duration::from_millis(2800);
#[cfg(not(target_os = "android"))]
const MAX_VISIBLE_TOASTS: usize = 3;
#[cfg(target_os = "android")]
const MAX_VISIBLE_TOASTS: usize = 1;

/// Menentukan label file/judul yang manusiawi untuk toast selesai unduhan.
/// Menghindari menampilkan ID angka mentah MediaStore (`content://.../48350`) di Android.
pub fn resolve_completed_toast_label(
    output_path: Option<&str>,
    task_title: Option<&str>,
) -> String {
    let from_fs_path = output_path
        .map(str::trim)
        .filter(|p| !p.is_empty() && !p.starts_with("content://"))
        .and_then(|p| std::path::Path::new(p).file_name())
        .and_then(|n| n.to_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    if let Some(name) = from_fs_path {
        return name;
    }

    if let Some(title) = task_title.map(str::trim).filter(|s| !s.is_empty()) {
        return title.to_string();
    }

    "Tersimpan di Download/Simpan".to_string()
}

/// Merangkum judul + pesan toast menjadi satu baris ringkas bergaya mobile modern.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub fn format_android_toast_line(title: &str, message: Option<&str>) -> String {
    let title = title.trim();
    let msg = message.map(str::trim).filter(|s| !s.is_empty());

    if title.eq_ignore_ascii_case("Unduhan selesai") {
        return match msg {
            Some(m) => format!("Tersimpan · {m}"),
            None => "Tersimpan".to_string(),
        };
    }

    if title.eq_ignore_ascii_case("Clipboard kosong") {
        return "Clipboard kosong".to_string();
    }

    match msg {
        Some(m) if !m.eq_ignore_ascii_case(title) => format!("{title} · {m}"),
        _ => title.to_string(),
    }
}

/// Nada visual notifikasi toast.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToastTone {
    Success,
    Info,
    Warning,
    Error,
}

/// Aksi opsional di dalam toast (misalnya "Tampilkan di folder").
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToastActionKind {
    RevealPath {
        path: Option<String>,
        fallback_dir: String,
    },
}

/// Satu entri notifikasi toast.
#[derive(Debug, Clone)]
pub struct ToastItem {
    pub id: u64,
    pub tone: ToastTone,
    pub title: String,
    pub message: Option<String>,
    pub action_label: Option<String>,
    pub action: Option<ToastActionKind>,
    pub created_at: Instant,
}

/// Penyimpan daftar toast aktif.
#[derive(Default)]
pub struct ToastManager {
    next_id: u64,
    items: Vec<ToastItem>,
}

impl ToastManager {
    pub fn push(
        &mut self,
        tone: ToastTone,
        title: impl Into<String>,
        message: Option<String>,
        action: Option<(String, ToastActionKind)>,
    ) {
        self.next_id += 1;
        let (action_label, action_kind) = match action {
            Some((lbl, kind)) => (Some(lbl), Some(kind)),
            None => (None, None),
        };
        self.items.push(ToastItem {
            id: self.next_id,
            tone,
            title: title.into(),
            message,
            action_label,
            action: action_kind,
            created_at: Instant::now(),
        });
        if self.items.len() > MAX_VISIBLE_TOASTS {
            let overflow = self.items.len() - MAX_VISIBLE_TOASTS;
            self.items.drain(0..overflow);
        }
    }

    pub fn prune_expired(&mut self) {
        let now = Instant::now();
        self.items
            .retain(|item| now.duration_since(item.created_at) < TOAST_LIFETIME);
    }

    pub fn has_active(&self) -> bool {
        !self.items.is_empty()
    }

    /// Merender notifikasi toast (pil snackbar 1 baris di Android, tumpukan pojok kanan bawah di desktop).
    pub fn show(
        &mut self,
        ctx: &egui::Context,
        palette: &SimpanPalette,
    ) -> Option<ToastActionKind> {
        self.prune_expired();
        if self.items.is_empty() {
            return None;
        }

        #[cfg(target_os = "android")]
        {
            let _ = palette;
            self.show_android_pill(ctx)
        }

        #[cfg(not(target_os = "android"))]
        {
            self.show_desktop_stack(ctx, palette)
        }
    }

    /// Pil snackbar modern 1 baris khusus Android yang melayang rapi tepat di atas chip platform
    /// tanpa pernah menindih thumbnail/judul kartu unduhan, tanpa garis kiri jadul, dan hilang
    /// otomatis secara halus dalam 2,8 detik.
    #[cfg(target_os = "android")]
    fn show_android_pill(&mut self, ctx: &egui::Context) -> Option<ToastActionKind> {
        let Some(toast) = self.items.last().cloned() else {
            return None;
        };

        let elapsed = toast.created_at.elapsed().as_secs_f32();
        let total = TOAST_LIFETIME.as_secs_f32();
        let remaining = (total - elapsed).max(0.0);

        // Transisi pudar masuk 150 ms dan pudar keluar 220 ms
        let fade_in = (elapsed / 0.15).clamp(0.0, 1.0);
        let fade_out = (remaining / 0.22).clamp(0.0, 1.0);
        let opacity = fade_in.min(fade_out);
        if elapsed < 0.16 || remaining < 0.24 {
            ctx.request_repaint();
        } else {
            ctx.request_repaint_after(Duration::from_millis(120));
        }

        let screen = ctx.content_rect();
        let safe_top = android_safe_top(ctx);
        let composer_top = android_composer_top_y(ctx);
        let pill_y = (composer_top - 52.0).max(safe_top + 10.0);
        let max_pill_w = (screen.width() - 32.0).clamp(220.0, 328.0);

        let line = format_android_toast_line(&toast.title, toast.message.as_deref());
        let has_action = toast.action.is_some();

        let (tone_fg, is_info_icon, icon_kind) = match toast.tone {
            ToastTone::Success => (
                Color32::from_rgb(0x4A, 0xDE, 0x80),
                false,
                IconKind::CheckCircle,
            ),
            ToastTone::Info => (
                Color32::from_rgb(0x00, 0xD4, 0xE0),
                true,
                IconKind::CheckCircle,
            ),
            ToastTone::Warning => (
                Color32::from_rgb(0xFB, 0xBF, 0x24),
                false,
                IconKind::AlertTriangle,
            ),
            ToastTone::Error => (
                Color32::from_rgb(0xFB, 0x71, 0x85),
                false,
                IconKind::AlertTriangle,
            ),
        };

        let bg_col = Color32::from_rgb(0x18, 0x1C, 0x24).gamma_multiply(opacity);
        let rim_col = Color32::from_rgb(0x32, 0x39, 0x48).gamma_multiply(opacity);
        let text_col = Color32::from_rgb(0xF3, 0xF1, 0xEC).gamma_multiply(opacity);
        let action_col = Color32::from_rgb(0x00, 0xD4, 0xE0).gamma_multiply(opacity);
        let divider_col = Color32::from_rgb(0x2F, 0x36, 0x45).gamma_multiply(opacity);
        let icon_col = tone_fg.gamma_multiply(opacity);

        let mut triggered_action = None;
        let mut dismiss_id = None;

        Area::new(Id::new("simpan_android_snackbar_pill"))
            .order(Order::Tooltip)
            .anchor(Align2::CENTER_TOP, vec2(0.0, pill_y))
            .show(ctx, |ui| {
                ui.set_max_width(max_pill_w);
                Frame::NONE
                    .fill(bg_col)
                    .stroke(Stroke::new(1.0_f32, rim_col))
                    .corner_radius(CornerRadius::same(20))
                    .inner_margin(Margin {
                        left: 14,
                        right: if has_action { 6 } else { 14 },
                        top: 0,
                        bottom: 0,
                    })
                    .shadow(Shadow {
                        offset: [0, 4],
                        blur: 14,
                        spread: 0,
                        color: Color32::from_black_alpha((120.0 * opacity).round() as u8),
                    })
                    .show(ui, |ui| {
                        let action_w = if has_action { 58.0 } else { 0.0 };
                        let max_text_w = (max_pill_w - 28.0 - 24.0 - action_w).max(96.0);
                        let measured_w = ui
                            .painter()
                            .layout_no_wrap(line.clone(), FontId::proportional(13.0), text_col)
                            .size()
                            .x
                            .ceil()
                            + 4.0;
                        let text_w = measured_w.min(max_text_w);

                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 8.0;

                            // Area ketuk isi pil (tinggi sentuh 44 dp penuh, ketuk untuk menutup cepat)
                            let body_resp = ui
                                .allocate_ui_with_layout(
                                    vec2(text_w + 24.0, 44.0),
                                    Layout::left_to_right(Align::Center),
                                    |ui| {
                                        ui.spacing_mut().item_spacing.x = 8.0;
                                        let (ic_r, _) = ui
                                            .allocate_exact_size(vec2(16.0, 16.0), Sense::hover());
                                        if is_info_icon {
                                            let c = ic_r.center();
                                            ui.painter().circle_stroke(
                                                c,
                                                7.0,
                                                Stroke::new(1.5_f32, icon_col),
                                            );
                                            ui.painter().circle_filled(
                                                pos2(c.x, c.y - 3.0),
                                                1.1,
                                                icon_col,
                                            );
                                            ui.painter().line_segment(
                                                [pos2(c.x, c.y - 0.5), pos2(c.x, c.y + 3.6)],
                                                Stroke::new(1.6_f32, icon_col),
                                            );
                                        } else {
                                            paint_icon(ui.painter(), ic_r, icon_kind, icon_col);
                                        }

                                        ui.add_sized(
                                            vec2(text_w, 20.0),
                                            egui::Label::new(
                                                RichText::new(&line)
                                                    .size(13.0)
                                                    .strong()
                                                    .color(text_col),
                                            )
                                            .truncate(),
                                        );
                                    },
                                )
                                .response
                                .interact(Sense::click());
                            if body_resp.clicked() {
                                dismiss_id = Some(toast.id);
                            }

                            if let Some(act) = &toast.action {
                                let (div_r, _) =
                                    ui.allocate_exact_size(vec2(1.0, 18.0), Sense::hover());
                                ui.painter().line_segment(
                                    [div_r.center_top(), div_r.center_bottom()],
                                    Stroke::new(1.0_f32, divider_col),
                                );

                                let (act_rect, act_resp) =
                                    ui.allocate_exact_size(vec2(48.0, 44.0), Sense::click());
                                if ui.is_rect_visible(act_rect) {
                                    if act_resp.is_pointer_button_down_on() {
                                        let pill = Rect::from_center_size(
                                            act_rect.center(),
                                            vec2(46.0, 32.0),
                                        );
                                        ui.painter().rect(
                                            pill,
                                            CornerRadius::same(16),
                                            Color32::from_rgb(0x23, 0x29, 0x35)
                                                .gamma_multiply(opacity),
                                            Stroke::NONE,
                                            StrokeKind::Inside,
                                        );
                                    }
                                    ui.painter().text(
                                        act_rect.center(),
                                        Align2::CENTER_CENTER,
                                        "Buka",
                                        FontId::proportional(13.0),
                                        action_col,
                                    );
                                }
                                if act_resp
                                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                                    .clicked()
                                {
                                    triggered_action = Some(act.clone());
                                    dismiss_id = Some(toast.id);
                                }
                            }
                        });
                    });
            });

        if let Some(id) = dismiss_id {
            self.items.retain(|t| t.id != id);
        }

        triggered_action
    }

    #[cfg(not(target_os = "android"))]
    fn show_desktop_stack(
        &mut self,
        ctx: &egui::Context,
        palette: &SimpanPalette,
    ) -> Option<ToastActionKind> {
        // Jadwalkan repaint ringan agar toast hilang otomatis tepat waktu
        ctx.request_repaint_after(Duration::from_millis(250));

        let mut triggered_action = None;
        let mut dismiss_id = None;

        Area::new(Id::new("simpan_toast_stack"))
            .order(Order::Tooltip)
            .anchor(Align2::RIGHT_BOTTOM, vec2(-18.0, -76.0))
            .show(ctx, |ui| {
                ui.set_max_width(340.0);
                ui.spacing_mut().item_spacing.y = 8.0;

                for toast in &self.items {
                    let tone_color = match toast.tone {
                        ToastTone::Success => palette.success,
                        ToastTone::Info => palette.accent,
                        ToastTone::Warning => palette.warning,
                        ToastTone::Error => palette.danger,
                    };

                    Frame::NONE
                        .fill(palette.surface)
                        .stroke(Stroke::new(1.0_f32, tone_color.gamma_multiply(0.55)))
                        .corner_radius(CornerRadius::same(10))
                        .inner_margin(Margin::symmetric(12, 10))
                        .shadow(Shadow {
                            offset: [0, 8],
                            blur: 24,
                            spread: 0,
                            color: egui::Color32::from_black_alpha(
                                if palette.mode == ThemeMode::Dark {
                                    150
                                } else {
                                    40
                                },
                            ),
                        })
                        .show(ui, |ui| {
                            ui.set_width(310.0);
                            ui.horizontal_top(|ui| {
                                // Strip indikator warna kiri
                                let (bar_rect, _) =
                                    ui.allocate_exact_size(vec2(3.5, 32.0), egui::Sense::hover());
                                ui.painter().rect_filled(
                                    bar_rect,
                                    CornerRadius::same(2),
                                    tone_color,
                                );

                                ui.vertical(|ui| {
                                    ui.set_width(256.0);
                                    ui.spacing_mut().item_spacing.y = 2.0;
                                    ui.label(
                                        RichText::new(&toast.title)
                                            .size(13.0)
                                            .strong()
                                            .color(palette.text_primary),
                                    );
                                    if let Some(msg) = &toast.message {
                                        ui.label(
                                            RichText::new(msg)
                                                .size(12.0)
                                                .color(palette.text_secondary),
                                        );
                                    }
                                    if let (Some(lbl), Some(act)) =
                                        (&toast.action_label, &toast.action)
                                    {
                                        ui.add_space(2.0);
                                        if accent_link_button(ui, palette, lbl).clicked() {
                                            triggered_action = Some(act.clone());
                                            dismiss_id = Some(toast.id);
                                        }
                                    }
                                });

                                if icon_button(
                                    ui,
                                    palette,
                                    IconKind::Close,
                                    22.0,
                                    "Tutup",
                                    false,
                                    false,
                                    true,
                                    false,
                                )
                                .clicked()
                                {
                                    dismiss_id = Some(toast.id);
                                }
                            });
                        });
                }
            });

        if let Some(id) = dismiss_id {
            self.items.retain(|t| t.id != id);
        }

        triggered_action
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn completed_toast_label_skips_android_mediastore_content_uri_numeric_id() {
        assert_eq!(
            resolve_completed_toast_label(
                Some("content://media/external/downloads/48350"),
                Some("Indonesia itu ada siklusnya"),
            ),
            "Indonesia itu ada siklusnya"
        );
        assert_eq!(
            resolve_completed_toast_label(
                Some("C:\\Users\\agung\\Downloads\\video_demo.mp4"),
                Some("Judul Asli"),
            ),
            "video_demo.mp4"
        );
        assert_eq!(
            resolve_completed_toast_label(Some("content://media/external/downloads/99"), None),
            "Tersimpan di Download/Simpan"
        );
    }

    #[test]
    fn android_toast_line_is_concise_single_line() {
        assert_eq!(
            format_android_toast_line("Unduhan selesai", Some("Indonesia itu ada siklusnya")),
            "Tersimpan · Indonesia itu ada siklusnya"
        );
        assert_eq!(
            format_android_toast_line(
                "Clipboard kosong",
                Some("Salin tautan video terlebih dahulu lalu ketuk Tempel.")
            ),
            "Clipboard kosong"
        );
        assert_eq!(
            format_android_toast_line("Unduhan gagal", Some("Koneksi terputus")),
            "Unduhan gagal · Koneksi terputus"
        );
    }
}
