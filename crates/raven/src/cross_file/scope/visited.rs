//! The files a scope walk has entered so far, and the widest position each was
//! entered at.

use std::collections::HashMap;
use std::sync::Arc;

use tower_lsp::lsp_types::Url;

use super::note_entries_copied;

type Position = (u32, u32);
type Entries = HashMap<Arc<Url>, Position>;

/// Entries kept in the private map before they move to a shared layer.
const RECENT_LIMIT: usize = 8;

/// A map from file to query position whose clones share storage.
///
/// Every frame of the resolver keeps this map as it was before the frame's
/// parent walk, and a parent walk visits every caller of a hub. With a plain
/// `HashMap`, each caller's frame copied an entry for every caller visited
/// before it, so one walk took time quadratic in the number of callers.
///
/// Entries live in immutable layers that clones share, newest last, plus a
/// private map of fewer than [`RECENT_LIMIT`] entries. Layers are merged so
/// that each holds more than twice as many entries as the next, so a map of
/// `n` files has at most `log2(n)` layers. A clone copies the private map and
/// the layer pointers, a lookup probes each layer at most once, and an insert
/// copies `O(log n)` entries on average. The newest entry for a file wins, as
/// inserting into a plain map would. Entries are never removed.
#[derive(Debug, Default)]
pub(super) struct Visited {
    layers: Vec<Arc<Entries>>,
    recent: Entries,
}

impl Clone for Visited {
    fn clone(&self) -> Self {
        note_entries_copied(self.recent.len());
        Self {
            layers: self.layers.clone(),
            recent: self.recent.clone(),
        }
    }
}

impl Visited {
    pub(super) fn get(&self, uri: &Url) -> Option<&Position> {
        self.recent
            .get(uri)
            .or_else(|| self.layers.iter().rev().find_map(|layer| layer.get(uri)))
    }

    pub(super) fn contains_key(&self, uri: &Url) -> bool {
        self.get(uri).is_some()
    }

    pub(super) fn insert(&mut self, uri: Url, at: Position) {
        self.recent.insert(Arc::new(uri), at);
        if self.recent.len() < RECENT_LIMIT {
            return;
        }
        let mut newest = std::mem::take(&mut self.recent);
        while let Some(older) = self.layers.pop_if(|older| older.len() <= 2 * newest.len()) {
            note_entries_copied(older.len() + newest.len());
            let mut merged = Arc::unwrap_or_clone(older);
            merged.extend(newest);
            newest = merged;
        }
        self.layers.push(Arc::new(newest));
    }

    /// Every file with its current position, ordered by file.
    pub(super) fn sorted(&self) -> Vec<(&Url, Position)> {
        let mut newest_first: Vec<_> = std::iter::once(&self.recent)
            .chain(self.layers.iter().rev().map(AsRef::as_ref))
            .flatten()
            .map(|(uri, at)| (uri.as_ref(), *at))
            .collect();
        // The sort is stable, so a file's newest entry stays first.
        newest_first.sort_by_key(|(uri, _)| *uri);
        newest_first.dedup_by_key(|(uri, _)| *uri);
        newest_first
    }
}

impl From<(Url, Position)> for Visited {
    fn from((uri, at): (Url, Position)) -> Self {
        let mut visited = Self::default();
        visited.insert(uri, at);
        visited
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    fn file(i: u16) -> Url {
        Url::parse(&format!("file:///f{i}.R")).unwrap()
    }

    /// What the resolver does with a `visited` map: enter a file, keep a
    /// snapshot for a nested walk, and go back to one.
    #[derive(Debug, Clone)]
    enum Step {
        Insert(u16, u32),
        Snapshot,
        /// Continue from an earlier snapshot, as a forward child does.
        Resume(prop::sample::Index),
    }

    fn steps() -> impl Strategy<Value = Vec<Step>> {
        // Few files make overwrites of old layers common; many build layers.
        prop_oneof![Just(12u16), Just(400u16)].prop_flat_map(|files| {
            prop::collection::vec(
                prop_oneof![
                    12 => (0..files, any::<u32>()).prop_map(|(f, at)| Step::Insert(f, at)),
                    2 => Just(Step::Snapshot),
                    1 => any::<prop::sample::Index>().prop_map(Step::Resume),
                ],
                0..600,
            )
        })
    }

    fn assert_same(visited: &Visited, plain: &HashMap<Url, Position>) {
        let mut expected: Vec<_> = plain.iter().map(|(uri, at)| (uri, *at)).collect();
        expected.sort_unstable();
        assert_eq!(visited.sorted(), expected);
        for uri in (0..400).step_by(7).map(file).chain(plain.keys().cloned()) {
            assert_eq!(visited.get(&uri), plain.get(&uri));
            assert_eq!(visited.contains_key(&uri), plain.contains_key(&uri));
        }
        assert!(visited.recent.len() < RECENT_LIMIT);
        for pair in visited.layers.windows(2) {
            assert!(pair[0].len() > 2 * pair[1].len());
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(64))]

        /// Every snapshot keeps answering as a plain map copied at that point.
        #[test]
        fn matches_a_plain_map(steps in steps()) {
            let mut current = (Visited::default(), HashMap::new());
            let mut snapshots = vec![current.clone()];
            for step in steps {
                match step {
                    Step::Insert(f, at) => {
                        current.0.insert(file(f), (at, at / 2));
                        current.1.insert(file(f), (at, at / 2));
                    }
                    Step::Snapshot => snapshots.push(current.clone()),
                    Step::Resume(index) => current = index.get(&snapshots).clone(),
                }
            }
            snapshots.push(current);
            for (visited, plain) in &snapshots {
                assert_same(visited, plain);
            }
        }
    }

    /// A walk over `n` callers that snapshots at each one, as frames do.
    #[test]
    fn a_snapshot_per_insert_copies_few_entries() {
        for n in [100u16, 1000] {
            let mut visited = Visited::default();
            super::super::take_entries_copied();
            let snapshots: Vec<_> = (0..n)
                .map(|i| {
                    visited.insert(file(i), (0, 0));
                    visited.clone()
                })
                .collect();
            let copied = super::super::take_entries_copied();
            assert_eq!(snapshots.len(), usize::from(n));
            assert!(copied < 24 * u64::from(n), "{n} files copied {copied}");
        }
    }
}
