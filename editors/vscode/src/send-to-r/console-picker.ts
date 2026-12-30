import { execFile } from 'child_process';
import { promisify } from 'util';
import * as vscode from 'vscode';
import { has_positron_console } from './positron-console';
import {
    available_consoles,
    ConsoleTarget,
    DETECTABLE_PROGRAMS,
    DetectableProgram,
    DetectedPrograms,
    detection_script,
    parse_detection_output,
} from './console-choice';

/**
 * The "Send R code to" quick pick: which console sends go to, for this
 * session or for all sessions, and the search for installed consoles that the
 * picker and `auto` share. Resolution and session state live in
 * `r-terminal-manager.ts`.
 */

export const REDITORSUPPORT_EXTENSION_ID = 'REditorSupport.r';

export type PickScope = 'session' | 'all';
export type ConsolePick = { target: ConsoleTarget; scope: PickScope };
export type PickerOptions = {
    /**
     * Whether to offer consoles Raven doesn't launch (Positron's, vscode-R's).
     * False for the terminal profile dropdown, which needs a terminal program.
     */
    include_external: boolean;
};

const exec_file_async = promisify(execFile);
const DETECTION_TIMEOUT_MS = 5000;

/**
 * Runs `script` in the user's interactive login shell, which sees rc-file PATH
 * additions (conda, pyenv, homebrew shellenv) that the extension host's own
 * PATH may lack, and returns what it printed. Rejects if it fails or takes
 * longer than `timeout_ms`.
 *
 * Sends wait for this, so an rc file must not be able to hold it up: a shell
 * that waits for input reads end of file, and one that takes too long is
 * killed with SIGKILL, because interactive shells ignore SIGTERM.
 */
export async function run_in_login_shell(script: string, timeout_ms = DETECTION_TIMEOUT_MS): Promise<string> {
    const running = exec_file_async(process.env.SHELL ?? '/bin/sh', ['-ilc', script], {
        timeout: timeout_ms,
        killSignal: 'SIGKILL',
    });
    running.child.stdin?.end();
    return (await running).stdout;
}

async function detect_unix(): Promise<DetectedPrograms> {
    try {
        return parse_detection_output(await run_in_login_shell(detection_script()));
    } catch {
        return new Map();
    }
}

async function detect_windows(): Promise<DetectedPrograms> {
    const found = new Map<DetectableProgram, string>();
    await Promise.all(DETECTABLE_PROGRAMS.map(async (program) => {
        try {
            await exec_file_async('where.exe', [program], { timeout: DETECTION_TIMEOUT_MS });
            // `where` searches the PATH VS Code launches terminals with.
            found.set(program, program);
        } catch {
            // Not found (or `where` timed out): not installed.
        }
    }));
    return found;
}

function default_detector(): Promise<DetectedPrograms> {
    return process.platform === 'win32' ? detect_windows() : detect_unix();
}

let detector: () => Promise<DetectedPrograms> = default_detector;
// Detection runs once per session, when a console is first needed, never while
// the extension loads. It runs again only when the user opens the terminal
// profile of a program it didn't find (`search_consoles_again`). It isn't
// persisted, so a program uninstalled since is noticed next session.
let detection: Promise<DetectedPrograms> | null = null;
// What it found, once it has finished.
let detected_programs: DetectedPrograms | null = null;
let repeat_detection: Promise<DetectedPrograms> | null = null;

/** The third-party consoles installed on this machine. */
export function detect_consoles(): Promise<DetectedPrograms> {
    detection ??= detector().then((found) => (detected_programs = found));
    return detection;
}

/**
 * `detect_consoles`, searching again if that has finished, for a program
 * installed since.
 */
export function search_consoles_again(): Promise<DetectedPrograms> {
    if (!detected_programs) return detect_consoles();
    repeat_detection ??= detector().then((found) => {
        detected_programs = found;
        detection = Promise.resolve(found);
        return found;
    }).finally(() => { repeat_detection = null; });
    return repeat_detection;
}

/** What `detect_consoles` found, or undefined if it hasn't finished. */
export function detected_consoles(): DetectedPrograms | undefined {
    return detected_programs ?? undefined;
}

export function _set_detector_for_test(
    fn: (() => Promise<DetectedPrograms>) | null,
): void {
    detector = fn ?? default_detector;
    detection = null;
    detected_programs = null;
    repeat_detection = null;
}

export function is_vscode_r_installed(): boolean {
    return vscode.extensions.getExtension(REDITORSUPPORT_EXTENSION_ID) !== undefined;
}

type TargetItem = vscode.QuickPickItem & { target: ConsoleTarget };

// The details say why they come in that order.
const TARGET_ITEMS: Record<ConsoleTarget, TargetItem> = {
    positron: {
        target: 'positron',
        label: "Positron's R console",
        detail: "Works with Positron's plots, variables, and data explorer",
    },
    arf: {
        target: 'arf',
        label: 'arf',
        detail: 'Recommended: a separate project devoted to the R console',
    },
    'vscode-R': {
        target: 'vscode-R',
        label: 'vscode-R',
        detail: "vscode-R's R terminal, with its plot, data, and workspace viewers",
    },
    raven: {
        target: 'raven',
        label: "Raven's R console",
        detail: "Built in, for when you don't have arf or want the debugger",
    },
    R: { target: 'R', label: 'R command line', detail: 'The standard R console' },
};

/** Display label for a target, as the picker shows it. */
export function target_label(target: ConsoleTarget): string {
    return TARGET_ITEMS[target].label;
}

function target_items(
    options: PickerOptions,
    detected: DetectedPrograms,
): TargetItem[] {
    return available_consoles(detected, {
        positron: options.include_external && has_positron_console(),
        vscode_r: options.include_external && is_vscode_r_installed(),
    }).map((target) => (options.include_external && target === 'arf' && has_positron_console()
        // There, Positron's console is the one recommended.
        ? { ...TARGET_ITEMS.arf, detail: 'A separate project devoted to the R console' }
        : TARGET_ITEMS[target]));
}

/**
 * Step 1: which console. Opens at once, and lists the consoles when the search
 * for arf is done (at most `DETECTION_TIMEOUT_MS`). arf goes first,
 * so it can't join a list already on screen: VS Code identifies rows by
 * position, and an Enter on its way would pick the row that moved there.
 */
function pick_target(options: PickerOptions): Promise<ConsoleTarget | undefined> {
    return new Promise((resolve) => {
        const quick_pick = vscode.window.createQuickPick<TargetItem>();
        quick_pick.title = 'Send R code to';
        quick_pick.placeholder = 'Looking for R consoles…';
        quick_pick.busy = true;
        let settled = false;
        const finish = (target: ConsoleTarget | undefined) => {
            if (settled) return;
            settled = true;
            resolve(target);
            quick_pick.dispose();
        };
        void detect_consoles().then((detected) => {
            if (settled) return;
            quick_pick.placeholder = 'Choose an R console (recommended first)';
            quick_pick.items = target_items(options, detected);
            quick_pick.busy = false;
        });
        quick_pick.onDidAccept(() => {
            // Nothing is selected while the list is empty.
            const target = quick_pick.selectedItems[0]?.target;
            if (target) finish(target);
        });
        quick_pick.onDidHide(() => finish(undefined));
        quick_pick.show();
    });
}

type ScopeItem = vscode.QuickPickItem & { scope: PickScope };

/** Step 2: for how long. */
async function pick_scope(target: ConsoleTarget): Promise<PickScope | undefined> {
    const items: ScopeItem[] = [
        { scope: 'session', label: 'This session', detail: 'Until you close or reload this window' },
        {
            scope: 'all',
            label: 'All sessions',
            detail: 'Saves raven.rTerminal.program in your user settings',
        },
    ];
    const picked = await vscode.window.showQuickPick(items, {
        title: `Use ${target_label(target)} for`,
    });
    return picked?.scope;
}

async function default_picker(options: PickerOptions): Promise<ConsolePick | undefined> {
    const target = await pick_target(options);
    if (!target) return undefined;
    const scope = await pick_scope(target);
    if (!scope) return undefined;
    return { target, scope };
}

let picker: (options: PickerOptions) => Promise<ConsolePick | undefined> = default_picker;

/** Shows the picker. `undefined` means the user cancelled at either step. */
export function show_console_picker(options: PickerOptions): Promise<ConsolePick | undefined> {
    return picker(options);
}

export function _set_picker_for_test(
    fn: ((options: PickerOptions) => Promise<ConsolePick | undefined>) | null,
): void {
    picker = fn ?? default_picker;
}
