import * as vscode from 'vscode';

/**
 * Sets the `raven.isRPackage` context key, which gates the visibility of
 * Build commands and the package-tasks editor-title submenu.
 *
 * Detection mirrors the server-side rule documented in
 * `docs/r-package-dev.md` and `crates/raven/src/package_library.rs`:
 *
 *   - `raven.packages.packageMode = "enabled"`  → always on
 *   - `raven.packages.packageMode = "disabled"` → always off
 *   - `raven.packages.packageMode = "auto"`     → on iff the first workspace
 *     folder contains a regular DESCRIPTION file of at most 1 MiB
 *     whose `Package:` field is non-empty
 *
 * The context key is refreshed on activation, when the setting changes, and
 * whenever DESCRIPTION is created/edited/deleted at the workspace root.
 */

export const IS_R_PACKAGE_CONTEXT = 'raven.isRPackage';

// `\s*` may cross a newline, so a value on a continuation line counts. This
// once ended in `(\S.*?)\s*$`, a tail that always matched after `\S` but
// backtracked quadratically on a long run of spaces (90 s for 300,000).
const PACKAGE_FIELD_RE = /^Package:\s*\S/m;
const MAX_DESCRIPTION_BYTES = 1024 * 1024;

/** Whether DESCRIPTION text declares a non-empty `Package:` field. */
export function has_package_field(text: string): boolean {
    return PACKAGE_FIELD_RE.test(text);
}

export async function detect_r_package(): Promise<boolean> {
    const mode = vscode.workspace
        .getConfiguration('raven')
        .get<string>('packages.packageMode', 'auto');
    if (mode === 'enabled') return true;
    if (mode === 'disabled') return false;

    const folder = vscode.workspace.workspaceFolders?.[0];
    if (!folder) return false;
    const description_uri = vscode.Uri.joinPath(folder.uri, 'DESCRIPTION');
    try {
        // Activation and watcher events run even in Restricted Mode. A link
        // to a regular file has both bits set, but a device or FIFO can
        // report size zero and never finish reading.
        const stat = await vscode.workspace.fs.stat(description_uri);
        if (!(stat.type & vscode.FileType.File) || stat.size > MAX_DESCRIPTION_BYTES) return false;
        const bytes = await vscode.workspace.fs.readFile(description_uri);
        const text = Buffer.from(bytes).toString('utf8');
        return has_package_field(text);
    } catch {
        return false;
    }
}

async function refresh_context(): Promise<void> {
    const is_package = await detect_r_package();
    await vscode.commands.executeCommand(
        'setContext',
        IS_R_PACKAGE_CONTEXT,
        is_package,
    );
}

export function register_r_package_detection(
    context: vscode.ExtensionContext,
): void {
    void refresh_context();

    // The watcher is anchored to the first workspace folder's DESCRIPTION,
    // so it must be rebuilt when the workspace folder list changes —
    // otherwise a folder switch leaves the watcher pointed at the previous
    // root and edits to the new DESCRIPTION never re-trigger detection.
    let watcher_disposables: vscode.Disposable[] = [];
    const reset_description_watcher = (): void => {
        for (const d of watcher_disposables) d.dispose();
        watcher_disposables = [];
        const folder = vscode.workspace.workspaceFolders?.[0];
        if (!folder) return;
        // Pattern is anchored to the root DESCRIPTION; nested packages (e.g.
        // inst/extdata/DESCRIPTION inside a non-package workspace) shouldn't
        // toggle the context key.
        const pattern = new vscode.RelativePattern(folder, 'DESCRIPTION');
        const watcher = vscode.workspace.createFileSystemWatcher(pattern);
        watcher_disposables = [
            watcher,
            watcher.onDidCreate(refresh_context),
            watcher.onDidChange(refresh_context),
            watcher.onDidDelete(refresh_context),
        ];
    };
    reset_description_watcher();
    context.subscriptions.push({
        dispose: () => {
            for (const d of watcher_disposables) d.dispose();
        },
    });

    context.subscriptions.push(
        vscode.workspace.onDidChangeConfiguration((event) => {
            if (event.affectsConfiguration('raven.packages.packageMode')) {
                void refresh_context();
            }
        }),
        vscode.workspace.onDidChangeWorkspaceFolders(() => {
            reset_description_watcher();
            void refresh_context();
        }),
    );
}
