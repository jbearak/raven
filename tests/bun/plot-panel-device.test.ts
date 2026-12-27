// A session can move to another httpgd device: `dev.off()` and then `hgd()`, or
// an R restarted in the same terminal. The new device has its own port and
// token, and numbers its plots from 0 again. The panel used to keep the first
// device's address for good, so the new plots could not load.

import { afterEach, beforeEach, describe, expect, mock, test } from 'bun:test';
import { RSessionServer } from '../../editors/vscode/src/r-session-server';

type Message = { type: string; payload: { activeSession: { httpgdBaseUrl: string; httpgdToken: string; upid: number } | null; sessionEnded: boolean } };

class FakePanel {
    pages: string[] = [];
    posted: Message[] = [];
    receive: (m: unknown) => void = () => {};
    closed: () => void = () => {};
    webview = ((panel: FakePanel) => ({
        cspSource: 'vscode-webview://x',
        asWebviewUri: (uri: unknown) => uri,
        onDidReceiveMessage: (cb: (m: unknown) => void) => { panel.receive = cb; },
        postMessage: (m: Message) => { panel.posted.push(m); return Promise.resolve(true); },
        set html(value: string) { panel.pages.push(value); },
    }))(this);
    onDidDispose(cb: () => void) { this.closed = cb; }
    dispose() { this.closed(); }
}

let panels: FakePanel[];
/** Stands in for `asExternalUri`: gives each port a tunnel of its own, as Codespaces does. */
let map_address: (url: string) => Promise<string>;

mock.module('vscode', () => ({
    window: { createWebviewPanel: () => { panels.push(new FakePanel()); return panels[panels.length - 1]; } },
    workspace: { getConfiguration: () => ({ get: (_key: string, fallback?: unknown) => fallback }) },
    env: { asExternalUri: async (url: string) => { const mapped = await map_address(url); return { toString: () => mapped }; } },
    Uri: { parse: (url: string) => url, joinPath: (_base: unknown, ...parts: string[]) => parts.join('/') },
    ViewColumn: { Active: -1, Beside: -2 },
}));

const { PlotViewerPanel } = await import('../../editors/vscode/src/plot/plot-viewer-panel');

describe('plot panel when the session moves to another httpgd device', () => {
    let server: RSessionServer;
    let panel: InstanceType<typeof PlotViewerPanel>;

    const post = async (path: string, body: object) => {
        const r = await fetch(`http://127.0.0.1:${server.port}${path}`, {
            method: 'POST',
            headers: { 'x-raven-session-token': server.token },
            body: JSON.stringify({ sessionId: 's', ...body }),
        });
        expect(r.status).toBe(200);
    };
    const open_device = (httpgdPort: number) =>
        post('/session-ready', { httpgdHost: '127.0.0.1', httpgdPort, httpgdToken: `token-${httpgdPort}` });
    const plot = async (upid: number) => {
        await post('/plot-available', { hsize: 1, upid });
        await Bun.sleep(5);
    };
    const last_session = () => panels[0].posted.at(-1)?.payload.activeSession;

    beforeEach(async () => {
        panels = [];
        map_address = async url => url.replace(/^http:\/\/127\.0\.0\.1:(\d+)$/, 'https://tunnel-$1.example/');
        server = new RSessionServer();
        await server.start();
        panel = new PlotViewerPanel({ extensionUri: '' } as never, server, 's', 1, { onDisposed: () => {} });
        server.onEvent(e => { if (e.type === 'plot-available') panel.notifyPlotAvailable(); });
    });
    afterEach(() => server.stop());

    test('the first plot of the new device reloads the same panel, for the new address', async () => {
        await open_device(1111);
        await plot(1);
        await plot(2);
        expect(panels).toHaveLength(1);
        expect(panels[0].pages).toHaveLength(1);

        await open_device(2222);
        panel.postStateUpdate(); // the theme was toggled before the first plot
        expect(last_session()).toMatchObject({ httpgdBaseUrl: 'https://tunnel-1111.example', httpgdToken: 'token-1111' });
        expect(panels[0].pages).toHaveLength(1);

        await plot(1);
        expect(panels).toHaveLength(1);
        expect(panels[0].pages).toHaveLength(2);
        // The page may only connect where its policy says.
        expect(panels[0].pages[1]).toContain('https://tunnel-2222.example wss://tunnel-2222.example');
        panels[0].receive({ type: 'webview-ready', payload: {} });
        expect(last_session()).toMatchObject({
            httpgdBaseUrl: 'https://tunnel-2222.example', httpgdToken: 'token-2222', upid: 1,
        });
    });

    test('a device that replaces another while its address is looked up wins', async () => {
        const answer: Record<string, () => void> = {};
        map_address = url => new Promise(resolve => { answer[url] = () => resolve(url); });
        await open_device(1111);
        await plot(1);
        await open_device(2222);
        await plot(1);
        answer['http://127.0.0.1:1111']();
        await Bun.sleep(5);
        answer['http://127.0.0.1:2222']();
        await Bun.sleep(5);
        expect(panels).toHaveLength(1);
        expect(last_session()).toMatchObject({ httpgdBaseUrl: 'http://127.0.0.1:2222', httpgdToken: 'token-2222' });
    });

    test('a panel closed while the address is looked up stays closed', async () => {
        await open_device(1111);
        await plot(1);
        let answer = () => {};
        map_address = url => new Promise(resolve => { answer = () => resolve(url); });
        await open_device(2222);
        await plot(1);
        panels[0].dispose();
        answer();
        await Bun.sleep(5);
        expect(panels).toHaveLength(1);
    });

    test('the end of the R session shows, even before the new device has a plot', async () => {
        await open_device(1111);
        await plot(1);
        await open_device(2222);
        server.markSessionEnded('s');
        panel.notifySessionEnded();
        expect(panels[0].posted.at(-1)?.payload.sessionEnded).toBe(true);
    });
});
