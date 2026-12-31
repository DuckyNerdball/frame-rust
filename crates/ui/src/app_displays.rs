//! Restore missing per-display workers after Windows changes the display layout.
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use super::{UiApp, connected_monitors};

#[derive(Default)]
pub(super) struct DisplayChanges {
    due: Option<Instant>,
    follow_up: bool,
}

impl DisplayChanges {
    // A single reconnect can generate several broadcasts. Give a worker leaving the
    // previous desktop one more chance to exit before the last check.
    fn ready(&mut self, now: Instant, changed: bool, hold: bool) -> bool {
        if changed {
            self.due = Some(now + Duration::from_millis(650));
            self.follow_up = true;
        }
        if hold || self.due.is_none_or(|due| now < due) {
            return false;
        }
        self.due = std::mem::take(&mut self.follow_up).then(|| now + Duration::from_secs(3));
        true
    }
}

#[derive(Default, Debug, PartialEq)]
struct Changes {
    stop: Vec<String>,
    start: BTreeMap<String, PathBuf>,
}

fn plan(
    connected: &BTreeSet<String>,
    assigned: BTreeMap<String, PathBuf>,
    slots: &BTreeMap<String, bool>,
) -> Changes {
    // An empty enumeration can be a transient error. The shared worker handles
    // its own display changes (including spanning) inside the desktop host.
    if connected.is_empty() || slots.contains_key("default") || assigned.contains_key("default") {
        return Changes::default();
    }
    Changes {
        stop: slots
            .keys()
            .filter(|k| !connected.contains(*k))
            .cloned()
            .collect(),
        start: assigned
            .into_iter()
            .filter(|(key, _)| {
                connected.contains(key) && !slots.get(key).copied().unwrap_or_default()
            })
            .collect(),
    }
}

impl UiApp {
    /// Moves what is saved per display to the names Windows gives the monitors now.
    pub(super) fn follow_display_names(&mut self) -> frame_scene::DisplayRenames {
        let known = self.settings.display_ids.clone();
        let renames = self
            .settings
            .follow_displays(&frame_desktop_host::monitor_ids());
        if !renames.is_empty() {
            tracing::info!(
                ?renames,
                "display names changed; settings follow the monitors"
            );
            let renamed = |name: &str| frame_scene::renamed(&renames, name).to_string();
            if let Err(err) = self.widgets.paths.rename_monitors(renamed) {
                tracing::warn!("moving the widgets to the new display names: {err}");
            }
        }
        if self.settings.display_ids != known {
            self.save_settings();
        }
        renames
    }

    pub(super) fn follow_windows_displays(&mut self, changes: &mut DisplayChanges) {
        let changed = self
            .tray
            .as_mut()
            .is_some_and(|tray| tray.take_display_change());
        let hold =
            self.supervisor.is_paused() || self.trying() || self.pending_auto_resume.is_some();
        if !changes.ready(Instant::now(), changed, hold) {
            return;
        }
        // Their workers draw on the monitor that had the name before; the plan starts them again.
        for (old, new) in self.follow_display_names() {
            self.supervisor.stop_monitor(&old);
            self.supervisor.stop_monitor(&new);
        }
        if self.config.auto_resume && !self.settings.wallpapers_stopped && self.running {
            let connected = connected_monitors();
            let changes = plan(
                &connected,
                self.settings.worker_assignments(&connected),
                &self.supervisor.display_slots(),
            );
            for key in changes.stop {
                self.supervisor.stop_monitor(&key);
            }
            for (key, path) in changes.start {
                let title = self.find_title_for_path(&path);
                if let Err(err) =
                    self.supervisor
                        .apply_on_monitor(&key, path, title, &self.settings)
                {
                    tracing::warn!(monitor = %key, "could not restore wallpaper: {err}");
                } else {
                    tracing::info!(monitor = %key, "restored wallpaper after display change");
                }
            }
            self.sync_tray_tooltip();
        }
        self.push_state_to_ui(None);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reconnect_only_restores_the_missing_display_even_if_its_slot_survived() {
        let both = BTreeSet::from(["A".into(), "B".into()]);
        let paths = BTreeMap::from([("A".into(), "one".into()), ("B".into(), "two".into())]);
        let mut slots = BTreeMap::from([("A".into(), true), ("B".into(), true)]);
        assert_eq!(plan(&both, paths.clone(), &slots), Changes::default());
        let one = BTreeSet::from(["A".into()]);
        let remove = plan(&one, paths.clone(), &slots);
        assert_eq!(remove.stop, ["B"]);
        assert!(remove.start.is_empty());
        for live in [Some(false), None] {
            slots.remove("B");
            if let Some(value) = live {
                slots.insert("B".into(), value);
            }
            let restore = plan(&both, paths.clone(), &slots);
            assert!(restore.stop.is_empty());
            assert_eq!(restore.start, BTreeMap::from([("B".into(), "two".into())]));
        }
    }

    #[test]
    fn no_work_for_shared_or_transiently_empty_displays() {
        let screens = BTreeSet::from(["A".into()]);
        let paths = BTreeMap::from([("A".into(), "one".into())]);
        let shared = BTreeMap::from([("default".into(), true)]);
        assert_eq!(plan(&screens, paths.clone(), &shared), Changes::default());
        assert_eq!(
            plan(
                &screens,
                BTreeMap::from([("default".into(), "one".into())]),
                &BTreeMap::new()
            ),
            Changes::default()
        );
        assert_eq!(
            plan(
                &BTreeSet::new(),
                paths,
                &BTreeMap::from([("A".into(), true)])
            ),
            Changes::default()
        );
    }

    #[test]
    fn a_burst_waits_for_resume_and_has_one_bounded_follow_up() {
        let mut watch = DisplayChanges::default();
        let t = Instant::now();
        assert!(!watch.ready(t, false, false));
        assert!(!watch.ready(t, true, false));
        assert!(!watch.ready(t + Duration::from_millis(600), true, false));
        assert!(!watch.ready(t + Duration::from_secs(1), false, false));
        let resume = t + Duration::from_secs(20);
        assert!(!watch.ready(resume, false, true));
        assert!(watch.ready(resume, false, false));
        assert!(!watch.ready(resume, false, false));
        assert!(watch.ready(resume + Duration::from_secs(4), false, false));
        assert!(!watch.ready(resume + Duration::from_secs(80), false, false));
    }
}
