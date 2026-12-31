//! VLC 3 can play audio without publishing a Windows media session.
use super::{MediaMetadataSnapshot, MediaPlaybackState, MediaSourceFilter, MediaTransportCommand};
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetClassNameW, GetWindowTextW, GetWindowThreadProcessId, PostMessageW, WM_COMMAND,
    WM_KEYDOWN, WM_KEYUP,
};
use windows::core::BOOL;

pub(super) fn should_probe(filter: MediaSourceFilter, snap: &MediaMetadataSnapshot) -> bool {
    filter == MediaSourceFilter::All && snap.state != MediaPlaybackState::Playing
}

fn title(caption: &str) -> Option<&str> {
    let (track, suffix) = caption.rsplit_once(" - ")?;
    let track = track.trim();
    (!track.is_empty() && suffix.split_whitespace().any(|s| s == "VLC")).then_some(track)
}

/// A previously observed VLC player. The window can disappear between polls.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Target {
    hwnd: HWND,
    pid: u32,
}

fn owner(hwnd: HWND) -> u32 {
    let mut pid = 0;
    // SAFETY: pid is writable for the duration of the call.
    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    pid
}

// VLC 3's MainInterfaceWin32 handles thumbnail toolbar clicks without writing
// through Qt's result pointer. A posted WM_APPCOMMAND can reach the same filter
// with a null result pointer, which VLC 3.0.23 dereferences before dispatch.
fn toolbar_click(cmd: MediaTransportCommand) -> Option<WPARAM> {
    const THBN_CLICKED: usize = 0x1800;
    let button_id = match cmd {
        MediaTransportCommand::Previous => 0,
        MediaTransportCommand::PlayPause => 1,
        MediaTransportCommand::Next => 2,
        _ => return None,
    };
    Some(WPARAM((THBN_CLICKED << 16) | button_id))
}

// VLC 3 exposes no thumbnail buttons for playlist modes. Its Qt main window
// handles these default local shortcuts. Do not send global keyboard input.
fn playlist_key(cmd: MediaTransportCommand) -> Option<(WPARAM, isize)> {
    let (key, scan) = match cmd {
        MediaTransportCommand::ToggleShuffle => (b'R', 0x13),
        MediaTransportCommand::CycleVlcRepeat => (b'L', 0x26),
        _ => return None,
    };
    Some((WPARAM(usize::from(key)), (scan << 16) | 1))
}

impl Target {
    pub(super) fn send(self, cmd: MediaTransportCommand) {
        if self.pid == 0 || owner(self.hwnd) != self.pid {
            return;
        }
        if let Some(click) = toolbar_click(cmd) {
            // SAFETY: a verified VLC window and value-only message parameters.
            let _ = unsafe { PostMessageW(Some(self.hwnd), WM_COMMAND, click, LPARAM(0)) };
        } else if let Some((key, down)) = playlist_key(cmd) {
            // The release sets the previous-state and transition bits in the low DWORD.
            let up = down | (3 << 30);
            // SAFETY: both messages target only the detected VLC window. They contain
            // integer key data, without pointers or borrowed storage.
            unsafe {
                if PostMessageW(Some(self.hwnd), WM_KEYDOWN, key, LPARAM(down)).is_ok() {
                    let _ = PostMessageW(Some(self.hwnd), WM_KEYUP, key, LPARAM(up));
                }
            }
        }
    }
}

#[derive(Default)]
struct Search {
    previous: Option<Target>,
    found: Option<(Target, String, MediaPlaybackState)>,
}

/// An inactive stream can only retain the exact player we were already tracking.
/// Continue enumerating after a paused match to prefer a playing VLC instance.
pub(super) fn find(previous: Option<Target>) -> Option<(Target, String, MediaPlaybackState)> {
    unsafe extern "system" fn visit(hwnd: HWND, data: LPARAM) -> BOOL {
        // VLC 3 on Windows uses Qt. Skip unrelated windows before reading captions.
        let mut class = [0u16; 64];
        // SAFETY: EnumWindows supplies the handle and the slice bounds the write.
        let len = unsafe { GetClassNameW(hwnd, &mut class) }.max(0) as usize;
        if !class[..len].starts_with(&[b'Q' as u16, b't' as u16]) {
            return BOOL(1);
        }
        let mut buf = [0u16; 1024];
        // SAFETY: EnumWindows supplies the handle and the slice bounds the write.
        let len = unsafe { GetWindowTextW(hwnd, &mut buf) }.max(0) as usize;
        if len == 0 || len >= buf.len() - 1 {
            return BOOL(1);
        }
        let caption = String::from_utf16_lossy(&buf[..len]);
        let Some(track) = title(&caption) else {
            return BOOL(1);
        };
        let pid = owner(hwnd);
        let exe = crate::wasapi::process_exe_name(pid);
        if !exe.is_some_and(|s| s.eq_ignore_ascii_case("vlc.exe")) {
            return BOOL(1);
        }
        // SAFETY: data points to the exclusive search for this synchronous enumeration.
        let search = unsafe { &mut *(data.0 as *mut Search) };
        let target = Target { hwnd, pid };
        if crate::wasapi::has_active_stream(pid) {
            search.found = Some((target, track.to_owned(), MediaPlaybackState::Playing));
            return BOOL(0);
        }
        if search.previous == Some(target) {
            search.found = Some((target, track.to_owned(), MediaPlaybackState::Paused));
        }
        BOOL(1)
    }

    let mut search = Search {
        previous,
        found: None,
    };
    // SAFETY: search remains alive and exclusive until EnumWindows returns.
    let _ = unsafe { EnumWindows(Some(visit), LPARAM((&raw mut search) as isize)) };
    search.found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn playlist_shortcuts_are_distinct_from_automatic_repeat_resets() {
        use MediaTransportCommand::*;
        assert_eq!(playlist_key(ToggleShuffle), Some((WPARAM(82), 0x130001)));
        assert_eq!(playlist_key(CycleVlcRepeat), Some((WPARAM(76), 0x260001)));
        assert_eq!(playlist_key(SetRepeat(false)), None);
        assert_eq!(playlist_key(SetRepeat(true)), None);
        assert_eq!(playlist_key(PlayPause), None);
    }

    #[test]
    fn uses_vlc_thumbnail_button_ids_and_click_notification() {
        use MediaTransportCommand::*;
        assert_eq!(toolbar_click(Previous), Some(WPARAM(0x1800_0000)));
        assert_eq!(toolbar_click(PlayPause), Some(WPARAM(0x1800_0001)));
        assert_eq!(toolbar_click(Next), Some(WPARAM(0x1800_0002)));
        assert_eq!(toolbar_click(SetRepeat(true)), None);
        assert_eq!(toolbar_click(SeekToStart), None);
        assert_eq!(toolbar_click(ToggleShuffle), None);
    }

    #[test]
    fn extracts_track_without_splitting_hyphenated_titles() {
        assert_eq!(
            title("Artist - Song - VLC media player"),
            Some("Artist - Song")
        );
        assert_eq!(title("موسيقى - VLC"), Some("موسيقى"));
        assert_eq!(title("VLC media player"), None);
        assert_eq!(title(" - VLC media player"), None);
        assert_eq!(title("Song - Browser"), None);
    }

    #[test]
    fn respects_source_filters_and_playing_sessions() {
        let mut snap = MediaMetadataSnapshot::default();
        assert!(should_probe(MediaSourceFilter::All, &snap));
        assert!(!should_probe(MediaSourceFilter::Spotify, &snap));
        assert!(!should_probe(MediaSourceFilter::AppleMusic, &snap));
        snap.state = MediaPlaybackState::Playing;
        assert!(!should_probe(MediaSourceFilter::All, &snap));
    }
}
