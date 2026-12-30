import * as crypto from 'crypto';
import * as vscode from 'vscode';
import { PlotServices } from '../plot';
import {
    build_terminal_env,
    generate_profile_source,
    write_profile_file,
    RavenPlotEnv,
} from '../plot/r-bootstrap-profile';
import * as path from 'path';
import { PendingProfile, take_pending_profile, TERMINAL_ID_ENV } from './pending-profiles';
import {
    console_socket_of,
    forget_console_terminal,
    make_console_socket_path,
    register_console_terminal,
} from './console-ipc';
import {
    auto_program_for,
    ConsoleTarget,
    effective_target,
    is_detectable_program,
    is_terminal_program,
    keep_session_choice_after_setting_change,
    parse_program_setting,
    ProgramSetting,
    TERMINAL_PROGRAMS,
    terminal_name_for,
    TerminalProgram,
} from './console-choice';
import {
    ConsolePick,
    detect_consoles,
    detected_consoles,
    PickerOptions,
    run_in_login_shell,
    search_consoles_again,
    show_console_picker,
    target_label,
} from './console-picker';
import { resolveRConsoleActivation } from '../r-console-activation';
import { has_positron_console } from './positron-console';
import { console_binary, ServerBinaries } from './console-binary';
import { R_CONSOLE_FEATURE, refuse_in_restricted_mode, RestrictedModeError } from '../workspace-trust';

/**
 * Raven-managed R terminals and which console sends go to.
 *
 * `raven.rTerminal.program` is `ask` (default), `auto`, or a fixed target.
 * The effective target is the session choice (set by the console picker) if
 * any, else the setting; see `effective_target`. It decides which console
 * Raven opens when none is running. While managed terminals are open, sends
 * follow the one the user was last in or opened last, whatever it runs: a
 * console opened from the profile dropdown is used without choosing it again,
 * and once the debugger has opened Raven's console, code goes there and can
 * hit breakpoints. Two exceptions: right after **Raven: Choose R Console**
 * sends go to the console chosen (`choice_awaits_terminal`), and with
 * `positron` or `vscode-R` they always go to that console, which Raven doesn't
 * track. In Positron `ask` and `auto` mean `positron`.
 *
 * Elsewhere, `auto` launches arf if it is installed, else Raven's console, and so does
 * every launch that can't ask (`resolve_program`).
 *
 * In Restricted Mode no R console starts or is handed out: see
 * `workspace-trust.ts`. R started in the workspace loads its `.Rprofile`.
 */

/** The **R** profile. Each program also has its own: `<PROFILE_ID>.<program>`. */
const PROFILE_ID = 'raven.rTerminal';
const PENDING_TTL_MS = 30_000;

let plot_services: PlotServices | null = null;
let server_binaries_getter: (() => ServerBinaries) | null = null;
// Configured server binaries already reported as lacking `console`.
const console_fallback_reported = new Set<string>();
let extension_context: vscode.ExtensionContext | null = null;
// The in-flight profile write, if any, so concurrent launches share it instead
// of racing on the same temp path inside write_profile_file.
let profile_write_promise: Promise<string> | null = null;

// Every live Raven-managed terminal and the program it runs. Map order is
// recency: `touch` moves a terminal to the end when it becomes active.
const managed_terminals = new Map<vscode.Terminal, TerminalProgram>();
const creation_in_flight = new Map<TerminalProgram, Promise<vscode.Terminal>>();
// Profile launches VS Code hasn't opened yet, keyed by RAVEN_TERMINAL_ID.
const pending_profiles = new Map<string, PendingProfile>();
const terminal_to_session_id = new WeakMap<vscode.Terminal, string>();
// The package-tasks terminals `build-commands.ts` opened.
const tasks_terminals = new WeakSet<vscode.Terminal>();

// What the user picked this session; beats the setting. In memory only.
let session_choice: ConsoleTarget | null = null;
// The user chose a console that has no terminal yet, so the next send opens
// one instead of following an open terminal that runs something else.
let choice_awaits_terminal = false;
// At most one picker is open; other callers wait for it, then re-resolve.
let open_picker: Promise<ConsolePick | undefined> | null = null;

/** `raven.rTerminal.program` value for Raven's built-in console. */
export const RAVEN_CONSOLE_PROGRAM: TerminalProgram = 'raven';

function read_program_setting(): ProgramSetting {
    return parse_program_setting(
        vscode.workspace.getConfiguration('raven.rTerminal').get<string>('program'),
    );
}

/** The target sends use right now, `auto`, or `undefined` to ask. */
export function current_target(): ConsoleTarget | 'auto' | undefined {
    return effective_target(session_choice, read_program_setting(), has_positron_console());
}

function touch(terminal: vscode.Terminal): void {
    const program = managed_terminals.get(terminal);
    if (program === undefined) return;
    managed_terminals.delete(terminal);
    managed_terminals.set(terminal, program);
}

function most_recent(
    accept: (terminal: vscode.Terminal, program: TerminalProgram) => boolean = () => true,
): vscode.Terminal | undefined {
    const entries = Array.from(managed_terminals);
    for (let i = entries.length - 1; i >= 0; i--) {
        if (accept(entries[i][0], entries[i][1])) return entries[i][0];
    }
    return undefined;
}

function add_managed_terminal(terminal: vscode.Terminal, program: TerminalProgram): void {
    managed_terminals.set(terminal, program);
    if (program === session_choice) choice_awaits_terminal = false;
}

/** The program a managed terminal runs, or undefined for other terminals. */
export function terminal_program_of(terminal: vscode.Terminal): TerminalProgram | undefined {
    return managed_terminals.get(terminal);
}

/** Records a package-tasks terminal, which sends never use. */
export function register_tasks_terminal(terminal: vscode.Terminal): void {
    tasks_terminals.add(terminal);
}

/** Whether Raven opened `terminal`, whatever it runs. */
export function is_raven_terminal(terminal: vscode.Terminal): boolean {
    return managed_terminals.has(terminal) || tasks_terminals.has(terminal) || console_socket_of(terminal) !== undefined;
}

/**
 * The program a terminal opened without asking would run, without prompting:
 * the effective target if it's a terminal program, else what `auto` launches.
 * Undefined while that isn't known yet, before the search for arf is done.
 */
export function terminal_program_now(): TerminalProgram | undefined {
    const target = current_target();
    if (is_terminal_program(target)) return target;
    const detected = detected_consoles();
    return detected && auto_program_for(detected);
}

/**
 * `terminal_program_now`, after the search for arf if that decides it. Reads
 * the choice and the setting again after the search, because the user may
 * change either meanwhile.
 */
export async function terminal_program_wanted(): Promise<TerminalProgram> {
    for (;;) {
        const program = terminal_program_now();
        if (program) return program;
        await detect_consoles();
    }
}

/** The managed terminal whose R reports as plot/data-viewer `session_id`. */
export function terminal_for_session(session_id: string): vscode.Terminal | undefined {
    for (const terminal of managed_terminals.keys()) {
        if (terminal_to_session_id.get(terminal) === session_id) return terminal;
    }
    return undefined;
}

async function apply_pick(pick: ConsolePick): Promise<void> {
    session_choice = pick.target;
    const running = most_recent((_, program) => program === pick.target);
    if (running) touch(running);
    choice_awaits_terminal = is_terminal_program(pick.target) && !running;
    if (pick.scope !== 'all') return;
    const config = vscode.workspace.getConfiguration('raven.rTerminal');
    try {
        await config.update('program', pick.target, vscode.ConfigurationTarget.Global);
    } catch (err) {
        // The session choice already holds, so the send goes ahead.
        const message = err instanceof Error ? err.message : String(err);
        void vscode.window.showWarningMessage(
            `Raven: couldn't save raven.rTerminal.program to your user settings (${message}). Raven uses ${target_label(pick.target)} for this session.`,
        );
        return;
    }
    const inspected = config.inspect<string>('program');
    if (inspected?.workspaceValue !== undefined || inspected?.workspaceFolderValue !== undefined) {
        void vscode.window.showWarningMessage(
            `Raven: this workspace sets raven.rTerminal.program, which overrides your user setting. Raven uses ${target_label(pick.target)} for the rest of this session.`,
        );
    }
}

function open_console_picker(options: PickerOptions): Promise<ConsolePick | undefined> {
    const picking: Promise<ConsolePick | undefined> = (async () => {
        const pick = await show_console_picker(options);
        if (pick) await apply_pick(pick);
        return pick;
    })().finally(() => {
        if (open_picker === picking) open_picker = null;
    });
    open_picker = picking;
    return picking;
}

/**
 * **Raven: Choose R Console**. Sets the session choice (and the setting, for
 * "All sessions"); existing terminals keep running. If none runs the new
 * choice, the next send opens one, even if the user goes to another managed
 * terminal first; opening one from the profile dropdown supersedes that.
 * Otherwise sends go to the running one until the user goes to another.
 * Joins a picker that is already open.
 */
export async function choose_r_console(): Promise<ConsolePick | undefined> {
    if (open_picker) return open_picker;
    return open_console_picker({ include_external: true });
}

/** Where a send goes. */
export type SendTarget =
    | { kind: 'terminal'; terminal: vscode.Terminal }
    | { kind: 'positron' }
    | { kind: 'vscode-r' };

/**
 * Where code sent from the editor goes, asking if the setting is `ask` and no
 * console is chosen. Returns null when the user cancels that question.
 * Cancelling **Raven: Choose R Console** changes nothing, so a send that has
 * somewhere to go doesn't stop for it.
 *
 * An open managed terminal (the one last active or opened) is used as it is,
 * whatever it runs; the choice and the setting pick the console to open when
 * there is none. See the module doc for the exceptions.
 */
export async function resolve_send_target(): Promise<SendTarget | null> {
    if (refuse_in_restricted_mode(R_CONSOLE_FEATURE)) return null;
    for (;;) {
        if (open_picker) {
            if (!(await open_picker) && current_target() === undefined && !most_recent()) return null;
            continue;
        }
        const target = current_target();
        if (target === 'positron') return { kind: 'positron' };
        if (target === 'vscode-R') return { kind: 'vscode-r' };
        const open = open_terminal_for_sends();
        if (open) return { kind: 'terminal', terminal: open };
        if (target === undefined) {
            if (!(await open_console_picker({ include_external: true }))) return null;
            continue;
        }
        if (target === 'auto') {
            const detected = detected_consoles();
            if (!detected) {
                // The user may choose or open a console during the search.
                await detect_consoles();
                continue;
            }
            return { kind: 'terminal', terminal: await get_or_create_terminal_for(auto_program_for(detected)) };
        }
        return { kind: 'terminal', terminal: await get_or_create_terminal_for(target) };
    }
}

/** The open terminal sends follow, or undefined to open the effective target. */
function open_terminal_for_sends(): vscode.Terminal | undefined {
    return choice_awaits_terminal ? undefined : most_recent();
}

/**
 * Program for the **R** terminal profile: the effective target if it's a
 * terminal program or `auto`, else the picker without Positron and vscode-R
 * (whose consoles Raven can't launch). Throws `CancellationError` when the user cancels.
 */
async function resolve_profile_program(): Promise<TerminalProgram> {
    for (;;) {
        if (open_picker) {
            if (!(await open_picker) && current_target() === undefined) throw new vscode.CancellationError();
            continue;
        }
        const target = current_target();
        if (is_terminal_program(target)) return launch_program_for(target);
        if (target === 'auto') {
            const detected = detected_consoles();
            if (detected) return auto_program_for(detected);
            // The user may choose a console during the search.
            await detect_consoles();
            continue;
        }
        if (!(await open_console_picker({ include_external: false }))) {
            throw new vscode.CancellationError();
        }
    }
}

/**
 * `program` for its own terminal profile, once it is known to be installed.
 * VS Code lists every profile an extension declares, so arf is in the
 * dropdown even when it isn't installed: then this throws an error that says
 * so, which VS Code shows. A program the session's search missed is searched for
 * again, because the user may have installed it since.
 */
async function installed_program(program: TerminalProgram): Promise<TerminalProgram> {
    if (!is_detectable_program(program) || detected_command(program) !== undefined) return program;
    if ((await search_consoles_again()).has(program)) return program;
    throw new Error(
        `Raven: couldn't open ${terminal_name_for(program)} because ${program} wasn't found on your shell's PATH. Install ${program}, or choose another R console.`,
    );
}

/** Test-only: reset the session choice and any open picker. */
export function _reset_console_choice_for_test(): void {
    session_choice = null;
    choice_awaits_terminal = false;
    open_picker = null;
}

/** Test-only: the session choice. */
export function _session_choice_for_test(): ConsoleTarget | null {
    return session_choice;
}

/**
 * Applies a `raven.rTerminal.program` change: drops the session choice unless
 * it matches the new value (see `keep_session_choice_after_setting_change`).
 * Managed terminals stay tracked, and sends keep following them.
 */
export function _on_program_setting_changed(): void {
    const config = vscode.workspace.getConfiguration('raven.rTerminal');
    if (!keep_session_choice_after_setting_change(
        session_choice,
        config.inspect<string>('program')?.globalValue,
        config.get<string>('program'),
    )) {
        session_choice = null;
        choice_awaits_terminal = false;
    }
    session_user_kept.clear();
}

/** How to launch an R terminal for a resolved program. */
export type RTerminalLaunch = {
    shellPath: string;
    shellArgs: string[];
    /** Set when the terminal runs Raven's console: where it listens for code. */
    consoleSocket?: string;
};

/**
 * The binary that runs Raven's console, or undefined before activation. A
 * configured `raven.server.path` without the `console` subcommand (an older
 * Raven) is skipped for the bundled binary, saying so once per path; see
 * `console-binary.ts`.
 */
async function resolve_console_binary(): Promise<string | undefined> {
    if (!server_binaries_getter) return undefined;
    return console_binary(server_binaries_getter(), (configured) => {
        if (console_fallback_reported.has(configured)) return;
        console_fallback_reported.add(configured);
        void vscode.window.showWarningMessage(
            `Raven: raven.server.path "${configured}" can't run Raven's R console (it has no \`console\` command; it may be an older Raven). The R console uses the binary bundled with the extension instead. Update raven.server.path or clear it to use the bundled binary everywhere.`,
        );
    });
}

/**
 * Launch spec for `program` (a `resolve_program()` result). Raven's console is
 * the server binary's `console` subcommand; it finds R itself and falls back
 * to plain R if it can't embed it, so it needs no PATH check.
 */
export async function build_r_terminal_launch(program: TerminalProgram): Promise<RTerminalLaunch> {
    const binary = program === RAVEN_CONSOLE_PROGRAM ? await resolve_console_binary() : undefined;
    if (binary === undefined) {
        return { shellPath: detected_command(program) ?? program, shellArgs: R_ARGS };
    }
    const socket = make_console_socket_path();
    return {
        shellPath: binary,
        shellArgs: console_args(socket),
        consoleSocket: socket,
    };
}

/** The command this session's search found `program` at, if it did. */
function detected_command(program: TerminalProgram): string | undefined {
    return is_detectable_program(program) ? detected_consoles()?.get(program) : undefined;
}

const R_ARGS = ['--no-save', '--no-restore'];

/** Arguments of Raven's console listening on `socket`. */
function console_args(socket: string): string[] {
    const config = vscode.workspace.getConfiguration('raven.console');
    // The debugger's DAP socket sits next to the IPC socket (see
    // debugger/index.ts `dap_socket_for`). Without the extension's half of the
    // debugger, which `auto` leaves off in Positron, nothing would connect.
    const dap = resolveRConsoleActivation() === 'enabled' && vscode.workspace.getConfiguration('raven.debugger').get<boolean>('enabled', true)
        ? ['--dap', path.join(path.dirname(socket), 'd')]
        : [];
    return [
        'console',
        '--ipc', socket,
        ...dap,
        '--edit-mode', config.get<string>('editMode', 'emacs'),
        '--color-output', config.get<string>('colorOutput', 'streams'),
        ...R_ARGS,
    ];
}

const SAFE_PROGRAM_NAME = /^[A-Za-z0-9._-]+$/;

// Per-machine "shell found this program" record (ExtensionContext.globalState,
// which doesn't sync). Only successes are persisted: once the shell has
// validated a program on this machine, we never re-spawn the shell to check
// again. Failures are not persisted — next session we re-validate, in case
// the user has since installed the program.
const VALIDATED_KEY_PREFIX = 'rTerminal.programValidated.';

function is_program_validated_on_this_machine(program: string): boolean {
    return extension_context?.globalState.get<boolean>(VALIDATED_KEY_PREFIX + program) === true;
}

/**
 * Test-only setter. The bundled extension sets `extension_context` from its
 * own copy of this module (esbuild inlines the source). The test runner
 * imports a SEPARATE compiled copy from `out/`, whose `extension_context`
 * is never written by the bundle. Tests that exercise the persistence path
 * must wire `extension_context` themselves via this setter.
 */
export function _set_extension_context_for_test(
    ctx: vscode.ExtensionContext | null,
): void {
    extension_context = ctx;
}

async function persist_program_validated(program: string): Promise<void> {
    await extension_context?.globalState.update(VALIDATED_KEY_PREFIX + program, true);
}

// Per-session: the user opted to keep a program we couldn't find. Don't
// re-prompt for the rest of this session; next session we'll re-check.
const session_user_kept = new Set<string>();

export async function _clear_validation_state_for_test(): Promise<void> {
    session_user_kept.clear();
    const ctx = extension_context;
    if (!ctx) return;
    for (const key of ctx.globalState.keys()) {
        if (key.startsWith(VALIDATED_KEY_PREFIX)) {
            await ctx.globalState.update(key, undefined);
        }
    }
}

/**
 * Test-only: forget any cached terminal so the next `get_or_create_r_terminal()`
 * goes through the full creation path. Used by integration suites that follow
 * a suite which stubbed `vscode.window.createTerminal` and left the bundled
 * extension caching a fake terminal whose `dispose()` is a no-op and which is
 * invisible to `vscode.window.onDidCloseTerminal`. Without this hook the cache
 * survives forever and downstream tests that need a real R session fail with
 * a 60-second timeout because their `sendText` lands in the dead stub.
 */
export function _dispose_cached_r_terminal_for_test(): void {
    managed_terminals.clear();
    creation_in_flight.clear();
    pending_profiles.clear();
}

// Probes for the program in the user's interactive-login shell, where rc-file
// PATH additions (conda, pyenv, asdf, homebrew shellenv) are visible — unlike
// the extension host's process.env.PATH. Returns false on missing/timeout.
async function shell_can_find_program(program: string): Promise<boolean> {
    if (process.platform === 'win32') return true; // skip; cmd/pwsh/wsl shells vary too much
    if (!SAFE_PROGRAM_NAME.test(program)) return false;
    try {
        await run_in_login_shell(`command -v ${program} >/dev/null 2>&1`);
        return true;
    } catch {
        return false;
    }
}

// Indirection for tests; production code uses shell_can_find_program.
let _validator: (program: string) => Promise<boolean> = shell_can_find_program;

export function _set_validator_for_test(
    v: ((program: string) => Promise<boolean>) | null,
): void {
    _validator = v ?? shell_can_find_program;
}

// Checks that an explicitly configured program can launch. Once a program has been
// shell-validated on this machine, persisted state short-circuits everything
// and we never re-spawn the shell. Otherwise we re-validate on every launch:
// the user may have installed the program mid-session, and the next launch
// should pick that up and persist. If validation still fails, we prompt at
// most once per session — the switch makes Raven's console the session choice
// and, when the missing program is the user value, updates the Global (==
// per-machine in Remote-SSH) setting (see `switch_to_raven_console`); Keep /
// dismiss proceeds with the configured value and VS Code surfaces any real launch
// failure (e.g. for setups where terminal.integrated.env.* extends PATH only
// inside the terminal).
async function validate_program(configured: TerminalProgram): Promise<TerminalProgram> {
    if (configured === 'R') return 'R';
    // Raven's console is bundled (no PATH check).
    if (configured === RAVEN_CONSOLE_PROGRAM) return RAVEN_CONSOLE_PROGRAM;
    if (is_program_validated_on_this_machine(configured)) return configured;

    if (await _validator(configured)) {
        await persist_program_validated(configured);
        return configured;
    }

    // Validator failed. If the user already answered this session, proceed
    // silently — but we still re-ran the validator above, so a mid-session
    // install gets picked up and persisted.
    if (session_user_kept.has(configured)) return configured;

    const SWITCH = "Switch to Raven's console";
    const KEEP = 'Keep';
    const choice = await vscode.window.showWarningMessage(
        `Raven: '${configured}' was not found in your shell PATH. The R terminal will likely fail to launch. Switch to Raven's R console on this machine?`,
        SWITCH,
        KEEP,
    );
    if (choice === SWITCH) {
        await switch_to_raven_console(configured);
        return RAVEN_CONSOLE_PROGRAM;
    }
    session_user_kept.add(configured);
    return configured;
}

/**
 * "Switch to Raven's console" for a `missing` program from the setting. It
 * becomes the session choice, so later sends reuse its terminal instead of
 * prompting again and opening another one. The user setting is changed only when the
 * missing program is the user (Global) value; when a workspace value names
 * it, writing Global would change every other workspace and still lose to the
 * workspace value, so the switch lasts for this session.
 */
async function switch_to_raven_console(missing: TerminalProgram): Promise<void> {
    session_choice = RAVEN_CONSOLE_PROGRAM;
    choice_awaits_terminal = false;
    const config = vscode.workspace.getConfiguration('raven.rTerminal');
    const inspected = config.inspect<string>('program');
    const from_workspace = inspected?.workspaceFolderValue !== undefined || inspected?.workspaceValue !== undefined;
    if (from_workspace || inspected?.globalValue !== missing) {
        void vscode.window.showInformationMessage(
            `Raven: using Raven's R console instead of '${missing}' for the rest of this session; the workspace's raven.rTerminal.program setting is unchanged.`,
        );
        return;
    }
    try {
        await config.update('program', RAVEN_CONSOLE_PROGRAM, vscode.ConfigurationTarget.Global);
    } catch (err) {
        const message = err instanceof Error ? err.message : String(err);
        void vscode.window.showWarningMessage(
            `Raven: couldn't save raven.rTerminal.program to your user settings (${message}). Raven uses its own R console for this session.`,
        );
    }
}

/**
 * Program to launch for a target. A picked target was already found on PATH
 * (or is Raven's console / plain R), as is one this session's search found,
 * so only another program that comes from the setting goes through the
 * not-found prompt.
 */
async function launch_program_for(target: TerminalProgram): Promise<TerminalProgram> {
    if (session_choice === target || detected_command(target) !== undefined) return target;
    return validate_program(target);
}

/**
 * Program for a new terminal opened without asking (the package-tasks
 * terminal, test hooks): the effective target if it's a terminal program,
 * else what `auto` launches.
 */
export async function resolve_program(): Promise<TerminalProgram> {
    return launch_program_for(await terminal_program_wanted());
}

async function get_plot_terminal_env(): Promise<{ env: RavenPlotEnv; sessionId: string } | null> {
    if (!plot_services || !extension_context) return null;
    const ok = await plot_services.ensureStarted();
    if (!ok) return null;

    const sessionId = crypto.randomUUID();
    const storage_uri = extension_context.globalStorageUri;
    const storage_dir = storage_uri.fsPath;
    // Checked at every launch, not once per activation: all windows share the
    // file, so after an update a window still running the old extension can put
    // its older profile back.
    profile_write_promise ??= write_profile_file(storage_dir, generate_profile_source())
        .finally(() => { profile_write_promise = null; });
    const profile_path = await profile_write_promise;

    const previous = process.env.R_PROFILE_USER;
    const data_viewer_dir = path.join(storage_dir, 'data-viewer');
    const env = build_terminal_env({
        profile_path,
        session_port: plot_services.server.port,
        session_token: plot_services.server.token,
        r_session_id: sessionId,
        previous_r_profile_user: previous && previous.length > 0 ? previous : undefined,
        data_viewer_dir,
    });
    return { env, sessionId };
}

function handle_terminal_opened(terminal: vscode.Terminal): void {
    const options = terminal.creationOptions as vscode.TerminalOptions;
    const id = options.env?.[TERMINAL_ID_ENV];
    const entry = take_pending_profile(
        pending_profiles,
        typeof id === 'string' ? id : undefined,
        Date.now(),
        PENDING_TTL_MS,
    );
    if (!entry) return;
    add_managed_terminal(terminal, entry.program);
    // The user opened this one after choosing.
    choice_awaits_terminal = false;
    if (entry.sessionId) terminal_to_session_id.set(terminal, entry.sessionId);
    if (entry.consoleSocket) register_console_terminal(terminal, entry.consoleSocket);
}

/** Test-only: record a pending profile launch, as `provideTerminalProfile` does. */
export function _add_pending_profile_for_test(id: string, entry: PendingProfile): void {
    pending_profiles.set(id, entry);
}

/** Test-only: run the `onDidOpenTerminal` handler. */
export function _handle_terminal_opened_for_test(terminal: vscode.Terminal): void {
    handle_terminal_opened(terminal);
}

/** Test-only: the configured and bundled server binaries (activation sets them). */
export function _set_server_binaries_for_test(get: (() => ServerBinaries) | null): void {
    server_binaries_getter = get;
    console_fallback_reported.clear();
}

function handle_terminal_closed(terminal: vscode.Terminal): void {
    managed_terminals.delete(terminal);
    forget_console_terminal(terminal);
    const sid = terminal_to_session_id.get(terminal);
    if (sid && plot_services) {
        plot_services.server.markSessionEnded(sid);
    }
    terminal_to_session_id.delete(terminal);
}

/** A terminal profile for the program `resolve` gives. */
async function provide_r_terminal_profile(
    token: vscode.CancellationToken,
    resolve: () => Promise<TerminalProgram>,
): Promise<vscode.TerminalProfile> {
    if (token.isCancellationRequested) {
        throw new vscode.CancellationError();
    }
    if (refuse_in_restricted_mode(R_CONSOLE_FEATURE)) {
        throw new vscode.CancellationError();
    }
    const program = await resolve();
    if (token.isCancellationRequested) {
        throw new vscode.CancellationError();
    }
    const plot_env = await get_plot_terminal_env();
    if (token.isCancellationRequested) {
        throw new vscode.CancellationError();
    }
    const launch = await build_r_terminal_launch(program);
    // VS Code opens this terminal itself; the id in its environment is
    // how `handle_terminal_opened` recognizes it.
    const id = crypto.randomUUID();
    const profile = new vscode.TerminalProfile({
        name: terminal_name_for(program),
        shellPath: launch.shellPath,
        shellArgs: launch.shellArgs,
        env: { ...plot_env?.env, [TERMINAL_ID_ENV]: id },
        isTransient: true,
    });
    pending_profiles.set(id, {
        program,
        consoleSocket: launch.consoleSocket,
        sessionId: plot_env?.sessionId,
        generatedAtMs: Date.now(),
    });
    return profile;
}

export function register_r_terminal(
    context: vscode.ExtensionContext,
    services: PlotServices,
    get_server_binaries: () => ServerBinaries,
): void {
    extension_context = context;
    plot_services = services;
    server_binaries_getter = get_server_binaries;
    const register_profile = (id: string, resolve: () => Promise<TerminalProgram>) =>
        vscode.window.registerTerminalProfileProvider(id, {
            provideTerminalProfile: (token) => provide_r_terminal_profile(token, resolve),
        });

    context.subscriptions.push(
        register_profile(PROFILE_ID, resolve_profile_program),
        ...TERMINAL_PROGRAMS.map((program) =>
            register_profile(`${PROFILE_ID}.${program}`, () => installed_program(program))),
        vscode.window.onDidOpenTerminal(handle_terminal_opened),
        vscode.window.onDidCloseTerminal(handle_terminal_closed),
        vscode.window.onDidChangeActiveTerminal(terminal => {
            if (terminal) touch(terminal);
        }),
        vscode.workspace.onDidChangeConfiguration(event => {
            if (event.affectsConfiguration('raven.rTerminal.program')) {
                _on_program_setting_changed();
            }
        }),
    );
}

/** Throws, after telling the user, in Restricted Mode. */
function assert_console_allowed(): void {
    if (refuse_in_restricted_mode(R_CONSOLE_FEATURE)) throw new RestrictedModeError(R_CONSOLE_FEATURE);
}

/**
 * The most recent managed terminal running `program`, else a new one.
 * Throws `RestrictedModeError` in Restricted Mode.
 */
export async function get_or_create_terminal_for(
    program: TerminalProgram,
): Promise<vscode.Terminal> {
    assert_console_allowed();
    const existing = most_recent((_, p) => p === program);
    if (existing) return existing;
    const in_flight = creation_in_flight.get(program);
    if (in_flight) return in_flight;
    const creating = create_r_terminal(program).finally(() => {
        creation_in_flight.delete(program);
    });
    creation_in_flight.set(program, creating);
    return creating;
}

/**
 * A managed terminal for callers that can't ask (test hooks, recreating a
 * terminal after Install and Restart): the one sends follow, else a new one
 * running the effective target if it's a terminal program, else what `auto`
 * launches. Throws `RestrictedModeError` in Restricted Mode.
 */
export async function get_or_create_r_terminal(): Promise<vscode.Terminal> {
    assert_console_allowed();
    return open_terminal_for_sends() ?? get_or_create_terminal_for(await terminal_program_wanted());
}

/**
 * Raven's console, for the debugger: the most recent managed terminal with a
 * console socket, else a new Raven console. Doesn't change the session
 * choice, which still decides what opens once every console is closed. Throws
 * `RestrictedModeError` in Restricted Mode.
 */
export async function get_or_create_raven_console(): Promise<vscode.Terminal> {
    assert_console_allowed();
    const existing = most_recent((terminal) => console_socket_of(terminal) !== undefined);
    if (existing) return existing;
    return get_or_create_terminal_for(RAVEN_CONSOLE_PROGRAM);
}

async function create_r_terminal(target: TerminalProgram): Promise<vscode.Terminal> {
    const program = await launch_program_for(target);
    // The user switched to another program, which may already be running.
    if (program !== target) return get_or_create_terminal_for(program);
    const plot_env = await get_plot_terminal_env();
    // Opt out of VS Code's terminal restoration. Without isTransient, a restart
    // replays scrollback and relaunches R in the same pane, but the R process
    // is fresh (no objects/history) and the baked-in port/token env vars point
    // at a session server from the previous activation that no longer exists,
    // so plot/data-viewer integration silently posts to a dead server.
    const launch = await build_r_terminal_launch(program);
    const terminal = vscode.window.createTerminal({
        name: terminal_name_for(program),
        shellPath: launch.shellPath,
        shellArgs: launch.shellArgs,
        env: plot_env?.env,
        isTransient: true,
    });
    if (launch.consoleSocket) register_console_terminal(terminal, launch.consoleSocket);
    add_managed_terminal(terminal, program);
    if (plot_env) terminal_to_session_id.set(terminal, plot_env.sessionId);
    return terminal;
}
