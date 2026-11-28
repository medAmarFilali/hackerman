//! Playing and pausing other programs.
//!
//! Most players tell Windows what they're doing, and Windows lets other programs control them:
//! that's what the buttons in the volume flyout use, and it reaches the right app wherever it
//! is. Some don't, like the usual Stremio app. Those have to be sent the keys they'd get from
//! their own window having the focus, and the way that works depends on the player.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, Once, PoisonError, mpsc};
use std::time::Duration;

use hk_core::apps::{MediaCommand, MediaState};
use hk_core::input::{InputEvent, KeyCode};
use windows::Media::Control::{
    GlobalSystemMediaTransportControlsSession as MediaSession,
    GlobalSystemMediaTransportControlsSessionManager as SessionManager,
    GlobalSystemMediaTransportControlsSessionPlaybackStatus as PlaybackStatus,
};
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoIncrementMTAUsage, CoInitializeEx};
use windows::Win32::UI::Input::KeyboardAndMouse::{MAPVK_VK_TO_VSC, MapVirtualKeyW};
use windows::Win32::UI::WindowsAndMessaging::{
    GetForegroundWindow, PostMessageW, WM_APPCOMMAND, WM_KEYDOWN, WM_KEYUP,
};

use super::apps::{self, AppWindow};
use super::{inject, keymap};
use crate::Error;

/// How far back and forward to go in something with no previous or next, like a film.
const SEEK_TICKS: i64 = 10 * 10_000_000;

/// From Windows' headers. These go in the top half of what a window is sent.
const APPCOMMAND_MEDIA_NEXTTRACK: u32 = 11;
const APPCOMMAND_MEDIA_PREVIOUSTRACK: u32 = 12;
const APPCOMMAND_MEDIA_PLAY_PAUSE: u32 = 14;

/// How long reading what's open waits for Windows' media service. It has been seen taking
/// minutes to answer, and the list of apps shouldn't wait that long.
const MEDIA_ANSWERS_WITHIN: Duration = Duration::from_secs(2);

/// The way in to what Windows knows is playing, asked for once. Windows' media service grew
/// busier and slower, to more than a core and minutes an answer, while a new one was asked for
/// every 2 seconds.
static MANAGER: Mutex<Option<SessionManager>> = Mutex::new(None);

/// Set while Windows' media service hasn't answered what's playing yet, so that a stuck
/// service isn't asked again, on another thread, every 2 seconds.
static ASKING: AtomicBool = AtomicBool::new(false);

/// Whether the log has said the media service is slow, which is enough to say once.
static SAID_SLOW: AtomicBool = AtomicBool::new(false);

/// What Chromium-based apps take keys in, when it isn't their main window.
const WEB_CONTENT_WINDOW: &str = "Chrome_RenderWidgetHostHWND";

/// Players that get buttons even if they don't tell Windows anything, and what to call them.
/// Stremio has gone by different program names.
const KNOWN_PLAYERS: [(&str, &str); 4] = [
    ("spotify", "Spotify"),
    ("stremio", "Stremio"),
    ("stremio-shell-ng", "Stremio"),
    ("stremio-community-v5", "Stremio"),
];

pub(super) fn is_known_player(app: &str) -> bool {
    KNOWN_PLAYERS.iter().any(|(id, _)| *id == app)
}

pub(super) fn name_of_known_player(app: &str) -> Option<&'static str> {
    KNOWN_PLAYERS
        .iter()
        .find_map(|(id, name)| (*id == app).then_some(*name))
}

/// Whether an app is controlled with its own keyboard shortcuts.
fn uses_keys(app: &str) -> bool {
    app.starts_with("stremio")
}

/// The name for something playing with no window to go by. `source` is how it's known to
/// Windows, which is a long code for many Store apps, and a random-looking one for Firefox.
pub(super) fn name_of_player(app: &str, source: &str) -> String {
    if let Some(name) = name_of_known_player(app) {
        return name.to_string();
    }
    let looks_like_a_name = !source.contains(['!', '_'])
        && !source.is_empty()
        && !source.chars().all(|letter| letter.is_ascii_hexdigit());
    if looks_like_a_name {
        source.trim_end_matches(".exe").to_string()
    } else {
        "Media player".to_string()
    }
}

/// Something that can be played and paused, as Windows knows it.
pub(super) struct Session {
    /// The same as the app's id in the list of apps, where the two can be matched up.
    pub(super) app: String,
    pub(super) source: String,
    pub(super) state: MediaState,
}

/// Windows knows apps by a name that isn't their program's: "Spotify.exe" for one copy of
/// Spotify, and "SpotifyAB.SpotifyMusic_zpdnekdrzrea0!Spotify" for the one from the Store.
fn app_from_source(source: &str) -> String {
    let name = source
        .rsplit(['!', '\\'])
        .next()
        .unwrap_or(source)
        .to_lowercase();
    match name.strip_suffix(".exe") {
        Some(without) => without.to_string(),
        None => name,
    }
}

fn manager() -> windows::core::Result<SessionManager> {
    keep_apartment();
    // Windows' newer APIs need this on any thread using them. It's fine if it was done before.
    // SAFETY: nothing is passed. These threads have no other use for COM to clash with.
    let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    let mut kept = MANAGER.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(manager) = kept.as_ref() {
        return Ok(manager.clone());
    }
    let manager = SessionManager::RequestAsync()?.join()?;
    *kept = Some(manager.clone());
    Ok(manager)
}

/// Keeps COM's multithreaded apartment for as long as the program runs. The manager kept belongs
/// to it, and is used from threads that come and go: the apartment goes with the last of them,
/// which left the manager kept from 0.14.1 unusable, and the agent crashing.
fn keep_apartment() {
    static KEPT: Once = Once::new();
    KEPT.call_once(|| {
        // SAFETY: nothing is passed in. Its cookie is for giving the apartment up, which never
        // happens.
        if let Err(error) = unsafe { CoIncrementMTAUsage() } {
            tracing::warn!(%error, "can't keep COM going for the media service");
        }
    });
}

fn all_sessions() -> windows::core::Result<Vec<MediaSession>> {
    let sessions = manager()?.GetSessions();
    if sessions.is_err() {
        // The media service may have restarted, which ends the one kept. The next try asks
        // for a new one.
        *MANAGER.lock().unwrap_or_else(PoisonError::into_inner) = None;
    }
    Ok(sessions?.into_iter().collect())
}

/// What's playing or could be, as far as players tell Windows, if it says in time.
pub(super) fn sessions() -> Vec<Session> {
    answered_within(&ASKING, MEDIA_ANSWERS_WITHIN, || match all_sessions() {
        Ok(sessions) => sessions
            .iter()
            .filter_map(|session| describe(session).ok())
            .collect(),
        Err(error) => {
            tracing::debug!(%error, "can't ask Windows what's playing");
            Vec::new()
        }
    })
}

/// What `ask` answers on a thread of its own, or nothing if that takes longer than `within`.
/// While it still hasn't answered, it isn't asked again, so there's never more than one thread
/// waiting.
fn answered_within<T: Default + Send + 'static>(
    asking: &'static AtomicBool,
    within: Duration,
    ask: impl FnOnce() -> T + Send + 'static,
) -> T {
    if asking.swap(true, Ordering::SeqCst) {
        return T::default();
    }
    let (answer, answered) = mpsc::channel();
    let started = std::thread::Builder::new()
        .name("media-sessions".into())
        .spawn(move || {
            let _ = answer.send(ask());
            asking.store(false, Ordering::SeqCst);
        });
    if started.is_err() {
        asking.store(false, Ordering::SeqCst);
        return T::default();
    }
    answered.recv_timeout(within).unwrap_or_else(|_| {
        if !SAID_SLOW.swap(true, Ordering::Relaxed) {
            tracing::info!(
                "Windows' media service is slow to say what's playing, so it's left out"
            );
        }
        T::default()
    })
}

fn describe(session: &MediaSession) -> windows::core::Result<Session> {
    let source = session.SourceAppUserModelId()?.to_string();
    let info = session.GetPlaybackInfo()?;
    let controls = info.Controls()?;
    let seeks = controls.IsPlaybackPositionEnabled()?;
    Ok(Session {
        app: app_from_source(&source),
        source,
        state: MediaState {
            playing: Some(info.PlaybackStatus()? == PlaybackStatus::Playing),
            can_go_back: controls.IsPreviousEnabled()? || controls.IsRewindEnabled()? || seeks,
            can_go_forward: controls.IsNextEnabled()? || controls.IsFastForwardEnabled()? || seeks,
        },
    })
}

pub(super) fn command(app: &str, command: MediaCommand) -> Result<(), Error> {
    let failed = |error: windows::core::Error| Error::Media(error.message());
    if let Some(session) = session_of(app).map_err(failed)? {
        let accepted = send_to_session(&session, command).map_err(failed)?;
        return if accepted {
            Ok(())
        } else {
            Err(Error::Media(format!("{app} said no")))
        };
    }
    let Some(window) = apps::app_windows()
        .into_iter()
        .find(|window| window.app == app)
    else {
        return Err(Error::Media(format!("{app} isn't open")));
    };
    if uses_keys(app) {
        send_keys(&window, command)
    } else {
        send_app_command(&window, command)
    }
}

/// The session for an app. If it has several, the one playing is the one meant.
fn session_of(app: &str) -> windows::core::Result<Option<MediaSession>> {
    let sessions = all_sessions()?;
    let mine = sessions.into_iter().filter(|session| {
        session
            .SourceAppUserModelId()
            .is_ok_and(|source| app_from_source(&source.to_string()) == app)
    });
    let mut first = None;
    for session in mine {
        let playing = session
            .GetPlaybackInfo()
            .and_then(|info| info.PlaybackStatus())
            .is_ok_and(|status| status == PlaybackStatus::Playing);
        if playing {
            return Ok(Some(session));
        }
        first.get_or_insert(session);
    }
    Ok(first)
}

fn send_to_session(session: &MediaSession, command: MediaCommand) -> windows::core::Result<bool> {
    let controls = session.GetPlaybackInfo()?.Controls()?;
    match command {
        MediaCommand::PlayPause => session.TryTogglePlayPauseAsync()?.join(),
        MediaCommand::Forward if controls.IsNextEnabled()? => session.TrySkipNextAsync()?.join(),
        MediaCommand::Forward if controls.IsFastForwardEnabled()? => {
            session.TryFastForwardAsync()?.join()
        }
        MediaCommand::Forward => seek(session, SEEK_TICKS),
        MediaCommand::Back if controls.IsPreviousEnabled()? => {
            session.TrySkipPreviousAsync()?.join()
        }
        MediaCommand::Back if controls.IsRewindEnabled()? => session.TryRewindAsync()?.join(),
        MediaCommand::Back => seek(session, -SEEK_TICKS),
    }
}

fn seek(session: &MediaSession, by_ticks: i64) -> windows::core::Result<bool> {
    let position = session.GetTimelineProperties()?.Position()?.Duration;
    session
        .TryChangePlaybackPositionAsync(position.saturating_add(by_ticks).max(0))?
        .join()
}

/// What Windows sends a window for the media keys on a keyboard. The app decides what to do
/// with it, and doesn't say whether it did anything.
fn send_app_command(window: &AppWindow, command: MediaCommand) -> Result<(), Error> {
    let code = match command {
        MediaCommand::PlayPause => APPCOMMAND_MEDIA_PLAY_PAUSE,
        MediaCommand::Back => APPCOMMAND_MEDIA_PREVIOUSTRACK,
        MediaCommand::Forward => APPCOMMAND_MEDIA_NEXTTRACK,
    };
    // SAFETY: posting takes plain values, and doesn't wait for the app.
    unsafe {
        PostMessageW(
            Some(window.window),
            WM_APPCOMMAND,
            WPARAM(window.window.0 as usize),
            LPARAM(((code << 16) as usize) as isize),
        )
    }
    .map_err(|error| Error::Media(error.message()))
}

/// Stremio's own shortcuts, from its player. Space works on letting go of it, so it needs
/// both halves of a key press.
fn key_for(command: MediaCommand) -> KeyCode {
    match command {
        MediaCommand::PlayPause => KeyCode::Space,
        MediaCommand::Back => KeyCode::ArrowLeft,
        MediaCommand::Forward => KeyCode::ArrowRight,
    }
}

/// With the player in front, this is a real key press. Otherwise it goes to the player's own
/// window, so that nobody's typing lands in the wrong place, and nothing jumps to the front.
fn send_keys(window: &AppWindow, command: MediaCommand) -> Result<(), Error> {
    let code = key_for(command);
    // SAFETY: only reads which window is in front.
    if unsafe { GetForegroundWindow() } == window.window {
        for pressed in [true, false] {
            inject::inject(&InputEvent::Key { code, pressed });
        }
        return Ok(());
    }
    let Some(stroke) = keymap::to_windows(code) else {
        return Err(Error::Media(format!("{code} can't be sent")));
    };
    let target = web_content_of(window.window).unwrap_or(window.window);
    // These keys all have a known virtual key, which is what makes them work without a layout.
    let vk = u32::from(virtual_key(code));
    // SAFETY: looks up a number.
    let scan = unsafe { MapVirtualKeyW(vk, MAPVK_VK_TO_VSC) };
    let extended = stroke.extended;
    for (message, lparam) in [
        (WM_KEYDOWN, key_lparam(scan, extended, false)),
        (WM_KEYUP, key_lparam(scan, extended, true)),
    ] {
        // SAFETY: posting takes plain values, and doesn't wait for the app.
        unsafe { PostMessageW(Some(target), message, WPARAM(vk as usize), LPARAM(lparam)) }
            .map_err(|error| Error::Media(error.message()))?;
    }
    Ok(())
}

fn virtual_key(code: KeyCode) -> u16 {
    match code {
        KeyCode::Space => 0x20,
        KeyCode::ArrowLeft => 0x25,
        KeyCode::ArrowRight => 0x27,
        _ => 0,
    }
}

/// What a window is told about a key, packed into one number the way Windows does it.
fn key_lparam(scan: u32, extended: bool, releasing: bool) -> isize {
    let mut value = 1 | (scan << 16);
    if extended {
        value |= 1 << 24;
    }
    if releasing {
        value |= (1 << 30) | (1 << 31);
    }
    value as i32 as isize
}

fn web_content_of(window: HWND) -> Option<HWND> {
    apps::child_windows(window)
        .into_iter()
        .find(|&child| apps::class_of(child) == WEB_CONTENT_WINDOW)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What keeping the apartment is for. Run alone, it fails without it. With another test using
    /// COM at the same time, it would pass either way.
    #[test]
    fn the_apartment_outlives_the_threads_that_use_it() {
        use windows::Win32::System::Com::{APTTYPE, APTTYPEQUALIFIER, CoGetApartmentType};
        keep_apartment();
        std::thread::spawn(|| {
            // SAFETY: nothing is passed.
            let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        })
        .join()
        .unwrap();
        let (mut kind, mut qualifier) = (APTTYPE::default(), APTTYPEQUALIFIER::default());
        // This thread never set COM up, so it only gets an apartment if the one kept is there.
        // SAFETY: two plain values for Windows to fill in.
        assert!(unsafe { CoGetApartmentType(&raw mut kind, &raw mut qualifier) }.is_ok());
    }

    /// Asks the real media service what's playing 100 times, as 200 seconds of reading what's
    /// open would, and checks that nothing piles up. It only runs on demand:
    /// `cargo test -p hk-platform asking_what_is_playing -- --ignored --nocapture`
    #[test]
    #[ignore = "asks Windows' media service 100 times"]
    fn asking_what_is_playing_over_and_over_piles_nothing_up() {
        use std::time::Instant;
        use windows::Win32::Foundation::CloseHandle;
        use windows::Win32::System::Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
        };
        use windows::Win32::System::Threading::{
            GetCurrentProcess, GetCurrentProcessId, GetProcessHandleCount,
        };

        /// This process's threads and handles.
        fn counts() -> (u32, u32) {
            // SAFETY: only reads, into a snapshot this closes.
            unsafe {
                let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0).unwrap();
                let mut entry = THREADENTRY32 {
                    dwSize: size_of::<THREADENTRY32>() as u32,
                    ..Default::default()
                };
                let mut threads = 0;
                let mut more = Thread32First(snapshot, &mut entry).is_ok();
                while more {
                    threads += u32::from(entry.th32OwnerProcessID == GetCurrentProcessId());
                    more = Thread32Next(snapshot, &mut entry).is_ok();
                }
                let _ = CloseHandle(snapshot);
                let mut handles = 0;
                let _ = GetProcessHandleCount(GetCurrentProcess(), &mut handles);
                (threads, handles)
            }
        }

        let _ = sessions();
        let (threads, handles) = counts();
        let started = Instant::now();
        let mut slowest = Duration::ZERO;
        for _ in 0..100 {
            let asked = Instant::now();
            let _ = sessions();
            slowest = slowest.max(asked.elapsed());
        }
        let took = started.elapsed();
        let after = counts();
        println!(
            "threads {threads} -> {}, handles {handles} -> {}, 100 asks in {took:?}, slowest {slowest:?}",
            after.0, after.1
        );
        assert!(slowest <= MEDIA_ANSWERS_WITHIN + Duration::from_millis(500));
        assert!(after.0 <= threads + 2, "threads piled up");
        assert!(after.1 <= handles + 100, "handles piled up");
    }

    #[test]
    fn a_slow_answer_is_left_out_and_not_asked_for_again_until_it_comes() {
        static ASKING: AtomicBool = AtomicBool::new(false);
        let within = Duration::from_millis(50);
        let (release, released) = mpsc::channel::<()>();
        let stuck = move || {
            let _ = released.recv();
            1
        };
        assert_eq!(answered_within(&ASKING, within, stuck), 0, "left out");
        assert_eq!(
            answered_within(&ASKING, within, || 2),
            0,
            "not asked again while the first hasn't answered"
        );

        release.send(()).unwrap();
        let mut answer = 0;
        for _ in 0..100 {
            answer = answered_within(&ASKING, within, || 3);
            if answer == 3 {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(answer, 3, "asked again once it answered");
    }

    /// Pauses and restarts a real player, so it only runs on demand, with something playing
    /// that's fine to interrupt, and nothing else playing under that app's name:
    /// `HK_TEST_MEDIA_APP=msedge cargo test -p hk-platform a_real_player -- --ignored --nocapture`
    #[test]
    #[ignore = "controls whatever is playing"]
    fn a_real_player_can_be_paused_and_started_again() {
        let app = std::env::var("HK_TEST_MEDIA_APP").expect("which app to try it on");
        let state = || {
            sessions()
                .into_iter()
                .find(|session| session.app == app)
                .map(|session| session.state)
        };
        let wait_until = |wanted: bool| {
            for _ in 0..100 {
                if state().is_some_and(|state| state.playing == Some(wanted)) {
                    return true;
                }
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            false
        };

        assert!(wait_until(true), "{app} isn't playing: {:?}", state());
        println!("playing: {:?}", state());
        command(&app, MediaCommand::PlayPause).unwrap();
        assert!(wait_until(false), "it should have paused: {:?}", state());
        println!("paused: {:?}", state());
        command(&app, MediaCommand::PlayPause).unwrap();
        assert!(wait_until(true), "it should have started: {:?}", state());
        println!("playing again: {:?}", state());

        for (name, skip) in [
            ("back", MediaCommand::Back),
            ("forward", MediaCommand::Forward),
        ] {
            println!("{name}: {:?}", command(&app, skip));
        }
    }

    #[test]
    fn apps_are_matched_however_windows_knows_them() {
        for (source, app) in [
            ("Spotify.exe", "spotify"),
            ("SpotifyAB.SpotifyMusic_zpdnekdrzrea0!Spotify", "spotify"),
            ("MSEdge", "msedge"),
            ("Chrome", "chrome"),
            ("vlc.EXE", "vlc"),
            (
                r"{1AC14E77-02E7}\WindowsPowerShell\v1.0\powershell.exe",
                "powershell",
            ),
        ] {
            assert_eq!(app_from_source(source), app, "{source}");
        }
    }

    #[test]
    fn a_player_with_no_window_gets_a_sensible_name() {
        assert_eq!(name_of_player("spotify", "Spotify.exe"), "Spotify");
        assert_eq!(name_of_player("vlc", "vlc.exe"), "vlc");
        assert_eq!(name_of_player("chrome", "Chrome"), "Chrome");
        assert_eq!(
            name_of_player("x", "Microsoft.ZuneMusic_8wekyb3d8bbwe!Microsoft.ZuneMusic"),
            "Media player"
        );
        assert_eq!(name_of_player("x", "308046B0AF4A39CB"), "Media player");
        assert_eq!(name_of_player("x", ""), "Media player");
    }

    #[test]
    fn only_stremio_gets_keys_sent() {
        assert!(uses_keys("stremio"));
        assert!(uses_keys("stremio-shell-ng"));
        assert!(!uses_keys("spotify"));
    }

    #[test]
    fn known_players_have_their_proper_names() {
        assert!(is_known_player("spotify"));
        assert_eq!(name_of_known_player("stremio-shell-ng"), Some("Stremio"));
        assert!(!is_known_player("notepad"));
    }

    /// Every key sent this way must have a virtual key, or it silently does nothing.
    #[test]
    fn each_command_has_a_key_that_can_be_sent() {
        for command in [
            MediaCommand::PlayPause,
            MediaCommand::Back,
            MediaCommand::Forward,
        ] {
            let code = key_for(command);
            assert_ne!(virtual_key(code), 0, "{code}");
            assert!(keymap::to_windows(code).is_some(), "{code}");
        }
    }

    #[test]
    fn a_key_is_described_to_a_window_the_way_windows_does_it() {
        // One press of Space, which has scan code 0x39.
        assert_eq!(key_lparam(0x39, false, false), 0x0039_0001);
        // Letting go sets the top two bits.
        assert_eq!(key_lparam(0x39, false, true) as u32, 0xC039_0001);
        // The arrow keys are in the extended part of the keyboard.
        assert_eq!(key_lparam(0x4B, true, false), 0x014B_0001);
    }
}
