// SPDX-License-Identifier: GPL-3.0-or-later
//! Synthesizes mouse and keyboard input on macOS (Quartz events, `CGEventPost`)
//! for a paired phone acting as a touchpad, keyboard or presentation remote
//! (`docs/protocol/remote.md`), and tells whether the user was active lately.
//!
//! macOS only takes these events from an app the user allowed under
//! **System Settings › Privacy & Security › Accessibility**: see
//! [`is_available`] and [`request_access`].

#![allow(unsafe_code)]

use std::{
    ffi::c_void,
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use nectarlink_core::{ButtonAction, KeyMod, MouseButton, PowerAction, SlideAction, TouchAction};

type CGEventRef = *mut c_void;

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq)]
struct CGPoint {
    x: f64,
    y: f64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct CGSize {
    width: f64,
    height: f64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct CGRect {
    origin: CGPoint,
    size: CGSize,
}

// CoreGraphics event functions take and return plain values or event
// references this module owns; none has a thread precondition.
#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    // Read-only, value arguments. It does not request Accessibility access.
    safe fn CGEventSourceSecondsSinceLastEventType(state_id: i32, event_type: u32) -> f64;
    safe fn CGPreflightPostEventAccess() -> bool;
    safe fn CGRequestPostEventAccess() -> bool;
    safe fn CGMainDisplayID() -> u32;
    safe fn CGDisplayBounds(display: u32) -> CGRect;
    fn CGGetActiveDisplayList(max_displays: u32, active_displays: *mut u32, display_count: *mut u32) -> i32;
    fn CGEventCreate(source: *const c_void) -> CGEventRef;
    fn CGEventGetLocation(event: CGEventRef) -> CGPoint;
    fn CGEventCreateMouseEvent(
        source: *const c_void,
        mouse_type: u32,
        position: CGPoint,
        button: u32,
    ) -> CGEventRef;
    fn CGEventCreateKeyboardEvent(source: *const c_void, virtual_key: u16, key_down: bool) -> CGEventRef;
    fn CGEventCreateScrollWheelEvent2(
        source: *const c_void,
        units: u32,
        wheel_count: u32,
        wheel1: i32,
        wheel2: i32,
        wheel3: i32,
    ) -> CGEventRef;
    fn CGEventSetFlags(event: CGEventRef, flags: u64);
    fn CGEventSetIntegerValueField(event: CGEventRef, field: u32, value: i64);
    fn CGEventKeyboardSetUnicodeString(event: CGEventRef, length: usize, string: *const u16);
    fn CGEventPost(tap: u32, event: CGEventRef);
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFRelease(cf: *const c_void);
}

/// `kCGHIDEventTap`: events enter where the hardware's do.
const HID_TAP: u32 = 0;

// `CGEventType`
const LEFT_DOWN: u32 = 1;
const LEFT_UP: u32 = 2;
const RIGHT_DOWN: u32 = 3;
const RIGHT_UP: u32 = 4;
const MOUSE_MOVED: u32 = 5;
const LEFT_DRAGGED: u32 = 6;
const RIGHT_DRAGGED: u32 = 7;
const OTHER_DOWN: u32 = 25;
const OTHER_UP: u32 = 26;
const OTHER_DRAGGED: u32 = 27;

// `CGMouseButton`
const BUTTON_LEFT: u32 = 0;
const BUTTON_RIGHT: u32 = 1;
const BUTTON_CENTER: u32 = 2;

// `CGEventField`
const FIELD_CLICK_STATE: u32 = 1;
const FIELD_DELTA_X: u32 = 4;
const FIELD_DELTA_Y: u32 = 5;

/// `kCGScrollEventUnitPixel`
const SCROLL_UNIT_PIXEL: u32 = 0;

// `CGEventFlags`
const FLAG_SHIFT: u64 = 0x0002_0000;
const FLAG_CONTROL: u64 = 0x0004_0000;
const FLAG_OPTION: u64 = 0x0008_0000;
const FLAG_COMMAND: u64 = 0x0010_0000;
/// What a keyboard sets on its arrow keys, and on those and the function and
/// navigation keys.
const FLAG_NUMERIC_PAD: u64 = 0x0020_0000;
const FLAG_FUNCTION: u64 = 0x0080_0000;

// Virtual key codes (`Events.h`): places on the keyboard, not characters.
const KEY_RETURN: u16 = 36;
const KEY_TAB: u16 = 48;
const KEY_SPACE: u16 = 49;
const KEY_BACKSPACE: u16 = 51;
const KEY_ESCAPE: u16 = 53;
const KEY_FORWARD_DELETE: u16 = 117;
const KEY_HOME: u16 = 115;
const KEY_END: u16 = 119;
const KEY_PAGE_UP: u16 = 116;
const KEY_PAGE_DOWN: u16 = 121;
const KEY_LEFT: u16 = 123;
const KEY_RIGHT: u16 = 124;
const KEY_DOWN: u16 = 125;
const KEY_UP: u16 = 126;
const KEY_COMMAND: u16 = 55;
const KEY_SHIFT: u16 = 56;
const KEY_OPTION: u16 = 58;
const KEY_CONTROL: u16 = 59;
const KEY_A: u16 = 0;
const KEY_B: u16 = 11;
const KEY_C: u16 = 8;
const KEY_P: u16 = 35;
const KEY_V: u16 = 9;
const KEY_X: u16 = 7;
const KEY_Z: u16 = 6;

/// An event this module made, released when dropped.
struct Event(CGEventRef);

impl Event {
    fn new(raw: CGEventRef) -> Option<Self> {
        (!raw.is_null()).then_some(Self(raw))
    }

    fn mouse(kind: u32, at: CGPoint, button: u32) -> Option<Self> {
        // SAFETY: a null source is allowed; the other arguments are values.
        Self::new(unsafe { CGEventCreateMouseEvent(std::ptr::null(), kind, at, button) })
    }

    fn key(code: u16, down: bool) -> Option<Self> {
        // SAFETY: a null source is allowed; the other arguments are values.
        Self::new(unsafe { CGEventCreateKeyboardEvent(std::ptr::null(), code, down) })
    }

    fn flags(self, flags: u64) -> Self {
        // SAFETY: `self.0` is a live event this module owns.
        unsafe { CGEventSetFlags(self.0, flags) };
        self
    }

    fn field(self, field: u32, value: i64) -> Self {
        // SAFETY: `self.0` is a live event this module owns.
        unsafe { CGEventSetIntegerValueField(self.0, field, value) };
        self
    }

    fn post(self) {
        // SAFETY: `self.0` is a live event; posting copies it.
        unsafe { CGEventPost(HID_TAP, self.0) };
    }
}

impl Drop for Event {
    fn drop(&mut self) {
        // SAFETY: created by a `CGEventCreate*` call and released once.
        unsafe { CFRelease(self.0) };
    }
}

/// Whether macOS lets this app post input events (Accessibility).
pub fn is_available() -> bool {
    CGPreflightPostEventAccess()
}

/// Has macOS ask the user to allow this app under Accessibility. macOS shows
/// its prompt once; later calls only put the app in the Settings list, so
/// this asks at most once in a run.
pub fn request_access() {
    static ASKED: AtomicBool = AtomicBool::new(false);
    if !ASKED.swap(true, Ordering::SeqCst) {
        let _ = CGRequestPostEventAccess();
    }
}

/// Fractional remainders for sub-pixel scrolling, which mouse buttons remote
/// input holds down, where it last put the pointer, and the click run for
/// double and triple clicks.
struct InputState {
    scroll_rem_x: f32,
    scroll_rem_y: f32,
    held_left: bool,
    held_right: bool,
    held_middle: bool,
    /// Where the last move put the pointer, with the fraction macOS rounds off.
    pointer: Option<CGPoint>,
    last_click: Option<(MouseButton, Instant, CGPoint)>,
    click_count: i64,
}

static STATE: Mutex<InputState> = Mutex::new(InputState {
    scroll_rem_x: 0.0,
    scroll_rem_y: 0.0,
    held_left: false,
    held_right: false,
    held_middle: false,
    pointer: None,
    last_click: None,
    click_count: 0,
});

fn state() -> std::sync::MutexGuard<'static, InputState> {
    STATE.lock().unwrap_or_else(|e| e.into_inner())
}

/// Where the pointer is now, in global display points (origin at the main
/// screen's top left, `y` down).
fn pointer_location() -> Option<CGPoint> {
    // SAFETY: a null source is allowed; the event is released by `Event`.
    let event = Event::new(unsafe { CGEventCreate(std::ptr::null()) })?;
    // SAFETY: `event.0` is a live event.
    Some(unsafe { CGEventGetLocation(event.0) })
}

/// The rectangle around every active screen, as `(left, top, right, bottom)`.
fn desktop_bounds() -> (f64, f64, f64, f64) {
    let rect = |b: CGRect| (b.origin.x, b.origin.y, b.origin.x + b.size.width, b.origin.y + b.size.height);
    let mut displays = [0u32; 16];
    let mut count = 0u32;
    // SAFETY: `displays` has room for the 16 entries asked for, and `count` is a valid out-pointer.
    let listed =
        unsafe { CGGetActiveDisplayList(displays.len() as u32, displays.as_mut_ptr(), &mut count) } == 0;
    if !listed || count == 0 {
        return rect(CGDisplayBounds(CGMainDisplayID()));
    }
    displays[..(count as usize).min(displays.len())]
        .iter()
        .map(|&d| rect(CGDisplayBounds(d)))
        .reduce(|a, b| (a.0.min(b.0), a.1.min(b.1), a.2.max(b.2), a.3.max(b.3)))
        .unwrap_or_else(|| rect(CGDisplayBounds(CGMainDisplayID())))
}

/// `point` kept inside `bounds` (`(left, top, right, bottom)`, right and
/// bottom exclusive).
fn clamp_point(point: CGPoint, bounds: (f64, f64, f64, f64)) -> CGPoint {
    let (left, top, right, bottom) = bounds;
    CGPoint {
        x: point.x.clamp(left, (right - 1.0).max(left)),
        y: point.y.clamp(top, (bottom - 1.0).max(top)),
    }
}

/// Where a relative move starts: where the last one ended, with its fraction,
/// unless the pointer has been moved since (by the Mac's own mouse).
fn move_origin(remembered: Option<CGPoint>, actual: CGPoint) -> CGPoint {
    match remembered {
        Some(p) if (p.x - actual.x).abs() <= 1.0 && (p.y - actual.y).abs() <= 1.0 => p,
        _ => actual,
    }
}

/// Moves the mouse cursor relatively by `(dx, dy)` points, keeping fractions
/// for the next move. A held button makes it a drag.
pub fn move_relative(dx: f32, dy: f32) {
    if !dx.is_finite() || !dy.is_finite() {
        return;
    }
    let Some(actual) = pointer_location() else { return };
    let (target, kind, button) = {
        let mut s = state();
        let from = move_origin(s.pointer, actual);
        let target =
            clamp_point(CGPoint { x: from.x + f64::from(dx), y: from.y + f64::from(dy) }, desktop_bounds());
        s.pointer = Some(target);
        let (kind, button) = if s.held_left {
            (LEFT_DRAGGED, BUTTON_LEFT)
        } else if s.held_right {
            (RIGHT_DRAGGED, BUTTON_RIGHT)
        } else if s.held_middle {
            (OTHER_DRAGGED, BUTTON_CENTER)
        } else {
            (MOUSE_MOVED, BUTTON_LEFT)
        };
        (target, kind, button)
    };
    if let Some(event) = Event::mouse(kind, target, button) {
        // Apps that read motion instead of position (games, 3D views) use these.
        event
            .field(FIELD_DELTA_X, (target.x - actual.x).round() as i64)
            .field(FIELD_DELTA_Y, (target.y - actual.y).round() as i64)
            .post();
    }
}

/// Not on the Mac yet: it takes no mouse from another PC (D432).
pub fn main_screen_size() -> Option<(i32, i32)> {
    None
}
pub fn move_to_main(_x: f32, _y: f32) {}

/// `(x, y)` (`0.0..=1.0` of the main screen, the one a phone views) in global
/// display points.
fn on_main_screen(x: f32, y: f32) -> CGPoint {
    let b = CGDisplayBounds(CGMainDisplayID());
    place_in((b.origin.x, b.origin.y, b.origin.x + b.size.width, b.origin.y + b.size.height), x, y)
}

/// `(x, y)` (`0.0..=1.0`) inside `bounds` (`(left, top, right, bottom)`).
fn place_in(bounds: (f64, f64, f64, f64), x: f32, y: f32) -> CGPoint {
    let (left, top, right, bottom) = bounds;
    let at = CGPoint {
        x: left + f64::from(x.clamp(0.0, 1.0)) * (right - left),
        y: top + f64::from(y.clamp(0.0, 1.0)) * (bottom - top),
    };
    clamp_point(at, bounds)
}

/// Moves the mouse cursor to normalized coordinates `(x, y)` on the main
/// screen (`0.0..=1.0`).
pub fn move_absolute(x: f32, y: f32) {
    if !x.is_finite() || !y.is_finite() {
        return;
    }
    let at = on_main_screen(x, y);
    state().pointer = Some(at);
    if let Some(event) = Event::mouse(MOUSE_MOVED, at, BUTTON_LEFT) {
        event.post();
    }
}

/// Injects a normalized touch (`0.0..=1.0`) from a phone viewing this Mac's
/// screen as the pointer there with the left button: down, dragged, up.
pub fn mirror_touch(action: TouchAction, x: f32, y: f32) {
    if !x.is_finite() || !y.is_finite() {
        return;
    }
    let at = on_main_screen(x, y);
    let (kind, clicks) = {
        let mut s = state();
        s.pointer = Some(at);
        match action {
            TouchAction::Down => {
                let now = Instant::now();
                s.click_count = click_number(s.last_click, s.click_count, MouseButton::Left, now, at);
                s.last_click = Some((MouseButton::Left, now, at));
                s.held_left = true;
                (LEFT_DOWN, s.click_count)
            }
            TouchAction::Move => (LEFT_DRAGGED, s.click_count.max(1)),
            TouchAction::Up => {
                s.held_left = false;
                (LEFT_UP, s.click_count.max(1))
            }
        }
    };
    if let Some(event) = Event::mouse(kind, at, BUTTON_LEFT) {
        event.field(FIELD_CLICK_STATE, clicks).post();
    }
}

/// Two presses of one button this close in time and place are a double click.
const MULTI_CLICK_WINDOW: Duration = Duration::from_millis(500);
const MULTI_CLICK_DISTANCE: f64 = 4.0;

/// The click number of a press (1, 2 for a double click, 3 for a triple),
/// from the press before it.
fn click_number(
    last: Option<(MouseButton, Instant, CGPoint)>,
    count: i64,
    button: MouseButton,
    now: Instant,
    at: CGPoint,
) -> i64 {
    match last {
        Some((b, when, p))
            if b == button
                && now.saturating_duration_since(when) <= MULTI_CLICK_WINDOW
                && (p.x - at.x).abs() <= MULTI_CLICK_DISTANCE
                && (p.y - at.y).abs() <= MULTI_CLICK_DISTANCE =>
        {
            (count + 1).min(3)
        }
        _ => 1,
    }
}

fn button_events(button: MouseButton) -> (u32, u32, u32) {
    match button {
        MouseButton::Left => (LEFT_DOWN, LEFT_UP, BUTTON_LEFT),
        MouseButton::Right => (RIGHT_DOWN, RIGHT_UP, BUTTON_RIGHT),
        MouseButton::Middle => (OTHER_DOWN, OTHER_UP, BUTTON_CENTER),
    }
}

/// Presses, releases or clicks a mouse button.
pub fn mouse_button(button: MouseButton, action: ButtonAction) {
    let Some(at) = pointer_location() else { return };
    let (down, up, cg_button) = button_events(button);
    let clicks = {
        let mut s = state();
        if !matches!(action, ButtonAction::Up) {
            let now = Instant::now();
            s.click_count = click_number(s.last_click, s.click_count, button, now, at);
            s.last_click = Some((button, now, at));
        }
        let slot = match button {
            MouseButton::Left => &mut s.held_left,
            MouseButton::Right => &mut s.held_right,
            MouseButton::Middle => &mut s.held_middle,
        };
        *slot = matches!(action, ButtonAction::Down);
        s.click_count.max(1)
    };
    let post = |kind: u32| {
        if let Some(event) = Event::mouse(kind, at, cg_button) {
            event.field(FIELD_CLICK_STATE, clicks).post();
        }
    };
    match action {
        ButtonAction::Down => post(down),
        ButtonAction::Up => post(up),
        ButtonAction::Click => {
            post(down);
            post(up);
        }
    }
}

/// Releases any mouse buttons still held down by remote input.
pub fn release_held_buttons() {
    let (left, right, middle) = {
        let mut s = state();
        let held = (s.held_left, s.held_right, s.held_middle);
        s.held_left = false;
        s.held_right = false;
        s.held_middle = false;
        s.scroll_rem_x = 0.0;
        s.scroll_rem_y = 0.0;
        s.pointer = None;
        held
    };
    if !(left || right || middle) {
        return;
    }
    let Some(at) = pointer_location() else { return };
    for (held, kind, button) in
        [(left, LEFT_UP, BUTTON_LEFT), (right, RIGHT_UP, BUTTON_RIGHT), (middle, OTHER_UP, BUTTON_CENTER)]
    {
        if held && let Some(event) = Event::mouse(kind, at, button) {
            event.post();
        }
    }
}

/// How far one wheel notch scrolls, in points.
const POINTS_PER_NOTCH: f32 = 40.0;

/// The whole points to scroll for `notches` and what is left for next time.
/// Quartz counts the other way from the protocol on both axes: up and left
/// are positive.
fn scroll_step(remainder: f32, notches: f32) -> (i32, f32) {
    let total = remainder - notches * POINTS_PER_NOTCH;
    let whole = total.round() as i32;
    (whole, total - whole as f32)
}

/// Scrolls smoothly (`dy` > 0 scrolls down, `dx` > 0 scrolls right, in wheel
/// notches).
pub fn scroll(dx: f32, dy: f32) {
    if !dx.is_finite() || !dy.is_finite() {
        return;
    }
    let (wx, wy) = {
        let mut s = state();
        let (wx, rem_x) = scroll_step(s.scroll_rem_x, dx);
        let (wy, rem_y) = scroll_step(s.scroll_rem_y, dy);
        s.scroll_rem_x = rem_x;
        s.scroll_rem_y = rem_y;
        (wx, wy)
    };
    if wx == 0 && wy == 0 {
        return;
    }
    // SAFETY: a null source is allowed; the other arguments are values.
    let event = Event::new(unsafe {
        CGEventCreateScrollWheelEvent2(std::ptr::null(), SCROLL_UNIT_PIXEL, 2, wy, wx, 0)
    });
    if let Some(event) = event {
        event.post();
    }
}

static NEXT_KEYSTROKE: Mutex<Option<Instant>> = Mutex::new(None);

/// Waits until the app has had its time since the last character or key press,
/// and books `gap` for this one, so a fast run isn't read out of order.
fn wait_for_last_keystroke(gap: Duration) {
    let mut next = NEXT_KEYSTROKE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(left) = next.and_then(|at| at.checked_duration_since(Instant::now())) {
        std::thread::sleep(left);
    }
    *next = Some(Instant::now() + gap);
}

const BETWEEN_CHARACTERS: Duration = Duration::from_millis(8);
const AFTER_KEY: Duration = Duration::from_millis(16);

/// The modifiers `tap_key` holds, in the order their keys go down.
const MODIFIER_KEYS: [(u64, u16); 4] = [
    (FLAG_CONTROL, KEY_CONTROL),
    (FLAG_OPTION, KEY_OPTION),
    (FLAG_SHIFT, KEY_SHIFT),
    (FLAG_COMMAND, KEY_COMMAND),
];

/// The flags a keyboard sets for the key at `code` itself.
fn own_flags(code: u16) -> u64 {
    match code {
        KEY_LEFT | KEY_RIGHT | KEY_DOWN | KEY_UP => FLAG_NUMERIC_PAD | FLAG_FUNCTION,
        KEY_HOME | KEY_END | KEY_PAGE_UP | KEY_PAGE_DOWN | KEY_FORWARD_DELETE => FLAG_FUNCTION,
        // F1 to F12.
        122 | 120 | 99 | 118 | 96 | 97 | 98 | 100 | 101 | 109 | 103 | 111 => FLAG_FUNCTION,
        _ => 0,
    }
}

/// The key events of the key at `code` pressed with the modifiers in `flags`,
/// as `(key code, down, flags)`: the modifiers' own keys go down first and up
/// last, as on a keyboard. An app takes a shortcut from the flags alone, but
/// macOS's own (Spotlight, the app switcher, Mission Control) only answer when
/// the modifier keys themselves were pressed.
fn key_sequence(code: u16, flags: u64) -> Vec<(u16, bool, u64)> {
    let mut events = Vec::with_capacity(10);
    let mut held = 0;
    for (flag, key) in MODIFIER_KEYS {
        if flags & flag != 0 {
            held |= flag;
            events.push((key, true, held));
        }
    }
    let with_key = held | own_flags(code);
    events.push((code, true, with_key));
    events.push((code, false, with_key));
    for (flag, key) in MODIFIER_KEYS.into_iter().rev() {
        if flags & flag != 0 {
            held &= !flag;
            events.push((key, false, held));
        }
    }
    events
}

/// Presses and releases the key at `code` with the modifiers in `flags` held.
fn tap_key(code: u16, flags: u64) {
    for (code, down, flags) in key_sequence(code, flags) {
        if let Some(event) = Event::key(code, down) {
            event.flags(flags).post();
        }
    }
}

/// Types arbitrary Unicode text, one character at a time, as the text itself
/// rather than keys: it comes out the same on every keyboard layout.
pub fn type_text(text: &str) {
    for ch in text.chars() {
        if ch == '\r' {
            continue;
        }
        wait_for_last_keystroke(BETWEEN_CHARACTERS);
        if ch == '\n' {
            tap_key(KEY_RETURN, 0);
            continue;
        }
        let mut buf = [0u16; 2];
        let units = ch.encode_utf16(&mut buf);
        for down in [true, false] {
            if let Some(event) = Event::key(0, down) {
                // SAFETY: `units` is a valid UTF-16 slice of the length given, copied by the call.
                unsafe { CGEventKeyboardSetUnicodeString(event.0, units.len(), units.as_ptr()) };
                // No modifiers: a key held on the Mac's own keyboard must not turn text into shortcuts.
                event.flags(0).post();
            }
        }
    }
}

/// The key code of a letter or digit on the ANSI layout.
fn ansi_key(ch: u8) -> Option<u16> {
    Some(match ch {
        b'a' => 0,
        b's' => 1,
        b'd' => 2,
        b'f' => 3,
        b'h' => 4,
        b'g' => 5,
        b'z' => 6,
        b'x' => 7,
        b'c' => 8,
        b'v' => 9,
        b'b' => 11,
        b'q' => 12,
        b'w' => 13,
        b'e' => 14,
        b'r' => 15,
        b'y' => 16,
        b't' => 17,
        b'1' => 18,
        b'2' => 19,
        b'3' => 20,
        b'4' => 21,
        b'6' => 22,
        b'5' => 23,
        b'9' => 25,
        b'7' => 26,
        b'8' => 28,
        b'0' => 29,
        b'o' => 31,
        b'u' => 32,
        b'i' => 34,
        b'p' => 35,
        b'l' => 37,
        b'j' => 38,
        b'k' => 40,
        b'n' => 45,
        b'm' => 46,
        _ => return None,
    })
}

/// Resolves a protocol key or shortcut name into a key code and the modifiers
/// that belong to it. The shortcuts are the Mac's own: Command where Windows
/// has Ctrl, Mission Control for the task view, Spotlight for the Win key.
fn resolve_key(key: &str) -> Option<(u16, &'static [KeyMod])> {
    const CMD: &[KeyMod] = &[KeyMod::Win];
    const CMD_SHIFT: &[KeyMod] = &[KeyMod::Win, KeyMod::Shift];
    const CTRL: &[KeyMod] = &[KeyMod::Ctrl];
    const NONE: &[KeyMod] = &[];

    Some(match key {
        "copy" => (KEY_C, CMD),
        "paste" => (KEY_V, CMD),
        "cut" => (KEY_X, CMD),
        "undo" => (KEY_Z, CMD),
        "redo" => (KEY_Z, CMD_SHIFT),
        "select_all" => (KEY_A, CMD),
        "task_view" => (KEY_UP, CTRL),
        "win" => (KEY_SPACE, CMD),
        "enter" => (KEY_RETURN, NONE),
        "backspace" => (KEY_BACKSPACE, NONE),
        "tab" => (KEY_TAB, NONE),
        "escape" => (KEY_ESCAPE, NONE),
        "space" => (KEY_SPACE, NONE),
        "delete" => (KEY_FORWARD_DELETE, NONE),
        "up" => (KEY_UP, NONE),
        "down" => (KEY_DOWN, NONE),
        "left" => (KEY_LEFT, NONE),
        "right" => (KEY_RIGHT, NONE),
        "home" => (KEY_HOME, NONE),
        "end" => (KEY_END, NONE),
        "page_up" => (KEY_PAGE_UP, NONE),
        "page_down" => (KEY_PAGE_DOWN, NONE),
        "f1" => (122, NONE),
        "f2" => (120, NONE),
        "f3" => (99, NONE),
        "f4" => (118, NONE),
        "f5" => (96, NONE),
        "f6" => (97, NONE),
        "f7" => (98, NONE),
        "f8" => (100, NONE),
        "f9" => (101, NONE),
        "f10" => (109, NONE),
        "f11" => (103, NONE),
        "f12" => (111, NONE),
        s if s.len() == 1 => (ansi_key(s.as_bytes()[0])?, NONE),
        _ => return None,
    })
}

/// A protocol modifier as the Mac's: Win is Command, Alt is Option.
fn mod_flag(m: KeyMod) -> u64 {
    match m {
        KeyMod::Ctrl => FLAG_CONTROL,
        KeyMod::Alt => FLAG_OPTION,
        KeyMod::Shift => FLAG_SHIFT,
        KeyMod::Win => FLAG_COMMAND,
    }
}

fn mod_flags(mods: &[KeyMod]) -> u64 {
    mods.iter().fold(0, |flags, &m| flags | mod_flag(m))
}

/// Presses a named key or shortcut with optional modifiers.
pub fn press_key(key: &str, mods: &[KeyMod]) {
    if key == "lock" {
        let _ = crate::links::power(PowerAction::Lock);
        return;
    }
    // A keyboard's media and volume keys aren't key codes on a Mac: they go
    // to the player and the speakers themselves.
    if super::media_sessions::press_media_key(key) {
        return;
    }
    match key {
        "volume_up" => return drop(super::audio::speaker_volume_up()),
        "volume_down" => return drop(super::audio::speaker_volume_down()),
        "volume_mute" => return drop(super::audio::toggle_speaker_mute()),
        _ => {}
    }
    let Some((code, preset_mods)) = resolve_key(key) else {
        return;
    };
    wait_for_last_keystroke(AFTER_KEY);
    // Mission Control has no key every Mac keeps (Control-Up can be turned
    // off or changed in Keyboard settings), but opening it as an app always works.
    if key == "task_view" && open_mission_control() {
        return;
    }
    tap_key(code, shortcut_flags(code, preset_mods, mods));
}

/// The flags of a key press: the key's own modifiers and the ones asked for.
/// Alt+Tab, how a PC goes to another window, is the Mac's Command-Tab.
fn shortcut_flags(code: u16, preset_mods: &[KeyMod], mods: &[KeyMod]) -> u64 {
    let flags = mod_flags(preset_mods) | mod_flags(mods);
    if code == KEY_TAB && flags & FLAG_OPTION != 0 && flags & (FLAG_COMMAND | FLAG_CONTROL) == 0 {
        return (flags & !FLAG_OPTION) | FLAG_COMMAND;
    }
    flags
}

/// Opens Mission Control (or closes it when it's open). False when it
/// couldn't be started.
fn open_mission_control() -> bool {
    std::process::Command::new("/usr/bin/open")
        .args(["-a", "Mission Control"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

/// The frontmost app's bundle identifier, from `lsappinfo`.
fn front_app() -> Option<String> {
    let run = |args: &[&str]| {
        let out = std::process::Command::new("/usr/bin/lsappinfo").args(args).output().ok()?;
        out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim().to_owned())
    };
    let front = run(&["front"])?;
    let info = run(&["info", "-only", "bundleid", &front])?;
    bundle_id(&info).map(str::to_owned)
}

/// The identifier in `lsappinfo`'s `"CFBundleIdentifier"="com.example.app"`.
fn bundle_id(info: &str) -> Option<&str> {
    let value = info.split_once('=')?.1.trim().trim_matches('"');
    (!value.is_empty() && value != "[ NULL ]").then_some(value)
}

/// The shortcut that starts a slideshow in the app at the front. There is no
/// key every Mac app shares for it, as F5 is on Windows.
fn slideshow_start(app: Option<&str>) -> (u16, u64) {
    match app {
        // Keynote: Play Slideshow.
        Some("com.apple.iWork.Keynote") => (KEY_P, FLAG_COMMAND | FLAG_OPTION),
        // PowerPoint: Play from Start.
        Some("com.microsoft.Powerpoint") => (KEY_RETURN, FLAG_COMMAND | FLAG_SHIFT),
        // Google Slides in a browser, and the closest thing to a default.
        _ => (KEY_RETURN, FLAG_COMMAND),
    }
}

/// Executes a presentation slide action.
pub fn slide(action: SlideAction) {
    let (code, flags) = match action {
        SlideAction::Next => (KEY_PAGE_DOWN, 0),
        SlideAction::Previous => (KEY_PAGE_UP, 0),
        SlideAction::Start => slideshow_start(front_app().as_deref()),
        SlideAction::Stop => (KEY_ESCAPE, 0),
        SlideAction::Black => (KEY_B, 0),
    };
    tap_key(code, flags);
}

/// Not offered on macOS (`input.gestures`), so never called.
pub fn gesture(_gesture: nectarlink_core::TouchGesture) {}
pub fn close_switcher() {}

/// Whether the session received keyboard, mouse or trackpad input recently.
pub fn is_user_active_within_ms(max_idle_ms: u32) -> bool {
    // kCGEventSourceStateCombinedSessionState and kCGAnyInputEventType.
    let idle_secs = CGEventSourceSecondsSinceLastEventType(0, u32::MAX);
    active_within_ms(idle_secs, max_idle_ms)
}

fn active_within_ms(idle_secs: f64, max_idle_ms: u32) -> bool {
    !idle_secs.is_finite() || idle_secs < 0.0 || idle_secs * 1000.0 <= f64::from(max_idle_ms)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn activity_window_includes_its_boundary() {
        assert!(active_within_ms(0.0, 0));
        assert!(active_within_ms(29.999, 30_000));
        assert!(active_within_ms(30.0, 30_000));
        assert!(!active_within_ms(30.001, 30_000));
    }

    #[test]
    fn invalid_idle_readings_count_as_activity() {
        for idle in [-1.0, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert!(active_within_ms(idle, 0));
        }
    }

    #[test]
    fn every_key_the_protocol_names_has_a_key_here() {
        use nectarlink_core::remote_keys;
        for key in remote_keys::NAMED {
            assert!(resolve_key(key).is_some(), "{key} has no key code");
        }
        for key in remote_keys::SHORTCUTS.iter().filter(|k| **k != remote_keys::LOCK) {
            assert!(resolve_key(key).is_some(), "{key} has no shortcut");
        }
        for ch in (b'a'..=b'z').chain(b'0'..=b'9') {
            assert!(ansi_key(ch).is_some(), "{} has no key code", ch as char);
        }
    }

    #[test]
    fn shortcuts_are_the_macs_own() {
        assert_eq!(resolve_key("copy"), Some((KEY_C, &[KeyMod::Win][..])));
        assert_eq!(resolve_key("task_view"), Some((KEY_UP, &[KeyMod::Ctrl][..])));
        assert_eq!(mod_flags(&[KeyMod::Win]), FLAG_COMMAND);
        assert_eq!(
            mod_flags(&[KeyMod::Ctrl, KeyMod::Alt, KeyMod::Shift]),
            FLAG_CONTROL | FLAG_OPTION | FLAG_SHIFT
        );
        assert_eq!(resolve_key("no_such_key"), None);
    }

    #[test]
    fn a_shortcut_presses_its_modifier_keys_around_the_key() {
        // Command-Space: Command down, Space down and up, Command up.
        assert_eq!(
            key_sequence(KEY_SPACE, FLAG_COMMAND),
            vec![
                (KEY_COMMAND, true, FLAG_COMMAND),
                (KEY_SPACE, true, FLAG_COMMAND),
                (KEY_SPACE, false, FLAG_COMMAND),
                (KEY_COMMAND, false, 0),
            ]
        );
        // Two modifiers come up in the reverse of how they went down.
        let both = FLAG_SHIFT | FLAG_COMMAND;
        assert_eq!(
            key_sequence(KEY_Z, both),
            vec![
                (KEY_SHIFT, true, FLAG_SHIFT),
                (KEY_COMMAND, true, both),
                (KEY_Z, true, both),
                (KEY_Z, false, both),
                (KEY_COMMAND, false, FLAG_SHIFT),
                (KEY_SHIFT, false, 0),
            ]
        );
        // A plain key is only itself; an arrow carries what a keyboard sets on it.
        assert_eq!(key_sequence(KEY_RETURN, 0), vec![(KEY_RETURN, true, 0), (KEY_RETURN, false, 0)]);
        let arrow = FLAG_NUMERIC_PAD | FLAG_FUNCTION;
        assert_eq!(key_sequence(KEY_LEFT, 0), vec![(KEY_LEFT, true, arrow), (KEY_LEFT, false, arrow)]);
    }

    #[test]
    fn alt_tab_is_the_macs_command_tab() {
        assert_eq!(shortcut_flags(KEY_TAB, &[], &[KeyMod::Alt]), FLAG_COMMAND);
        assert_eq!(shortcut_flags(KEY_TAB, &[], &[KeyMod::Alt, KeyMod::Shift]), FLAG_COMMAND | FLAG_SHIFT);
        // Only that one: Tab alone, Option with another key and Command-Option-Tab stay.
        assert_eq!(shortcut_flags(KEY_TAB, &[], &[]), 0);
        assert_eq!(shortcut_flags(KEY_C, &[], &[KeyMod::Alt]), FLAG_OPTION);
        assert_eq!(shortcut_flags(KEY_TAB, &[], &[KeyMod::Alt, KeyMod::Win]), FLAG_OPTION | FLAG_COMMAND);
        assert_eq!(shortcut_flags(KEY_C, &[KeyMod::Win], &[]), FLAG_COMMAND);
    }

    #[test]
    fn scrolling_keeps_what_it_could_not_send() {
        // Down in the protocol is negative in Quartz.
        assert_eq!(scroll_step(0.0, 1.0), (-40, 0.0));
        assert_eq!(scroll_step(0.0, -0.5), (20, 0.0));
        let (whole, rest) = scroll_step(0.0, 0.01);
        assert_eq!(whole, 0);
        let (whole, _) = scroll_step(rest, 0.01);
        assert_eq!(whole, -1);
    }

    #[test]
    fn the_pointer_stays_on_the_screens() {
        let bounds = (-1440.0, 0.0, 1512.0, 982.0);
        assert_eq!(clamp_point(CGPoint { x: 5000.0, y: -3.0 }, bounds), CGPoint { x: 1511.0, y: 0.0 });
        assert_eq!(clamp_point(CGPoint { x: -2000.0, y: 2000.0 }, bounds), CGPoint { x: -1440.0, y: 981.0 });
        assert_eq!(clamp_point(CGPoint { x: 10.5, y: 20.25 }, bounds), CGPoint { x: 10.5, y: 20.25 });
    }

    #[test]
    fn a_touch_lands_where_it_was_on_the_screen_shown() {
        let bounds = (0.0, 0.0, 1440.0, 900.0);
        assert_eq!(place_in(bounds, 0.5, 0.5), CGPoint { x: 720.0, y: 450.0 });
        assert_eq!(place_in(bounds, 0.0, 0.0), CGPoint { x: 0.0, y: 0.0 });
        // The far edge is the last point on the screen, and out-of-range values stay on it.
        assert_eq!(place_in(bounds, 1.0, 1.0), CGPoint { x: 1439.0, y: 899.0 });
        assert_eq!(place_in(bounds, 7.0, -3.0), CGPoint { x: 1439.0, y: 0.0 });
    }

    #[test]
    fn a_move_starts_where_the_last_ended_unless_the_mouse_moved() {
        let remembered = CGPoint { x: 100.4, y: 50.6 };
        assert_eq!(move_origin(Some(remembered), CGPoint { x: 100.0, y: 51.0 }), remembered);
        let moved = CGPoint { x: 300.0, y: 51.0 };
        assert_eq!(move_origin(Some(remembered), moved), moved);
        assert_eq!(move_origin(None, moved), moved);
    }

    #[test]
    fn quick_presses_in_one_place_count_up_to_a_triple_click() {
        let at = CGPoint { x: 10.0, y: 10.0 };
        let now = Instant::now();
        let soon = now + Duration::from_millis(200);
        assert_eq!(click_number(None, 0, MouseButton::Left, now, at), 1);
        assert_eq!(click_number(Some((MouseButton::Left, now, at)), 1, MouseButton::Left, soon, at), 2);
        assert_eq!(click_number(Some((MouseButton::Left, now, at)), 3, MouseButton::Left, soon, at), 3);
        // Another button, too late, or somewhere else: a first click again.
        assert_eq!(click_number(Some((MouseButton::Right, now, at)), 1, MouseButton::Left, soon, at), 1);
        let late = now + Duration::from_secs(2);
        assert_eq!(click_number(Some((MouseButton::Left, now, at)), 1, MouseButton::Left, late, at), 1);
        let away = CGPoint { x: 60.0, y: 10.0 };
        assert_eq!(click_number(Some((MouseButton::Left, now, at)), 1, MouseButton::Left, soon, away), 1);
    }

    #[test]
    fn the_slideshow_starts_with_the_front_apps_own_shortcut() {
        assert_eq!(
            bundle_id(r#""CFBundleIdentifier"="com.apple.iWork.Keynote""#),
            Some("com.apple.iWork.Keynote")
        );
        assert_eq!(bundle_id(r#""CFBundleIdentifier"=[ NULL ]"#), None);
        assert_eq!(bundle_id(""), None);
        assert_eq!(slideshow_start(Some("com.apple.iWork.Keynote")), (KEY_P, FLAG_COMMAND | FLAG_OPTION));
        assert_eq!(
            slideshow_start(Some("com.microsoft.Powerpoint")),
            (KEY_RETURN, FLAG_COMMAND | FLAG_SHIFT)
        );
        assert_eq!(slideshow_start(Some("com.google.Chrome")), (KEY_RETURN, FLAG_COMMAND));
        assert_eq!(slideshow_start(None), (KEY_RETURN, FLAG_COMMAND));
    }
}
