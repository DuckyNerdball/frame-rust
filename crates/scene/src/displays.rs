//! Keeps what is saved for a display with the physical monitor.
//!
//! Windows hands out `\\.\DISPLAY1`, `\\.\DISPLAY2`, ... anew at every boot and after a driver
//! reset, so the names of two monitors can be swapped the next time. The settings are keyed by
//! these names, as is everything that talks to a worker. So the settings also remember which
//! monitor had each name, and their keys are renamed when a monitor comes back under another one.

use std::collections::{BTreeMap, BTreeSet};

use crate::AppSettings;

/// Most monitors remembered for one name: the ones of the desks a laptop is docked at.
const MAX_IDS: usize = 8;

/// Old display name to new display name. Only names that change are in it.
pub type DisplayRenames = BTreeMap<String, String>;

/// The new name of `name`, or `name` itself.
#[must_use]
pub fn renamed<'a>(renames: &'a DisplayRenames, name: &'a str) -> &'a str {
    renames.get(name).map_or(name, String::as_str)
}

fn rename_keys<V>(map: &mut BTreeMap<String, V>, renames: &DisplayRenames) {
    *map = std::mem::take(map)
        .into_iter()
        .map(|(name, value)| (renamed(renames, &name).to_string(), value))
        .collect();
}

/// The model in a monitor's device path: `AUS258A` in
/// `\\?\DISPLAY#AUS258A#5&1ba1d4b0&0&UID33029#{...}`.
fn model(id: &str) -> Option<&str> {
    id.split('#').nth(1).filter(|m| !m.is_empty())
}

/// Which saved name moves to which connected one, names that stay included.
fn matches(
    saved: &BTreeMap<String, Vec<String>>,
    connected: &BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    let mut found = BTreeMap::new();
    let mut open = connected.clone();

    // The same monitor on the same port.
    for (old, ids) in saved {
        let name = ids
            .iter()
            .find_map(|id| open.iter().find(|(_, c)| *c == id))
            .map(|(name, _)| name.clone());
        if let Some(name) = name {
            open.remove(&name);
            found.insert(old.clone(), name);
        }
    }

    // On another port the path differs. The model tells, unless there are several of it.
    let models: BTreeSet<&str> = connected.values().filter_map(|id| model(id)).collect();
    for wanted in models {
        let is_wanted = |id: &String| model(id) == Some(wanted);
        let mut names = open.iter().filter(|(_, id)| is_wanted(id));
        let mut olds = saved
            .iter()
            .filter(|(old, ids)| !found.contains_key(*old) && ids.iter().any(is_wanted));
        if let (Some((name, _)), None, Some((old, _)), None) =
            (names.next(), names.next(), olds.next(), olds.next())
        {
            let (old, name) = (old.clone(), name.clone());
            open.remove(&name);
            found.insert(old, name);
        }
    }

    // A monitor never seen before gets what its name had.
    for name in open.into_keys() {
        if saved.contains_key(&name) && !found.contains_key(&name) {
            found.insert(name.clone(), name);
        }
    }
    found
}

/// The names to change so that every saved one is again that of its monitor. `used` are all names
/// with something saved.
fn plan(
    saved: &BTreeMap<String, Vec<String>>,
    connected: &BTreeMap<String, String>,
    used: &BTreeSet<String>,
) -> DisplayRenames {
    let mut renames = matches(saved, connected);
    let mut taken: BTreeSet<String> = connected.keys().chain(used).cloned().collect();
    let moved: Vec<(String, String)> = renames
        .iter()
        .filter(|(old, new)| old != new)
        .map(|(old, new)| (old.clone(), new.clone()))
        .collect();
    for (old, _) in &moved {
        if !connected.contains_key(old) {
            taken.remove(old);
        }
    }
    // What a disconnected monitor has under a name that now goes to another one is put aside
    // under a free name, until that monitor is back.
    for (_, name) in &moved {
        if renames.contains_key(name) {
            continue;
        }
        let free = (1u32..)
            .map(|n| format!(r"\\.\DISPLAY{n}"))
            .find(|n| !taken.contains(n));
        if let Some(free) = free {
            taken.insert(free.clone());
            renames.insert(name.clone(), free);
        }
    }
    renames.retain(|old, new| old != new);
    renames
}

impl AppSettings {
    /// Moves everything saved per display to the names the monitors have now, and remembers these.
    /// `connected` is each display name with the device path of its monitor. Returns the names
    /// that have changed.
    pub fn follow_displays(&mut self, connected: &BTreeMap<String, String>) -> DisplayRenames {
        // Also while the displays cannot be listed for a moment.
        if connected.is_empty() {
            return DisplayRenames::new();
        }
        let renames = plan(&self.display_ids, connected, &self.saved_displays());
        if !renames.is_empty() {
            self.rename_displays(&renames);
        }
        for (name, id) in connected {
            for (other, ids) in &mut self.display_ids {
                if other != name {
                    ids.retain(|i| i != id);
                }
            }
            let ids = self.display_ids.entry(name.clone()).or_default();
            if !ids.contains(id) {
                ids.push(id.clone());
                if ids.len() > MAX_IDS {
                    ids.remove(0);
                }
            }
        }
        self.display_ids.retain(|_, ids| !ids.is_empty());
        renames
    }

    fn saved_displays(&self) -> BTreeSet<String> {
        self.display_ids
            .keys()
            .chain(self.monitors.keys())
            .chain(self.monitor_playlists.keys())
            .chain(&self.oled_care.excluded_displays)
            .chain(self.oled_care.shown.keys())
            .chain(self.shortcuts.iter().filter_map(|s| s.monitor.as_ref()))
            .chain([&self.default_monitor])
            .cloned()
            .collect()
    }

    fn rename_displays(&mut self, renames: &DisplayRenames) {
        rename_keys(&mut self.display_ids, renames);
        rename_keys(&mut self.monitors, renames);
        rename_keys(&mut self.monitor_playlists, renames);
        rename_keys(&mut self.oled_care.shown, renames);
        self.oled_care.excluded_displays = self
            .oled_care
            .excluded_displays
            .iter()
            .map(|name| renamed(renames, name).to_string())
            .collect();
        for monitor in self.shortcuts.iter_mut().filter_map(|s| s.monitor.as_mut()) {
            *monitor = renamed(renames, monitor).to_string();
        }
        self.default_monitor = renamed(renames, &self.default_monitor).to_string();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{MonitorPlaylistConfig, Shortcut};

    const D1: &str = r"\\.\DISPLAY1";
    const D2: &str = r"\\.\DISPLAY2";
    const D3: &str = r"\\.\DISPLAY3";
    const ACER: &str = r"\\?\DISPLAY#ACR0673#5&1ba1d4b0&0&UID33024#{e6f07b5f}";
    const ASUS: &str = r"\\?\DISPLAY#AUS258A#5&1ba1d4b0&0&UID33029#{e6f07b5f}";
    const ASUS_OTHER_PORT: &str = r"\\?\DISPLAY#AUS258A#5&1ba1d4b0&0&UID33031#{e6f07b5f}";
    const ASUS_THIRD_PORT: &str = r"\\?\DISPLAY#AUS258A#5&1ba1d4b0&0&UID33033#{e6f07b5f}";
    const DELL: &str = r"\\?\DISPLAY#DELA0C3#5&1ba1d4b0&0&UID33024#{e6f07b5f}";

    fn screens(list: &[(&str, &str)]) -> BTreeMap<String, String> {
        let pair = |(name, id): &(&str, &str)| (name.to_string(), id.to_string());
        list.iter().map(pair).collect()
    }

    /// Settings with a wallpaper named after each monitor, seen once.
    fn seen(list: &[(&str, &str)]) -> AppSettings {
        let mut s = AppSettings::default();
        for (name, id) in list {
            s.set_monitor_wallpaper(*name, (*id).into());
        }
        assert!(s.follow_displays(&screens(list)).is_empty());
        s
    }

    fn shows(s: &AppSettings, name: &str) -> Option<String> {
        let assigned = s.monitors.get(name)?;
        Some(assigned.wallpaper_path.display().to_string())
    }

    #[test]
    fn swapped_names_swap_everything_saved_per_display() {
        let mut s = seen(&[(D1, ACER), (D2, ASUS)]);
        s.default_monitor = D2.into();
        s.monitor_playlists.insert(
            D1.into(),
            MonitorPlaylistConfig {
                playlist_id: None,
                interval_minutes: Some(5),
            },
        );
        s.oled_care.excluded_displays.insert(D1.into());
        s.oled_care.shown.insert(D2.into(), Default::default());
        s.shortcuts = vec![
            Shortcut {
                monitor: Some(D1.into()),
                ..Default::default()
            },
            Shortcut::default(),
        ];

        let now = screens(&[(D1, ASUS), (D2, ACER)]);
        let renames = s.follow_displays(&now);
        assert_eq!(renames, screens(&[(D1, D2), (D2, D1)]));
        assert_eq!(shows(&s, D1).as_deref(), Some(ASUS));
        assert_eq!(shows(&s, D2).as_deref(), Some(ACER));
        assert_eq!(s.default_monitor, D1);
        assert!(s.monitor_playlists.keys().eq([D2]));
        assert!(s.oled_care.excluded_displays.iter().eq([D2]));
        assert!(s.oled_care.shown.keys().eq([D1]));
        assert_eq!(s.shortcuts[0].monitor.as_deref(), Some(D2));
        assert_eq!(s.shortcuts[1].monitor, None);
        // Nothing is left to do, also after a restart.
        let json = s.to_pretty_json().unwrap();
        let mut back: AppSettings = serde_json::from_str(&json).unwrap();
        assert!(back.follow_displays(&now).is_empty());
        assert_eq!(back, s);
    }

    #[test]
    fn a_monitor_that_wakes_up_late_gets_its_own_back() {
        let mut s = seen(&[(D1, ACER), (D2, ASUS)]);
        s.follow_displays(&screens(&[(D1, ASUS)]));
        assert_eq!(shows(&s, D1).as_deref(), Some(ASUS));
        assert_eq!(shows(&s, D2).as_deref(), Some(ACER));
        assert!(
            s.follow_displays(&screens(&[(D1, ASUS), (D2, ACER)]))
                .is_empty()
        );
        s.follow_displays(&screens(&[(D1, ASUS), (D3, ACER)]));
        assert_eq!(shows(&s, D3).as_deref(), Some(ACER));
        assert_eq!(s.monitors.len(), 2);
    }

    #[test]
    fn three_names_can_go_round() {
        let mut s = seen(&[(D1, ACER), (D2, ASUS), (D3, DELL)]);
        s.follow_displays(&screens(&[(D1, DELL), (D2, ACER), (D3, ASUS)]));
        assert_eq!(shows(&s, D1).as_deref(), Some(DELL));
        assert_eq!(shows(&s, D2).as_deref(), Some(ACER));
        assert_eq!(shows(&s, D3).as_deref(), Some(ASUS));
    }

    #[test]
    fn another_port_is_followed_only_when_the_model_is_unique() {
        let mut s = seen(&[(D1, ACER), (D2, ASUS)]);
        s.follow_displays(&screens(&[(D1, ASUS_OTHER_PORT), (D2, ACER)]));
        assert_eq!(shows(&s, D1).as_deref(), Some(ASUS));

        // Which of two equal ones it was cannot be told, so it keeps what its name has.
        let mut twins = seen(&[(D1, ASUS), (D2, ASUS_OTHER_PORT)]);
        let renames = twins.follow_displays(&screens(&[(D1, ASUS_THIRD_PORT)]));
        assert!(renames.is_empty());
        assert_eq!(shows(&twins, D1).as_deref(), Some(ASUS));
    }

    #[test]
    fn equal_monitors_are_told_apart_by_their_port() {
        let mut s = seen(&[(D1, ASUS), (D2, ASUS_OTHER_PORT)]);
        s.follow_displays(&screens(&[(D1, ASUS_OTHER_PORT), (D2, ASUS)]));
        assert_eq!(shows(&s, D1).as_deref(), Some(ASUS_OTHER_PORT));
        assert_eq!(shows(&s, D2).as_deref(), Some(ASUS));
    }

    #[test]
    fn a_new_monitor_shares_the_name_without_the_old_one_being_forgotten() {
        let mut s = seen(&[(D1, ACER), (D2, ASUS)]);
        // Another desk, or a remote session.
        assert!(s.follow_displays(&screens(&[(D1, DELL)])).is_empty());
        assert_eq!(shows(&s, D1).as_deref(), Some(ACER));
        // Back at the first one, with the names swapped.
        s.follow_displays(&screens(&[(D1, ASUS), (D2, ACER)]));
        assert_eq!(shows(&s, D1).as_deref(), Some(ASUS));
        assert_eq!(shows(&s, D2).as_deref(), Some(ACER));
    }

    #[test]
    fn both_owners_of_a_name_at_once_part() {
        let mut s = seen(&[(D1, ACER)]);
        s.follow_displays(&screens(&[(D1, DELL)]));
        s.follow_displays(&screens(&[(D1, DELL), (D2, ACER)]));
        assert_eq!(shows(&s, D2).as_deref(), Some(ACER));
        assert_eq!(shows(&s, D1), None);
        assert_eq!(s.display_ids[D1], [DELL]);
        assert_eq!(s.display_ids[D2], [ACER]);
    }

    #[test]
    fn what_is_put_aside_never_lands_on_a_used_name() {
        let mut s = seen(&[(D1, ACER), (D2, ASUS)]);
        // From before monitors were remembered.
        s.set_monitor_wallpaper(D3, "old".into());
        s.follow_displays(&screens(&[(D1, ASUS), (D2, DELL)]));
        assert_eq!(shows(&s, D1).as_deref(), Some(ASUS));
        assert_eq!(shows(&s, D2), None);
        assert_eq!(shows(&s, D3).as_deref(), Some("old"));
        assert_eq!(shows(&s, r"\\.\DISPLAY4").as_deref(), Some(ACER));
    }

    #[test]
    fn older_settings_and_shared_wallpapers_keep_their_keys() {
        let mut s = AppSettings::default();
        s.set_monitor_wallpaper("default", "all".into());
        assert!(!s.to_pretty_json().unwrap().contains("display_ids"));
        s.follow_displays(&screens(&[(D1, ACER), (D2, ASUS)]));
        s.follow_displays(&screens(&[(D1, ASUS), (D2, ACER)]));
        assert!(s.monitors.keys().eq(["default"]));
        assert_eq!(s.default_monitor, "default");
    }

    #[test]
    fn no_displays_change_nothing() {
        let mut s = seen(&[(D1, ACER), (D2, ASUS)]);
        let before = s.clone();
        assert!(s.follow_displays(&BTreeMap::new()).is_empty());
        assert_eq!(s, before);
    }

    #[test]
    fn a_name_remembers_a_limited_number_of_monitors() {
        let mut s = AppSettings::default();
        for n in 0..20 {
            let id = format!(r"\\?\DISPLAY#M{n}#1#x");
            s.follow_displays(&screens(&[(D1, &id)]));
        }
        assert_eq!(s.display_ids[D1].len(), MAX_IDS);
        assert_eq!(s.display_ids[D1][MAX_IDS - 1], r"\\?\DISPLAY#M19#1#x");
    }
}
