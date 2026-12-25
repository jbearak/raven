//! The package data a starting language server has not loaded yet, and the
//! documents whose undefined-variable check waits for it.
//!
//! Once the client is initialized, three loads decide which names exist:
//!
//! - **package inputs** ([`StartupLoad::PackageInputs`]): `NAMESPACE` imports,
//!   sibling definitions, `.Rprofile` and testthat preambles, installed after
//!   the workspace scan;
//! - **library** ([`StartupLoad::Library`]): what each package exports, which
//!   needs R and can take many seconds;
//! - **sysdata** ([`StartupLoad::Sysdata`]): names that only R can read from
//!   `R/sysdata.rda`. It needs the other two.
//!
//! The first two run side by side, and each commit republishes the open
//! documents, so a check can run with any subset of them loaded. In a package
//! with `import(rlang)`, a check between two commits reports `abort`, `env` and
//! every other rlang name as undefined, and withdraws them when the last load
//! lands. [`StartupPackageData`] withholds the check instead.
//!
//! # Rules
//!
//! - A load is finished by the commit that installs its data, under the same
//!   `WorldState` write lock ([`WorldState::finish_startup_load`]). "The task
//!   ended" is not enough: the first library build can lose its commit race and
//!   leave the install to the reconcile coordinator.
//! - Package inputs finish only after the live library is warmed for them. A
//!   library that commits later is warmed for the current package state by its
//!   own compare-and-swap (`OpenPackageWarmBasis`), so once both are finished
//!   every imported package is cached, in either order.
//! - [`StartupPackageData::withhold`] runs under the `WorldState` read lock that
//!   builds the diagnostics snapshot, and records the document it withholds.
//!   Finishing takes the write lock, so no withheld document escapes the
//!   recheck that follows, and that recheck is not subject to
//!   `maxRevalidationsPerTrigger`.
//! - Only the undefined-variable check waits. Syntax errors, lints and every
//!   other finding publish as before.
//! - Waiting is bounded; see `backend::recheck_documents_as_startup_loads`.
//!
//! `raven check` loads everything before it checks and never calls
//! [`StartupPackageData::begin`], so nothing here affects it.
//!
//! [`WorldState::finish_startup_load`]: crate::state::WorldState::finish_startup_load

use std::collections::HashSet;
use std::sync::Arc;

use tower_lsp::lsp_types::Url;

/// One of the loads the module documentation describes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StartupLoad {
    PackageInputs,
    Library,
    Sysdata,
}

/// See the module documentation. The default is a finished startup.
#[derive(Debug, Default)]
pub(crate) struct StartupPackageData {
    begun: bool,
    awaiting_inputs: bool,
    /// Whether the workspace has files that become package inputs. Without
    /// them the inputs load only adds what the workspace scan found, so a
    /// document that does not wait for the scan does not wait for it either.
    workspace_has_inputs: bool,
    awaiting_library: bool,
    awaiting_sysdata: bool,
    /// The sysdata load is still to be started. Separate from
    /// `awaiting_sysdata` so that giving up the wait does not cancel the load.
    sysdata_unclaimed: bool,
    withheld: parking_lot::Mutex<HashSet<Url>>,
    released: Arc<tokio::sync::Notify>,
}

impl StartupPackageData {
    /// Start waiting for the package inputs and, when `library` is set, for the
    /// first package library.
    pub(crate) fn begin(&mut self, library: bool, workspace_has_inputs: bool) {
        self.begun = true;
        self.awaiting_inputs = true;
        self.workspace_has_inputs = workspace_has_inputs;
        self.awaiting_library = library;
    }

    /// Whether this process is a language server past its `initialized`
    /// handler, as opposed to a CLI run.
    pub(crate) fn has_begun(&self) -> bool {
        self.begun
    }

    pub(crate) fn awaits(&self, load: StartupLoad) -> bool {
        match load {
            StartupLoad::PackageInputs => self.awaiting_inputs,
            StartupLoad::Library => self.awaiting_library,
            StartupLoad::Sysdata => self.awaiting_sysdata,
        }
    }

    pub(crate) fn is_finished(&self) -> bool {
        !self.awaiting_inputs && !self.awaiting_library && !self.awaiting_sysdata
    }

    /// Whether `uri`'s undefined-variable check has to wait, recording `uri`
    /// for the recheck if so. `waits_for_scan` says whether the check waits for
    /// the workspace scan anyway; `uses_packages` whether any package could
    /// define a name the document sees, and is asked only when the library is
    /// all that is missing.
    pub(crate) fn withhold(
        &self,
        uri: &Url,
        waits_for_scan: bool,
        uses_packages: impl FnOnce() -> bool,
    ) -> bool {
        let withhold = (self.awaiting_inputs && (self.workspace_has_inputs || waits_for_scan))
            || self.awaiting_sysdata
            || (self.awaiting_library && uses_packages());
        if withhold {
            self.withheld.lock().insert(uri.clone());
        }
        withhold
    }

    /// The caller must hold the `WorldState` write lock and go through
    /// [`WorldState::finish_startup_load`](crate::state::WorldState::finish_startup_load).
    /// Returns whether this ended a wait.
    pub(crate) fn finish(&mut self, load: StartupLoad) -> bool {
        let awaiting = match load {
            StartupLoad::PackageInputs => &mut self.awaiting_inputs,
            StartupLoad::Library => &mut self.awaiting_library,
            StartupLoad::Sysdata => &mut self.awaiting_sysdata,
        };
        let ended = std::mem::take(awaiting);
        if ended {
            self.released.notify_one();
        }
        ended
    }

    /// Wait for a sysdata load that [`Self::claim_sysdata_load`] will start.
    pub(crate) fn await_sysdata(&mut self) {
        self.awaiting_sysdata = true;
        self.sysdata_unclaimed = true;
    }

    /// Whether the caller is the one to start the sysdata load: the package
    /// inputs are in, a library is ready, and nobody started it yet.
    pub(crate) fn claim_sysdata_load(&mut self, library_ready: bool) -> bool {
        library_ready && !self.awaiting_inputs && std::mem::take(&mut self.sysdata_unclaimed)
    }

    /// Signalled whenever a wait ends.
    pub(crate) fn released(&self) -> Arc<tokio::sync::Notify> {
        Arc::clone(&self.released)
    }

    /// The documents withheld since the last call.
    pub(crate) fn take_withheld(&self) -> HashSet<Url> {
        std::mem::take(&mut *self.withheld.lock())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn uri() -> Url {
        Url::parse("file:///w/R/a.R").unwrap()
    }

    #[test]
    fn a_process_that_never_begins_withholds_nothing() {
        let data = StartupPackageData::default();
        assert!(data.is_finished() && !data.has_begun());
        assert!(!data.withhold(&uri(), true, || true));
        assert!(data.take_withheld().is_empty());
    }

    #[test]
    fn a_check_waits_for_every_load_in_either_order() {
        for order in [
            [StartupLoad::PackageInputs, StartupLoad::Library],
            [StartupLoad::Library, StartupLoad::PackageInputs],
        ] {
            let mut data = StartupPackageData::default();
            data.begin(true, true);
            assert!(data.withhold(&uri(), true, || true));
            assert!(data.finish(order[0]));
            assert!(
                data.withhold(&uri(), true, || true),
                "still withheld after only {:?}",
                order[0]
            );
            assert!(data.finish(order[1]));
            assert!(!data.withhold(&uri(), true, || true));
            assert!(data.is_finished());
            assert_eq!(data.take_withheld(), HashSet::from([uri()]));
        }
    }

    #[test]
    fn a_document_without_packages_does_not_wait_for_the_library() {
        let mut data = StartupPackageData::default();
        data.begin(true, true);
        data.finish(StartupLoad::PackageInputs);
        assert!(!data.withhold(&uri(), true, || false));
        assert!(data.take_withheld().is_empty());
    }

    #[test]
    fn package_inputs_hold_only_documents_they_can_reach() {
        let mut data = StartupPackageData::default();
        data.begin(false, false);
        assert!(!data.withhold(&uri(), false, || false));
        assert!(data.withhold(&uri(), true, || false));
    }

    #[test]
    fn sysdata_is_claimed_once_when_inputs_and_library_are_in() {
        let mut data = StartupPackageData::default();
        data.begin(true, true);
        assert!(!data.claim_sysdata_load(true), "not needed yet");
        data.await_sysdata();
        assert!(!data.claim_sysdata_load(true), "inputs are still missing");
        data.finish(StartupLoad::PackageInputs);
        assert!(!data.claim_sysdata_load(false), "no library yet");
        // Giving up the wait must not cancel a load that can still run.
        data.finish(StartupLoad::Sysdata);
        assert!(data.claim_sysdata_load(true));
        assert!(!data.claim_sysdata_load(true));
    }

    #[test]
    fn finishing_twice_ends_one_wait() {
        let mut data = StartupPackageData::default();
        data.begin(true, true);
        assert!(data.finish(StartupLoad::Library));
        assert!(!data.finish(StartupLoad::Library));
    }
}
