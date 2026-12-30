import * as vscode from 'vscode';
import {
    build_r_terminal_launch,
    forget_console_terminal,
    get_or_create_terminal_for,
    register_console_terminal,
    register_tasks_terminal,
    resolve_program,
    terminal_program_now,
    terminal_program_of,
    terminal_program_wanted,
} from './send-to-r';
import { send_to_positron_then_restart } from './send-to-r/positron-console';
import type { TerminalProgram } from './send-to-r/console-choice';
import { deliver_to_target, send_to_r_console, vscode_r_restart_hint, with_send_queue } from './send-to-r/console-send';
import { current_target, resolve_send_target } from './send-to-r/r-terminal-manager';
import { refuse_in_restricted_mode, RestrictedModeError } from './workspace-trust';

/**
 * "Raven Build:" commands — wrappers around the standard devtools workflows
 * (load_all, document, install, test, check, build). Names and behaviour
 * mirror RStudio's Build menu so users with existing muscle memory find what
 * they expect.
 *
 * Terminal routing:
 *   - `Load All`, `Document`, `Install and Restart` run in the active R
 *     terminal (the same one used by Send-to-R). Side effects on the
 *     interactive session are the point of these commands.
 *   - `Test Package`, `Check Package`, `Build Source Package` run in a
 *     dedicated "R: Package Tasks" terminal so they don't tie up the
 *     interactive prompt for the 20-60s+ they take. With Positron's console
 *     chosen they run there instead: Raven opens no R of its own, which might
 *     not be the R the user picked in Positron.
 */

export interface BuildCommand {
    id: string;
    /** Palette title (without the "Raven Build:" prefix). */
    title: string;
    /** Where the command runs. */
    target: 'r-console' | 'tasks';
    /**
     * The R code sent to the selected terminal, parameterized by a
     * pre-quoted R-string-literal representing the package path
     * (e.g. `"\"/Users/foo/pkg\""` or `"\".\""`). `installAndRestart`
     * composes its code in `run_install_and_restart` instead.
     */
    make_code?: (pkg_arg: string) => string;
}

export const BUILD_COMMANDS: BuildCommand[] = [
    {
        id: 'raven.build.loadAll',
        title: 'Load All',
        target: 'r-console',
        make_code: (pkg) => `devtools::load_all(${pkg})`,
    },
    {
        id: 'raven.build.document',
        title: 'Document',
        target: 'r-console',
        make_code: (pkg) => `devtools::document(${pkg})`,
    },
    {
        id: 'raven.build.installAndRestart',
        title: 'Install and Restart',
        target: 'r-console',
    },
    {
        id: 'raven.build.testPackage',
        title: 'Test Package',
        target: 'tasks',
        make_code: (pkg) => `devtools::test(${pkg})`,
    },
    {
        id: 'raven.build.checkPackage',
        title: 'Check Package',
        target: 'tasks',
        make_code: (pkg) => `devtools::check(${pkg})`,
    },
    {
        id: 'raven.build.buildSource',
        title: 'Build Source Package',
        target: 'tasks',
        make_code: (pkg) => `devtools::build(${pkg})`,
    },
];

/**
 * Compute the R-string-literal argument passed to every devtools call.
 *
 * The terminal's working directory can drift away from the package root
 * (the user runs `setwd()`, or the terminal launches from a subdirectory),
 * which means a bare `devtools::load_all()` would silently target the
 * wrong project. Resolving the path against the first workspace folder
 * keeps the build commands anchored to the package Raven detected.
 *
 * Falls back to `"."` only when no workspace folder is open — that's the
 * `raven.packages.packageMode = "enabled"` escape hatch for users who
 * force package mode without a DESCRIPTION-bearing root, and matches
 * devtools' own default.
 *
 * `JSON.stringify` of an absolute path produces a valid R double-quoted
 * string literal: identical escape rules for `\` and `"`, so Windows
 * paths like `C:\foo\bar` round-trip safely.
 */
export function get_package_path_arg(): string {
    const folder = vscode.workspace.workspaceFolders?.[0];
    if (!folder) return '"."';
    return JSON.stringify(folder.uri.fsPath);
}

const TASKS_TERMINAL_NAME = 'R: Package Tasks';
let tasks_terminal: vscode.Terminal | null = null;
// The program `tasks_terminal` runs, so a setting change that doesn't change
// it keeps the terminal.
let tasks_program: TerminalProgram | null = null;
// Shared in-flight promise so two tasks-group commands fired in quick
// succession (e.g. Test Package immediately followed by Check Package)
// don't both pass the `tasks_terminal` null check around the
// `await resolve_program()` yield point and spawn two terminals. Mirrors
// the `creation_in_flight` guard in `r-terminal-manager.ts`.
let tasks_creation_in_flight: Promise<vscode.Terminal> | null = null;

function handle_tasks_terminal_closed(terminal: vscode.Terminal): void {
    forget_console_terminal(terminal);
    if (terminal === tasks_terminal) {
        tasks_terminal = null;
    }
}

async function create_tasks_terminal(): Promise<vscode.Terminal> {
    // Backstop for `run_build_command`'s check.
    if (refuse_in_restricted_mode(BUILD_FEATURE)) throw new RestrictedModeError(BUILD_FEATURE);
    const program = await resolve_program();
    const launch = await build_r_terminal_launch(program);
    // Read before the terminal exists: a wait after that could keep one the
    // user has closed meanwhile.
    const wanted = await terminal_program_wanted();
    const terminal = vscode.window.createTerminal({
        name: TASKS_TERMINAL_NAME,
        shellPath: launch.shellPath,
        shellArgs: launch.shellArgs,
        isTransient: true,
    });
    register_tasks_terminal(terminal);
    if (launch.consoleSocket) register_console_terminal(terminal, launch.consoleSocket);
    // `resolve_program()` can yield for seconds (shell `which` validation,
    // or the not-found dialog). If the program changed during that
    // window, don't cache this now-stale terminal — the next call should
    // launch a fresh one with the updated program. The dialog itself can
    // change the setting, so compare programs rather than relying on the
    // config handler having cleared `tasks_creation_in_flight`.
    if (program === wanted) {
        tasks_terminal = terminal;
        tasks_program = program;
    }
    return terminal;
}

/**
 * Get-or-create the dedicated package-tasks terminal. Parallel to the
 * Send-to-R terminal slot: reuses `resolve_program()` so the user's
 * `raven.rTerminal.program` carries over, and uses `isTransient: true` to
 * opt out of VS Code's terminal restoration (a window restore would replay
 * scrollback into a fresh R process with no shared state).
 */
export async function get_or_create_tasks_terminal(): Promise<vscode.Terminal> {
    // A console chosen for this session changes the program without a
    // settings event, so check on every use. The old terminal keeps running
    // for its scrollback, as after a settings change.
    if (tasks_terminal) {
        const program = await terminal_program_wanted();
        if (tasks_program !== program) {
            tasks_terminal = null;
            tasks_program = null;
        }
    }
    if (tasks_terminal) return tasks_terminal;
    // Join a creation already under way, then check its terminal the same
    // way: a console chosen for this session while it was starting (its
    // binary probe can take a while) means a new terminal, and
    // `create_tasks_terminal` leaves a terminal it finds stale uncached.
    if (tasks_creation_in_flight) return tasks_creation_in_flight.then(() => get_or_create_tasks_terminal());
    const creation: Promise<vscode.Terminal> = create_tasks_terminal().finally(() => {
        // A settings change may have started a newer creation meanwhile.
        if (tasks_creation_in_flight === creation) tasks_creation_in_flight = null;
    });
    tasks_creation_in_flight = creation;
    return creation;
}

async function run_simple(code: string, target: 'r-console' | 'tasks'): Promise<void> {
    if (target === 'r-console' || current_target() === 'positron') {
        await send_to_r_console(code);
        return;
    }
    const terminal = await get_or_create_tasks_terminal();
    await deliver_to_target({ kind: 'terminal', terminal }, code);
}

/**
 * `Install and Restart`: install the package, then end the R session so a
 * fresh R is launched on next use. VS Code's stable terminal API doesn't
 * expose terminal output, so we can't watch for a sentinel — instead we
 * append `quit(save = "no")` to the install call. R exits when install
 * completes (or errors), and a one-shot close listener spawns a new R
 * terminal in the same pane.
 *
 * `tryCatch` keeps `quit()` running even if install fails, so the user
 * never ends up stuck in a broken half-restarted state. Failure output
 * remains visible in the closed-terminal scrollback.
 */
async function run_install_and_restart(
    context: vscode.ExtensionContext,
): Promise<void> {
    await with_send_queue(async () => {
        const target = await resolve_send_target();
        if (!target) return;
        const pkg_arg = get_package_path_arg();
        if (target.kind === 'positron') {
            await send_to_positron_then_restart(`devtools::install(${pkg_arg})`);
            return;
        }
        if (target.kind === 'vscode-r') {
            // Raven can't restart vscode-R's session, and can't see when
            // the install finishes, so send only the install and say what's
            // left to do without claiming it succeeded. Nothing is said
            // when vscode-R reports it sent nothing (its prompt cancelled).
            if (await deliver_to_target(target, `devtools::install(${pkg_arg})`)) {
                void vscode.window.showInformationMessage(
                    `Raven: sent devtools::install() to vscode-R. When it finishes, ${vscode_r_restart_hint()} to load the new version.`,
                );
            }
            return;
        }
        await install_and_restart_in(context, target.terminal, pkg_arg);
    });
}

async function install_and_restart_in(
    context: vscode.ExtensionContext,
    terminal: vscode.Terminal,
    pkg_arg: string,
): Promise<void> {
    const program = terminal_program_of(terminal);

    const code = [
        'local({',
        `  status <- tryCatch({ devtools::install(${pkg_arg}); "ok" },`,
        '    error = function(e) conditionMessage(e))',
        '  if (!identical(status, "ok"))',
        '    message("Raven: install failed: ", status)',
        '  quit(save = "no")',
        '})',
    ].join('\n');

    // Self-disposing one-shot listener — but also tracked in
    // `context.subscriptions` so it's disposed if the extension deactivates
    // before the terminal closes (otherwise the callback would later fire
    // against a torn-down module and spawn an orphaned terminal).
    const restart_listener = vscode.window.onDidCloseTerminal((closed) => {
        if (closed !== terminal) return;
        restart_listener.dispose();
        // Recreate so the user's next Send-to-R / Build command lands in a
        // fresh R session loaded with the newly installed package.
        if (program) {
            get_or_create_terminal_for(program).catch((err) => {
                console.warn('raven: could not reopen the R console:', err);
            });
        }
    });
    context.subscriptions.push(restart_listener);

    await deliver_to_target({ kind: 'terminal', terminal }, code);
}

/** The feature name Restricted Mode messages use for these commands. */
const BUILD_FEATURE = 'R Package Build';

/**
 * Runs a build command. In Restricted Mode none run (see
 * `workspace-trust.ts`): each starts R in the workspace or sends code to it.
 */
async function run_build_command(
    cmd: BuildCommand,
    context: vscode.ExtensionContext,
): Promise<void> {
    if (refuse_in_restricted_mode(BUILD_FEATURE)) return;
    if (cmd.id === 'raven.build.installAndRestart') {
        await run_install_and_restart(context);
        return;
    }
    if (!cmd.make_code) return;
    await run_simple(cmd.make_code(get_package_path_arg()), cmd.target);
}

export function register_build_commands(context: vscode.ExtensionContext): void {
    for (const cmd of BUILD_COMMANDS) {
        context.subscriptions.push(
            vscode.commands.registerCommand(cmd.id, () => run_build_command(cmd, context)),
        );
    }
    context.subscriptions.push(
        vscode.window.onDidCloseTerminal(handle_tasks_terminal_closed),
        // Mirror the `raven.rTerminal.program`-change behaviour in
        // `r-terminal-manager.ts`: clear the slot so the next build command
        // launches a fresh terminal with the newly-configured program. The
        // existing terminal keeps running so the user can read scrollback;
        // they close it themselves when they're done with it.
        vscode.workspace.onDidChangeConfiguration((event) => {
            if (!event.affectsConfiguration('raven.rTerminal.program')) return;
            const program = terminal_program_now();
            if (program === tasks_program) return;
            // The next task mustn't join a creation for the old setting: it
            // may be waiting for an answer to its not-found dialog.
            tasks_creation_in_flight = null;
            // Until the search for arf is done the program isn't known;
            // `get_or_create_tasks_terminal` then compares.
            if (program === undefined) return;
            tasks_terminal = null;
            tasks_program = null;
        }),
    );
}

/** Reset the tasks-terminal slot. Tests only. */
export function _reset_tasks_terminal_for_test(): void {
    tasks_terminal = null;
    tasks_program = null;
    tasks_creation_in_flight = null;
}
