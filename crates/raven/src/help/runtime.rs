//! The R a help lookup runs, and how much it may trust the workspace.

use std::path::PathBuf;
use std::process::Command;

use crate::workspace_trust::WorkspaceTrust;

/// The R executable a help lookup spawns, plus the workspace trust that decides
/// how it is started.
///
/// Help R processes run outside `RSubprocess`, without `--vanilla`, in the
/// server's working directory, which is normally the workspace root. In a
/// trusted workspace that is deliberate: a project `.Rprofile` that activates
/// renv lets help find renv-installed packages. In a restricted workspace (see
/// [`crate::workspace_trust`]) the same `.Rprofile` and `.Renviron` would be
/// repository code, so `HelpRuntime::command` adds `--vanilla` and runs R in a
/// fresh private directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelpRuntime {
    /// The R executable (`R` means a `PATH` lookup).
    pub r_path: PathBuf,
    /// Trust of the workspace the lookup serves.
    pub workspace_trust: WorkspaceTrust,
}

impl HelpRuntime {
    /// A lookup for a trusted workspace: R starts as it always has.
    pub fn trusted(r_path: impl Into<PathBuf>) -> Self {
        Self {
            r_path: r_path.into(),
            workspace_trust: WorkspaceTrust::Trusted,
        }
    }

    /// Start building the R command for a help lookup.
    ///
    /// For a restricted workspace the command gets `--vanilla` and a private
    /// working directory, and the returned guard owns that directory: keep it
    /// alive until the child exits. An error means the directory could not be
    /// created, and the caller must not spawn R at all.
    ///
    /// Stdin is null: R must never read the server's stdin, which is the LSP's
    /// JSON-RPC stream. The long-lived process replaces it with a private pipe.
    pub(crate) fn command(&self) -> std::io::Result<(Command, Option<tempfile::TempDir>)> {
        let mut cmd = Command::new(&self.r_path);
        cmd.stdin(std::process::Stdio::null());
        match self.workspace_trust {
            WorkspaceTrust::Trusted => Ok((cmd, None)),
            WorkspaceTrust::Restricted => {
                let dir = crate::workspace_trust::private_working_dir()?;
                cmd.arg("--vanilla").current_dir(dir.path());
                Ok((cmd, Some(dir)))
            }
        }
    }
}
