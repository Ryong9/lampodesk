//! The session toolbar and the file panel, drawn over the remote picture. The panel sends files
//! to the remote machine and takes files from it, each chosen in a window on its screen.
//!
//! In a normal window the toolbar sits above the picture and the file panel beside it, so
//! neither hides any of the remote screen. In full screen the picture takes the whole display,
//! up to its top edge: the toolbar is closed, and a small tab at the right edge opens and
//! closes it. The tab can be dragged along the edge, out of the way of whatever the remote
//! screen has there.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use egui::{
    Align, Align2, Button, Color32, CornerRadius, FontData, FontDefinitions, FontFamily, FontId, Frame, Layout, Margin,
    Painter, Panel, Pos2, ProgressBar, Rect, RichText, ScrollArea, Stroke, StrokeKind, TextStyle, Ui, Vec2,
};
use winit::event::{ElementState, MouseButton, WindowEvent};
use winit::window::{CursorIcon, Window};

use crate::prefs::SystemKeys;
use crate::render::Overlay;
use crate::words::reason_in;

/// Height of the toolbar and width of the file panel, in logical points.
pub const TOOLBAR_HEIGHT: f32 = 48.0;
const PANEL_WIDTH: f32 = 340.0;
/// The tab that opens the toolbar in full screen. It lies over the remote screen, so it is
/// drawn small: a little wider while the pointer is on it, and taller only while it is held,
/// to make room for the arrows that say it moves. The area that takes the pointer is somewhat
/// larger than what is drawn.
const HANDLE_WIDTH: f32 = 16.0;
const HANDLE_WIDTH_ACTIVE: f32 = 20.0;
const HANDLE_HEIGHT: f32 = 40.0;
const HANDLE_HELD_HEIGHT: f32 = 72.0;
const HANDLE_HIT_WIDTH: f32 = 28.0;
const HANDLE_HIT_HEIGHT: f32 = 56.0;
/// How far the pointer travels with the button down before a press on the tab becomes a move.
const DRAG_SLOP: f32 = 4.0;
/// Where the tab sits until it has been moved: halfway down.
pub const HANDLE_DEFAULT: f32 = 0.5;
/// How long the reminder about the tab stays after entering full screen.
const TIP_TIME: Duration = Duration::from_secs(5);

const BAR: Color32 = Color32::from_rgb(0x1B, 0x1E, 0x25);
const BAR_LINE: Color32 = Color32::from_rgb(0x2E, 0x33, 0x3D);
const BAR_INK: Color32 = Color32::from_rgb(0xF3, 0xF4, 0xF6);
const BAR_MUTED: Color32 = Color32::from_rgb(0xC9, 0xCE, 0xD8);
const BAR_ON: Color32 = Color32::from_rgb(0x3A, 0x40, 0x70);
const BAR_ON_LINE: Color32 = Color32::from_rgb(0x8C, 0x96, 0xE8);
const HANDLE_LINE: Color32 = Color32::from_rgb(0x8A, 0x90, 0xA0);
const SURFACE: Color32 = Color32::WHITE;
const GROUND: Color32 = Color32::from_rgb(0xF3, 0xF4, 0xF6);
const LINE: Color32 = Color32::from_rgb(0xD9, 0xDC, 0xE3);
const INK: Color32 = Color32::from_rgb(0x14, 0x17, 0x1C);
const MUTED: Color32 = Color32::from_rgb(0x4B, 0x52, 0x61);
const ACCENT: Color32 = Color32::from_rgb(0x33, 0x40, 0xB8);
const GOOD: Color32 = Color32::from_rgb(0x0B, 0x6B, 0x4F);
const BAD: Color32 = Color32::from_rgb(0x8C, 0x1D, 0x18);
const BAD_TINT: Color32 = Color32::from_rgb(0xFB, 0xEA, 0xE8);
const DANGER: Color32 = Color32::from_rgb(0xF2, 0xB8, 0xB5);
const DANGER_INK: Color32 = Color32::from_rgb(0x5C, 0x0F, 0x0B);

/// News about one file going either way, from the session.
#[derive(Debug, Clone)]
pub enum TransferUpdate {
    Started { id: u64, name: String, total: u64, again: Again },
    Progress { id: u64, sent: u64 },
    /// A file of the remote machine, chosen there, is on its way: its name and size.
    Offered { id: u64, name: String, total: u64 },
    Finished { id: u64, result: Result<(), String> },
}

/// What a transfer was, to do it again: a file of this machine sent, or one of the remote
/// machine asked for, to be chosen there.
#[derive(Debug, Clone, PartialEq)]
pub enum Again {
    Send(PathBuf),
    Pick,
}

/// What the panel shows.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Tab {
    Send,
    Fetch,
}

#[derive(Debug, Clone, PartialEq)]
enum TransferState {
    Sending,
    Done,
    Failed(String),
}

#[derive(Debug, Clone)]
struct Transfer {
    id: u64,
    again: Again,
    name: String,
    total: u64,
    sent: u64,
    state: TransferState,
}

/// How many transfers the panel lists. Older ones that are finished are forgotten first; every
/// row is laid out for every frame, so a list without end would end up costing each frame.
const MAX_LISTED: usize = 200;

/// The list of this session's transfers, newest first.
#[derive(Default)]
struct Transfers(Vec<Transfer>);

impl Transfers {
    fn apply(&mut self, update: TransferUpdate) {
        match update {
            TransferUpdate::Started { id, name, total, again } => {
                self.0.insert(0, Transfer { id, again, name, total, sent: 0, state: TransferState::Sending });
                while self.0.len() > MAX_LISTED {
                    // Never one that is still being sent: its progress and its end are yet to come.
                    let Some(oldest_done) = self.0.iter().rposition(|t| t.state != TransferState::Sending) else { break };
                    self.0.remove(oldest_done);
                }
            }
            TransferUpdate::Progress { id, sent } => {
                if let Some(transfer) = self.0.iter_mut().find(|t| t.id == id) {
                    transfer.sent = sent.min(transfer.total);
                }
            }
            TransferUpdate::Offered { id, name, total } => {
                if let Some(transfer) = self.0.iter_mut().find(|t| t.id == id) {
                    transfer.name = name;
                    transfer.total = total;
                }
            }
            TransferUpdate::Finished { id, result } => {
                if let Some(transfer) = self.0.iter_mut().find(|t| t.id == id) {
                    match result {
                        Ok(()) => {
                            transfer.sent = transfer.total;
                            transfer.state = TransferState::Done;
                        }
                        Err(reason) => transfer.state = TransferState::Failed(reason),
                    }
                }
            }
        }
    }

    fn sending(&self) -> usize {
        self.0.iter().filter(|t| t.state == TransferState::Sending).count()
    }

    /// Whether a file is being chosen at the remote machine, and has not been offered yet.
    fn picking(&self) -> bool {
        self.0.iter().any(Transfer::picking)
    }
}

impl Transfer {
    fn picking(&self) -> bool {
        self.again == Again::Pick && self.state == TransferState::Sending && self.name.is_empty()
    }
}

/// A size as people read it: `4.2 MB`.
fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

/// The tab at the right edge that opens and closes the toolbar in full screen. A press that
/// does not travel is a click; one that does moves the tab along the edge.
struct Handle {
    /// Where its centre sits, as a share of the window's height.
    at: f32,
    press: Option<Press>,
}

struct Press {
    /// Pointer position at mouse-down, in logical points.
    start: Pos2,
    from_y: f32,
    moved: bool,
}

#[derive(Debug, PartialEq)]
enum HandleEvent {
    Clicked,
    /// Let go after a move; the tab now sits at this share of the height.
    Moved(f32),
}

impl Handle {
    fn new(at: f32) -> Self {
        Self { at: if at.is_finite() { at.clamp(0.0, 1.0) } else { HANDLE_DEFAULT }, press: None }
    }

    /// How far down the centre may sit: clear of the toolbar and whole above the bottom edge,
    /// also at the height it has while held.
    fn range(height: f32) -> (f32, f32) {
        let top = TOOLBAR_HEIGHT + HANDLE_HELD_HEIGHT / 2.0;
        (top, (height - HANDLE_HELD_HEIGHT / 2.0).max(top))
    }

    /// The centre's distance from the top of a window this tall.
    fn centre(&self, height: f32) -> f32 {
        let (top, bottom) = Self::range(height);
        (self.at * height).clamp(top, bottom)
    }

    /// The area that takes the pointer. `inset` is how far the tab stands off the right edge:
    /// the width of the file panel while that is open.
    fn hit_rect(&self, size: Vec2, inset: f32) -> Rect {
        let centre = self.centre(size.y);
        let right = size.x - inset;
        Rect::from_min_max(
            Pos2::new(right - HANDLE_HIT_WIDTH, centre - HANDLE_HIT_HEIGHT / 2.0),
            Pos2::new(right, centre + HANDLE_HIT_HEIGHT / 2.0),
        )
    }

    /// The button went down at `pointer`. Returns whether that was on the tab.
    fn press(&mut self, pointer: Pos2, size: Vec2, inset: f32) -> bool {
        let on_it = self.hit_rect(size, inset).contains(pointer);
        if on_it {
            self.press = Some(Press { start: pointer, from_y: self.centre(size.y), moved: false });
        }
        on_it
    }

    /// The pointer moved. Returns whether the tab moved with it.
    fn drag(&mut self, pointer: Pos2, height: f32) -> bool {
        let Some(press) = self.press.as_mut() else { return false };
        let travelled = pointer - press.start;
        if travelled.length_sq() > DRAG_SLOP * DRAG_SLOP {
            press.moved = true;
        }
        if !press.moved || height <= 0.0 {
            return false;
        }
        let (top, bottom) = Self::range(height);
        self.at = (press.from_y + travelled.y).clamp(top, bottom) / height;
        true
    }

    fn release(&mut self) -> Option<HandleEvent> {
        let press = self.press.take()?;
        Some(if press.moved { HandleEvent::Moved(self.at) } else { HandleEvent::Clicked })
    }

    fn pressed(&self) -> bool {
        self.press.is_some()
    }

    fn dragging(&self) -> bool {
        self.press.as_ref().is_some_and(|press| press.moved)
    }
}

/// What the user asked for through the toolbar or the panel.
#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    ToggleFullscreen,
    Disconnect,
    ToggleViewOnly,
    /// The next of the settings for when the keys Windows keeps for itself are taken.
    NextSystemKeys,
    PickFiles,
    Retry(Again),
    Cancel(u64),
    /// Choose a file of the remote machine at its screen, and take it; see [`proto::FilePick`].
    PickRemote,
    /// The full-screen tab was dragged to this share of the window's height; worth remembering.
    HandleMoved(f32),
}

/// What the window tells the overlay each frame.
pub struct View<'a> {
    pub status: &'a str,
    pub stats: &'a str,
    pub fullscreen: bool,
    pub view_only: bool,
    /// False where there is no session to send input or files to (playing a file back).
    pub in_session: bool,
    /// When the keys the viewer's system keeps for itself are sent to the remote machine;
    /// `None` where the viewer cannot take them.
    pub system_keys: Option<SystemKeys>,
}

pub struct Painted {
    pub overlay: Overlay,
    pub actions: Vec<Action>,
    /// The picture's share of the window in physical pixels; `None` is all of it.
    pub content: Option<(f32, f32, f32, f32)>,
    /// Something is animating; draw again soon.
    pub repaint: bool,
    /// Something on screen runs out at this time; draw again then even if nothing happens.
    pub wake_at: Option<Instant>,
}

pub struct OverlayUi {
    ctx: egui::Context,
    input: egui_winit::State,
    korean: bool,
    panel_open: bool,
    /// Full screen only: whether the tab has opened the toolbar. A normal window always shows it.
    toolbar_open: bool,
    handle: Handle,
    handle_hovered: bool,
    /// The full-screen state as of the last event or frame, to notice it changing.
    was_fullscreen: bool,
    /// Whether there is a session, as of the last frame: there is no file panel without one.
    in_session: bool,
    /// Until when the reminder about the tab is shown.
    tip_until: Option<Instant>,
    /// What happened between frames, handed over with the next one.
    pending: Vec<Action>,
    pointer: Option<winit::dpi::PhysicalPosition<f64>>,
    transfers: Transfers,
    tab: Tab,
}

impl OverlayUi {
    /// `handle_at` is where the full-screen tab was left last time, as a share of the height.
    pub fn new(window: &Window, handle_at: f32) -> Self {
        let ctx = egui::Context::default();
        let korean = install_fonts(&ctx);
        ctx.set_theme(egui::Theme::Dark);
        ctx.all_styles_mut(|style| {
            style.text_styles.insert(TextStyle::Body, FontId::proportional(14.0));
            style.text_styles.insert(TextStyle::Button, FontId::proportional(14.0));
            style.text_styles.insert(TextStyle::Small, FontId::proportional(12.5));
            style.spacing.button_padding = Vec2::new(12.0, 7.0);
            style.spacing.item_spacing = Vec2::new(8.0, 8.0);
        });
        let input =
            egui_winit::State::new(ctx.clone(), egui::ViewportId::ROOT, window, Some(window.scale_factor() as f32), None, None);
        Self {
            ctx,
            input,
            korean,
            panel_open: false,
            toolbar_open: false,
            handle: Handle::new(handle_at),
            handle_hovered: false,
            was_fullscreen: false,
            in_session: false,
            tip_until: None,
            pending: Vec::new(),
            pointer: None,
            transfers: Transfers::default(),
            tab: Tab::Send,
        }
    }

    /// Whether the interface speaks Korean.
    pub fn korean(&self) -> bool {
        self.korean
    }

    fn t(&self, ko: &'static str, en: &'static str) -> &'static str {
        if self.korean {
            ko
        } else {
            en
        }
    }

    fn scale(&self, window: &Window) -> f32 {
        window.scale_factor() as f32 * self.ctx.zoom_factor()
    }

    /// The window's size in points.
    fn size(&self, window: &Window) -> Vec2 {
        let size = window.inner_size();
        Vec2::new(size.width as f32, size.height as f32) / self.scale(window)
    }

    /// Where the pointer is, in points.
    fn pointer(&self, window: &Window) -> Option<Pos2> {
        let scale = self.scale(window);
        self.pointer.map(|p| Pos2::new(p.x as f32 / scale, p.y as f32 / scale))
    }

    fn toolbar_showing(&self, fullscreen: bool) -> bool {
        !fullscreen || self.toolbar_open
    }

    fn panel_showing(&self, fullscreen: bool) -> bool {
        self.panel_open && self.in_session && self.toolbar_showing(fullscreen)
    }

    /// How far the tab stands off the right edge: it stays beside the file panel, not under it.
    fn handle_inset(&self, fullscreen: bool) -> f32 {
        if self.panel_showing(fullscreen) {
            PANEL_WIDTH
        } else {
            0.0
        }
    }

    /// Entering full screen closes the toolbar and says where it went; leaving brings it back.
    fn follow_fullscreen(&mut self, fullscreen: bool) {
        if fullscreen == self.was_fullscreen {
            return;
        }
        self.was_fullscreen = fullscreen;
        self.toolbar_open = false;
        self.handle.press = None;
        self.handle_hovered = false;
        self.tip_until = fullscreen.then(|| Instant::now() + TIP_TIME);
    }

    /// Gives a window event to the interface. Returns true if the interface used it up and
    /// wants to be drawn again.
    pub fn on_window_event(&mut self, window: &Window, event: &WindowEvent, fullscreen: bool) -> bool {
        self.follow_fullscreen(fullscreen);
        let mut changed = false;
        match event {
            WindowEvent::CursorMoved { position, .. } => {
                self.pointer = Some(*position);
                if fullscreen {
                    let (size, scale) = (self.size(window), self.scale(window));
                    changed |= self.handle.drag(Pos2::new(position.x as f32, position.y as f32) / scale, size.y);
                    changed |= self.hover_handle(window, fullscreen);
                }
            }
            WindowEvent::CursorLeft { .. } => {
                self.pointer = None;
                changed |= self.hover_handle(window, fullscreen);
            }
            WindowEvent::MouseInput { state: ElementState::Pressed, button: MouseButton::Left, .. } if fullscreen => {
                let (size, inset) = (self.size(window), self.handle_inset(fullscreen));
                if self.pointer(window).is_some_and(|pointer| self.handle.press(pointer, size, inset)) {
                    // Whoever found the tab does not need telling where it is.
                    self.tip_until = None;
                    changed = true;
                }
            }
            WindowEvent::MouseInput { state: ElementState::Released, button: MouseButton::Left, .. } => {
                if let Some(released) = self.handle.release() {
                    match released {
                        HandleEvent::Clicked => self.toolbar_open = !self.toolbar_open,
                        HandleEvent::Moved(at) => self.pending.push(Action::HandleMoved(at)),
                    }
                    changed = true;
                }
            }
            // The release would go to whatever has the focus now.
            WindowEvent::Focused(false) => self.handle.press = None,
            _ => {}
        }
        self.input.on_window_event(window, event).repaint || changed
    }

    /// Notes whether the pointer is on the tab. Returns whether that changed.
    fn hover_handle(&mut self, window: &Window, fullscreen: bool) -> bool {
        let hovered = fullscreen
            && self.pointer(window).is_some_and(|p| self.handle.hit_rect(self.size(window), self.handle_inset(fullscreen)).contains(p));
        let changed = hovered != self.handle_hovered;
        self.handle_hovered = hovered;
        changed
    }

    pub fn pointer_position(&self) -> Option<winit::dpi::PhysicalPosition<f64>> {
        self.pointer
    }

    /// Hit-test the current window event, even if egui has not painted since the pointer moved.
    pub fn pointer_on_ui(&self, window: &Window, fullscreen: bool) -> bool {
        // A tab that is held keeps the pointer, wherever the pointer goes meanwhile.
        if fullscreen && self.handle.pressed() {
            return true;
        }
        let Some(pointer) = self.pointer(window) else { return false };
        let size = self.size(window);
        if fullscreen && self.handle.hit_rect(size, self.handle_inset(fullscreen)).contains(pointer) {
            return true;
        }
        self.toolbar_showing(fullscreen)
            && (pointer.y < TOOLBAR_HEIGHT || (self.panel_showing(fullscreen) && pointer.x >= size.x - PANEL_WIDTH))
    }

    /// The pointer to show over the interface: a hand on the tab, the arrow elsewhere.
    pub fn cursor(&self, fullscreen: bool) -> CursorIcon {
        if !fullscreen {
            CursorIcon::Default
        } else if cfg!(windows) && (self.handle_hovered || self.handle.pressed()) {
            // winit maps Grab and Grabbing to the four-way move cursor on Windows.
            CursorIcon::Pointer
        } else if self.handle.dragging() {
            CursorIcon::Grabbing
        } else if self.handle_hovered || self.handle.pressed() {
            CursorIcon::Grab
        } else {
            CursorIcon::Default
        }
    }

    pub fn apply(&mut self, update: TransferUpdate) {
        // A transfer the user started by dropping a file should be seen.
        if matches!(update, TransferUpdate::Started { .. }) {
            self.panel_open = true;
            // In full screen the panel comes with the toolbar, which may be closed.
            if self.was_fullscreen {
                self.toolbar_open = true;
            }
        }
        self.transfers.apply(update);
    }

    /// Lays out and tessellates one frame of the interface.
    pub fn paint(&mut self, window: &Window, view: &View<'_>) -> Painted {
        let raw = self.input.take_egui_input(window);
        self.follow_fullscreen(view.fullscreen);
        self.in_session = view.in_session;
        if self.tip_until.is_some_and(|until| Instant::now() >= until) {
            self.tip_until = None;
        }
        // Toggling the file panel or resizing can move the tab under a stationary pointer.
        self.hover_handle(window, view.fullscreen);
        let show_toolbar = self.toolbar_showing(view.fullscreen);
        let show_panel = self.panel_showing(view.fullscreen);
        let size = self.size(window);

        let mut actions = std::mem::take(&mut self.pending);
        let ctx = self.ctx.clone();
        let output = ctx.run_ui(raw, |ui| {
            if show_toolbar {
                Panel::top("toolbar")
                    .exact_size(TOOLBAR_HEIGHT)
                    .resizable(false)
                    .show_separator_line(false)
                    .frame(Frame::new().fill(BAR).inner_margin(Margin::symmetric(14, 6)).stroke(Stroke::new(1.0, BAR_LINE)))
                    .show(ui, |ui| self.toolbar(ui, view, &mut actions));
            }
            if show_panel {
                Panel::right("files")
                    .exact_size(PANEL_WIDTH)
                    .resizable(false)
                    .show_separator_line(false)
                    .frame(Frame::new().fill(SURFACE).inner_margin(Margin::same(18)).stroke(Stroke::new(1.0, LINE)))
                    .show(ui, |ui| self.file_panel(ui, &mut actions));
            }
            if view.fullscreen {
                let painter = ui.ctx().layer_painter(egui::LayerId::new(egui::Order::Foreground, egui::Id::unique("handle")));
                self.paint_handle(&painter, size, view.fullscreen);
            }
        });

        let pixels_per_point = output.pixels_per_point;
        // The platform output would have egui set the mouse cursor; the cursor in this window
        // is the remote machine's, and the window looks after it itself.
        let jobs = self.ctx.tessellate(output.shapes, pixels_per_point);
        let size = window.inner_size();
        let content = (!view.fullscreen).then(|| {
            let top = if show_toolbar { TOOLBAR_HEIGHT * pixels_per_point } else { 0.0 };
            let side = if show_panel { PANEL_WIDTH * pixels_per_point } else { 0.0 };
            (0.0, top, size.width as f32 - side, size.height as f32 - top)
        });
        Painted {
            overlay: Overlay { jobs, textures: output.textures_delta, pixels_per_point },
            actions,
            content,
            repaint: self.ctx.has_requested_repaint(),
            wake_at: self.tip_until,
        }
    }

    /// Draws the full-screen tab, what it says about itself while the pointer is on it, and the
    /// reminder shown on entering full screen.
    fn paint_handle(&self, painter: &Painter, size: Vec2, fullscreen: bool) {
        let dragging = self.handle.dragging();
        let hovered = self.handle_hovered && !dragging;
        let active = hovered || dragging;
        let centre = self.handle.centre(size.y);
        let right = size.x - self.handle_inset(fullscreen);
        let width = if active { HANDLE_WIDTH_ACTIVE } else { HANDLE_WIDTH };
        let height = if self.handle.pressed() { HANDLE_HELD_HEIGHT } else { HANDLE_HEIGHT };
        let tab = Rect::from_min_max(Pos2::new(right - width, centre - height / 2.0), Pos2::new(right, centre + height / 2.0));
        // Faint until the pointer comes: it lies over the remote screen.
        let (fill, line) = if dragging {
            (BAR_ON, BAR_ON_LINE)
        } else if hovered {
            (BAR, BAR_MUTED)
        } else {
            (BAR.gamma_multiply(0.8), HANDLE_LINE)
        };
        painter.rect(tab, CornerRadius { nw: 6, sw: 6, ne: 0, se: 0 }, fill, Stroke::new(1.0, line), StrokeKind::Inside);

        // The arrow in the middle says what a click does. Arrows above and below come up while
        // the button is held, to say that the tab can be taken along; once it is, they join
        // into one, since letting go will no longer be a click.
        let middle = Pos2::new(tab.center().x, centre);
        let ink = Stroke::new(1.8, BAR_INK);
        let (up, down) = (Vec2::new(0.0, -1.0), Vec2::new(0.0, 1.0));
        if dragging {
            painter.line_segment([middle + up * 24.0, middle + down * 24.0], ink);
            chevron(painter, middle + up * 22.0, 4.0, up, ink);
            chevron(painter, middle + down * 22.0, 4.0, down, ink);
        } else {
            let towards = if self.toolbar_open { 1.0 } else { -1.0 };
            chevron(painter, middle, 4.0, Vec2::new(towards, 0.0), ink);
            if self.handle.pressed() {
                let held = Stroke::new(1.5, BAR_INK);
                chevron(painter, middle + up * 24.0, 3.0, up, held);
                chevron(painter, middle + down * 24.0, 3.0, down, held);
            }
        }

        let beside = Pos2::new(right - HANDLE_HIT_WIDTH - 6.0, centre);
        if dragging {
            let text = self.t("이동 중 · 놓으면 이 자리에 고정", "Moving · let go to leave it here");
            bubble(painter, text, beside, Align2::RIGHT_CENTER, BAR_ON, BAR_ON_LINE);
        } else if hovered {
            let text = self.t("누르면 도구 막대 · 누른 채 끌면 이동", "Click for the toolbar · drag to move");
            bubble(painter, text, beside, Align2::RIGHT_CENTER, BAR, BAR_LINE);
        }
        if self.tip_until.is_some() && !self.toolbar_open {
            let text = match (self.korean, cfg!(target_os = "macos")) {
                (true, true) => "오른쪽 손잡이를 누르면 도구 막대가 열립니다 · 전체 화면 끝내기 Ctrl+Cmd+F",
                (true, false) => "오른쪽 손잡이를 누르면 도구 막대가 열립니다 · 전체 화면 끝내기 Ctrl+Alt+Enter",
                (false, true) => "The tab on the right opens the toolbar · Ctrl+Cmd+F leaves full screen",
                (false, false) => "The tab on the right opens the toolbar · Ctrl+Alt+Enter leaves full screen",
            };
            bubble(painter, text, Pos2::new(size.x / 2.0, 20.0), Align2::CENTER_TOP, BAR, BAR_LINE);
        }
    }

    fn toolbar(&mut self, ui: &mut Ui, view: &View<'_>, actions: &mut Vec<Action>) {
        let bar_button = |text: &str, on: bool| {
            Button::new(RichText::new(text).color(BAR_INK))
                .fill(if on { BAR_ON } else { BAR })
                .stroke(Stroke::new(1.0, BAR_LINE))
                .corner_radius(CornerRadius::same(8))
                .min_size(Vec2::new(0.0, 34.0))
        };
        ui.horizontal_centered(|ui| {
            ui.label(RichText::new(view.status).color(BAR_INK).strong());
            if !view.stats.is_empty() {
                ui.label(RichText::new(view.stats).color(BAR_MUTED).small());
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let leave = Button::new(RichText::new(self.t("접속 끊기", "Disconnect")).color(DANGER_INK).strong())
                    .fill(DANGER)
                    .corner_radius(CornerRadius::same(8))
                    .min_size(Vec2::new(0.0, 34.0));
                if ui.add(leave).clicked() {
                    actions.push(Action::Disconnect);
                }
                let full = if view.fullscreen { self.t("전체 화면 끝내기", "Exit full screen") } else { self.t("전체 화면", "Full screen") };
                let shortcut = if cfg!(target_os = "macos") { "Ctrl+Cmd+F" } else { "Ctrl+Alt+Enter" };
                let tip = format!("{} {shortcut}", self.t("단축키", "Shortcut:"));
                if ui.add(bar_button(full, view.fullscreen)).on_hover_text(tip).clicked() {
                    actions.push(Action::ToggleFullscreen);
                }
                if view.in_session {
                    let mode = if view.view_only { self.t("보기 전용 켜짐", "View only: on") } else { self.t("보기 전용 꺼짐", "View only: off") };
                    if ui.add(bar_button(mode, view.view_only).selected(view.view_only)).clicked() {
                        actions.push(Action::ToggleViewOnly);
                    }
                    if let Some(mode) = view.system_keys {
                        let text = match mode {
                            SystemKeys::FullScreen => self.t("시스템 키: 전체 화면에서", "System keys: in full screen"),
                            SystemKeys::Always => self.t("시스템 키: 항상", "System keys: always"),
                            SystemKeys::Never => self.t("시스템 키: 보내지 않음", "System keys: never"),
                        };
                        let tip = self.t(
                            "Windows 키, Alt+Tab, Alt+Esc, Ctrl+Esc, Alt+Space를 원격으로 보낼 때. 누를 때마다 바뀝니다",
                            "When the Windows key, Alt+Tab, Alt+Esc, Ctrl+Esc and Alt+Space go to the remote machine. Click to change",
                        );
                        let on = mode != SystemKeys::Never;
                        if ui.add(bar_button(text, on).selected(on)).on_hover_text(tip).clicked() {
                            actions.push(Action::NextSystemKeys);
                        }
                    }
                    let sending = self.transfers.sending();
                    let files = match (self.korean, sending) {
                        (true, 0) => "파일 전송".to_string(),
                        (true, n) => format!("파일 전송 ({n})"),
                        (false, 0) => "Files".to_string(),
                        (false, n) => format!("Files ({n})"),
                    };
                    if ui.add(bar_button(&files, self.panel_open)).clicked() {
                        self.panel_open = !self.panel_open;
                    }
                }
            });
        });
    }

    fn file_panel(&mut self, ui: &mut Ui, actions: &mut Vec<Action>) {
        // The panel is light on a dark toolbar's theme.
        *ui.visuals_mut() = egui::Visuals::light();
        ui.visuals_mut().override_text_color = Some(INK);

        ui.horizontal(|ui| {
            for (tab, text) in [(Tab::Send, self.t("보내기", "Send")), (Tab::Fetch, self.t("받기", "Receive"))] {
                let on = self.tab == tab;
                let label = RichText::new(text).size(16.0).strong().color(if on { Color32::WHITE } else { INK });
                let button = Button::new(label).fill(if on { ACCENT } else { SURFACE }).stroke(Stroke::new(1.0, if on { ACCENT } else { LINE }));
                if ui.add(button).clicked() {
                    self.tab = tab;
                }
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui.add(Button::new(self.t("닫기", "Close")).fill(SURFACE).stroke(Stroke::new(1.0, LINE))).clicked() {
                    self.panel_open = false;
                }
            });
        });

        match self.tab {
            Tab::Send => self.send_area(ui, actions),
            Tab::Fetch => self.fetch_area(ui, actions),
        }

        ui.label(RichText::new(self.t("이번 세션의 전송", "Transfers in this session")).color(MUTED).small());
        if self.transfers.0.is_empty() {
            ui.label(RichText::new(self.t("아직 주고받은 파일이 없습니다.", "No files yet.")).color(MUTED));
        }
        let picking = self.transfers.picking();
        ScrollArea::vertical().id_salt("transfers").auto_shrink([false, false]).show(ui, |ui| {
            for transfer in &self.transfers.0 {
                let receiving = transfer.again == Again::Pick;
                let failed = matches!(transfer.state, TransferState::Failed(_));
                Frame::new()
                    .fill(if failed { BAD_TINT } else { SURFACE })
                    .stroke(Stroke::new(1.0, LINE))
                    .corner_radius(CornerRadius::same(10))
                    .inner_margin(Margin::same(12))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        if transfer.name.is_empty() {
                            ui.label(RichText::new(self.t("원격 PC의 파일", "A file of the remote PC")).strong());
                        } else {
                            ui.label(RichText::new(&transfer.name).strong());
                        }
                        match &transfer.state {
                            TransferState::Sending if transfer.picking() => {
                                ui.horizontal(|ui| {
                                    ui.spinner();
                                    ui.label(
                                        RichText::new(self.t("원격 PC 화면에 뜬 창에서 파일을 고르세요", "Choose the file in the window on the remote screen"))
                                            .color(MUTED)
                                            .small(),
                                    );
                                });
                                if ui.add(Button::new(self.t("취소", "Cancel")).fill(SURFACE).stroke(Stroke::new(1.0, LINE))).clicked() {
                                    actions.push(Action::Cancel(transfer.id));
                                }
                            }
                            TransferState::Sending => {
                                let done = if transfer.total == 0 { 1.0 } else { transfer.sent as f32 / transfer.total as f32 };
                                let direction =
                                    if receiving { self.t("받는 중", "Receiving") } else { self.t("보내는 중", "Sending") };
                                ui.label(
                                    RichText::new(format!("{direction} · {} / {}", human_size(transfer.sent), human_size(transfer.total)))
                                        .color(MUTED)
                                        .small(),
                                );
                                ui.add(ProgressBar::new(done).desired_height(8.0).fill(ACCENT));
                                if ui.add(Button::new(self.t("취소", "Cancel")).fill(SURFACE).stroke(Stroke::new(1.0, LINE))).clicked() {
                                    actions.push(Action::Cancel(transfer.id));
                                }
                            }
                            TransferState::Done => {
                                let done = if receiving {
                                    self.t("받음 · 이 PC의 다운로드 폴더", "Received · this computer's Downloads")
                                } else {
                                    self.t("보냄", "Sent")
                                };
                                ui.label(RichText::new(format!("{done} · {}", human_size(transfer.total))).color(GOOD).small());
                            }
                            TransferState::Failed(reason) => {
                                let reason = reason_in(reason, self.korean);
                                ui.label(RichText::new(format!("{} · {reason}", self.t("실패", "Failed"))).color(BAD).small());
                                let again = Button::new(RichText::new(self.t("다시 시도", "Try again")).color(BAD))
                                    .fill(SURFACE)
                                    .stroke(Stroke::new(1.0, BAD));
                                // One pick at a time, as on the Receive tab: the host shows one dialog.
                                let ready = !(receiving && picking);
                                if ui.add_enabled(ready, again).clicked() {
                                    actions.push(Action::Retry(transfer.again.clone()));
                                }
                            }
                        }
                    });
            }
        });
    }
}

impl OverlayUi {
    fn send_area(&mut self, ui: &mut Ui, actions: &mut Vec<Action>) {
        Frame::new().fill(GROUND).stroke(Stroke::new(1.0, LINE)).corner_radius(CornerRadius::same(10)).inner_margin(Margin::same(16)).show(
            ui,
            |ui| {
                ui.set_width(ui.available_width());
                ui.vertical_centered(|ui| {
                    ui.label(self.t("이 창에 파일을 끌어다 놓거나", "Drop files on this window, or"));
                    let pick = Button::new(RichText::new(self.t("파일 선택", "Choose files")).color(Color32::WHITE).strong())
                        .fill(ACCENT)
                        .corner_radius(CornerRadius::same(8))
                        .min_size(Vec2::new(0.0, 38.0));
                    if ui.add(pick).clicked() {
                        actions.push(Action::PickFiles);
                    }
                    ui.label(
                        RichText::new(self.t("원격 PC의 다운로드 폴더에 저장됩니다.", "Saved to the remote PC's Downloads folder."))
                            .color(MUTED)
                            .small(),
                    );
                });
            },
        );
    }

    /// A file of the remote machine, chosen in a window that comes up on its screen.
    fn fetch_area(&mut self, ui: &mut Ui, actions: &mut Vec<Action>) {
        let picking = self.transfers.picking();
        Frame::new().fill(GROUND).stroke(Stroke::new(1.0, LINE)).corner_radius(CornerRadius::same(10)).inner_margin(Margin::same(16)).show(
            ui,
            |ui| {
                ui.set_width(ui.available_width());
                ui.vertical_centered(|ui| {
                    ui.label(self.t(
                        "원격 PC 화면에 파일 열기 창이 뜹니다. 거기서 파일 하나를 고르고 [보내기]를 누르세요.",
                        "An Open window comes up on the remote screen. Choose one file there and press Send.",
                    ));
                    let pick = Button::new(RichText::new(self.t("원격 PC에서 파일 고르기", "Choose a file on the remote PC")).color(Color32::WHITE).strong())
                        .fill(ACCENT)
                        .corner_radius(CornerRadius::same(8))
                        .min_size(Vec2::new(0.0, 38.0));
                    if ui.add_enabled(!picking, pick).clicked() {
                        actions.push(Action::PickRemote);
                    }
                    ui.label(
                        RichText::new(self.t("받은 파일은 이 PC의 다운로드 폴더에 저장됩니다.", "Received files go to this computer's Downloads folder."))
                            .color(MUTED)
                            .small(),
                    );
                });
            },
        );
    }
}

/// An arrowhead `half` wide on each side of `at`, pointing `towards` (a unit vector).
fn chevron(painter: &Painter, at: Pos2, half: f32, towards: Vec2, stroke: Stroke) {
    let across = Vec2::new(-towards.y, towards.x) * half;
    let back = at - towards * (half / 2.0);
    painter.line(vec![back + across, at + towards * (half / 2.0), back - across], stroke);
}

/// A line of text on a rounded plate, placed by `anchor`.
fn bubble(painter: &Painter, text: &str, at: Pos2, anchor: Align2, fill: Color32, line: Color32) {
    let galley = painter.layout_no_wrap(text.to_owned(), FontId::proportional(13.0), BAR_INK);
    let padding = Vec2::new(12.0, 8.0);
    let plate = anchor.anchor_size(at, galley.size() + padding * 2.0);
    painter.rect(plate, CornerRadius::same(8), fill, Stroke::new(1.0, line), StrokeKind::Inside);
    painter.galley(plate.min + padding, galley, BAR_INK);
}

/// Loads a system font with Korean glyphs. Returns whether the interface can speak Korean;
/// `LAMPODESK_LANG=en` forces English.
fn install_fonts(ctx: &egui::Context) -> bool {
    const CANDIDATES: &[&str] = &[
        "/System/Library/Fonts/AppleSDGothicNeo.ttc",
        "/System/Library/Fonts/Supplemental/AppleGothic.ttf",
        "C:\\Windows\\Fonts\\malgun.ttf",
        "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
        "/usr/share/fonts/truetype/nanum/NanumGothic.ttf",
    ];
    let Some(bytes) = CANDIDATES.iter().find_map(|path| std::fs::read(path).ok()) else { return false };
    let mut fonts = FontDefinitions::default();
    fonts.font_data.insert("korean".to_owned(), Arc::new(FontData::from_owned(bytes)));
    for family in [FontFamily::Proportional, FontFamily::Monospace] {
        fonts.families.entry(family).or_default().push("korean".to_owned());
    }
    ctx.set_fonts(fonts);
    std::env::var("LAMPODESK_LANG").ok().as_deref() != Some("en")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn started(id: u64, total: u64) -> TransferUpdate {
        TransferUpdate::Started { id, name: format!("{id}.bin"), total, again: Again::Send(PathBuf::from(format!("/tmp/{id}.bin"))) }
    }

    #[test]
    fn transfers_follow_their_updates() {
        let mut transfers = Transfers::default();
        transfers.apply(started(1, 100));
        transfers.apply(started(2, 50));
        assert_eq!(transfers.0[0].id, 2, "the newest transfer is listed first");
        assert_eq!(transfers.sending(), 2);

        transfers.apply(TransferUpdate::Progress { id: 1, sent: 40 });
        transfers.apply(TransferUpdate::Progress { id: 1, sent: 400 });
        assert_eq!(transfers.0[1].sent, 100, "progress never runs past the file's size");

        transfers.apply(TransferUpdate::Finished { id: 1, result: Ok(()) });
        transfers.apply(TransferUpdate::Finished { id: 2, result: Err("cancelled".into()) });
        assert_eq!(transfers.0[1].state, TransferState::Done);
        assert_eq!(transfers.0[0].state, TransferState::Failed("cancelled".into()));
        assert_eq!(transfers.sending(), 0);

        // News about a transfer the list never saw is ignored.
        transfers.apply(TransferUpdate::Progress { id: 9, sent: 1 });
        transfers.apply(TransferUpdate::Finished { id: 9, result: Ok(()) });
        assert_eq!(transfers.0.len(), 2);
    }

    #[test]
    fn the_list_forgets_old_finished_transfers_and_keeps_those_under_way() {
        let mut transfers = Transfers::default();
        transfers.apply(started(0, 10));
        for id in 1..=(MAX_LISTED as u64 + 50) {
            transfers.apply(started(id, 10));
            transfers.apply(TransferUpdate::Finished { id, result: Ok(()) });
        }
        assert_eq!(transfers.0.len(), MAX_LISTED);
        assert_eq!(transfers.0[0].id, MAX_LISTED as u64 + 50, "the newest is still first");
        assert!(transfers.0.iter().any(|t| t.id == 0), "the one still being sent is kept, old as it is");
        assert_eq!(transfers.sending(), 1);
    }

    #[test]
    fn sizes_read_naturally() {
        assert_eq!(human_size(0), "0 B");
        assert_eq!(human_size(1023), "1023 B");
        assert_eq!(human_size(1024), "1.0 KB");
        assert_eq!(human_size(4_404_019), "4.2 MB");
        assert_eq!(human_size(3 * 1024 * 1024 * 1024), "3.0 GB");
    }

    const WINDOW: Vec2 = Vec2::new(1280.0, 800.0);

    #[test]
    fn a_press_on_the_tab_that_does_not_travel_is_a_click() {
        let mut handle = Handle::new(HANDLE_DEFAULT);
        assert!(!handle.press(Pos2::new(640.0, 400.0), WINDOW, 0.0), "the picture is not the tab");
        assert_eq!(handle.release(), None);

        assert!(handle.press(Pos2::new(1270.0, 400.0), WINDOW, 0.0));
        assert!(handle.pressed());
        // A hand is never perfectly still.
        assert!(!handle.drag(Pos2::new(1270.0, 400.0 + DRAG_SLOP), WINDOW.y));
        assert!(!handle.dragging());
        assert_eq!(handle.release(), Some(HandleEvent::Clicked));
        assert_eq!(handle.at, HANDLE_DEFAULT, "a click leaves the tab where it was");
        assert_eq!(handle.release(), None, "one press, one event");
    }

    #[test]
    fn a_press_that_travels_moves_the_tab_and_is_not_a_click() {
        let mut handle = Handle::new(HANDLE_DEFAULT);
        assert!(handle.press(Pos2::new(1270.0, 410.0), WINDOW, 0.0));
        assert!(handle.drag(Pos2::new(1270.0, 510.0), WINDOW.y));
        assert!(handle.dragging());
        // The tab keeps under the pointer the spot that was pressed, not its centre.
        assert_eq!(handle.centre(WINDOW.y), 500.0);
        // Coming back near the start does not turn the move into a click.
        assert!(handle.drag(Pos2::new(1270.0, 411.0), WINDOW.y));
        assert!(handle.drag(Pos2::new(1270.0, 560.0), WINDOW.y));
        assert_eq!(handle.release(), Some(HandleEvent::Moved(550.0 / 800.0)));
        assert!(!handle.dragging());
    }

    #[test]
    fn sideways_and_diagonal_travel_count_as_drags() {
        let start = Pos2::new(1270.0, 400.0);
        for delta in [Vec2::new(-40.0, 0.0), Vec2::new(-3.0, 3.0)] {
            let mut handle = Handle::new(0.5);
            assert!(handle.press(start, WINDOW, 0.0));
            assert!(handle.drag(start + delta, WINDOW.y));
            let expected = (400.0 + delta.y) / WINDOW.y;
            assert_eq!(handle.release(), Some(HandleEvent::Moved(expected)));
        }
    }

    #[test]
    fn the_tab_stays_below_the_toolbar_and_inside_the_window() {
        let mut handle = Handle::new(HANDLE_DEFAULT);
        assert!(handle.press(Pos2::new(1270.0, 400.0), WINDOW, 0.0));
        // The tab is at its tallest while held; that is the height that has to fit.
        let reach = HANDLE_HELD_HEIGHT / 2.0;
        handle.drag(Pos2::new(1270.0, -5_000.0), WINDOW.y);
        assert!((handle.centre(WINDOW.y) - reach - TOOLBAR_HEIGHT).abs() < 0.01);
        handle.drag(Pos2::new(1270.0, 5_000.0), WINDOW.y);
        assert!((handle.centre(WINDOW.y) + reach - WINDOW.y).abs() < 0.01);
        handle.release();

        // A place remembered from a taller window, or nonsense in the file, still lands inside.
        for at in [-3.0, 0.0, 1.0, 7.5, f32::NAN, f32::INFINITY] {
            let centre = Handle::new(at).centre(300.0);
            assert!(centre - reach >= TOOLBAR_HEIGHT - 0.01 && centre + reach <= 300.01, "{at}: {centre}");
        }
        // A window too short for it keeps it under the toolbar rather than over it.
        assert_eq!(Handle::new(0.5).centre(100.0) - reach, TOOLBAR_HEIGHT);
    }

    #[test]
    fn the_tab_stands_beside_the_file_panel() {
        let mut handle = Handle::new(HANDLE_DEFAULT);
        let beside = handle.hit_rect(WINDOW, PANEL_WIDTH);
        assert_eq!(beside.right(), WINDOW.x - PANEL_WIDTH);
        assert!(!handle.press(Pos2::new(1270.0, 400.0), WINDOW, PANEL_WIDTH), "that is the panel now");
        assert!(handle.press(Pos2::new(WINDOW.x - PANEL_WIDTH - 10.0, 400.0), WINDOW, PANEL_WIDTH));
    }
}
