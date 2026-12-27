//! Backend render CPU murni Rust untuk Windows (Win32 GDI `SetDIBitsToDevice` + `winit` + `egui-winit`).
//!
//! Menghapus kebutuhan konteks OpenGL (`glow` / `glutin` / WGL) di Windows sehingga driver GPU
//! 3D desktop seperti `nvoglv64.dll` (~38 MB) dan `nvgpucomp64.dll` (~32 MB) beserta buffer
//! command/VRAM driver (~55 MB) **tidak pernah dimuat** ke dalam proses Simpan.

use std::ffi::c_void;
use std::sync::Arc;
use std::time::{Duration, Instant};

use egui::{Context, ViewportId};
use winit::application::ApplicationHandler;
use winit::dpi::LogicalSize;
use winit::event::WindowEvent;
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
use winit::window::{Icon, Window, WindowAttributes, WindowId};

use crate::ui::image_decode::decode_rgba_image;
use crate::ui::software_renderer::{
    collect_primitive_digests, compute_dirty_region_px, DirtyRegion, SoftwareRenderer,
};
use crate::ui::SimpanApp;

// ---------------------------------------------------------------------------
// FFI Win32 minimal (gdi32, user32, dwmapi, kernel32) — 0 crate tambahan
// ---------------------------------------------------------------------------

#[repr(C)]
struct BitmapInfoHeader {
    bi_size: u32,
    bi_width: i32,
    bi_height: i32,
    bi_planes: u16,
    bi_bit_count: u16,
    bi_compression: u32,
    bi_size_image: u32,
    bi_x_pels_per_meter: i32,
    bi_y_pels_per_meter: i32,
    bi_clr_used: u32,
    bi_clr_important: u32,
}

#[link(name = "user32")]
extern "system" {
    fn GetDC(hwnd: isize) -> isize;
    fn ReleaseDC(hwnd: isize, hdc: isize) -> i32;
}

#[link(name = "gdi32")]
extern "system" {
    fn SetDIBitsToDevice(
        hdc: isize,
        x_dest: i32,
        y_dest: i32,
        w: u32,
        h: u32,
        x_src: i32,
        y_src: i32,
        start_scan: u32,
        c_lines: u32,
        lpv_bits: *const c_void,
        lpbmi: *const BitmapInfoHeader,
        color_use: u32,
    ) -> i32;
}

#[link(name = "dwmapi")]
extern "system" {
    fn DwmSetWindowAttribute(
        hwnd: isize,
        dw_attribute: u32,
        pv_attribute: *const c_void,
        cb_attribute: u32,
    ) -> i32;
}

#[link(name = "kernel32")]
extern "system" {
    fn GetCurrentProcess() -> isize;
    fn GetProcessHeap() -> isize;
    fn HeapCompact(h_heap: isize, dw_flags: u32) -> usize;
    fn SetProcessWorkingSetSize(
        h_process: isize,
        dw_minimum_working_set_size: usize,
        dw_maximum_working_set_size: usize,
    ) -> i32;
}

fn hwnd_of(window: &Window) -> Option<isize> {
    match window.window_handle().ok()?.as_raw() {
        RawWindowHandle::Win32(h) => Some(h.hwnd.get()),
        _ => None,
    }
}

/// Menyelaraskan warna titlebar Windows 10/11 (gelap atau terang) sesuai tema Simpan.
fn apply_win32_dark_titlebar(window: &Window, dark: bool) {
    let Some(hwnd) = hwnd_of(window) else {
        return;
    };
    let val: i32 = i32::from(dark);
    unsafe {
        // DWMWA_USE_IMMERSIVE_DARK_MODE = 20 (Win11 & Win10 20H1+), fallback 19 (Win10 1903)
        let hr = DwmSetWindowAttribute(hwnd, 20, (&val as *const i32).cast(), 4);
        if hr < 0 {
            let _ = DwmSetWindowAttribute(hwnd, 19, (&val as *const i32).cast(), 4);
        }
    }
}

/// Menyalin framebuffer BGRA top-down langsung ke DC jendela Win32 tanpa GPU driver.
fn present_bgra_to_hwnd(window: &Window, width: usize, height: usize, pixels: &[[u8; 4]]) {
    if width == 0 || height == 0 || pixels.len() < width * height {
        return;
    }
    let Some(hwnd) = hwnd_of(window) else {
        return;
    };
    let bmi = BitmapInfoHeader {
        bi_size: std::mem::size_of::<BitmapInfoHeader>() as u32,
        bi_width: width as i32,
        bi_height: -(height as i32), // top-down DIB
        bi_planes: 1,
        bi_bit_count: 32,
        bi_compression: 0, // BI_RGB
        bi_size_image: 0,
        bi_x_pels_per_meter: 0,
        bi_y_pels_per_meter: 0,
        bi_clr_used: 0,
        bi_clr_important: 0,
    };
    unsafe {
        let hdc = GetDC(hwnd);
        if hdc != 0 {
            let _ = SetDIBitsToDevice(
                hdc,
                0,
                0,
                width as u32,
                height as u32,
                0,
                0,
                0,
                height as u32,
                pixels.as_ptr().cast(),
                &bmi,
                0, // DIB_RGB_COLORS
            );
            let _ = ReleaseDC(hwnd, hdc);
        }
    }
}

/// Menyalin hanya area kotak kotor (`[rx0, ry0, rx1, ry1]`) ke DC jendela Win32
/// agar animasi lokal (seperti orbit 124 dp) mentransfer ~64 KB alih-alih 2,6 MB per frame.
fn present_bgra_region_to_hwnd(
    window: &Window,
    width: usize,
    height: usize,
    pixels: &[[u8; 4]],
    region: [i32; 4],
) {
    if width == 0 || height == 0 || pixels.len() < width * height {
        return;
    }
    let rx0 = region[0].clamp(0, width as i32) as usize;
    let ry0 = region[1].clamp(0, height as i32) as usize;
    let rx1 = region[2].clamp(0, width as i32) as usize;
    let ry1 = region[3].clamp(0, height as i32) as usize;
    let rw = rx1.saturating_sub(rx0);
    let rh = ry1.saturating_sub(ry0);
    if rw == 0 || rh == 0 {
        return;
    }
    let Some(hwnd) = hwnd_of(window) else {
        return;
    };
    let bmi = BitmapInfoHeader {
        bi_size: std::mem::size_of::<BitmapInfoHeader>() as u32,
        bi_width: width as i32,
        bi_height: -(rh as i32),
        bi_planes: 1,
        bi_bit_count: 32,
        bi_compression: 0,
        bi_size_image: 0,
        bi_x_pels_per_meter: 0,
        bi_y_pels_per_meter: 0,
        bi_clr_used: 0,
        bi_clr_important: 0,
    };
    let start_offset = ry0 * width;
    unsafe {
        let hdc = GetDC(hwnd);
        if hdc != 0 {
            let _ = SetDIBitsToDevice(
                hdc,
                rx0 as i32,
                ry0 as i32,
                rw as u32,
                rh as u32,
                rx0 as i32,
                0,
                0,
                rh as u32,
                pixels.as_ptr().add(start_offset).cast(),
                &bmi,
                0,
            );
            let _ = ReleaseDC(hwnd, hdc);
        }
    }
}

/// Memadatkan segmen heap Windows yang sudah dibebaskan lalu mengembalikan halaman RAM
/// sementara hasil startup/unduhan kembali ke OS agar Task Manager selalu seramping mungkin.
fn trim_process_working_set() {
    unsafe {
        let heap = GetProcessHeap();
        if heap != 0 {
            let _ = HeapCompact(heap, 0);
        }
        let _ = SetProcessWorkingSetSize(GetCurrentProcess(), usize::MAX, usize::MAX);
    }
}

// ---------------------------------------------------------------------------
// Host Jendela `winit` + `egui-winit` Tanpa GPU Driver
// ---------------------------------------------------------------------------

#[derive(Debug)]
enum UserEvent {
    RequestRepaint { delay: Duration },
}

struct WindowsSoftwareHost {
    proxy: EventLoopProxy<UserEvent>,
    icon_png: &'static [u8],
    window: Option<Arc<Window>>,
    egui_ctx: Context,
    egui_state: Option<egui_winit::State>,
    app: Option<SimpanApp>,
    renderer: SoftwareRenderer,
    last_prim_digests: Vec<(u64, [i32; 4])>,
    last_bg_rgb: [u8; 3],
    force_full_present: bool,
    next_repaint: Option<Instant>,
    last_dark_titlebar: Option<bool>,
    memory_trim_at: Option<Instant>,
    was_active_work: bool,
}

impl WindowsSoftwareHost {
    fn new(proxy: EventLoopProxy<UserEvent>, icon_png: &'static [u8]) -> Self {
        let egui_ctx = Context::default();
        let repaint_proxy = proxy.clone();
        egui_ctx.set_request_repaint_callback(move |info| {
            let _ = repaint_proxy.send_event(UserEvent::RequestRepaint { delay: info.delay });
        });

        Self {
            proxy,
            icon_png,
            window: None,
            egui_ctx,
            egui_state: None,
            app: None,
            renderer: SoftwareRenderer::new(),
            last_prim_digests: Vec::new(),
            last_bg_rgb: [0, 0, 0],
            force_full_present: true,
            next_repaint: None,
            last_dark_titlebar: None,
            memory_trim_at: Some(Instant::now() + Duration::from_secs(2)),
            was_active_work: false,
        }
    }

    fn schedule_memory_trim(&mut self, delay: Duration) {
        let target = Instant::now() + delay;
        self.memory_trim_at = Some(match self.memory_trim_at {
            Some(prev) => prev.min(target),
            None => target,
        });
    }

    fn schedule_repaint(&mut self, delay: Duration) {
        if delay.is_zero() {
            self.next_repaint = None;
            if let Some(window) = &self.window {
                window.request_redraw();
            }
        } else {
            let target = Instant::now() + delay;
            self.next_repaint = Some(match self.next_repaint {
                Some(prev) => prev.min(target),
                None => target,
            });
        }
    }

    fn render_frame(&mut self) {
        let (Some(window), Some(egui_state), Some(app)) = (
            self.window.as_ref(),
            self.egui_state.as_mut(),
            self.app.as_mut(),
        ) else {
            return;
        };

        let size = window.inner_size();
        if size.width == 0 || size.height == 0 {
            return;
        }

        let raw_input = egui_state.take_egui_input(window);
        let full_output = self.egui_ctx.run(raw_input, |ctx| {
            app.render_ui(ctx);
        });

        let is_dark = app.is_dark_theme();
        if self.last_dark_titlebar != Some(is_dark) {
            apply_win32_dark_titlebar(window, is_dark);
            self.last_dark_titlebar = Some(is_dark);
        }

        egui_state.handle_platform_output(window, full_output.platform_output);

        for (id, delta) in &full_output.textures_delta.set {
            self.renderer.apply_texture_delta(*id, delta);
        }

        let pixels_per_point = full_output.pixels_per_point;
        let clipped_primitives = self
            .egui_ctx
            .tessellate(full_output.shapes, pixels_per_point);

        let w = size.width as usize;
        let h = size.height as usize;
        let bg_rgb = app.bg_canvas_rgb();
        let resized_fb = self.renderer.width != w || self.renderer.height != h;
        if resized_fb {
            self.renderer.resize(w, h);
            self.force_full_present = true;
            self.last_prim_digests.clear();
        }

        let cur_digests =
            collect_primitive_digests(&clipped_primitives, pixels_per_point, w as i32, h as i32);
        let dirty_region = if self.force_full_present
            || self.last_prim_digests.is_empty()
            || self.last_bg_rgb != bg_rgb
        {
            DirtyRegion::Full
        } else {
            compute_dirty_region_px(
                &self.last_prim_digests,
                &cur_digests,
                &clipped_primitives,
                &full_output.textures_delta.set,
                pixels_per_point,
                w as i32,
                h as i32,
            )
        };

        match dirty_region {
            DirtyRegion::Full => {
                self.renderer
                    .paint_primitives(&clipped_primitives, pixels_per_point, bg_rgb);
                present_bgra_to_hwnd(window, w, h, &self.renderer.framebuffer);
            }
            DirtyRegion::Partial(reg) => {
                self.renderer.paint_primitives_region(
                    &clipped_primitives,
                    pixels_per_point,
                    bg_rgb,
                    reg,
                );
                present_bgra_region_to_hwnd(window, w, h, &self.renderer.framebuffer, reg);
            }
            DirtyRegion::Clean => {
                // Framebuffer sudah mutakhir; salin ulang bila OS memicu WM_PAINT / PrintWindow.
                present_bgra_to_hwnd(window, w, h, &self.renderer.framebuffer);
            }
        }

        self.last_prim_digests = cur_digests;
        self.last_bg_rgb = bg_rgb;
        self.force_full_present = false;

        for id in &full_output.textures_delta.free {
            self.renderer.free_texture(*id);
        }

        let active_now = app.has_active_work();
        let explicit_trim = app.take_memory_trim_request();

        if let Some(vp) = full_output.viewport_output.get(&ViewportId::ROOT) {
            if vp.repaint_delay.is_zero() {
                window.request_redraw();
            } else if vp.repaint_delay < Duration::from_secs(3600) {
                self.schedule_repaint(vp.repaint_delay);
            }
        }

        if explicit_trim || (self.was_active_work && !active_now) {
            self.schedule_memory_trim(Duration::from_millis(2500));
        } else if !active_now && self.memory_trim_at.is_none() {
            self.memory_trim_at = Some(Instant::now() + Duration::from_millis(3500));
        }
        self.was_active_work = active_now;
    }
}

impl ApplicationHandler<UserEvent> for WindowsSoftwareHost {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }

        let mut attrs = WindowAttributes::default()
            .with_title("Simpan")
            .with_inner_size(LogicalSize::new(860.0_f64, 760.0_f64))
            .with_min_inner_size(LogicalSize::new(640.0_f64, 540.0_f64));

        if let Ok((w, h, rgba)) = decode_rgba_image(self.icon_png, None) {
            if let Ok(icon) = Icon::from_rgba(rgba, w, h) {
                attrs = attrs.with_window_icon(Some(icon));
            }
        }

        let window = Arc::new(
            event_loop
                .create_window(attrs)
                .expect("gagal membuat jendela utama Simpan"),
        );

        let app = SimpanApp::new_with_context(self.egui_ctx.clone());
        let is_dark = app.is_dark_theme();
        apply_win32_dark_titlebar(&window, is_dark);
        self.last_dark_titlebar = Some(is_dark);

        let egui_state = egui_winit::State::new(
            self.egui_ctx.clone(),
            ViewportId::ROOT,
            &window,
            Some(window.scale_factor() as f32),
            None,
            Some(2048),
        );

        window.request_redraw();
        self.window = Some(window);
        self.egui_state = Some(egui_state);
        self.app = Some(app);
        let _ = &self.proxy;
    }

    fn user_event(&mut self, _event_loop: &ActiveEventLoop, event: UserEvent) {
        match event {
            UserEvent::RequestRepaint { delay } => self.schedule_repaint(delay),
        }
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        _window_id: WindowId,
        event: WindowEvent,
    ) {
        if matches!(event, WindowEvent::CloseRequested) {
            if let Some(app) = self.app.as_mut() {
                app.shutdown();
            }
            event_loop.exit();
            return;
        }

        let mut needs_redraw = false;
        let mut trimmed_on_minimize = false;

        if let (Some(window), Some(egui_state)) = (self.window.as_ref(), self.egui_state.as_mut()) {
            let resp = egui_state.on_window_event(window, &event);
            if resp.repaint {
                needs_redraw = true;
            }
            match &event {
                WindowEvent::Resized(new_size) => {
                    if new_size.width == 0 || new_size.height == 0 {
                        trimmed_on_minimize = true;
                    } else {
                        self.force_full_present = true;
                        needs_redraw = true;
                    }
                }
                WindowEvent::ScaleFactorChanged { .. } | WindowEvent::Focused(_) => {
                    self.force_full_present = true;
                    needs_redraw = true;
                }
                WindowEvent::RedrawRequested => {
                    self.render_frame();
                    return;
                }
                _ => {}
            }
        }

        if trimmed_on_minimize {
            self.renderer.release_framebuffer();
            self.last_prim_digests.clear();
            self.force_full_present = true;
            if let Some(app) = self.app.as_mut() {
                let _ = app.compact_idle_caches();
            }
            trim_process_working_set();
        }
        if needs_redraw {
            if let Some(window) = &self.window {
                window.request_redraw();
            }
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        let now = Instant::now();

        if let Some(trim_at) = self.memory_trim_at {
            if now >= trim_at {
                self.memory_trim_at = None;
                let still_active = self.app.as_ref().is_some_and(SimpanApp::has_active_work);
                if !still_active {
                    let evicted_textures = self
                        .app
                        .as_mut()
                        .is_some_and(SimpanApp::compact_idle_caches);
                    if evicted_textures {
                        if let Some(window) = &self.window {
                            window.request_redraw();
                        }
                        self.schedule_memory_trim(Duration::from_millis(400));
                    } else {
                        if self.next_repaint.is_none() {
                            self.renderer.release_framebuffer();
                            self.last_prim_digests.clear();
                            self.force_full_present = true;
                        }
                        trim_process_working_set();
                    }
                }
            }
        }

        if let Some(due) = self.next_repaint {
            if now >= due {
                self.next_repaint = None;
                if let Some(window) = &self.window {
                    window.request_redraw();
                }
            }
        }

        let wake = match (self.next_repaint, self.memory_trim_at) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };

        if let Some(t) = wake {
            event_loop.set_control_flow(ControlFlow::WaitUntil(t));
        } else {
            event_loop.set_control_flow(ControlFlow::Wait);
        }
    }
}

/// Menjalankan aplikasi desktop Simpan di Windows menggunakan backend CPU Win32 GDI murni
/// (tanpa OpenGL / tanpa driver GPU 3D di memori).
pub fn run_windows_app(icon_png: &'static [u8]) -> Result<(), String> {
    let event_loop = EventLoop::<UserEvent>::with_user_event()
        .build()
        .map_err(|err| format!("Gagal memulai event loop Windows: {err}"))?;
    let proxy = event_loop.create_proxy();
    let mut host = WindowsSoftwareHost::new(proxy, icon_png);
    event_loop
        .run_app(&mut host)
        .map_err(|err| format!("Event loop Windows berhenti dengan galat: {err}"))?;

    if let Some(mut app) = host.app.take() {
        app.shutdown();
    }
    Ok(())
}
