// SPDX-License-Identifier: GPL-3.0-or-later
//! What plays on this Mac, for phones and this app's own Now playing.
//!
//! macOS keeps its Now Playing interface (MediaRemote) to its own apps, so this
//! reads and controls it through `media-control`
//! (<https://github.com/ungive/media-control>), a command-line tool the user
//! installs (`brew install media-control`). It streams what plays as JSON
//! lines and takes play, pause, next, previous and seek. Without the tool a
//! Mac offers no `media.control`.
//!
//! macOS has one Now Playing app at a time, so there is one player at most.

use std::{
    collections::HashMap,
    io::{BufRead, BufReader},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use nectarlink_core::{MediaAction, MediaError, MediaPlayer};
use serde_json::{Map, Value};

/// Where `media-control` is, looked for once: Homebrew's folders, then `PATH`.
fn tool() -> Option<&'static Path> {
    static TOOL: OnceLock<Option<PathBuf>> = OnceLock::new();
    TOOL.get_or_init(|| {
        let known = ["/opt/homebrew/bin", "/usr/local/bin"].map(PathBuf::from);
        let on_path =
            std::env::var_os("PATH").map(|p| std::env::split_paths(&p).collect()).unwrap_or_default();
        known
            .into_iter()
            .chain::<Vec<PathBuf>>(on_path)
            .map(|dir| dir.join("media-control"))
            .find(|p| p.is_file())
    })
    .as_deref()
}

/// Whether this Mac can tell phones what plays on it and take their commands.
pub fn is_available() -> bool {
    tool().is_some()
}

/// The player now, as commands need it.
struct Now {
    id: String,
    playing: bool,
}

static NOW: Mutex<Option<Now>> = Mutex::new(None);
/// A call paused the player, so the end of the call starts it again.
static PAUSED_FOR_CALL: AtomicBool = AtomicBool::new(false);

fn now() -> std::sync::MutexGuard<'static, Option<Now>> {
    NOW.lock().unwrap_or_else(|e| e.into_inner())
}

/// Reports this Mac's player to `on_change` whenever it changes, from a
/// thread of its own. Does nothing without `media-control`.
pub fn start(on_change: impl Fn(Vec<MediaPlayer>) + Send + Sync + 'static) {
    let Some(tool) = tool() else { return };
    let _ =
        std::thread::Builder::new().name("mac-media-sessions".into()).spawn(move || watch(tool, on_change));
}

fn watch(tool: &Path, on_change: impl Fn(Vec<MediaPlayer>)) {
    let mut names: HashMap<String, String> = HashMap::new();
    let mut art = ArtCache::default();
    loop {
        // Changes only after the first line, so artwork comes once a track.
        let child = Command::new(tool)
            .args(["stream", "--micros", "--debounce=200"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn();
        match child {
            Ok(mut child) => {
                let mut state = Map::new();
                if let Some(out) = child.stdout.take() {
                    for line in BufReader::new(out).lines() {
                        let Ok(line) = line else { break };
                        let Ok(update) = serde_json::from_str::<Value>(&line) else { continue };
                        if !apply(&mut state, &update) {
                            continue;
                        }
                        let player = player(&state, epoch_micros(), &mut art, |id| {
                            names.entry(id.to_owned()).or_insert_with(|| app_name(id)).clone()
                        });
                        *now() = player.as_ref().map(|p| Now { id: p.id.clone(), playing: p.playing });
                        on_change(player.into_iter().collect());
                    }
                }
                let _ = child.kill();
                let _ = child.wait();
            }
            Err(error) => tracing::warn!(%error, "media-control didn't start"),
        }
        // It ended (an update of the tool, or macOS turned it away): nothing
        // plays as far as phones can tell, until it's back.
        *now() = None;
        on_change(Vec::new());
        std::thread::sleep(Duration::from_secs(5));
    }
}

fn epoch_micros() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_micros()).unwrap_or(u64::MAX))
}

/// Takes one line of the stream into `state`: all of it, or only what
/// changed (a `null` takes a value away). False for a line that says nothing.
fn apply(state: &mut Map<String, Value>, update: &Value) -> bool {
    if update.get("type").and_then(Value::as_str) != Some("data") {
        return false;
    }
    let Some(payload) = update.get("payload").and_then(Value::as_object) else { return false };
    if !update.get("diff").and_then(Value::as_bool).unwrap_or(false) {
        state.clear();
    }
    for (key, value) in payload {
        if value.is_null() {
            state.remove(key);
        } else {
            state.insert(key.clone(), value.clone());
        }
    }
    true
}

/// The player `state` describes, with its position as of `now_micros` (it
/// moves on while it plays). None when nothing plays.
fn player(
    state: &Map<String, Value>,
    now_micros: u64,
    art: &mut ArtCache,
    mut app_name: impl FnMut(&str) -> String,
) -> Option<MediaPlayer> {
    let text = |key: &str| state.get(key).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());
    let number = |key: &str| state.get(key).and_then(Value::as_f64).filter(|n| n.is_finite());
    // A browser plays through a helper; the app the user knows is its parent.
    let id = text("parentApplicationBundleIdentifier").or_else(|| text("bundleIdentifier"))?;
    let playing = state.get("playing").and_then(Value::as_bool).unwrap_or(false);
    let duration = number("durationMicros").filter(|d| *d > 0.0).map(|d| (d / 1000.0) as u64);
    let position = number("elapsedTimeMicros").filter(|p| *p >= 0.0).map(|at| {
        let since = number("timestampEpochMicros").filter(|_| playing).map_or(0.0, |stamp| {
            (now_micros as f64 - stamp).max(0.0) * number("playbackRate").unwrap_or(1.0)
        });
        let position = ((at + since) / 1000.0) as u64;
        duration.map_or(position, |d| position.min(d))
    });
    let mut actions = vec![MediaAction::Play, MediaAction::Pause, MediaAction::Next, MediaAction::Previous];
    if duration.is_some() {
        actions.push(MediaAction::Seek);
    }
    let picture = text("artworkData")
        .filter(|_| matches!(text("artworkMimeType"), Some("image/jpeg" | "image/png")))
        .and_then(|encoded| art.resolve(encoded));
    let (art_key, art) = picture.unzip();
    Some(MediaPlayer {
        id: id.to_owned(),
        app: app_name(id),
        title: text("title").map(str::to_owned),
        artist: text("artist").map(str::to_owned),
        album: text("album").map(str::to_owned),
        playing,
        duration,
        position,
        actions: actions.into_iter().map(|a| a.as_str().to_owned()).collect(),
        art_key,
        art,
    })
}

/// The last artwork decoded: the stream repeats a picture only when it
/// changes, but every report to phones carries it.
#[derive(Default)]
struct ArtCache {
    last: Option<(String, Vec<u8>)>,
}

impl ArtCache {
    /// The key and bytes of the Base64 picture `encoded`.
    fn resolve(&mut self, encoded: &str) -> Option<(String, Vec<u8>)> {
        let key = format!("{:016x}", fnv1a(encoded.as_bytes()));
        if self.last.as_ref().is_none_or(|(last, _)| *last != key) {
            self.last = Some((key, decode_base64(encoded)?));
        }
        self.last.clone()
    }
}

fn fnv1a(bytes: &[u8]) -> u64 {
    bytes
        .iter()
        .fold(0xcbf2_9ce4_8422_2325, |hash, b| (hash ^ u64::from(*b)).wrapping_mul(0x0000_0100_0000_01b3))
}

/// Standard Base64 (with or without padding; line breaks are skipped).
fn decode_base64(text: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(text.len() / 4 * 3);
    let (mut bits, mut count) = (0u32, 0u8);
    for byte in text.bytes() {
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' | b'\n' | b'\r' => continue,
            _ => return None,
        };
        bits = (bits << 6) | u32::from(value);
        count += 1;
        if count == 4 {
            out.extend_from_slice(&bits.to_be_bytes()[1..]);
            (bits, count) = (0, 0);
        }
    }
    match count {
        0 => {}
        2 => out.push((bits >> 4) as u8),
        3 => out.extend_from_slice(&[(bits >> 10) as u8, (bits >> 2) as u8]),
        _ => return None,
    }
    Some(out)
}

/// The name of the running app with bundle identifier `id`, as macOS shows
/// it; the identifier's last part when it can't be asked.
fn app_name(id: &str) -> String {
    Command::new("/usr/bin/lsappinfo")
        .args(["info", "-only", "name", "-app", id])
        .output()
        .ok()
        .filter(|out| out.status.success())
        .and_then(|out| display_name(&String::from_utf8_lossy(&out.stdout)).map(str::to_owned))
        .unwrap_or_else(|| id.rsplit('.').next().unwrap_or(id).to_owned())
}

/// The name in `lsappinfo`'s `"LSDisplayName"="Music"`.
fn display_name(info: &str) -> Option<&str> {
    let value = info.trim().split_once('=')?.1.trim().trim_matches('"');
    (!value.is_empty() && value != "[ NULL ]").then_some(value)
}

/// What `media-control` is told for `action` (a seek goes to `position`, in
/// milliseconds).
fn command_args(action: MediaAction, position: Option<u64>) -> Option<Vec<String>> {
    Some(match action {
        MediaAction::Play => vec!["play".into()],
        MediaAction::Pause => vec!["pause".into()],
        MediaAction::Next => vec!["next-track".into()],
        MediaAction::Previous => vec!["previous-track".into()],
        MediaAction::Seek => vec!["seek".into(), format!("{:.3}", position? as f64 / 1000.0)],
    })
}

fn run(tool: &Path, args: &[String]) -> Result<(), MediaError> {
    let status = Command::new(tool)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|e| MediaError::Failed(e.to_string()))?;
    if status.success() {
        Ok(())
    } else {
        Err(MediaError::Failed(format!("media-control ended with {status}")))
    }
}

/// Runs a phone's command on this Mac's player.
pub fn command(player: &str, action: MediaAction, pos: Option<u64>) -> Result<(), MediaError> {
    let tool = tool().ok_or(MediaError::Unsupported)?;
    // macOS only takes commands for the app that plays now.
    if !now().as_ref().is_some_and(|now| now.id == player) {
        return Err(MediaError::NotFound);
    }
    let args = command_args(action, pos).ok_or(MediaError::Unsupported)?;
    run(tool, &args)
}

/// Presses a keyboard's media key (`play_pause`, `next_track`, `prev_track`),
/// as a Deck tile does. False when `key` isn't one, or the tool isn't there.
pub fn press_media_key(key: &str) -> bool {
    let Some(command) = media_key_command(key) else { return false };
    let Some(tool) = tool() else { return false };
    let _ = std::thread::Builder::new().name("deck-media-key".into()).spawn(move || {
        let _ = run(tool, &[command.into()]);
    });
    true
}

fn media_key_command(key: &str) -> Option<&'static str> {
    Some(match key {
        "play_pause" => "toggle-play-pause",
        "next_track" => "next-track",
        "prev_track" => "previous-track",
        _ => return None,
    })
}

/// Pauses what plays while a call is on, to start it again after.
pub fn pause_for_call() {
    let Some(tool) = tool() else { return };
    if !now().as_ref().is_some_and(|now| now.playing) {
        return;
    }
    let _ = std::thread::Builder::new().name("call-media-pause".into()).spawn(move || {
        if run(tool, &["pause".into()]).is_ok() {
            PAUSED_FOR_CALL.store(true, Ordering::SeqCst);
        }
    });
}

/// Starts what [`pause_for_call`] paused again.
pub fn resume_after_call() {
    let Some(tool) = tool() else { return };
    if PAUSED_FOR_CALL.swap(false, Ordering::SeqCst) {
        let _ = std::thread::Builder::new().name("call-media-resume".into()).spawn(move || {
            let _ = run(tool, &["play".into()]);
        });
    }
}

pub const CAN_OPEN_APP: bool = true;

/// Brings the app that plays to the front.
pub fn open_app(player: &str, _title: &str) -> bool {
    Command::new("/usr/bin/open")
        .args(["-b", player])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

/// macOS doesn't say whether a player shows video.
#[allow(dead_code)]
pub fn says_video(_id: &str) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn state(value: Value) -> Map<String, Value> {
        value.as_object().cloned().unwrap_or_default()
    }

    fn name(id: &str) -> String {
        format!("app of {id}")
    }

    #[test]
    fn the_stream_is_taken_whole_or_as_what_changed() {
        let mut now = Map::new();
        assert!(apply(
            &mut now,
            &json!({"type": "data", "diff": false, "payload": {"title": "A", "playing": true}})
        ));
        assert_eq!(now, state(json!({"title": "A", "playing": true})));
        // A change keeps the rest; a null takes a value away.
        assert!(apply(
            &mut now,
            &json!({"type": "data", "diff": true, "payload": {"playing": false, "title": null}})
        ));
        assert_eq!(now, state(json!({"playing": false})));
        // A whole line replaces everything; an empty one means nothing plays.
        assert!(apply(&mut now, &json!({"type": "data", "diff": false, "payload": {}})));
        assert!(now.is_empty());
        // Anything else says nothing.
        assert!(!apply(&mut now, &json!({"type": "error", "payload": {"title": "B"}})));
        assert!(!apply(&mut now, &json!({"type": "data"})));
        assert!(now.is_empty());
    }

    #[test]
    fn a_player_is_what_the_mac_says_plays() {
        let playing = state(json!({
            "bundleIdentifier": "com.apple.Music",
            "title": " Song ",
            "artist": "Singer",
            "playing": true,
            "durationMicros": 200_000_000u64,
            "elapsedTimeMicros": 10_000_000u64,
            "timestampEpochMicros": 1_000_000_000u64,
        }));
        // Five seconds after the Mac measured it, a playing track is five seconds on.
        let p = player(&playing, 1_005_000_000, &mut ArtCache::default(), name).expect("a player");
        assert_eq!((p.id.as_str(), p.app.as_str()), ("com.apple.Music", "app of com.apple.Music"));
        assert_eq!((p.title.as_deref(), p.artist.as_deref(), p.album), (Some("Song"), Some("Singer"), None));
        assert_eq!((p.playing, p.duration, p.position), (true, Some(200_000), Some(15_000)));
        assert_eq!(p.actions, ["play", "pause", "next", "previous", "seek"]);
        assert_eq!((p.art_key, p.art), (None, None));

        // Paused, it stays where it was; it never goes past its end.
        let mut paused = playing.clone();
        paused.insert("playing".into(), json!(false));
        let p = player(&paused, 1_005_000_000, &mut ArtCache::default(), name).expect("a player");
        assert_eq!((p.playing, p.position), (false, Some(10_000)));
        let p = player(&playing, 9_000_000_000, &mut ArtCache::default(), name).expect("a player");
        assert_eq!(p.position, Some(200_000));
    }

    #[test]
    fn a_player_without_a_length_cant_seek_and_nothing_is_no_player() {
        let live = state(json!({"bundleIdentifier": "com.example.radio", "title": "Live", "playing": true}));
        let p = player(&live, 0, &mut ArtCache::default(), name).expect("a player");
        assert_eq!((p.duration, p.position), (None, None));
        assert_eq!(p.actions, ["play", "pause", "next", "previous"]);
        assert!(player(&Map::new(), 0, &mut ArtCache::default(), name).is_none());
        // A browser's helper plays for the browser.
        let web = state(json!({
            "bundleIdentifier": "com.apple.WebKit.GPU",
            "parentApplicationBundleIdentifier": "com.apple.Safari",
        }));
        assert_eq!(player(&web, 0, &mut ArtCache::default(), name).expect("a player").id, "com.apple.Safari");
    }

    #[test]
    fn artwork_is_decoded_once_and_keyed_by_what_it_is() {
        let with_art = |data: &str, mime: &str| {
            state(json!({"bundleIdentifier": "a.b", "artworkData": data, "artworkMimeType": mime}))
        };
        let mut art = ArtCache::default();
        let first = player(&with_art("aGVsbG8=", "image/jpeg"), 0, &mut art, name).expect("a player");
        assert_eq!(first.art.as_deref(), Some(&b"hello"[..]));
        let again = player(&with_art("aGVsbG8=", "image/jpeg"), 0, &mut art, name).expect("a player");
        assert_eq!((again.art_key.clone(), again.art), (first.art_key.clone(), first.art));
        let other = player(&with_art("d29ybGQ=", "image/png"), 0, &mut art, name).expect("a player");
        assert_ne!(other.art_key, first.art_key);
        assert_eq!(other.art.as_deref(), Some(&b"world"[..]));
        // A kind of picture phones don't take, or one that isn't Base64, is left out.
        let tiff = player(&with_art("aGVsbG8=", "image/tiff"), 0, &mut art, name).expect("a player");
        assert_eq!((tiff.art_key, tiff.art), (None, None));
        let broken = player(&with_art("not base64!", "image/png"), 0, &mut art, name).expect("a player");
        assert_eq!(broken.art, None);
    }

    #[test]
    fn base64_decodes_with_and_without_padding() {
        assert_eq!(decode_base64("").as_deref(), Some(&b""[..]));
        assert_eq!(decode_base64("Zg==").as_deref(), Some(&b"f"[..]));
        assert_eq!(decode_base64("Zm8=").as_deref(), Some(&b"fo"[..]));
        assert_eq!(decode_base64("Zm9v").as_deref(), Some(&b"foo"[..]));
        assert_eq!(decode_base64("Zm9vYg").as_deref(), Some(&b"foob"[..]));
        assert_eq!(decode_base64("Zm9v\nYmFy").as_deref(), Some(&b"foobar"[..]));
        assert_eq!(decode_base64("+/8=").as_deref(), Some(&[0xfb, 0xff][..]));
        assert_eq!(decode_base64("Z"), None);
        assert_eq!(decode_base64("Zm9v*"), None);
    }

    #[test]
    fn commands_are_the_tools_own_words() {
        assert_eq!(command_args(MediaAction::Play, None), Some(vec!["play".to_owned()]));
        assert_eq!(command_args(MediaAction::Next, None), Some(vec!["next-track".to_owned()]));
        assert_eq!(command_args(MediaAction::Previous, None), Some(vec!["previous-track".to_owned()]));
        // A seek is in seconds, and needs somewhere to go.
        assert_eq!(
            command_args(MediaAction::Seek, Some(22_400)),
            Some(vec!["seek".to_owned(), "22.400".to_owned()])
        );
        assert_eq!(command_args(MediaAction::Seek, None), None);
    }

    #[test]
    fn a_media_key_is_one_of_the_tools_commands() {
        assert_eq!(media_key_command("play_pause"), Some("toggle-play-pause"));
        assert_eq!(media_key_command("next_track"), Some("next-track"));
        assert_eq!(media_key_command("prev_track"), Some("previous-track"));
        assert_eq!(media_key_command("enter"), None);
    }

    #[test]
    fn an_apps_name_is_read_from_lsappinfo() {
        assert_eq!(display_name("\"LSDisplayName\"=\"Music\"\n"), Some("Music"));
        assert_eq!(display_name("\"LSDisplayName\"=[ NULL ]"), None);
        assert_eq!(display_name(""), None);
    }
}
