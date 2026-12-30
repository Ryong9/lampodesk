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
use winit::keyboard::{KeyCode, ModifiersState, PhysicalKey};
use winit::window::{CursorIcon, Window};

use crate::prefs::SystemKeys;
use crate::render::Overlay;
use crate::shortcuts::{self, Chord, Function, Refusal, Shortcuts};
use crate::words::reason_in;

/// Height of the toolbar and width of the file panel, in logical points.
pub const TOOLBAR_HEIGHT: f32 = 48.0;
/// As many displays as get a tab each in the toolbar; a machine with more has a menu.
const MAX_DISPLAY_TABS: usize = 6;
/// The little screen in each display's tab, and the room between it and the tab's number.
const DISPLAY_ICON: Vec2 = Vec2::new(15.0, 10.0);
const DISPLAY_ICON_GAP: f32 = 5.0;
/// The two little screens side by side in the tab for every display at once.
const ALL_DISPLAYS_ICON: Vec2 = Vec2::new(21.0, 9.0);
const DISPLAY_TAB_INSET: f32 = 3.0;
const DISPLAY_REFRESH: f32 = 28.0;
/// What is left of the toolbar for the machine's name before the displays go into a menu.
const TITLE_ROOM: f32 = 72.0;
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
const BAR_HOVER: Color32 = Color32::from_rgb(0x2A, 0x2F, 0x3A);
const BAR_PRESSED: Color32 = Color32::from_rgb(0x34, 0x3A, 0x48);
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
const ACCENT_TINT: Color32 = Color32::from_rgb(0xE8, 0xEA, 0xFB);
/// Width of the shortcut settings, and of the names of the functions in them.
const SHORTCUTS_WIDTH: f32 = 520.0;
const FUNCTION_WIDTH: f32 = 150.0;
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
    /// Zero refreshes the list, otherwise select a one-based monitor number.
    Display(u32),
    ToggleFullscreen,
    Disconnect,
    ToggleViewOnly,
    /// When the keys Windows keeps for itself are taken from now on.
    SetSystemKeys(SystemKeys),
    /// The shortcuts from now on; worth remembering.
    SetShortcuts(Shortcuts),
    /// The shortcut settings opened or closed: while they are open the keyboard is theirs, and
    /// nothing may stay held on the remote machine.
    KeyboardMoved,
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
    pub displays: &'a crate::displays::Displays,
    pub stats: &'a str,
    pub fullscreen: bool,
    pub view_only: bool,
    /// False where there is no session to send input or files to (playing a file back).
    pub in_session: bool,
    /// When the keys the viewer's system keeps for itself are sent to the remote machine;
    /// `None` where the viewer cannot take them.
    pub system_keys: Option<SystemKeys>,
    pub shortcuts: &'a Shortcuts,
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
    /// A menu of the toolbar is open, as of the last frame: a press beside it closes it and is
    /// not for the remote screen.
    menu_open: bool,
    /// The shortcut settings are open. They have the keyboard then.
    shortcuts_open: bool,
    /// The function the next combination pressed is given to.
    recording: Option<Function>,
    /// Why the last combination pressed was not taken.
    shortcut_note: Option<String>,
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
            menu_open: false,
            shortcuts_open: false,
            recording: None,
            shortcut_note: None,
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
        // The settings cover the remote screen, and a press beside an open menu closes it.
        if self.shortcuts_open || self.menu_open {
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
            if self.shortcuts_open {
                self.shortcut_settings(ui.ctx(), view, &mut actions);
            }
        });
        self.menu_open = egui::Popup::is_any_open(&self.ctx);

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
        bar_style(ui.visuals_mut());
        // The two sides are drawn by two closures: the left one keeps what it was asked for
        // to itself until both are done.
        let korean = self.korean;
        let mut displays_asked = Vec::new();
        egui::containers::Sides::new().height(TOOLBAR_HEIGHT - 12.0).shrink_left().show(
            ui,
            |ui| {
                // What is being looked at stands on the left: the machine, then which of its
                // displays. The name gives way before the displays do.
                let displays = if view.in_session { Self::display_tabs_width(ui, view.displays, korean) } else { None };
                let beside = displays.map_or(0.0, |width| width + SEPARATOR_WIDTH);
                let as_menu = displays.is_some_and(|_| ui.available_width() - beside < TITLE_ROOM);
                let folded = DISPLAY_MENU_ROOM + Self::display_all_tab_room(ui, view.displays, korean);
                let room = if as_menu { (ui.available_width() - folded).max(0.0) } else { (ui.available_width() - beside).max(0.0) };
                ui.allocate_ui_with_layout(Vec2::new(room, ui.available_height()), egui::Layout::top_down(Align::Min), |ui| {
                    ui.set_max_width(room);
                    ui.spacing_mut().item_spacing.y = 0.0;
                    let title = RichText::new(view.status).color(BAR_INK).strong();
                    ui.add(egui::Label::new(title).truncate()).on_hover_text(view.status);
                    if !view.stats.is_empty() {
                        let stats = RichText::new(view.stats).color(BAR_MUTED).small();
                        ui.add(egui::Label::new(stats).truncate()).on_hover_text(view.stats);
                    }
                });
                if view.in_session && !view.displays.tabs().is_empty() {
                    separator(ui);
                    Self::display_button(ui, view.displays, korean, as_menu, &mut displays_asked);
                }
            },
            |ui| {
                // What can be done stands on the right, leaving last and apart.
                let leave = Button::new(RichText::new(self.t("접속 끊기", "Disconnect")).color(DANGER_INK).strong())
                    .fill(DANGER)
                    .corner_radius(CornerRadius::same(8))
                    .min_size(Vec2::new(0.0, 34.0));
                if ui.add(leave).clicked() {
                    actions.push(Action::Disconnect);
                }
                separator(ui);
                let full = if view.fullscreen { self.t("전체 화면 끝내기", "Exit full screen") } else { self.t("전체 화면", "Full screen") };
                let shortcut = if cfg!(target_os = "macos") { "Ctrl+Cmd+F" } else { "Ctrl+Alt+Enter" };
                let tip = format!("{} {shortcut}", self.t("단축키", "Shortcut:"));
                if ui.add(bar_button(full, view.fullscreen)).on_hover_text(tip).clicked() {
                    actions.push(Action::ToggleFullscreen);
                }
                if view.in_session {
                    let mode = if view.view_only { self.t("보기 전용 켜짐", "View only: on") } else { self.t("보기 전용 꺼짐", "View only: off") };
                    if ui.add(bar_button(mode, view.view_only)).clicked() {
                        actions.push(Action::ToggleViewOnly);
                    }
                    self.keyboard_button(ui, view, actions);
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
            },
        );
        actions.append(&mut displays_asked);
    }

    /// The tabs the toolbar shows: first one for every display in one picture, where the host
    /// has that, and then one for each display. The first stays where it is however many
    /// displays there are.
    fn display_entries(picker: &crate::displays::Displays, korean: bool) -> Vec<DisplayEntry> {
        let t = |ko: &'static str, en: &'static str| if korean { ko } else { en };
        let name = t("모니터", "Display");
        let mut entries = Vec::new();
        if picker.all_offered() {
            entries.push(DisplayEntry {
                number: crate::displays::ALL,
                text: t("전체", "All").to_string(),
                tip: t("모든 모니터를 한 화면에", "Every display in one picture").to_string(),
                primary: false,
            });
        }
        entries.extend(picker.tabs().iter().map(|tab| {
            let primary = if tab.primary { t(" · 주 모니터", " · main display") } else { "" };
            DisplayEntry {
                number: tab.number,
                text: tab.label.to_string(),
                tip: format!("{name} {}{primary} · {} × {}", tab.label, tab.width, tab.height),
                primary: tab.primary,
            }
        }));
        entries
    }

    /// How wide each tab is: its little screen or screens, its number or word, and room
    /// around them.
    fn display_tab_widths(ui: &Ui, entries: &[DisplayEntry]) -> Vec<f32> {
        entries
            .iter()
            .map(|entry| {
                let text = ui.painter().layout_no_wrap(entry.text.clone(), FontId::proportional(14.0), BAR_INK).size().x;
                entry.icon_width() + DISPLAY_ICON_GAP + text + 16.0
            })
            .collect()
    }

    /// The room the display tabs take in the toolbar. None for a machine that has not said
    /// what displays it has, and for one with so many that they are in a menu.
    fn display_tabs_width(ui: &Ui, picker: &crate::displays::Displays, korean: bool) -> Option<f32> {
        let tabs = picker.tabs();
        if tabs.is_empty() || tabs.len() > MAX_DISPLAY_TABS {
            return None;
        }
        let warning = if picker.failed { 18.0 } else { 0.0 };
        let entries = Self::display_entries(picker, korean);
        Some(Self::display_tab_widths(ui, &entries).iter().sum::<f32>() + DISPLAY_TAB_INSET * 2.0 + warning + 4.0 + DISPLAY_REFRESH)
    }

    /// The tab for every display in one picture, alone: what is left of the tabs when the
    /// displays themselves are in a menu. Empty where the host has no such picture.
    fn display_all_entry(picker: &crate::displays::Displays, korean: bool) -> Vec<DisplayEntry> {
        Self::display_entries(picker, korean).into_iter().filter(|entry| entry.number == crate::displays::ALL).collect()
    }

    /// The room that tab takes beside the menu, with the spacing after it.
    fn display_all_tab_room(ui: &Ui, picker: &crate::displays::Displays, korean: bool) -> f32 {
        let all = Self::display_all_entry(picker, korean);
        if all.is_empty() {
            return 0.0;
        }
        Self::display_tab_widths(ui, &all).iter().sum::<f32>() + DISPLAY_TAB_INSET * 2.0 + ui.spacing().item_spacing.x
    }

    /// Draws `entries` as tabs on one plate, with `beside` of room kept free after it for
    /// what belongs to the tabs. Gives all of that room, and the plate within it.
    fn display_tab_plate(ui: &mut Ui, picker: &crate::displays::Displays, entries: &[DisplayEntry], beside: f32, actions: &mut Vec<Action>) -> (Rect, Rect) {
        let (busy, chosen) = (picker.busy(), picker.chosen());
        let dim = |colour: Color32| if busy { colour.gamma_multiply(0.55) } else { colour };
        let painter = ui.painter().clone();
        let words = |entry: &DisplayEntry, colour| painter.layout_no_wrap(entry.text.clone(), FontId::proportional(14.0), colour);
        let widths = Self::display_tab_widths(ui, entries);
        let plate_width = widths.iter().sum::<f32>() + DISPLAY_TAB_INSET * 2.0;
        let (rect, _) = ui.allocate_exact_size(Vec2::new(plate_width + beside, 34.0), egui::Sense::hover());

        let plate = Rect::from_min_size(rect.min, Vec2::new(plate_width, rect.height()));
        painter.rect(plate, CornerRadius::same(8), BAR, Stroke::new(1.0, BAR_LINE), StrokeKind::Inside);
        let mut left = plate.left() + DISPLAY_TAB_INSET;
        for (entry, width) in entries.iter().zip(&widths) {
            let place = Rect::from_min_size(Pos2::new(left, plate.top() + DISPLAY_TAB_INSET), Vec2::new(*width, plate.height() - DISPLAY_TAB_INSET * 2.0));
            left += width;
            let on = entry.number == chosen;
            let tip = entry.tip.as_str();
            let response = ui.interact(place, ui.scope_id().with(("display tab", entry.number)), egui::Sense::click());
            let enabled = !busy;
            response.widget_info(|| egui::WidgetInfo::selected(egui::Role::RadioButton, enabled, on, tip));
            // What lies under the tab's drawing, for the star to be cut out of the screen it sits on.
            let under = if on {
                painter.rect(place, CornerRadius::same(6), dim(BAR_ON), Stroke::new(1.0, dim(BAR_ON_LINE)), StrokeKind::Inside);
                dim(BAR_ON)
            } else if !busy && response.is_pointer_button_down_on() {
                painter.rect_filled(place, CornerRadius::same(6), BAR_PRESSED);
                BAR_PRESSED
            } else if !busy && response.hovered() {
                painter.rect_filled(place, CornerRadius::same(6), BAR_HOVER);
                BAR_HOVER
            } else {
                BAR
            };
            if response.has_focus() {
                painter.rect_stroke(place, CornerRadius::same(6), Stroke::new(1.5, BAR_ON_LINE), StrokeKind::Outside);
            }
            // A small screen on its stand, then which one it is. The primary display's screen
            // carries a star: a mark that needs no word, and no language. Every display at
            // once is two screens side by side.
            let ink = dim(if on { BAR_INK } else { BAR_MUTED });
            let text = words(entry, ink);
            let icon = entry.icon_width();
            let start = place.center().x - (icon + DISPLAY_ICON_GAP + text.size().x) / 2.0;
            let centre = Pos2::new(start + icon / 2.0, place.center().y);
            if entry.number == crate::displays::ALL {
                all_displays_icon(&painter, centre, ink);
            } else {
                display_icon(&painter, centre, ink, entry.primary.then_some(under));
            }
            painter.galley(Pos2::new(start + icon + DISPLAY_ICON_GAP, place.center().y - text.size().y / 2.0), text, ink);
            if response.on_hover_text(tip).clicked() && !busy && !on {
                actions.push(Action::Display(entry.number));
            }
        }
        (rect, plate)
    }

    /// The remote machine's displays, one tab each, in the order they stand in on its desk:
    /// one click goes to another display. The primary one says so. More displays than fit
    /// beside the other buttons go into a menu, in the same order; every display in one
    /// picture keeps its tab, left of that menu.
    fn display_button(ui: &mut Ui, picker: &crate::displays::Displays, korean: bool, as_menu: bool, actions: &mut Vec<Action>) {
        let tabs = picker.tabs();
        if tabs.is_empty() {
            return;
        }
        if as_menu || tabs.len() > MAX_DISPLAY_TABS {
            let all = Self::display_all_entry(picker, korean);
            if !all.is_empty() {
                Self::display_tab_plate(ui, picker, &all, 0.0, actions);
            }
            Self::display_menu(ui, picker, &tabs, korean, actions);
            return;
        }
        let t = |ko: &'static str, en: &'static str| if korean { ko } else { en };
        let busy = picker.busy();
        let dim = |colour: Color32| if busy { colour.gamma_multiply(0.55) } else { colour };
        let entries = Self::display_entries(picker, korean);
        let warning = if picker.failed { 18.0 } else { 0.0 };
        let (rect, plate) = Self::display_tab_plate(ui, picker, &entries, warning + 4.0 + DISPLAY_REFRESH, actions);
        let painter = ui.painter().clone();

        let mut right = plate.right();
        if picker.failed {
            let place = Rect::from_min_size(Pos2::new(right, rect.top()), Vec2::new(warning, rect.height()));
            right += warning;
            let sign = painter.layout_no_wrap("!".to_owned(), FontId::proportional(15.0), DANGER);
            painter.galley(place.center() - sign.size() / 2.0, sign, DANGER);
            ui.interact(place, ui.scope_id().with("display failed"), egui::Sense::hover())
                .on_hover_text(t("선택한 화면을 열지 못했습니다.", "Could not open that display."));
        }

        // Displays connected or moved since the list was made are found by asking again.
        let place = Rect::from_min_size(Pos2::new(right + 4.0, rect.top() + 3.0), Vec2::new(DISPLAY_REFRESH, rect.height() - 6.0));
        let response = ui.interact(place, ui.scope_id().with("display refresh"), egui::Sense::click());
        let tip = t("모니터 목록 새로고침", "Refresh the displays");
        response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, !busy, tip));
        if !busy && response.is_pointer_button_down_on() {
            painter.rect_filled(place, CornerRadius::same(6), BAR_PRESSED);
        } else if !busy && response.hovered() {
            painter.rect_filled(place, CornerRadius::same(6), BAR_HOVER);
        }
        if response.has_focus() {
            painter.rect_stroke(place, CornerRadius::same(6), Stroke::new(1.5, BAR_ON_LINE), StrokeKind::Outside);
        }
        turning_arrow(&painter, place.center(), 6.0, Stroke::new(1.5, dim(if response.hovered() { BAR_INK } else { BAR_MUTED })));
        if response.on_hover_text(tip).clicked() && !busy {
            actions.push(Action::Display(0));
        }
    }

    /// The displays as a menu, for a machine with more of them than there is room for tabs.
    /// Every display in one picture is not in it: that has its tab beside the menu.
    fn display_menu(ui: &mut Ui, picker: &crate::displays::Displays, tabs: &[crate::displays::Tab], korean: bool, actions: &mut Vec<Action>) {
        let t = |ko: &'static str, en: &'static str| if korean { ko } else { en };
        if picker.busy() {
            ui.add_enabled(false, bar_button(t("전환 중…", "Switching…"), true));
            return;
        }
        let name = t("모니터", "Display");
        let chosen = picker.chosen();
        // Every display at once has its tab beside this menu: the menu names no display then.
        let shown = match tabs.iter().find(|tab| tab.number == chosen) {
            Some(tab) => format!(" {}", tab.label),
            None if chosen == crate::displays::ALL => String::new(),
            None => " 0".to_string(),
        };
        let label = format!("{name}{shown} {}", if picker.failed { "!" } else { "▼" });
        egui::containers::menu::MenuButton::from_button(bar_button(&label, false)).ui(ui, |ui| {
            ui.set_min_width(226.0);
            if picker.failed {
                ui.label(t("선택한 화면을 열지 못했습니다.", "Could not open that display."));
            }
            egui::ScrollArea::vertical().max_height(280.0).show(ui, |ui| {
                for tab in tabs {
                    let primary = if tab.primary { t(" (주)", " (main)") } else { "" };
                    let row = format!("{name} {}{primary} · {} × {}", tab.label, tab.width, tab.height);
                    if radio(ui, tab.number == chosen, &row).clicked() {
                        if tab.number != chosen {
                            actions.push(Action::Display(tab.number));
                        }
                        ui.close();
                    }
                }
            });
            ui.separator();
            if ui.button(t("목록 새로고침", "Refresh displays")).clicked() {
                actions.push(Action::Display(0));
                ui.close();
            }
        });
    }

    /// The toolbar's way to the keyboard's settings. Where the system's own keys can be taken
    /// it is a menu with that setting in it; elsewhere it opens the shortcuts at once.
    fn keyboard_button(&mut self, ui: &mut Ui, view: &View<'_>, actions: &mut Vec<Action>) {
        let Some(mode) = view.system_keys else {
            if ui.add(bar_button(self.t("단축키", "Shortcuts"), self.shortcuts_open)).clicked() {
                self.open_shortcuts(actions);
            }
            return;
        };
        let label = (
            RichText::new(self.t("키보드", "Keyboard")).color(BAR_INK),
            RichText::new("▼").color(BAR_MUTED).size(9.0),
        );
        let button = Button::new(label).corner_radius(CornerRadius::same(8)).min_size(Vec2::new(0.0, 34.0));
        egui::containers::menu::MenuButton::from_button(button).ui(ui, |ui| {
            ui.set_min_width(250.0);
            if ui.button(self.t("단축키 설정…", "Shortcuts…")).clicked() {
                self.open_shortcuts(actions);
            }
            ui.separator();
            ui.label(
                RichText::new(self.t("시스템 키 보내기 (Windows 키, Alt+Tab 등)", "Send the system's keys (Windows key, Alt+Tab, …)"))
                    .small()
                    .color(BAR_MUTED),
            );
            for choice in SystemKeys::ALL {
                let text = match choice {
                    SystemKeys::FullScreen => self.t("전체 화면에서", "In full screen"),
                    SystemKeys::Always => self.t("항상", "Always"),
                    SystemKeys::Never => self.t("보내지 않음", "Never"),
                };
                if radio(ui, mode == choice, text).clicked() && mode != choice {
                    actions.push(Action::SetSystemKeys(choice));
                }
            }
        });
    }

    fn open_shortcuts(&mut self, actions: &mut Vec<Action>) {
        if !self.shortcuts_open {
            self.shortcuts_open = true;
            actions.push(Action::KeyboardMoved);
        }
    }

    fn close_shortcuts(&mut self, actions: &mut Vec<Action>) {
        if self.shortcuts_open {
            self.shortcuts_open = false;
            self.recording = None;
            self.shortcut_note = None;
            actions.push(Action::KeyboardMoved);
        }
    }

    /// Whether the keyboard is the shortcut settings' for now, and not the remote machine's.
    pub fn takes_keyboard(&self) -> bool {
        self.shortcuts_open
    }

    /// A key pressed while the settings have the keyboard: Esc steps back, and a combination
    /// pressed after "Add" is given to the function it was asked for.
    pub fn key_pressed(&mut self, modifiers: ModifiersState, key: PhysicalKey, shortcuts: &Shortcuts) {
        if key == PhysicalKey::Code(KeyCode::Escape) {
            match self.recording.take() {
                Some(_) => self.shortcut_note = None,
                None => {
                    let mut actions = std::mem::take(&mut self.pending);
                    self.close_shortcuts(&mut actions);
                    self.pending = actions;
                }
            }
            return;
        }
        let Some(function) = self.recording else { return };
        // Held on the way to the combination: it is not pressed yet.
        if shortcuts::is_modifier(key) {
            return;
        }
        let mut changed = shortcuts.clone();
        let taken = Chord::pressed(modifiers, key).ok_or((Refusal::NotAKey, None)).and_then(|chord| {
            changed.add(function, chord).map_err(|why| (why, Some(chord)))
        });
        match taken {
            Ok(()) => {
                self.recording = None;
                self.shortcut_note = None;
                self.pending.push(Action::SetShortcuts(changed));
            }
            Err((why, chord)) => self.shortcut_note = Some(self.refusal(why, chord)),
        }
    }

    /// Why a combination was not taken, for the person who pressed it.
    fn refusal(&self, why: Refusal, chord: Option<Chord>) -> String {
        let keys = chord.map(|chord| chord.label()).unwrap_or_default();
        let system = if cfg!(target_os = "macos") { "macOS" } else { "Windows" };
        match (why, self.korean) {
            (Refusal::NotAKey, true) => "이 키는 단축키로 쓸 수 없습니다.".into(),
            (Refusal::NotAKey, false) => "This key cannot be a shortcut.".into(),
            (Refusal::FullScreen, true) => format!("{keys}: 전체 화면에 고정된 단축키입니다."),
            (Refusal::FullScreen, false) => format!("{keys} is the fixed shortcut for full screen."),
            (Refusal::KeptBySystem, true) => format!("{keys}: {system}가 먼저 처리하는 조합입니다."),
            (Refusal::KeptBySystem, false) => format!("{keys} is acted on by {system} before this window is given it."),
            (Refusal::Types, true) => format!("{keys}: 글자를 입력하는 키입니다. Ctrl이나 Alt와 함께 누르세요."),
            (Refusal::Types, false) => format!("{keys} types something. Press it with Ctrl or Alt."),
            (Refusal::Taken, true) => format!("{keys}: 이미 쓰고 있는 단축키입니다."),
            (Refusal::Taken, false) => format!("{keys} is a shortcut already."),
            (Refusal::Full, true) => format!("한 기능에 {}개까지 넣을 수 있습니다.", shortcuts::MOST),
            (Refusal::Full, false) => format!("A function has {} shortcuts at most.", shortcuts::MOST),
        }
    }

    /// Opens or closes the file panel, as its button does. In full screen the panel comes with
    /// the toolbar.
    pub fn toggle_files(&mut self, fullscreen: bool) {
        self.panel_open = !self.panel_open;
        if self.panel_open && fullscreen {
            self.toolbar_open = true;
        }
    }

    /// The shortcut settings, over the remote screen: every function with its combinations.
    fn shortcut_settings(&mut self, ctx: &egui::Context, view: &View<'_>, actions: &mut Vec<Action>) {
        let frame = Frame::new()
            .fill(SURFACE)
            .stroke(Stroke::new(1.0, LINE))
            .corner_radius(CornerRadius::same(12))
            .inner_margin(Margin::symmetric(22, 18));
        let modal = egui::Modal::new(egui::Id::unique("shortcuts")).frame(frame).show(ctx, |ui| {
            *ui.visuals_mut() = egui::Visuals::light();
            ui.visuals_mut().override_text_color = Some(INK);
            ui.visuals_mut().widgets.inactive.bg_stroke = Stroke::new(1.0, LINE);
            ui.set_width(SHORTCUTS_WIDTH);
            let mut close = false;

            ui.horizontal(|ui| {
                ui.label(RichText::new(self.t("단축키 설정", "Shortcuts")).size(17.0).strong());
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.label(RichText::new(self.t("바꾸면 바로 적용되고 저장됩니다.", "A change counts at once and is kept.")).small().color(MUTED));
                });
            });
            ui.add_space(4.0);

            let own_key = match (cfg!(target_os = "macos"), self.korean) {
                (true, true) => "오른쪽 Command",
                (true, false) => "Right Command",
                (false, true) => "한/영 키",
                (false, false) => "Hangul/English key",
            };
            let fixed = self.t("고정", "Fixed");
            let rows = [
                (self.t("한/영 전환", "Hangul/English"), Some(Function::Hangul), Some(own_key.to_string())),
                (self.t("전체 화면", "Full screen"), None, Some(Chord::full_screen().label())),
                (self.t("보기 전용 켜기·끄기", "View only on and off"), Some(Function::ViewOnly), None),
                (self.t("파일 전송", "Files"), Some(Function::Files), None),
                (self.t("접속 끊기", "Disconnect"), Some(Function::Disconnect), None),
            ];
            for (name, function, built_in) in rows {
                ui.separator();
                ui.horizontal(|ui| {
                    ui.set_min_height(30.0);
                    ui.allocate_ui_with_layout(Vec2::new(FUNCTION_WIDTH, 20.0), Layout::left_to_right(Align::Center), |ui| {
                        ui.set_min_width(FUNCTION_WIDTH);
                        ui.label(name);
                    });
                    if let Some(built_in) = &built_in {
                        chip(ui, built_in, GROUND, LINE, false);
                    }
                    let Some(function) = function else {
                        ui.label(RichText::new(fixed).small().color(MUTED));
                        return;
                    };
                    for chord in view.shortcuts.of(function) {
                        if chip(ui, &chord.label(), GROUND, LINE, true) {
                            let mut changed = view.shortcuts.clone();
                            changed.remove(function, *chord);
                            actions.push(Action::SetShortcuts(changed));
                            self.shortcut_note = None;
                        }
                    }
                    if self.recording == Some(function) {
                        chip(ui, self.t("키 조합을 누르세요 · Esc 취소", "Press the keys · Esc cancels"), ACCENT_TINT, ACCENT, false);
                    } else if view.shortcuts.of(function).len() < shortcuts::MOST {
                        let add = Button::new(RichText::new(self.t("+ 추가", "+ Add")).color(ACCENT)).fill(SURFACE).stroke(Stroke::new(1.0, LINE));
                        if ui.add(add).clicked() {
                            self.recording = Some(function);
                            self.shortcut_note = None;
                        }
                    }
                });
            }
            ui.separator();

            if let Some(note) = &self.shortcut_note {
                ui.label(RichText::new(note).small().color(BAD));
            }
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(self.t(
                        "여기서 정한 조합은 원격 PC 대신 뷰어가 받아 처리합니다.",
                        "A combination set here is carried out by the viewer and not sent to the remote PC.",
                    ))
                    .small()
                    .color(MUTED),
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let done = Button::new(RichText::new(self.t("닫기", "Close")).color(Color32::WHITE).strong()).fill(ACCENT);
                    if ui.add(done).clicked() {
                        close = true;
                    }
                    let reset = Button::new(self.t("기본값으로", "Defaults")).fill(SURFACE).stroke(Stroke::new(1.0, LINE));
                    if ui.add(reset).clicked() && *view.shortcuts != Shortcuts::default() {
                        actions.push(Action::SetShortcuts(Shortcuts::default()));
                        self.recording = None;
                        self.shortcut_note = None;
                    }
                });
            });
            close
        });
        if modal.inner || modal.should_close() {
            self.close_shortcuts(actions);
        }
    }

    fn file_panel(&mut self, ui: &mut Ui, actions: &mut Vec<Action>) {
        // The panel is light on a dark toolbar's theme.
        *ui.visuals_mut() = egui::Visuals::light();
        ui.visuals_mut().override_text_color = Some(INK);
        // As in the toolbar: outlines of one width, so that a button keeps its size under the
        // pointer.
        ui.visuals_mut().widgets.inactive.bg_stroke = Stroke::new(1.0, LINE);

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
/// The toolbar's colours for a button at rest, under the pointer and pressed, so that it lights
/// up there. An outline given to a button itself is drawn in every state, while egui takes the
/// width of the state's own outline out of the padding: with outlines of different widths a
/// button changed size under the pointer. Here every state has one of the same width.
fn bar_style(visuals: &mut egui::Visuals) {
    visuals.selection.bg_fill = BAR_ON;
    for (state, fill, line) in [
        (&mut visuals.widgets.inactive, BAR, BAR_LINE),
        (&mut visuals.widgets.hovered, BAR_HOVER, HANDLE_LINE),
        (&mut visuals.widgets.active, BAR_PRESSED, BAR_ON_LINE),
    ] {
        state.weak_bg_fill = fill;
        state.bg_stroke = Stroke::new(1.0, line);
        state.expansion = 0.0;
    }
}

/// A key combination as the shortcut settings show it. Returns whether its "remove" was pressed.
fn chip(ui: &mut Ui, text: &str, fill: Color32, line: Color32, removable: bool) -> bool {
    let mut remove = false;
    Frame::new().fill(fill).stroke(Stroke::new(1.0, line)).corner_radius(CornerRadius::same(6)).inner_margin(Margin::symmetric(8, 3)).show(ui, |ui| {
        ui.spacing_mut().item_spacing.x = 4.0;
        ui.label(RichText::new(text).size(13.0));
        if removable {
            remove = ui.add(Button::new(RichText::new("×").size(13.0).color(MUTED)).frame(false)).clicked();
        }
    });
    remove
}

/// A button of the toolbar; `on` for one that shows a setting that is on.
fn bar_button(text: &str, on: bool) -> Button<'_> {
    Button::new(RichText::new(text).color(BAR_INK)).selected(on).corner_radius(CornerRadius::same(8)).min_size(Vec2::new(0.0, 34.0))
}

/// One of a set of radio buttons in the toolbar's menu. The one chosen is a coloured circle
/// with a light dot in it and the others are empty outlines, as in the controller. Drawn here
/// and not taken from a font. The whole row takes the click.
fn radio(ui: &mut Ui, selected: bool, label: &str) -> egui::Response {
    const SIDE: f32 = 16.0;
    const GAP: f32 = 8.0;
    let wrap = (ui.available_width() - SIDE - GAP).max(40.0);
    let galley = egui::WidgetText::from(label).into_galley(ui, Some(egui::TextWrapMode::Wrap), wrap, TextStyle::Body);
    let line = ui.text_style_height(&TextStyle::Body);
    let size = Vec2::new(SIDE + GAP + galley.size().x, galley.size().y.max(24.0));
    let (rect, response) = ui.allocate_exact_size(size, egui::Sense::click());
    let enabled = ui.is_enabled();
    response.widget_info(|| egui::WidgetInfo::selected(egui::Role::RadioButton, enabled, selected, label));
    if ui.is_rect_visible(rect) {
        let top = rect.top() + (size.y - galley.size().y) / 2.0;
        let centre = Pos2::new(rect.left() + SIDE / 2.0, top + line / 2.0);
        let line_colour = if response.hovered() { BAR_INK } else { HANDLE_LINE };
        if selected {
            ui.painter().circle(centre, SIDE / 2.0 - 0.75, BAR_ON, Stroke::new(1.5, BAR_ON_LINE));
            ui.painter().circle_filled(centre, SIDE * 0.2, BAR_INK);
        } else {
            ui.painter().circle_stroke(centre, SIDE / 2.0 - 0.75, Stroke::new(1.5, line_colour));
        }
        if response.has_focus() {
            ui.painter().circle_stroke(centre, SIDE / 2.0 + 3.0, Stroke::new(1.5, BAR_ON_LINE));
        }
        ui.painter().galley(Pos2::new(rect.left() + SIDE + GAP, top), galley, ui.visuals().text_color());
    }
    response
}

/// The room a [`separator`] takes, with the spacing on either side of it.
const SEPARATOR_WIDTH: f32 = 9.0 + 2.0 * 8.0;
/// The room the displays take as a menu button.
const DISPLAY_MENU_ROOM: f32 = 120.0;

/// A thin upright line between two groups of the toolbar.
fn separator(ui: &mut Ui) {
    let (rect, _) = ui.allocate_exact_size(Vec2::new(9.0, 26.0), egui::Sense::hover());
    ui.painter().vline(rect.center().x, rect.y_range(), Stroke::new(1.0, BAR_LINE));
}

/// One tab of the displays: a display, or every display in one picture.
struct DisplayEntry {
    /// What a click asks for: the display's place in the host's list, or
    /// [`crate::displays::ALL`].
    number: u32,
    /// What the tab says beside its little screen.
    text: String,
    tip: String,
    primary: bool,
}

impl DisplayEntry {
    fn icon_width(&self) -> f32 {
        if self.number == crate::displays::ALL { ALL_DISPLAYS_ICON.x } else { DISPLAY_ICON.x }
    }
}

/// Two small screens side by side on one stand, centred on `centre`: every display at once.
fn all_displays_icon(painter: &Painter, centre: Pos2, colour: Color32) {
    let outline = Stroke::new(1.4, colour);
    let both = Rect::from_center_size(centre - Vec2::new(0.0, 1.5), ALL_DISPLAYS_ICON);
    let side = (ALL_DISPLAYS_ICON.x - 1.0) / 2.0;
    for left in [both.left(), both.right() - side] {
        let screen = Rect::from_min_size(Pos2::new(left, both.top()), Vec2::new(side, both.height()));
        painter.rect_stroke(screen, CornerRadius::same(2), outline, StrokeKind::Inside);
    }
    let foot = both.bottom() + 3.0;
    painter.line_segment([Pos2::new(both.center().x - 5.5, foot), Pos2::new(both.center().x + 5.5, foot)], outline);
}

/// A small screen on its stand, centred on `centre`. With `star`, the colour of what lies
/// under it, a star is set on the screen's lower right corner: the primary display.
fn display_icon(painter: &Painter, centre: Pos2, colour: Color32, star: Option<Color32>) {
    let screen = Rect::from_center_size(centre - Vec2::new(0.0, 1.5), DISPLAY_ICON);
    let outline = Stroke::new(1.4, colour);
    painter.rect_stroke(screen, CornerRadius::same(2), outline, StrokeKind::Inside);
    let foot = screen.bottom() + 3.0;
    painter.line_segment([Pos2::new(screen.center().x - 3.5, foot), Pos2::new(screen.center().x + 3.5, foot)], outline);
    let Some(under) = star else { return };
    use std::f32::consts::TAU;
    let at = Pos2::new(screen.right() - 0.5, screen.bottom() + 0.5);
    // Cut out of the screen and its stand first, so that the star's points stay clear.
    painter.circle_filled(at, 5.6, under);
    let point = |step: usize| {
        let angle = -TAU / 4.0 + TAU * step as f32 / 10.0;
        at + Vec2::new(angle.cos(), angle.sin()) * if step % 2 == 0 { 4.6 } else { 2.0 }
    };
    // Ten slices about the middle: a star is not convex, each slice is.
    for step in 0..10 {
        painter.add(egui::Shape::convex_polygon(vec![at, point(step), point(step + 1)], colour, Stroke::NONE));
    }
}

/// An arrow going round, for "ask again". Drawn here and not taken from a font.
fn turning_arrow(painter: &Painter, centre: Pos2, radius: f32, stroke: Stroke) {
    use std::f32::consts::TAU;
    // Clockwise on the screen, from the upper right round to the top, leaving a gap for the head.
    let (from, to) = (-TAU * 0.10, TAU * 0.70);
    let at = |angle: f32| centre + Vec2::new(angle.cos(), angle.sin()) * radius;
    painter.line((0..=20).map(|step| at(from + (to - from) * step as f32 / 20.0)).collect(), stroke);
    let tip = at(to);
    let along = Vec2::new(-to.sin(), to.cos());
    let outward = Vec2::new(to.cos(), to.sin());
    let back = tip - along * (radius * 0.7);
    painter.line(vec![back + outward * (radius * 0.55), tip, back - outward * (radius * 0.55)], stroke);
}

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

    /// What a frame painted as boxes, with a button of the toolbar in it and the pointer there
    /// or not: their bounds and fills.
    fn boxes(ctx: &egui::Context, on: bool, events: Vec<egui::Event>) -> (Rect, Vec<(Rect, Color32)>) {
        fn collect(shape: &egui::Shape, into: &mut Vec<(Rect, Color32)>) {
            match shape {
                egui::Shape::Rect(rect) => into.push((rect.visual_bounding_rect(), rect.fill)),
                egui::Shape::Vec(shapes) => shapes.iter().for_each(|shape| collect(shape, into)),
                _ => {}
            }
        }
        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(400.0, 100.0))),
            events,
            ..Default::default()
        };
        let mut at = Rect::NOTHING;
        let mut output = ctx.run_ui(raw, |ui| {
            bar_style(ui.visuals_mut());
            at = ui.add(bar_button("Full screen", on)).rect;
        });
        // Nothing here draws them.
        output.textures_delta.clear();
        let mut found = Vec::new();
        output.shapes.iter().for_each(|clipped| collect(&clipped.shape, &mut found));
        (at, found)
    }

    #[test]
    fn a_toolbar_button_keeps_its_size_under_the_pointer_and_lights_up() {
        for on in [false, true] {
            let ctx = egui::Context::default();
            ctx.set_theme(egui::Theme::Dark);
            let (at, rest) = boxes(&ctx, on, Vec::new());
            assert_eq!(rest.len(), 1, "one box, the button's: {rest:?}");
            boxes(&ctx, on, vec![egui::Event::PointerMoved(at.center())]);
            let (_, under) = boxes(&ctx, on, Vec::new());
            boxes(&ctx, on, vec![egui::Event::PointerButton {
                pos: at.center(),
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: Default::default(),
            }]);
            let (_, pressed) = boxes(&ctx, on, Vec::new());

            assert_eq!(under[0].0, rest[0].0, "under the pointer, on: {on}");
            assert_eq!(pressed[0].0, rest[0].0, "pressed, on: {on}");
            // One that is on keeps the colour that says so.
            assert_eq!(under[0].1 != rest[0].1, !on, "{:?} {:?}", under[0].1, rest[0].1);
            assert_eq!(pressed[0].1 != under[0].1, !on);
        }
    }

    /// The texts drawn and the actions taken when the display tabs are painted, with a click
    /// on the text that is exactly `click` when one is asked for.
    fn display_tabs(picker: &crate::displays::Displays, korean: bool, click: Option<&str>) -> (Vec<String>, Vec<Action>) {
        let (texts, _, actions) = display_tabs_drawn(picker, korean, click);
        (texts.into_iter().map(|(text, _)| text).collect(), actions)
    }

    /// The same, and where the stars are: the middle of each, from the left. A star is the
    /// only thing among the tabs that is drawn as filled slices.
    fn display_tabs_drawn(picker: &crate::displays::Displays, korean: bool, click: Option<&str>) -> (Vec<(String, Pos2)>, Vec<Pos2>, Vec<Action>) {
        let ctx = egui::Context::default();
        let mut actions = Vec::new();
        let mut stars = Vec::new();
        let mut paint = |events| {
            let raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, WINDOW)),
                events, ..Default::default()
            };
            let mut output = ctx.run_ui(raw, |ui| {
                bar_style(ui.visuals_mut());
                OverlayUi::display_button(ui, picker, korean, false, &mut actions);
            });
            output.textures_delta.clear();
            let slices: Vec<Pos2> = output.shapes.iter().filter_map(|s| match &s.shape {
                egui::Shape::Path(path) if path.closed && path.fill != Color32::TRANSPARENT => Some(path.points[0]),
                _ => None,
            }).collect();
            // Ten slices to a star, all about its middle.
            stars = slices.chunks(10).map(|star| star[0]).collect();
            assert!(slices.len() % 10 == 0 && slices.chunks(10).all(|star| star.iter().all(|at| *at == star[0])), "{slices:?}");
            output.shapes.into_iter().filter_map(|s| match s.shape {
                egui::Shape::Text(t) => Some((t.galley.text().to_owned(), t.visual_bounding_rect().center())),
                _ => None,
            }).collect::<Vec<_>>()
        };
        for _ in 0..3 { paint(Vec::new()); }
        let labels = paint(Vec::new());
        if let Some(label) = click {
            let pos = labels.iter().find(|(text, _)| text == label)
                .unwrap_or_else(|| panic!("missing {label} in {labels:?}")).1;
            paint(vec![egui::Event::PointerMoved(pos)]);
            for pressed in [true, false] {
                paint(vec![egui::Event::PointerButton {
                    pos, button: egui::PointerButton::Primary, pressed, modifiers: Default::default(),
                }]);
            }
        }
        (labels, stars, actions)
    }

    fn displays_at(at: &[(i32, i32)], active: u32) -> crate::displays::Displays {
        use lampodesk_proto::{DisplaySize, DisplayState};
        let mut picker = crate::displays::Displays::default();
        picker.receive(DisplayState {
            displays: at.iter().map(|&(x, y)| DisplaySize { width: 1920, height: 1080, x, y }).collect(),
            active, ..Default::default()
        });
        picker
    }

    #[test]
    fn display_tabs_stand_as_the_displays_do_and_one_click_goes_to_another() {
        for korean in [false, true] {
            // The primary display in the middle, one to its right and one to its left: the
            // host lists the primary first, the tabs run from the left.
            let picker = displays_at(&[(0, 0), (1920, 0), (-1920, 0)], 1);
            let (texts, actions) = display_tabs(&picker, korean, None);
            // No word says which is the primary display: the same tabs in either language.
            assert_eq!(texts, ["1", "2", "3"], "korean: {korean}");
            assert!(actions.is_empty());
            // A star does, on the little screen of that display's tab: left of its number
            // and right of the number before it.
            let (placed, stars, _) = display_tabs_drawn(&picker, korean, None);
            let x = |label: &str| placed.iter().find(|(text, _)| text == label).unwrap().1.x;
            assert_eq!(stars.len(), 1, "{stars:?}");
            assert!(x("1") < stars[0].x && stars[0].x < x("2"), "{stars:?} {placed:?}");
            // The tab furthest left is the host's third display, the one furthest right its second.
            assert_eq!(display_tabs(&picker, korean, Some("1")).1, [Action::Display(3)]);
            assert_eq!(display_tabs(&picker, korean, Some("3")).1, [Action::Display(2)]);
            // The one being shown is not asked for again.
            assert!(display_tabs(&picker, korean, Some("2")).1.is_empty());
        }
    }

    #[test]
    fn display_tabs_take_no_click_while_a_display_is_being_opened() {
        let mut picker = displays_at(&[(0, 0), (1920, 0)], 1);
        picker.selecting(2);
        assert!(display_tabs(&picker, true, Some("1")).1.is_empty());
        // A display that could not be opened says so beside the tabs.
        let mut state = picker.state.clone().unwrap();
        state.requested = 2;
        picker.receive(state);
        assert!(picker.failed);
        assert!(display_tabs(&picker, true, None).0.contains(&"!".to_string()));
        assert_eq!(display_tabs(&picker, true, Some("2")).1, [Action::Display(2)]);
    }

    #[test]
    fn more_displays_than_there_is_room_for_are_in_a_menu_in_the_same_order() {
        let at: Vec<(i32, i32)> = (0..MAX_DISPLAY_TABS as i32 + 1).map(|n| (-1920 * n, 0)).collect();
        let mut picker = displays_at(&at, 1);
        let (texts, _) = display_tabs(&picker, true, None);
        // The primary display is the one furthest right: the last of seven.
        assert_eq!(texts, ["모니터 7 ▼"]);
        // Every display at once keeps its tab, left of the menu, and one click asks for it.
        let mut state = picker.state.clone().unwrap();
        state.all_offered = true;
        picker.receive(state.clone());
        assert_eq!(display_tabs(&picker, true, None).0, ["전체", "모니터 7 ▼"]);
        assert_eq!(display_tabs(&picker, true, Some("전체")).1, [Action::Display(crate::displays::ALL)]);
        // While it is shown the menu names no display.
        state.all = true;
        picker.receive(state);
        assert_eq!(display_tabs(&picker, true, None).0, ["전체", "모니터 ▼"]);
        assert_eq!(display_tabs(&picker, false, None).0, ["All", "Display ▼"]);
        assert!(display_tabs(&picker, true, Some("전체")).1.is_empty());
    }

    #[test]
    fn every_display_has_the_first_tab_where_the_host_offers_it() {
        for korean in [true, false] {
            let word = if korean { "전체" } else { "All" };
            let mut picker = displays_at(&[(0, 0), (1920, 0)], 1);
            // A host that does not offer it has no such tab.
            assert!(!display_tabs(&picker, korean, None).0.contains(&word.to_string()));
            let mut state = picker.state.clone().unwrap();
            state.all_offered = true;
            picker.receive(state.clone());
            let (placed, _, _) = display_tabs_drawn(&picker, korean, None);
            let x = |label: &str| placed.iter().find(|(text, _)| text == label).unwrap_or_else(|| panic!("missing {label} in {placed:?}")).1.x;
            assert!(x(word) < x("1") && x("1") < x("2"), "{placed:?}");
            assert_eq!(display_tabs(&picker, korean, Some(word)).1, [Action::Display(crate::displays::ALL)]);
            // Shown: not asked for again, and the display shown before can be gone back to.
            state.all = true;
            picker.receive(state);
            assert!(display_tabs(&picker, korean, Some(word)).1.is_empty());
            assert_eq!(display_tabs(&picker, korean, Some("1")).1, [Action::Display(1)]);
        }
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
