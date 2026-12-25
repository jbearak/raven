//! Counts scope-artifact computations, so a test can assert how much work an
//! index build does instead of timing it.
//!
//! A scan computes artifacts on rayon's workers, where a thread-local counter
//! would miss them, and other tests run beside the one that counts. So a watch
//! counts on every thread, but only files under its own directory.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use tower_lsp::lsp_types::Url;

struct Watched {
    id: usize,
    root: String,
    counts: BTreeMap<String, usize>,
}

static NEXT_ID: AtomicUsize = AtomicUsize::new(0);
/// How many watches are open, so that nothing else pays for the lock.
static OPEN: AtomicUsize = AtomicUsize::new(0);
static WATCHED: Mutex<Vec<Watched>> = Mutex::new(Vec::new());

/// Counts the artifact computations for each file under a directory, from its
/// creation until it is dropped.
pub struct ArtifactComputations {
    id: usize,
}

impl ArtifactComputations {
    /// Start counting for the files under `root`, spelled as the code under
    /// test spells it.
    pub fn watch(root: &Path) -> Self {
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let root = Url::from_directory_path(root).unwrap().to_string();
        let counts = BTreeMap::new();
        WATCHED.lock().unwrap().push(Watched { id, root, counts });
        OPEN.fetch_add(1, Ordering::SeqCst);
        Self { id }
    }

    /// Each file's count so far, by its path relative to the directory.
    pub fn counts(&self) -> BTreeMap<String, usize> {
        let watched = WATCHED.lock().unwrap();
        let own = watched.iter().find(|watch| watch.id == self.id);
        own.unwrap().counts.clone()
    }
}

impl Drop for ArtifactComputations {
    fn drop(&mut self) {
        OPEN.fetch_sub(1, Ordering::SeqCst);
        WATCHED.lock().unwrap().retain(|watch| watch.id != self.id);
    }
}

pub(crate) fn record(uri: &Url) {
    if OPEN.load(Ordering::SeqCst) == 0 {
        return;
    }
    for watch in WATCHED.lock().unwrap().iter_mut() {
        if let Some(path) = uri.as_str().strip_prefix(&watch.root) {
            *watch.counts.entry(path.to_string()).or_default() += 1;
        }
    }
}
