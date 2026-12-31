//! What the Windows tray menu shows beyond its fixed rows: a preview of the wallpaper on
//! screen, the playback buttons' "previous" and the recent wallpapers. Only text and paths go to
//! the tray; it decodes the preview itself when the menu opens.

use std::cell::RefCell;
use std::path::{Path, PathBuf};

use frame_desktop_host::TrayMenuState;
use frame_scene::normalize_wallpaper_key;

use super::UiApp;
use crate::ipc::UiRequest;
use crate::recents::{Recents, menu_recents};

/// Picture files the menu can show as a preview (not video previews). Windows decodes them
/// with WIC; WebP needs the codec Windows 10 1809+ ships.
const STILL_PREVIEWS: [&str; 6] = ["jpg", "jpeg", "png", "gif", "webp", "bmp"];

/// App-side state of the tray menu.
pub(super) struct TrayMenu {
    recents: RefCell<Recents>,
    /// Wallpapers behind the menu's recent entries, in menu order; entry 0 is "previous".
    shown_recents: RefCell<Vec<PathBuf>>,
}

impl TrayMenu {
    pub(super) fn new(config_path: &Path) -> Self {
        Self {
            recents: RefCell::new(Recents::load(config_path.with_file_name("recents.json"))),
            shown_recents: RefCell::default(),
        }
    }
}

impl UiApp {
    /// Notes the wallpaper on screen as the newest recent one and brings the menu's preview,
    /// title and recents up to date.
    pub(super) fn sync_tray_menu(&self) {
        let Some(tray) = &self.tray else {
            return;
        };
        let active = self.supervisor.active_path().map(Path::to_path_buf);
        if let Some(path) = &active {
            self.tray_menu.recents.borrow_mut().push(path);
        }
        let recents = menu_recents(self.tray_menu.recents.borrow().paths(), active.as_deref());
        let title_of = |path: &Path| {
            self.find_title_for_path(path).unwrap_or_else(|| {
                path.file_name().map_or_else(
                    || path.display().to_string(),
                    |n| n.to_string_lossy().into_owned(),
                )
            })
        };
        let preview = active.as_deref().and_then(|path| {
            let key = normalize_wallpaper_key(path);
            let item = self.library.iter().find(|w| w.norm_key == key)?;
            self.previews.get(&item.key).filter(|p| is_still_picture(p))
        });
        tray.set_menu_state(TrayMenuState {
            title: active.as_deref().map(title_of),
            preview,
            recents: recents.iter().map(|p| title_of(p)).collect(),
        });
        *self.tray_menu.shown_recents.borrow_mut() = recents;
    }

    /// Shows the `i`-th recent wallpaper of the menu (0 is "previous") on the default display.
    pub(super) fn open_recent(&mut self, i: usize) {
        let Some(path) = self.tray_menu.shown_recents.borrow().get(i).cloned() else {
            return;
        };
        let Some(path_text) = path.to_str().map(str::to_string) else {
            return;
        };
        self.handle_ipc(UiRequest::ApplyWallpaper {
            path: path_text,
            title: self.find_title_for_path(&path),
            monitor_key: None,
            save_default: None,
        });
    }
}

fn is_still_picture(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| STILL_PREVIEWS.contains(&e.to_ascii_lowercase().as_str()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_still_pictures_become_menu_previews() {
        assert!(is_still_picture(Path::new(r"C:\w\preview.JPG")));
        assert!(is_still_picture(Path::new("/w/preview.gif")));
        assert!(!is_still_picture(Path::new("/w/preview.mp4")));
        assert!(!is_still_picture(Path::new("/w/preview")));
    }
}
