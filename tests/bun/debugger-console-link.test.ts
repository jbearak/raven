/**
 * The debugger's side of the console IPC protocol (editors/vscode/src/
 * debugger/index.ts) against a fake console that behaves like
 * crates/raven/src/console/ipc.rs + dap::set_file_breakpoints:
 * - `subscribe` is acknowledged and pushes nothing;
 * - `breakpoints` replaces breakpoints file by file under the file's
 *   canonical path, and only a message with at least one file entry makes
 *   the console push its full line-breakpoint summary to subscribers;
 * - `execute` is queued and recorded.
 */
import { afterAll, beforeAll, describe, expect, mock, test } from 'bun:test';
import { spawnSync } from 'node:child_process';
import * as fs from 'node:fs';
import * as net from 'node:net';
import * as os from 'node:os';
import * as path from 'node:path';

// ---------------------------------------------------------------- vscode mock

type Bp = { enabled: boolean };
const bps: Bp[] = [];
const change_listeners: Array<() => void> = [];
const close_listeners: Array<(t: unknown) => void> = [];
const start_listeners: Array<(s: unknown) => void> = [];
/** Every session `host_launch` started. */
const start_sessions: HostSession[] = [];
let tracker_factory: { createDebugAdapterTracker(s: unknown): { onDidSendMessage(m: unknown): void } } | null = null;
/** Every `startDebugging` call's configuration. */
const started: Array<{ consoleSocket?: string }> = [];
/** Configuration providers by registration order. */
const config_providers: Array<{
    resolveDebugConfiguration(...a: unknown[]): unknown;
    resolveDebugConfigurationWithSubstitutedVariables?(...a: unknown[]): unknown;
}> = [];
const error_messages: string[] = [];
const warning_messages: string[] = [];
const terminate_listeners: Array<(s: unknown) => void> = [];
let descriptor_factory: { createDebugAdapterDescriptor(s: unknown): unknown } | null = null;
/** The console (IPC socket) of every debug adapter descriptor issued. */
const descriptors: string[] = [];
/**
 * `startDebugging` goes through `host_launch`, as VS Code's does, instead of
 * only recording the call (the `the host's launch sequence` tests).
 */
let play_host = false;

type LaunchConfig = Record<string, unknown> & { consoleSocket?: string };
type HostSession = { type: string; id: string; configuration: LaunchConfig };
let host_sessions = 0;

/**
 * What VS Code does with a debug configuration, in its order
 * (`createSession` and `doCreateSession` in VS Code's
 * src/vs/workbench/contrib/debug/browser/debugService.ts; lines of 1.82.0,
 * the oldest VS Code this extension supports, and the order is the same on
 * main):
 *
 * 1. `resolveDebugConfiguration` (line 475), and variable substitution;
 * 2. the configuration's `preLaunchTask` (line 491), here `task`: when it
 *    fails the launch ends, and no provider hears of it;
 * 3. `resolveDebugConfigurationWithSubstitutedVariables` (line 496), where
 *    a provider that returns nothing ends the launch quietly;
 * 4. the session: the adapter descriptor, the adapter's handshake (here
 *    `adapter_ms`), then `onDidStartDebugSession`.
 *
 * Resolves to the session, or `undefined` when the launch ended first.
 */
async function host_launch(
    config: LaunchConfig,
    { task = Promise.resolve(true), adapter_ms = 0 }: { task?: Promise<boolean>; adapter_ms?: number } = {},
): Promise<HostSession | undefined> {
    const provider = config_providers[0];
    const resolved = await provider.resolveDebugConfiguration(undefined, config) as LaunchConfig | undefined;
    if (!resolved) return undefined;
    if (!(await task)) return undefined;
    const cfg = provider.resolveDebugConfigurationWithSubstitutedVariables
        ? await provider.resolveDebugConfigurationWithSubstitutedVariables(undefined, resolved) as LaunchConfig | undefined
        : resolved;
    if (!cfg) return undefined;
    const session: HostSession = { type: 'raven-r', id: `host${++host_sessions}`, configuration: cfg };
    descriptor_factory!.createDebugAdapterDescriptor(session);
    descriptors.push(String(cfg.consoleSocket));
    if (adapter_ms > 0) await new Promise((r) => setTimeout(r, adapter_ms));
    start_sessions.push(session);
    for (const l of start_listeners) l(session);
    return session;
}

/** The console ended `session` (`terminated`), and VS Code has torn it down. */
function host_end(session: HostSession): void {
    for (const l of terminate_listeners) l(session);
}
/** Open documents (`workspace.textDocuments`). */
const text_documents: Array<{ uri: { fsPath: string }; isDirty: boolean; save(): Promise<boolean> }> = [];

class SourceBreakpoint {
    enabled = true;
    condition?: string;
    hitCondition?: string;
    logMessage?: string;
    constructor(public location: { uri: { scheme: string; fsPath: string }; range: { start: { line: number } } }) {}
}
class FunctionBreakpoint {
    enabled = true;
    constructor(public functionName: string) {}
}
class Disposable {
    constructor(private fn: () => void = () => undefined) {}
    dispose(): void { this.fn(); }
}
const disposable = () => new Disposable();

mock.module('vscode', () => ({
    SourceBreakpoint,
    FunctionBreakpoint,
    Disposable,
    MarkdownString: class { appendMarkdown() { return this; } appendText() { return this; } },
    ThemeColor: class { constructor(public id: string) {} },
    OverviewRulerLane: { Right: 4 },
    CodeActionKind: { QuickFix: { value: 'quickfix' } },
    CodeAction: class { constructor(public title: string, public kind: unknown) {} },
    Uri: { file: (fsPath: string) => ({ scheme: 'file', fsPath, toString: () => `file://${fsPath}` }) },
    languages: { registerCodeActionsProvider: disposable },
    DebugAdapterNamedPipeServer: class { constructor(public path: string) {} },
    StatusBarAlignment: { Left: 1, Right: 2 },
    commands: { registerCommand: disposable, executeCommand: async () => undefined },
    debug: {
        get breakpoints() { return bps; },
        activeDebugSession: undefined,
        registerDebugConfigurationProvider: (_t: string, p: (typeof config_providers)[number]) => {
            config_providers.push(p);
            return disposable();
        },
        registerDebugAdapterDescriptorFactory: (_t: string, f: typeof descriptor_factory) => {
            descriptor_factory = f;
            return disposable();
        },
        registerDebugAdapterTrackerFactory: (_t: string, f: typeof tracker_factory) => {
            tracker_factory = f;
            return disposable();
        },
        onDidChangeBreakpoints: (cb: () => void) => { change_listeners.push(cb); return disposable(); },
        onDidStartDebugSession: (cb: (s: unknown) => void) => { start_listeners.push(cb); return disposable(); },
        onDidTerminateDebugSession: (cb: (s: unknown) => void) => { terminate_listeners.push(cb); return disposable(); },
        startDebugging: async (_f: unknown, config: { consoleSocket?: string }) => {
            started.push(config);
            if (play_host) return (await host_launch(config)) !== undefined;
            // VS Code takes a moment to start a session.
            await new Promise((r) => setTimeout(r, 50));
            return true;
        },
    },
    window: {
        activeTerminal: undefined,
        activeTextEditor: undefined,
        createStatusBarItem: () => ({ show() {}, hide() {}, dispose() {} }),
        createTextEditorDecorationType: () => ({ dispose() {} }),
        visibleTextEditors: [],
        onDidChangeVisibleTextEditors: disposable,
        registerTerminalLinkProvider: disposable,
        onDidChangeActiveTerminal: disposable,
        onDidCloseTerminal: (cb: (t: unknown) => void) => { close_listeners.push(cb); return disposable(); },
        showInformationMessage: async () => undefined,
        showErrorMessage: async (m: string) => { error_messages.push(m); return undefined; },
        showWarningMessage: async (m: string) => { warning_messages.push(m); return undefined; },
    },
    workspace: {
        isTrusted: true,
        workspaceFolders: undefined,
        get textDocuments() { return text_documents; },
        getConfiguration: () => ({ get: (_k: string, fallback?: unknown) => fallback }),
        onDidChangeTextDocument: disposable,
        onDidChangeConfiguration: disposable,
    },
}));

/**
 * Every client connection the extension opens to a `watched` socket path,
 * with when it started, what it first wrote and how it ended up (`connect`,
 * or the error code it failed with first). Installed before the debugger
 * module is imported: a spy installed later doesn't see its calls. The
 * mock outlives this file in a shared Bun run, so any other connection
 * passes through untouched.
 */
type Attempt = { path: string; at: number; outcome?: string; wrote: string; sock: net.Socket };
const attempts: Attempt[] = [];
const watched = new Set<string>();
const real_create_connection = net.createConnection as (...a: unknown[]) => net.Socket;
mock.module('net', () => ({
    ...net,
    createConnection: (...args: unknown[]) => {
        const target = args[0];
        const where = typeof target === 'string' ? target : String((target as { path?: string })?.path);
        if (!watched.has(where)) return real_create_connection(...args);
        const at = performance.now();
        const sock = real_create_connection(...args);
        const a: Attempt = { path: where, at, wrote: '', sock };
        attempts.push(a);
        sock.once('connect', () => { a.outcome ??= 'connect'; });
        sock.once('error', (e: NodeJS.ErrnoException) => { a.outcome ??= e.code ?? e.message; });
        const write = sock.write.bind(sock) as (...w: unknown[]) => boolean;
        sock.write = ((...w: unknown[]) => {
            if (!a.wrote) a.wrote = String(w[0]);
            return write(...w);
        }) as typeof sock.write;
        return sock;
    },
}));

const {
    register_debugger,
    register_debugger_unavailable,
    _set_launch_timeouts_for_test,
    _set_mirror_gate_for_test,
} = await import('../../editors/vscode/src/debugger/index');
const ipc = await import('../../editors/vscode/src/send-to-r/console-ipc');

// --------------------------------------------------------------- fake console

type Wire = Record<string, unknown> & { op?: string; id?: number };

class FakeConsole {
    /** canonical path -> lines */
    files = new Map<string, number[]>();
    executes: Wire[] = [];
    /** Reply `ok` before applying, as when the summary thread lags. */
    ok_first = false;
    /**
     * How a mirror is answered: applied (`ok`), as by a console still
     * running R's startup profiles (`not-ready`), or as by one whose
     * debugger can't start (`unavailable`).
     */
    mirror_mode: 'ok' | 'not-ready' | 'unavailable' = 'ok';
    /** Mirror requests received so far. */
    mirrors = 0;
    /** Awaited before a mirror is answered `not-ready` or `unavailable`. */
    before_refusal?: (n: number) => Promise<void>;
    /** How long an accepted mirror takes to apply (R is busy). */
    apply_delay_ms = 0;
    /** Never acknowledge `subscribe` (a console that has hung). */
    silent_subscribe = false;
    /** `subscribe` requests acknowledged, and those connections closed since. */
    subscribes = 0;
    subscriber_closes = 0;
    private subscribers: net.Socket[] = [];
    private server: net.Server;
    constructor(readonly socket: string) {
        this.server = net.createServer((sock) => {
            let buf = '';
            sock.setEncoding('utf8');
            sock.on('error', () => undefined);
            sock.on('data', (d: string) => {
                buf += d;
                let nl: number;
                while ((nl = buf.indexOf('\n')) >= 0) {
                    const msg = JSON.parse(buf.slice(0, nl)) as Wire;
                    buf = buf.slice(nl + 1);
                    this.handle(sock, msg);
                }
            });
        });
    }
    listen(): Promise<void> {
        return new Promise((resolve) => this.server.listen(this.socket, resolve));
    }
    /**
     * Start accepting on a path that already holds a socket nobody accepts
     * on: listen beside it, then rename over it, so the path never goes
     * missing (a client sees refusals, then a listener; never ENOENT).
     */
    async listen_over_refusing(): Promise<void> {
        const beside = `${this.socket}.new`;
        await new Promise<void>((resolve) => this.server.listen(beside, resolve));
        fs.renameSync(beside, this.socket);
    }
    close(): void {
        for (const s of this.subscribers) s.destroy();
        this.server.close();
    }
    /** Close every subscriber's connection cleanly. */
    drop_subscribers(): void {
        for (const s of this.subscribers) s.end();
        this.subscribers = [];
    }
    /** Push an event to every subscriber. */
    push(event: object): void {
        for (const s of this.subscribers) s.write(JSON.stringify(event) + '\n');
    }
    private reply(sock: net.Socket, id: unknown, status: string): void {
        sock.write(JSON.stringify({ id, status }) + '\n');
    }
    private handle(sock: net.Socket, msg: Wire): void {
        switch (msg.op) {
            case 'subscribe':
                if (this.silent_subscribe) return;
                this.reply(sock, msg.id, 'ok');
                this.subscribers.push(sock);
                this.subscribes++;
                sock.on('close', () => { this.subscriber_closes++; });
                return;
            case 'breakpoints': {
                const n = ++this.mirrors;
                if (this.mirror_mode !== 'ok') {
                    const status = this.mirror_mode;
                    void (async () => {
                        await this.before_refusal?.(n);
                        this.reply(sock, msg.id, status);
                        sock.end();
                    })();
                    return;
                }
                const files = (msg.files ?? {}) as Record<string, Array<{ line: number }>>;
                // Like set_file_breakpoints: one file at a time, each
                // followed by a full summary (with a gap, so a client that
                // acts on a summary before the reply is caught).
                if (this.ok_first) this.reply(sock, msg.id, 'ok');
                void (async () => {
                    if (this.apply_delay_ms > 0) await new Promise((r) => setTimeout(r, this.apply_delay_ms));
                    for (const [p, list] of Object.entries(files)) {
                        await new Promise((r) => setTimeout(r, 30));
                        let key = p;
                        try { key = fs.realpathSync(p); } catch { /* as given, like canonical() */ }
                        if (list.length === 0) this.files.delete(key);
                        else this.files.set(key, list.map((b) => b.line));
                        const states = [...this.files].flatMap(([f, lines]) =>
                            lines.map((line) => ({ verified: false, line, source: { path: f } })));
                        const push = JSON.stringify({ event: 'breakpoints', breakpoints: states }) + '\n';
                        for (const s of this.subscribers) s.write(push);
                    }
                    if (!this.ok_first) this.reply(sock, msg.id, 'ok');
                    sock.end();
                })();
                return;
            }
            case 'execute':
                // What the console held when the code arrived.
                this.executes.push({ ...msg, armed: Object.fromEntries(this.files) });
                this.reply(sock, msg.id, 'queued');
                this.reply(sock, msg.id, 'done');
                sock.end();
                return;
            default:
                this.reply(sock, msg.id, 'invalid');
        }
    }
}

// --------------------------------------------------------------------- helpers

async function until(pred: () => boolean, ms = 5_000): Promise<void> {
    const start = Date.now();
    while (!pred()) {
        if (Date.now() - start > ms) throw new Error('timed out');
        await new Promise((r) => setTimeout(r, 20));
    }
}
async function settle(ms = 400): Promise<void> {
    await new Promise((r) => setTimeout(r, ms));
}

// os.tmpdir() is under a symlink on macOS (/var -> /private/var), so the
// editor's paths and the console's canonical paths differ there.
const root = fs.mkdtempSync(path.join(os.tmpdir(), 'raven-dbg-link-'));
const a_r = path.join(root, 'a.R');
const b_r = path.join(root, 'b.R');
const real = (p: string) => fs.realpathSync(p);
fs.writeFileSync(a_r, 'x <- 1\ny <- 2\nz <- 3\n');
fs.writeFileSync(b_r, 'x <- 1\ny <- 2\nz <- 3\nw <- 4\nv <- 5\n');

function line_bp(file: string, line: number): SourceBreakpoint {
    return new SourceBreakpoint({ uri: { scheme: 'file', fsPath: file }, range: { start: { line: line - 1 } } });
}
function set_breakpoints(list: Bp[]): void {
    bps.splice(0, bps.length, ...list);
    for (const l of change_listeners) l();
}

let n = 0;
async function console_at(listen = true): Promise<{ con: FakeConsole; sock: string }> {
    const dir = path.join(root, `c${n++}`);
    fs.mkdirSync(dir);
    const sock = path.join(dir, 's');
    const con = new FakeConsole(sock);
    if (listen) await con.listen();
    consoles.push(con);
    return { con, sock };
}

/** One request on the console's socket, as another client would send it. */
function raw_request(sock: string, msg: object): Promise<void> {
    return new Promise((resolve) => {
        const c = net.createConnection(sock);
        c.on('connect', () => c.write(JSON.stringify(msg) + '\n'));
        c.on('data', () => { c.end(); resolve(); });
        c.on('error', () => resolve());
    });
}
const consoles: FakeConsole[] = [];

/** A terminal whose closing detaches it; the console keeps running. */
const attached = new Set<object>();
function attach(sock: string): object {
    const terminal = { name: 'R', show() {} };
    ipc.register_console_terminal(terminal as never, sock, { owns_dir: false });
    attached.add(terminal);
    return terminal;
}
function detach(terminal: object): void {
    attached.delete(terminal);
    for (const l of close_listeners) l(terminal);
    ipc.forget_console_terminal(terminal as never);
}

const context = { subscriptions: [] as Array<{ dispose(): void }>, workspaceState: { get: () => undefined, update: async () => undefined } };
beforeAll(() => {
    register_debugger(context as never);
});
afterAll(() => {
    // console-ipc is shared by every test file in the run: leave no
    // debugger listener or registered console behind.
    for (const d of context.subscriptions) d.dispose();
    for (const t of attached) ipc.forget_console_terminal(t as never);
    for (const c of consoles) c.close();
    fs.rmSync(root, { recursive: true, force: true });
});

// ------------------------------------------------------------------------ tests

describe('breakpoints across a detach and reattach', () => {
    test('a breakpoint removed while detached is cleared on reattach', async () => {
        const { con, sock } = await console_at();
        set_breakpoints([line_bp(a_r, 3), line_bp(b_r, 5)]);
        const t1 = attach(sock);
        await until(() => con.files.size === 2);
        detach(t1);

        set_breakpoints([line_bp(a_r, 3)]);
        attach(sock);
        await until(() => con.files.size === 1);
        await settle();
        expect([...con.files]).toEqual([[real(a_r), [3]]]);
    });

    test("the last breakpoint removed while detached is cleared on reattach", async () => {
        const { con, sock } = await console_at();
        set_breakpoints([line_bp(b_r, 5)]);
        const t1 = attach(sock);
        await until(() => con.files.size === 1);
        detach(t1);

        set_breakpoints([]);
        attach(sock);
        await until(() => con.files.size === 0);
        await settle();
        expect(con.files.size).toBe(0);
    });

    test('a symlinked spelling of a kept file is not mistaken for a stale one', async () => {
        const { con, sock } = await console_at();
        set_breakpoints([line_bp(a_r, 2)]);
        attach(sock);
        await until(() => con.files.size === 1);
        // Several more round trips: the console's summary (real paths) must
        // never clear the editor's (symlinked) file.
        set_breakpoints([line_bp(a_r, 2), line_bp(a_r, 3)]);
        await until(() => con.files.get(real(a_r))?.length === 2);
        await settle();
        expect([...con.files]).toEqual([[real(a_r), [2, 3]]]);
    });

    test('code sent right after reattach runs with the breakpoints exactly in place', async () => {
        const { con, sock } = await console_at();
        set_breakpoints([line_bp(a_r, 3), line_bp(b_r, 5)]);
        const t1 = attach(sock);
        await until(() => con.files.size === 2);
        detach(t1);

        set_breakpoints([line_bp(a_r, 1), line_bp(a_r, 2)]);
        attach(sock);
        ipc.send_debug_program(sock, 'source("a.R")');
        await until(() => con.executes.length === 1);
        expect(con.executes[0].armed).toEqual({ [real(a_r)]: [1, 2] });
    });

    test('code sent to a new console waits until every file is armed', async () => {
        const { con, sock } = await console_at();
        set_breakpoints([line_bp(a_r, 1), line_bp(b_r, 2)]);
        attach(sock);
        ipc.send_debug_program(sock, 'source("a.R")');
        await until(() => con.executes.length === 1);
        expect(con.executes[0].armed).toEqual({ [real(a_r)]: [1], [real(b_r)]: [2] });
    });

    test('a breakpoint edit while the console starts does not release sends early', async () => {
        const { con, sock } = await console_at(false);
        set_breakpoints([line_bp(a_r, 1)]);
        attach(sock);
        set_breakpoints([line_bp(a_r, 1), line_bp(b_r, 2)]);
        ipc.send_debug_program(sock, 'source("a.R")');
        await settle(300);
        await con.listen();
        await until(() => con.executes.length === 1);
        expect(con.executes[0].armed).toEqual({ [real(a_r)]: [1], [real(b_r)]: [2] });
    });

    test("a file cleared on reattach and re-armed by another window isn't cleared again", async () => {
        const { con, sock } = await console_at();
        set_breakpoints([line_bp(b_r, 5)]);
        const t1 = attach(sock);
        await until(() => con.files.size === 1);
        detach(t1);
        set_breakpoints([line_bp(a_r, 1)]);
        attach(sock);
        await until(() => con.files.size === 1 && con.files.has(real(a_r)));
        await settle();
        // Another window arms b.R; then an unrelated edit here.
        await raw_request(sock, { v: 1, id: 9, op: 'breakpoints', files: { [b_r]: [{ line: 4 }] } });
        await until(() => con.files.has(real(b_r)));
        set_breakpoints([line_bp(a_r, 1), line_bp(a_r, 2)]);
        await until(() => con.files.get(real(a_r))?.length === 2);
        await settle();
        expect(con.files.get(real(b_r))).toEqual([4]);
    });

    test('a file re-added during reconciliation is still cleared when removed later', async () => {
        const { con, sock } = await console_at();
        // The console reports this file under the path the editor uses.
        const c_r = path.join(real(root), 'c.R');
        fs.writeFileSync(c_r, 'x <- 1\ny <- 2\n');
        set_breakpoints([line_bp(c_r, 2)]);
        const t1 = attach(sock);
        await until(() => con.files.size === 1);
        detach(t1);
        set_breakpoints([]);
        attach(sock);
        // Re-added while the reattach reconciles: the stale c.R has just
        // been cleared and the clearing mirror isn't answered yet.
        await until(() => con.files.size === 0, 5_000);
        set_breakpoints([line_bp(c_r, 1)]);
        await until(() => con.files.get(c_r)?.[0] === 1);
        await settle();
        set_breakpoints([]);
        await until(() => con.files.size === 0);
        expect(con.files.size).toBe(0);
    });

    test('a console a debug session owns does not hold sends for the full timeout', async () => {
        const { con, sock } = await console_at();
        for (const l of start_listeners) l({ type: 'raven-r', id: 'live', configuration: { consoleSocket: sock } });
        set_breakpoints([line_bp(a_r, 1)]);
        attach(sock);
        ipc.send_debug_program(sock, 'source("a.R")');
        await until(() => con.executes.length === 1, 3_000);
        expect(con.executes[0].armed).toEqual({ [real(a_r)]: [1] });
    });

    test('a symlinked breakpoint re-added after its real path was cleared stays armed', async () => {
        const { con, sock } = await console_at();
        set_breakpoints([line_bp(a_r, 3)]);
        const t1 = attach(sock);
        await until(() => con.files.size === 1);
        detach(t1);
        // Reattach with none: the link clears the console's real path.
        set_breakpoints([]);
        attach(sock);
        await until(() => con.files.size === 0);
        await settle();
        // Re-add through the editor's (symlinked) spelling.
        set_breakpoints([line_bp(a_r, 3)]);
        await until(() => con.files.size === 1);
        await settle();
        expect([...con.files]).toEqual([[real(a_r), [3]]]);
    });
});

describe('a console path the client cannot clear', () => {
    test('is cleared once per connection, without holding sends', async () => {
        const { con, sock } = await console_at();
        // Own files: this test turns one into a symlink.
        const dir = fs.mkdtempSync(path.join(root, 'swap-'));
        const s_a = path.join(dir, 'a.R');
        const s_b = path.join(dir, 'b.R');
        fs.writeFileSync(s_a, 'x <- 1\ny <- 2\n');
        fs.writeFileSync(s_b, 'x <- 1\n');
        set_breakpoints([line_bp(s_a, 2)]);
        const t1 = attach(sock);
        await until(() => con.files.size === 1);
        detach(t1);
        // The console remembers a.R's canonical path, which now resolves to
        // b.R: clearing it clears b.R, and the console keeps reporting a.R.
        fs.rmSync(s_a);
        fs.symlinkSync(s_b, s_a);
        set_breakpoints([]);
        const warn = console.warn;
        const warned: unknown[][] = [];
        console.warn = (...args: unknown[]) => { warned.push(args); };
        const stale = path.join(real(dir), "a.R");
        const s_c = path.join(dir, 'c.R');
        fs.writeFileSync(s_c, 'x <- 1\n');
        let mirrors = 0;
        let clears = 0;
        const original = con['handle'].bind(con);
        con['handle'] = (s: net.Socket, msg: Wire) => {
            if (msg.op === 'breakpoints') {
                mirrors++;
                const files = msg.files as Record<string, unknown[]>;
                if (files[stale]?.length === 0 && ++clears === 1) {
                    // An edit while the clear is applied queues another mirror.
                    setTimeout(() => set_breakpoints([line_bp(s_c, 1)]), 0);
                }
            }
            original(s, msg);
        };
        try {
            attach(sock);
            const start = Date.now();
            ipc.send_debug_program(sock, 'source("b.R")');
            await until(() => con.executes.length === 1, 5_000);
            expect(Date.now() - start).toBeLessThan(3_000);
            await settle(900);
            // The first mirror, the one clear, the edit, and nothing after.
            expect(clears).toBe(1);
            expect(mirrors).toBeLessThanOrEqual(4);
            expect(warned.filter((a) => String(a[0]).includes('could not clear')).length).toBe(1);
        } finally {
            console.warn = warn;
        }
    }, 20_000);
});

describe('a cleared file reported before its clear lands', () => {
    test('is not logged as one the client could not clear', async () => {
        const { con, sock } = await console_at();
        set_breakpoints([line_bp(b_r, 5)]);
        const t1 = attach(sock);
        await until(() => con.files.size === 1);
        detach(t1);
        set_breakpoints([]);
        con.ok_first = true;
        const warn = console.warn;
        const warned: unknown[][] = [];
        console.warn = (...args: unknown[]) => { warned.push(args); };
        try {
            attach(sock);
            await until(() => con.files.size === 0);
            await settle(600);
            expect(warned.filter((a) => String(a[0]).includes('could not clear'))).toEqual([]);
        } finally {
            console.warn = warn;
        }
    });
});

describe('launch with program', () => {
    async function run_program(sock: string): Promise<void> {
        const tracker = tracker_factory!.createDebugAdapterTracker({
            id: `s${n}`,
            configuration: { consoleSocket: sock, program: '/w/prog.R' },
        });
        tracker.onDidSendMessage({ type: 'response', command: 'configurationDone' });
    }

    test('an external console (consoleSocket, no terminal here) sources the program once', async () => {
        const { con, sock } = await console_at();
        await run_program(sock);
        await until(() => con.executes.length >= 1);
        await settle();
        expect(con.executes.map((e) => [e.code, e.debugProgram])).toEqual([
            ['source("/w/prog.R", echo = TRUE)', true],
        ]);
    });

    test('a console with a terminal in this window sources the program once', async () => {
        const { con, sock } = await console_at();
        attach(sock);
        await until(() => con.files.size === 0 && ipc.live_console_sockets().some(([, s]) => s === sock));
        await run_program(sock);
        await until(() => con.executes.length >= 1);
        await settle();
        expect(con.executes.length).toBe(1);
        expect(con.executes[0].debugProgram).toBe(true);
    });
});

describe('a console whose debugger is not running yet, or never will', () => {
    test("a console that can't run the debugger releases sends at once", async () => {
        const { con, sock } = await console_at();
        con.mirror_mode = 'unavailable';
        set_breakpoints([line_bp(a_r, 1)]);
        attach(sock);
        const start = Date.now();
        ipc.send_debug_program(sock, 'source("a.R")');
        await until(() => con.executes.length === 1, 5_000);
        expect(Date.now() - start).toBeLessThan(1_000);
    });

    test('breakpoints are armed when the debugger starts after the mirror gave up', async () => {
        const { con, sock } = await console_at();
        con.mirror_mode = 'not-ready';
        set_breakpoints([line_bp(a_r, 2)]);
        attach(sock);
        // The profiles outlast the link's retries (about 10 s): it gives up
        // and releases sends with nothing armed.
        ipc.send_debug_program(sock, 'source("a.R")');
        await until(() => con.executes.length === 1, 20_000);
        expect(con.files.size).toBe(0);
        // R finishes its startup profiles and the debugger starts.
        con.mirror_mode = 'ok';
        con.push({ event: 'ready' });
        await until(() => con.files.size === 1);
        expect([...con.files]).toEqual([[real(a_r), [2]]]);
    }, 30_000);

    test('the debugger starting during the last retry still arms breakpoints before sends', async () => {
        const { con, sock } = await console_at();
        con.mirror_mode = 'not-ready';
        // The link's first mirror makes 41 attempts. During the round trip
        // of the last one, R finishes its profiles and the debugger starts.
        con.before_refusal = async (n) => {
            if (n !== 41) return;
            con.mirror_mode = 'ok';
            con.push({ event: 'ready' });
            await settle(50);
        };
        set_breakpoints([line_bp(a_r, 2)]);
        attach(sock);
        const start = Date.now();
        ipc.send_debug_program(sock, 'source("a.R")');
        await until(() => con.executes.length === 1, 20_000);
        // Released by the replacement mirror (about 10.5 s), not the 15 s
        // backstop.
        expect(Date.now() - start).toBeLessThan(14_500);
        expect(con.executes[0].armed).toEqual({ [real(a_r)]: [2] });
    }, 30_000);
});

describe("the bound on how long a new console's first send is held", () => {
    /** Register a console whose send gate lasts `gate_ms`. */
    function attach_gated(sock: string, gate_ms: number): object {
        _set_mirror_gate_for_test(gate_ms);
        try {
            return attach(sock);
        } finally {
            _set_mirror_gate_for_test(15_000);
        }
    }

    test('a mirror still being applied when the time is up arms its breakpoints before the send', async () => {
        const { con, sock } = await console_at();
        // R is still starting; the debugger starts just before the gate's
        // time is up, and R takes a while to apply the mirror that follows.
        con.mirror_mode = 'not-ready';
        const start = Date.now();
        con.before_refusal = async () => {
            if (con.mirror_mode !== 'ok' && Date.now() - start > 700) {
                con.mirror_mode = 'ok';
                con.apply_delay_ms = 500;
                con.push({ event: 'ready' });
            }
        };
        set_breakpoints([line_bp(a_r, 2)]);
        const terminal = attach_gated(sock, 1_000);
        ipc.send_debug_program(sock, 'source("a.R")');
        await until(() => con.executes.length === 1, 5_000);
        expect(con.executes[0].armed).toEqual({ [real(a_r)]: [2] });
        // Held past the gate's own time, and released when the mirror
        // landed rather than at the extended deadline (2 s).
        const waited = Date.now() - start;
        expect(waited).toBeGreaterThan(1_050);
        expect(waited).toBeLessThan(1_900);
        detach(terminal);
    });

    test('a mirror that never lands holds the send for one extension only', async () => {
        const { con, sock } = await console_at();
        // Every answer is a slow `not-ready`: the first mirror is still
        // retrying at the deadline, and at the extended one.
        con.mirror_mode = 'not-ready';
        con.before_refusal = () => settle(300);
        set_breakpoints([line_bp(a_r, 2)]);
        const start = Date.now();
        const terminal = attach_gated(sock, 600);
        ipc.send_debug_program(sock, 'source("a.R")');
        await until(() => con.executes.length === 1, 5_000);
        const waited = Date.now() - start;
        expect(waited).toBeGreaterThanOrEqual(1_150);
        expect(waited).toBeLessThan(1_800);
        detach(terminal);
    });

    test('with no mirror on its way the send goes when the time is up', async () => {
        const { con, sock } = await console_at();
        // The console never acknowledges the subscription, so no mirror is
        // ever sent.
        con.silent_subscribe = true;
        set_breakpoints([line_bp(a_r, 2)]);
        const start = Date.now();
        const terminal = attach_gated(sock, 600);
        ipc.send_debug_program(sock, 'source("a.R")');
        await until(() => con.executes.length === 1, 5_000);
        const waited = Date.now() - start;
        expect(waited).toBeGreaterThanOrEqual(550);
        expect(waited).toBeLessThan(1_100);
        expect(con.mirrors).toBe(0);
        detach(terminal);
    });

    test('closing the console releases a held send at once', async () => {
        const { con, sock } = await console_at();
        con.mirror_mode = 'not-ready';
        set_breakpoints([line_bp(a_r, 2)]);
        const terminal = attach(sock);
        ipc.send_debug_program(sock, 'source("a.R")');
        await settle(300);
        expect(con.executes.length).toBe(0);
        // This terminal closing only detaches: the console lives on and takes
        // the send.
        for (const l of close_listeners) l(terminal);
        await until(() => con.executes.length === 1, 2_000);
        detach(terminal);
    });
});

describe('auto-attach', () => {
    test('a stop heard twice (replayed on subscribe and pushed) starts one session', async () => {
        const { con, sock } = await console_at();
        set_breakpoints([]);
        attach(sock);
        await until(() => ipc.live_console_sockets().some(([, s]) => s === sock));
        await settle(200);
        const before = started.filter((c) => c.consoleSocket === sock).length;
        con.push({ event: 'stopped', reason: 'breakpoint' });
        con.push({ event: 'stopped', reason: 'breakpoint' });
        await settle(300);
        expect(started.filter((c) => c.consoleSocket === sock).length - before).toBe(1);
    });
});

describe('a stop heard while its console\'s session is being torn down', () => {
    test('is dropped when R leaves it before the teardown finishes', async () => {
        const { con, sock } = await console_at();
        set_breakpoints([]);
        attach(sock);
        await until(() => ipc.live_console_sockets().some(([, s]) => s === sock));
        await settle(200);
        fs.writeFileSync(path.join(path.dirname(sock), 'd'), '');
        play_host = true;
        try {
            con.push({ event: 'stopped', reason: 'breakpoint' });
            await until(() => start_sessions.some((s) => s.configuration.consoleSocket === sock), 3_000);
            const session = start_sessions.find((s) => s.configuration.consoleSocket === sock)!;
            // The console ends the session; VS Code is tearing it down
            // when R stops again, and the user types `c` at `Browse>`.
            tracker_factory!.createDebugAdapterTracker(session).onDidSendMessage({ type: 'event', event: 'terminated' });
            con.push({ event: 'stopped', reason: 'breakpoint' });
            con.push({ event: 'running' });
            await settle(200);
            const before = started.filter((c) => c.consoleSocket === sock).length;
            host_end(session as HostSession);
            await settle(300);
            expect(started.filter((c) => c.consoleSocket === sock).length - before).toBe(0);
            // A stop still there when the teardown finishes attaches.
            con.push({ event: 'stopped', reason: 'breakpoint' });
            await until(() => started.filter((c) => c.consoleSocket === sock).length - before === 1, 2_000);
        } finally {
            play_host = false;
        }
    });
});

describe('an explicit launch', () => {
    test('a stop heard while it resolves (F5 reattaching a stopped console) is left to its session', async () => {
        const { con, sock } = await console_at();
        set_breakpoints([]);
        attach(sock);
        await until(() => ipc.live_console_sockets().some(([, s]) => s === sock));
        await settle(200);
        // The console's DAP socket, which the launch waits for.
        fs.writeFileSync(path.join(path.dirname(sock), 'd'), '');
        const before = started.filter((c) => c.consoleSocket === sock).length;
        const resolving = config_providers[0].resolveDebugConfiguration(
            undefined,
            { type: 'raven-r', request: 'launch', name: 'Source R file', consoleSocket: sock },
        );
        con.push({ event: 'stopped', reason: 'breakpoint' });
        expect(await resolving).toMatchObject({ consoleSocket: sock });
        // Still before VS Code has started the launch's session.
        con.push({ event: 'stopped', reason: 'breakpoint' });
        await settle(300);
        expect(started.filter((c) => c.consoleSocket === sock).length - before).toBe(0);
        // The launch's session starts and shows the stop.
        for (const l of start_listeners) l({ type: 'raven-r', id: 'f5', configuration: { consoleSocket: sock } });
    });

    test("one console's launch doesn't hold back another console's stop", async () => {
        const a = await console_at();
        const b = await console_at();
        set_breakpoints([]);
        attach(a.sock);
        attach(b.sock);
        await until(() => ipc.live_console_sockets().some(([, s]) => s === b.sock));
        await settle(200);
        // A's launch waits for A's DAP socket, which doesn't exist yet.
        const resolving = config_providers[0].resolveDebugConfiguration(
            undefined,
            { type: 'raven-r', request: 'launch', name: 'Source R file', consoleSocket: a.sock },
        );
        b.con.push({ event: 'stopped', reason: 'breakpoint' });
        await until(() => started.some((c) => c.consoleSocket === b.sock), 2_000);
        fs.writeFileSync(path.join(path.dirname(a.sock), 'd'), '');
        await resolving;
        for (const l of start_listeners) l({ type: 'raven-r', id: 'fa', configuration: { consoleSocket: a.sock } });
    });

    test("a stop held for a launch whose session never starts isn't lost", async () => {
        const { con, sock } = await console_at();
        set_breakpoints([]);
        attach(sock);
        await until(() => ipc.live_console_sockets().some(([, s]) => s === sock));
        await settle(200);
        fs.writeFileSync(path.join(path.dirname(sock), 'd'), '');
        _set_launch_timeouts_for_test(600, 10_000);
        try {
            await config_providers[0].resolveDebugConfiguration(
                undefined,
                { type: 'raven-r', request: 'launch', name: 'Source R file', consoleSocket: sock },
            );
            con.push({ event: 'stopped', reason: 'breakpoint' });
            await settle(300);
            expect(started.some((c) => c.consoleSocket === sock)).toBe(false);
            // The claim expires with no session: the stop auto-attaches.
            await until(() => started.some((c) => c.consoleSocket === sock), 3_000);
        } finally {
            _set_launch_timeouts_for_test(10_000, 10_000);
        }
    });

    test('a launch still resolving keeps its console past the claim timeout', async () => {
        const { con, sock } = await console_at();
        set_breakpoints([]);
        attach(sock);
        await until(() => ipc.live_console_sockets().some(([, s]) => s === sock));
        await settle(200);
        fs.writeFileSync(path.join(path.dirname(sock), 'd'), '');
        // Saving the program takes longer than a claim lasts.
        const program = path.join(root, 'slow-save.R');
        let saved: (ok: boolean) => void = () => undefined;
        text_documents.push({ uri: { fsPath: program }, isDirty: true, save: () => new Promise((r) => { saved = r; }) });
        _set_launch_timeouts_for_test(200, 10_000);
        try {
            const resolving = config_providers[0].resolveDebugConfiguration(
                undefined,
                { type: 'raven-r', request: 'launch', name: 'Source R file', program, consoleSocket: sock },
            );
            con.push({ event: 'stopped', reason: 'breakpoint' });
            await settle(500);
            expect(started.some((c) => c.consoleSocket === sock)).toBe(false);
            saved(true);
            expect(await resolving).toMatchObject({ consoleSocket: sock });
            for (const l of start_listeners) l({ type: 'raven-r', id: 'slow', configuration: { consoleSocket: sock } });
            await settle(400);
            expect(started.some((c) => c.consoleSocket === sock)).toBe(false);
        } finally {
            text_documents.length = 0;
            _set_launch_timeouts_for_test(10_000, 10_000);
        }
    });

    test("a launch that has chosen its console doesn't hold back another console's stop", async () => {
        const b = await console_at();
        const a = await console_at();
        set_breakpoints([]);
        attach(b.sock);
        attach(a.sock);
        await until(() => ipc.live_console_sockets().some(([, s]) => s === a.sock));
        await settle(200);
        // F5 with no console given picks the newest (A) and waits for its
        // DAP socket, which doesn't exist yet.
        const resolving = config_providers[0].resolveDebugConfiguration(
            undefined,
            { type: 'raven-r', request: 'launch', name: 'R console' },
        );
        await settle(100);
        b.con.push({ event: 'stopped', reason: 'breakpoint' });
        await until(() => started.some((c) => c.consoleSocket === b.sock), 2_000);
        fs.writeFileSync(path.join(path.dirname(a.sock), 'd'), '');
        expect(await resolving).toMatchObject({ consoleSocket: a.sock });
        for (const l of start_listeners) l({ type: 'raven-r', id: 'f5a', configuration: { consoleSocket: a.sock } });
    });

    test("a launch that throws while it holds the console doesn't keep its stop held", async () => {
        const { con, sock } = await console_at();
        set_breakpoints([]);
        attach(sock);
        await until(() => ipc.live_console_sockets().some(([, s]) => s === sock));
        await settle(200);
        const program = path.join(root, 'save-throws.R');
        let fail: (e: Error) => void = () => undefined;
        text_documents.push({ uri: { fsPath: program }, isDirty: true, save: () => new Promise((_r, j) => { fail = j; }) });
        try {
            const resolving = config_providers[0].resolveDebugConfiguration(
                undefined,
                { type: 'raven-r', request: 'launch', name: 'Source R file', program, consoleSocket: sock },
            ) as Promise<unknown>;
            con.push({ event: 'stopped', reason: 'breakpoint' });
            await settle(200);
            expect(started.some((c) => c.consoleSocket === sock)).toBe(false);
            fail(new Error('disk full'));
            await expect(resolving).rejects.toThrow('disk full');
            await until(() => started.some((c) => c.consoleSocket === sock), 2_000);
        } finally {
            text_documents.length = 0;
        }
    });

    test("one launch failing doesn't release a console another launch still holds", async () => {
        const { con, sock } = await console_at();
        set_breakpoints([]);
        attach(sock);
        await until(() => ipc.live_console_sockets().some(([, s]) => s === sock));
        await settle(200);
        fs.writeFileSync(path.join(path.dirname(sock), 'd'), '');
        const slow = path.join(root, 'slow-a.R');
        const refused = path.join(root, 'refused-b.R');
        let saved_a: (ok: boolean) => void = () => undefined;
        text_documents.push(
            { uri: { fsPath: slow }, isDirty: true, save: () => new Promise((r) => { saved_a = r; }) },
            { uri: { fsPath: refused }, isDirty: true, save: async () => false },
        );
        try {
            const a = config_providers[0].resolveDebugConfiguration(
                undefined,
                { type: 'raven-r', request: 'launch', name: 'A', program: slow, consoleSocket: sock },
            );
            con.push({ event: 'stopped', reason: 'breakpoint' });
            await settle(200);
            // B targets the same console and fails (its save is refused).
            expect(await config_providers[0].resolveDebugConfiguration(
                undefined,
                { type: 'raven-r', request: 'launch', name: 'B', program: refused, consoleSocket: sock },
            )).toBeUndefined();
            await settle(300);
            expect(started.some((c) => c.consoleSocket === sock)).toBe(false);
            saved_a(true);
            expect(await a).toMatchObject({ consoleSocket: sock });
            for (const l of start_listeners) l({ type: 'raven-r', id: 'a', configuration: { consoleSocket: sock } });
            await settle(300);
            expect(started.some((c) => c.consoleSocket === sock)).toBe(false);
        } finally {
            text_documents.length = 0;
        }
    });

    test("a launch with an empty consoleSocket holds back stops until it has chosen", async () => {
        const { con, sock } = await console_at();
        set_breakpoints([]);
        attach(sock);
        await until(() => ipc.live_console_sockets().some(([, s]) => s === sock));
        await settle(200);
        fs.writeFileSync(path.join(path.dirname(sock), 'd'), '');
        const program = path.join(root, 'empty-socket.R');
        let saved: (ok: boolean) => void = () => undefined;
        text_documents.push({ uri: { fsPath: program }, isDirty: true, save: () => new Promise((r) => { saved = r; }) });
        try {
            // `""` is no console: resolution picks one (this one) after the save.
            const resolving = config_providers[0].resolveDebugConfiguration(
                undefined,
                { type: 'raven-r', request: 'launch', name: 'Source R file', program, consoleSocket: '' },
            );
            con.push({ event: 'stopped', reason: 'breakpoint' });
            await settle(300);
            expect(started.some((c) => c.consoleSocket === sock)).toBe(false);
            saved(true);
            expect(await resolving).toMatchObject({ consoleSocket: sock });
            for (const l of start_listeners) l({ type: 'raven-r', id: 'empty', configuration: { consoleSocket: sock } });
            await settle(300);
            expect(started.some((c) => c.consoleSocket === sock)).toBe(false);
        } finally {
            text_documents.length = 0;
        }
    });

    test('a held stop that R has moved past is dropped', async () => {
        const { con, sock } = await console_at();
        set_breakpoints([]);
        attach(sock);
        await until(() => ipc.live_console_sockets().some(([, s]) => s === sock));
        await settle(200);
        // The launch waits for a DAP socket that never appears, and fails.
        _set_launch_timeouts_for_test(10_000, 600);
        try {
            const resolving = config_providers[0].resolveDebugConfiguration(
                undefined,
                { type: 'raven-r', request: 'launch', name: 'Source R file', consoleSocket: sock },
            );
            con.push({ event: 'stopped', reason: 'breakpoint' });
            await settle(100);
            // The user typed `c` at `Browse>`: the console says the stop is
            // over as R resumes, long before R is back at its prompt.
            con.push({ event: 'running' });
            expect(await resolving).toBeUndefined();
            await settle(300);
            expect(started.some((c) => c.consoleSocket === sock)).toBe(false);
            // The next stop is a new one and attaches as usual.
            con.push({ event: 'stopped', reason: 'breakpoint' });
            await until(() => started.some((c) => c.consoleSocket === sock), 2_000);
        } finally {
            _set_launch_timeouts_for_test(10_000, 10_000);
        }
    });
});

describe("the host's launch sequence: a launch whose preLaunchTask outlasts its claim", () => {
    /** A console with a terminal here and a DAP socket; claims last `claim_ms`. */
    async function ready_console(): Promise<{ con: FakeConsole; sock: string; terminal: object }> {
        const { con, sock } = await console_at();
        set_breakpoints([]);
        const terminal = attach(sock);
        await until(() => ipc.live_console_sockets().some(([, s]) => s === sock));
        await settle(200);
        fs.writeFileSync(path.join(path.dirname(sock), 'd'), '');
        return { con, sock, terminal };
    }
    /** A `preLaunchTask` the test finishes. */
    function slow_task(): { task: Promise<boolean>; finish(ok: boolean): void } {
        let finish: (ok: boolean) => void = () => undefined;
        const task = new Promise<boolean>((r) => { finish = r; });
        return { task, finish };
    }
    const issued = (sock: string) => descriptors.filter((d) => d === sock).length;
    const explicit = (sock: string, name: string): LaunchConfig =>
        ({ type: 'raven-r', request: 'launch', name, program: '/w/prog.R', consoleSocket: sock });
    /** With VS Code's sequence played and a 300 ms claim. */
    async function hosted(body: () => Promise<void>): Promise<void> {
        play_host = true;
        _set_launch_timeouts_for_test(300, 10_000);
        try {
            await body();
        } finally {
            play_host = false;
            _set_launch_timeouts_for_test(10_000, 10_000);
        }
    }

    test('a stop that attached while the task ran keeps the console; the launch is refused and says so', () => hosted(async () => {
        const { con, sock } = await ready_console();
        const { task, finish } = slow_task();
        const launch = host_launch(explicit(sock, 'Slow build'), { task });
        await settle(100);
        con.push({ event: 'stopped', reason: 'breakpoint' });
        // Held for the launch while its claim lasts, then attached.
        await settle(100);
        expect(issued(sock)).toBe(0);
        await until(() => issued(sock) === 1, 3_000);
        await settle(100);
        const warned = warning_messages.length;
        finish(true);
        expect(await launch).toBeUndefined();
        expect(issued(sock)).toBe(1);
        expect(warning_messages.slice(warned).join()).toContain('"Slow build" was not started, and its program did not run');
    }));

    test("closing the console's terminal while the task runs (the console lives on) changes nothing", () => hosted(async () => {
        const { con, sock, terminal } = await ready_console();
        const { task, finish } = slow_task();
        const launch = host_launch(explicit(sock, 'Slow build'), { task });
        await settle(100);
        con.push({ event: 'stopped', reason: 'breakpoint' });
        await until(() => issued(sock) === 1, 3_000);
        await settle(100);
        // The session showing the stop is still there.
        detach(terminal);
        finish(true);
        expect(await launch).toBeUndefined();
        expect(issued(sock)).toBe(1);
    }));

    test('a launch that finds a session another launch started replaces it, as before', () => hosted(async () => {
        const { con, sock } = await ready_console();
        const { task, finish } = slow_task();
        const launch = host_launch(explicit(sock, 'Slow build'), { task });
        await settle(100);
        con.push({ event: 'stopped', reason: 'breakpoint' });
        await until(() => issued(sock) === 1, 3_000);
        await settle(100);
        // The stop's session ends, and the user starts a session by hand.
        host_end([...start_sessions].reverse().find((s) => s.configuration.consoleSocket === sock)!);
        // (A mark of the extension's own, written into launch.json, is not
        // taken for an automatic attach's.)
        const by_hand = await host_launch(
            { type: 'raven-r', request: 'launch', name: 'R console', consoleSocket: sock, ravenAutoAttach: 1e9 },
        );
        expect(by_hand).toBeDefined();
        finish(true);
        const session = await launch;
        expect(session).toBeDefined();
        expect(issued(sock)).toBe(3);
        host_end(by_hand!);
        host_end(session!);
    }));

    test('a launch whose task finishes within its claim gets the console, and the stop is its to show', () => hosted(async () => {
        const { con, sock } = await ready_console();
        const { task, finish } = slow_task();
        const launch = host_launch(explicit(sock, 'Quick build'), { task });
        await settle(100);
        con.push({ event: 'stopped', reason: 'breakpoint' });
        await settle(100);
        finish(true);
        expect(await launch).toBeDefined();
        await settle(600);
        expect(issued(sock)).toBe(1);
    }));

    test('a stop reported after the task, before the launch\'s session has started, is left to that session', () => hosted(async () => {
        const { con, sock } = await ready_console();
        const { task, finish } = slow_task();
        // The claim made when the launch resolved has run out by the time
        // the task finishes; the adapter's handshake then takes 150 ms.
        const launch = host_launch(explicit(sock, 'Slow build'), { task, adapter_ms: 150 });
        await settle(500);
        finish(true);
        await until(() => issued(sock) === 1, 2_000);
        con.push({ event: 'stopped', reason: 'breakpoint' });
        expect(await launch).toBeDefined();
        await settle(600);
        expect(issued(sock)).toBe(1);
    }));

    test('a launch whose task fails is never heard from again, and the stop it held attaches', () => hosted(async () => {
        const { con, sock } = await ready_console();
        const { task, finish } = slow_task();
        const launch = host_launch(explicit(sock, 'Broken build'), { task });
        await settle(100);
        con.push({ event: 'stopped', reason: 'breakpoint' });
        finish(false);
        expect(await launch).toBeUndefined();
        expect(issued(sock)).toBe(0);
        await until(() => issued(sock) === 1, 3_000);
    }));

    test('a stop that attached and ended while the task ran does not refuse the launch', () => hosted(async () => {
        const { con, sock } = await ready_console();
        const { task, finish } = slow_task();
        const launch = host_launch(explicit(sock, 'Slow build'), { task });
        await settle(100);
        con.push({ event: 'stopped', reason: 'breakpoint' });
        await until(() => issued(sock) === 1, 3_000);
        await settle(100);
        // The user continued; R reached the prompt and the session ended.
        const attached = [...start_sessions].reverse().find((s) => s.configuration.consoleSocket === sock)!;
        host_end(attached);
        finish(true);
        const session = await launch;
        expect(session).toBeDefined();
        expect(issued(sock)).toBe(2);
        host_end(session!);
    }));

    test('a session the console has ended, still being torn down, does not refuse the launch', () => hosted(async () => {
        const { con, sock } = await ready_console();
        const { task, finish } = slow_task();
        const launch = host_launch(explicit(sock, 'Slow build'), { task });
        await settle(100);
        con.push({ event: 'stopped', reason: 'breakpoint' });
        await until(() => issued(sock) === 1, 3_000);
        await settle(100);
        const attached = [...start_sessions].reverse().find((s) => s.configuration.consoleSocket === sock)!;
        tracker_factory!.createDebugAdapterTracker(attached).onDidSendMessage({ type: 'event', event: 'terminated' });
        finish(true);
        const session = await launch;
        expect(session).toBeDefined();
        host_end(attached);
        host_end(session!);
    }));

    test("another console's stop attaching does not refuse the launch", () => hosted(async () => {
        const a = await ready_console();
        const b = await ready_console();
        const { task, finish } = slow_task();
        const launch = host_launch(explicit(a.sock, 'Slow build'), { task });
        await settle(100);
        b.con.push({ event: 'stopped', reason: 'breakpoint' });
        await until(() => issued(b.sock) === 1, 3_000);
        await settle(400);
        finish(true);
        expect(await launch).toBeDefined();
        expect(issued(a.sock)).toBe(1);
    }));

    test('a launch started while a session already shows a stop replaces it, as before', () => hosted(async () => {
        const { con, sock } = await ready_console();
        con.push({ event: 'stopped', reason: 'breakpoint' });
        await until(() => issued(sock) === 1, 3_000);
        await settle(100);
        expect(await host_launch(explicit(sock, 'Run it now'))).toBeDefined();
        expect(issued(sock)).toBe(2);
    }));

    test('a restart that re-resolves an edited configuration is not refused by its own session', () => hosted(async () => {
        const { con, sock } = await ready_console();
        const { task, finish } = slow_task();
        // The launch resolves, then a stop attaches (so the console's
        // attach count has moved on since) and ends; the launch starts.
        const launch = host_launch(explicit(sock, 'Edited'), { task });
        await settle(100);
        con.push({ event: 'stopped', reason: 'breakpoint' });
        await until(() => issued(sock) === 1, 3_000);
        await settle(100);
        host_end([...start_sessions].reverse().find((s) => s.configuration.consoleSocket === sock)!);
        finish(true);
        const session = await launch;
        expect(session).toBeDefined();
        // Restart with launch.json edited: VS Code resolves the
        // configuration again and calls the second hook, while the session
        // is still this console's (debugService.ts `restartSession`, lines
        // 783-787 of 1.82.0).
        const provider = config_providers[0];
        const again = await provider.resolveDebugConfiguration(undefined, explicit(sock, 'Edited'));
        expect(await provider.resolveDebugConfigurationWithSubstitutedVariables!(undefined, again)).toBeDefined();
        host_end(session!);
    }));
});

describe('with the R console turned off', () => {
    test('a raven-r launch configuration says why instead of failing to find an adapter', async () => {
        const ctx = { subscriptions: [] as Array<{ dispose(): void }> };
        const n_before = config_providers.length;
        register_debugger_unavailable(ctx as never);
        const provider = config_providers[n_before];
        expect(provider).toBeDefined();
        const result = await provider.resolveDebugConfiguration(undefined, { type: 'raven-r', request: 'launch', name: 'x' });
        expect(result).toBeUndefined();
        expect(error_messages.at(-1)).toContain('raven.rConsole.activation');
        for (const d of ctx.subscriptions) d.dispose();
    });
});

// A console's socket file exists from its bind() and accepts from its
// listen(), a moment later; a connect in between is refused (#912).
describe.skipIf(process.platform === 'win32')("a console's first control connection", () => {
    /**
     * Leave a socket file at `sock` that refuses connections, as a console's
     * does between bind() and listen(): a process that listens there and is
     * killed leaves the file and no listener.
     */
    function refusing_socket(sock: string): void {
        const listen_and_die = `require('net').createServer().listen(${JSON.stringify(sock)}, () => process.kill(process.pid, 'SIGKILL'))`;
        const r = spawnSync(process.execPath, ['-e', listen_and_die]);
        if (r.signal !== 'SIGKILL' || !fs.statSync(sock).isSocket()) throw new Error(`no refusing socket at ${sock}`);
    }
    /** A console of these tests, its connections observed. */
    async function watched_console(listen = true): Promise<{ con: FakeConsole; sock: string }> {
        const c = await console_at(listen);
        watched.add(c.sock);
        return c;
    }
    const tried = (sock: string) => attempts.filter((a) => a.path === sock);
    const refusals = (sock: string) => tried(sock).filter((a) => a.outcome === 'ECONNREFUSED').length;
    const refused = (sock: string) => refusals(sock) > 0;
    const subscriptions = (sock: string) => tried(sock).filter((a) => a.wrote.includes('"subscribe"'));
    function capture_warnings(): { about(sock: string): string[]; first_at(sock: string): number; restore(): void } {
        const warn = console.warn;
        const warned: Array<{ at: number; text: string }> = [];
        console.warn = (...args: unknown[]) => { warned.push({ at: performance.now(), text: args.map(String).join(' ') }); };
        return {
            about: (sock) => warned.filter((m) => m.text.includes(sock)).map((m) => m.text),
            first_at: (sock) => warned.find((m) => m.text.includes(sock))?.at ?? NaN,
            restore: () => { console.warn = warn; },
        };
    }

    test('refused while the console is not listening yet, then linked once it listens', async () => {
        const w = capture_warnings();
        try {
            const { con, sock } = await watched_console(false);
            refusing_socket(sock);
            set_breakpoints([line_bp(a_r, 1)]);
            const t = attach(sock);
            // Linked by a retry after a retry, not only the first one.
            await until(() => refusals(sock) >= 2);
            await con.listen_over_refusing();
            await until(() => con.files.size === 1);
            expect([...con.files]).toEqual([[real(a_r), [1]]]);
            expect(con.subscribes).toBe(1);
            expect(w.about(sock)).toEqual([]);
            // The link's connection is the one closed when it goes.
            detach(t);
            await until(() => con.subscriber_closes === 1);
        } finally {
            w.restore();
        }
    }, 15_000);

    test('a path that keeps refusing is given up at the bound, once, and logged', async () => {
        const w = capture_warnings();
        _set_launch_timeouts_for_test(10_000, 800);
        try {
            const { con, sock } = await watched_console(false);
            const before = performance.now();
            attach(sock);
            // The link's deadline is between these.
            const bound = performance.now() + 800;
            // The link has looked for the file once already, so part of the
            // budget goes to waiting for it.
            refusing_socket(sock);
            await until(() => w.about(sock).length > 0);
            expect(w.about(sock)[0]).toContain('ECONNREFUSED');
            // Not given up before the deadline.
            expect(w.first_at(sock)).toBeGreaterThanOrEqual(before + 800);
            const n = tried(sock).length;
            await con.listen_over_refusing();
            await settle(400);
            expect(tried(sock).length).toBe(n);
            expect(con.subscribes).toBe(0);
            expect(w.about(sock).length).toBe(1);
            // Only the first attempt may start after the bound (the file can
            // be seen late, as on main).
            expect(tried(sock).slice(1).filter((a) => a.at >= bound)).toEqual([]);
        } finally {
            _set_launch_timeouts_for_test(10_000, 10_000);
            w.restore();
        }
    }, 15_000);

    test('no connection once the terminal is closed during the retries', async () => {
        const w = capture_warnings();
        try {
            const { con, sock } = await watched_console(false);
            refusing_socket(sock);
            const t = attach(sock);
            await until(() => refused(sock));
            detach(t);
            const n = tried(sock).length;
            await con.listen_over_refusing();
            await settle(400);
            expect(tried(sock).length).toBe(n);
            expect(con.subscribes).toBe(0);
            expect(w.about(sock)).toEqual([]);
        } finally {
            w.restore();
        }
    }, 15_000);

    test('a socket file removed during the retries is not retried, and is logged', async () => {
        const w = capture_warnings();
        try {
            const { con, sock } = await watched_console(false);
            refusing_socket(sock);
            attach(sock);
            await until(() => refused(sock));
            fs.rmSync(sock);
            await until(() => w.about(sock).length > 0);
            expect(w.about(sock)[0]).toContain('ENOENT');
            const n = tried(sock).length;
            await con.listen();
            await settle(400);
            expect(tried(sock).length).toBe(n);
            expect(con.subscribes).toBe(0);
            expect(w.about(sock).length).toBe(1);
        } finally {
            w.restore();
        }
    }, 15_000);

    test('a console already listening is linked on the first attempt, and not reconnected after', async () => {
        const w = capture_warnings();
        try {
            // The console closes the connection.
            const first = await watched_console();
            attach(first.sock);
            await until(() => first.con.subscribes === 1);
            expect(tried(first.sock)[0].outcome).toBe('connect');
            expect(tried(first.sock)[0].wrote).toContain('"subscribe"');
            first.con.drop_subscribers();
            await until(() => first.con.subscriber_closes === 1);
            // The connection fails on the client's side.
            const second = await watched_console();
            attach(second.sock);
            await until(() => second.con.subscribes === 1);
            subscriptions(second.sock)[0].sock.destroy(new Error('connection lost'));
            await until(() => second.con.subscriber_closes === 1);
            await settle(400);
            for (const { con, sock } of [first, second]) {
                expect(subscriptions(sock).length).toBe(1);
                expect(con.subscribes).toBe(1);
                expect(w.about(sock)).toEqual([]);
            }
        } finally {
            w.restore();
        }
    }, 15_000);
});
