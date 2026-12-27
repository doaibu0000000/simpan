//! Dropdown Flyout Riwayat Unduhan yang tertambat rapi tepat di bawah bilah toolbar atas
//! (mengikuti struktur `QueriesFlyout` hasil bedah REA: header `Riwayat` di tengah + ikon hapus semua
//! di kanan, daftar bersih thumbnail + judul + URL aksen + tombol hapus per baris, tutup otomatis saat
//! klik di luar atau tekan Esc).

use egui::epaint::RectShape;
use egui::{
    pos2, vec2, Align, Area, Color32, Context, CornerRadius, Frame, Id, Key, Layout, Margin, Order,
    Rect, RichText, Sense, Stroke, Ui,
};

use crate::core::engine::audio::is_audio_preset;
use crate::core::storage::history::{HistoryEntry, HistoryQueryResult};
use crate::ui::android_ui::{
    android_safe_bottom, android_smooth_scroll_vertical, modern_dialog_layout,
};
use crate::ui::icons::{colored_icon_button, paint_icon, IconKind};
use crate::ui::theme::SimpanPalette;
use crate::ui::thumbnails::{cover_uv_rect, ThumbnailCache};

/// Aksi yang dipicu dari Flyout Riwayat Unduhan.
pub enum HistoryAction {
    None,
    Close,
    SelectUrl(String),
    DeleteEntry(String),
    ClearAll,
}

/// State Flyout Riwayat Unduhan.
#[derive(Default)]
pub struct HistoryModalState {
    pub open: bool,
}

impl HistoryModalState {
    pub fn open(&mut self) {
        self.open = true;
    }

    pub fn close(&mut self) {
        self.open = false;
    }
}

/// Merender dialog Riwayat Unduhan modern terpadu (Bottom Sheet di Android, Dialog Tengah di Desktop).
#[allow(clippy::too_many_arguments)]
pub fn show_history_modal(
    ctx: &Context,
    palette: &SimpanPalette,
    state: &mut HistoryModalState,
    data: &HistoryQueryResult,
    _toolbar_rect: Option<Rect>,
    _history_button_rect: Option<Rect>,
    thumbnails: &mut ThumbnailCache,
    proxy_url: Option<&str>,
    runtime: &tokio::runtime::Handle,
) -> HistoryAction {
    if !state.open {
        return HistoryAction::None;
    }

    let mut action = HistoryAction::None;
    let screen = ctx.content_rect();
    let safe_bottom = android_safe_bottom(ctx);

    let sheet_bg = Color32::from_rgb(0x13, 0x16, 0x1C);
    let sheet_rim = Color32::from_rgb(0x5E, 0x68, 0x7C);
    let group_bg = Color32::from_rgb(0x1C, 0x20, 0x29);
    let tonal_bg = Color32::from_rgb(0x25, 0x2A, 0x35);
    let tonal_pressed = Color32::from_rgb(0x32, 0x39, 0x48);
    let divider_color = Color32::from_rgb(0x2A, 0x30, 0x3D);
    let text_primary = Color32::from_rgb(0xF3, 0xF4, 0xF6);
    let text_secondary = Color32::from_rgb(0xA1, 0xAB, 0xB8);

    Area::new(Id::new("simpan_history_sheet_scrim"))
        .order(Order::Middle)
        .fixed_pos(screen.min)
        .interactable(true)
        .show(ctx, |ui| {
            let (rect, resp) = ui.allocate_exact_size(screen.size(), Sense::click());
            ui.painter()
                .rect_filled(rect, CornerRadius::ZERO, Color32::from_black_alpha(155));
            if resp.clicked() {
                action = HistoryAction::Close;
            }
        });

    if ctx.input(|i| i.key_pressed(Key::Escape)) {
        action = HistoryAction::Close;
    }

    let layout = modern_dialog_layout(screen, safe_bottom, 540.0);
    let inner_w = layout.inner_width;
    let pad_h = if cfg!(target_os = "android") { 16 } else { 20 };

    Area::new(Id::new("simpan_history_flyout"))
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
                        let (hr, _) = ui.allocate_exact_size(vec2(inner_w, 6.0), Sense::hover());
                        ui.painter().rect_filled(
                            Rect::from_center_size(hr.center(), vec2(38.0, 4.0)),
                            CornerRadius::same(2),
                            Color32::from_rgb(0x52, 0x5A, 0x6C),
                        );
                        ui.add_space(10.0);
                    }

                    // Header: Riwayat di kiri + hapus semua & tutup bundar di kanan
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new("Riwayat")
                                .size(18.5)
                                .strong()
                                .color(text_primary),
                        );
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.spacing_mut().item_spacing.x = 6.0;

                            let (close_hit, close_resp) =
                                ui.allocate_exact_size(vec2(40.0, 40.0), Sense::click());
                            if ui.is_rect_visible(close_hit) {
                                let fill = if close_resp.is_pointer_button_down_on()
                                    || close_resp.hovered()
                                {
                                    tonal_pressed
                                } else {
                                    tonal_bg
                                };
                                ui.painter().circle_filled(close_hit.center(), 17.0, fill);
                                paint_icon(
                                    ui.painter(),
                                    Rect::from_center_size(close_hit.center(), vec2(14.5, 14.5)),
                                    IconKind::Close,
                                    text_secondary,
                                );
                            }
                            if close_resp
                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                .clicked()
                            {
                                action = HistoryAction::Close;
                            }

                            if data.total_count > 0 {
                                let (clr_hit, clr_resp) =
                                    ui.allocate_exact_size(vec2(40.0, 40.0), Sense::click());
                                if ui.is_rect_visible(clr_hit) {
                                    let fill = if clr_resp.is_pointer_button_down_on()
                                        || clr_resp.hovered()
                                    {
                                        palette.danger_soft
                                    } else {
                                        tonal_bg
                                    };
                                    ui.painter().circle_filled(clr_hit.center(), 17.0, fill);
                                    paint_icon(
                                        ui.painter(),
                                        Rect::from_center_size(clr_hit.center(), vec2(15.5, 15.5)),
                                        IconKind::Trash,
                                        if clr_resp.hovered() {
                                            palette.danger
                                        } else {
                                            text_secondary
                                        },
                                    );
                                }
                                if clr_resp
                                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                                    .on_hover_text("Hapus semua riwayat")
                                    .clicked()
                                {
                                    action = HistoryAction::ClearAll;
                                }
                            }
                        });
                    });

                    ui.add_space(12.0);

                    if data.entries.is_empty() {
                        Frame::NONE
                            .fill(group_bg)
                            .corner_radius(CornerRadius::same(16))
                            .inner_margin(Margin::symmetric(16, 28))
                            .show(ui, |ui| {
                                ui.set_width((inner_w - 32.0).max(200.0));
                                ui.vertical_centered(|ui| {
                                    ui.spacing_mut().item_spacing.y = 10.0;
                                    let (ic, _) =
                                        ui.allocate_exact_size(vec2(44.0, 44.0), Sense::hover());
                                    ui.painter().circle_filled(ic.center(), 22.0, tonal_bg);
                                    paint_icon(
                                        ui.painter(),
                                        Rect::from_center_size(ic.center(), vec2(20.0, 20.0)),
                                        IconKind::History,
                                        text_secondary,
                                    );
                                    ui.label(
                                        RichText::new("Belum ada riwayat")
                                            .size(14.0)
                                            .color(text_secondary),
                                    );
                                });
                            });
                    } else {
                        let max_list_h =
                            (screen.height() - safe_bottom - 200.0).clamp(180.0, 440.0);
                        Frame::NONE
                            .fill(group_bg)
                            .corner_radius(CornerRadius::same(16))
                            .inner_margin(Margin::symmetric(0, 4))
                            .show(ui, |ui| {
                                ui.set_width(inner_w);
                                android_smooth_scroll_vertical(
                                    ui,
                                    "simpan_android_history_scroll",
                                    Some(max_list_h),
                                    [false, true],
                                    Some(group_bg),
                                    |ui| {
                                        ui.spacing_mut().item_spacing = vec2(0.0, 0.0);
                                        let total = data.entries.len();
                                        for (idx, entry) in data.entries.iter().enumerate() {
                                            let row_act = show_history_flyout_row(
                                                ui,
                                                palette,
                                                entry,
                                                inner_w,
                                                tonal_bg,
                                                text_secondary,
                                                thumbnails,
                                                proxy_url,
                                                runtime,
                                            );
                                            if !matches!(row_act, HistoryAction::None) {
                                                action = row_act;
                                            }
                                            if idx + 1 < total {
                                                paint_horizontal_divider(
                                                    ui,
                                                    inner_w,
                                                    divider_color,
                                                );
                                            }
                                        }
                                    },
                                );
                            });
                    }

                    ui.add_space(layout.bottom_pad);
                });
        });

    action
}

fn paint_horizontal_divider(ui: &mut Ui, width: f32, color: Color32) {
    let (rect, _) = ui.allocate_exact_size(vec2(width, 1.0), Sense::hover());
    ui.painter().rect_filled(rect, CornerRadius::ZERO, color);
}

#[allow(clippy::too_many_arguments)]
fn show_history_flyout_row(
    ui: &mut Ui,
    palette: &SimpanPalette,
    entry: &HistoryEntry,
    flyout_w: f32,
    row_trash_bg: Color32,
    trash_color: Color32,
    thumbnails: &mut ThumbnailCache,
    proxy_url: Option<&str>,
    runtime: &tokio::runtime::Handle,
) -> HistoryAction {
    let mut action = HistoryAction::None;

    const THUMB_W: f32 = 72.0;
    const THUMB_H: f32 = 42.0;
    const ROW_H: f32 = 58.0;
    const DEL_BTN_W: f32 = 30.0;

    let (row_rect, _) = ui.allocate_exact_size(vec2(flyout_w, ROW_H), Sense::hover());
    let clip = ui.clip_rect();
    if row_rect.bottom() < clip.top() - 180.0 || row_rect.top() > clip.bottom() + 180.0 {
        return HistoryAction::None;
    }

    // Area klik utama (thumbnail + judul + URL), tidak tumpang tindih dengan tombol hapus kanan
    let main_rect = Rect::from_min_max(
        row_rect.min,
        pos2(row_rect.right() - DEL_BTN_W - 18.0, row_rect.bottom()),
    );
    let main_resp = ui.interact(
        main_rect,
        Id::new(("simpan_hist_row", entry.id.as_str())),
        Sense::click(),
    );

    if main_resp.hovered() {
        ui.painter()
            .rect_filled(row_rect, CornerRadius::ZERO, palette.surface_hover);
    }

    // 1. Thumbnail kiri 72×42 (rounded 4px, center-crop UniformToFill)
    let thumb_rect = Rect::from_min_size(
        pos2(row_rect.left() + 10.0, row_rect.center().y - THUMB_H * 0.5),
        vec2(THUMB_W, THUMB_H),
    );
    ui.painter()
        .rect_filled(thumb_rect, CornerRadius::same(4), palette.surface_subtle);

    let tex = entry
        .thumbnail_url
        .as_deref()
        .and_then(|url| thumbnails.get_or_request(url, proxy_url, runtime, ui.ctx()));
    if let Some(handle) = tex {
        let uv = cover_uv_rect(handle.size(), THUMB_W, THUMB_H);
        ui.painter().add(egui::Shape::Rect(
            RectShape::filled(thumb_rect, CornerRadius::same(4), Color32::WHITE)
                .with_texture(handle.id(), uv),
        ));
    } else {
        let is_photo_entry = entry.output_path.as_deref().is_some_and(|p| {
            let lower = p.to_ascii_lowercase();
            lower.ends_with(".jpg")
                || lower.ends_with(".jpeg")
                || lower.ends_with(".png")
                || lower.ends_with(".webp")
        });
        let fallback = if is_audio_preset(&entry.preset) {
            IconKind::Music
        } else if is_photo_entry {
            IconKind::Photo
        } else {
            IconKind::Film
        };
        paint_icon(
            ui.painter(),
            Rect::from_center_size(thumb_rect.center(), vec2(18.0, 18.0)),
            fallback,
            palette.text_muted,
        );
    }

    // 2. Tengah: Judul + URL aksen (persis tampilan flyout Video+Downloader)
    let text_left = thumb_rect.right() + 10.0;
    let text_w = (main_rect.right() - text_left - 6.0).max(100.0);
    let text_box = Rect::from_min_size(pos2(text_left, row_rect.top() + 9.0), vec2(text_w, 40.0));
    ui.scope_builder(
        egui::UiBuilder::new()
            .max_rect(text_box)
            .layout(Layout::top_down(Align::LEFT)),
        |ui| {
            ui.spacing_mut().item_spacing.y = 4.0;
            ui.add(
                egui::Label::new(
                    RichText::new(&entry.title)
                        .size(13.5)
                        .color(palette.text_primary),
                )
                .truncate()
                .selectable(false),
            );
            ui.add(
                egui::Label::new(RichText::new(&entry.url).size(12.0).color(palette.accent))
                    .truncate()
                    .selectable(false),
            );
        },
    );

    if main_resp
        .on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_text(format!("{}\n{}", entry.title, entry.url))
        .clicked()
    {
        action = HistoryAction::SelectUrl(entry.url.clone());
    }

    // 3. Kanan: Tombol hapus satuan (Regular_TrashCan dalam kotak lembut)
    let del_rect = Rect::from_center_size(
        pos2(row_rect.right() - 24.0, row_rect.center().y),
        vec2(DEL_BTN_W, DEL_BTN_W),
    );
    ui.painter()
        .rect_filled(del_rect, CornerRadius::same(7), row_trash_bg);
    ui.scope_builder(egui::UiBuilder::new().max_rect(del_rect), |ui| {
        if colored_icon_button(
            ui,
            IconKind::Trash,
            DEL_BTN_W,
            14.5,
            trash_color,
            palette.danger_soft,
            "Hapus dari riwayat",
            true,
        )
        .clicked()
        {
            action = HistoryAction::DeleteEntry(entry.id.clone());
        }
    });

    action
}
