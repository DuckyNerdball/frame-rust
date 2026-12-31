//! Shuffle in rounds: every wallpaper of a list is shown once, in random order, before one comes
//! again. What was shown is kept in `shuffle.json` beside the settings file, so that a round goes
//! on after a restart.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

/// The round of the whole library; others have the id of their list.
pub(crate) const WHOLE_LIBRARY: &str = "";

/// What the current round of each list has shown, as normalized wallpaper keys, and the file it is
/// saved to. Displays that rotate through the same list share its round.
pub(crate) struct ShuffleRounds {
    shown: BTreeMap<String, BTreeSet<String>>,
    file: PathBuf,
}

impl ShuffleRounds {
    /// Reads `file`; a missing or unreadable file starts new rounds.
    pub(crate) fn load(file: PathBuf) -> Self {
        let shown = std::fs::read(&file)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        Self { shown, file }
    }

    /// The place in `keys`, the wallpapers of `list`, of the one to show next. `current` is on this
    /// display now and the places in `used` are on others. `random` is any number.
    pub(crate) fn pick(
        &mut self,
        list: &str,
        keys: &[&str],
        random: usize,
        current: &str,
        used: &[usize],
    ) -> Option<usize> {
        let shown = self.shown.entry(list.to_string()).or_default();
        let choose = |shown: &BTreeSet<String>| {
            let fresh: Vec<usize> = (0..keys.len())
                .filter(|i| keys[*i] != current && !used.contains(i) && !shown.contains(keys[*i]))
                .collect();
            (!fresh.is_empty()).then(|| fresh[random % fresh.len()])
        };
        let pos = choose(shown).or_else(|| {
            shown.clear();
            // With too few wallpapers for all displays, one is shown twice.
            choose(shown).or_else(|| crate::app::pick_next(keys, random, current, used))
        })?;
        // The current one may have been chosen by hand; it had its turn too.
        if keys.contains(&current) {
            shown.insert(current.to_string());
        }
        shown.insert(keys[pos].to_string());
        Some(pos)
    }

    /// Saves the rounds of the lists that `exists` still knows.
    pub(crate) fn save(&mut self, exists: impl Fn(&str) -> bool) {
        self.shown
            .retain(|list, _| list == WHOLE_LIBRARY || exists(list));
        let saved = serde_json::to_vec(&self.shown)
            .map_err(|e| e.to_string())
            .and_then(|json| std::fs::write(&self.file, json).map_err(|e| e.to_string()));
        if let Err(err) = saved {
            tracing::warn!("could not save {}: {err}", self.file.display());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rounds() -> ShuffleRounds {
        ShuffleRounds::load(PathBuf::from("/nonexistent/shuffle.json"))
    }

    /// Numbers that jump about, the same in every run.
    fn random(step: usize) -> usize {
        step.wrapping_mul(0x9e37_79b9).rotate_left(7) ^ step
    }

    #[test]
    fn every_wallpaper_is_shown_once_a_round() {
        let names: Vec<String> = (0..20).map(|i| format!("w{i}")).collect();
        let keys: Vec<&str> = names.iter().map(String::as_str).collect();
        let mut rounds = rounds();
        let mut current = "";
        let mut orders = Vec::new();
        for round in 0..5 {
            let mut order = Vec::new();
            // The one on screen when a round ends counts for the next one.
            for step in 0..if round == 0 { 20 } else { 19 } {
                let pos = rounds
                    .pick("a", &keys, random(round * 20 + step), current, &[])
                    .unwrap();
                assert_ne!(keys[pos], current);
                current = keys[pos];
                order.push(pos);
            }
            let different: BTreeSet<_> = order.iter().collect();
            assert_eq!(different.len(), order.len(), "a repeat in round {round}");
            orders.push(order);
        }
        assert_ne!(orders[1], orders[2]);
    }

    #[test]
    fn any_of_those_left_can_be_next() {
        let keys = ["a", "b", "c", "d", "e"];
        let next: BTreeSet<_> = (0..12)
            .map(|random| rounds().pick("", &keys, random, "b", &[4]).unwrap())
            .collect();
        assert_eq!(next, BTreeSet::from([0, 2, 3]));
    }

    #[test]
    fn a_choice_by_hand_counts_and_lists_may_change() {
        let mut rounds = rounds();
        assert_eq!(rounds.pick("", &["a", "b", "c"], 0, "a", &[]), Some(1));
        // The user chose c, so all three were shown and a new round begins.
        assert_eq!(rounds.pick("", &["a", "b", "c"], 0, "c", &[]), Some(0));
        // d is new and b is gone: d is the only one left.
        for random in 0..3 {
            let mut same = ShuffleRounds {
                shown: rounds.shown.clone(),
                file: PathBuf::new(),
            };
            assert_eq!(same.pick("", &["a", "c", "d"], random, "a", &[]), Some(2));
        }
        // Other lists have rounds of their own.
        assert_eq!(rounds.pick("x", &["a", "d"], 0, "", &[]), Some(0));
    }

    #[test]
    fn displays_share_a_round_and_small_lists_still_rotate() {
        let keys = ["a", "b", "c", "d"];
        let mut rounds = rounds();
        let first = rounds.pick("", &keys, 1, "", &[]).unwrap();
        let second = rounds.pick("", &keys, 1, "", &[first]).unwrap();
        let third = rounds.pick("", &keys, 1, keys[first], &[second]).unwrap();
        let fourth = rounds.pick("", &keys, 1, keys[second], &[third]).unwrap();
        assert_eq!(BTreeSet::from([first, second, third, fourth]).len(), 4);

        assert_eq!(rounds.pick("x", &["a", "b"], 0, "a", &[1]), Some(1));
        assert_eq!(rounds.pick("x", &["a", "b"], 0, "b", &[0]), Some(0));
        assert_eq!(rounds.pick("y", &["a"], 7, "a", &[]), Some(0));
        assert_eq!(rounds.pick("y", &["a"], 7, "a", &[]), Some(0));
        assert_eq!(rounds.pick("z", &[], 0, "a", &[]), None);
    }

    #[test]
    fn a_round_goes_on_after_a_restart() {
        let dir = std::env::temp_dir().join(format!("frame-ui-shuffle-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("shuffle.json");
        let mut before = ShuffleRounds::load(file.clone());
        for list in ["", "kept", "deleted"] {
            assert_eq!(before.pick(list, &["a", "b", "c"], 0, "a", &[]), Some(1));
        }
        before.save(|list| list == "kept");
        let mut after = ShuffleRounds::load(file.clone());
        assert_eq!(after.shown.len(), 2);
        assert_eq!(after.pick("kept", &["a", "b", "c"], 0, "b", &[]), Some(2));
        assert_eq!(after.pick("", &["a", "b", "c"], 1, "b", &[]), Some(2));

        std::fs::write(&file, "{ broken").unwrap();
        assert!(ShuffleRounds::load(file).shown.is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }
}
