/**
 * The real plot-viewer webview (App.svelte and everything it imports), built
 * with the extension's own esbuild and Svelte settings and mounted in jsdom.
 * The network is the test's: every `/plot` request waits in `plots` until the
 * test answers it, the way httpgd makes a redraw wait while R is busy.
 *
 * The bundle runs inside `with (scope)`, so it sees this jsdom window and the
 * stubs below without anything being put on `globalThis`, where other test
 * files in the same Bun process would find it.
 */
import { JSDOM } from 'jsdom';
import { createRequire } from 'node:module';
import { join } from 'node:path';

const VSCODE_DIR = join(import.meta.dir, '..', '..', '..', 'editors', 'vscode');

let bundle: Promise<string> | undefined;
function build_bundle(): Promise<string> {
    bundle ??= (async () => {
        const require = createRequire(join(VSCODE_DIR, 'package.json'));
        const esbuild = require('esbuild');
        const plugin = require('esbuild-svelte');
        const out = await esbuild.build({
            entryPoints: [join(VSCODE_DIR, 'src', 'plot', 'webview', 'main.ts')],
            absWorkingDir: VSCODE_DIR,
            bundle: true,
            platform: 'browser',
            format: 'iife',
            mainFields: ['svelte', 'browser', 'module', 'main'],
            conditions: ['svelte', 'browser'],
            plugins: [(plugin.default ?? plugin)({ compilerOptions: { css: 'external' } })],
            loader: { '.css': 'empty' },
            outdir: 'unused',
            write: false,
            logLevel: 'silent',
        });
        return out.outputFiles.find((f: { path: string }) => f.path.endsWith('.js')).text;
    })();
    return bundle;
}

export type PlotRequest = {
    id: string;
    width: number;
    height: number;
    upid: number;
    renderer: string;
    aborted: boolean;
    /** Answer with a drawing of this plot; by default at the size asked for. */
    draw: (label: string, size?: { width: number; height: number }) => void;
    respond: (response: Response) => void;
    fail: () => void;
};

/** An httpgd document with one `<text>`, so a test can tell versions apart. */
export function httpgd_svg(label: string, width: number, height: number): string {
    return '<svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink" class="httpgd" '
        + `width="${width.toFixed(2)}" height="${height.toFixed(2)}" viewBox="0 0 ${width.toFixed(2)} ${height.toFixed(2)}">\n`
        + '<defs>\n</defs>\n<rect width="100%" height="100%" style="stroke: none;fill: #FFFFFF;"/>\n'
        + `<g clip-path="url(#c0)">\n<g><text x="1.00" y="2.00" style="font-size: 12.00px;">${label}</text></g>\n</g>\n</svg>`;
}

export async function mount_plot_viewer(size = { width: 800, height: 600 }) {
    const code = await build_bundle();
    const dom = new JSDOM('<!doctype html><html><body></body></html>', { pretendToBeVisual: true });
    const window = dom.window as unknown as Window & Record<string, unknown>;
    const viewport = { ...size };
    const proto = (window.HTMLElement as unknown as { prototype: object }).prototype;
    Object.defineProperty(proto, 'clientWidth', { get: () => viewport.width });
    Object.defineProperty(proto, 'clientHeight', { get: () => viewport.height });

    const plots: PlotRequest[] = [];
    const list = { ids: [] as string[], upid: 0 };
    const errors: string[] = [];
    let on_state_change = () => {};

    // The webview's timers (resize debounce, retry backoff) run on this clock,
    // which only `settle` moves, so a slow machine can't reorder them.
    let now = 0;
    let next_timer = 1;
    const timers = new Map<number, { at: number; run: () => void }>();

    const fetch_stub = (input: string, init?: { signal?: AbortSignal }) => {
        const url = new URL(input);
        if (url.pathname === '/plots') {
            return Promise.resolve(Response.json({
                state: { upid: list.upid, hsize: list.ids.length, active: true },
                plots: list.ids.map(id => ({ id })),
            }));
        }
        return new Promise<Response>((resolve, reject) => {
            const q = url.searchParams;
            const request: PlotRequest = {
                id: q.get('id') ?? '',
                width: Number(q.get('width')),
                height: Number(q.get('height')),
                upid: Number(q.get('c')),
                renderer: q.get('renderer') ?? '',
                aborted: false,
                draw: (label, at = { width: request.width, height: request.height }) =>
                    resolve(new Response(httpgd_svg(label, at.width, at.height))),
                respond: resolve,
                fail: () => reject(new TypeError('Failed to fetch')),
            };
            init?.signal?.addEventListener('abort', () => {
                request.aborted = true;
                reject(new DOMException('aborted', 'AbortError'));
            });
            plots.push(request);
        });
    };
    class SocketStub {
        addEventListener(type: string, listener: () => void) {
            if (type === 'message') on_state_change = listener;
            if (type === 'open') queueMicrotask(listener);
        }
        close() {}
    }
    const scope: Record<string, unknown> = {
        window,
        fetch: fetch_stub,
        WebSocket: SocketStub,
        AbortController,
        URL,
        setTimeout: (run: () => void, ms = 0) => {
            timers.set(next_timer, { at: now + ms, run });
            return next_timer++;
        },
        clearTimeout: (id: number) => { timers.delete(id); },
        acquireVsCodeApi: () => ({
            postMessage: (m: { type: string; payload: { message?: string } }) => {
                if (m.type === 'report-error') errors.push(m.payload.message ?? '');
            },
        }),
    };
    new Function('window', 'scope', `with (window) { with (scope) { ${code}\n} }`)(window, scope);

    /** Let promises and Svelte effects finish. */
    const idle = () => new Promise(r => setTimeout(r, 10));
    /** Move the webview's clock on, and run the timers that come due, in order. */
    const settle = async (webview_ms = 0) => {
        const until = now + webview_ms;
        await idle();
        for (;;) {
            const [due] = [...timers].filter(([, t]) => t.at <= until).sort(([, a], [, b]) => a.at - b.at);
            if (!due) break;
            timers.delete(due[0]);
            now = due[1].at;
            due[1].run();
            await idle();
        }
        now = until;
    };
    const text = (selector: string) =>
        window.document.querySelector(selector)?.textContent?.trim() ?? null;

    return {
        errors,
        settle,
        /** Every `/plot` request so far, oldest first. */
        plots,
        pending: () => plots.filter(p => !p.aborted),
        last: () => plots[plots.length - 1],
        /** What the panel shows now. */
        shown: () => ({
            plot: text('.plot-host text'),
            scaled: window.document.querySelector('.plot-host.scaled') !== null,
            outdated: window.document.querySelector('.plot-host.outdated') !== null,
            status: text('.plot-status'),
            placeholder: text('.placeholder'),
            banner: text('.banner'),
            counter: text('.counter'),
        }),
        html: () => window.document.querySelector('.plot-host')?.innerHTML ?? '',
        /** The host's state-update message. */
        host: async (upid: number, over: Record<string, unknown> = {}, sessionEnded = false) => {
            window.dispatchEvent(new (dom.window.MessageEvent)('message', {
                data: {
                    type: 'state-update',
                    payload: {
                        activeSession: {
                            sessionId: 's', httpgdBaseUrl: 'http://127.0.0.1:9', httpgdToken: 't', upid, ...over,
                        },
                        sessionEnded,
                        themeApplied: false,
                    },
                },
            }));
            await settle();
        },
        /** httpgd's plot list changes, or it only says that something did. */
        httpgd: async (ids: string[], upid: number) => {
            list.ids = ids;
            list.upid = upid;
            on_state_change();
            await settle();
        },
        /** The list the next connection will get. */
        set_list: (ids: string[], upid: number) => { list.ids = ids; list.upid = upid; },
        resize: async (width: number, height: number) => {
            viewport.width = width;
            viewport.height = height;
            window.dispatchEvent(new (dom.window.Event)('resize'));
            await settle(120);
        },
        click: async (title: string) => {
            (window.document.querySelector(`button[title="${title}"]`) as HTMLButtonElement).click();
            await settle();
        },
        close: () => dom.window.close(),
    };
}
