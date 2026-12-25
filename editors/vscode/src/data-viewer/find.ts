/**
 * Find in grid: which rows show a query in any of the given columns.
 *
 * Runs in the scan worker (`scan-core.ts`). It matches the **displayed
 * text**, the same `formatCell` the grid draws with the same Labels,
 * Format and digits, case-insensitively, so what you find is what you see.
 * Missing cells display `NA` and `NaN` and match those words.
 *
 * Matches come back as **display positions**, ascending: source rows are
 * mapped through the effective permutation the webview is showing, so
 * next/previous walk the grid top to bottom.
 *
 * Refinement: when the new query contains the previous one (the user
 * typed more) and nothing else changed, only the previous matches can
 * still match, so only their rows are tested, and batches without a
 * candidate are skipped (RStudio).
 *
 * **Cells are rarely formatted.** Each column type has a scan
 * ({@link columnScan}) that answers from the stored values: a column whose
 * type can't print the query isn't read, a factor level or value label is
 * tested once, text is searched a block at a time (`find-text.ts`), numbers
 * by their rounded digits (`find-number.ts`) and date-times by their day
 * and second (`find-time.ts`). A value a scan isn't sure about is formatted
 * and searched ({@link cellTester}), which defines the right answer:
 * `data-viewer-find-equivalence.test.ts` compares the two over random data.
 * A change to how a cell displays must keep that test passing.
 *
 * A batch is searched column by column over the rows still without a match,
 * and stops when none are left.
 */
import type { ArrowSliceReader, ColumnSchema } from './arrow-reader';
import { encodeArrowCell } from './arrow-reader';
import { formatCell, OUT_OF_RANGE_TEXT, subsecondDigitsOf } from './display-format';
import { NumberQuery, numberCanShow } from './find-number';
import { TextQuery } from './find-text';
import { TimeQuery, ZoneClock } from './find-time';
import { iterateBatches } from './batch-iter';
import { throwIfAborted } from './abort';
import { isNullAt } from './sort';

export type FindQuery = {
    query: string;
    /** Source columns to search (the visible ones). */
    columns: number[];
    labelsOn: boolean;
    formatOn: boolean;
    digits: number;
};

/** The source rows (ascending) matching `q`; `within` (ascending) restricts
 *  the search to a previous match set. */
export async function findSourceRows(
    reader: ArrowSliceReader,
    q: FindQuery,
    within: Uint32Array | undefined,
    signal?: AbortSignal,
): Promise<Uint32Array> {
    const needle = q.query.toLowerCase();
    if (needle === '') return new Uint32Array(0);
    throwIfAborted(signal);
    const search = new Search(reader, q, needle, signal);
    // A column that can't show the query is neither read nor searched.
    const read: number[] = [];
    const scans: ColumnScan[] = [];
    for (const ci of new Set(q.columns)) {
        const col = reader.schema.columns[ci];
        const scan = col && columnScan(search, ci, col);
        if (scan) { read.push(ci); scans.push(scan); }
    }
    if (scans.length === 0) return new Uint32Array(0);
    const nrow = reader.nrow;
    const hit = new Uint8Array(nrow);
    // Batches without a candidate row are never read.
    let wi = 0;
    const want = within
        ? (start: number, end: number) => {
            while (wi < within.length && within[wi] < start) wi++;
            return wi < within.length && within[wi] < end;
        }
        : undefined;
    let rows = new Int32Array(0);
    for await (const { batch, start, length } of iterateBatches(reader, read, signal, want)) {
        if (rows.length < length) rows = new Int32Array(length);
        let n = 0;
        if (within) {
            for (let i = wi; i < within.length && within[i] < start + length; i++) rows[n++] = within[i] - start;
        } else {
            for (; n < length; n++) rows[n] = n;
        }
        // Every candidate matches, except those left at the end.
        for (let i = 0; i < n; i++) hit[start + rows[i]] = 1;
        for (let k = 0; k < scans.length && n > 0; k++) {
            n = scans[k](batch.getChildAt(read[k]), rows, n);
            throwIfAborted(signal);
        }
        for (let i = 0; i < n; i++) hit[start + rows[i]] = 0;
    }
    let count = 0;
    for (let i = 0; i < nrow; i++) count += hit[i];
    const out = new Uint32Array(count);
    let j = 0;
    for (let i = 0; i < nrow; i++) if (hit[i]) out[j++] = i;
    return out;
}

/** Map source rows (ascending) to display positions (ascending) under
 *  `perm`, the effective permutation (`undefined` ⇔ natural order). */
export function toDisplayPositions(sourceRows: Uint32Array, perm: Uint32Array | undefined, nrow: number): Uint32Array {
    if (!perm) return sourceRows;
    const mark = new Uint8Array(nrow);
    for (let i = 0; i < sourceRows.length; i++) mark[sourceRows[i]] = 1;
    let count = 0;
    for (let p = 0; p < perm.length; p++) count += mark[perm[p]];
    const out = new Uint32Array(count);
    let j = 0;
    for (let p = 0; p < perm.length; p++) if (mark[perm[p]]) out[j++] = p;
    return out;
}

/** Formatted dates remembered per column: the few that repeat, such as
 *  `9999-12-31` for "no end date", not a column of distinct ones. */
const MEMO_MAX = 1000;
/** Formatted cells between two looks at the cancel flag. */
const PAUSE_CELLS = 1024;

/** What every column of one search shares. */
class Search {
    /** A missing cell shows the query. */
    readonly naHit: boolean;
    readonly text: TextQuery;
    /** Undefined when no four-digit-year date-time can show the query. */
    readonly time: TimeQuery | undefined;
    private cells = 0;

    constructor(
        readonly reader: ArrowSliceReader,
        readonly q: FindQuery,
        readonly needle: string,
        private readonly signal: AbortSignal | undefined,
    ) {
        this.text = new TextQuery(needle);
        this.time = TimeQuery.parse(needle);
        this.naHit = this.shows('NA');
    }

    /** Whether displayed text contains the query. */
    shows(text: string): boolean {
        return this.text.matches(text);
    }

    /** Called once per formatted cell, the slow part of a search: the worker
     *  reads the cancel flag while it runs. */
    readonly pauseCell = (): void => {
        if (++this.cells % PAUSE_CELLS === 0) throwIfAborted(this.signal);
    };

    readonly pause = (): void => throwIfAborted(this.signal);
}

/** Searches one column's chunk of a batch: drops the rows of `rows[0, n)`
 *  that show the query, keeps the order of the others, and returns how many
 *  are left. */
type ColumnScan = (child: any, rows: Int32Array, n: number) => number;

/** Whether one cell shows the query, by formatting it. */
type CellTester = (child: any, row: number) => boolean;

/** The scan for one column, or undefined when none of its cells can show
 *  the query. */
function columnScan(search: Search, ci: number, col: ColumnSchema): ColumnScan | undefined {
    const t = col.arrowType;
    const test = cellTester(search, ci, col);
    const byCell: ColumnScan = (child, rows, n) => {
        let kept = 0;
        for (let k = 0; k < n; k++) if (!test(child, rows[k])) rows[kept++] = rows[k];
        return kept;
    };
    let scan: ColumnScan | undefined;
    if (t.startsWith('Dictionary')) scan = factorScan(search, search.reader.dictionaryVector(ci)?.length ?? 0, test);
    else if (t === 'Bool') scan = logicalScan(search);
    else if (/^(Float(32|64)|Int(8|16|32))$/.test(t)) scan = numberScan(search, col, test);
    else if (t === 'Int64' && !col.valueLabels) scan = int64Scan(search, col, test);
    else if (t === 'Date32<DAY>') scan = dateScan(search, test);
    else if (t.startsWith('Timestamp')) scan = timestampScan(search, col, test);
    else if (t === 'Utf8' && !col.valueLabels) scan = textScan(search, byCell);
    // Labelled strings, and types R's writer never makes.
    else return byCell;
    if (!scan) return undefined;
    // These read the chunk's arrays directly, as one unsliced piece.
    const direct = scan;
    return (child, rows, n) =>
        (child.data.length === 1 && child.data[0].offset === 0 ? direct : byCell)(child, rows, n);
}

/** Drops the missing rows when a missing cell shows the query; for a column
 *  whose values can't. */
function missingScan(search: Search): ColumnScan | undefined {
    if (!search.naHit) return undefined;
    return (child, rows, n) => {
        const data = child.data[0];
        if (data.nullCount === 0) return n;
        let kept = 0;
        for (let k = 0; k < n; k++) if (!isNullAt(data, rows[k])) rows[kept++] = rows[k];
        return kept;
    };
}

function textScan(search: Search, byCell: ColumnScan): ColumnScan {
    return (child, rows, n) => (TextQuery.canScan(child.data[0])
        ? search.text.scan(child, rows, n, search.naHit, search.pause)
        : byCell(child, rows, n));
}

/** Each level is formatted once. */
function factorScan(search: Search, levels: number, test: CellTester): ColumnScan {
    /** By code: 1 shows the query, 2 doesn't, 0 not tested yet. */
    const verdict = new Uint8Array(levels);
    return (child, rows, n) => {
        const data = child.data[0];
        const codes = data.values;
        const hasNulls = data.nullCount !== 0;
        let kept = 0;
        for (let k = 0; k < n; k++) {
            const r = rows[k];
            let hit = search.naHit;
            if (!hasNulls || !isNullAt(data, r)) {
                const code = codes[r];
                let v = verdict[code];
                // Undefined for a code without a level: tested every time.
                if (!v) verdict[code] = v = test(child, r) ? 1 : 2;
                hit = v === 1;
            }
            if (!hit) rows[kept++] = r;
        }
        return kept;
    };
}

function logicalScan(search: Search): ColumnScan | undefined {
    const yes = search.shows('TRUE'), no = search.shows('FALSE');
    if (!yes && !no) return missingScan(search);
    return (child, rows, n) => {
        const data = child.data[0];
        const bits = data.values as Uint8Array;
        const hasNulls = data.nullCount !== 0;
        let kept = 0;
        for (let k = 0; k < n; k++) {
            const r = rows[k];
            const hit = hasNulls && isNullAt(data, r) ? search.naHit
                : (bits[r >> 3] >> (r & 7)) & 1 ? yes : no;
            if (!hit) rows[kept++] = r;
        }
        return kept;
    };
}

/** Doubles and integers up to 32 bits, value labels included. */
function numberScan(search: Search, col: ColumnSchema, test: CellTester): ColumnScan | undefined {
    const { needle, q, naHit } = search;
    const labels = q.labelsOn && col.valueLabels ? labelHits(search, col.valueLabels) : undefined;
    const canShow = numberCanShow(col, q.formatOn, needle);
    const nan = search.shows('NaN'), inf = search.shows('Inf'), negInf = search.shows('-Inf');
    const anyLabel = labels !== undefined && [...labels.values()].includes(true);
    const anyWord = col.arrowType.startsWith('Float') && (nan || inf || negInf);
    if (!canShow && !anyLabel && !anyWord) return missingScan(search);
    const number = new NumberQuery(col, q, needle);
    return (child, rows, n) => {
        const data = child.data[0];
        const values = data.values as ArrayLike<number>;
        const hasNulls = data.nullCount !== 0;
        let kept = 0;
        for (let k = 0; k < n; k++) {
            const r = rows[k];
            const x = values[r];
            let hit: boolean | undefined;
            if (hasNulls && isNullAt(data, r)) hit = naHit;
            else if (x - x !== 0) hit = x !== x ? nan : x > 0 ? inf : negInf;
            else {
                hit = labels?.get(x);
                if (hit === undefined) hit = canShow ? number.test(x) ?? test(child, r) : false;
            }
            if (!hit) rows[kept++] = r;
        }
        return kept;
    };
}

/** Whether the label of each labelled number shows the query. Labels are
 *  looked up by `String(value)`, so a key no number prints (`1e+05`, `1.0`)
 *  labels nothing. */
function labelHits(search: Search, valueLabels: Record<string, string>): Map<number, boolean> {
    const hits = new Map<number, boolean>();
    for (const [key, label] of Object.entries(valueLabels)) {
        const x = Number(key);
        if (String(x) === key) hits.set(x, search.shows(String(label)));
    }
    return hits;
}

/** 64-bit integers without value labels show their exact digits. */
function int64Scan(search: Search, col: ColumnSchema, test: CellTester): ColumnScan | undefined {
    if (!/^-?[0-9]*$/.test(search.needle)) return missingScan(search);
    // Digits, whatever Format says.
    const number = new NumberQuery(col, { formatOn: false, digits: 0 }, search.needle);
    return (child, rows, n) => {
        const data = child.data[0];
        const words = halves(data.values);
        const hasNulls = data.nullCount !== 0;
        let kept = 0;
        for (let k = 0; k < n; k++) {
            const r = rows[k];
            const hit = hasNulls && isNullAt(data, r) ? search.naHit
                // Past 1e15, and so past the exact doubles, it isn't decided.
                : number.test(toDouble(words, r)) ?? test(child, r);
            if (!hit) rows[kept++] = r;
        }
        return kept;
    };
}

/** An int64 array's 32-bit halves, low first. Reading a `bigint` per row
 *  allocates. */
function halves(values: BigInt64Array): Int32Array {
    return new Int32Array(values.buffer, values.byteOffset, values.length * 2);
}

/** The int64 at `row` as a double: exact under 2^53. */
function toDouble(words: Int32Array, row: number): number {
    return words[2 * row + 1] * 4_294_967_296 + (words[2 * row] >>> 0);
}

/** Days past ±1e8 (`Date`'s range) show {@link OUT_OF_RANGE_TEXT}. */
const MAX_DAY = 100_000_000;

function dateScan(search: Search, test: CellTester): ColumnScan | undefined {
    const outOfRange = search.shows(OUT_OF_RANGE_TEXT);
    const canShow = /^[-0-9]*$/.test(search.needle);
    if (!canShow && !outOfRange) return missingScan(search);
    const { time } = search;
    const farDays = new Map<number, boolean>();
    return (child, rows, n) => {
        const data = child.data[0];
        const days = data.values as Int32Array;
        const hasNulls = data.nullCount !== 0;
        let kept = 0;
        for (let k = 0; k < n; k++) {
            const r = rows[k];
            const day = days[r];
            const hit = hasNulls && isNullAt(data, r) ? search.naHit
                : Math.abs(day) > MAX_DAY ? outOfRange
                    : canShow && (time?.showsDate(day) ?? memo(farDays, day, () => test(child, r)));
            if (!hit) rows[kept++] = r;
        }
        return kept;
    };
}

function timestampScan(search: Search, col: ColumnSchema, test: CellTester): ColumnScan | undefined {
    const { time } = search;
    // Years outside 0000 to 9999 have other shapes but the same characters.
    const canShow = /^[-0-9: .]*$/.test(search.needle);
    if (!canShow && !search.shows(OUT_OF_RANGE_TEXT)) return missingScan(search);
    const clock = ZoneClock.of(col.timeZone ?? 'UTC');
    /** Whether the instant shows the query; undefined to format it. */
    const quick = (us: number): boolean | undefined => {
        if (!canShow) return Math.abs(us) < MAX_DAY * 86_400e6 ? false : undefined;
        const utc = Math.floor(us / 1e6);
        // Undefined well before 2^53 µs (year 2255), where `us` stops being
        // exact.
        const shift = clock.shift(utc);
        if (shift === undefined) return undefined;
        if (!time) return false;
        const micros = us - utc * 1e6;
        const digits = col.subsecondDigits ?? subsecondDigitsOf(Math.floor(micros / 1000), micros % 1000);
        return time.test(utc + shift, micros, digits);
    };
    const formatted = new Map<bigint, boolean>();
    return (child, rows, n) => {
        const data = child.data[0];
        const values = data.values as BigInt64Array;
        const words = halves(values);
        const hasNulls = data.nullCount !== 0;
        let kept = 0;
        for (let k = 0; k < n; k++) {
            const r = rows[k];
            const hit = hasNulls && isNullAt(data, r) ? search.naHit
                : quick(toDouble(words, r)) ?? memo(formatted, values[r], () => test(child, r));
            if (!hit) rows[kept++] = r;
        }
        return kept;
    };
}

function memo<K>(seen: Map<K, boolean>, key: K, test: () => boolean): boolean {
    let hit = seen.get(key);
    if (hit === undefined) {
        hit = test();
        if (seen.size < MEMO_MAX) seen.set(key, hit);
    }
    return hit;
}

/** The definition of a match: format the cell as the grid does and look for
 *  the query. A string is searched whole, past what its cell shows. */
function cellTester(search: Search, ci: number, col: ColumnSchema): CellTester {
    const { q, reader } = search;
    const opts = { labelsOn: q.labelsOn, formatOn: q.formatOn, digits: q.digits };
    const t = col.arrowType;
    if (t.startsWith('Dictionary')) {
        let levels = col.dictionary;
        if (!levels && typeof reader.dictionaryVector === 'function') {
            const vec = reader.dictionaryVector(ci);
            if (vec) {
                levels = [];
                for (let d = 0; d < vec.length; d++) {
                    const v = vec.get(d);
                    levels.push(v === null || v === undefined ? '' : String(v));
                }
            }
        }
        return (child, r) => {
            search.pauseCell();
            const cell = encodeArrowCell(child, r, t);
            const resolvedLabel = typeof cell === 'number' ? levels?.[cell] : undefined;
            return search.shows(formatCell(cell, col, levels, { ...opts, resolvedLabel }).text);
        };
    }
    const isText = (t === 'Utf8' || t === 'LargeUtf8') && !col.valueLabels;
    return (child, r) => {
        search.pauseCell();
        if (isText) {
            const v = child.get(r);
            return v === null || v === undefined ? search.naHit : search.shows(String(v));
        }
        return search.shows(formatCell(encodeArrowCell(child, r, t), col, undefined, opts).text);
    };
}
