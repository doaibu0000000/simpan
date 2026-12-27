//! Modal panduan 7 platform media sosial publik yang didukung Simpan beserta contoh tautan.

use egui::{
    vec2, Align, Area, Color32, Context, CornerRadius, Frame, Id, Key, Layout, Margin, Order, Rect,
    RichText, Sense, Stroke,
};

use crate::core::models::Platform;
use crate::ui::android_ui::{
    android_safe_bottom, android_smooth_scroll_vertical, modern_dialog_layout,
};
use crate::ui::icons::{paint_icon, IconKind};
use crate::ui::theme::SimpanPalette;

/// Aksi hasil interaksi pada modal 7 Platform Didukung.
pub enum PlatformsAction {
    None,
    Close,
    TryExample(String),
}

struct PlatformDetail {
    platform: Platform,
    example: &'static str,
}

const PLATFORM_DETAILS: [PlatformDetail; 7] = [
    PlatformDetail {
        platform: Platform::TikTok,
        example: "https://www.tiktok.com/@creator/video/7345678901234567890",
    },
    PlatformDetail {
        platform: Platform::YouTube,
        example: "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
    },
    PlatformDetail {
        platform: Platform::Instagram,
        example: "https://www.instagram.com/reel/Cx9AbC12345/",
    },
    PlatformDetail {
        platform: Platform::Facebook,
        example: "https://www.facebook.com/reel/987654321098765",
    },
    PlatformDetail {
        platform: Platform::X,
        example: "https://x.com/rustlang/status/1890123456789012345",
    },
    PlatformDetail {
        platform: Platform::Pinterest,
        example: "https://www.pinterest.com/pin/1234567890123456/",
    },
    PlatformDetail {
        platform: Platform::Threads,
        example: "https://www.threads.com/@simpan/post/CuX_uyAB012",
    },
];

fn android_platform_short_desc(platform: Platform) -> &'static str {
    match platform {
        Platform::TikTok => "Video & audio",
        Platform::YouTube => "Video, Shorts & playlist",
        Platform::Instagram => "Reels & carousel",
        Platform::Facebook => "Watch & Reels",
        Platform::X => "Video & GIF",
        Platform::Pinterest => "Pin foto, video & GIF",
        Platform::Threads => "Video & multi-media",
    }
}

/// Merender dialog daftar 7 platform didukung modern terpadu.
pub fn show_platforms_modal(ctx: &Context, palette: &SimpanPalette, open: bool) -> PlatformsAction {
    if !open {
        return PlatformsAction::None;
    }

    let mut action = PlatformsAction::None;
    let sheet_bg = Color32::from_rgb(0x13, 0x16, 0x1C);
    let sheet_rim = Color32::from_rgb(0x5E, 0x68, 0x7C);
    let group_bg = Color32::from_rgb(0x1C, 0x20, 0x29);
    let tonal_bg = Color32::from_rgb(0x25, 0x2A, 0x35);
    let tonal_pressed = Color32::from_rgb(0x32, 0x39, 0x48);
    let divider_col = Color32::from_rgb(0x2A, 0x30, 0x3D);
    let text_primary = Color32::from_rgb(0xF3, 0xF4, 0xF6);
    let text_secondary = Color32::from_rgb(0xA1, 0xAB, 0xB8);

    let screen = ctx.content_rect();
    let safe_bottom = android_safe_bottom(ctx);

    Area::new(Id::new("simpan_platforms_sheet_scrim"))
        .order(Order::Middle)
        .fixed_pos(screen.min)
        .interactable(true)
        .show(ctx, |ui| {
            let (rect, resp) = ui.allocate_exact_size(screen.size(), Sense::click());
            ui.painter()
                .rect_filled(rect, CornerRadius::ZERO, Color32::from_black_alpha(155));
            if resp.clicked() {
                action = PlatformsAction::Close;
            }
        });

    if ctx.input(|i| i.key_pressed(Key::Escape)) {
        action = PlatformsAction::Close;
    }

    let layout = modern_dialog_layout(screen, safe_bottom, 520.0);
    let inner_w = layout.inner_width;
    let pad_h = if cfg!(target_os = "android") { 16 } else { 20 };

    Area::new(Id::new("simpan_platforms_sheet"))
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

                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new("Platform didukung")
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
                                .clicked()
                            {
                                action = PlatformsAction::Close;
                            }
                        });
                    });

                    ui.add_space(10.0);

                    let max_scroll_h = (screen.height() - safe_bottom - 180.0).clamp(
                        220.0,
                        if cfg!(target_os = "android") {
                            460.0
                        } else {
                            520.0
                        },
                    );
                    android_smooth_scroll_vertical(
                        ui,
                        "simpan_android_platforms_scroll",
                        Some(max_scroll_h),
                        [false, true],
                        Some(sheet_bg),
                        |ui| {
                            Frame::NONE
                                .fill(group_bg)
                                .corner_radius(CornerRadius::same(16))
                                .inner_margin(Margin::symmetric(14, 4))
                                .show(ui, |ui| {
                                    ui.set_width((inner_w - 28.0).max(200.0));
                                    ui.spacing_mut().item_spacing.y = 0.0;
                                    for (idx, item) in PLATFORM_DETAILS.iter().enumerate() {
                                        ui.add_space(10.0);
                                        ui.horizontal(|ui| {
                                            ui.set_min_height(40.0);
                                            let left_w = (ui.available_width() - 78.0).max(140.0);
                                            ui.vertical(|ui| {
                                                ui.set_width(left_w);
                                                ui.spacing_mut().item_spacing.y = 2.0;
                                                ui.horizontal(|ui| {
                                                    ui.spacing_mut().item_spacing.x = 8.0;
                                                    let (dot_r, _) = ui.allocate_exact_size(
                                                        vec2(8.0, 14.0),
                                                        Sense::hover(),
                                                    );
                                                    ui.painter().circle_filled(
                                                        dot_r.center(),
                                                        4.0,
                                                        palette.platform_color(item.platform),
                                                    );
                                                    ui.label(
                                                        RichText::new(item.platform.display_name())
                                                            .size(14.5)
                                                            .strong()
                                                            .color(text_primary),
                                                    );
                                                });
                                                ui.label(
                                                    RichText::new(android_platform_short_desc(
                                                        item.platform,
                                                    ))
                                                    .size(12.5)
                                                    .color(text_secondary),
                                                );
                                            });

                                            ui.with_layout(
                                                Layout::right_to_left(Align::Center),
                                                |ui| {
                                                    let btn = egui::Button::new(
                                                        RichText::new("Coba")
                                                            .size(13.0)
                                                            .color(text_primary),
                                                    )
                                                    .fill(tonal_bg)
                                                    .stroke(Stroke::NONE)
                                                    .corner_radius(CornerRadius::same(14))
                                                    .min_size(vec2(62.0, 34.0));
                                                    if ui
                                                        .add(btn)
                                                        .on_hover_cursor(
                                                            egui::CursorIcon::PointingHand,
                                                        )
                                                        .clicked()
                                                    {
                                                        action = PlatformsAction::TryExample(
                                                            item.example.to_string(),
                                                        );
                                                    }
                                                },
                                            );
                                        });
                                        ui.add_space(10.0);
                                        if idx + 1 < PLATFORM_DETAILS.len() {
                                            let (div, _) = ui.allocate_exact_size(
                                                vec2(ui.available_width(), 1.0),
                                                Sense::hover(),
                                            );
                                            ui.painter().rect_filled(
                                                div,
                                                CornerRadius::ZERO,
                                                divider_col,
                                            );
                                        }
                                    }
                                });
                        },
                    );

                    ui.add_space(layout.bottom_pad);
                });
        });

    action
}
