import { describe, expect, test } from 'bun:test';
import { BurstThrottle } from '../../editors/vscode/src/burst-throttle';

const sleep = (ms: number) => new Promise((r) => setTimeout(r, ms));

/** Wait for `done`, with a generous limit so a loaded machine doesn't fail the test. */
async function until(done: () => boolean): Promise<void> {
    const limit = performance.now() + 5000;
    while (!done()) {
        if (performance.now() > limit) throw new Error('timed out');
        await sleep(5);
    }
}

describe('BurstThrottle', () => {
    test('a lone request runs at once, and only once', async () => {
        let runs = 0;
        const throttle = new BurstThrottle(() => runs++, 20);
        throttle.request();
        expect(runs).toBe(1);
        await sleep(80);
        expect(runs).toBe(1);
    });

    test('a burst runs first and last, and the last run sees the final state', async () => {
        let state = 0;
        const seen: number[] = [];
        const throttle = new BurstThrottle(() => seen.push(state), 60);
        for (state = 1; state < 200; state++) throttle.request();
        await until(() => seen.length === 2);
        await sleep(150);
        expect(seen).toEqual([1, 200]);
    });

    test('requests that never pause still run, at most once per interval', async () => {
        const runs: number[] = [];
        const throttle = new BurstThrottle(() => runs.push(performance.now()), 40);
        while (runs.length < 4) {
            throttle.request();
            await sleep(2);
        }
        throttle.dispose();
        for (let i = 1; i < runs.length; i++) {
            // Timers may fire a millisecond early.
            expect(runs[i] - runs[i - 1]).toBeGreaterThanOrEqual(38);
        }
    });

    test('the interval counts from the end of a slow run', async () => {
        const starts: number[] = [];
        const ends: number[] = [];
        const throttle = new BurstThrottle(() => {
            starts.push(performance.now());
            while (performance.now() - starts.at(-1)! < 50);
            ends.push(performance.now());
        }, 40);
        throttle.request();
        throttle.request();
        await until(() => ends.length === 2);
        expect(starts[1] - ends[0]).toBeGreaterThanOrEqual(38);
    });

    test('run_now replaces a waiting run', async () => {
        let runs = 0;
        const throttle = new BurstThrottle(() => runs++, 30);
        throttle.request();
        throttle.request();
        throttle.run_now();
        expect(runs).toBe(2);
        await sleep(100);
        expect(runs).toBe(2);
    });

    test('flush runs only when a run is waiting', async () => {
        let runs = 0;
        const throttle = new BurstThrottle(() => runs++, 30);
        throttle.flush();
        expect(runs).toBe(0);
        throttle.request();
        throttle.flush();
        expect(runs).toBe(1);
        throttle.request();
        throttle.flush();
        expect(runs).toBe(2);
        await sleep(100);
        expect(runs).toBe(2);
    });

    test('a run that throws does not stop later ones', async () => {
        let runs = 0;
        const throttle = new BurstThrottle(() => {
            if (runs++ === 0) throw new Error('first');
        }, 20);
        expect(() => throttle.request()).toThrow('first');
        throttle.request();
        await until(() => runs === 2);
    });

    test('dispose drops the waiting run and every later one', async () => {
        let runs = 0;
        const throttle = new BurstThrottle(() => runs++, 20);
        throttle.request();
        throttle.request();
        throttle.dispose();
        throttle.request();
        throttle.run_now();
        throttle.flush();
        await sleep(80);
        expect(runs).toBe(1);
    });
});
