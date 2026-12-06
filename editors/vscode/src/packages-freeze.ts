import type { spawn as spawnFn } from 'node:child_process';
import * as vscode from 'vscode';
import { validateServerBinary } from './server-binary-check';
import { refuse_in_restricted_mode } from './workspace-trust';

/**
 * **Raven: Generate Package Database for CI** (`raven.packages.freeze`):
 * runs the server binary's `packages freeze` against the first workspace
 * folder, which writes `.raven/packages.json`. That runs R in the workspace,
 * which activates the project's renv, so it doesn't run in Restricted Mode
 * (see `workspace-trust.ts`). The `raven packages freeze` CLI itself always
 * runs: running it is the user's explicit choice.
 *
 * Registered manually (not via `executeCommandProvider.commands`, which must
 * stay `vec![]`; see CLAUDE.md) so vscode-languageclient doesn't
 * double-register it.
 */
export function register_packages_freeze_command(
    context: vscode.ExtensionContext,
    server_path: () => string,
): void {
    context.subscriptions.push(
        vscode.commands.registerCommand('raven.packages.freeze', () => run_packages_freeze(server_path())),
    );
}

/** Test seam: how `run_packages_freeze` starts the binary. */
export type FreezeDeps = { spawn?: typeof spawnFn };

export async function run_packages_freeze(server_path: string, deps: FreezeDeps = {}): Promise<void> {
    if (refuse_in_restricted_mode('Generate Package Database for CI')) return;
    const folder = vscode.workspace.workspaceFolders?.[0];
    if (!folder) {
        vscode.window.showErrorMessage(
            'Raven: open a workspace folder to generate its package database.',
        );
        return;
    }
    const binaryCheck = validateServerBinary(server_path);
    if (!binaryCheck.ok) {
        vscode.window.showErrorMessage(
            `Raven: cannot generate package database — server binary is unusable (${binaryCheck.reason}).`,
        );
        return;
    }
    const spawn = deps.spawn ?? (await import('node:child_process')).spawn;
    await vscode.window.withProgress(
        {
            location: vscode.ProgressLocation.Notification,
            title: 'Raven: generating package database…',
        },
        () =>
            new Promise<void>((resolve) => {
                // A failed spawn emits `error` and may then emit `close`:
                // report once.
                let reported = false;
                const report = (show: () => void) => {
                    if (reported) return;
                    reported = true;
                    show();
                    resolve();
                };
                const proc = spawn(
                    server_path,
                    ['packages', 'freeze', '--workspace', folder.uri.fsPath],
                    { cwd: folder.uri.fsPath },
                );
                let stderr = '';
                proc.stderr?.on('data', (d) => (stderr += d.toString()));
                proc.on('error', (err) => report(() => {
                    vscode.window.showErrorMessage(
                        `Raven: package database generation failed: ${err.message}`,
                    );
                }));
                proc.on('close', (code) => report(() => {
                    if (code === 0) {
                        vscode.window.showInformationMessage(
                            'Raven: wrote .raven/packages.json',
                        );
                    } else {
                        vscode.window.showErrorMessage(
                            `Raven: package database generation failed: ${stderr.trim()}`,
                        );
                    }
                }));
            }),
    );
}
