/**
 * Pure rules for choosing which R console Raven sends code to. No `vscode`
 * import, so the bun suite can test them directly.
 *
 * `raven.rTerminal.program` is `ask` (default), `auto`, or a fixed target. A
 * *target* is a console Raven can send to; a *terminal program* is a target
 * Raven launches in its own terminal (every target except `positron` and
 * `vscode-R`, whose consoles belong to Positron and vscode-R). The menu `ask`
 * shows is in `CONSOLE_ORDER`; `auto` is arf when it is installed, else Raven's
 * console (see `auto_program_for`). In Positron, both mean Positron's own
 * console (see `effective_target`).
 */

export type TerminalProgram = 'raven' | 'R' | 'arf';
export type ConsoleTarget = TerminalProgram | 'positron' | 'vscode-R';
export type ProgramSetting = ConsoleTarget | 'auto' | 'ask';

/**
 * Every target, in the order Raven recommends them. Positron's console, which
 * only Positron has, is the one its plots, variables, and data explorer follow.
 * arf comes next because it is a project devoted to the R console, while
 * Raven's console is one part of a larger one. vscode-R is next: a user who
 * installed it has an R terminal with its own viewers. Raven's console is the
 * fallback that needs no install, and the one the debugger works in.
 */
export const CONSOLE_ORDER: readonly ConsoleTarget[] = ['positron', 'arf', 'vscode-R', 'raven', 'R'];

/** Programs that count as installed only when they are found on PATH. */
export type DetectableProgram = 'arf';
export const DETECTABLE_PROGRAMS: readonly DetectableProgram[] = ['arf'];

/** The detected programs, each with the command that launches it. */
export type DetectedPrograms = ReadonlyMap<DetectableProgram, string>;

/** The targets Raven launches in its own terminal, in `CONSOLE_ORDER`. */
export const TERMINAL_PROGRAMS: readonly TerminalProgram[] = CONSOLE_ORDER.filter(
    (target) => target !== 'positron' && target !== 'vscode-R',
);

export function is_terminal_program(value: unknown): value is TerminalProgram {
    return (TERMINAL_PROGRAMS as readonly unknown[]).includes(value);
}

export function is_detectable_program(value: unknown): value is DetectableProgram {
    return (DETECTABLE_PROGRAMS as readonly unknown[]).includes(value);
}

export function is_console_target(value: unknown): value is ConsoleTarget {
    return is_terminal_program(value) || value === 'positron' || value === 'vscode-R';
}

/** Reads a raw setting value; anything unknown means the default, `ask`. */
export function parse_program_setting(raw: unknown): ProgramSetting {
    return is_console_target(raw) || raw === 'auto' ? raw : 'ask';
}

/**
 * The target sends use right now, `auto` if that is up to Raven, or
 * `undefined` to ask. The session choice beats the setting so **Raven: Choose
 * R Console** can override an explicit setting for one session.
 *
 * In Positron, `ask` and `auto` mean Positron's console: the window already has
 * an R console, so there is nothing to ask or look for. Naming another console
 * still uses that one. Outside Positron, `positron` means `ask`, because the
 * setting can come from a workspace shared with Positron.
 */
export function effective_target(
    session_choice: ConsoleTarget | null,
    setting: ProgramSetting,
    in_positron: boolean,
): ConsoleTarget | 'auto' | undefined {
    if (session_choice) return session_choice;
    if (in_positron) return is_console_target(setting) ? setting : 'positron';
    if (setting === 'positron') return undefined;
    return setting === 'ask' ? undefined : setting;
}

/** Consoles Raven doesn't launch: which of them this window has. */
export type ExternalConsoles = { positron: boolean; vscode_r: boolean };

/** The targets this machine has, in `CONSOLE_ORDER`. */
export function available_consoles(detected: DetectedPrograms, external: ExternalConsoles): ConsoleTarget[] {
    return CONSOLE_ORDER.filter((target) => {
        if (target === 'positron') return external.positron;
        if (target === 'vscode-R') return external.vscode_r;
        return !is_detectable_program(target) || detected.has(target);
    });
}

/**
 * What `auto` launches: arf if it is installed, else Raven's console. Never
 * vscode-R, though that comes before Raven's console in `CONSOLE_ORDER`: with
 * `auto`, sends follow the user from one Raven terminal to another, and Raven
 * doesn't track vscode-R's terminals, so it couldn't follow them back there.
 */
export function auto_program_for(detected: DetectedPrograms): TerminalProgram {
    return detected.has('arf') ? 'arf' : 'raven';
}

/**
 * Whether the session choice survives a change to `raven.rTerminal.program`.
 *
 * The picker's "All sessions" writes the user-level (Global) value, so the
 * choice equals the new Global value whenever that change event arrives, even
 * when a workspace value overrides it. An own-write flag would race the event
 * instead. A choice that matches neither the Global nor the effective value
 * came from before an outside edit, which now takes effect.
 */
export function keep_session_choice_after_setting_change(
    session_choice: ConsoleTarget | null,
    global_value: unknown,
    effective_value: unknown,
): boolean {
    if (!session_choice) return false;
    return session_choice === global_value || session_choice === effective_value;
}

/**
 * Terminal tab name for a program, also the title of its terminal profile in
 * `package.json`. Raven's console is `R (Raven)`, not `R`:
 * vscode-R sends to terminals named `R` (`VSCODE_R_TERMINAL_NAMES`), and a
 * tab named `R` can't be told apart from vscode-R's own.
 */
export function terminal_name_for(program: TerminalProgram): string {
    switch (program) {
        case 'raven': return 'R (Raven)';
        case 'R': return 'R (plain)';
        case 'arf': return 'R (arf)';
    }
}

/** Terminal names vscode-R treats as its own R terminals. */
export const VSCODE_R_TERMINAL_NAMES: readonly string[] = ['R', 'R Interactive'];

/**
 * The terminal vscode-R's `r.runCommand` sends to, mirroring its selector
 * (the same in vscode-R 2.8, 3.2 and 3.4): among live terminals whose name
 * doesn't contain "deactivate", the active terminal if
 * `r.alwaysUseActiveTerminal` is on; otherwise those named `R` or
 * `R Interactive`, preferring the active one, else the newest. Undefined
 * means vscode-R would open its own. Raven's terminals have other names, but
 * with `r.alwaysUseActiveTerminal` on this can still be a Raven terminal.
 */
export function vscode_r_terminal_pick<T extends { name: string; exitStatus?: unknown }>(
    terminals: readonly T[],
    active: T | undefined,
    always_use_active: boolean,
): T | undefined {
    const live = terminals.filter((t) => t.exitStatus === undefined && !t.name.toLowerCase().includes('deactivate'));
    if (always_use_active) return live.find((t) => t === active);
    const named = live.filter((t) => VSCODE_R_TERMINAL_NAMES.includes(t.name));
    if (named.length === 0) return undefined;
    return active !== undefined && named.includes(active) ? active : named[named.length - 1];
}

/**
 * Shell command that prints the path `command -v` resolves for each
 * detectable program. Only `command -v`, `;` and `true`, so it runs the same
 * in sh, bash, zsh and fish login shells. Ends in `true` so a missing last
 * program doesn't fail the call.
 */
export function detection_script(): string {
    return [...DETECTABLE_PROGRAMS.map((p) => `command -v ${p}`), 'true'].join('; ');
}

/**
 * Programs `detection_script` found, each with its path, which launches it
 * even if VS Code's own PATH is older than the shell's (a program installed
 * since VS Code started). A line counts only if it is an absolute
 * path whose last component is the program's name, which labels each result
 * and ignores rc-file noise from the interactive login shell. An alias or
 * shell function makes `command -v` print its definition or bare name instead,
 * and is rejected: the terminal launches the program directly, not through
 * the shell.
 */
export function parse_detection_output(stdout: string): Map<DetectableProgram, string> {
    const found = new Map<DetectableProgram, string>();
    for (const raw of stdout.split(/\r?\n/)) {
        const line = raw.trim();
        if (!line.startsWith('/')) continue;
        const name = line.slice(line.lastIndexOf('/') + 1);
        if (is_detectable_program(name)) found.set(name, line);
    }
    return found;
}
