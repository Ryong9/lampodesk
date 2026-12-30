//! The viewer window: shows the remote screen and turns local input into protocol messages.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use lampodesk_proto as proto;
use tokio::sync::mpsc::UnboundedSender;
use winit::application::ApplicationHandler;
use winit::dpi::{PhysicalPosition, PhysicalSize};
use winit::event::{ElementState, MouseScrollDelta, StartCause, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::keyboard::{Key, ModifiersState, NativeKey, PhysicalKey};
use winit::window::{CursorIcon, CustomCursor, Fullscreen, Window, WindowId};

use lampodesk_icon::Link;

use crate::cursor;
use crate::decode::Frame;
use crate::input;
use crate::overlay::{Action, Again, OverlayUi, TransferUpdate, View, TOOLBAR_HEIGHT};
use crate::prefs::{self, Prefs};
use crate::pipeline::Shared;
use crate::render::{Overlay, Renderer};
use crate::shortcuts::{Chord, Function};
use crate::input_source::{self, InputSource};
use crate::system_keys::{self, SystemKeys};

/// Messages from the other threads to the window.
pub enum UiEvent {
    /// A new picture is waiting in [`Shared`].
    Frame,
    Displays(proto::DisplayState),
    Cursor(proto::CursorShape),
    /// Connection status for the title bar, and how the connection is for the icon.
    Status(String, Link),
    /// A short-lived message for the title bar (file transfer progress and results).
    Notice(crate::words::Notice),
    /// News about a file going either way, for the file panel.
    Transfer(TransferUpdate),
    /// The session is over; show the reason and close.
    Quit(String),
    /// A key the viewer's system keeps for itself, taken from it for the remote machine.
    SystemKey(system_keys::Taken),
    /// The system says this machine's input source changed, maybe for the second time.
    InputSourceChanged,
}

/// Local input headed for the host.
pub enum Outgoing {
    /// Loss-tolerant: pointer motion.
    Pointer(proto::Body),
    /// Must arrive, in order: buttons, wheel, keys.
    Control(proto::Body),
    /// A file dropped on the window, or chosen in the file panel, to be sent to the host.
    File(std::path::PathBuf),
    /// Stop the transfer with this id, whichever way it goes.
    CancelFile(u64),
    /// Ask the host for a file, chosen at its screen; see [`proto::FilePick`].
    Pick,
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
    /// Test hook: once the picture is up, ask the host for a file chosen at its screen.
    pub test_pick: bool,
    /// Test hook: once the picture is up, move the remote pointer to this normalised position.
    pub test_pointer: Option<(f32, f32)>,
    /// Test hook: once the picture is up, show these remote displays one after another, each
    /// when the one before is on screen.
    pub test_displays: Vec<u32>,
    /// Close the window after this many presented pictures.
    pub exit_after: Option<u64>,
    /// Test hook: minimise the window after this many presented pictures, and bring it back
    /// ten seconds later. Pictures are not presented while it is away, so with `exit_after`
    /// the run only ends if they are again afterwards.
    pub test_minimize_after: Option<u64>,
    /// Where the window keeps what it remembers between sessions. `None` remembers nothing.
    pub prefs_path: Option<PathBuf>,
}

const STATS_INTERVAL: Duration = Duration::from_secs(2);
/// How long the `test_minimize_after` hook keeps the window minimised before bringing it back.
const TEST_HIDDEN_FOR: Duration = Duration::from_secs(10);
/// Test hook: how long a display asked for by `Options::test_displays` is left on screen before
/// the next is asked for.
const TEST_DISPLAY_PAUSE: Duration = Duration::from_millis(1500);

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
    #[cfg(windows)]
    resize_pending: bool,
    status: String,
    /// How the connection is, as the window's icon shows it.
    link: Link,
    notice: String,
    displays: crate::displays::Displays,
    /// Test hook: how many of `Options::test_displays` were asked for, and when the next one
    /// is. By the clock and not by pictures: a display nothing moves on sends hardly any.
    test_displays_asked: usize,
    test_display_due: Option<Instant>,
    /// Last pointer position over the picture, normalised to 0..1.
    pointer: Option<(f32, f32)>,
    /// Keys currently held, so they can be released if the window loses focus.
    held_keys: input::HeldKeys,
    /// When to look next whether the window still has the keyboard, while something is held.
    front_check_at: Option<Instant>,
    held_buttons: HashSet<i32>,
    /// Takes the Windows key, Alt+Tab and the like from the system while the window has the
    /// focus, so that they reach the remote machine too.
    system_keys: SystemKeys,
    /// This machine's own input source: switching it is taken for the Hangul/English key.
    input_source: InputSource,
    /// Since when the window has had the keyboard.
    focused_since: Option<Instant>,
    /// Whether the window has the keyboard.
    focused: bool,
    /// What the window remembers between sessions.
    prefs: Prefs,
    presented: u64,
    stats: Stats,
    stats_since: Instant,
    stats_line: String,
    exit_reason: Option<String>,
    /// The toolbar and file panel. Created with the window.
    overlay: Option<OverlayUi>,
    fullscreen: bool,
    modifiers: ModifiersState,
    /// The pointer is on the toolbar, the panel or the full-screen tab rather than on the
    /// remote screen.
    pointer_on_ui: bool,
    /// The pointer shown while it is there.
    ui_cursor: CursorIcon,
    /// When the interface asked to be drawn again, if it did.
    overlay_wake_at: Option<Instant>,
    /// When the `test_minimize_after` hook brings the window back.
    test_restore_at: Option<Instant>,
    /// The remote machine's pointer image, to put back when the pointer returns to the picture.
    /// `None` means the remote pointer is hidden.
    remote_cursor: Option<CustomCursor>,
    /// That image as the host sent it, to draw again when the picture is shown at another size.
    remote_shape: Option<proto::CursorShape>,
    /// The size `remote_cursor` was made at.
    remote_cursor_size: (u16, u16),
}

/// How often to look whether the window still has the keyboard, while something is held.
const FRONT_CHECK_EVERY: Duration = Duration::from_millis(250);

/// What a selection is called in the log: a display by the host's number, or all of them.
fn display_name(number: u32) -> String {
    if number == crate::displays::ALL { "every display".into() } else { format!("display {number}") }
}

pub fn event_loop() -> anyhow::Result<EventLoop<UiEvent>> {
    let mut builder = EventLoop::<UiEvent>::with_user_event();
    // The menu winit would add on macOS binds Cmd+Q to ending the process on the spot and Cmd+H
    // to hiding the window. Neither would reach the remote machine, and quitting that way skips
    // everything done on the way out: the Cmd key stays down on the host. Without the menu the
    // keys go where every other key goes, and the window is closed by its button.
    #[cfg(target_os = "macos")]
    {
        use winit::platform::macos::EventLoopBuilderExtMacOS;
        builder.with_default_menu(false);
    }
    let event_loop = builder.build()?;
    // winit asks Windows for the keyboard's raw input by default, for device events the viewer
    // does not use. Windows does not call a low-level keyboard hook while the window in front
    // belongs to a process that asked for that, and taking the system keys needs the hook
    // exactly then: measured with winit's window in front, the hook saw nothing until raw
    // input was turned off.
    #[cfg(windows)]
    event_loop.listen_device_events(winit::event_loop::DeviceEvents::Never);
    Ok(event_loop)
}

/// Runs the window until it is closed. Returns the reason the session ended, if the session (not
/// the user) ended it.
pub fn run(event_loop: EventLoop<UiEvent>, options: Options, shared: Arc<Shared>) -> anyhow::Result<Option<String>> {
    let mut app = new_app(&event_loop, options, shared);
    event_loop.run_app(&mut app)?;
    Ok(app.exit_reason)
}

fn new_app(event_loop: &EventLoop<UiEvent>, options: Options, shared: Arc<Shared>) -> App {
    event_loop.set_control_flow(ControlFlow::Wait);
    let proxy = event_loop.create_proxy();
    let told = proxy.clone();
    let input_source = InputSource::watch(move || {
        let _ = told.send_event(UiEvent::InputSourceChanged);
    });
    let system_keys = SystemKeys::new(move |key| {
        let _ = proxy.send_event(UiEvent::SystemKey(key));
    });
    let prefs = options.prefs_path.as_deref().map(prefs::load).unwrap_or_default();
    App {
        status: options.title.clone(),
        link: Link::Connecting,
        notice: String::new(),
        displays: Default::default(),
        test_displays_asked: 0,
        test_display_due: None,
        options,
        shared,
        window: None,
        renderer: None,
        #[cfg(windows)]
        resize_pending: false,
        pointer: None,
        held_keys: input::HeldKeys::default(),
        front_check_at: None,
        held_buttons: HashSet::new(),
        system_keys,
        input_source,
        focused_since: None,
        focused: false,
        prefs,
        presented: 0,
        stats: Stats::default(),
        stats_since: Instant::now(),
        stats_line: String::new(),
        exit_reason: None,
        overlay: None,
        fullscreen: false,
        modifiers: ModifiersState::empty(),
        pointer_on_ui: false,
        ui_cursor: CursorIcon::Default,
        overlay_wake_at: None,
        test_restore_at: None,
        remote_cursor: None,
        remote_shape: None,
        remote_cursor_size: (0, 0),
    }
}

/// A wake-up handle for the decode thread. It wakes the window once for any number of pictures
/// decoded before the window looks: a window held up for a while (by a file dialog, say) would
/// otherwise find a wake-up for every picture it missed and draw for each of them.
pub fn frame_waker(proxy: EventLoopProxy<UiEvent>, shared: Arc<Shared>) -> impl Fn() {
    move || {
        if shared.wake_needed() {
            let _ = proxy.send_event(UiEvent::Frame);
        }
    }
}

impl App {
    fn input_blocked(&self) -> bool {
        self.options.view_only || self.displays.busy()
    }

    fn send(&self, message: Outgoing) {
        if self.input_blocked() {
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

    fn current_remote_position(&self) -> Option<(f32, f32)> {
        if self.pointer_on_ui {
            return None;
        }
        self.to_remote(self.overlay.as_ref()?.pointer_position()?)
    }

    /// Releases everything that is held down on the host. Without this, switching away from the
    /// window mid-chord (Alt+Tab being the classic) leaves the remote modifier stuck.
    fn release_all(&mut self) {
        for usb in std::mem::take(&mut self.held_keys).into_usages() {
            self.send(Outgoing::Control(proto::Body::Key(proto::Key { usb, down: false })));
        }
        let (x, y) = self.pointer.unwrap_or((0.5, 0.5));
        for button in std::mem::take(&mut self.held_buttons) {
            self.send(Outgoing::Control(proto::Body::MouseButton(proto::MouseButton { button, down: false, x, y })));
        }
    }

    /// Lays out the toolbar and panel for this frame, carries out what was clicked, and tells
    /// the renderer how much of the window is left for the picture.
    fn paint_overlay(&mut self, event_loop: &ActiveEventLoop) -> Option<Overlay> {
        let window = self.window.clone()?;
        let overlay = self.overlay.as_mut()?;
        let view = View {
            status: &self.status,
            displays: &self.displays,
            stats: &self.stats_line,
            fullscreen: self.fullscreen,
            view_only: self.options.view_only,
            in_session: self.options.input.is_some(),
            system_keys: cfg!(windows).then_some(self.prefs.system_keys),
            shortcuts: &self.prefs.shortcuts,
        };
        let painted = overlay.paint(&window, &view);
        if let Some(renderer) = self.renderer.as_mut() {
            renderer.set_content(painted.content);
        }
        self.fit_cursor(event_loop);
        self.update_pointer_target();
        if painted.repaint {
            window.request_redraw();
        }
        // Nothing else may happen before then: a still remote screen sends no pictures.
        self.overlay_wake_at = painted.wake_at;
        self.schedule_wake(event_loop);
        for action in painted.actions {
            self.act(event_loop, action);
        }
        Some(painted.overlay)
    }

    /// Sleeps until the next event, or until the earliest time something asked to be woken at.
    fn schedule_wake(&self, event_loop: &ActiveEventLoop) {
        // A test's next display that is already due is looked at again a little later.
        let test_display = self.test_display_due.map(|due| due.max(Instant::now() + Duration::from_millis(100)));
        let deadlines = [self.overlay_wake_at, self.test_restore_at, self.front_check_at, self.displays.recover_at, test_display];
        event_loop.set_control_flow(match deadlines.into_iter().flatten().min() {
            Some(at) => ControlFlow::WaitUntil(at),
            None => ControlFlow::Wait,
        });
    }

    fn update_pointer_target(&mut self) {
        let (Some(overlay), Some(window)) = (&self.overlay, &self.window) else { return };
        let over_ui = overlay.pointer_on_ui(window, self.fullscreen);
        let ui_cursor = overlay.cursor(self.fullscreen);
        if self.pointer_on_ui != over_ui || self.ui_cursor != ui_cursor {
            self.pointer_on_ui = over_ui;
            self.ui_cursor = ui_cursor;
            self.apply_cursor();
        }
    }

    /// Shows a local pointer over the toolbar, panel and tab, and the remote one over the picture.
    fn apply_cursor(&self) {
        let Some(window) = &self.window else { return };
        if self.pointer_on_ui {
            window.set_cursor(self.ui_cursor);
            window.set_cursor_visible(true);
        } else if let Some(cursor) = &self.remote_cursor {
            window.set_cursor(cursor.clone());
            window.set_cursor_visible(true);
        } else {
            window.set_cursor_visible(false);
        }
    }

    fn set_fullscreen(&mut self, on: bool) {
        self.release_all();
        let Some(window) = &self.window else { return };
        window.set_fullscreen(on.then_some(Fullscreen::Borderless(None)));
        self.fullscreen = on;
        window.request_redraw();
        self.update_system_keys();
    }

    fn act(&mut self, event_loop: &ActiveEventLoop, action: Action) {
        match action {
            Action::ToggleFullscreen => self.set_fullscreen(!self.fullscreen),
            Action::Display(number) => {
                if !self.displays.can_select(number) {
                    return;
                }
                if number != 0 {
                    self.release_all();
                    self.pointer = None;
                }
                self.displays.selecting(number);
                self.update_system_keys();
                let all = number == crate::displays::ALL;
                let request = proto::DisplayRequest { number: if all { 0 } else { number }, all };
                self.send_session(Outgoing::Control(proto::Body::DisplayRequest(request)));
            }
            Action::Disconnect => {
                self.release_all();
                event_loop.exit();
            }
            Action::ToggleViewOnly => {
                // Let go of everything before the switch, or it would stay held on the host.
                self.release_all();
                self.options.view_only = !self.options.view_only;
                self.update_system_keys();
                if self.presented > 0 {
                    lampodesk_control::viewer_progress::ViewerProgress::Picture { view_only: self.options.view_only }.report();
                }
            }
            Action::PickFiles => {
                for path in rfd::FileDialog::new().pick_files().unwrap_or_default() {
                    self.send_file(path);
                }
            }
            Action::Retry(Again::Send(path)) => self.send_file(path),
            Action::Retry(Again::Pick) | Action::PickRemote => self.send_session(Outgoing::Pick),
            Action::Cancel(id) => self.send_session(Outgoing::CancelFile(id)),
            Action::SetSystemKeys(mode) => {
                self.prefs.system_keys = mode;
                self.save_prefs();
                self.update_system_keys();
            }
            Action::SetShortcuts(shortcuts) => {
                self.prefs.shortcuts = shortcuts;
                self.save_prefs();
            }
            Action::KeyboardMoved => {
                // To the shortcut settings or back: nothing stays held on the host meanwhile.
                self.release_all();
                self.update_system_keys();
            }
            Action::HandleMoved(handle_at) => {
                self.prefs.handle_at = handle_at;
                self.save_prefs();
            }
        }
        if let Some(window) = &self.window {
            window.request_redraw();
        }
    }

    /// Carries out a shortcut. The key that ended it was not sent; the modifiers held with it
    /// were, as any key is.
    fn shortcut(&mut self, event_loop: &ActiveEventLoop, function: Function) {
        match function {
            Function::Hangul => self.press_hangul(),
            Function::ViewOnly if self.options.input.is_some() => self.act(event_loop, Action::ToggleViewOnly),
            Function::Files if self.options.input.is_some() => {
                let fullscreen = self.fullscreen;
                if let Some(overlay) = self.overlay.as_mut() {
                    overlay.toggle_files(fullscreen);
                }
            }
            Function::Disconnect => self.act(event_loop, Action::Disconnect),
            // Without a session there is nothing to stop sending to, and no files to send.
            Function::ViewOnly | Function::Files => {}
        }
        if let Some(window) = &self.window {
            window.request_redraw();
        }
    }

    /// Presses the remote machine's Hangul/English key for a shortcut.
    fn press_hangul(&mut self) {
        if self.input_blocked() {
            return;
        }
        let Some(tx) = &self.options.input else { return };
        self.held_keys.press_hangul(self.shared.macos_host(), |key| {
            let _ = tx.send(Outgoing::Control(proto::Body::Key(key)));
        });
    }

    fn save_prefs(&self) {
        if let Some(path) = &self.options.prefs_path {
            if let Err(e) = prefs::save(path, &self.prefs) {
                log::warn!("could not save the window's settings ({}): {e}", path.display());
            }
        }
    }

    /// Takes the keys the system keeps for itself while they can go to the remote machine:
    /// the setting says so (by default, in full screen), the window has the keyboard, the host
    /// has let this viewer in, and input is sent.
    fn update_system_keys(&mut self) {
        let Some(window) = &self.window else { return };
        let on = self.prefs.system_keys.taken(self.fullscreen)
            && self.focused
            && !self.overlay.as_ref().is_some_and(OverlayUi::takes_keyboard)
            && self.shared.authenticated()
            && self.options.input.is_some()
            && !self.input_blocked();
        self.system_keys.set(on, window);
    }

    /// This machine's input source changed: the key that does that never reaches the window,
    /// so the change stands for it. See [`crate::input_source`].
    fn input_source_changed(&mut self) {
        // Asked whatever follows, so that what is seen stays what is.
        if !self.input_source.changed() {
            return;
        }
        let sends_input = self.shared.authenticated() && !self.input_blocked();
        let focused_for = self.focused_since.filter(|_| self.focused).map(|since| since.elapsed());
        let Some(tx) = self.options.input.as_ref().filter(|_| input_source::passed_on(focused_for, sends_input)) else {
            return;
        };
        log::debug!("this machine's input source changed: sending the Hangul/English key");
        // Pressed and let go: every press is a switch, and nothing is left held.
        for down in [true, false] {
            let _ = tx.send(Outgoing::Control(proto::Body::Key(proto::Key { usb: input::USB_LANG1, down })));
        }
    }

    /// A key taken from the system goes where the window's keys go.
    fn system_key(&mut self, taken: system_keys::Taken) {
        // Taken before the window lost the keyboard and only looked at now: the press would
        // stay held on the host. A release ends what was sent, if anything was.
        if taken.down && !self.system_keys.is_on() {
            return;
        }
        if self.input_blocked() {
            return;
        }
        let Some(tx) = &self.options.input else { return };
        let macos_host = self.shared.macos_host();
        let unknown = Key::Unidentified(NativeKey::Unidentified);
        let mut emit = |key| {
            let _ = tx.send(Outgoing::Control(proto::Body::Key(key)));
        };
        // Alt of Alt+Tab, should the window not have been told of it yet.
        for modifier in taken.held() {
            let modifier = PhysicalKey::Code(modifier);
            if !self.held_keys.holds(modifier) {
                self.held_keys.update(modifier, &unknown, true, false, macos_host, &mut emit);
            }
        }
        self.held_keys.update(PhysicalKey::Code(taken.key), &unknown, taken.down, taken.repeat, macos_host, &mut emit);
    }

    /// Starts looking every so often whether the window still has the keyboard, while the
    /// host holds a key or a button for it.
    fn watch_front(&mut self, event_loop: &ActiveEventLoop) {
        let holding = !self.held_keys.is_empty() || !self.held_buttons.is_empty();
        if cfg!(windows) && self.front_check_at.is_none() && holding {
            self.front_check_at = Some(Instant::now() + FRONT_CHECK_EVERY);
            self.schedule_wake(event_loop);
        }
    }

    /// Lets go of everything held when another window, or the secure desktop, has the keyboard
    /// and the window was not told it lost it. The releases went there; the host would keep
    /// Ctrl, the Windows key or a mouse button held until pressed again.
    fn check_front(&mut self, event_loop: &ActiveEventLoop) {
        let in_front = self.window.as_ref().is_none_or(|window| system_keys::in_front(window));
        if !in_front {
            log::info!("the window no longer has the keyboard; letting go of what is held on the host");
            self.release_all();
        }
        self.watch_front(event_loop);
        self.schedule_wake(event_loop);
    }

    /// Test hook: asks for the next of `Options::test_displays` when it is due. One that
    /// cannot be asked for yet (the host's list has not arrived, or it is the display already
    /// shown) is tried again a little later, a few times, and then passed over.
    fn test_next_display(&mut self, event_loop: &ActiveEventLoop) {
        let now = Instant::now();
        let Some(due) = self.test_display_due.filter(|due| now >= *due) else { return };
        let Some(&number) = self.options.test_displays.get(self.test_displays_asked) else {
            self.test_display_due = None;
            return;
        };
        if self.displays.can_select(number) {
            log::info!("test: asking for {}", display_name(number));
            self.test_displays_asked += 1;
            self.test_display_due = None;
            self.act(event_loop, Action::Display(number));
        } else if now < due + TEST_DISPLAY_PAUSE * 4 {
            // Looked at again shortly, without moving the time it gives up at.
            self.schedule_wake(event_loop);
        } else {
            log::warn!("test: display {number} cannot be asked for; passing it over");
            self.test_displays_asked += 1;
            self.test_display_due = Some(now + TEST_DISPLAY_PAUSE);
            self.schedule_wake(event_loop);
        }
    }

    /// Files go out whether or not the window is view-only: that switch is about the mouse
    /// and the keyboard.
    fn send_file(&self, path: PathBuf) {
        self.send_session(Outgoing::File(path));
    }

    /// Files and display selection remain available in view-only mode.
    fn send_session(&self, message: Outgoing) {
        if let Some(tx) = &self.options.input {
            let _ = tx.send(message);
        }
    }

    fn present_latest(&mut self, event_loop: &ActiveEventLoop) {
        #[cfg(windows)]
        if self.resize_pending {
            // Read the final client area after WM_DPICHANGED/WM_SIZE. Intermediate sizes
            // can already be stale by the time winit delivers their events.
            let Some(window) = &self.window else { return };
            let size = window.inner_size();
            if size.width == 0 || size.height == 0 || window.is_minimized() == Some(true) {
                return;
            }
            self.resize_pending = false;
            if let Some(renderer) = &mut self.renderer {
                renderer.resize(size.width, size.height);
            }
        }
        let overlay = self.paint_overlay(event_loop);
        let Some(renderer) = self.renderer.as_mut() else { return };
        let first = renderer.picture_size().is_none();
        let shared = &self.shared;
        // Several wake-ups can be queued for one picture; the extra ones find nothing to show.
        let start = Instant::now();
        let mut picked = None;
        let decoded = renderer.render_latest(|| {
            let latest = shared.take_frame();
            picked = Some(Instant::now());
            latest
        }, overlay);
        let now = Instant::now();
        let mut stats = shared.video_stats.lock().unwrap();
        stats.render_attempt(decoded.as_ref().err().copied(), now - start);
        let (Ok(Some(decoded)), Some(picked)) = (decoded, picked) else { return };
        stats.present(decoded.frame.timestamp_us, decoded.timing, decoded.started, decoded.finished, picked, now);
        let sample_gpu = !stats.gpu_pending;
        stats.gpu_pending = true;
        drop(stats);
        // Never wait for GPU work or retain this session via an outstanding callback.
        if sample_gpu {
            let weak = Arc::downgrade(shared);
            renderer.on_submitted_work_done(move || {
                if let Some(shared) = weak.upgrade() {
                    shared.video_stats.lock().unwrap().gpu_callback(now.elapsed());
                }
            });
        }
        self.presented += 1;
        if self.displays.presented(decoded.frame.timestamp_us) {
            log::info!("{} is on screen ({}x{})", display_name(self.displays.chosen()), decoded.frame.width, decoded.frame.height);
            self.update_system_keys();
            self.schedule_wake(event_loop);
            if let Some(window) = &self.window { window.request_redraw(); }
            if self.test_displays_asked > 0 {
                // Test hook: the pointer is moved on the display just shown, and the next
                // display follows a moment later.
                if let Some((x, y)) = self.options.test_pointer {
                    self.send(Outgoing::Pointer(proto::Body::MouseMove(proto::MouseMove { x, y })));
                }
                self.test_display_due = Some(Instant::now() + TEST_DISPLAY_PAUSE);
                self.schedule_wake(event_loop);
            }
        }
        if self.presented == 30 && !self.options.test_displays.is_empty() {
            self.test_display_due = Some(Instant::now());
        }
        self.test_next_display(event_loop);
        if self.presented == 1 {
            lampodesk_control::viewer_progress::ViewerProgress::Picture { view_only: self.options.view_only }.report();
        }

        if first {
            self.fit_window_to(decoded.frame.width, decoded.frame.height);
        }
        // The first picture, or one of another size, changes the scale the pointer is drawn at.
        self.fit_cursor(event_loop);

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
            self.send_file(path.clone());
        }
        if self.options.test_pick && self.presented == 30 {
            self.send_session(Outgoing::Pick);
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
        if self.options.test_minimize_after == Some(self.presented) {
            if let Some(window) = &self.window {
                window.set_minimized(true);
            }
            self.test_restore_at = Some(Instant::now() + TEST_HIDDEN_FOR);
            self.schedule_wake(event_loop);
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
        // The toolbar sits above the picture, so the window is that much taller than the picture.
        let toolbar = TOOLBAR_HEIGHT as f64 * window.scale_factor();
        let scale = (max_w / width as f64).min((max_h - toolbar) / height as f64).min(1.0);
        let size = PhysicalSize::new(
            (width as f64 * scale).round() as u32,
            (height as f64 * scale + toolbar).round() as u32,
        );
        let _ = window.request_inner_size(size);
    }

    fn set_cursor(&mut self, event_loop: &ActiveEventLoop, shape: proto::CursorShape) {
        if shape.rgba.is_empty() || shape.width == 0 || shape.height == 0 {
            self.remote_shape = None;
            self.remote_cursor = None;
            self.apply_cursor();
            return;
        }
        let (Ok(w), Ok(h)) = (u16::try_from(shape.width), u16::try_from(shape.height)) else { return };
        if shape.rgba.len() != w as usize * h as usize * 4 {
            return;
        }
        self.remote_shape = Some(shape);
        self.build_cursor(event_loop);
    }

    /// The size the remote pointer is to be drawn at now: that of the picture beside it. Before
    /// there is a picture, as it came.
    fn cursor_size(&self) -> Option<(u16, u16)> {
        let shape = self.remote_shape.as_ref()?;
        let window = self.window.as_ref()?;
        let picture_scale = self.renderer.as_ref().and_then(|renderer| {
            let (picture_width, _) = renderer.picture_size()?;
            let (_, _, shown_width, _) = renderer.picture_rect()?;
            (picture_width > 0 && shown_width > 0.0).then(|| shown_width / picture_width as f64)
        });
        Some(match picture_scale {
            Some(scale) => cursor::size_for(shape.width, shape.height, scale, window.scale_factor()),
            None => (shape.width as u16, shape.height as u16),
        })
    }

    /// Draws the remote pointer again if the picture is now shown at another size.
    fn fit_cursor(&mut self, event_loop: &ActiveEventLoop) {
        if self.cursor_size().is_some_and(|size| size != self.remote_cursor_size) {
            self.build_cursor(event_loop);
        }
    }

    /// Makes the system pointer out of the image the host sent, at the size it is to have here.
    fn build_cursor(&mut self, event_loop: &ActiveEventLoop) {
        let Some((w, h)) = self.cursor_size() else { return };
        let Some(shape) = self.remote_shape.as_ref() else { return };
        // Tried once for this size, whether or not the system takes the image.
        self.remote_cursor_size = (w, h);
        let rgba = if (w as u32, h as u32) == (shape.width, shape.height) {
            shape.rgba.clone()
        } else {
            cursor::resample(&shape.rgba, shape.width as usize, shape.height as usize, w as usize, h as usize)
        };
        let hot = (cursor::hot_spot(shape.hot_x, shape.width, w), cursor::hot_spot(shape.hot_y, shape.height, h));
        log::debug!("the remote pointer, {}x{} at the host, is drawn as {w}x{h}", shape.width, shape.height);
        match CustomCursor::from_rgba(rgba, w, h, hot.0, hot.1) {
            Ok(source) => {
                self.remote_cursor = Some(event_loop.create_custom_cursor(source));
                self.apply_cursor();
            }
            Err(e) => log::debug!("unusable cursor image: {e}"),
        }
    }
}

/// The window's `NSView`.
#[cfg(target_os = "macos")]
fn ns_view(window: &Window) -> Option<*mut std::ffi::c_void> {
    use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
    match window.window_handle().ok()?.as_raw() {
        RawWindowHandle::AppKit(handle) => Some(handle.ns_view.as_ptr()),
        _ => None,
    }
}

impl ApplicationHandler<UiEvent> for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }
        let attributes = Window::default_attributes()
            .with_visible(self.options.input.is_none() || self.link == Link::Connected)
            .with_title(format!("lampodesk — {}", self.status))
            .with_window_icon(crate::icon::window_icon(self.link))
            .with_inner_size(PhysicalSize::new(1280u32, 800u32));
        #[cfg(target_os = "macos")]
        crate::icon::show_in_dock(self.link);
        let window = match event_loop.create_window(attributes) {
            Ok(w) => Arc::new(w),
            Err(e) => {
                self.exit_reason = Some(format!("could not create a window: {e}"));
                event_loop.exit();
                return;
            }
        };
        #[cfg(target_os = "macos")]
        if let Some(view) = ns_view(&window) {
            // SAFETY: the window's own view, on the thread the window was made on.
            unsafe { lampodesk_icon::macos::roomy_title_bar(view) };
        }
        self.overlay = Some(OverlayUi::new(&window, self.prefs.handle_at));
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

    fn new_events(&mut self, event_loop: &ActiveEventLoop, cause: StartCause) {
        if !matches!(cause, StartCause::ResumeTimeReached { .. }) {
            return;
        }
        let now = Instant::now();
        if self.displays.recover_at.is_some_and(|at| now >= at) {
            self.displays.recover_at = None;
            self.shared.note_gap(now);
            self.schedule_wake(event_loop);
        }
        if self.test_display_due.is_some_and(|at| now >= at) {
            self.test_next_display(event_loop);
            self.schedule_wake(event_loop);
        }
        if self.front_check_at.is_some_and(|at| now >= at) {
            self.front_check_at = None;
            self.check_front(event_loop);
        }
        // A time something asked to be woken at has come: draw once, then sleep as usual.
        // Whatever still needs waking asks again when it is drawn. Looking at the window
        // draws nothing.
        if [self.overlay_wake_at, self.test_restore_at].into_iter().flatten().any(|at| now >= at) {
            self.overlay_wake_at = None;
            if self.test_restore_at.is_some_and(|at| Instant::now() >= at) {
                self.test_restore_at = None;
                if let Some(window) = &self.window {
                    window.set_minimized(false);
                }
            }
            self.schedule_wake(event_loop);
            if let Some(window) = &self.window {
                window.request_redraw();
            }
        }
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: UiEvent) {
        match event {
            UiEvent::Frame => {
                // Before looking, so that a picture decoded from here on wakes the window again.
                self.shared.wake_taken();
                // A redraw is already queued for the new client area. Leave the latest
                // decoded frame in its single slot until that redraw takes it.
                #[cfg(windows)]
                if self.resize_pending {
                    return;
                }
                self.present_latest(event_loop)
            }
            UiEvent::Cursor(shape) => self.set_cursor(event_loop, shape),
            UiEvent::Displays(state) => {
                self.displays.receive(state);
                if let Some(state) = &self.displays.state {
                    let sizes: Vec<String> = state.displays.iter().map(|d| format!("{}x{} at {},{}", d.width, d.height, d.x, d.y)).collect();
                    log::info!(
                        "the host has {} display(s) [{}] and shows {}{}{}",
                        sizes.len(),
                        sizes.join(", "),
                        display_name(if state.all { crate::displays::ALL } else { state.active }),
                        if state.all_offered { "; it offers every display in one picture" } else { "" },
                        if self.displays.failed { "; what was asked for could not be opened" } else { "" }
                    );
                }
                // Test hook: a display that could not be opened is not waited for.
                if self.displays.failed && self.test_displays_asked > 0 && self.test_display_due.is_none() {
                    self.test_display_due = Some(Instant::now() + TEST_DISPLAY_PAUSE);
                }
                self.update_system_keys();
                self.schedule_wake(event_loop);
                if let Some(window) = &self.window { window.request_redraw(); }
            }
            UiEvent::Status(status, link) => {
                self.status = status;
                if link != self.link {
                    self.link = link;
                    if let Some(window) = &self.window {
                        if link == Link::Connected {
                            // Shown only now, so nothing brought it forward when the program
                            // started: without this it can come up behind the window the
                            // connection was asked for in, where nothing is drawn to it.
                            window.set_visible(true);
                            window.focus_window();
                        }
                        window.set_window_icon(crate::icon::window_icon(link));
                        #[cfg(target_os = "macos")]
                        crate::icon::show_in_dock(link);
                    }
                }
                self.update_title();
                if let Some(window) = &self.window { window.request_redraw(); }
            }
            UiEvent::Notice(notice) => {
                // In the panel's language, which is English where no Korean font was found.
                let korean = self.overlay.as_ref().map_or_else(crate::words::korean, OverlayUi::korean);
                self.notice = notice.say(korean);
                self.update_title();
            }
            UiEvent::Transfer(update) => {
                if let Some(overlay) = self.overlay.as_mut() {
                    overlay.apply(update);
                }
                if let Some(window) = &self.window {
                    window.request_redraw();
                }
            }
            UiEvent::Quit(reason) => {
                self.exit_reason = Some(reason);
                self.focused = false;
                self.update_system_keys();
                event_loop.exit();
                return;
            }
            UiEvent::SystemKey(taken) => {
                self.system_key(taken);
                self.watch_front(event_loop);
            }
            UiEvent::InputSourceChanged => self.input_source_changed(),
        }
        // The host may have let this viewer in.
        self.update_system_keys();
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        if matches!(event, WindowEvent::Focused(_) | WindowEvent::Occluded(_) | WindowEvent::Resized(_)) {
            let focused = match event { WindowEvent::Focused(v) => Some(v), _ => None };
            let occluded = match event { WindowEvent::Occluded(v) => Some(v), _ => None };
            let minimized = self.window.as_ref().and_then(|w| w.is_minimized());
            self.shared.video_stats.lock().unwrap().visibility(focused, occluded, minimized);
        }
        // The toolbar and panel see every event first, to track the pointer and their buttons.
        // Except the keyboard. The toolbar has nothing to type into, and what is typed is for the
        // remote machine: given the keys as well, the toolbar moved its focus on Tab and pressed
        // the focused button on Space or Enter, and the first button is "Disconnect".
        let for_remote_only = matches!(event, WindowEvent::KeyboardInput { .. } | WindowEvent::Ime(_));
        if let (Some(overlay), Some(window), false) = (self.overlay.as_mut(), &self.window, for_remote_only) {
            let repaint = overlay.on_window_event(window, &event, self.fullscreen);
            // Moving an unchanged window on Windows doesn't change the picture or UI.
            // Size and DPI transitions schedule their own redraw below.
            let geometry = cfg!(windows) && matches!(event, WindowEvent::Moved(_) | WindowEvent::ScaleFactorChanged { .. });
            if repaint && !geometry && !matches!(event, WindowEvent::RedrawRequested | WindowEvent::Resized(_)) {
                window.request_redraw();
            }
        }
        self.update_pointer_target();
        // What the pointer does on the toolbar or panel is not for the remote screen.
        let for_ui = self.pointer_on_ui
            && matches!(event, WindowEvent::MouseInput { state: ElementState::Pressed, .. } | WindowEvent::MouseWheel { .. });
        if for_ui {
            return;
        }
        match event {
            WindowEvent::CloseRequested => {
                self.release_all();
                self.focused = false;
                self.update_system_keys();
                event_loop.exit();
            }
            #[cfg(windows)]
            WindowEvent::ScaleFactorChanged { mut inner_size_writer, .. } => {
                if let Some(window) = &self.window {
                    // Keep the video in physical pixels. Growing/shrinking the window
                    // around the pointer can otherwise move it back across the DPI boundary.
                    // egui already received the scale change above for text and controls.
                    if !self.fullscreen && !window.is_maximized() && window.is_minimized() != Some(true) {
                        // Buffered DPI events can arrive after Windows has already applied
                        // the suggested size. The swap chain still has the pre-move size.
                        if let Some(renderer) = &self.renderer {
                            let _ = inner_size_writer.request_inner_size(renderer.surface_size());
                        }
                    }
                    self.resize_pending = true;
                    window.request_redraw();
                }
            }
            #[cfg(windows)]
            WindowEvent::Resized(_) => {
                self.resize_pending = true;
                if let Some(window) = &self.window {
                    window.request_redraw();
                }
            }
            #[cfg(not(windows))]
            WindowEvent::Resized(size) => {
                if let Some(renderer) = self.renderer.as_mut() {
                    renderer.resize(size.width, size.height);
                }
                let overlay = self.paint_overlay(event_loop);
                if let Some(renderer) = self.renderer.as_mut() {
                    renderer.render(overlay);
                }
            }
            // Also shows a picture that arrived while the window could not be drawn to: the
            // remote screen may have stood still since, and no newer one will come to show it.
            WindowEvent::RedrawRequested => self.present_latest(event_loop),
            WindowEvent::Occluded(false) => {
                if let Some(window) = &self.window {
                    window.request_redraw();
                }
            }
            WindowEvent::Focused(focused) => {
                self.focused = focused;
                self.focused_since = focused.then(Instant::now);
                // Whatever the input source became while the keyboard was elsewhere is where
                // things stand, and not a key pressed here.
                self.input_source.changed();
                if !focused {
                    self.release_all();
                    self.modifiers = ModifiersState::empty();
                }
                self.update_system_keys();
            }
            WindowEvent::ModifiersChanged(modifiers) => self.modifiers = modifiers.state(),
            WindowEvent::DroppedFile(path) => self.send_file(path),
            WindowEvent::CursorLeft { .. } => {
                if let Some(window) = &self.window {
                    window.request_redraw();
                }
            }
            WindowEvent::CursorMoved { position, .. } => {
                if self.pointer_on_ui {
                    return;
                }
                if let Some((x, y)) = self.to_remote(position) {
                    self.pointer = Some((x, y));
                    self.send(Outgoing::Pointer(proto::Body::MouseMove(proto::MouseMove { x, y })));
                }
            }
            WindowEvent::MouseInput { state, button, .. } => {
                if self.input_blocked() { return; }
                let Some(button) = input::button(button) else { return };
                let button = button as i32;
                let down = state == ElementState::Pressed;
                let current = self.current_remote_position();
                let Some((x, y)) = (if down { current } else { current.or(self.pointer) }) else { return };
                // A release is only forwarded for a press that was forwarded, and vice versa.
                if down {
                    self.held_buttons.insert(button);
                } else if !self.held_buttons.remove(&button) {
                    return;
                }
                self.send(Outgoing::Control(proto::Body::MouseButton(proto::MouseButton { button, down, x, y })));
                self.watch_front(event_loop);
            }
            WindowEvent::MouseWheel { delta, .. } => {
                if self.current_remote_position().is_none() { return; }
                let (dx, dy) = match delta {
                    MouseScrollDelta::LineDelta(x, y) => (x, y),
                    // Trackpads report pixels; treat a typical line height as one notch.
                    MouseScrollDelta::PixelDelta(p) => ((p.x / 40.0) as f32, (p.y / 40.0) as f32),
                };
                if dx != 0.0 || dy != 0.0 {
                    self.send(Outgoing::Control(proto::Body::MouseWheel(proto::MouseWheel { dx, dy })));
                }
            }
            WindowEvent::KeyboardInput { event, is_synthetic, .. } => {
                let down = event.state == ElementState::Pressed;
                // winit on Windows makes up a press for every key held when the window gets
                // the keyboard. None is sent: to the host, no key is held when the window gets
                // the keyboard, and one held then counts once pressed again. Its release could go
                // elsewhere (to the Windows key's menu, or another window) and leave it held.
                if down && is_synthetic {
                    log::debug!("not sending {:?}: held before the window had the keyboard", event.physical_key);
                    return;
                }
                // The shortcut settings have the keyboard while they are open.
                if let Some(overlay) = self.overlay.as_mut().filter(|overlay| overlay.takes_keyboard()) {
                    if down && !event.repeat {
                        overlay.key_pressed(self.modifiers, event.physical_key, &self.prefs.shortcuts);
                        if let Some(window) = &self.window {
                            window.request_redraw();
                        }
                    }
                    return;
                }
                // Handled here and not sent on; its release is dropped below because the press
                // was never recorded as held.
                let chord = Chord::pressed(self.modifiers, event.physical_key).filter(|_| down);
                if let Some(chord) = chord {
                    if chord == Chord::full_screen() {
                        if !event.repeat {
                            self.set_fullscreen(!self.fullscreen);
                        }
                        return;
                    }
                    if let Some(function) = self.prefs.shortcuts.find(chord) {
                        if !event.repeat {
                            self.shortcut(event_loop, function);
                        }
                        return;
                    }
                }
                if self.input_blocked() { return; }
                let Some(tx) = &self.options.input else { return };
                self.held_keys.update(event.physical_key, &event.logical_key, down, event.repeat, self.shared.macos_host(), |key| {
                    let _ = tx.send(Outgoing::Control(proto::Body::Key(key)));
                });
                self.watch_front(event_loop);
            }
            _ => {}
        }
    }
}

#[cfg(all(windows, test))]
mod monitor_test;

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
