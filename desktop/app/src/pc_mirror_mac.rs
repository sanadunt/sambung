// SPDX-License-Identifier: GPL-3.0-or-later
//! Shares this Mac's main screen with a paired phone over `mirror` / `video`
//! (session 0). ScreenCaptureKit and VideoToolbox (`cpp/mac_screen_capture.mm`)
//! hand over H.264 access units, which go to the phone as they come; touches
//! from the phone go to `win::input`.
//!
//! macOS only lets an app the user allowed under **System Settings › Privacy &
//! Security › Screen & System Audio Recording** see the screen.

#![allow(unsafe_code)]

use std::{
    ffi::{CStr, c_char, c_void},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

use nectarlink_core::{
    DeviceId, MirrorConfig, MirrorInput, MirrorSend, MirrorStart, NodeEvent, PacketKind, mirror_keys,
};

use crate::{core_host, win};

type PacketCallback =
    unsafe extern "C" fn(ctx: *mut c_void, data: *const u8, len: usize, time_us: u64, keyframe: bool);
type StopCallback = unsafe extern "C" fn(ctx: *mut c_void, code: i32, msg: *const c_char);

// `cpp/mac_screen_capture.mm`
unsafe extern "C" {
    safe fn mac_screen_capture_has_permission() -> bool;
    safe fn mac_screen_capture_request_permission() -> bool;
    fn mac_screen_capture_display_size(width: *mut u32, height: *mut u32) -> bool;
    fn mac_screen_capture_start(
        width: u32,
        height: u32,
        fps: u32,
        bitrate: u32,
        on_packet: PacketCallback,
        on_stop: StopCallback,
        ctx: *mut c_void,
        err_buf: *mut c_char,
        err_buf_len: usize,
    ) -> *mut c_void;
    fn mac_screen_capture_set_bitrate(handle: *mut c_void, bitrate: u32);
    fn mac_screen_capture_keyframe(handle: *mut c_void);
    fn mac_screen_capture_stop(handle: *mut c_void);
}

/// What the capture hands over, from its own threads.
enum Event {
    Packet {
        time_us: u64,
        keyframe: bool,
        bytes: Vec<u8>,
    },
    /// The capture ended by itself, with the reason.
    Stopped(String),
}

unsafe extern "C" fn on_packet(ctx: *mut c_void, data: *const u8, len: usize, time_us: u64, keyframe: bool) {
    if ctx.is_null() || data.is_null() || len == 0 {
        return;
    }
    // SAFETY: `ctx` is the sender `Capture` keeps alive until the capture has
    // stopped, and `data` is `len` bytes for the length of this call.
    let (events, bytes) =
        unsafe { (&*ctx.cast::<mpsc::Sender<Event>>(), std::slice::from_raw_parts(data, len)) };
    let _ = events.send(Event::Packet { time_us, keyframe, bytes: bytes.to_vec() });
}

unsafe extern "C" fn on_stop(ctx: *mut c_void, code: i32, msg: *const c_char) {
    if ctx.is_null() {
        return;
    }
    // SAFETY: as in `on_packet`; `msg` is a C string for the length of this call, or null.
    let (events, reason) = unsafe {
        let reason =
            if msg.is_null() { String::new() } else { CStr::from_ptr(msg).to_string_lossy().into_owned() };
        (&*ctx.cast::<mpsc::Sender<Event>>(), reason)
    };
    let _ = events.send(Event::Stopped(format!("{reason} ({code})")));
}

/// A running capture; stops and frees it when dropped.
struct Capture {
    handle: *mut c_void,
    events: *mut mpsc::Sender<Event>,
}

impl Capture {
    fn start(
        width: u32,
        height: u32,
        fps: u32,
        bitrate: u32,
        events: mpsc::Sender<Event>,
    ) -> Result<Self, String> {
        let events = Box::into_raw(Box::new(events));
        let mut err = [0 as c_char; 256];
        // SAFETY: the callbacks match the C signatures, `events` outlives the
        // capture (freed in `drop`, after it stopped), and `err` is writable
        // for the length given.
        let handle = unsafe {
            mac_screen_capture_start(
                width,
                height,
                fps,
                bitrate,
                on_packet,
                on_stop,
                events.cast(),
                err.as_mut_ptr(),
                err.len(),
            )
        };
        if handle.is_null() {
            // SAFETY: no capture holds `events`; `err` is NUL-terminated by the callee.
            let message = unsafe {
                drop(Box::from_raw(events));
                CStr::from_ptr(err.as_ptr()).to_string_lossy().into_owned()
            };
            return Err(if message.is_empty() { "the screen capture didn't start".into() } else { message });
        }
        Ok(Self { handle, events })
    }

    fn set_bitrate(&self, bitrate: u32) {
        // SAFETY: `handle` is a live capture.
        unsafe { mac_screen_capture_set_bitrate(self.handle, bitrate) };
    }

    fn keyframe(&self) {
        // SAFETY: `handle` is a live capture.
        unsafe { mac_screen_capture_keyframe(self.handle) };
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        // SAFETY: `handle` is a live capture, stopped once; no callback runs
        // after the stop returns, so nothing uses `events` any more.
        unsafe {
            mac_screen_capture_stop(self.handle);
            drop(Box::from_raw(self.events));
        }
    }
}

struct ActiveSession {
    peer: DeviceId,
    stop: Arc<AtomicBool>,
    force_keyframe: Arc<AtomicBool>,
    video_ready: bool,
}

static ACTIVE: Mutex<Option<ActiveSession>> = Mutex::new(None);

fn active() -> std::sync::MutexGuard<'static, Option<ActiveSession>> {
    ACTIVE.lock().unwrap_or_else(|e| e.into_inner())
}

/// The lowest bitrate the stream backs off to on a slow link.
const MIN_BITRATE: u32 = 500_000;

/// What a sharing session sent in the last stats window.
#[derive(Default)]
struct Stats {
    frames: u64,
    keyframes: u64,
    bytes: u64,
    dropped: u64,
}

/// Returns the device currently viewing this Mac's screen, if any.
pub fn active_peer() -> Option<DeviceId> {
    active().as_ref().map(|s| s.peer)
}

fn remote_input_allowed(peer: DeviceId) -> bool {
    core_host::node()
        .and_then(|n| n.device_toggles(peer).ok())
        .is_some_and(|toggles| toggles.iter().any(|(k, v)| *k == "remote_input" && *v))
}

/// Whether this Mac's screen is currently being shared with a phone.
pub fn is_active() -> bool {
    active_peer().is_some()
}

/// Whether macOS lets this app see the screen (Screen & System Audio Recording).
pub fn is_capture_available() -> bool {
    mac_screen_capture_has_permission()
}

/// Has macOS ask the user to allow this app to record the screen. macOS shows
/// its prompt once, so this asks at most once in a run. The answer usually
/// counts from the next start of the app.
pub fn request_capture_access() {
    static ASKED: AtomicBool = AtomicBool::new(false);
    if !ASKED.swap(true, Ordering::SeqCst) {
        let _ = mac_screen_capture_request_permission();
    }
}

/// Play on phone isn't on the Mac yet, so no phone watches a player here.
#[allow(dead_code)]
pub fn is_watching() -> bool {
    false
}

#[allow(dead_code)]
pub fn stop_watching() {}

/// Starts or replaces the active Mac-to-phone screen stream for `peer`.
pub fn start(peer: DeviceId, options: MirrorStart) {
    // Only the whole screen: a Mac doesn't offer a player's window (`media.stream`).
    if options.watch.is_some() {
        return;
    }
    let stop = Arc::new(AtomicBool::new(false));
    let force_keyframe = Arc::new(AtomicBool::new(false));
    let previous = {
        let mut guard = active();
        if let Some(previous) = guard.as_ref() {
            previous.stop.store(true, Ordering::Release);
        }
        guard.replace(ActiveSession {
            peer,
            stop: Arc::clone(&stop),
            force_keyframe: Arc::clone(&force_keyframe),
            video_ready: false,
        })
    };
    if let Some(previous) = previous {
        win::input::release_held_buttons();
        crate::input_share::leave_remote();
        // A stop for this phone could arrive after the replacement started.
        if previous.peer != peer {
            notify_stopped(previous.peer);
        }
    }
    core_host::host().hub.changed(crate::state::Changes::REMOTE);
    core_host::refresh_capabilities();
    let stop_on_failure = Arc::clone(&stop);
    if let Err(e) = std::thread::Builder::new()
        .name("nectarlink-pc-mirror".into())
        .spawn(move || run_capture_loop(peer, options, stop, force_keyframe))
    {
        // Not a session that claims to share with nothing behind it.
        tracing::warn!(error = %e, "can't start sharing this Mac's screen");
        cleanup_session(&stop_on_failure);
    }
}

/// Stops Mac-to-phone mirroring if `peer` matches the active viewer.
pub fn stop_for(peer: &DeviceId) {
    let stopped = {
        let mut guard = active();
        if guard.as_ref().is_some_and(|s| &s.peer == peer)
            && let Some(s) = guard.take()
        {
            s.stop.store(true, Ordering::SeqCst);
            true
        } else {
            false
        }
    };
    if stopped {
        after_stop();
    }
}

/// Stops any active Mac-to-phone mirroring session.
pub fn stop_all() {
    let stopped = active().take().map(|s| {
        s.stop.store(true, Ordering::SeqCst);
        s.peer
    });
    if let Some(peer) = stopped {
        notify_stopped(peer);
        after_stop();
    }
}

fn after_stop() {
    win::input::release_held_buttons();
    crate::input_share::leave_remote();
    core_host::host().hub.changed(crate::state::Changes::REMOTE);
    core_host::refresh_capabilities();
}

fn notify_stopped(peer: DeviceId) {
    if let Some(node) = core_host::node() {
        node.set_pc_mirror_session_allowed(peer, false);
        core_host::spawn(async move {
            node.mirror_stop(peer, nectarlink_core::MIRROR_SCREEN).await;
        });
    }
}

/// Requests an immediate keyframe for `peer`.
pub fn request_keyframe(peer: &DeviceId) {
    if let Some(s) = active().as_ref()
        && &s.peer == peer
    {
        s.force_keyframe.store(true, Ordering::SeqCst);
    }
}

/// Injects touch, scroll, key, or text input from a phone viewing the screen.
pub fn handle_input(peer: &DeviceId, session: u32, input: MirrorInput) {
    if session != nectarlink_core::MIRROR_SCREEN {
        return;
    }
    if !active().as_ref().is_some_and(|s| s.peer == *peer && s.video_ready) {
        return;
    }
    if !remote_input_allowed(*peer) {
        return;
    }
    let _ = crate::input_share::enter_remote(*peer);
    match input {
        MirrorInput::Touch { action, x, y } => win::input::mirror_touch(action, x, y),
        MirrorInput::Scroll { x, y, dx, dy } => {
            win::input::move_absolute(x, y);
            win::input::scroll(dx, dy);
        }
        MirrorInput::Text { text } => win::input::type_text(&text),
        MirrorInput::Key { key } => {
            if let Some(key) = mac_key(&key) {
                win::input::press_key(key, &[]);
            }
        }
        MirrorInput::Gamepad { .. } => {}
    }
}

/// The phone's navigation and editing keys as the Mac's: Back is Escape,
/// Home is Spotlight, Recents is Mission Control. macOS has no key for
/// notifications.
fn mac_key(key: &str) -> Option<&'static str> {
    Some(match key {
        mirror_keys::BACK => "escape",
        mirror_keys::HOME => "win",
        mirror_keys::RECENTS => "task_view",
        mirror_keys::ENTER => "enter",
        mirror_keys::BACKSPACE => "backspace",
        mirror_keys::DELETE => "delete",
        mirror_keys::LEFT => "left",
        mirror_keys::RIGHT => "right",
        mirror_keys::UP => "up",
        mirror_keys::DOWN => "down",
        mirror_keys::TAB => "tab",
        _ => return None,
    })
}

pub fn on_event(event: &NodeEvent) {
    match event {
        NodeEvent::LinkChanged { device, link: nectarlink_core::LinkState::Offline { .. } }
        | NodeEvent::DeviceRemoved(device) => {
            stop_for(device);
        }
        NodeEvent::PcMirrorRequested { .. } => {
            core_host::host().hub.update(|s| s.apply(event));
            crate::bridge::app::request_activation();
        }
        _ => {}
    }
}

/// The Mac's speakers stay as they are while a phone views the screen.
pub fn set_mute_while_watched(_on: bool) {}

/// Computes target encoder dimensions (multiples of 16) fitting within `max_size`.
fn target_dimensions(src_w: u32, src_h: u32, max_size: u32) -> (u32, u32) {
    let max_edge = f64::from(max_size.clamp(320, 1920));
    let sw = f64::from(src_w.max(64));
    let sh = f64::from(src_h.max(64));
    let longest = sw.max(sh);
    let scale = if longest > max_edge { max_edge / longest } else { 1.0 };
    let w = (((sw * scale).round() as u32) / 16).max(4) * 16;
    let h = (((sh * scale).round() as u32) / 16).max(4) * 16;
    (w, h)
}

/// The bitrate after the link dropped a frame without saying how much it carries.
fn lower_after_drop(bitrate: u32) -> u32 {
    (bitrate / 4 * 3).max(MIN_BITRATE)
}

/// The bitrate for a link measured at `rate` bits a second: room for sound
/// and keyframes, and at most halved, so one bad moment on Wi-Fi doesn't
/// leave the picture blurry for a minute.
fn lower_for_link(bitrate: u32, rate: u64) -> u32 {
    let room = u32::try_from(rate / 10 * 7).unwrap_or(u32::MAX);
    room.max(bitrate / 2).max(MIN_BITRATE)
}

/// One step back up toward what the phone asked for.
fn raise(bitrate: u32, max_bitrate: u32) -> u32 {
    (bitrate / 4 * 5).min(max_bitrate)
}

fn run_capture_loop(
    peer: DeviceId,
    options: MirrorStart,
    stop: Arc<AtomicBool>,
    force_keyframe: Arc<AtomicBool>,
) {
    let Some(node) = core_host::node() else {
        cleanup_session(&stop);
        return;
    };
    let runtime = &core_host::host().runtime;
    let fps = options.fps.clamp(10, 60);
    let max_bitrate = options.bitrate.clamp(MIN_BITRATE, 20_000_000);
    let (mut screen_w, mut screen_h) = (0u32, 0u32);
    // SAFETY: both out-pointers are valid for the call.
    if !unsafe { mac_screen_capture_display_size(&mut screen_w, &mut screen_h) } {
        finish_failed_capture(peer, &stop, "this Mac has no screen to share");
        return;
    }
    let (width, height) = target_dimensions(screen_w, screen_h, options.max_size);

    let sender = match runtime.block_on(node.mirror_open(peer)) {
        Ok(sender) => sender,
        Err(error) => {
            tracing::warn!(peer = %peer.short(), %error, "couldn't open PC mirror stream to phone");
            cleanup_session(&stop);
            return;
        }
    };
    let (events_tx, events) = mpsc::channel();
    let mut bitrate = max_bitrate;
    let capture = match Capture::start(width, height, fps, bitrate, events_tx) {
        Ok(capture) => capture,
        Err(error) => {
            sender.close();
            finish_failed_capture(peer, &stop, &error);
            return;
        }
    };
    let config = MirrorConfig {
        codec: "h264".into(),
        width,
        height,
        session: nectarlink_core::MIRROR_SCREEN,
        display: None,
    };
    if matches!(sender.send(PacketKind::Config, 0, config.to_cbor()), MirrorSend::Closed) {
        drop(capture);
        sender.close();
        cleanup_session(&stop);
        return;
    }
    if let Some(active) = active().as_mut().filter(|s| Arc::ptr_eq(&s.stop, &stop)) {
        active.video_ready = true;
    }
    tracing::info!(peer = %peer.short(), width, height, fps, bitrate, "sharing this Mac's screen");

    let mut stats = Stats::default();
    let mut stats_since = Instant::now();
    let mut last_rate_change = Instant::now();
    let mut last_drop: Option<Instant> = None;
    let mut link_measured = false;
    let mut failed = None;
    while !stop.load(Ordering::Acquire) && !sender.is_closed() {
        if force_keyframe.swap(false, Ordering::SeqCst) {
            capture.keyframe();
        }
        match events.recv_timeout(Duration::from_millis(100)) {
            Ok(Event::Packet { time_us, keyframe, bytes }) => {
                let kind = if keyframe { PacketKind::Keyframe } else { PacketKind::Frame };
                let len = bytes.len() as u64;
                match sender.send(kind, time_us, bytes) {
                    MirrorSend::Queued => {
                        stats.frames += 1;
                        stats.bytes += len;
                        stats.keyframes += u64::from(keyframe);
                    }
                    MirrorSend::Dropped => stats.dropped += 1,
                    MirrorSend::NeedKeyframe => {
                        stats.dropped += 1;
                        last_drop = Some(Instant::now());
                        capture.keyframe();
                        // The link is slower than the stream: ask for less, at most every
                        // 2 s. A phone that reports what it gets lets this be measured instead.
                        if !link_measured && last_rate_change.elapsed() >= Duration::from_secs(2) {
                            let lower = lower_after_drop(bitrate);
                            if lower < bitrate {
                                capture.set_bitrate(lower);
                                bitrate = lower;
                                last_rate_change = Instant::now();
                            }
                        }
                    }
                    MirrorSend::Closed => break,
                }
            }
            Ok(Event::Stopped(reason)) => {
                failed = Some(reason);
                break;
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
        // Video got ahead of the link, which says how much it carries.
        if let Some(rate) = sender.link_rate() {
            link_measured = true;
            last_drop = Some(Instant::now());
            if last_rate_change.elapsed() >= Duration::from_secs(1) {
                let lower = lower_for_link(bitrate, rate);
                if lower < bitrate {
                    capture.set_bitrate(lower);
                    bitrate = lower;
                    last_rate_change = Instant::now();
                }
            }
        }
        // Clean for 10 s: step the bitrate back up toward what the phone asked for.
        let clean = last_drop.is_none_or(|t| t.elapsed() >= Duration::from_secs(10));
        if clean && bitrate < max_bitrate && last_rate_change.elapsed() >= Duration::from_secs(10) {
            bitrate = raise(bitrate, max_bitrate);
            capture.set_bitrate(bitrate);
            last_rate_change = Instant::now();
        }
        if stats_since.elapsed() >= Duration::from_secs(10) {
            let secs = stats_since.elapsed().as_secs_f64();
            tracing::info!(
                peer = %peer.short(),
                fps = format!("{:.1}", stats.frames as f64 / secs),
                kbps = (stats.bytes as f64 * 8.0 / secs / 1000.0) as u64,
                keyframes = stats.keyframes,
                dropped = stats.dropped,
                bitrate,
                "sharing this Mac's screen"
            );
            stats = Stats::default();
            stats_since = Instant::now();
        }
    }

    drop(capture);
    sender.close();
    match failed {
        Some(reason) => finish_failed_capture(peer, &stop, &reason),
        None => {
            tracing::info!(peer = %peer.short(), "stopped sharing this Mac's screen");
            cleanup_session(&stop);
        }
    }
}

/// Ends a session the capture couldn't carry, and tells the phone why its
/// picture stopped.
fn finish_failed_capture(peer: DeviceId, stop: &Arc<AtomicBool>, error: &str) {
    if cleanup_session(stop) && !stop.load(Ordering::Acquire) {
        tracing::warn!(peer = %peer.short(), error, "sharing this Mac's screen stopped");
        if let Some(node) = core_host::node() {
            core_host::spawn(async move {
                // A retry can take over while the old attempt closes.
                if active_peer() != Some(peer) {
                    let _ = node
                        .mirror_notice(
                            peer,
                            nectarlink_core::MIRROR_SCREEN,
                            nectarlink_core::MIRROR_NOTICE_PC_CAPTURE_FAILED,
                        )
                        .await;
                }
            });
        }
    }
}

fn cleanup_session(stop: &Arc<AtomicBool>) -> bool {
    let removed = {
        let mut guard = active();
        if guard.as_ref().is_some_and(|s| Arc::ptr_eq(&s.stop, stop)) {
            guard.take().is_some()
        } else {
            false
        }
    };
    if removed {
        after_stop();
    }
    removed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_picture_fits_what_the_phone_asked_for() {
        // A Retina MacBook's screen, for a phone that takes 1920 at most.
        assert_eq!(target_dimensions(2560, 1600, 1920), (1920, 1200));
        // Smaller than asked: as it is, on multiples of 16.
        assert_eq!(target_dimensions(1280, 720, 1920), (1280, 720));
        assert_eq!(target_dimensions(1512, 982, 1920), (1504, 976));
        // What a phone asks for stays within 320 to 1920.
        assert_eq!(target_dimensions(2560, 1600, 100), (320, 192));
        assert_eq!(target_dimensions(5120, 2880, 4000), (1920, 1072));
    }

    #[test]
    fn the_bitrate_follows_the_link() {
        assert_eq!(lower_after_drop(8_000_000), 6_000_000);
        assert_eq!(lower_after_drop(600_000), MIN_BITRATE);
        // 70% of what the link carries, but at most halved, and never under the floor.
        assert_eq!(lower_for_link(8_000_000, 6_000_000), 4_200_000);
        assert_eq!(lower_for_link(8_000_000, 1_000_000), 4_000_000);
        assert_eq!(lower_for_link(700_000, 100_000), MIN_BITRATE);
        assert_eq!(raise(4_000_000, 8_000_000), 5_000_000);
        assert_eq!(raise(7_000_000, 8_000_000), 8_000_000);
    }

    #[test]
    fn the_phones_keys_are_the_macs() {
        assert_eq!(mac_key(mirror_keys::BACK), Some("escape"));
        assert_eq!(mac_key(mirror_keys::RECENTS), Some("task_view"));
        assert_eq!(mac_key(mirror_keys::NOTIFICATIONS), None);
        assert_eq!(mac_key("no_such_key"), None);
    }
}
