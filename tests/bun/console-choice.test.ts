import { describe, expect, test } from 'bun:test';
import { existsSync } from 'node:fs';
import manifest from '../../editors/vscode/package.json';
import {
    auto_program_for,
    available_consoles,
    CONSOLE_ORDER,
    detection_script,
    effective_target,
    keep_session_choice_after_setting_change,
    parse_detection_output,
    parse_program_setting,
    TERMINAL_PROGRAMS,
    terminal_name_for,
    vscode_r_terminal_pick,
} from '../../editors/vscode/src/send-to-r/console-choice';
import { take_pending_profile, type PendingProfile } from '../../editors/vscode/src/send-to-r/pending-profiles';

describe('effective_target', () => {
    test('asks when the setting is ask and nothing is chosen', () => {
        expect(effective_target(null, 'ask', false)).toBeUndefined();
    });

    test('auto is up to Raven, not a question', () => {
        expect(effective_target(null, 'auto', false)).toBe('auto');
        expect(effective_target('R', 'auto', false)).toBe('R');
    });

    test('uses an explicit setting', () => {
        expect(effective_target(null, 'arf', false)).toBe('arf');
    });

    test('the session choice beats an explicit setting', () => {
        expect(effective_target('raven', 'R', false)).toBe('raven');
        expect(effective_target('vscode-R', 'ask', false)).toBe('vscode-R');
    });

    test("in Positron, ask and auto are Positron's console", () => {
        expect(effective_target(null, 'ask', true)).toBe('positron');
        expect(effective_target(null, 'auto', true)).toBe('positron');
        expect(effective_target(null, 'arf', true)).toBe('arf');
        expect(effective_target('raven', 'ask', true)).toBe('raven');
    });

    test('positron outside Positron is ask', () => {
        expect(effective_target(null, 'positron', false)).toBeUndefined();
    });
});

describe('parse_program_setting', () => {
    test('known values pass through; anything else means ask', () => {
        expect(parse_program_setting('vscode-R')).toBe('vscode-R');
        expect(parse_program_setting('raven')).toBe('raven');
        expect(parse_program_setting('ask')).toBe('ask');
        expect(parse_program_setting('auto')).toBe('auto');
        expect(parse_program_setting(undefined)).toBe('ask');
        expect(parse_program_setting('emacs')).toBe('ask');
        // A value older versions could save.
        expect(parse_program_setting('radian')).toBe('ask');
    });

    test('the manifest has the same values and default', () => {
        const setting = manifest.contributes.configuration.properties['raven.rTerminal.program'];
        expect(setting.default).toBe(parse_program_setting(undefined));
        for (const value of setting.enum) expect(parse_program_setting(value) as string).toBe(value);
    });

    test('Settings lists the consoles in the recommended order, after ask and auto', () => {
        const setting = manifest.contributes.configuration.properties['raven.rTerminal.program'];
        expect(setting.enum).toEqual(['ask', 'auto', ...CONSOLE_ORDER]);
        expect(setting.enumDescriptions.length).toBe(setting.enum.length);
    });
});

describe('the recommended order', () => {
    const arf = new Map([['arf', '/bin/arf']] as const);

    test("arf, then vscode-R, then Raven's console", () => {
        expect(available_consoles(arf, { positron: false, vscode_r: true })).toEqual(['arf', 'vscode-R', 'raven', 'R']);
    });

    test("Positron's console comes first in Positron", () => {
        expect(available_consoles(arf, { positron: true, vscode_r: false })).toEqual(['positron', 'arf', 'raven', 'R']);
    });

    test('leaves out what is not installed', () => {
        expect(available_consoles(new Map(), { positron: false, vscode_r: true })).toEqual(['vscode-R', 'raven', 'R']);
        expect(available_consoles(new Map(), { positron: false, vscode_r: false })).toEqual(['raven', 'R']);
    });

    test("auto is arf when it is installed, else Raven's console", () => {
        expect(auto_program_for(arf)).toBe('arf');
        expect(auto_program_for(new Map())).toBe('raven');
    });
});

describe('keep_session_choice_after_setting_change', () => {
    test('the picker writing "All sessions" keeps the choice', () => {
        expect(keep_session_choice_after_setting_change('arf', 'arf', 'arf')).toBe(true);
    });

    test('keeps it when a workspace value overrides the Global one the picker wrote', () => {
        // Workspace says R; the user picked arf for all sessions.
        expect(keep_session_choice_after_setting_change('arf', 'arf', 'R')).toBe(true);
    });

    test('an outside edit to a different value clears the choice', () => {
        expect(keep_session_choice_after_setting_change('arf', 'R', 'R')).toBe(false);
        expect(keep_session_choice_after_setting_change('raven', undefined, 'auto')).toBe(false);
    });

    test('no choice stays no choice', () => {
        expect(keep_session_choice_after_setting_change(null, 'R', 'R')).toBe(false);
    });
});

describe('terminal_name_for', () => {
    test("Raven's console is R (Raven)", () => {
        expect(terminal_name_for('raven')).toBe('R (Raven)');
        expect(terminal_name_for('R')).toBe('R (plain)');
        expect(terminal_name_for('arf')).toBe('R (arf)');
    });

    test('every console Raven opens has a terminal profile with its name', () => {
        const profiles = manifest.contributes.terminal.profiles as { id: string; title: string }[];
        expect(profiles).toEqual([
            { id: 'raven.rTerminal', title: 'R' },
            ...TERMINAL_PROGRAMS.map((p) => ({ id: `raven.rTerminal.${p}`, title: terminal_name_for(p) })),
        ]);
    });

    // vscode-R sends to terminals named `R`; Raven's must not look like one.
    test("no Raven terminal name is one vscode-R picks by name", () => {
        for (const program of TERMINAL_PROGRAMS) {
            const ours = { name: terminal_name_for(program) };
            expect(vscode_r_terminal_pick([ours], ours, false)).toBeUndefined();
        }
    });
});

describe('console detection', () => {
    test('arf alone', () => {
        expect([...parse_detection_output('/opt/homebrew/bin/arf\n')]).toEqual([['arf', '/opt/homebrew/bin/arf']]);
    });

    test('arf among rc-file noise', () => {
        const stdout = [
            'Welcome to zsh',
            '/opt/homebrew/bin/arf',
            'conda activated',
        ].join('\n');
        expect([...parse_detection_output(stdout)]).toEqual([
            ['arf', '/opt/homebrew/bin/arf'],
        ]);
    });

    test('not installed', () => {
        expect(parse_detection_output('').size).toBe(0);
        expect(parse_detection_output('motd only\n').size).toBe(0);
    });

    test('an alias or shell function is not a launchable program', () => {
        expect(parse_detection_output("alias arf='cargo run'\n").size).toBe(0);
        expect(parse_detection_output('arf\n').size).toBe(0);
        // A path that merely contains the name doesn't count.
        expect(parse_detection_output('/opt/arf/bin/arf-helper\n').size).toBe(0);
    });

    test('paths with spaces are accepted', () => {
        expect([...parse_detection_output('/Users/me/My Tools/arf\n')]).toEqual([['arf', '/Users/me/My Tools/arf']]);
    });

    test('the script works in sh, zsh and bash (those installed), with and without arf', async () => {
        const dir = `${process.env.TMPDIR ?? '/tmp'}/raven-detect-${process.pid}`;
        await Bun.$`mkdir -p ${dir} && printf '#!/bin/sh\n' > ${dir}/arf && chmod +x ${dir}/arf`;
        const shells = ['/bin/sh', '/bin/zsh', '/bin/bash'].filter((shell) => existsSync(shell));
        for (const shell of shells) {
            const result = await Bun.$`${shell} -c ${detection_script()}`
                .env({ PATH: `${dir}:/usr/bin:/bin` })
                .nothrow()
                .quiet();
            expect(result.exitCode).toBe(0);
            // Only the name: zsh reads ~/.zshenv, which can put another arf first.
            expect([...parse_detection_output(result.stdout.toString()).keys()]).toEqual(['arf']);
            // `-f` keeps zsh from reading ~/.zshenv, which can put arf on PATH.
            const flags = shell === '/bin/zsh' ? ['-f'] : [];
            const missing = await Bun.$`${shell} ${flags} -c ${detection_script()}`.env({ PATH: '/nonexistent' }).nothrow().quiet();
            expect(missing.exitCode).toBe(0);
            expect(parse_detection_output(missing.stdout.toString()).size).toBe(0);
        }
        await Bun.$`rm -rf ${dir}`;
    });
});

describe('take_pending_profile', () => {
    const entry = (program: PendingProfile['program'], at: number): PendingProfile => ({
        program,
        generatedAtMs: at,
    });

    test('claims only the entry with the matching id', () => {
        const pending = new Map([['a', entry('raven', 1000)], ['b', entry('R', 1000)]]);
        // Out of order: b opens first.
        expect(take_pending_profile(pending, 'b', 1500)?.program).toBe('R');
        expect(take_pending_profile(pending, 'a', 1500)?.program).toBe('raven');
        expect(pending.size).toBe(0);
    });

    test('an unrelated terminal (no id) claims nothing', () => {
        const pending = new Map([['a', entry('raven', 1000)]]);
        expect(take_pending_profile(pending, undefined, 1500)).toBeNull();
        expect(take_pending_profile(pending, 'other', 1500)).toBeNull();
        expect(pending.size).toBe(1);
    });

    test('expired entries are swept', () => {
        const pending = new Map([['a', entry('raven', 0)], ['b', entry('R', 50_000)]]);
        expect(take_pending_profile(pending, 'a', 60_000, 30_000)).toBeNull();
        expect([...pending.keys()]).toEqual(['b']);
    });
});
