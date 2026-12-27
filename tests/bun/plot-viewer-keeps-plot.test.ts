// The plot viewer must not blank a plot while httpgd redraws it. httpgd draws
// a new size on R's main thread, so while R is computing that takes as long as
// R does. These tests hold the redraw back and look at the panel meanwhile.
import { afterEach, describe, expect, test } from 'bun:test';
import { mount_plot_viewer } from './_helpers/plot-viewer-app';

type Viewer = Awaited<ReturnType<typeof mount_plot_viewer>>;
let viewer: Viewer;
afterEach(() => viewer?.close());

/** A viewer showing the newest of `ids`, finished, at 800x600. */
async function showing(ids = ['0'], upid = 5): Promise<Viewer> {
    viewer = await mount_plot_viewer();
    viewer.set_list(ids, upid);
    await viewer.host(upid);
    viewer.last().draw(`plot ${ids.at(-1)}`);
    await viewer.settle();
    expect(viewer.shown()).toMatchObject({ plot: `plot ${ids.at(-1)}`, scaled: false, outdated: false, status: null });
    return viewer;
}

describe('while R is busy', () => {
    test('a resized plot stays, scaled and labelled, until its redraw arrives', async () => {
        const v = await showing();
        await v.resize(500, 400);
        expect(v.last()).toMatchObject({ width: 500, height: 400, aborted: false });
        expect(v.shown()).toMatchObject({
            plot: 'plot 0', scaled: true, outdated: false, status: 'Scaled copy, redrawing…', placeholder: null,
        });
        v.last().draw('plot 0, redrawn');
        await v.settle();
        expect(v.shown()).toMatchObject({ plot: 'plot 0, redrawn', scaled: false, outdated: false, status: null });
    });

    test('a plot last seen at another size shows its old copy, and the panel stays on it', async () => {
        const v = await showing(['0', '1']);
        await v.click('Previous plot');
        v.last().draw('plot 0');
        await v.settle();
        await v.click('Next plot');
        await v.resize(500, 400);
        v.last().draw('plot 1');
        await v.settle();

        await v.click('Previous plot');
        expect(v.shown()).toMatchObject({ plot: 'plot 0', scaled: true, counter: '1 / 2' });
        // Redrawing makes httpgd 2 announce a state change, though no plot
        // changed. That used to move the panel to the newest plot.
        await v.httpgd(['0', '1'], 5);
        expect(v.shown().counter).toBe('1 / 2');
        v.last().draw('plot 0, redrawn');
        await v.settle();
        expect(v.shown()).toMatchObject({ plot: 'plot 0, redrawn', scaled: false, counter: '1 / 2' });
    });

    test('several resizes in a row end at the last size', async () => {
        const v = await showing();
        for (const width of [700, 600, 500]) await v.resize(width, 400);
        expect(v.pending().map(p => p.width)).toEqual([800, 500]);
        expect(v.shown()).toMatchObject({ plot: 'plot 0', scaled: true });
        v.last().draw('plot 0, redrawn');
        await v.settle();
        expect(v.shown()).toMatchObject({ plot: 'plot 0, redrawn', scaled: false, status: null });
    });
});

describe('an old copy is never passed off as the current plot', () => {
    test('once upid moves on, the copy is dimmed and labelled at once', async () => {
        const v = await showing();
        await v.host(6); // points()
        expect(v.shown()).toMatchObject({ plot: 'plot 0', outdated: true, status: 'Older copy, updating…' });
        v.last().draw('plot 0 with points');
        await v.settle();
        expect(v.shown()).toMatchObject({ plot: 'plot 0 with points', outdated: false, status: null });
    });

    test('a new plot, a changed plot, and a removed plot still move the panel to the newest', async () => {
        const v = await showing(['0', '1', '2']);
        await v.click('Previous plot');
        await v.httpgd(['0', '1', '2'], 6);
        expect(v.shown().counter).toBe('3 / 3');
        await v.click('Previous plot');
        await v.httpgd(['0', '1', '2', '3'], 7);
        expect(v.shown().counter).toBe('4 / 4');
        await v.httpgd(['0', '1', '2'], 8);
        expect(v.shown()).toMatchObject({ plot: 'plot 2', counter: '3 / 3' });
    });

    test('nothing is left of a cleared history', async () => {
        const v = await showing();
        await v.resize(500, 400);
        await v.httpgd([], 6);
        expect(v.shown()).toMatchObject({ plot: null, status: null });
        await v.httpgd(['1'], 7);
        expect(v.shown()).toMatchObject({ plot: null, placeholder: 'Loading plot…' });
    });

    test.each([
        ['another session', { sessionId: 's2', httpgdToken: 't2' }],
        // A new httpgd device numbers its plots from 0 again.
        ['a new device in the same session', { httpgdBaseUrl: 'http://127.0.0.1:10' }],
    ])('%s does not show the plot that had the same id', async (_name, session) => {
        const v = await showing(['0'], 5);
        await v.host(5, session);
        expect(v.shown()).toMatchObject({ plot: null, counter: '1 / 1', placeholder: 'Loading plot…' });
    });
});

describe('an unfinished copy is always replaced', () => {
    test('a failed redraw is asked for again, and the panel says so', async () => {
        const v = await showing();
        await v.resize(500, 400);
        for (const retry_ms of [500, 1000]) {
            v.last().fail();
            await v.settle(retry_ms);
        }
        expect(v.plots).toHaveLength(4);
        expect(v.shown()).toMatchObject({
            plot: 'plot 0', scaled: true, status: "Scaled copy. Couldn't redraw this plot, retrying…",
        });
        v.last().draw('plot 0, redrawn');
        await v.settle();
        expect(v.shown()).toMatchObject({ plot: 'plot 0, redrawn', scaled: false, status: null });
        await v.settle(5000);
        expect(v.plots).toHaveLength(4);
    });

    test('a plot that never loaded is asked for again too', async () => {
        viewer = await mount_plot_viewer();
        viewer.set_list(['0'], 5);
        await viewer.host(5);
        viewer.last().respond(new Response('', { status: 404 }));
        await viewer.settle(500);
        viewer.last().draw('plot 0');
        await viewer.settle();
        expect(viewer.shown()).toMatchObject({ plot: 'plot 0', status: null });
    });

    test("httpgd 3's answer at the old size does not count as the redraw", async () => {
        const v = await showing();
        await v.resize(500, 400);
        v.last().draw('plot 0', { width: 800, height: 600 });
        await v.settle();
        expect(v.shown()).toMatchObject({ plot: 'plot 0', scaled: true, status: 'Scaled copy, redrawing…' });
        await v.settle(500);
        expect(v.plots).toHaveLength(3);
        v.last().draw('plot 0, redrawn');
        await v.settle();
        expect(v.shown()).toMatchObject({ plot: 'plot 0, redrawn', scaled: false, status: null });
    });
});

describe('R exits while a redraw waits', () => {
    test('the scaled copy stays under the banner, and nothing is asked for again', async () => {
        const v = await showing();
        await v.resize(500, 400);
        v.last().fail();
        await v.host(5, {}, true);
        await v.settle(5000);
        expect(v.plots).toHaveLength(2);
        expect(v.shown()).toMatchObject({
            plot: 'plot 0', scaled: true, status: null, banner: 'R session ended. Showing last plot.',
        });
    });

    test('the banner says when the last change never arrived', async () => {
        const v = await showing();
        await v.host(6);
        await v.host(6, {}, true);
        expect(v.shown()).toMatchObject({
            plot: 'plot 0', outdated: false, status: null,
            banner: 'R session ended before this plot was updated. It may lack the latest changes.',
        });
    });
});
