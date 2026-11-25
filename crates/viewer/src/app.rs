//! The viewer window: shows the remote screen and turns local input into protocol messages.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use lampodesk_proto as proto;
use tokio::sync::mpsc::UnboundedSender;
use winit::application::ApplicationHandler;
use winit::dpi::{PhysicalPosition, PhysicalSize};
use winit::event::{ElementState, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::window::{CustomCursor, Window, WindowId};

use crate::decode::Frame;
use crate::input;
use crate::pipeline::Shared;
use crate::render::Renderer;

/// Messages from the other threads to the window.
pub enum UiEvent {
    /// A new picture is waiting in [`Shared`].
    Frame,
    Cursor(proto::CursorShape),
    /// Connection status for the title bar.
    Status(String),
    /// A short-lived message for the title bar (file transfer progress and results).
    Notice(String),
    /// The session is over; show the reason and close.
    Quit(String),
}

/// Local input headed for the host.
pub enum Outgoing {
    /// Loss-tolerant: pointer motion.
    Pointer(proto::Body),
    /// Must arrive, in order: buttons, wheel, keys.
    Control(proto::Body),
    /// A file dropped on the window, to be sent to the host.
    File(std::path::PathBuf),
}

pub struct Options {
    pub title: String,
    /// Where local input goes. `None` makes the window view-only.
    pub input: Option<UnboundedSender<Outgoing>>,
    /// Keep the session open but send no mouse or keyboard input.
    pub view_only: bool,
    /// Save the Nth presented picture as a PNG (used by tests to check what is on screen).
    pub snapshot: Option<(PathBuf, u64)>,
    /// Test hook: once the picture is up, send this file to the host.
    pub test_send_file: Option<std::path::PathBuf>,
    /// Test hook: once the picture is up, move the remote pointer to this normalised position.
    pub test_pointer: Option<(f32, f32)>,
    /// Close the window after this many presented pictures.
    pub exit_after: Option<u64>,
}

const STATS_INTERVAL: Duration = Duration::from_secs(2);

#[derive(Default)]
struct Stats {
    frames: u32,
    decode_ms: f32,
    /// Arrival of the last packet → picture handed to the GPU.
    local_ms: f32,
    /// Capture on the host → picture handed to the GPU here. Needs the clock offset.
    end_to_end_ms: f32,
    end_to_end_samples: u32,
}

struct App {
    options: Options,
    shared: Arc<Shared>,
    window: Option<Arc<Window>>,
    renderer: Option<Renderer>,
    status: String,
    notice: String,
    /// Last pointer position over the picture, normalised to 0..1.
    pointer: Option<(f32, f32)>,
    /// Keys currently held, so they can be released if the window loses focus.
    held_keys: HashSet<u32>,
    held_buttons: HashSet<i32>,
    presented: u64,
    stats: Stats,
    stats_since: Instant,
    stats_line: String,
    exit_reason: Option<String>,
}

pub fn event_loop() -> anyhow::Result<EventLoop<UiEvent>> {
    Ok(EventLoop::<UiEvent>::with_user_event().build()?)
}

/// Runs the window until it is closed. Returns the reason the session ended, if the session (not
/// the user) ended it.
pub fn run(event_loop: EventLoop<UiEvent>, options: Options, shared: Arc<Shared>) -> anyhow::Result<Option<String>> {
    event_loop.set_control_flow(ControlFlow::Wait);
    let mut app = App {
        status: options.title.clone(),
        notice: String::new(),
        options,
        shared,
        window: None,
        renderer: None,
        pointer: None,
        held_keys: HashSet::new(),
        held_buttons: HashSet::new(),
        presented: 0,
        stats: Stats::default(),
        stats_since: Instant::now(),
        stats_line: String::new(),
        exit_reason: None,
    };
    event_loop.run_app(&mut app)?;
    Ok(app.exit_reason)
}

/// A wake-up handle for the decode thread.
pub fn frame_waker(proxy: EventLoopProxy<UiEvent>) -> impl Fn() {
    move || {
        let _ = proxy.send_event(UiEvent::Frame);
    }
}

impl App {
    fn send(&self, message: Outgoing) {
        if self.options.view_only {
            return;
        }
        if let Some(tx) = &self.options.input {
            let _ = tx.send(message);
        }
    }

    fn update_title(&self) {
        if let Some(window) = &self.window {
            let mut title = format!("lampodesk — {}", self.status);
            if !self.stats_line.is_empty() {
                title.push_str(" — ");
                title.push_str(&self.stats_line);
            }
            if !self.notice.is_empty() {
                title.push_str(" — ");
                title.push_str(&self.notice);
            }
            window.set_title(&title);
        }
    }

    /// Converts a window position to a position on the remote screen, if it is over the picture.
    fn to_remote(&self, position: PhysicalPosition<f64>) -> Option<(f32, f32)> {
        let (x, y, w, h) = self.renderer.as_ref()?.picture_rect()?;
        if w <= 0.0 || h <= 0.0 {
            return None;
        }
        let (nx, ny) = ((position.x - x) / w, (position.y - y) / h);
        ((0.0..=1.0).contains(&nx) && (0.0..=1.0).contains(&ny)).then_some((nx as f32, ny as f32))
    }

    /// Releases everything that is held down on the host. Without this, switching away from the
    /// window mid-chord (Alt+Tab being the classic) leaves the remote modifier stuck.
    fn release_all(&mut self) {
        for usb in std::mem::take(&mut self.held_keys) {
            self.send(Outgoing::Control(proto::Body::Key(proto::Key { usb, down: false })));
        }
        let (x, y) = self.pointer.unwrap_or((0.5, 0.5));
        for button in std::mem::take(&mut self.held_buttons) {
            self.send(Outgoing::Control(proto::Body::MouseButton(proto::MouseButton { button, down: false, x, y })));
        }
    }

    fn present_latest(&mut self, event_loop: &ActiveEventLoop) {
        let Some(renderer) = self.renderer.as_mut() else { return };
        let first = renderer.picture_size().is_none();
        let shared = &self.shared;
        // Several wake-ups can be queued for one picture; the extra ones find nothing to show.
        let Some(decoded) = renderer.render_latest(|| shared.take_frame()) else { return };
        self.presented += 1;

        if first {
            self.fit_window_to(decoded.frame.width, decoded.frame.height);
        }

        self.stats.frames += 1;
        self.stats.decode_ms += decoded.decode_ms;
        self.stats.local_ms += decoded.received.elapsed().as_secs_f32() * 1000.0;
        if let (Some(offset), true) = (self.shared.clock_offset(), decoded.frame.timestamp_us != 0) {
            let now_on_host_clock = lampodesk_core::clock::now_us() as i64 + offset;
            let latency_us = now_on_host_clock - decoded.frame.timestamp_us as i64;
            if (0..5_000_000).contains(&latency_us) {
                self.stats.end_to_end_ms += latency_us as f32 / 1000.0;
                self.stats.end_to_end_samples += 1;
            }
        }
        self.report_stats();

        if let (Some(path), 30) = (&self.options.test_send_file, self.presented) {
            self.send(Outgoing::File(path.clone()));
        }
        if let (Some((x, y)), 30) = (self.options.test_pointer, self.presented) {
            self.send(Outgoing::Pointer(proto::Body::MouseMove(proto::MouseMove { x, y })));
        }
        if let Some((path, at)) = &self.options.snapshot {
            if self.presented == *at {
                match save_png(path, &decoded.frame) {
                    Ok(()) => log::info!("snapshot saved to {}", path.display()),
                    Err(e) => log::error!("snapshot failed: {e:#}"),
                }
            }
        }
        if self.options.exit_after.is_some_and(|n| self.presented >= n) {
            event_loop.exit();
        }
    }

    fn report_stats(&mut self) {
        let elapsed = self.stats_since.elapsed();
        if elapsed < STATS_INTERVAL || self.stats.frames == 0 {
            return;
        }
        let s = std::mem::take(&mut self.stats);
        let n = s.frames as f32;
        let fps = n / elapsed.as_secs_f32();
        let mut line = format!("{fps:.0} fps");
        if s.end_to_end_samples > 0 {
            line.push_str(&format!(" · {:.0} ms", s.end_to_end_ms / s.end_to_end_samples as f32));
        }
        log::info!(
            "{fps:.1} fps, decode {:.1} ms ({}), arrival→display {:.1} ms, capture→display {}",
            s.decode_ms / n,
            self.shared.decoder_name(),
            s.local_ms / n,
            if s.end_to_end_samples > 0 {
                format!("{:.1} ms", s.end_to_end_ms / s.end_to_end_samples as f32)
            } else {
                "n/a".to_string()
            }
        );
        self.stats_line = line;
        self.stats_since = Instant::now();
        self.update_title();
    }

    /// Sizes the window to the remote screen, or the largest size with the same aspect ratio
    /// that fits on this monitor.
    fn fit_window_to(&self, width: u32, height: u32) {
        let Some(window) = &self.window else { return };
        let Some(monitor) = window.current_monitor() else { return };
        let available = monitor.size();
        let (max_w, max_h) = (available.width as f64 * 0.9, available.height as f64 * 0.85);
        let scale = (max_w / width as f64).min(max_h / height as f64).min(1.0);
        let size = PhysicalSize::new((width as f64 * scale).round() as u32, (height as f64 * scale).round() as u32);
        let _ = window.request_inner_size(size);
    }

    fn set_cursor(&self, event_loop: &ActiveEventLoop, shape: proto::CursorShape) {
        let Some(window) = &self.window else { return };
        if shape.rgba.is_empty() || shape.width == 0 || shape.height == 0 {
            window.set_cursor_visible(false);
            return;
        }
        let (Ok(w), Ok(h)) = (u16::try_from(shape.width), u16::try_from(shape.height)) else { return };
        if shape.rgba.len() != w as usize * h as usize * 4 {
            return;
        }
        match CustomCursor::from_rgba(shape.rgba, w, h, shape.hot_x.min(w as u32 - 1) as u16, shape.hot_y.min(h as u32 - 1) as u16)
        {
            Ok(source) => {
                window.set_cursor(event_loop.create_custom_cursor(source));
                window.set_cursor_visible(true);
            }
            Err(e) => log::debug!("unusable cursor image: {e}"),
        }
    }
}

impl ApplicationHandler<UiEvent> for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }
        let attributes = Window::default_attributes()
            .with_title(format!("lampodesk — {}", self.status))
            .with_inner_size(PhysicalSize::new(1280u32, 800u32));
        let window = match event_loop.create_window(attributes) {
            Ok(w) => Arc::new(w),
            Err(e) => {
                self.exit_reason = Some(format!("could not create a window: {e}"));
                event_loop.exit();
                return;
            }
        };
        match Renderer::new(window.clone()) {
            Ok(renderer) => self.renderer = Some(renderer),
            Err(e) => {
                self.exit_reason = Some(format!("could not start the renderer: {e:#}"));
                event_loop.exit();
                return;
            }
        }
        self.window = Some(window);
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: UiEvent) {
        match event {
            UiEvent::Frame => self.present_latest(event_loop),
            UiEvent::Cursor(shape) => self.set_cursor(event_loop, shape),
            UiEvent::Status(status) => {
                self.status = status;
                self.update_title();
            }
            UiEvent::Notice(notice) => {
                self.notice = notice;
                self.update_title();
            }
            UiEvent::Quit(reason) => {
                self.exit_reason = Some(reason);
                event_loop.exit();
            }
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        match event {
            WindowEvent::CloseRequested => {
                self.release_all();
                event_loop.exit();
            }
            WindowEvent::Resized(size) => {
                if let Some(renderer) = self.renderer.as_mut() {
                    renderer.resize(size.width, size.height);
                    renderer.render();
                }
            }
            WindowEvent::RedrawRequested => {
                if let Some(renderer) = self.renderer.as_mut() {
                    renderer.render();
                }
            }
            WindowEvent::Focused(false) => self.release_all(),
            WindowEvent::DroppedFile(path) => self.send(Outgoing::File(path)),
            WindowEvent::CursorMoved { position, .. } => {
                if let Some((x, y)) = self.to_remote(position) {
                    self.pointer = Some((x, y));
                    self.send(Outgoing::Pointer(proto::Body::MouseMove(proto::MouseMove { x, y })));
                }
            }
            WindowEvent::MouseInput { state, button, .. } => {
                let (Some(button), Some((x, y))) = (input::button(button), self.pointer) else { return };
                let button = button as i32;
                let down = state == ElementState::Pressed;
                // A release is only forwarded for a press that was forwarded, and vice versa.
                if down {
                    self.held_buttons.insert(button);
                } else if !self.held_buttons.remove(&button) {
                    return;
                }
                self.send(Outgoing::Control(proto::Body::MouseButton(proto::MouseButton { button, down, x, y })));
            }
            WindowEvent::MouseWheel { delta, .. } => {
                let (dx, dy) = match delta {
                    MouseScrollDelta::LineDelta(x, y) => (x, y),
                    // Trackpads report pixels; treat a typical line height as one notch.
                    MouseScrollDelta::PixelDelta(p) => ((p.x / 40.0) as f32, (p.y / 40.0) as f32),
                };
                if dx != 0.0 || dy != 0.0 {
                    self.send(Outgoing::Control(proto::Body::MouseWheel(proto::MouseWheel { dx, dy })));
                }
            }
            WindowEvent::KeyboardInput { event, .. } => {
                let Some(usb) = input::usb_code(event.physical_key) else { return };
                let down = event.state == ElementState::Pressed;
                if down {
                    self.held_keys.insert(usb);
                } else if !self.held_keys.remove(&usb) {
                    return;
                }
                self.send(Outgoing::Control(proto::Body::Key(proto::Key { usb, down })));
            }
            _ => {}
        }
    }
}

/// Writes a decoded frame as an RGB PNG, using the same BT.709 studio-range conversion as the
/// shader.
fn save_png(path: &std::path::Path, frame: &Frame) -> anyhow::Result<()> {
    let (w, h) = (frame.width as usize, frame.height as usize);
    let mut rgb = vec![0u8; w * h * 3];
    for row in 0..h {
        for col in 0..w {
            let y = (frame.y[row * w + col] as f32 - 16.0) * (255.0 / 219.0);
            let c = (row / 2) * w + (col / 2) * 2;
            let cb = (frame.uv[c] as f32 - 128.0) * (255.0 / 224.0);
            let cr = (frame.uv[c + 1] as f32 - 128.0) * (255.0 / 224.0);
            let px = &mut rgb[(row * w + col) * 3..][..3];
            px[0] = (y + 1.5748 * cr).clamp(0.0, 255.0) as u8;
            px[1] = (y - 0.1873 * cb - 0.4681 * cr).clamp(0.0, 255.0) as u8;
            px[2] = (y + 1.8556 * cb).clamp(0.0, 255.0) as u8;
        }
    }
    let file = std::io::BufWriter::new(std::fs::File::create(path)?);
    let mut encoder = png::Encoder::new(file, frame.width, frame.height);
    encoder.set_color(png::ColorType::Rgb);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.write_header()?.write_image_data(&rgb)?;
    Ok(())
}
