//! The recent wallpapers of the tray menu: noting the one on screen and showing one again.

use std::path::{Path, PathBuf};

use frame_scene::AppSettings;

use super::{UiApp, rotation_targets};
use crate::ipc::UiRequest;
use crate::recents::menu_recents;

/// The display the recent wallpapers are about: the one "Next Wallpaper" changes, so that going
/// back undoes it. If that changes several, the first one that shows a wallpaper.
fn recents_display(settings: &AppSettings, shows: impl Fn(&str) -> bool) -> Option<String> {
    let displays = rotation_targets(settings, None);
    let shown = displays.iter().find(|key| shows(key));
    shown.or(displays.first()).cloned()
}

impl UiApp {
    fn recents_display(&self) -> Option<String> {
        recents_display(&self.settings, |key| self.supervisor.path_on(key).is_some())
    }

    /// The wallpaper on the display the recent ones are about.
    fn shown_path(&self) -> Option<&Path> {
        self.recents_display()
            .and_then(|key| self.supervisor.path_on(&key))
            .or_else(|| self.supervisor.active_path())
    }

    /// Notes the wallpaper on screen as the newest recent one. Not one that is only being tried:
    /// its folder is deleted afterwards.
    pub(super) fn note_recent(&mut self) {
        if !self.trial_playing()
            && let Some(path) = self.shown_path().map(Path::to_path_buf)
        {
            self.recents.push(&path);
        }
    }

    pub(super) fn title_or_name(&self, path: &Path) -> String {
        self.find_title_for_path(path).unwrap_or_else(|| {
            path.file_name().map_or_else(
                || path.display().to_string(),
                |name| name.to_string_lossy().into_owned(),
            )
        })
    }

    /// Shows a recent wallpaper again.
    pub(super) fn open_recent(&mut self, path: Option<&PathBuf>) {
        let Some(path) = path else {
            return;
        };
        if let Some(text) = path.to_str() {
            self.handle_ipc(UiRequest::ApplyWallpaper {
                path: text.to_string(),
                title: self.find_title_for_path(path),
                monitor_key: self.recents_display(),
                save_default: None,
            });
        }
    }

    /// The recent wallpapers that can be shown again, newest first.
    pub(super) fn recent_wallpapers(&self) -> Vec<PathBuf> {
        let mut recents = menu_recents(self.recents.paths(), self.shown_path());
        recents.retain(|path| path.exists());
        recents
    }

    /// Goes back to the wallpaper before this one; a second time returns to this one.
    #[cfg(target_os = "linux")]
    pub(super) fn open_previous(&mut self) {
        self.open_recent(self.recent_wallpapers().first());
    }

    /// Puts the recent wallpapers into the tray menu, which the desktop draws.
    #[cfg(target_os = "linux")]
    pub(super) fn sync_tray_recents(&self) {
        if let Some(tray) = &self.tray {
            let recents = self.recent_wallpapers().into_iter();
            tray.set_recents(recents.map(|p| (self.title_or_name(&p), p)).collect());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recents_are_about_the_display_that_next_changes() {
        for (default_monitor, assigned, showing, expected) in [
            ("default", vec!["default"], vec!["default"], "default"),
            // One wallpaper on all displays stays on all.
            ("B", vec!["default"], vec!["default"], "default"),
            ("B", vec!["A", "B"], vec!["A", "B"], "B"),
            ("default", vec!["A", "B"], vec!["A", "B"], "A"),
            // A is not attached.
            ("default", vec!["A", "B"], vec!["B"], "B"),
            // Stopped.
            ("default", vec!["A", "B"], vec![], "A"),
        ] {
            let mut settings = AppSettings {
                display_mode: "per_monitor".to_string(),
                default_monitor: default_monitor.to_string(),
                ..AppSettings::default()
            };
            for key in assigned {
                settings.set_monitor_wallpaper(key, PathBuf::from("wallpaper"));
            }
            let display = recents_display(&settings, |key| showing.contains(&key));
            assert_eq!(display.as_deref(), Some(expected));
        }
    }
}
