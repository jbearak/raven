import * as vscode from 'vscode';

/**
 * Workspace Trust (VS Code's Restricted Mode) for the extension's own
 * features. The language server has its own gate (`workspaceTrusted` at
 * `initialize`; see `crates/raven/src/workspace_trust.rs`).
 *
 * In Restricted Mode the extension runs no workspace code: it starts no R in
 * the workspace (R there loads the workspace `.Rprofile` / `.Renviron`, and
 * through them `renv/activate.R`), sends no code to an R console, and runs no
 * program a document names. Trust is read when a command runs, never cached,
 * so granting trust takes effect without a reload. Revoking it reloads the
 * window.
 *
 * Gated sites (keep this list complete when adding a feature that starts R
 * or another program, or sends code to one):
 * - Knit Preview: `runKnitPreview` in `knit/knit-commands.ts` (its own check).
 * - Knit export, both entries (editor toolbar, and the Export button of a
 *   preview panel, which a restored panel offers without knitting):
 *   `runExport` in `knit/export-commands.ts`. Pandoc runs the document's
 *   `pandoc_args`, whose `--filter` / `--lua-filter` run programs.
 * - Quarto Preview and Render: `runPreflightForValidatedUri` in
 *   `quarto/quarto-commands.ts` (its own check, with an injectable seam).
 * - Generate Package Database for CI: `run_packages_freeze` in
 *   `packages-freeze.ts`. `raven packages freeze` runs R in the workspace.
 * - The R console, in `send-to-r/`: `resolve_send_target` (every send to the
 *   chosen console), the `get_or_create_*` terminal functions (a new or
 *   existing managed terminal for any caller), the R terminal profiles,
 *   `send_code` (the last step of every write to a terminal, including the
 *   user's own active terminal), `send_to_positron`, and `send_to_vscode_r`.
 *   Choose R Console refuses too: its picker probes the user's shell for
 *   consoles.
 * - Where a command would act before reaching those (Source File saves the
 *   document; an empty chunk's `…AndMove` moves the cursor; the data
 *   viewer's Refresh asks first), it checks at its entry:
 *   `handle_send` / `handle_terminal_send` in `send-to-r/commands.ts`,
 *   `run_chunk_at` in `chunks/chunk-commands.ts`, `handleRefresh` in
 *   `data-viewer/panel.ts`.
 * - The debugger: `inspect_console` (Inspect Last Error and its marker and
 *   link) and `resolveDebugConfiguration` in `debugger/index.ts`. VS Code
 *   itself doesn't debug in Restricted Mode.
 * - R package build commands: `run_build_command` and
 *   `create_tasks_terminal` in `build-commands.ts`.
 *
 * Menus that lead only to these features also carry `isWorkspaceTrusted`.
 * Key bindings don't, so a key press says why nothing ran instead of falling
 * through to another binding.
 */

const MANAGE = 'Manage Workspace Trust';

/**
 * Returns true, after telling the user, when the workspace is in Restricted
 * Mode: the caller must then not run `feature`. Shows
 * `Raven: <feature> is disabled in untrusted workspaces.` with a button that
 * opens the trust manager. The message isn't awaited, so a key handler
 * returns at once.
 */
export function refuse_in_restricted_mode(feature: string): boolean {
    if (vscode.workspace.isTrusted) return false;
    void Promise.resolve(
        vscode.window.showInformationMessage(`Raven: ${feature} is disabled in untrusted workspaces.`, MANAGE),
    ).then((choice) => {
        if (choice === MANAGE) void vscode.commands.executeCommand('workbench.trust.manage');
    }, () => undefined);
    return true;
}

/**
 * Thrown by functions that would start or hand out an R console in
 * Restricted Mode, after the user has been told (see
 * `refuse_in_restricted_mode`).
 */
export class RestrictedModeError extends Error {
    constructor(feature: string) {
        super(`${feature} is disabled in untrusted workspaces`);
        this.name = 'RestrictedModeError';
    }
}

/** The feature name the R console gates use. */
export const R_CONSOLE_FEATURE = 'The R console';
