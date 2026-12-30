import * as vscode from 'vscode';

/**
 * R-console activation gating.
 *
 * `raven.rConsole.activation` controls Raven's R-session features, in two
 * parts:
 *
 * - Commands that send code to R, and the menus that lead to them
 *   (`rCommandsEnabled`, context key `raven.rCommandsEnabled`): off only when
 *   the setting is `"disabled"`.
 * - What another R IDE in the same window would double
 *   (`resolveRConsoleActivation`, context key `raven.rConsoleEnabled`): key
 *   bindings, chunk navigation, highlighting and CodeLens, snippets in chunks,
 *   Knit and Quarto previews, and the debugger. The default `"auto"` leaves
 *   these to Positron, which binds the same keys and has its own versions.
 *
 * In Positron, code goes to Positron's R console unless the user names another
 * (see `effective_target` in `send-to-r/console-choice.ts`). vscode-R
 * (REditorSupport) turns nothing off: Raven asks which console to use and
 * offers vscode-R's terminal as one choice (see `send-to-r/console-picker.ts`).
 * The help viewer is unaffected. See docs/coexistence.md.
 */

export type RConsoleActivation = 'enabled' | 'disabled' | 'auto';
export type RConsoleResolved = 'enabled' | 'disabled';

const REDITORSUPPORT_EXTENSION_ID = 'REditorSupport.r';
const VSCODE_R_NOTICE_SHOWN_KEY = 'raven.rConsoleVscodeRNoticeShown';
const COEXISTENCE_URL = 'https://github.com/jbearak/raven/blob/main/docs/coexistence.md';

export function readRConsoleActivation(): RConsoleActivation {
    const raw = vscode.workspace.getConfiguration('raven.rConsole')
        .get<string>('activation', 'auto');
    if (raw === 'enabled' || raw === 'disabled' || raw === 'auto') return raw;
    return 'auto';
}

/** True when the host is Positron (a VS Code fork by Posit). */
export function isPositron(appName: string = vscode.env.appName): boolean {
    return appName.toLowerCase().includes('positron');
}

/** True when the REditorSupport (R) extension is installed and enabled. */
export function isREditorSupportActive(): boolean {
    const ext = vscode.extensions.getExtension(REDITORSUPPORT_EXTENSION_ID);
    return ext !== undefined;
}

/** Whether the commands that send code to an R console are on. */
export function rCommandsEnabled(setting: RConsoleActivation = readRConsoleActivation()): boolean {
    return setting !== 'disabled';
}

/** Whether the features Positron has its own versions of are on. */
export function resolveRConsoleActivation(
    setting: RConsoleActivation = readRConsoleActivation(),
    positron: boolean = isPositron(),
): RConsoleResolved {
    if (setting === 'auto') return positron ? 'disabled' : 'enabled';
    return setting;
}

/**
 * One-time notice for vscode-R users: Raven's R console used to stay off
 * next to vscode-R and now runs alongside it. Shown once, at activation,
 * when vscode-R is installed and the setting is `auto`.
 */
export async function notifyVscodeRCoexistence(
    context: vscode.ExtensionContext,
): Promise<void> {
    if (readRConsoleActivation() !== 'auto' || isPositron()) return;
    if (!isREditorSupportActive()) return;
    if (context.globalState.get<boolean>(VSCODE_R_NOTICE_SHOWN_KEY)) return;
    await context.globalState.update(VSCODE_R_NOTICE_SHOWN_KEY, true);

    const LEARN_MORE = 'Learn more';
    const choice = await vscode.window.showInformationMessage(
        "Raven's R console now runs alongside vscode-R. When you first send code, Raven asks which console to use, unless you've changed raven.rTerminal.program.",
        LEARN_MORE,
    );
    if (choice === LEARN_MORE) {
        await vscode.env.openExternal(vscode.Uri.parse(COEXISTENCE_URL));
    }
}

/**
 * Watches for changes to `raven.rConsole.activation`. When a change turns
 * anything on or off, prompts the user to reload the window so the new state
 * takes effect: Raven does not dynamically tear down or stand up R-session
 * services mid-session.
 */
export function registerActivationReactivity(context: vscode.ExtensionContext): void {
    const resolve = () => `${rCommandsEnabled()} ${resolveRConsoleActivation()}`;
    let last = resolve();

    context.subscriptions.push(
        vscode.workspace.onDidChangeConfiguration(async event => {
            if (!event.affectsConfiguration('raven.rConsole.activation')) return;
            const next = resolve();
            if (next === last) return;
            last = next;
            const RELOAD = 'Reload Window';
            const choice = await vscode.window.showInformationMessage(
                "You changed which of Raven's R console features are on. Reload the window to apply the change.",
                RELOAD,
            );
            if (choice === RELOAD) {
                await vscode.commands.executeCommand('workbench.action.reloadWindow');
            }
        }),
    );
}
