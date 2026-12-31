//! VLC 3 can play audio without publishing a Windows media session.
use super::{MediaMetadataSnapshot, MediaPlaybackState, MediaSourceFilter};
use windows::Win32::Foundation::{HWND, LPARAM};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetClassNameW, GetWindowTextW, GetWindowThreadProcessId,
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

/// Only inspect a caption further when its owner is VLC with an active audio stream.
/// A browser tab with a VLC-like title or an idle playlist must not become Now Playing.
pub(super) fn playing_title() -> Option<String> {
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
        let mut pid = 0;
        // SAFETY: pid is writable for the duration of the call.
        unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
        if !crate::wasapi::process_exe_name(pid).is_some_and(|s| s.eq_ignore_ascii_case("vlc.exe"))
            || !crate::wasapi::has_active_stream(pid)
        {
            return BOOL(1);
        }
        // SAFETY: data points to the exclusive result for this synchronous enumeration.
        unsafe { *(data.0 as *mut Option<String>) = Some(track.to_owned()) };
        BOOL(0)
    }

    let mut result: Option<String> = None;
    // SAFETY: result remains alive and exclusive until EnumWindows returns.
    let _ = unsafe { EnumWindows(Some(visit), LPARAM((&raw mut result) as isize)) };
    result
}

#[cfg(test)]
mod tests {
    use super::*;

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
