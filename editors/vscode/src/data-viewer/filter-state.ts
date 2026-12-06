/**
 * Persisted filter state for the data viewer. Mirrors {@link ./sort-state.ts}
 * and shares the same `maxStoredLayouts` LRU cap. Layout, toolbar, sort,
 * and filter persistence evict together for a given panel+hash.
 *
 * What's persisted is only the chip descriptors. The host always
 * recomputes the index on restore against the current reader — schema
 * hash equality is not evidence that two datasets share values.
 */

import type { Memento } from './layout-state';
import type { FilterEntry, FilterPredicate, FilterState } from './messages';
import { decodeNonFinite, encodeNonFiniteIfAny } from './wire-format';

const PREFIX = 'raven.dataViewer.filter::';
const ORDER_KEY = 'raven.dataViewer.filterOrder';

export class FilterStateStore {
    constructor(
        private readonly kv: Memento,
        private readonly cap: number,
    ) {}

    private compositeKey(panelName: string, hash: string): string {
        return `${PREFIX}${panelName}::${hash}`;
    }

    async load(panelName: string, hash: string): Promise<FilterState | undefined> {
        // Stored as JSON, so non-finite filter values go through sentinels.
        const state = this.kv.get<FilterState>(this.compositeKey(panelName, hash));
        if (!state) return state;
        const decoded = decodeNonFinite(state);
        return Array.isArray(decoded.entries)
            ? { ...decoded, entries: nullBoundsToNaN(decoded.entries) }
            : decoded;
    }

    async save(panelName: string, hash: string, state: FilterState): Promise<void> {
        const key = this.compositeKey(panelName, hash);
        await this.kv.update(key, encodeNonFiniteIfAny(state));
        const order = (this.kv.get<string[]>(ORDER_KEY) ?? []).filter(k => k !== key);
        order.push(key);
        while (order.length > this.cap) {
            const evict = order.shift()!;
            await this.kv.update(evict, undefined);
        }
        await this.kv.update(ORDER_KEY, order);
    }

    async clear(panelName: string, hash: string): Promise<void> {
        const key = this.compositeKey(panelName, hash);
        await this.kv.update(key, undefined);
        const order = (this.kv.get<string[]>(ORDER_KEY) ?? []).filter(k => k !== key);
        await this.kv.update(ORDER_KEY, order);
    }
}

/**
 * `entries` with every `null` numeric bound replaced by NaN.
 *
 * JSON turns a non-finite number into `null`. The webview and the store
 * send those through sentinels, but a bound written without one (an older
 * build, a hand-edited state) arrives as `null`. The filter engine matches
 * nothing for it either way; the chip formatter calls `toPrecision` on the
 * bound and would throw on `null`. NaN keeps "matches nothing" and renders.
 * Entries without a null bound are returned as they are.
 */
export function nullBoundsToNaN(entries: FilterEntry[]): FilterEntry[] {
    const fix = (x: unknown) => (x === null ? NaN : x);
    return entries.map(e => {
        const p = e.predicate as FilterPredicate & { value?: unknown; lo?: unknown; hi?: unknown };
        if (!p || typeof p !== 'object') return e;
        const numeric = p.kind === 'numCompare' || p.kind === 'numBetween' || p.kind === 'numNotBetween';
        if (!numeric || (p.value !== null && p.lo !== null && p.hi !== null)) return e;
        const predicate = { ...p } as Record<string, unknown>;
        for (const k of ['value', 'lo', 'hi']) {
            if (k in predicate) predicate[k] = fix(predicate[k]);
        }
        return { ...e, predicate: predicate as FilterPredicate };
    });
}
