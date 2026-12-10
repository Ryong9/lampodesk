//! Key combinations the viewer keeps for itself, and what each does.
//!
//! Every key pressed in the window goes to the remote machine, but for these: a combination
//! given to a function here is carried out by the viewer and not sent. The Hangul/English key
//! of the remote machine is one of the functions, so that a keyboard without that key, or a
//! hand used to Shift+Space, has it too. The keyboard's own Hangul/English key and the
//! full-screen shortcut are fixed and are not kept here.

use winit::keyboard::{KeyCode, ModifiersState, PhysicalKey};

/// What a combination can be given to, in the order the settings show them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Function {
    /// Press the remote machine's Hangul/English key.
    Hangul,
    ViewOnly,
    Files,
    Disconnect,
}

impl Function {
    pub const ALL: [Self; 4] = [Self::Hangul, Self::ViewOnly, Self::Files, Self::Disconnect];

    /// The name in the settings file.
    pub fn name(self) -> &'static str {
        match self {
            Self::Hangul => "hangul",
            Self::ViewOnly => "view_only",
            Self::Files => "files",
            Self::Disconnect => "disconnect",
        }
    }

    fn index(self) -> usize {
        self as usize
    }
}

/// How many combinations one function may have.
pub const MOST: usize = 3;

/// A key with the modifiers held while it is pressed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Chord {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    /// The Windows key, or a Mac's Command.
    pub meta: bool,
    pub key: KeyCode,
}

/// Why a combination cannot be a shortcut.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// Not a key a shortcut can end in: a modifier alone, or a key without a name here.
    NotAKey,
    /// The full-screen shortcut, which is fixed.
    FullScreen,
    /// The system acts on it before the window is given it.
    KeptBySystem,
    /// It types something: Ctrl, Alt or the like has to be held with it.
    Types,
    /// Another function, or this one, has it already.
    Taken,
    /// The function has as many as it may.
    Full,
}

/// Keys a shortcut can end in: the key, its name in the settings file and on screen.
const KEYS: &[(KeyCode, &str)] = &[
    (KeyCode::KeyA, "A"),
    (KeyCode::KeyB, "B"),
    (KeyCode::KeyC, "C"),
    (KeyCode::KeyD, "D"),
    (KeyCode::KeyE, "E"),
    (KeyCode::KeyF, "F"),
    (KeyCode::KeyG, "G"),
    (KeyCode::KeyH, "H"),
    (KeyCode::KeyI, "I"),
    (KeyCode::KeyJ, "J"),
    (KeyCode::KeyK, "K"),
    (KeyCode::KeyL, "L"),
    (KeyCode::KeyM, "M"),
    (KeyCode::KeyN, "N"),
    (KeyCode::KeyO, "O"),
    (KeyCode::KeyP, "P"),
    (KeyCode::KeyQ, "Q"),
    (KeyCode::KeyR, "R"),
    (KeyCode::KeyS, "S"),
    (KeyCode::KeyT, "T"),
    (KeyCode::KeyU, "U"),
    (KeyCode::KeyV, "V"),
    (KeyCode::KeyW, "W"),
    (KeyCode::KeyX, "X"),
    (KeyCode::KeyY, "Y"),
    (KeyCode::KeyZ, "Z"),
    (KeyCode::Digit0, "0"),
    (KeyCode::Digit1, "1"),
    (KeyCode::Digit2, "2"),
    (KeyCode::Digit3, "3"),
    (KeyCode::Digit4, "4"),
    (KeyCode::Digit5, "5"),
    (KeyCode::Digit6, "6"),
    (KeyCode::Digit7, "7"),
    (KeyCode::Digit8, "8"),
    (KeyCode::Digit9, "9"),
    (KeyCode::Minus, "Minus"),
    (KeyCode::Equal, "Equal"),
    (KeyCode::BracketLeft, "BracketLeft"),
    (KeyCode::BracketRight, "BracketRight"),
    (KeyCode::Backslash, "Backslash"),
    (KeyCode::Semicolon, "Semicolon"),
    (KeyCode::Quote, "Quote"),
    (KeyCode::Comma, "Comma"),
    (KeyCode::Period, "Period"),
    (KeyCode::Slash, "Slash"),
    (KeyCode::Backquote, "Backquote"),
    (KeyCode::Space, "Space"),
    (KeyCode::Enter, "Enter"),
    (KeyCode::Tab, "Tab"),
    (KeyCode::Backspace, "Backspace"),
    (KeyCode::Delete, "Delete"),
    (KeyCode::Insert, "Insert"),
    (KeyCode::Home, "Home"),
    (KeyCode::End, "End"),
    (KeyCode::PageUp, "PageUp"),
    (KeyCode::PageDown, "PageDown"),
    (KeyCode::ArrowUp, "Up"),
    (KeyCode::ArrowDown, "Down"),
    (KeyCode::ArrowLeft, "Left"),
    (KeyCode::ArrowRight, "Right"),
    (KeyCode::CapsLock, "CapsLock"),
    (KeyCode::ScrollLock, "ScrollLock"),
    (KeyCode::Pause, "Pause"),
    (KeyCode::F1, "F1"),
    (KeyCode::F2, "F2"),
    (KeyCode::F3, "F3"),
    (KeyCode::F4, "F4"),
    (KeyCode::F5, "F5"),
    (KeyCode::F6, "F6"),
    (KeyCode::F7, "F7"),
    (KeyCode::F8, "F8"),
    (KeyCode::F9, "F9"),
    (KeyCode::F10, "F10"),
    (KeyCode::F11, "F11"),
    (KeyCode::F12, "F12"),
];

/// Keys that work without any modifier: nothing is typed by them.
fn stands_alone(key: KeyCode) -> bool {
    use KeyCode::*;
    matches!(key, CapsLock | ScrollLock | Pause | F1 | F2 | F3 | F4 | F5 | F6 | F7 | F8 | F9 | F10 | F11 | F12)
}

/// Keys that put a character where the cursor is, Shift held or not.
fn types(key: KeyCode) -> bool {
    use KeyCode::*;
    let named = [Space, Enter, Tab, Backspace, Delete, Insert, Home, End, PageUp, PageDown, ArrowUp, ArrowDown, ArrowLeft, ArrowRight];
    !stands_alone(key) && !named.contains(&key)
}

/// Whether the key is one held with others and not a key of its own.
pub fn is_modifier(key: PhysicalKey) -> bool {
    use KeyCode::*;
    matches!(key, PhysicalKey::Code(ShiftLeft | ShiftRight | ControlLeft | ControlRight | AltLeft | AltRight | SuperLeft | SuperRight))
}

fn key_name(key: KeyCode) -> Option<&'static str> {
    KEYS.iter().find(|(code, _)| *code == key).map(|(_, name)| *name)
}

impl Chord {
    /// The combination being pressed: `key` going down with `modifiers` held. `None` for a key
    /// a shortcut cannot end in, the modifiers themselves among them.
    pub fn pressed(modifiers: ModifiersState, key: PhysicalKey) -> Option<Self> {
        let PhysicalKey::Code(key) = key else { return None };
        key_name(key)?;
        Some(Self {
            ctrl: modifiers.control_key(),
            alt: modifiers.alt_key(),
            shift: modifiers.shift_key(),
            meta: modifiers.super_key(),
            key,
        })
    }

    /// The shortcut that enters and leaves full screen. It is chosen not to collide with
    /// anything the remote machine needs: `Esc`, in particular, belongs to the remote side.
    pub fn full_screen() -> Self {
        let none = Self { ctrl: false, alt: false, shift: false, meta: false, key: KeyCode::Enter };
        if cfg!(target_os = "macos") {
            Self { ctrl: true, meta: true, key: KeyCode::KeyF, ..none }
        } else {
            Self { ctrl: true, alt: true, ..none }
        }
    }

    /// Whether the system acts on the combination itself, so that a window is not given it or
    /// is given it too late. On Windows that is everything with the Windows key and the few
    /// with Alt or Ctrl that switch windows or open menus.
    fn kept_by_system(&self) -> bool {
        use KeyCode::*;
        if cfg!(target_os = "macos") {
            self.meta && matches!(self.key, Tab | Space)
        } else {
            self.meta
                || (self.alt && matches!(self.key, Tab | Space | F4))
                || (self.ctrl && self.alt && self.key == Delete)
        }
    }

    /// Why this cannot be a shortcut at all, whatever the others are.
    pub fn refusal(&self) -> Option<Refusal> {
        if key_name(self.key).is_none() {
            Some(Refusal::NotAKey)
        } else if *self == Self::full_screen() {
            Some(Refusal::FullScreen)
        } else if self.kept_by_system() {
            Some(Refusal::KeptBySystem)
        } else if stands_alone(self.key) {
            None
        } else {
            // Shift with a letter is still that letter. With Space it is a combination.
            let held = self.ctrl || self.alt || self.meta || (self.shift && !types(self.key));
            (!held).then_some(Refusal::Types)
        }
    }

    fn parse(text: &str) -> Option<Self> {
        let mut chord = Self { ctrl: false, alt: false, shift: false, meta: false, key: KeyCode::Enter };
        let mut parts = text.split('+').map(str::trim).peekable();
        while let Some(part) = parts.next() {
            if parts.peek().is_none() {
                chord.key = KEYS.iter().find(|(_, name)| name.eq_ignore_ascii_case(part)).map(|(code, _)| *code)?;
                return Some(chord);
            }
            let held = match part.to_ascii_lowercase().as_str() {
                "ctrl" => &mut chord.ctrl,
                "alt" => &mut chord.alt,
                "shift" => &mut chord.shift,
                "super" => &mut chord.meta,
                _ => return None,
            };
            // Said twice, it is not one this wrote.
            if std::mem::replace(held, true) {
                return None;
            }
        }
        None
    }

    fn write(&self, meta: &str) -> String {
        let mut text = String::new();
        for (held, name) in [(self.ctrl, "Ctrl"), (self.alt, "Alt"), (self.shift, "Shift"), (self.meta, meta)] {
            if held {
                text.push_str(name);
                text.push('+');
            }
        }
        text.push_str(key_name(self.key).unwrap_or("?"));
        text
    }

    /// As the settings file has it.
    fn stored(&self) -> String {
        self.write("Super")
    }

    /// As the screen shows it.
    pub fn label(&self) -> String {
        self.write(if cfg!(target_os = "macos") { "Cmd" } else { "Win" })
    }
}

/// The combinations given to each function.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Shortcuts([Vec<Chord>; 4]);

impl Shortcuts {
    pub fn of(&self, function: Function) -> &[Chord] {
        &self.0[function.index()]
    }

    /// What the combination being pressed does, if it is a shortcut.
    pub fn find(&self, chord: Chord) -> Option<Function> {
        Function::ALL.into_iter().find(|function| self.of(*function).contains(&chord))
    }

    /// Gives `function` the combination, unless it cannot be one or is taken.
    pub fn add(&mut self, function: Function, chord: Chord) -> Result<(), Refusal> {
        if let Some(refusal) = chord.refusal() {
            return Err(refusal);
        }
        if self.find(chord).is_some() {
            return Err(Refusal::Taken);
        }
        if self.of(function).len() >= MOST {
            return Err(Refusal::Full);
        }
        self.0[function.index()].push(chord);
        Ok(())
    }

    pub fn remove(&mut self, function: Function, chord: Chord) {
        self.0[function.index()].retain(|have| *have != chord);
    }

    /// The function's combinations as one line of the settings file.
    pub fn stored(&self, function: Function) -> String {
        self.of(function).iter().map(Chord::stored).collect::<Vec<_>>().join(", ")
    }

    /// Takes a line of the settings file for `function`. What cannot be a shortcut, or is
    /// taken by then, is left out and reported: the rest of the line still counts.
    pub fn read(&mut self, function: Function, line: &str) {
        self.0[function.index()].clear();
        for text in line.split(',').map(str::trim).filter(|text| !text.is_empty()) {
            match Chord::parse(text).ok_or(Refusal::NotAKey).and_then(|chord| self.add(function, chord)) {
                Ok(()) => {}
                Err(why) => log::warn!("ignoring the shortcut {text} for {}: {why:?}", function.name()),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chord(text: &str) -> Chord {
        Chord::parse(text).unwrap_or_else(|| panic!("{text} is a combination"))
    }

    #[test]
    fn a_combination_is_read_back_as_it_was_written() {
        for text in ["Shift+Space", "Ctrl+Alt+Shift+F9", "F8", "Ctrl+Comma", "Alt+Up", "Ctrl+Super+K"] {
            assert_eq!(chord(text).stored(), text);
        }
        // Whatever the case and the spaces.
        assert_eq!(chord(" shift + space "), chord("Shift+Space"));
        for text in ["", "Shift+", "Shift", "Shift+Shift+Space", "Hyper+A", "Ctrl+Hangul", "A+Ctrl"] {
            assert_eq!(Chord::parse(text), None, "{text:?}");
        }
    }

    #[test]
    fn what_is_pressed_is_a_combination_only_with_a_key_that_can_end_one() {
        let shift = ModifiersState::SHIFT;
        assert_eq!(Chord::pressed(shift, PhysicalKey::Code(KeyCode::Space)), Some(chord("Shift+Space")));
        assert_eq!(
            Chord::pressed(ModifiersState::CONTROL | ModifiersState::ALT, PhysicalKey::Code(KeyCode::Enter)),
            Some(chord("Ctrl+Alt+Enter"))
        );
        // The modifiers themselves, and keys with no name here.
        for key in [KeyCode::ShiftLeft, KeyCode::ControlRight, KeyCode::AltRight, KeyCode::Lang1, KeyCode::Escape] {
            assert_eq!(Chord::pressed(shift, PhysicalKey::Code(key)), None, "{key:?}");
        }
    }

    #[test]
    fn a_shortcut_does_not_take_what_is_typed_or_what_the_system_keeps() {
        for text in ["Shift+Space", "Ctrl+Space", "Ctrl+Shift+H", "Alt+H", "F9", "Shift+F9", "CapsLock", "Ctrl+Alt+End"] {
            assert_eq!(chord(text).refusal(), None, "{text}");
        }
        // Typed as they are, or with Shift.
        for text in ["A", "Shift+A", "1", "Shift+Slash", "Space", "Enter", "Up"] {
            assert_eq!(chord(text).refusal(), Some(Refusal::Types), "{text}");
        }
        assert_eq!(Chord::full_screen().refusal(), Some(Refusal::FullScreen));
        if cfg!(windows) {
            for text in ["Alt+Tab", "Alt+Space", "Alt+F4", "Ctrl+Alt+Delete", "Super+D", "Ctrl+Super+Left"] {
                assert_eq!(chord(text).refusal(), Some(Refusal::KeptBySystem), "{text}");
            }
        }
    }

    #[test]
    fn a_combination_has_one_function() {
        let mut shortcuts = Shortcuts::default();
        assert_eq!(shortcuts.find(chord("Shift+Space")), None);
        shortcuts.add(Function::Hangul, chord("Shift+Space")).unwrap();
        shortcuts.add(Function::Hangul, chord("Ctrl+F9")).unwrap();
        assert_eq!(shortcuts.find(chord("Shift+Space")), Some(Function::Hangul));
        // Shift+Space with more held is another combination.
        assert_eq!(shortcuts.find(chord("Ctrl+Shift+Space")), None);

        assert_eq!(shortcuts.add(Function::Files, chord("Shift+Space")), Err(Refusal::Taken));
        assert_eq!(shortcuts.add(Function::Hangul, chord("Shift+Space")), Err(Refusal::Taken));
        assert_eq!(shortcuts.add(Function::Files, chord("A")), Err(Refusal::Types));
        assert_eq!(shortcuts.add(Function::Files, Chord::full_screen()), Err(Refusal::FullScreen));
        shortcuts.add(Function::Hangul, chord("Ctrl+F10")).unwrap();
        assert_eq!(shortcuts.add(Function::Hangul, chord("Ctrl+F11")), Err(Refusal::Full));

        shortcuts.remove(Function::Hangul, chord("Shift+Space"));
        assert_eq!(shortcuts.find(chord("Shift+Space")), None);
        shortcuts.add(Function::Files, chord("Shift+Space")).unwrap();
        assert_eq!(shortcuts.find(chord("Shift+Space")), Some(Function::Files));
    }

    #[test]
    fn a_line_of_the_settings_file_keeps_what_it_can() {
        let mut shortcuts = Shortcuts::default();
        shortcuts.read(Function::Hangul, "Shift+Space, nonsense, A, Ctrl+F9");
        assert_eq!(shortcuts.stored(Function::Hangul), "Shift+Space, Ctrl+F9");
        // Taken by then: the first to have it keeps it.
        shortcuts.read(Function::Files, "Ctrl+F9, Ctrl+F10");
        assert_eq!(shortcuts.stored(Function::Files), "Ctrl+F10");
        // Read again, a line replaces what the function had.
        shortcuts.read(Function::Hangul, "");
        assert_eq!(shortcuts.of(Function::Hangul), []);
        assert_eq!(shortcuts.stored(Function::Hangul), "");
    }
}
