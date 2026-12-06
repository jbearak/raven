/**
 * FilterStateStore — persistence parity with SortStateStore.
 */
import { describe, test, expect } from 'bun:test';
import { FilterStateStore, nullBoundsToNaN } from '../../editors/vscode/src/data-viewer/filter-state';
import { summarizePredicate } from '../../editors/vscode/src/data-viewer/webview/predicate-summary';
import type { FilterState } from '../../editors/vscode/src/data-viewer/messages';

class MemKV {
    private m = new Map<string, unknown>();
    get<T>(k: string, d?: T): T | undefined {
        return (this.m.get(k) as T | undefined) ?? d;
    }
    update(k: string, v: unknown): Promise<void> {
        if (v === undefined) this.m.delete(k);
        else this.m.set(k, v);
        return Promise.resolve();
    }
    keys(): string[] { return [...this.m.keys()]; }
}

const STATE_A: FilterState = {
    entries: [{
        id: 'a',
        columnIndex: 0,
        predicate: { kind: 'numCompare', op: '>', value: 10 },
        enabled: true,
        includeMissing: false,
    }],
    labelsOnWhenFiltered: true,
};
const STATE_B: FilterState = {
    entries: [{
        id: 'b',
        columnIndex: 1,
        predicate: { kind: 'isEmpty' },
        enabled: false,
        includeMissing: false,
    }],
    labelsOnWhenFiltered: false,
};

describe('FilterStateStore', () => {
    test('save then load returns the stored state', async () => {
        const kv = new MemKV();
        const store = new FilterStateStore(kv as any, 10);
        await store.save('mtcars', 'abc', STATE_A);
        expect(await store.load('mtcars', 'abc')).toEqual(STATE_A);
    });
    test('load returns undefined when nothing saved', async () => {
        const store = new FilterStateStore(new MemKV() as any, 10);
        expect(await store.load('mtcars', 'abc')).toBeUndefined();
    });
    test('LRU eviction at cap', async () => {
        const kv = new MemKV();
        const store = new FilterStateStore(kv as any, 2);
        await store.save('a', 'h', STATE_A);
        await store.save('b', 'h', STATE_B);
        await store.save('c', 'h', STATE_A);
        expect(await store.load('a', 'h')).toBeUndefined();
        expect(await store.load('b', 'h')).toEqual(STATE_B);
        expect(await store.load('c', 'h')).toEqual(STATE_A);
    });
    test('clear removes the entry and its order slot', async () => {
        const kv = new MemKV();
        const store = new FilterStateStore(kv as any, 10);
        await store.save('a', 'h', STATE_A);
        await store.clear('a', 'h');
        expect(await store.load('a', 'h')).toBeUndefined();
    });
    test('different panel names with same hash do not collide', async () => {
        const store = new FilterStateStore(new MemKV() as any, 10);
        await store.save('a', 'h', STATE_A);
        await store.save('b', 'h', STATE_B);
        expect(await store.load('a', 'h')).toEqual(STATE_A);
        expect(await store.load('b', 'h')).toEqual(STATE_B);
    });
});

describe('null numeric bounds', () => {
    const COL = { name: 'y', arrowType: 'Float64', isInteger: false, dictionaryShipped: false };
    // A histogram brush with a non-finite upper edge saved without its
    // sentinel: JSON wrote it as null.
    const brush = { kind: 'numBetween', lo: 1, hi: null, inclusive: true, upperInclusive: false } as any;

    test('nullBoundsToNaN replaces only null numeric bounds', () => {
        const entries = [
            { id: 'a', columnIndex: 1, predicate: brush, enabled: false, includeMissing: false },
            { id: 'b', columnIndex: 1, predicate: { kind: 'numCompare', op: '<', value: null } as any, enabled: true, includeMissing: false },
            STATE_A.entries[0],
        ];
        const out = nullBoundsToNaN(entries);
        expect((out[0].predicate as any).lo).toBe(1);
        expect(Number.isNaN((out[0].predicate as any).hi)).toBe(true);
        expect(Number.isNaN((out[1].predicate as any).value)).toBe(true);
        expect(out[2]).toBe(STATE_A.entries[0]);
    });

    test('a stored null bound loads as NaN and its chip renders', async () => {
        const kv = new MemKV();
        const key = 'raven.dataViewer.filter::p::h';
        kv.update(key, JSON.parse(JSON.stringify({
            entries: [{ id: 'a', columnIndex: 1, predicate: { ...brush, hi: Infinity }, enabled: false, includeMissing: false }],
            labelsOnWhenFiltered: true,
        })));
        expect((kv.get(key) as any).entries[0].predicate.hi).toBeNull();
        expect(() => summarizePredicate(brush, COL)).toThrow();
        const store = new FilterStateStore(kv as any, 10);
        const loaded = await store.load('p', 'h');
        const p = loaded!.entries[0].predicate;
        expect(Number.isNaN((p as any).hi)).toBe(true);
        expect(summarizePredicate(p, COL)).toBe('y ∈ [1, NaN)');
    });
});
