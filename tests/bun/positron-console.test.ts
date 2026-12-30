/**
 * In Positron, code goes to Positron's own R console. Drives the real
 * send-to-R modules with an in-memory `vscode` whose app is Positron and a
 * fake of the two parts of Positron's API they use: `runtime.executeCode`
 * settles only when the code has finished, as Positron's does.
 */
import { afterEach, beforeEach, describe, expect, mock, test } from 'bun:test';
import { make_fake_vscode } from './_helpers/fake-vscode-terminals';

const fake = make_fake_vscode();
mock.module('vscode', () => fake.module);

const rtm = await import('../../editors/vscode/src/send-to-r/r-terminal-manager');
const send = await import('../../editors/vscode/src/send-to-r/console-send');
const picker = await import('../../editors/vscode/src/send-to-r/console-picker');
const build = await import('../../editors/vscode/src/build-commands');

type Observer = { onStarted?(): void; onFailed?(e: Error): void; onFinished?(): void };
type Run = { code: string; session?: string; observer: Observer; reject(e: Error): void };

const session = (id: string, languageId: string, createdTimestamp: number) => ({
    metadata: { sessionId: id, sessionMode: 'console', createdTimestamp },
    runtimeMetadata: { languageId },
});

let runs: Run[] = [];
let restarted: string[] = [];
let r_installed = true;
let r_starts = true;
let sessions: ReturnType<typeof session>[] = [];
let foreground: ReturnType<typeof session> | undefined;
let subscriptions: { dispose(): unknown }[] = [];

const settle = (ms = 0) => new Promise((r) => setTimeout(r, ms));
const globals = globalThis as { acquirePositronApi?: unknown };

beforeEach(() => {
    fake.reset();
    runs = [];
    restarted = [];
    r_installed = true;
    r_starts = true;
    sessions = [session('r', 'r', 1)];
    foreground = undefined;
    subscriptions = [];
    rtm._dispose_cached_r_terminal_for_test();
    rtm._reset_console_choice_for_test();
    picker._set_detector_for_test(async () => new Map());
    fake.module.env.appName = 'Positron';
    globals.acquirePositronApi = () => ({
        runtime: {
            getPreferredRuntime: async () => (r_installed ? { runtimeId: 'r-4.5', runtimeName: 'R 4.5.2' } : undefined),
            getForegroundSession: async () => foreground,
            getActiveSessions: async () => sessions,
            restartSession: async (id: string) => { restarted.push(id); return true; },
            executeCode: (_l: string, code: string, _f: boolean, _i: boolean, _m: undefined, _e: undefined, observer: Observer, id?: string) =>
                new Promise((_resolve, reject) => {
                    const run = { code, session: id, observer, reject };
                    if (sessions.some((s) => s.runtimeMetadata.languageId === 'r')) {
                        runs.push(run);
                        return;
                    }
                    // Positron starts R for this code; code sent meanwhile finds
                    // the new session and gets in first.
                    foreground = session('started', 'r', 100);
                    sessions.push(foreground);
                    void settle(20).then(() => {
                        if (!r_starts) return reject(new Error('R could not start'));
                        runs.push(run);
                        observer.onStarted?.();
                    });
                }),
        },
    });
});

afterEach(() => {
    for (const d of subscriptions) d.dispose();
    fake.module.env.appName = 'Visual Studio Code';
    delete globals.acquirePositronApi;
    picker._set_detector_for_test(null);
});

describe("sends in Positron", () => {
    for (const setting of [undefined, 'auto', 'positron']) {
        test(`with raven.rTerminal.program ${setting ?? 'unset'}, code goes to Positron's console, unasked`, async () => {
            if (setting) fake.set_setting('raven.rTerminal.program', 'global', setting);
            // Neither send waits for its code to finish.
            expect(await Promise.all([send.send_to_r_console('a <- 1'), send.send_to_r_console('b <- 2')])).toEqual([true, true]);
            expect(runs.map((r) => r.code)).toEqual(['a <- 1', 'b <- 2']);
            expect(fake.window.terminals).toEqual([]);
            expect(fake.state.quick_picks).toEqual([]);
        });
    }

    test('the first of two quick sends starts R and runs first', async () => {
        sessions = [session('py', 'python', 9)];
        await Promise.all([send.send_to_r_console('a <- 1'), send.send_to_r_console('b <- 2')]);
        expect(runs.map((r) => r.code)).toEqual(['a <- 1', 'b <- 2']);
    });

    test('a send whose R fails to start reports failure', async () => {
        sessions = [];
        r_starts = false;
        expect(await send.send_to_r_console('a <- 1')).toBe(false);
        expect(fake.errors[0]).toContain('R could not start');
    });

    test('an open Raven terminal does not take the code', async () => {
        await rtm.get_or_create_terminal_for('R');
        await send.send_to_r_console('a <- 1');
        expect(runs.map((r) => r.code)).toEqual(['a <- 1']);
    });

    test('a console the user names is used instead', async () => {
        fake.set_setting('raven.rTerminal.program', 'global', 'R');
        await send.send_to_r_console('a <- 1');
        expect(runs).toEqual([]);
        expect(fake.window.terminals.map((t) => t.name)).toEqual(['R (plain)']);
    });

    test("Raven's console runs the debugger only when the extension's half is on", async () => {
        rtm._set_server_binaries_for_test(() => ({ configured: undefined, bundled: '/ext/bin/raven' }));
        const has_dap = async () => (await rtm.build_r_terminal_launch('raven')).shellArgs.includes('--dap');
        expect(await has_dap()).toBe(false);
        fake.set_setting('raven.rConsole.activation', 'global', 'enabled');
        expect(await has_dap()).toBe(true);
        rtm._set_server_binaries_for_test(null);
    });

    test("the menu lists Positron's console first, and not for a terminal profile", async () => {
        const choosing = rtm.choose_r_console();
        await settle(5);
        expect((fake.state.quick_picks.at(-1)! as { labels: string[] }).labels)
            .toEqual(["Positron's R console", "Raven's R console", 'R command line']);
        fake.state.quick_picks.at(-1)!.press_escape();
        await choosing;
        const profile = picker.show_console_picker({ include_external: false });
        await settle(5);
        expect(fake.state.quick_picks.at(-1)!.labels).toEqual(["Raven's R console", 'R command line']);
        fake.state.quick_picks.at(-1)!.press_escape();
        await profile;
    });

    test('with no R found, the send says so and reports failure', async () => {
        sessions = [];
        r_installed = false;
        expect(await send.send_to_r_console('a <- 1')).toBe(false);
        expect(runs).toEqual([]);
        expect(fake.errors.length).toBe(1);
        expect(fake.errors[0]).toContain("hasn't found an R installation");
    });

    test('an R error is not a failed send; a rejection before R starts is', async () => {
        await send.send_to_r_console('stop("boom")');
        runs[0].observer.onStarted?.();
        runs[0].observer.onFailed?.(new Error('boom'));
        runs[0].reject(new Error('boom'));
        await settle();
        expect(fake.errors).toEqual([]);

        await send.send_to_r_console('a <- 1');
        runs[1].reject(new Error('R could not start'));
        await settle();
        expect(fake.errors.length).toBe(1);
        expect(fake.errors[0]).toContain('R could not start');
    });

    test('nothing is sent in Restricted Mode', async () => {
        fake.module.workspace.isTrusted = false;
        expect(await send.send_to_r_console('a <- 1')).toBe(false);
        expect(await send.deliver_to_target({ kind: 'positron' }, 'a <- 1')).toBe(false);
        expect(runs).toEqual([]);
    });
});

describe('build commands in Positron', () => {
    beforeEach(() => {
        build.register_build_commands({ subscriptions } as never);
        sessions = [session('r-old', 'r', 1), session('py', 'python', 9), session('r-new', 'r', 5)];
    });
    const run = (id: string) => fake.module.commands.executeCommand(id);

    test("package tasks run in Positron's console, not a terminal of Raven's", async () => {
        await run('raven.build.testPackage');
        expect(runs.map((r) => r.code)).toEqual(['devtools::test(".")']);
        expect(fake.window.terminals).toEqual([]);
    });

    test('Install and Restart restarts the session it installed in, once R is done', async () => {
        await run('raven.build.installAndRestart');
        expect(runs.map((r) => [r.code, r.session])).toEqual([['devtools::install(".")', 'r-new']]);
        // The user moves to another R session during the install.
        foreground = sessions[0];
        await settle();
        expect(restarted).toEqual([]);
        runs[0].observer.onFinished?.();
        await settle();
        expect(restarted).toEqual(['r-new']);
    });

    test('and also when the install had to start R', async () => {
        sessions = [];
        await run('raven.build.installAndRestart');
        // The user opens another R console during the install.
        foreground = session('other', 'r', 200);
        sessions.push(foreground);
        runs[0].observer.onFinished?.();
        await settle();
        expect(restarted).toEqual(['started']);
    });

    test('a failed install leaves the session running', async () => {
        foreground = sessions[0];
        await run('raven.build.installAndRestart');
        expect(runs[0].session).toBe('r-old');
        runs[0].observer.onFailed?.(new Error('compile error'));
        runs[0].reject(new Error('compile error'));
        runs[0].observer.onFinished?.();
        await settle();
        expect(restarted).toEqual([]);
        expect(fake.errors).toEqual([]);
    });
});
