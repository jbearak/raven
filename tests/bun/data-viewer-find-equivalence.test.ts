// Find in grid (find.ts and find-*.ts) answers from stored values and
// formats few cells. This file holds the plain definition it must match:
// format every cell as the grid does, lower-case the text, look for the
// lower-cased query. Random data from a seeded generator, awkward values
// and awkward queries go through both.
//
// One round is a few seconds; for a longer run on other data:
//   RAVEN_FIND_SEED=7 RAVEN_FIND_ROUNDS=5 bun test ./tests/bun/data-viewer-find-equivalence.test.ts
import { afterAll, describe, expect, test } from 'bun:test';
import { existsSync, mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import {
    DateMillisecond, Field, Float32, Int16, Int32, LargeUtf8, List, Null, RecordBatch, Schema, Struct, Table, Uint32, Utf8,
    makeData, tableToIPC, vectorFromArray,
} from 'apache-arrow';
import { ArrowSliceReader, encodeArrowCell } from '../../editors/vscode/src/data-viewer/arrow-reader';
import type { ColumnSchema, OpenOptions } from '../../editors/vscode/src/data-viewer/arrow-reader';
import { iterateBatches } from '../../editors/vscode/src/data-viewer/batch-iter';
import { formatCell, formatNumber, formatTimestamp, parseDisplayFormat } from '../../editors/vscode/src/data-viewer/display-format';
import { LocalEngine } from '../../editors/vscode/src/data-viewer/engine';
import { findSourceRows } from '../../editors/vscode/src/data-viewer/find';
import { NumberQuery } from '../../editors/vscode/src/data-viewer/find-number';
import { ZoneClock } from '../../editors/vscode/src/data-viewer/find-time';
import { rng, writeArrowFixture } from './_helpers/arrow-fixture-writer';
import type { ColumnSpec } from './_helpers/arrow-fixture-writer';

const SEED = Number(process.env.RAVEN_FIND_SEED ?? 1);
const ROUNDS = Number(process.env.RAVEN_FIND_ROUNDS ?? 1);
const DIR = mkdtempSync(join(tmpdir(), 'raven-dv-find-eq-'));
afterAll(() => rmSync(DIR, { recursive: true, force: true }));

type Options = { labelsOn: boolean; formatOn: boolean; digits: number };
const DEFAULTS: Options = { labelsOn: true, formatOn: true, digits: 3 };
const OPTIONS: Options[] = [
    DEFAULTS,
    { labelsOn: false, formatOn: true, digits: 0 },
    { labelsOn: true, formatOn: false, digits: 3 },
    { labelsOn: false, formatOn: true, digits: 6 },
    { labelsOn: true, formatOn: true, digits: 1 },
    { labelsOn: true, formatOn: true, digits: 14 },
];

// ---------------------------------------------------------------------
// The plain definition
// ---------------------------------------------------------------------

/** Every cell's displayed text, lower-cased: `[column][row]`. A string
 *  column without value labels is searched whole, past the cut its cell
 *  shows. */
async function shownTexts(reader: ArrowSliceReader, o: Options): Promise<string[][]> {
    const { columns } = reader.schema;
    const texts: string[][] = columns.map(() => []);
    for await (const { batch, length } of iterateBatches(reader, columns.map((_, i) => i))) {
        columns.forEach((col, c) => {
            const child = batch.getChildAt(c);
            const whole = /Utf8$/.test(col.arrowType) && !col.arrowType.startsWith('Dict') && !col.valueLabels;
            const levels = reader.dictionaryVector(c);
            for (let r = 0; r < length; r++) {
                const cell = whole ? child.get(r) : encodeArrowCell(child, r, col.arrowType);
                const resolvedLabel = levels && typeof cell === 'number' ? levels.get(cell) ?? '' : undefined;
                texts[c].push((whole && cell !== null ? String(cell)
                    : formatCell(cell, col, col.dictionary, { ...o, resolvedLabel }).text).toLowerCase());
            }
        });
    }
    return texts;
}

function plainFind(texts: string[][], query: string, columns: number[]): number[] {
    const needle = query.toLowerCase();
    const out: number[] = [];
    if (needle === '') return out;
    for (let r = 0; r < texts[0].length; r++) if (columns.some(c => texts[c][r].includes(needle))) out.push(r);
    return out;
}

/** Fails naming the query, the options and the first row that differs. */
async function expectSame(
    reader: ArrowSliceReader, texts: string[][], query: string, columns: number[], o: Options,
): Promise<void> {
    const got = Array.from(await findSourceRows(reader, { query, columns, ...o }, undefined));
    const want = plainFind(texts, query, columns);
    if (got.length === want.length && got.every((r, i) => r === want[i])) return;
    const row = got.find(r => !want.includes(r)) ?? want.find(r => !got.includes(r))!;
    throw new Error(`${JSON.stringify(query)} ${JSON.stringify(o)} in ${columns.map(c => reader.schema.columns[c].name)}: `
        + `row ${row} ${want.includes(row) ? 'missed' : 'invented'}: ${JSON.stringify(columns.map(c => texts[c][row].slice(0, 200)))}`);
}

// ---------------------------------------------------------------------
// Data and queries
// ---------------------------------------------------------------------

const pick = <T,>(g: () => number, from: readonly T[]): T => from[Math.floor(g() * from.length)];

/** The next double up (or down) from a finite one. */
function nudge(x: number, by: 1 | -1): number {
    const f = new Float64Array([x]);
    new BigInt64Array(f.buffer)[0] += BigInt(by);
    return Number.isFinite(f[0]) ? f[0] : x;
}

/** Doubles where rounding, notation or sign change. */
function awkwardNumber(g: () => number): number {
    const sign = g() < 0.4 ? -1 : 1;
    const digits = Math.floor(g() * 7);
    const x = pick(g, [
        () => 0,
        () => Math.floor(g() * 2000),
        () => (g() - 0.5) * 10 ** (g() * 30 - 12),
        () => g() * 100,
        () => g() * 1e5,
        // On a rounding tie, and one double to either side of it.
        () => (Math.floor(g() * 2000) + 0.5) / 10 ** digits,
        () => nudge((Math.floor(g() * 1e6) + 0.5) / 10 ** digits, g() < 0.5 ? 1 : -1),
        // Carries (9.9996), rounds to zero, or just doesn't.
        () => 10 ** Math.floor(g() * 6) - 10 ** -(1 + Math.floor(g() * 7)) * pick(g, [0.4, 0.5, 0.6, 5]),
        () => 0.5 * 10 ** -digits * pick(g, [0.9, 0.999999, 1, 1.000001, 1.1]),
        // Leading zeros among the decimals.
        () => Math.floor(g() * 50) + Math.floor(g() * 30) / 1000,
        // Where the notation or the exactness of a double changes.
        () => nudge(pick(g, [1e7, 1e10, 1e12, 1e13, 1e15, 2 ** 53, 1e16, 1e21, 1e-6, 1e-4, 1e-3]), g() < 0.5 ? 1 : -1),
        () => Math.round(g() * 1e17),
        () => pick(g, [1e15, 999.9995, 9999.9999, 0.0009999, 5e-324, 1.7e308, 1.9e306, 123456789012.345, 2.5, 0.25]),
    ])();
    return sign * x;
}

const WORDS = [
    '', 'abc', 'ABC', 'K9', 'k99', 'straße', 'STRASSE', 'SS', 'İstanbul', 'istanbul', 'ISTANBUL', 'ıstanbul', '\u212Aelvin',
    '27\u212A', 'kelvin', 'NA', 'na', 'NaN', 'ΑΣ', 'ΑΣΑ', 'ας', 'ασ', 'Σ', '你好', '😀 grin', '😁', 'a\tb', 'a\nb', '\ufeff12', '\ufeff',
    'e\u0301t\u00e9', '\u00c9T\u00c9', '\u01c5', '\ufb01n', '12.3', '-1', '1,024', '  ', 'x'.repeat(1500) + 'k99', '\u0130\u0130k', 'µ', '\u1e9e',
    'NULL', 'c(1, 2, 3)', '<tibble [2 × 3]>', '\u0000',
];

function word(g: () => number, i: number): string {
    const w = pick(g, WORDS);
    return g() < 0.4 ? w + i : g() < 0.3 ? pick(g, ['row ', 'k', 'AB-']) + i + w : w;
}

const US = 1_000_000n;
/** Instants near offset changes, at the edges of the ranges the scan
 *  knows, and past what a `Date` holds. */
function awkwardInstant(g: () => number): bigint {
    return pick(g, [
        () => 0n, () => -1n, () => -1001n, () => 999n,
        () => 253402300799n * US, () => 253402300800n * US, () => -62167219200n * US, () => -62167219201n * US, () => -377705116800n * US,
        () => 9007199254740991n + BigInt(Math.floor(g() * 4)),
        () => 8640000000000000000n + BigInt(Math.floor(g() * 3) - 1), () => -8640000000000000001n, () => 9223372036854775806n,
        () => BigInt(Date.UTC(1900, 0, 1) / 1000 + Math.floor(g() * 5) - 2) * US,
        () => BigInt(Date.UTC(2100, 0, 1) / 1000 + Math.floor(g() * 5) - 2) * US,
        // US and European changes of 2024, to the second.
        () => BigInt(pick(g, [1710054000, 1730613600, 1711846800, 1729990800]) + Math.floor(g() * 7) - 3) * US,
        () => BigInt(Math.floor((g() - 0.35) * 6e9)) * US,
        () => BigInt(Math.floor(g() * 2e9)) * US,
        () => BigInt(Math.floor(g() * 2e9)) * US + BigInt(Math.floor(g() * 1000)) * 1000n,
        () => BigInt(Math.floor(g() * 2e15)),
    ])();
}

function awkwardDay(g: () => number): number {
    return pick(g, [
        () => 0, () => -1, () => 2932896, () => 2932897, () => -719528, () => -719529, () => -1000000,
        () => 100000000, () => 100000001, () => -100000000, () => -100000001, () => 2147483647, () => -2147483648,
        () => Math.floor(g() * 40000), () => Math.floor(g() * 40000), () => Math.floor(g() * 73100) - 25600,
    ])();
}

const LABELS = JSON.stringify({
    0: 'Zero', 1: 'One k9', 2: 'na', 3: '12.5', '-1': 'Refused', '0.5': 'Half é', '1e+05': 'Never shown', '1.0': 'Never shown', '1e+21': 'Huge',
    100000: 'Plain key', NaN: 'Never shown', Infinity: 'Never shown',
});
const FORMATS = [
    'F8.2', '%9.2f', '%8.0g', '%9.3g', 'DOLLAR12.2', 'COMMA10.1', '%12.2fc', 'PERCENT8.1', 'PERCENTN8.2', 'PCT6.1', 'Z8.', 'F8.0', 'FIX8',
    'F20.12', 'F20.13', 'DATE9.',
];
const ZONES = [
    undefined, 'UTC', 'America/New_York', 'Europe/London', 'Australia/Lord_Howe', 'Asia/Kathmandu', 'Africa/Casablanca', 'Pacific/Apia',
    'America/Boa_Vista', 'Africa/Monrovia', 'America/St_Johns', 'Etc/GMT+5', 'Not/AZone',
];

/** A frame with every column type R's writer makes. Rows span several
 *  batches, and several text blocks within a batch. */
function writeFrame(path: string, seed: number, nrow: number): void {
    const g = rng(seed);
    const values = <T,>(make: () => T, missing = 0.05): ((i: number) => T | null) => {
        const v = Array.from({ length: nrow }, () => (g() < missing ? null : make()));
        return i => v[i];
    };
    const number = () => (g() < 0.05 ? pick(g, [NaN, Infinity, -Infinity, -0]) : awkwardNumber(g));
    const code = () => pick(g, [0, -0, 1, 2, 3, 4, 7, -1, 0.5, 0.25, 100000, 1e21, 12.5, NaN, Infinity]);
    const words = Array.from({ length: nrow }, (_, i) => (g() < 0.05 ? null : word(g, i)));
    const columns: ColumnSpec[] = [
        { name: 'dbl', kind: 'dbl', gen: values(number) },
        { name: 'dbl_whole', kind: 'dbl', gen: values(() => Math.round(awkwardNumber(g))) },
        ...FORMATS.map((f): ColumnSpec => ({ name: `dbl ${f}`, kind: 'dbl', gen: values(number), fieldMd: { 'raven.format': f } })),
        { name: 'dbl_lbl', kind: 'dbl', gen: values(code), fieldMd: { 'raven.value_labels': LABELS } },
        { name: 'dbl_lbl_fmt', kind: 'dbl', gen: values(code), fieldMd: { 'raven.value_labels': LABELS, 'raven.format': 'F8.2' } },
        { name: 'int', kind: 'int', gen: values(() => pick(g, [0, -1, 2147483647, -2147483648, Math.floor((g() - 0.5) * 2e5), Math.floor(g() * 30)])) },
        { name: 'int_lbl', kind: 'int', gen: values(() => Math.floor(g() * 6) - 1), fieldMd: { 'raven.value_labels': LABELS } },
        {
            name: 'i64', kind: 'i64',
            gen: values(() => pick(g, [
                0n, -5n, 999999999999999n, 1000000000000000n, -9007199254740992n, 9007199254740993n, 9223372036854775807n,
                BigInt(Math.floor(g() * 1e12)), BigInt(Math.floor((g() - 0.5) * 1e18)),
            ])),
        },
        { name: 'i64_lbl', kind: 'i64', gen: values(() => BigInt(Math.floor(g() * 6) - 1)), fieldMd: { 'raven.value_labels': LABELS } },
        { name: 'lgl', kind: 'lgl', gen: values(() => g() < 0.5) },
        { name: 'lgl_full', kind: 'lgl', gen: values(() => g() < 0.5, 0), fieldMd: { 'raven.value_labels': '{"true":"yes"}' } },
        { name: 'fct', kind: 'fct', levels: ['k9', 'NA', 'é', '12', '', 'İ', '\u212A'], gen: values(() => Math.floor(g() * 7)) },
        { name: 'ord', kind: 'fct', ordered: true, levels: Array.from({ length: 300 }, (_, i) => `Level ${i}`), gen: values(() => Math.floor(g() * 300)) },
        { name: 'date', kind: 'date', gen: values(() => awkwardDay(g)) },
        ...ZONES.map((tz, i): ColumnSpec => ({
            name: `dttm ${tz}`, kind: 'dttm', tz, gen: values(() => awkwardInstant(g)),
            fieldMd: i % 4 === 3 ? {} : { 'raven.subsecond_digits': String([0, 3, 6][i % 4]) },
        })),
        { name: 'chr', kind: 'chr', gen: i => words[i] },
        { name: 'chr_ascii', kind: 'chr', gen: values(() => `${pick(g, ['ab', 'aab', 'aaa', 'b', '', 'K9'])}${g() < 0.3 ? Math.floor(g() * 99) : ''}`) },
        { name: 'chr_no_missing', kind: 'chr', gen: values(() => pick(g, ['id-1', 'ID-12', 'x']), 0) },
        { name: 'chr_lbl', kind: 'chr', gen: values(() => pick(g, ['a', 'b', 'K9', 'x'.repeat(1100) + 'tail'])), fieldMd: { 'raven.value_labels': '{"a":"Alpha","b":"ΒΣ"}' } },
    ];
    writeArrowFixture(path, { nrow, columns, chunkRows: 1400 });
}

const QUERIES = [
    '-', '.', '-.', '0', '1', '00', '12', '-1', '-0', '-0.', '-00', '.5', '1.', '-12.', '12.3', '0.00', '.000', '000', '999', '007', '100', '01.', '1e', 'e',
    'e+', 'e-', '+', '1-2', '1.2.3', '$', ',', '%', '(', ')', '(1', 'n', 'na', 'NaN', 'inf', '-inf', 'i', 'a', 'f', 't', 'r', 'als', 'k', 'K', 'k9',
    '\u212A', 'İ', 'i\u0307', '\u0307', 'ı', 'ß', 'ẞ', 'ss', 'Σ', 'σ', 'ς', 'ΑΣ', 'é', 'É', 'e\u0301', '\u0301', '你', '😀', '\ud83d', '\ude00', '\ufffd', '\ufeff',
    'range', '<', '>', ' ', '  ', ' 0', ':', '::', '09:', '-01-', '2024-0', '0-0', '3-31 2', '1 00:00:0', '00.0', '.000', '59.9', 'x', 'tail', '\u0000', '…',
    '1234567890123456', '12345678901234567890', '0.1234567890123456', '9223372036854775807', '1970-01-01 00:00:00', '1970-01-01 00:00:00.000999',
];

/** A piece of a cell's text, sometimes with one character changed. */
function sampleQuery(g: () => number, texts: string[]): string {
    const text = pick(g, texts);
    const from = g() < 0.3 ? 0 : Math.floor(g() * text.length);
    let q = text.slice(from, g() < 0.2 ? undefined : from + 1 + Math.floor(g() * 9));
    if (g() < 0.25 && q.length > 0) {
        const at = Math.floor(g() * q.length);
        q = q.slice(0, at) + pick(g, ['0', '1', '9', '.', '-', ' ', 'k', 'i', '']) + q.slice(at + 1);
    }
    return g() < 0.3 ? q.toUpperCase() : q;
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

describe('find answers as formatting every cell would', () => {
    for (let round = 0; round < ROUNDS; round++) {
        const seed = SEED + round;
        const path = join(DIR, `frame-${seed}.arrow`);
        OPTIONS.forEach((o, k) => {
            test(`seed ${seed}, ${JSON.stringify(o)}`, async () => {
                // More rows than one text block (1,024) and one batch (1,400).
                if (!existsSync(path)) writeFrame(path, seed, 2000);
                await open(path, async reader => {
                    const g = rng(seed * 100 + k);
                    const texts = await shownTexts(reader, o);
                    const all = texts.map((_, c) => c);
                    for (const c of all) {
                        // Alone, so no other column hides a wrong answer.
                        for (let i = 0; i < 16; i++) await expectSame(reader, texts, sampleQuery(g, texts[c]), [c], o);
                        for (let i = 0; i < 6; i++) await expectSame(reader, texts, pick(g, QUERIES), [c], o);
                    }
                    for (const q of ['', ...QUERIES]) {
                        await expectSame(reader, texts, q, g() < 0.2 ? all : all.filter(() => g() < 0.1), o);
                    }
                }, { dictionaryThreshold: k % 2 ? 100 : undefined });
            }, 60_000);
        });
    }

    test('in column types and layouts the R writer never makes', async () => {
        const n = 1300;
        const g = rng(SEED);
        const numbers = Array.from({ length: n }, () => (g() < 0.1 ? null : awkwardNumber(g)));
        const words = Array.from({ length: n }, (_, i) => (g() < 0.1 ? null : word(g, i)));
        const flat = {
            f32: vectorFromArray(numbers.map(x => (x === null ? null : Math.fround(x))), new Float32()),
            i16: vectorFromArray(numbers.map(x => (x === null ? null : Math.trunc(x) % 32768)), new Int16()),
            u32: vectorFromArray(numbers.map(x => (x === null ? null : Math.abs(Math.trunc(x)) % 4294967296)), new Uint32()),
            large: vectorFromArray(words, new LargeUtf8()),
            date64: vectorFromArray(numbers.map(x => (x === null ? null : new Date(Math.trunc(x % 1e6) * 864e5))), new DateMillisecond()),
            nothing: vectorFromArray(words.map(() => null), new Null()),
            text: vectorFromArray(words, new Utf8()),
        };
        // A nested column makes the reader decode whole batches.
        const nested = {
            ...flat,
            list: vectorFromArray(numbers.map(x => (x === null ? null : [Math.trunc(x) % 100, 7])), new List(new Field('item', new Int32()))),
        };
        for (const [name, columns] of Object.entries({ flat, nested })) {
            const path = join(DIR, `${name}.arrow`);
            writeFileSync(path, tableToIPC(new Table(columns as any), 'file'));
            await open(path, async reader => {
                expect(reader.projectable).toBe(name === 'flat');
                for (const o of OPTIONS.slice(0, 3)) {
                    const texts = await shownTexts(reader, o);
                    for (const c of texts.keys()) {
                        for (let i = 0; i < 25; i++) await expectSame(reader, texts, sampleQuery(g, texts[c]), [c], o);
                        for (let i = 0; i < 15; i++) await expectSame(reader, texts, pick(g, QUERIES), [c], o);
                    }
                }
            });
        }
    }, 60_000);

    test('in text with invalid UTF-8, bytes under a missing value, and matches across rows', async () => {
        const utf8 = (s: string) => Buffer.from(s, 'utf8');
        const pieces = [
            utf8('k9'), utf8('k'), utf8('9'), utf8(''), utf8('a'), utf8('é'), utf8('K\u212A'), utf8('İ9'), utf8('\ufeffk9'), utf8('ΑΣ'), utf8('Α'),
            // A cut `é`, its second byte alone, a cut Kelvin sign, a
            // surrogate, an overlong `k`.
            Buffer.from([0x6b, 0xc3]), Buffer.from([0xa9, 0x39]), Buffer.from([0xe2, 0x84]), Buffer.from([0xaa, 0x6b]),
            Buffer.from([0xed, 0xa0, 0x80]), Buffer.from([0xc1, 0xab]), Buffer.from([0xff, 0x39]),
        ];
        const g = rng(SEED);
        const n = 2500;
        const bytes = Array.from({ length: n }, () => pick(g, pieces));
        const missing = Array.from({ length: n }, () => g() < 0.2);
        const valueOffsets = new Int32Array(n + 1);
        const nullBitmap = new Uint8Array((n + 7) >> 3);
        bytes.forEach((b, i) => {
            valueOffsets[i + 1] = valueOffsets[i] + b.length;
            if (!missing[i]) nullBitmap[i >> 3] |= 1 << (i & 7);
        });
        const text = makeData({
            type: new Utf8(), length: n, nullCount: missing.filter(Boolean).length, nullBitmap, valueOffsets, data: Buffer.concat(bytes),
        });
        const schema = new Schema([new Field('text', new Utf8(), true)]);
        const batch = new RecordBatch(schema, makeData({ type: new Struct(schema.fields), length: n, children: [text] }));
        const path = join(DIR, 'bytes.arrow');
        writeFileSync(path, tableToIPC(new Table([batch]), 'file'));
        await open(path, async reader => {
            const texts = await shownTexts(reader, DEFAULTS);
            for (const q of [...QUERIES, 'k9k', '9k', 'kk', 'aa', 'éa', 'aé', '\ufffd9', 'k\ufffd', '\ufffd\ufffd', 'kk9', 'α', 'ασ', 'ας', 'k\u212A']) {
                await expectSame(reader, texts, q, [0], DEFAULTS);
            }
            // Runs of neighbouring rows: a match only if one row holds it.
            for (let i = 0; i < 300; i++) {
                const at = Math.floor(g() * (n - 3));
                await expectSame(reader, texts, texts[0].slice(at, at + 3).join('').slice(0, 6), [0], DEFAULTS);
            }
        });
    });

    test('at a text block\'s edge, and in texts longer than a block', async () => {
        const long = 300 * 1024;
        const path = join(DIR, 'long.arrow');
        const at = (i: number): string => (i === 1023 ? 'needle at the end' : i === 1024 ? 'end of needle' : i === 2047 ? 'nee' : i === 2048 ? 'dle'
            : i === 2100 ? `${'y'.repeat(long)}Needle` : i === 2101 ? `Needle${'y'.repeat(long)}` : i > 2101 && i < 2110 ? 'y'.repeat(long / 3) : 'n');
        writeArrowFixture(path, { nrow: 3000, chunkRows: 3000, columns: [{ name: 's', kind: 'chr', gen: at }] });
        await open(path, async reader => {
            const texts = await shownTexts(reader, DEFAULTS);
            for (const q of ['needle', 'endend', 'ende', 'dn', 'nn', 'yneedle', 'yyneedle', 'yn', 'ny', 'needley', 'needleneedle', 'yy']) {
                await expectSame(reader, texts, q, [0], DEFAULTS);
            }
        });
    });

    test('typed a character at a time, in sorted and filtered views', async () => {
        const path = join(DIR, 'typed.arrow');
        writeFrame(path, SEED + 500, 2000);
        await open(path, async reader => {
            const g = rng(SEED);
            const texts = await shownTexts(reader, DEFAULTS);
            const all = texts.map((_, c) => c);
            const shuffled = Uint32Array.from({ length: reader.nrow }, (_, i) => i);
            for (let i = shuffled.length - 1; i > 0; i--) {
                const j = Math.floor(g() * (i + 1));
                [shuffled[i], shuffled[j]] = [shuffled[j], shuffled[i]];
            }
            const views = [undefined, shuffled, shuffled.slice(0, 700), shuffled.slice(0, 700).sort(), new Uint32Array(0)];
            const signal = new AbortController().signal;
            for (const query of ['İstanbul', 'k99', '2024-03-10 0', '-12.5', '1970-01-01 00', 'Level 12', 'naN', '12.300', 'ΑΣΑ', '<out of range>']) {
                const engine = new LocalEngine(reader);
                const perm = pick(g, views);
                for (let len = 1; len <= query.length; len++) {
                    const typed = query.slice(0, len);
                    const got = await engine.find({ query: typed, columns: all, ...DEFAULTS }, perm, signal);
                    const matching = new Set(plainFind(texts, typed, all));
                    const want: number[] = [];
                    for (let p = 0; p < (perm?.length ?? reader.nrow); p++) if (matching.has(perm ? perm[p] : p)) want.push(p);
                    expect(Array.from(got)).toEqual(want);
                }
            }
        });
    }, 60_000);
});

describe('the arithmetic behind it', () => {
    test('a number\'s digits show what formatNumber prints, and ordinary numbers are decided', () => {
        const g = rng(SEED + 9);
        const formats = [undefined, ...FORMATS];
        let decided = 0, ordinary = 0;
        for (let i = 0; i < 120_000; i++) {
            const plain = i % 4 === 0;
            const x = plain ? Math.round((g() - 0.3) * 1e9) / 10 ** Math.floor(g() * 7) : awkwardNumber(g);
            const format = plain ? undefined : pick(g, formats);
            const col = { name: 'x', arrowType: 'Float64', dictionaryShipped: false, isInteger: format === 'FIX8', format } as ColumnSchema;
            const o = { formatOn: plain || g() < 0.8, digits: plain ? 3 : Math.floor(g() * 16) };
            const text = formatNumber(x, { ...o, isInteger: col.isInteger, spec: parseDisplayFormat(format), alignPad: false });
            const from = Math.floor(g() * text.length);
            const q = g() < 0.6 ? text.slice(from, from + 1 + Math.floor(g() * 6))
                : `${pick(g, ['', '', '-'])}${Math.floor(g() * 10 ** Math.floor(g() * 5))}${pick(g, ['', '.', `.${Math.floor(g() * 100)}`])}`;
            const got = new NumberQuery(col, o, q).test(x);
            if (plain) { ordinary++; if (got !== undefined) decided++; }
            if (got !== undefined && got !== text.includes(q)) throw new Error(`${x} shows ${text}, ${JSON.stringify(q)} ${JSON.stringify({ ...o, format })}: ${got}`);
        }
        expect(decided / ordinary).toBeGreaterThan(0.98);
    });

    test('a zone\'s shift gives what formatTimestamp prints, at every offset change', () => {
        const shown = (utc: number, zone: string) => formatTimestamp(utc * 1000, 0, zone, 0).text;
        const g = rng(SEED + 11);
        for (const zone of ZONES.filter(z => z !== undefined)) {
            const clock = ZoneClock.of(zone);
            const check = (utc: number): boolean => {
                const shift = clock.shift(utc);
                if (shift === undefined) return false;
                const text = new Date((utc + shift) * 1000).toISOString().slice(0, 19).replace('T', ' ');
                if (text !== shown(utc, zone)) throw new Error(`${zone} at ${utc}: ${text}, shown ${shown(utc, zone)}`);
                return true;
            };
            const offset = (utc: number) => formatTimestamp(utc * 1000, 0, zone, 0).offset;
            let changes = 0;
            const step = 5 * 86_400;
            for (let t = Date.UTC(1900, 0, 1) / 1000, last = offset(t); t < Date.UTC(2100, 0, 1) / 1000 - step; t += step) {
                const next = offset(t + step);
                if (next === last) continue;
                let lo = t, hi = t + step;
                while (hi - lo > 1) { const mid = Math.floor((lo + hi) / 2); if (offset(mid) === last) lo = mid; else hi = mid; }
                for (const d of [-43_200, -3600, -1, 0, 1, 1799, 3600, 43_200]) check(hi + d);
                last = next;
                changes++;
            }
            if (!/UTC|Etc|Not/.test(zone)) expect(changes).toBeGreaterThan(0);
            let known = 0;
            for (let i = 0; i < 1500; i++) if (check(Math.floor((g() * 200 - 70) * 365.2 * 86_400))) known++;
            expect(known).toBeGreaterThan(1400);
        }
    }, 60_000);
});

// ---------------------------------------------------------------------

/** Counts calls to `owner[name]` while `run` runs. */
async function calls(owner: any, name: string, run: () => Promise<unknown>): Promise<number> {
    const original = Object.getOwnPropertyDescriptor(owner, name)!;
    let n = 0;
    Object.defineProperty(owner, name, {
        ...original,
        value(this: unknown, ...args: unknown[]) { n++; return original.value.apply(this, args); },
    });
    try {
        await run();
    } finally {
        Object.defineProperty(owner, name, original);
    }
    return n;
}

describe('find does little work', () => {
    const nrow = 20_000;
    const path = join(DIR, 'ordinary.arrow');
    const g = rng(3);
    writeArrowFixture(path, {
        nrow, chunkRows: 8192,
        columns: [
            { name: 'x', kind: 'dbl', gen: () => g() * 1e4 },
            { name: 'when', kind: 'dttm', tz: 'America/New_York', gen: i => BigInt(1_700_000_000 + i * 600) * US, fieldMd: { 'raven.subsecond_digits': '0' } },
            { name: 'day', kind: 'date', gen: i => 19_000 + i % 400 },
            { name: 'n', kind: 'int', gen: i => i },
            { name: 'ok', kind: 'lgl', gen: i => i % 3 === 0 },
            { name: 'id', kind: 'chr', gen: i => `N${i * 7}` },
        ],
    });
    const search = (reader: ArrowSliceReader, query: string, columns: number[]) =>
        findSourceRows(reader, { query, columns, ...DEFAULTS }, undefined);

    test('it formats few numbers and date-times', async () => {
        await open(path, async reader => {
            expect(await calls(Number.prototype, 'toFixed', () => search(reader, '517', [0]))).toBeLessThan(nrow / 50);
            // Two offset reads per half day of data, once per zone.
            const halfDays = nrow * 600 / 43_200;
            const intl = () => calls(Intl.DateTimeFormat.prototype, 'formatToParts', () => search(reader, '51', [1]));
            expect(await intl()).toBeLessThan(2 * halfDays + 200);
            expect(await intl()).toBeLessThan(200);
        });
    });

    test('it lower-cases text by the block, not by the row', async () => {
        await open(path, async reader => {
            expect(await calls(String.prototype, 'toLowerCase', () => search(reader, 'N517', [5]))).toBeLessThan(nrow / 50);
        });
    });

    test('a text block stays small however long its rows are', async () => {
        const wide = join(DIR, 'wide.arrow');
        writeArrowFixture(wide, { nrow: 40, chunkRows: 40, columns: [{ name: 's', kind: 'chr', gen: i => `${i}${'y'.repeat(100_000)}` }] });
        await open(wide, async reader => {
            let longest = 0;
            const original = Buffer.prototype.toString;
            Buffer.prototype.toString = function (...args: any[]) {
                longest = Math.max(longest, this.length);
                return (original as any).apply(this, args);
            };
            try {
                await search(reader, 'needle', [0]);
                await search(reader, 'né', [0]);
            } finally {
                Buffer.prototype.toString = original;
            }
            // V8 has a longest string, and a batch of long texts can pass it.
            expect(longest).toBeGreaterThan(0);
            expect(longest).toBeLessThan(400_000);
        });
    });

    test('it reads only the columns that can show the query', async () => {
        await open(path, async reader => {
            const r = reader as any;
            const getBatch = r.getBatch.bind(r);
            const read = new Set<number>();
            r.getBatch = (i: number, columns: number[]) => { columns.forEach(c => read.add(c)); return getBatch(i, columns); };
            const columnsRead = async (query: string): Promise<number[]> => {
                read.clear();
                await search(reader, query, [0, 1, 2, 3, 4, 5]);
                return [...read].sort();
            };
            expect(await columnsRead('N14')).toEqual([5]);
            expect(await columnsRead('12:3')).toEqual([1, 5]);
            expect(await columnsRead('1.5')).toEqual([0, 1, 5]);
            expect(await columnsRead('2023-1')).toEqual([1, 2, 5]);
            expect(await columnsRead('fals')).toEqual([4, 5]);
        });
    });

    test('a cancel takes effect within a column, not after its batch', async () => {
        const slow = join(DIR, 'slow.arrow');
        // Past 2100 every date-time is formatted; all in one batch.
        writeArrowFixture(slow, {
            nrow: 30_000, chunkRows: 30_000, columns: [{ name: 't', kind: 'dttm', tz: 'Asia/Tokyo', gen: i => BigInt(5_000_000_000 + i * 977) * US }],
        });
        await open(slow, async reader => {
            // As in the scan worker: a flag another thread sets at any time.
            let formatted = 0;
            const signal = { get aborted() { return formatted >= 2000; } } as AbortSignal;
            const original = Intl.DateTimeFormat.prototype.formatToParts;
            Intl.DateTimeFormat.prototype.formatToParts = function (...args) { formatted++; return original.apply(this, args); };
            try {
                await expect(findSourceRows(reader, { query: '3', columns: [0], ...DEFAULTS }, undefined, signal)).rejects.toThrow('aborted');
            } finally {
                Intl.DateTimeFormat.prototype.formatToParts = original;
            }
            expect(formatted).toBeLessThan(4000);
        });
    });

    test('a cancelled search rejects even when no column can show the query', async () => {
        await open(path, async reader => {
            await expect(findSourceRows(reader, { query: 'zz', columns: [0], ...DEFAULTS }, undefined, AbortSignal.abort())).rejects.toThrow('aborted');
        });
    });
});
