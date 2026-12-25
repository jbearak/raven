// Filters (filter.ts, filter-scan.ts, filter-text.ts) read a column's typed
// arrays and text bytes. This file holds the plain definition they must
// match: take each cell as apache-arrow's `get` returns it and ask the
// predicate about it. Random data from a seeded generator, awkward values
// and awkward bounds go through both, for every predicate on every column
// type, also where the filter editor offers no such pair.
//
// One round is a few seconds; for a longer run on other data:
//   RAVEN_FILTER_SEED=7 RAVEN_FILTER_ROUNDS=5 bun test ./tests/bun/data-viewer-filter-equivalence.test.ts
import { afterAll, describe, expect, test } from 'bun:test';
import { mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import {
    Binary, DateMillisecond, Decimal, Dictionary, Field, Float16, Float32, Int16, Int32, Int64, Int8, LargeUtf8, List, Null, RecordBatch,
    Schema, Struct, Table, TimeMicrosecond, TimestampMillisecond, TimestampNanosecond, TimestampSecond, Uint32, Uint64, Uint8, Utf8,
    makeData, makeVector, tableToIPC, vectorFromArray,
} from 'apache-arrow';
import { ArrowSliceReader } from '../../editors/vscode/src/data-viewer/arrow-reader';
import type { ColumnSchema, OpenOptions } from '../../editors/vscode/src/data-viewer/arrow-reader';
import { iterateBatches } from '../../editors/vscode/src/data-viewer/batch-iter';
import {
    computeEntryMask, computeFilteredIndices, dateBoundMs, int64Intervals, int64SetKey, numBoundValue,
} from '../../editors/vscode/src/data-viewer/filter';
import type { FilterContext } from '../../editors/vscode/src/data-viewer/filter';
import { isCaseless } from '../../editors/vscode/src/data-viewer/filter-text';
import type { FilterEntry, FilterPredicate } from '../../editors/vscode/src/data-viewer/messages';
import { rng, writeArrowFixture } from './_helpers/arrow-fixture-writer';
import type { ColumnSpec } from './_helpers/arrow-fixture-writer';

const SEED = Number(process.env.RAVEN_FILTER_SEED ?? 1);
const ROUNDS = Number(process.env.RAVEN_FILTER_ROUNDS ?? 1);
const DIR = mkdtempSync(join(tmpdir(), 'raven-dv-filter-eq-'));
afterAll(() => rmSync(DIR, { recursive: true, force: true }));

const CONTEXTS: FilterContext[] = [
    { labelsOn: true, formatOn: true, digits: 3 },
    { labelsOn: false, formatOn: true, digits: 0 },
    { labelsOn: true, formatOn: false, digits: 6 },
    { labelsOn: false, formatOn: false, digits: 3 },
];

// ---------------------------------------------------------------------
// The plain definition
// ---------------------------------------------------------------------

/** One row's value as `get` returns it (null when missing), and a factor's
 *  code. */
type Cell = { v: any; code: number };

/** Every cell, `[column][row]`. */
async function cells(reader: ArrowSliceReader): Promise<Cell[][]> {
    const { columns } = reader.schema;
    const out: Cell[][] = columns.map(() => []);
    for await (const { batch, length } of iterateBatches(reader, columns.map((_, i) => i))) {
        columns.forEach((col, c) => {
            const child = batch.getChildAt(c);
            const data = child.data[0];
            for (let r = 0; r < length; r++) {
                let v = data.getValid(r) && /^(Timestamp|Date64)/.test(col.arrowType)
                    ? instant(data.values[r], col.arrowType) : child.get(r);
                if (v === undefined || (col.arrowType.startsWith('Float') && Number.isNaN(v))) v = null;
                out[c].push({ v, code: col.arrowType.startsWith('Dictionary') ? Number(data.values[r]) : -1 });
            }
        });
    }
    return out;
}

/** What `get` returns for an instant, but where that throws (past 2^53 ms)
 *  the nearest double. */
function instant(raw: bigint, arrowType: string): number {
    if (arrowType.startsWith('Timestamp<SECOND')) return Number(raw) * 1000;
    const per = arrowType.startsWith('Timestamp<MICRO') ? 1000n : arrowType.startsWith('Timestamp<NANO') ? 1_000_000n : 1n;
    return Number(raw / per) + Number(raw % per) / Number(per);
}

/** The rows `predicate` keeps, as a question about one present cell. */
function keeper(p: FilterPredicate, col: ColumnSchema, ctx: FilterContext): (cell: Cell) => boolean {
    const compare = (op: string, y: number) => (x: number): boolean => ({
        '=': x === y, '!=': x !== y, '<': x < y, '<=': x <= y, '>': x > y, '>=': x >= y,
    })[op]!;
    const between = (lo: number, hi: number, loIn: boolean, hiIn: boolean) => (x: number): boolean =>
        (loIn ? x >= lo : x > lo) && (hiIn ? x <= hi : x < hi);
    const outside = (lo: number, hi: number, inclusive: boolean) => (x: number): boolean =>
        (inclusive ? x < lo || x > hi : x <= lo || x >= hi);
    const nothing = (): boolean => false;
    const number = (test: (x: number) => boolean) => ({ v }: Cell): boolean => test(Number(v));
    const int64 = /^U?[Ii]nt64$/.test(col.arrowType);
    switch (p.kind) {
        case 'isEmpty': return nothing;
        case 'isNotEmpty': return () => true;
        case 'bool': return ({ v }) => Boolean(v) === p.value;
        case 'numCompare': case 'numBetween': case 'numNotBetween': {
            if (int64) {
                const parts = int64Intervals(p);
                return ({ v }) => parts.some(({ lo, hi }) => (lo === undefined || v >= lo) && (hi === undefined || v <= hi));
            }
            const [a, b] = p.kind === 'numCompare' ? [numBoundValue(p.value), 0] : [numBoundValue(p.lo), numBoundValue(p.hi)];
            if (a === undefined || b === undefined) return nothing;
            return number(p.kind === 'numCompare' ? compare(p.op, a)
                : p.kind === 'numBetween' ? between(a, b, p.inclusive, p.upperInclusive ?? p.inclusive) : outside(a, b, p.inclusive));
        }
        case 'dateCompare': {
            const bound = dateBoundMs(p.value, col);
            return Number.isFinite(bound) ? number(compare(p.op, bound)) : nothing;
        }
        case 'dateBetween': case 'dateNotBetween': {
            const lo = dateBoundMs(p.lo, col), hi = dateBoundMs(p.hi, col);
            if (!Number.isFinite(lo) || !Number.isFinite(hi)) return nothing;
            return number(p.kind === 'dateBetween' ? between(lo, hi, p.inclusive, p.inclusive) : outside(lo, hi, p.inclusive));
        }
        case 'strRegex': {
            let rx: RegExp;
            try { rx = new RegExp(p.pattern, p.caseSensitive ? '' : 'i'); } catch { return nothing; }
            return ({ v }) => rx.test(String(v));
        }
        case 'strCompare': case 'strContains': case 'strStartsWith': case 'strEndsWith': {
            const fold = (s: string): string => (p.caseSensitive ? s : s.toLowerCase());
            const needle = fold(p.value);
            return ({ v }) => {
                const hay = fold(String(v));
                if (p.kind === 'strCompare') return (hay === needle) === (p.op === '=');
                if (p.kind === 'strContains') return hay.includes(needle) !== p.negate;
                return p.kind === 'strStartsWith' ? hay.startsWith(needle) : hay.endsWith(needle);
            };
        }
        case 'setIn': case 'setNotIn': {
            const list = p.values as unknown[];
            const texts = list.map(String);
            const want = p.kind === 'setIn';
            if (col.arrowType.startsWith('Dictionary')) return ({ v, code }) => texts.includes(ctx.labelsOn ? v : String(code)) === want;
            if (int64) {
                const integers = list
                    .filter(x => (typeof x === 'number' && Number.isInteger(x)) || (typeof x === 'string' && /^\s*-?[0-9]+\s*$/.test(x)))
                    .filter(x => !col.valueLabels || int64SetKey(x) !== undefined)
                    .map(x => BigInt(typeof x === 'string' ? x.trim() : x as number));
                return ({ v }) => integers.includes(v) === want;
            }
            if (col.valueLabels && /^(Int|Uint|Float)/.test(col.arrowType)) {
                const numbers = list.filter(x => typeof x === 'number' || (typeof x === 'string' && x.trim() !== '')).map(Number);
                return ({ v }) => numbers.some(x => x === Number(v)) === want;
            }
            const labels = ctx.labelsOn ? col.valueLabels : undefined;
            return ({ v }) => texts.includes(labels?.[String(v)] ?? String(v)) === want;
        }
    }
}

let asked = 0;
/** Fails naming the filter and the first row that differs. Every other filter
 *  keeps missing rows. Returns how many present ones it kept. */
async function expectSame(reader: ArrowSliceReader, all: Cell[][], columnIndex: number, predicate: FilterPredicate, ctx: FilterContext): Promise<number> {
    const col = reader.schema.columns[columnIndex];
    const keeps = keeper(predicate, col, ctx);
    const entry: FilterEntry = { id: 'x', columnIndex, enabled: true, includeMissing: asked++ % 2 === 0, predicate };
    const onMissing = predicate.kind === 'isEmpty' || (predicate.kind !== 'isNotEmpty' && entry.includeMissing);
    const got = await computeEntryMask(reader, entry, ctx);
    expect(got.length).toBe(all[columnIndex].length);
    let kept = 0;
    all[columnIndex].forEach((cell, r) => {
        const want = (cell.v === null ? onMissing : keeps(cell)) ? 1 : 0;
        if (got[r] !== want) {
            throw new Error(`${JSON.stringify(entry)} ${JSON.stringify(ctx)} on ${col.name} (${col.arrowType}): row ${r}, `
                + `${JSON.stringify(String(cell.v).slice(0, 200))}: mask ${got[r]}, should be ${want}`);
        }
        if (cell.v !== null) kept += want;
    });
    return kept;
}

// ---------------------------------------------------------------------
// Data and predicates
// ---------------------------------------------------------------------

const pick = <T,>(g: () => number, from: readonly T[]): T => from[Math.floor(g() * from.length)];
const whole = (g: () => number, below: number): number => Math.floor(g() * below);

function awkwardNumber(g: () => number): number {
    return pick(g, [
        () => pick(g, [NaN, Infinity, -Infinity, 0, -0, 1, -1, 2, 5, 10, 0.1, 0.1 + 0.2, 1e21, 1e-7, 5e-324, 1.7976931348623157e308]),
        () => pick(g, [2 ** 53, 2 ** 53 - 1, 2 ** 53 + 2, -(2 ** 53), 2147483647, -2147483648, 4294967296]),
        () => whole(g, 12) - 4,
        () => whole(g, 2000) / 8,
        () => (g() - 0.5) * 10 ** (g() * 30 - 12),
    ])();
}

const WORDS = [
    '', 'abc', 'ABC', 'abcabc', 'K9', 'k9', 'k99', '9k', 'straße', 'STRASSE', 'İstanbul', 'istanbul', 'ISTANBUL', 'ıstanbul', '\u212Aelvin', 'kelvin',
    'Kelvin', '27\u212A', '27k', '\u212A', 'K', 'k', 'İ', 'i', 'I', 'xİ', 'xi', 'NA', 'NaN', 'ΑΣ', 'ΑΣΑ', 'ας', 'ασ', 'Σ', 'σ', '你好', '好', '😀 grin', '😁', 'a\tb',
    'a\nb', '\ufeffk9', '\ufeff', 'k\ufeff9', 'é', 'É', 'e\u0301', '\u00c9T\u00c9', '12.3', '12', '1', '-1', '1.0', '  ', 'x'.repeat(1500) + 'k99', 'constructor',
    '__proto__', '\u0000', '\ufffd', 'true', 'Infinity', '9007199254740993',
];

const word = (g: () => number, i: number): string =>
    (g() < 0.7 ? pick(g, WORDS) : g() < 0.5 ? pick(g, WORDS) + (i % 50) : pick(g, ['row ', 'k', 'AB-']) + i);

const US = 1_000_000n;
/** Microseconds since 1970: near the bounds, before 1970, where a double
 *  can't hold the microsecond, and past what `get` or a `Date` holds. */
function awkwardInstant(g: () => number): bigint {
    return pick(g, [
        () => pick(g, [0n, -1n, 1n, -999n, -1000n, -1001n, 999n, 1000n]),
        () => pick(g, [253402300799999999n, 253402300800n * US, -62135596800n * US, 17592186044415999n, 17592186044416001n, -17592186044416001n]),
        () => 9007199254740991n + BigInt(whole(g, 4)),
        () => (g() < 0.5 ? 1n : -1n) * (8640000000000000000n + BigInt(whole(g, 3) - 1)),
        () => (g() < 0.5 ? 1n : -1n) * (9007199254740991000n + BigInt(whole(g, 4000) - 1000)),
        () => pick(g, [9223372036854775807n, -9223372036854775807n, -9223372036854775808n]),
        // Each side of the US clock changes of 2024, and of the bounds below.
        () => BigInt(pick(g, [1710054000, 1730613600, 1704067200, 1704085200]) + whole(g, 5) - 2) * US + BigInt(pick(g, [0, 0, 1, 500000, 999999])),
        () => BigInt(whole(g, 2e9)) * US,
        () => BigInt(Math.floor((g() - 0.5) * 2 ** 53)) * 512n,
    ])();
}

function awkwardDay(g: () => number): number {
    return pick(g, [
        () => pick(g, [0, -1, 2932896, 2932897, -719528, 100000000, 100000001, -100000001, 2147483647, -2147483648]),
        () => 19723 + whole(g, 5) - 2,
        () => whole(g, 40000),
    ])();
}

const LABELS = JSON.stringify({ 0: 'Zero', 1: 'One', 2: 'NA', 3: '2', '-1': 'Refused', '0.5': 'Half é', '1e+21': 'Huge', a: 'Alpha', true: 'yes' });
const ZONES = [undefined, 'America/New_York', 'Asia/Kathmandu', 'Not/AZone'];

/** Every column type R's writer makes, over several batches. */
function writeFrame(path: string, seed: number, nrow: number): void {
    const g = rng(seed);
    const values = <T,>(make: (i: number) => T, missing = 0.08): ((i: number) => T | null) => {
        const v = Array.from({ length: nrow }, (_, i) => (g() < missing ? null : make(i)));
        return i => v[i];
    };
    const code = (): number => pick(g, [0, -0, 1, 2, 3, 7, -1, 0.5, 1e21, NaN, Infinity]);
    const labelled = { 'raven.value_labels': LABELS };
    const integer = (): bigint => pick(g, [
        0n, 1n, 2n, 3n, -1n, 7n, 9007199254740991n, 9007199254740992n, 9007199254740993n, -9007199254740993n, 9223372036854775807n, -9223372036854775807n,
        -9223372036854775808n, BigInt(whole(g, 2000)),
    ]);
    const columns: ColumnSpec[] = [
        { name: 'dbl', kind: 'dbl', gen: values(() => awkwardNumber(g)) },
        { name: 'dbl_full', kind: 'dbl', gen: values(() => whole(g, 20) / 2, 0), fieldMd: { 'raven.format': 'DOLLAR8.2' } },
        { name: 'dbl_lbl', kind: 'dbl', gen: values(code), fieldMd: labelled },
        { name: 'int', kind: 'int', gen: values(() => pick(g, [0, -1, 1, 5, 10, 2147483647, -2147483647, whole(g, 100)])) },
        { name: 'int_lbl', kind: 'int', gen: values(() => whole(g, 6) - 1), fieldMd: labelled },
        { name: 'i64', kind: 'i64', gen: values(integer) },
        { name: 'i64_lbl', kind: 'i64', gen: values(integer), fieldMd: labelled },
        { name: 'lgl', kind: 'lgl', gen: values(() => g() < 0.5) },
        { name: 'lgl_lbl', kind: 'lgl', gen: values(() => g() < 0.5, 0), fieldMd: labelled },
        { name: 'fct', kind: 'fct', levels: ['K9', 'NA', 'é', '12', '', 'İ', '\u212A', '1'], gen: values(() => whole(g, 8)) },
        { name: 'ord', kind: 'fct', ordered: true, levels: Array.from({ length: 300 }, (_, i) => `Level ${i}`), gen: values(() => whole(g, 300)) },
        { name: 'date', kind: 'date', gen: values(() => awkwardDay(g)) },
        { name: 'date_lbl', kind: 'date', gen: values(() => awkwardDay(g)), fieldMd: labelled },
        ...ZONES.map((tz): ColumnSpec => ({ name: `dttm ${tz}`, kind: 'dttm', tz, gen: values(() => awkwardInstant(g)) })),
        { name: 'chr', kind: 'chr', gen: values(i => word(g, i)) },
        { name: 'chr_ascii', kind: 'chr', gen: values(i => `${pick(g, ['ab', 'aab', 'aaa', 'b', '', 'K9', 'I'])}${g() < 0.3 ? i % 99 : ''}`) },
        { name: 'chr_full', kind: 'chr', gen: values(() => pick(g, ['id-1', 'ID-12', 'x', '1', 'true']), 0) },
        { name: 'chr_lbl', kind: 'chr', gen: values(() => pick(g, ['a', 'b', '1', 'K9', 'constructor'])), fieldMd: labelled },
    ];
    writeArrowFixture(path, { nrow, columns, chunkRows: 700 });
}

const DATES = [
    '1970-01-01', '2024-01-01', '2024-01-01T00:00', '2024-01-01T00:00:00Z', '2024-01-01T00:00:00.500', '2024-03-10T02:30', '2024-11-03T01:00', '9999-12-31',
    '9999-12-31T23:59:59.999Z', '10000-01-01', '0001-01-01', '-000001-01-01T00:00:00Z', '+275760-09-13T00:00:00Z', '-271821-04-20T00:00:00Z', '+275760-09-14', 'bad', '',
    '2527-06-23T06:20:44.416Z',
];
const OPS = ['=', '!=', '<', '<=', '>', '>='] as const;

/** Every predicate kind, with bounds from the column where that makes sense. */
function predicates(g: () => number, column: Cell[]): FilterPredicate[] {
    const present = column.filter(c => c.v !== null);
    const sample = (): any => (present.length ? pick(g, present).v : 1);
    const number = (): number => (g() < 0.5 && typeof sample() === 'number' ? sample() : awkwardNumber(g));
    const bound = (): any => {
        const x = sample();
        if (g() < 0.15) return pick(g, [null, '', 'x', '1e3', '9007199254740992.5', '-0', '1e400']);
        if (typeof x === 'bigint' && g() < 0.8) return pick(g, [String(x), Number(x), `${x}.5`]);
        return number();
    };
    const text = (): string => {
        const s = String(sample());
        const from = g() < 0.4 ? 0 : whole(g, s.length);
        const part = g() < 0.4 ? s : s.slice(from, g() < 0.3 ? undefined : from + 1 + whole(g, 4));
        const t = g() < 0.6 ? part : pick(g, WORDS);
        return g() < 0.3 ? t.toUpperCase() : g() < 0.3 ? t.toLowerCase() : t;
    };
    const date = (): string => {
        const x = sample();
        const own = typeof x === 'number' && Math.abs(x) < 8.64e15 && g() < 0.4;
        return own ? new Date(x).toISOString().slice(0, pick(g, [10, 16, 19, 23, 24])) : pick(g, DATES);
    };
    const entry = (): any => pick(g, [
        sample, () => String(sample()), () => String(sample()), () => pick(g, present.length ? present : [{ code: 0 }]).code, () => String(whole(g, 8)),
        text, number, () => pick(g, ['Zero', 'One', 'Alpha', 'yes', 'Refused', '1.0', '1e3', '-0', '007', ' 7 ', '', null, '\ud83d']),
    ])();
    // A bigint never comes over the wire: it is decimal text there.
    const list = (n: number): any[] => Array.from({ length: n }, () => { const x = entry(); return typeof x === 'bigint' ? String(x) : x; });
    const twice = <T,>(make: () => T): T[] => [make(), make()];
    return [
        { kind: 'isEmpty' }, { kind: 'isNotEmpty' }, { kind: 'bool', value: true }, { kind: 'bool', value: false },
        ...OPS.flatMap(op => twice((): FilterPredicate => ({ kind: 'numCompare', op, value: bound() }))),
        ...OPS.flatMap(op => twice((): FilterPredicate => ({ kind: 'dateCompare', op, value: date() }))),
        ...[true, false].flatMap((inclusive): FilterPredicate[] => [
            { kind: 'numBetween', lo: bound(), hi: bound(), inclusive }, { kind: 'numBetween', lo: -1, hi: 10, inclusive },
            { kind: 'numBetween', lo: 0, hi: 5, inclusive, upperInclusive: !inclusive },
            { kind: 'numNotBetween', lo: bound(), hi: bound(), inclusive }, { kind: 'numNotBetween', lo: 10, hi: -1, inclusive },
            { kind: 'dateBetween', lo: date(), hi: date(), inclusive }, { kind: 'dateBetween', lo: '1980-01-01', hi: '2024-01-01T00:00', inclusive },
            { kind: 'dateNotBetween', lo: date(), hi: date(), inclusive },
        ]),
        ...[true, false].flatMap(caseSensitive => [0, 1, 2].flatMap((): FilterPredicate[] => [
            { kind: 'strContains', value: text(), caseSensitive, negate: false }, { kind: 'strContains', value: text(), caseSensitive, negate: true },
            { kind: 'strStartsWith', value: text(), caseSensitive }, { kind: 'strEndsWith', value: text(), caseSensitive },
            { kind: 'strCompare', op: '=', value: text(), caseSensitive }, { kind: 'strCompare', op: '!=', value: text(), caseSensitive },
            { kind: 'strRegex', pattern: pick(g, ['^k', '9$', '[a-c]+\\d', '^$', '.', '(', 'İ', '\\u212a', 'é|σ']), caseSensitive },
        ])),
        ...(['setIn', 'setNotIn'] as const).flatMap(kind => [0, 1, 3, 12, 40].map((n): FilterPredicate => ({ kind, values: list(n) }))),
    ];
}

const textPredicates = (value: string): FilterPredicate[] => [true, false].flatMap((caseSensitive): FilterPredicate[] => [
    { kind: 'strContains', value, caseSensitive, negate: false }, { kind: 'strContains', value, caseSensitive, negate: true },
    { kind: 'strStartsWith', value, caseSensitive }, { kind: 'strEndsWith', value, caseSensitive },
    { kind: 'strCompare', op: '=', value, caseSensitive }, { kind: 'strCompare', op: '!=', value, caseSensitive },
]);

/** A file with one text column holding these bytes, also where missing. */
function writeBytes(path: string, bytes: Buffer[], isMissing: () => boolean): void {
    const n = bytes.length;
    const valueOffsets = new Int32Array(n + 1);
    const nullBitmap = new Uint8Array((n + 7) >> 3);
    let nullCount = 0;
    bytes.forEach((b, i) => {
        valueOffsets[i + 1] = valueOffsets[i] + b.length;
        if (isMissing()) nullCount++;
        else nullBitmap[i >> 3] |= 1 << (i & 7);
    });
    const text = makeData({ type: new Utf8(), length: n, nullCount, nullBitmap, valueOffsets, data: Buffer.concat(bytes) });
    const schema = new Schema([new Field('text', new Utf8(), true)]);
    const batch = new RecordBatch(schema, makeData({ type: new Struct(schema.fields), length: n, children: [text] }));
    writeFileSync(path, tableToIPC(new Table([batch]), 'file'));
}

async function open<T>(path: string, use: (reader: ArrowSliceReader) => Promise<T>, options?: OpenOptions): Promise<T> {
    const reader = await ArrowSliceReader.open(path, options);
    try {
        return await use(reader);
    } finally {
        await reader.close();
    }
}

// ---------------------------------------------------------------------

describe('filters answer as reading each cell would', () => {
    for (let round = 0; round < ROUNDS; round++) {
        const seed = SEED + round;
        test(`on every column type R writes, seed ${seed}`, async () => {
            const path = join(DIR, `frame-${seed}.arrow`);
            writeFrame(path, seed, 1600);
            for (const [k, ctx] of CONTEXTS.entries()) {
                await open(path, async reader => {
                    const g = rng(seed * 100 + k);
                    const all = await cells(reader);
                    for (const c of all.keys()) {
                        let some = 0;
                        const filters = predicates(g, all[c]);
                        for (const p of filters) {
                            const kept = await expectSame(reader, all, c, p, ctx);
                            if (kept > 0 && kept < all[c].length) some++;
                        }
                        // Enough of them must split the column for this to mean something.
                        expect(some).toBeGreaterThan(filters.length / 8);
                    }
                }, { dictionaryThreshold: k % 2 ? 100 : undefined });
            }
        }, 60_000);
    }

    test('on column types and layouts R never writes', async () => {
        const n = 900;
        const g = rng(SEED);
        const maybe = <T,>(make: (i: number) => T): (T | null)[] => Array.from({ length: n }, (_, i) => (g() < 0.1 ? null : make(i)));
        const small = maybe(() => whole(g, 40) - 10);
        const big = maybe(() => pick(g, [0n, 1n, 5n, 9007199254740993n, 18446744073709551615n, 9223372036854775808n]));
        const words = maybe(i => word(g, i));
        const raw = (type: any, make: () => bigint) => {
            const values = BigInt64Array.from({ length: n }, make);
            const nullBitmap = Uint8Array.from({ length: (n + 7) >> 3 }, () => whole(g, 256));
            return makeVector(makeData({ type, length: n, nullCount: -1, nullBitmap, data: values } as any));
        };
        const extreme = [2n ** 53n, 2n ** 53n + 1n, -(2n ** 60n), 2n ** 63n - 1n, -(2n ** 63n)];
        const ms = (): bigint => (g() < 0.2 ? pick(g, extreme) : BigInt(Math.floor((g() - 0.3) * 4e12)));
        const flat = {
            f16: vectorFromArray(small.map(x => (x === 3 ? NaN : x)), new Float16()),
            f32: vectorFromArray(small.map(x => (x === 3 ? NaN : x === null ? null : Math.fround(x / 7))), new Float32()),
            i8: vectorFromArray(small, new Int8()),
            i16: vectorFromArray(small, new Int16()),
            u8: vectorFromArray(small.map(x => x && Math.abs(x)), new Uint8()),
            u32: vectorFromArray(small.map(x => x && Math.abs(x) * 1e8), new Uint32()),
            u64: vectorFromArray(big, new Uint64()),
            large: vectorFromArray(words, new LargeUtf8()),
            text: vectorFromArray(words, new Utf8()),
            date64: raw(new DateMillisecond(), ms),
            seconds: raw(new TimestampSecond('UTC'), () => (g() < 0.2 ? pick(g, extreme) : ms() / 1000n)),
            millis: raw(new TimestampMillisecond('America/New_York'), ms),
            nanos: raw(new TimestampNanosecond(), () => pick(g, [ms() % 2n ** 40n, 9223372036854775807n, -1n, 1704067200000000001n, BigInt(whole(g, 2e9)) * 1_000_000_000n])),
            time: raw(new TimeMicrosecond(), () => BigInt(whole(g, 86_400)) * US),
            nothing: vectorFromArray(words.map(() => null), new Null()),
            level_null: vectorFromArray(words, new Dictionary(new Utf8(), new Int16(), 1)),
            int_levels: vectorFromArray(big.map(x => x && x % 1000n), new Dictionary(new Int64(), new Int8(), 2)),
            bytes: vectorFromArray(words.map(w => w && Buffer.from(w)), new Binary()),
        };
        // A level that is itself null: `factor(x, exclude = NULL)`.
        const codes = Int8Array.from({ length: n }, () => whole(g, 3));
        flat.level_null = makeVector(makeData({
            type: new Dictionary(new Utf8(), new Int8(), 1), length: n, nullCount: 0, data: codes, dictionary: vectorFromArray(['a', null, 'k9'], new Utf8()),
        } as any)) as any;
        // A nested column makes the reader decode whole batches.
        const nested = {
            ...flat,
            list: vectorFromArray(small.map(x => (x === null ? null : [x, 7])), new List(new Field('item', new Int32()))),
            decimal: vectorFromArray(small.map(x => (x === null ? null : Uint32Array.from([Math.abs(x) * 10, 0, 0, 0]))) as any, new Decimal(1, 12, 128)),
        };
        for (const [name, columns] of Object.entries({ flat, nested })) {
            const path = join(DIR, `${name}.arrow`);
            writeFileSync(path, tableToIPC(new Table(columns as any), 'file'));
            await open(path, async reader => {
                expect(reader.projectable).toBe(name === 'flat');
                const all = await cells(reader);
                for (const ctx of CONTEXTS.slice(0, 2)) {
                    for (const c of all.keys()) for (const p of predicates(g, all[c])) await expectSame(reader, all, c, p, ctx);
                }
            });
        }
    }, 60_000);

    test('on text with invalid UTF-8, bytes under a missing value, and matches across rows', async () => {
        const utf8 = (s: string) => Buffer.from(s, 'utf8');
        const pieces = [
            utf8('k9'), utf8('k'), utf8('9'), utf8('9'), utf8(''), utf8('a'), utf8('é'), utf8('K\u212A'), utf8('İ9'), utf8('\ufeffk9'), utf8('\ufeff'),
            utf8('\ufeff\ufeff9'), utf8('ΑΣ'), utf8('Α'), utf8('aK'), utf8('9\u212A'), utf8('kİ'), utf8('kİk'), utf8('\uff21'),
            // A cut `é`, its second byte alone, a cut Kelvin sign and its last
            // bytes, a surrogate, an overlong `k`, a cut byte order mark.
            Buffer.from([0x6b, 0xc3]), Buffer.from([0xa9, 0x39]), Buffer.from([0xe2, 0x84]), Buffer.from([0xaa, 0x6b]), Buffer.from([0x84, 0xaa]),
            Buffer.from([0xed, 0xa0, 0x80]), Buffer.from([0xc1, 0xab]), Buffer.from([0xff, 0x39]), Buffer.from([0xef, 0xbb]), Buffer.from([0xc4]),
        ];
        const g = rng(SEED);
        const n = 1500;
        const path = join(DIR, 'bytes.arrow');
        writeBytes(path, Array.from({ length: n }, () => pick(g, pieces)), () => g() < 0.2);
        await open(path, async reader => {
            const all = await cells(reader);
            const needles = [
                ...new Set(pieces.map(b => new TextDecoder().decode(b))), 'K', 'K9', 'kk', '9k', 'k\u212A', 'aa', 'éa', 'i', 'i\u0307', '\u0307', '\ufffd', '\ufffd9', 'k\ufffd',
                '\ufeff', '\ufeffk', 'σ', 'α', 'ας', 'ασ', '\ud83d', 'ａ', 'Ａ', 'É',
            ];
            for (const p of needles.flatMap(textPredicates)) await expectSame(reader, all, 0, p, CONTEXTS[0]);
            for (const size of [1, 2, 5, 25]) {
                for (let i = 0; i < 20; i++) {
                    const values = Array.from({ length: size }, () => (g() < 0.8 ? pick(g, needles) : `no such ${whole(g, 100)}`));
                    await expectSame(reader, all, 0, { kind: g() < 0.5 ? 'setIn' : 'setNotIn', values }, CONTEXTS[0]);
                }
            }
        });
    });

    test('on text whose neighbours would change how it reads', async () => {
        // Alone in their block, so no other row holds what they hold.
        const pairs: [Buffer, Buffer][] = [
            // A final sigma, but not once a letter follows it.
            [Buffer.from('ΑΣ'), Buffer.from('Β')], [Buffer.from('Α'), Buffer.from('Σ')],
            // Halves of an `é`: two invalid bytes, or one character.
            [Buffer.from([0xc3]), Buffer.from([0xa9])], [Buffer.from('\ufeff'), Buffer.from('é')],
        ];
        for (const [k, pair] of pairs.entries()) {
            const path = join(DIR, `pair-${k}.arrow`);
            writeBytes(path, pair, () => false);
            await open(path, async reader => {
                const all = await cells(reader);
                for (const p of ['ας', 'ασ', 'ς', 'σ', 'σβ', 'é', '\ufffd', '\ufeff', '\ufeffé'].flatMap(textPredicates)) {
                    await expectSame(reader, all, 0, p, CONTEXTS[0]);
                }
            });
        }
    });

    test('at a text block\'s edge, and in texts longer than a block', async () => {
        const long = 80 * 1024;
        const at = (i: number): string => (i % 97 === 5 ? 'Needle' : i % 97 === 6 ? 'nee' : i % 97 === 7 ? 'dle' : i % 97 === 8 ? ''
            : i === 2100 ? `${'y'.repeat(long)}Needle` : i === 2101 ? `Needle${'y'.repeat(long)}` : i > 2101 && i < 2110 ? 'y'.repeat(long / 4)
                : i > 6000 ? `é${'n'.repeat(i % 40)}` : 'n'.repeat(i % 40));
        const path = join(DIR, 'long.arrow');
        writeArrowFixture(path, { nrow: 9000, chunkRows: 9000, columns: [{ name: 's', kind: 'chr', gen: at }] });
        await open(path, async reader => {
            const all = await cells(reader);
            for (const value of ['needle', 'needley', 'yneedle', 'dle', 'nn', 'yy', 'yn', 'én', 'nnnnnnnnnn', '', 'ny']) {
                for (const caseSensitive of [true, false]) {
                    for (const kind of ['strContains', 'strStartsWith', 'strEndsWith'] as const) {
                        await expectSame(reader, all, 0, { kind, value, caseSensitive, negate: false } as FilterPredicate, CONTEXTS[0]);
                    }
                    await expectSame(reader, all, 0, { kind: 'strRegex', pattern: `${value}$`, caseSensitive }, CONTEXTS[0]);
                }
            }
            const values = Array.from({ length: 30 }, (_, i) => 'n'.repeat(i));
            await expectSame(reader, all, 0, { kind: 'setIn', values }, CONTEXTS[0]);
        });
    });

    test('and several filters together keep the rows each one keeps', async () => {
        const path = join(DIR, 'together.arrow');
        writeFrame(path, SEED + 500, 900);
        await open(path, async reader => {
            const g = rng(SEED + 1);
            const all = await cells(reader);
            for (let i = 0; i < 60; i++) {
                const entries = Array.from({ length: 1 + whole(g, 3) }, (_, k): FilterEntry => {
                    const columnIndex = whole(g, all.length);
                    return { id: String(k), columnIndex, enabled: g() < 0.9, includeMissing: g() < 0.5, predicate: pick(g, predicates(g, all[columnIndex])) };
                });
                const active = entries.filter(e => e.enabled)
                    .map(e => ({ ...e, keeps: keeper(e.predicate, reader.schema.columns[e.columnIndex], CONTEXTS[0]) }));
                const want = all[0].map((_, r) => r).filter(r => active.every(({ columnIndex: c, predicate: p, includeMissing, keeps }) =>
                    (all[c][r].v === null ? p.kind === 'isEmpty' || (p.kind !== 'isNotEmpty' && includeMissing) : keeps(all[c][r]))));
                const got = await computeFilteredIndices(reader, { entries, labelsOnWhenFiltered: true }, CONTEXTS[0]);
                expect(got && Array.from(got)).toEqual(active.length ? want : undefined);
            }
        });
    });
});

test('text without case is what no other character lower-cases to', () => {
    // What lets a digit or a Chinese character be compared as it is while
    // ignoring case.
    const wrong: string[] = [];
    for (let code = 0; code <= 0x10ffff; code++) {
        if (code >= 0xd800 && code <= 0xdfff) continue;
        const char = String.fromCodePoint(code);
        const lower = char.toLowerCase();
        if (lower !== char && [...lower].some(isCaseless)) wrong.push(char);
        if (char.toUpperCase() !== char && isCaseless(char)) wrong.push(char);
    }
    expect(wrong).toEqual([]);
    expect(['12.3', '你好', 'مرحبا', 'é', 'K', 'ß', 'σ', '\u0307'].map(isCaseless)).toEqual([true, true, true, false, false, false, false, false]);
});

test('a date-time column holding an extreme instant can be filtered', async () => {
    // Past 2^53 ms (the year 287396) apache-arrow's `get` throws, and with it
    // every filter on the column did.
    const at = [-(2n ** 63n), -9007199254740993000n, -1n, 0n, 1_704_067_200n * US, 9007199254740993000n, 2n ** 63n - 1n, null];
    const path = join(DIR, 'extreme.arrow');
    writeArrowFixture(path, { nrow: at.length, columns: [{ name: 't', kind: 'dttm', gen: i => at[i] }] });
    await open(path, async reader => {
        const rows = async (predicate: FilterPredicate, includeMissing = false): Promise<number[]> => Array.from((await computeFilteredIndices(reader, {
            entries: [{ id: 'x', columnIndex: 0, enabled: true, includeMissing, predicate }], labelsOnWhenFiltered: true,
        }, CONTEXTS[0]))!);
        expect(await rows({ kind: 'dateCompare', op: '>', value: '2023-12-31' })).toEqual([4, 5, 6]);
        expect(await rows({ kind: 'dateCompare', op: '=', value: '2024-01-01' })).toEqual([4]);
        expect(await rows({ kind: 'dateCompare', op: '<', value: '1970-01-01' }, true)).toEqual([0, 1, 2, 7]);
        expect(await rows({ kind: 'dateBetween', lo: '-271821-04-20', hi: '+275760-09-13', inclusive: true })).toEqual([2, 3, 4]);
        expect(await rows({ kind: 'dateNotBetween', lo: '-271821-04-20', hi: '+275760-09-13', inclusive: true })).toEqual([0, 1, 5, 6]);
        expect(await rows({ kind: 'isEmpty' })).toEqual([7]);
    });
});

// ---------------------------------------------------------------------

describe('a filter does little work', () => {
    const nrow = 20_000, chunkRows = 8192;
    const path = join(DIR, 'ordinary.arrow');
    const g = rng(3);
    writeArrowFixture(path, {
        nrow, chunkRows,
        columns: [
            { name: 'x', kind: 'dbl', gen: () => (g() < 0.1 ? null : g() * 1e4) },
            { name: 'when', kind: 'dttm', tz: 'America/New_York', gen: i => (i % 9 ? BigInt(1_700_000_000 + i * 600) * US : null) },
            { name: 'day', kind: 'date', gen: i => (i % 9 ? 19_000 + i % 400 : null) },
            { name: 'n', kind: 'int', gen: i => (i % 9 ? i : null) },
            { name: 'ok', kind: 'lgl', gen: i => (i % 9 ? i % 3 === 0 : null) },
            { name: 'id', kind: 'chr', gen: i => (i % 9 ? `Zoë ${i * 7}` : null) },
            { name: 'arm', kind: 'fct', levels: ['a', 'b', 'c'], gen: i => (i % 9 ? i % 3 : null) },
        ],
    });
    /** Batch reads and `get` calls made for one filter. */
    const work = (reader: ArrowSliceReader, columnIndex: number, predicate: FilterPredicate): Promise<{ reads: number; gets: number }> => {
        const r = reader as any;
        const getBatch = r.getBatch;
        const seen = { reads: 0, gets: 0 };
        r.getBatch = async (i: number, columns: number[]) => {
            seen.reads++;
            const batch = await getBatch.call(r, i, columns);
            const child = batch.getChildAt(columnIndex);
            const get = child.get;
            child.get = (row: number) => { seen.gets++; return get(row); };
            return batch;
        };
        return computeEntryMask(reader, { id: 'x', columnIndex, enabled: true, includeMissing: false, predicate }, CONTEXTS[0])
            .then(() => seen).finally(() => { r.getBatch = getBatch; });
    };

    test('it reads its column once, and no cell through apache-arrow', async () => {
        await open(path, async reader => {
            const once = { reads: Math.ceil(nrow / chunkRows), gets: 0 };
            expect(await work(reader, 0, { kind: 'numBetween', lo: 10, hi: 500, inclusive: true })).toEqual(once);
            expect(await work(reader, 1, { kind: 'dateCompare', op: '>', value: '2023-12-01' })).toEqual(once);
            expect(await work(reader, 2, { kind: 'dateCompare', op: '=', value: '2023-01-01' })).toEqual(once);
            expect(await work(reader, 3, { kind: 'numCompare', op: '<', value: 99 })).toEqual(once);
            expect(await work(reader, 4, { kind: 'bool', value: true })).toEqual(once);
            for (const caseSensitive of [true, false]) {
                expect(await work(reader, 5, { kind: 'strContains', value: 'Zo', caseSensitive, negate: false })).toEqual(once);
                expect(await work(reader, 5, { kind: 'strEndsWith', value: '77', caseSensitive })).toEqual(once);
            }
            expect(await work(reader, 5, { kind: 'setIn', values: ['Zoë 7', 'Zoë 14'] })).toEqual(once);
            expect(await work(reader, 5, { kind: 'isEmpty' })).toEqual(once);
            expect(await work(reader, 6, { kind: 'setIn', values: ['a', 'c'] })).toEqual(once);
        });
    });

    test('a regex is asked once per distinct text', async () => {
        const few = join(DIR, 'few.arrow');
        writeArrowFixture(few, { nrow, chunkRows, columns: [{ name: 's', kind: 'chr', gen: i => (i > nrow / 2 ? 'é' : 'e') + i % 50 }] });
        await open(few, async reader => {
            const { gets } = await work(reader, 0, { kind: 'strRegex', pattern: '7$', caseSensitive: true });
            // Text outside ASCII is decoded to be recognized, but once.
            expect(gets).toBeLessThan(nrow * 0.6);
            const original = RegExp.prototype.test;
            let asked = 0;
            RegExp.prototype.test = function (s: string) { if (this.source === '7$') asked++; return original.call(this, s); };
            try {
                await work(reader, 0, { kind: 'strRegex', pattern: '7$', caseSensitive: true });
            } finally {
                RegExp.prototype.test = original;
            }
            expect(asked).toBe(100);
        });
    });

    test('text is never joined into a long string, however long the rows are', async () => {
        const wide = join(DIR, 'wide.arrow');
        writeArrowFixture(wide, { nrow: 60, chunkRows: 60, columns: [{ name: 's', kind: 'chr', gen: i => `${i % 2 ? 'é' : ''}${i}${'y'.repeat(50_000)}` }] });
        await open(wide, async reader => {
            let longest = 0;
            const original = Buffer.prototype.toString;
            Buffer.prototype.toString = function (...args: any[]) {
                longest = Math.max(longest, this.length);
                return (original as any).apply(this, args);
            };
            try {
                for (const caseSensitive of [true, false]) {
                    for (const value of ['needle', 'né']) {
                        await work(reader, 0, { kind: 'strContains', value, caseSensitive, negate: false });
                        await work(reader, 0, { kind: 'strRegex', pattern: value, caseSensitive });
                    }
                }
                await work(reader, 0, { kind: 'setIn', values: Array.from({ length: 40 }, (_, i) => String(i)) });
            } finally {
                Buffer.prototype.toString = original;
            }
            // V8 has a longest string, and a batch of long texts can pass it.
            expect(longest).toBeGreaterThan(0);
            expect(longest).toBeLessThan(100_000);
        });
    });

    test('a cancel takes effect between text blocks, not after the batch', async () => {
        const slow = join(DIR, 'slow.arrow');
        writeArrowFixture(slow, { nrow: 30_000, chunkRows: 30_000, columns: [{ name: 's', kind: 'chr', gen: i => `text number ${i}` }] });
        await open(slow, async reader => {
            // As in the scan worker: a flag another thread sets at any time.
            let asked = 0;
            const signal = { get aborted() { return asked >= 1000; } } as AbortSignal;
            const original = RegExp.prototype.test;
            RegExp.prototype.test = function (s: string) { if (this.source === '77$') asked++; return original.call(this, s); };
            try {
                await expect(computeEntryMask(reader, {
                    id: 'x', columnIndex: 0, enabled: true, includeMissing: false, predicate: { kind: 'strRegex', pattern: '77$', caseSensitive: true },
                }, CONTEXTS[0], { signal })).rejects.toThrow('aborted');
            } finally {
                RegExp.prototype.test = original;
            }
            expect(asked).toBeLessThan(10_000);
        });
    });
});
