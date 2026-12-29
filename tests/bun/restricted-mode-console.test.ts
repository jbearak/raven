/**
 * In VS Code's Restricted Mode (an untrusted workspace) Raven starts no R
 * console and sends no code to one: R started in the workspace loads its
 * `.Rprofile` / `.Renviron` (and so `renv/activate.R`), and sent code is the
 * workspace's own. Driven through the real send-to-R and build modules with
 * an in-memory `vscode` (see `_helpers/fake-vscode-terminals.ts`).
 */
import { afterAll, afterEach, beforeEach, describe, expect, test } from 'bun:test';
import { mock } from 'bun:test';
import * as fs from 'node:fs';
import * as os from 'node:os';
import * as path from 'node:path';
import { make_fake_vscode, type FakeTerminal } from './_helpers/fake-vscode-terminals';

const fake = make_fake_vscode();
mock.module('vscode', () => fake.module);

const rtm = await import('../../editors/vscode/src/send-to-r/r-terminal-manager');
const send = await import('../../editors/vscode/src/send-to-r/console-send');
const commands = await import('../../editors/vscode/src/send-to-r/commands');
const build = await import('../../editors/vscode/src/build-commands');
const chunks = await import('../../editors/vscode/src/chunks/chunk-commands');
const picker = await import('../../editors/vscode/src/send-to-r/console-picker');

const storage = fs.mkdtempSync(path.join(os.tmpdir(), 'raven-restricted-test-'));
const DISABLED = /^Raven: .* is disabled in untrusted workspaces\.$/;

function fake_context() {
    const state = new Map<string, unknown>();
    return {
        subscriptions: [] as { dispose(): unknown }[],
        globalStorageUri: { fsPath: storage },
        globalState: {
            get: (k: string) => state.get(k),
            update: async (k: string, v: unknown) => { state.set(k, v); },
            keys: () => [...state.keys()],
        },
    };
}

const plot_services = {
    ensureStarted: async () => true,
    server: { port: 4242, token: 'token', markSessionEnded: () => undefined },
};

let context = fake_context();

/** Waits for queued microtasks and timers to run. */
const settle = (ms = 0) => new Promise((r) => setTimeout(r, ms));

/** An editor on `text` with the cursor on line 0; `saves` counts saves. */
function editor_on(text: string, opts: { languageId?: string; fsPath?: string; dirty?: boolean } = {}) {
    const lines = text.split('\n');
    const fsPath = opts.fsPath ?? '/ws/a.R';
    const pos = new fake.module.Position(0, 0);
    const editor = {
        saves: 0,
        document: {
            uri: { scheme: 'file', fsPath, path: fsPath, toString: () => `file://${fsPath}` },
            languageId: opts.languageId ?? 'r',
            isUntitled: false,
            isDirty: opts.dirty ?? false,
            lineCount: lines.length,
            lineAt: (i: number) => ({ text: lines[i] }),
            getText: () => text,
            save: async () => { editor.saves += 1; return true; },
        },
        selection: Object.assign(new fake.module.Selection(pos, pos), { isEmpty: true, active: pos }) as unknown,
        revealRange: () => undefined,
    };
    (fake.window as { activeTextEditor: unknown }).activeTextEditor = editor;
    (fake.window as { visibleTextEditors?: unknown[] }).visibleTextEditors = [editor];
    return editor;
}

function typed_anywhere(): string[] {
    return (fake.window.terminals as FakeTerminal[]).flatMap((t) => t.typed);
}

beforeEach(() => {
    fake.reset();
    rtm._dispose_cached_r_terminal_for_test();
    rtm._reset_console_choice_for_test();
    rtm._set_validator_for_test(async () => true);
    build._reset_tasks_terminal_for_test();
    context = fake_context();
    rtm.register_r_terminal(context as never, plot_services as never, () => ({ configured: undefined, bundled: '/ext/bin/raven' }));
    rtm._set_extension_context_for_test(context as never);
    // Plain R terminals take typed code, which the fake terminal records.
    fake.set_setting('raven.rTerminal.program', 'global', 'R');
});

afterEach(() => {
    for (const d of context.subscriptions) d.dispose();
    (fake.window as { activeTextEditor: unknown }).activeTextEditor = undefined;
    (fake.window as { visibleTextEditors?: unknown[] }).visibleTextEditors = [];
    picker._set_picker_for_test(null);
});

afterAll(() => {
    fs.rmSync(storage, { recursive: true, force: true });
});

describe('in Restricted Mode', () => {
    test('sending code starts no R console', async () => {
        fake.module.workspace.isTrusted = false;
        expect(await send.send_to_r_console('x <- 1')).toBe(false);
        await settle();
        expect(fake.window.terminals).toEqual([]);
        expect(fake.infos).toEqual([expect.stringMatching(DISABLED)]);
    });

    test('sending code types nothing into an R console that is already open', async () => {
        const open = await rtm.get_or_create_terminal_for('R') as unknown as FakeTerminal;
        fake.module.workspace.isTrusted = false;
        expect(await send.send_to_r_console('x <- 1')).toBe(false);
        await settle();
        expect(open.typed).toEqual([]);
        expect(fake.infos).toEqual([expect.stringMatching(DISABLED)]);
    });

    test('Run Line in the Terminal submenu types nothing into the active terminal', async () => {
        commands.register_send_to_r_commands(context as never);
        const shell = fake.window.createTerminal({ name: 'zsh' }) as FakeTerminal;
        fake.window.activeTerminal = shell;
        editor_on('x <- 1');
        fake.module.workspace.isTrusted = false;
        await fake.module.commands.executeCommand('raven.terminal.runLineOrSelection');
        await settle();
        expect(shell.typed).toEqual([]);
        expect(fake.infos).toEqual([expect.stringMatching(DISABLED)]);
    });

    test('Run Line starts no R console', async () => {
        commands.register_send_to_r_commands(context as never);
        editor_on('x <- 1');
        fake.module.workspace.isTrusted = false;
        await fake.module.commands.executeCommand('raven.runLineOrSelection');
        await settle();
        expect(fake.window.terminals).toEqual([]);
        expect(fake.infos).toEqual([expect.stringMatching(DISABLED)]);
    });

    for (const id of ['raven.sourceFile', 'raven.terminal.sourceFile']) {
        test(`${id} doesn't save the file`, async () => {
            commands.register_send_to_r_commands(context as never);
            fake.window.activeTerminal = fake.window.createTerminal({ name: 'zsh' }) as FakeTerminal;
            const editor = editor_on('x <- 1', { dirty: true });
            fake.module.workspace.isTrusted = false;
            await fake.module.commands.executeCommand(id);
            await settle();
            expect(editor.saves).toBe(0);
            expect(typed_anywhere()).toEqual([]);
            expect(fake.infos).toEqual([expect.stringMatching(DISABLED)]);
        });
    }

    test("Run Current Chunk and Move doesn't move past an empty chunk", async () => {
        chunks.register_chunk_commands(context as never);
        const editor = editor_on('```{r}\n```\n\n```{r}\nx <- 1\n```', { languageId: 'rmd', fsPath: '/ws/a.Rmd' });
        const before = editor.selection;
        fake.module.workspace.isTrusted = false;
        await fake.module.commands.executeCommand('raven.runCurrentChunkAndMove');
        await settle();
        expect(editor.selection).toBe(before);
        expect(fake.window.terminals).toEqual([]);
        expect(fake.infos).toEqual([expect.stringMatching(DISABLED)]);
    });

    test('Run Current Chunk to the active terminal types nothing', async () => {
        chunks.register_chunk_commands(context as never);
        const shell = fake.window.createTerminal({ name: 'zsh' }) as FakeTerminal;
        fake.window.activeTerminal = shell;
        editor_on('```{r}\nx <- 1\n```', { languageId: 'rmd', fsPath: '/ws/a.Rmd' });
        fake.module.workspace.isTrusted = false;
        await fake.module.commands.executeCommand('raven.terminal.runCurrentChunk');
        await settle();
        expect(shell.typed).toEqual([]);
        expect(fake.infos).toEqual([expect.stringMatching(DISABLED)]);
    });

    test('Choose R Console opens no picker (it probes the shell for consoles)', async () => {
        let pickers = 0;
        picker._set_picker_for_test(async () => { pickers += 1; return undefined; });
        commands.register_send_to_r_commands(context as never);
        fake.module.workspace.isTrusted = false;
        await fake.module.commands.executeCommand('raven.chooseRConsole');
        expect(pickers).toBe(0);
        expect(fake.infos).toEqual([expect.stringMatching(DISABLED)]);
    });

    for (const id of [
        'raven.build.loadAll',
        'raven.build.document',
        'raven.build.installAndRestart',
        'raven.build.testPackage',
        'raven.build.checkPackage',
        'raven.build.buildSource',
    ]) {
        test(`${id} starts no R and sends nothing`, async () => {
            const open = await rtm.get_or_create_terminal_for('R') as unknown as FakeTerminal;
            build.register_build_commands(context as never);
            fake.module.workspace.isTrusted = false;
            await fake.module.commands.executeCommand(id);
            await settle();
            expect(fake.window.terminals).toEqual([open]);
            expect(typed_anywhere()).toEqual([]);
            expect(fake.infos).toEqual([expect.stringMatching(DISABLED)]);
        });
    }

    for (const id of ['raven.rTerminal', 'raven.rTerminal.R']) test(`the ${id} terminal profile opens no terminal`, async () => {
        fake.module.workspace.isTrusted = false;
        const provider = fake.state.profile_providers.get(id);
        expect(provider).toBeDefined();
        const token = { isCancellationRequested: false, onCancellationRequested: () => ({ dispose() {} }) };
        await expect(Promise.resolve(provider!.provideTerminalProfile(token))).rejects.toBeInstanceOf(fake.module.CancellationError);
        expect(fake.infos).toEqual([expect.stringMatching(DISABLED)]);
    });

    test('no caller can get an R console terminal', async () => {
        const open = await rtm.get_or_create_terminal_for('R');
        fake.module.workspace.isTrusted = false;
        await expect(rtm.get_or_create_terminal_for('R')).rejects.toThrow();
        await expect(rtm.get_or_create_terminal_for('radian')).rejects.toThrow();
        await expect(rtm.get_or_create_r_terminal()).rejects.toThrow();
        await expect(rtm.get_or_create_raven_console()).rejects.toThrow();
        expect(fake.window.terminals).toEqual([open]);
    });

    test('code is not handed to vscode-R, which is not even activated', async () => {
        let ran = 0;
        let activated = 0;
        fake.state.extensions.set('REditorSupport.r', {
            activate: async () => { activated += 1; },
            packageJSON: { version: '3.4.0', contributes: { configuration: { properties: {} } } },
        });
        fake.commands.set('r.runCommand', async () => { ran += 1; });
        fake.commands.set('r.runSelection', async () => { ran += 1; return true; });
        fake.commands.set('r.createRTerm', async () => { ran += 1; });
        fake.set_setting('raven.rTerminal.program', 'global', 'vscode-R');
        fake.module.workspace.isTrusted = false;
        expect(await send.send_to_r_console('x <- 1')).toBe(false);
        expect(await send.send_to_vscode_r('x <- 1')).toBe(false);
        expect(ran).toBe(0);
        expect(activated).toBe(0);
    });
});

describe('after the user trusts the workspace', () => {
    test('the same send works without a reload', async () => {
        fake.module.workspace.isTrusted = false;
        expect(await send.send_to_r_console('x <- 1')).toBe(false);
        fake.module.workspace.isTrusted = true;
        expect(await send.send_to_r_console('x <- 1')).toBe(true);
        await settle();
        expect(typed_anywhere()).toEqual(['x <- 1']);
    });
});
