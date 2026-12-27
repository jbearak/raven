/**
 * When the extension sends indent units and editor activity to the server.
 *
 * Replace All opens and closes one hidden document per file. The indent-unit
 * payload covers every open document, so sending it per event cost the square
 * of the number of files. Merging must not let diagnostics start before the
 * server has a document's unit, though: see `registerEditorStateSync`.
 */
import { beforeEach, describe, expect, mock, test } from 'bun:test';

class Uri {
    constructor(readonly path: string) {}
    get fsPath() { return this.path; }
    toString() { return `file://${this.path}`; }
}
type Doc = { uri: Uri; languageId: string; isUntitled: boolean };
type Editor = { document: Doc };

const listeners = new Map<string, (e: unknown) => void>();
const event = (name: string) => (cb: (e: never) => void) => {
    listeners.set(name, cb as (e: unknown) => void);
    return { dispose: () => { listeners.delete(name); } };
};
const fire = (name: string, e?: unknown) => listeners.get(name)?.(e);

const ui = { visible: [] as Editor[], tabs: [] as Array<{ input: { uri: Uri } }> };
mock.module('vscode', () => ({
    Uri,
    window: {
        get visibleTextEditors() { return ui.visible; },
        tabGroups: {
            get all() { return [{ tabs: ui.tabs }]; },
            onDidChangeTabs: event('tabs'),
        },
        onDidChangeActiveTextEditor: event('active'),
        onDidChangeVisibleTextEditors: event('visible'),
        onDidChangeTextEditorOptions: event('options'),
    },
    workspace: {
        onDidOpenTextDocument: event('open'),
        onDidCloseTextDocument: event('close'),
    },
}));

const { registerEditorStateSync } = await import('../../editors/vscode/src/editor-state-sync');
const { BURST_INTERVAL_MS } = await import('../../editors/vscode/src/burst-throttle');

const doc = (name: string, languageId = 'r'): Doc =>
    ({ uri: new Uri(`/w/${name}`), languageId, isUntitled: false });

let open: Doc[];
/** What the server receives: the documents in each units message, or 'activity'. */
let sent: Array<string[] | 'activity'>;
let context: { subscriptions: Array<{ dispose(): unknown }> };
let throttle: ReturnType<typeof registerEditorStateSync>;

const open_doc = (d: Doc) => { open.push(d); fire('open', d); };
const close_doc = (d: Doc) => { open = open.filter((o) => o !== d); fire('close', d); };
const has_unit = (d: Doc) => sent.findIndex((m) => m !== 'activity' && m.includes(d.uri.path));
const after_interval = () => new Promise((r) => setTimeout(r, BURST_INTERVAL_MS + 150));

beforeEach(() => {
    for (const s of context?.subscriptions ?? []) s.dispose();
    open = [];
    sent = [];
    ui.visible = [];
    ui.tabs = [];
    context = { subscriptions: [] };
    throttle = registerEditorStateSync(
        context as never,
        () => { sent.push(open.map((d) => d.uri.path)); },
        () => { sent.push('activity'); },
    );
});

describe('registerEditorStateSync', () => {
    test('a burst of hidden documents is sent twice, not once per document', async () => {
        const docs = Array.from({ length: 300 }, (_, i) => doc(`f${i}.R`));
        docs.forEach(open_doc);
        await after_interval();
        expect(sent.map((m) => m.length)).toEqual([1, 300]);

        await after_interval();
        sent = [];
        docs.forEach(close_doc);
        await after_interval();
        expect(sent.map((m) => m.length)).toEqual([299, 0]);
    });

    test('a single document is sent as it opens and closes', async () => {
        const d = doc('a.R');
        open_doc(d);
        expect(sent).toEqual([['/w/a.R']]);
        await after_interval();
        close_doc(d);
        expect(sent).toEqual([['/w/a.R'], []]);
    });

    test('a document that already has a tab is sent at once during a burst', () => {
        const restored = doc('restored.R');
        ui.tabs = [{ input: { uri: restored.uri } }];
        open_doc(doc('a.R'));
        open_doc(doc('b.R'));
        open_doc(restored);
        expect(sent).toEqual([['/w/a.R'], ['/w/a.R', '/w/b.R', '/w/restored.R']]);
    });

    test('switching the language of a visible document sends it at once', () => {
        const d = doc('notes.txt', 'r');
        ui.visible = [{ document: d }];
        open.push(d);
        fire('close', d);
        d.languageId = 'rmd';
        const before = sent.length;
        fire('open', d);
        expect(sent.length).toBe(before + 1);
        expect(sent.at(-1)).toEqual(['/w/notes.txt']);
    });

    // A tab or an editor makes a document eligible for diagnostics, so the
    // server must already have its unit when it hears of either.
    for (const [name, show] of [
        ['tabs', (d: Doc) => { ui.tabs = [{ input: { uri: d.uri } }]; }],
        ['active', (d: Doc) => { ui.visible = [{ document: d }]; }],
        ['visible', (d: Doc) => { ui.visible = [{ document: d }]; }],
    ] as const) {
        test(`waiting units are sent before the activity of a '${name}' event`, async () => {
            const d = doc('b.R');
            open_doc(doc('a.R'));
            open_doc(d);
            expect(has_unit(d)).toBe(-1);
            show(d);
            fire(name, name === 'visible' ? ui.visible : undefined);
            expect(has_unit(d)).toBeGreaterThan(-1);
            expect(has_unit(d)).toBeLessThan(sent.indexOf('activity'));
            const count = sent.length;
            await after_interval();
            expect(sent.length).toBe(count);
        });
    }

    test('activity with nothing waiting sends no units', () => {
        fire('active');
        fire('tabs');
        expect(sent).toEqual(['activity', 'activity']);
    });

    test('a visible editor and its options are always sent at once', () => {
        const d = doc('a.R');
        open_doc(d);
        ui.visible = [{ document: d }];
        fire('visible', ui.visible);
        fire('options', { textEditor: { document: d } });
        expect(sent).toEqual([['/w/a.R'], 'activity', ['/w/a.R'], ['/w/a.R']]);
    });

    test('other languages send nothing', () => {
        const d = doc('a.py', 'python');
        open_doc(d);
        ui.visible = [{ document: d }];
        fire('visible', ui.visible);
        fire('options', { textEditor: { document: d } });
        close_doc(d);
        expect(sent).toEqual(['activity']);
    });

    test('a change sent by the caller replaces the waiting send', async () => {
        open_doc(doc('a.R'));
        open_doc(doc('b.R'));
        throttle.run_now();
        expect(sent).toEqual([['/w/a.R'], ['/w/a.R', '/w/b.R']]);
        await after_interval();
        expect(sent.length).toBe(2);
    });

    test('nothing is sent after the extension is deactivated', async () => {
        open_doc(doc('a.R'));
        open_doc(doc('b.R'));
        for (const s of context.subscriptions) s.dispose();
        await after_interval();
        expect(sent).toEqual([['/w/a.R']]);
    });
});
