/**
 * Filter engine for the data viewer. Produces a Uint32Array of surviving
 * row indices from a FilterState evaluated against an open
 * ArrowSliceReader.
 *
 * Invariants:
 *   - **Empty / all-disabled state**: returns undefined so the panel
 *     can skip filter storage entirely.
 *   - **Cross-entry AND**: enabled entries are intersected on a row
 *     mask; disabled entries are ignored.
 *   - **WYSIWYG label routing (factors & value-labelled strings)**: when
 *     `labelsOn` is true, factor and value-labelled *string* columns evaluate
 *     `setIn` / `setNotIn` against the displayed label string; when false,
 *     against the underlying code / string value.
 *   - **Labelled-numeric set membership is code-based**: a numeric column
 *     carrying `valueLabels` always matches `setIn` / `setNotIn` against the
 *     underlying numeric code, ignoring `labelsOn` (the popover stores codes;
 *     labels are display-only). This is intentionally NOT WYSIWYG so the
 *     filter survives a Labels toggle.
 *   - **Format independence**: digits / formatOn never affects the
 *     row index. Numeric predicates always match against the raw
 *     double.
 *   - **Int64 / Uint64 are exact**: a numeric predicate on such a column
 *     compares the stored integer with the bound's real value
 *     ({@link int64Intervals}); a bound a double can't hold arrives as
 *     decimal text (`NumBound`), fraction and exponent included, and is
 *     read digit by digit. Nothing is rounded to double, so `= 2^53`
 *     does not keep 2^53 + 1 and `< 2^53 + 0.5` keeps 2^53. Histogram bins are assigned the
 *     same way (`histograms.ts` `binIndex`), so a brush still filters to
 *     the rows its bars count.
 *   - **NA / NaN semantics**: missing rows fail any predicate unless
 *     `includeMissing` is true on that entry, in which case the entry
 *     passes for missing rows regardless of predicate value. The two
 *     missingness predicates ignore `includeMissing`: `isEmpty` always
 *     keeps missing rows and `isNotEmpty` always drops them (a seeded or
 *     restored entry can carry the flag even though the UI hides it).
 *
 * Performance:
 *   - Row mask is a `Uint8Array(nrow)`; final compaction to
 *     `Uint32Array` is O(nrow).
 *   - An entry reads its column once, a record batch at a time (same
 *     iterator the sort engine uses), and keeps nothing but the mask.
 *     This file turns a predicate into a {@link ColumnTest}; `filter-scan.ts`
 *     applies it to the batch's typed arrays, and `filter-text.ts` to the
 *     bytes of a string column.
 *   - A factor's predicate is evaluated once per level. A string column's is
 *     answered from its bytes where possible, else once per distinct value.
 */

import type { ArrowSliceReader, ColumnSchema } from './arrow-reader';
import type { FilterEntry, FilterPredicate, FilterState } from './messages';
import { iterateBatches } from './batch-iter';
import { throwIfAborted } from './abort';
import { zonedTimeToMs } from './display-format';
import { ColumnScan } from './filter-scan';
import type { ColumnTest, NumberTest } from './filter-scan';
import { canRuleOut, isCaseless, utf8Needle } from './filter-text';
import type { TextMatch } from './filter-text';

export type FilterContext = {
    labelsOn: boolean;
    formatOn: boolean;
    digits: number;
};

export async function computeFilteredIndices(
    reader: ArrowSliceReader,
    state: FilterState,
    ctx: FilterContext,
    opts?: { signal?: AbortSignal },
): Promise<Uint32Array | undefined> {
    const active = state.entries.filter(e => e.enabled);
    if (active.length === 0) return undefined;

    let mask: Uint8Array | undefined;
    for (const e of active) {
        const pass = await computeEntryMask(reader, e, ctx, opts);
        if (!mask) mask = pass;
        else for (let i = 0; i < mask.length; i++) mask[i] &= pass[i];
        if (allZero(mask)) break;
    }
    return compact(mask!);
}

/**
 * The pass mask of one entry over every row (1 ⇔ the row passes). The
 * scan worker caches these per entry, so editing one entry of a filter
 * recombines masks instead of re-evaluating the others (F3).
 *
 * An abort is noticed between batches, and between the text blocks of a
 * batch.
 */
export async function computeEntryMask(
    reader: ArrowSliceReader,
    entry: FilterEntry,
    ctx: FilterContext,
    opts?: { signal?: AbortSignal },
): Promise<Uint8Array> {
    const { columnIndex, predicate } = entry;
    const signal = opts?.signal;
    const schema = reader.schema.columns[columnIndex];
    if (!schema) {
        throw new Error(`computeFilteredIndices: unknown columnIndex ${columnIndex}`);
    }
    // isEmpty / isNotEmpty target missingness itself, so includeMissing
    // never applies to them: missing rows always pass isEmpty and always
    // fail isNotEmpty. All other predicates use the entry's flag.
    const missing = predicate.kind === 'isEmpty'
        || (predicate.kind !== 'isNotEmpty' && entry.includeMissing) ? 1 : 0;
    const scan = new ColumnScan(
        reader, columnIndex, testFor(schema, predicate, ctx), missing, () => throwIfAborted(signal),
    );
    const mask = new Uint8Array(reader.nrow);
    for await (const { batch, start, length } of iterateBatches(reader, [columnIndex], signal)) {
        scan.scan(batch.getChildAt(columnIndex), length, mask.subarray(start, start + length));
    }
    return mask;
}

/** Row indices where `mask` is non-zero, ascending. */
export function maskToIndices(mask: Uint8Array): Uint32Array {
    return compact(mask);
}

/** What `predicate` asks of a present value of this column. Missing rows
 *  never reach it. */
function testFor(schema: ColumnSchema, predicate: FilterPredicate, ctx: FilterContext): ColumnTest {
    switch (predicate.kind) {
        case 'isEmpty': return everyValue(false);
        case 'isNotEmpty': return everyValue(true);
        case 'bool': return { value: v => !!v === !!predicate.value };
        case 'numCompare':
        case 'numBetween':
        case 'numNotBetween':
            return isInt64Type(schema.arrowType) ? int64Test(predicate) : numberTest(predicate);
        case 'strCompare':
        case 'strContains':
        case 'strStartsWith':
        case 'strEndsWith':
            return stringTest(predicate);
        case 'strRegex': {
            // NB: the pattern is user-supplied and runs synchronously, once
            // per distinct value. One that backtracks without end (e.g.
            // `(a+)+$`) on a large frame can hold the scan worker; canceling
            // the filter then restarts the worker (`terminateOnCancel` in
            // `worker-engine.ts`).
            let rx: RegExp;
            try {
                rx = new RegExp(predicate.pattern, predicate.caseSensitive ? '' : 'i');
            } catch {
                // Invalid pattern: the chip should already be marked
                // invalid by the webview, but we may still be invoked
                // (e.g. on restore from persistence after a code
                // change). Treat as no-match without throwing.
                return everyValue(false);
            }
            return { value: v => rx.test(String(v)) };
        }
        case 'dateCompare':
        case 'dateBetween':
        case 'dateNotBetween':
            return dateTest(predicate, schema);
        case 'setIn':
        case 'setNotIn':
            return setTest(predicate, schema, ctx);
        default: {
            const _exhaustive: never = predicate;
            throw new Error(`filter: unhandled predicate ${(_exhaustive as { kind: string }).kind}`);
        }
    }
}

/** Keep every present value, or none. */
function everyValue(keep: boolean): ColumnTest {
    return {
        value: () => keep,
        numbers: { keep, lo: -Infinity, hi: Infinity, loOpen: false, hiOpen: false },
        // Every text starts with the empty one.
        text: { match: { where: 'start', needles: [new Uint8Array(0)], fold: false, keep } },
    };
}

type CompareOp = Extract<FilterPredicate, { kind: 'numCompare' }>['op'];
type Interval = { lo: number; hi: number; loOpen: boolean; hiOpen: boolean };

/** `x op v` as an interval; `!=` is outside the one of `=`. */
function compareRange(op: CompareOp, v: number): ColumnTest {
    const all: Interval = { lo: -Infinity, hi: Infinity, loOpen: false, hiOpen: false };
    switch (op) {
        case '=': return rangeTest({ ...all, lo: v, hi: v }, true);
        case '!=': return rangeTest({ ...all, lo: v, hi: v }, false, true);
        case '<': return rangeTest({ ...all, hi: v, hiOpen: true }, true);
        case '<=': return rangeTest({ ...all, hi: v }, true);
        case '>': return rangeTest({ ...all, lo: v, loOpen: true }, true);
        case '>=': return rangeTest({ ...all, lo: v }, true);
    }
}

/**
 * Keep the numbers inside `range`, or (`keep` false) outside it. `nan` is the
 * answer for text that isn't a number, on a column that isn't numeric: every
 * comparison with NaN fails but `!=`.
 */
function rangeTest(range: Interval, keep: boolean, nan = false): ColumnTest {
    const { lo, hi, loOpen, hiOpen } = range;
    return {
        value: v => {
            const x = Number(v);
            if (Number.isNaN(x)) return nan;
            return ((loOpen ? x > lo : x >= lo) && (hiOpen ? x < hi : x <= hi)) === keep;
        },
        numbers: { ...range, keep },
    };
}

function numberTest(p: Extract<FilterPredicate, { kind: 'numCompare' | 'numBetween' | 'numNotBetween' }>): ColumnTest {
    // A bound that isn't a number (a `null` from a lossy transport)
    // matches nothing; comparing with it would coerce it to 0.
    if (p.kind === 'numCompare') {
        const v = numBoundValue(p.value);
        return v === undefined ? everyValue(false) : compareRange(p.op, v);
    }
    const lo = numBoundValue(p.lo), hi = numBoundValue(p.hi);
    if (lo === undefined || hi === undefined) return everyValue(false);
    const between = p.kind === 'numBetween';
    const hiIncl = between ? p.upperInclusive ?? p.inclusive : p.inclusive;
    return rangeTest({ lo, hi, loOpen: !p.inclusive, hiOpen: !hiIncl }, between);
}

/** Exact: the column's integers against the bound's real value. As
 *  doubles, every integer past 2^53 rounds to a neighbour and `= 2^53`
 *  would keep 2^53 + 1 too. */
function int64Test(p: Extract<FilterPredicate, { kind: 'numCompare' | 'numBetween' | 'numNotBetween' }>): ColumnTest {
    const intervals = int64Intervals(p);
    if (intervals.length === 0) return everyValue(false);
    const inA = intervalTest(intervals[0]);
    if (intervals.length === 1) return { value: inA };
    const inB = intervalTest(intervals[1]);
    return { value: v => inA(v) || inB(v) };
}

/** Both sides in milliseconds since the epoch, which is what apache-arrow's
 *  `get` returns for every Date and Timestamp column, whatever the stored
 *  unit (fractional below a millisecond). */
function dateTest(
    p: Extract<FilterPredicate, { kind: 'dateCompare' | 'dateBetween' | 'dateNotBetween' }>, schema: ColumnSchema,
): ColumnTest {
    // Unparseable ISO -> no-match, mirroring the invalid-regex fallback.
    // Without this `!=` would keep every row, since `x !== NaN` is always
    // true. One unparseable bound of two matches nothing either, as in the
    // code Copy as R code writes.
    if (p.kind === 'dateCompare') {
        const v = dateBoundMs(p.value, schema);
        return Number.isFinite(v) ? compareRange(p.op, v) : everyValue(false);
    }
    const lo = dateBoundMs(p.lo, schema), hi = dateBoundMs(p.hi, schema);
    if (!Number.isFinite(lo) || !Number.isFinite(hi)) return everyValue(false);
    return rangeTest({ lo, hi, loOpen: !p.inclusive, hiOpen: !p.inclusive }, p.kind === 'dateBetween');
}

const MATCH_WHERE = {
    strCompare: 'whole', strContains: 'anywhere', strStartsWith: 'start', strEndsWith: 'end',
} as const satisfies Record<string, TextMatch['where']>;

function stringTest(
    p: Extract<FilterPredicate, { kind: 'strCompare' | 'strContains' | 'strStartsWith' | 'strEndsWith' }>,
): ColumnTest {
    const fold = !p.caseSensitive && !isCaseless(p.value);
    const folded = (x: string): string => (fold ? x.toLowerCase() : x);
    const needle = folded(p.value);
    const keep = p.kind === 'strCompare' ? p.op === '=' : p.kind === 'strContains' ? !p.negate : true;
    const value = (v: any): boolean => {
        const hay = folded(String(v));
        switch (p.kind) {
            case 'strCompare': return (hay === needle) === keep;
            case 'strContains': return hay.includes(needle) === keep;
            case 'strStartsWith': return hay.startsWith(needle);
            case 'strEndsWith': return hay.endsWith(needle);
        }
    };
    const bytes = utf8Needle(needle);
    // Ignoring case, only an ASCII needle can be looked for in the bytes.
    if (bytes && (!fold || bytes.length === needle.length)) {
        return { value, text: { match: { where: MATCH_WHERE[p.kind], needles: [bytes], fold, keep } } };
    }
    return { value, text: fold && canRuleOut(needle) ? { unless: { needle, keep: !keep } } : undefined };
}

function setTest(
    p: Extract<FilterPredicate, { kind: 'setIn' | 'setNotIn' }>, schema: ColumnSchema, ctx: FilterContext,
): ColumnTest {
    const keep = p.kind === 'setIn';
    const wanted = new Set(p.values.map(String));
    const t = schema.arrowType;
    if (t.startsWith('Dictionary')) {
        return ctx.labelsOn
            ? { value: level => wanted.has(level) === keep }
            : { value: (_level, code) => wanted.has(String(code)) === keep };
    }

    const labels = schema.valueLabels;
    // Labelled NUMERIC column: always match the underlying numeric code,
    // regardless of the Labels toggle. The popover stores codes (numbers)
    // for these columns; labels are display-only. This makes the filter
    // toggle-independent (flipping Labels never invalidates it).
    const isNumericLabelled = !!labels
        && (t.startsWith('Int') || t.startsWith('Uint') || t.startsWith('Float'));
    if (isInt64Type(t)) {
        // Int64/UInt64, labelled or not: exact, on the integer each
        // value names (Value Counts counts on the bigint and sends
        // values a double can't hold as text; a value edited to
        // `007` is 7, as in the code Copy as R code writes). bit64's
        // range limits labelled codes, as before; an unlabelled column
        // matches any value the file holds (an unsigned one past 2^63).
        const integers = new Set(p.values
            .map(v => (isNumericLabelled && int64SetKey(v) === undefined ? undefined : setValueInteger(v)))
            .filter(v => v !== undefined));
        return { value: v => integers.has(v) === keep };
    }
    if (isNumericLabelled) {
        const codes = new Set(p.values.filter(isNumberLike).map(Number));
        return { value: v => codes.has(Number(v)) === keep, numbers: { oneOf: [...codes], keep } };
    }
    if (labels && ctx.labelsOn) {
        return { value: v => wanted.has(labels[String(v)] ?? String(v)) === keep };
    }
    // A number matches the list entry that spells it, so an entry spelled any
    // other way (`1.0`) matches none.
    const oneOf = [...wanted].filter(s => String(Number(s)) === s).map(Number);
    // An entry that has no bytes to look for may still be a text's.
    const needles = [...wanted].map(utf8Needle);
    return {
        value: v => wanted.has(String(v)) === keep,
        numbers: { oneOf, keep },
        text: needles.every(n => n !== undefined)
            ? { match: { where: 'whole', needles, fold: false, keep } } : undefined,
    };
}

/**
 * A date filter's bound as milliseconds since the epoch (NaN when it
 * doesn't parse), shared with Copy as R code (`r-code.ts`) so the two
 * compare the same instant. On a Timestamp column a date-time without an
 * offset, which is what the popover's `datetime-local` input gives, is a
 * wall-clock time in the zone the grid shows the column in, not in the
 * extension host's zone. Everything else is `Date.parse`: an explicit
 * offset is honored, and a bare date is UTC midnight (what a Date column
 * stores).
 *
 * The pickers write a year past 9999 unsigned (`10000-01-01`), where
 * ECMAScript wants a sign and six digits (`+010000-01-01`); unsigned,
 * `Date.parse` reads the date in the host's zone and rejects the
 * date-time. So a five- or six-digit year is respelled before parsing.
 */
export function dateBoundMs(input: string, col: ColumnSchema): number {
    const iso = input.replace(/^\d{5,6}(?=-\d\d-\d\d(?:T|$))/, year => `+${year.padStart(6, '0')}`);
    const t = iso.indexOf('T');
    if (col.arrowType.startsWith('Timestamp') && t > 0 && !/[zZ+-]/.test(iso.slice(t))) {
        return zonedTimeToMs(iso, col.timeZone ?? 'UTC');
    }
    return Date.parse(iso);
}

/** An Arrow Int64 / Uint64 column (a `bit64::integer64` in R). */
export function isInt64Type(arrowType: string): boolean {
    return /^U?[Ii]nt64$/.test(arrowType);
}

/** A numeric bound as a double: the number itself, or numeric text read
 *  as one. `undefined` when it is no number: a `null` from a lossy
 *  transport (which the host turns into NaN, `nullBoundsToNaN`), NaN,
 *  other text. Infinite bounds stay `±Infinity`. Every caller treats
 *  `undefined` as "matches nothing", as the Int64 path does for NaN. */
export function numBoundValue(b: unknown): number | undefined {
    if (typeof b === 'number') return Number.isNaN(b) ? undefined : b;
    if (typeof b !== 'string' || b.trim() === '') return undefined;
    const n = Number(b);
    return Number.isNaN(n) ? undefined : n;
}

/** Decimal text: a sign, digits with an optional point, an optional
 *  exponent (`-12.50`, `.5`, `1e3`, `2.5E-3`). */
const DECIMAL_TEXT = /^([+-]?)([0-9]*)(?:\.([0-9]*))?(?:[eE]([+-]?[0-9]+))?$/;

/**
 * The exact floor and ceiling of a decimal number written as text, read
 * digit by digit. A double can't stand in: `9007199254740992.5` rounds to
 * 2^53, an integer, before it is ever compared. Past 10^20 in size, which
 * no 64-bit integer reaches, both are `±Infinity`, so the work is bounded
 * however large the exponent. `undefined` when the text is no decimal
 * number.
 */
function decimalFloorCeil(text: string): { floor: bigint | number; ceil: bigint | number } | undefined {
    const m = DECIMAL_TEXT.exec(text);
    if (!m || (m[2] === '' && (m[3] ?? '') === '')) return undefined;
    const negative = m[1] === '-';
    const digits = m[2] + (m[3] ?? '');
    const leadingZeros = /^0*/.exec(digits)![0].length;
    const significant = digits.slice(leadingZeros);
    if (significant === '') return { floor: 0n, ceil: 0n };
    // How many of the significant digits sit before the decimal point
    // (zero or negative for a size below 1).
    const whole = m[2].length - leadingZeros + Number(m[4] ?? 0);
    if (whole > 20) {
        const inf = negative ? -Infinity : Infinity;
        return { floor: inf, ceil: inf };
    }
    const q = whole <= 0 ? 0n : BigInt(significant.slice(0, whole).padEnd(whole, '0'));
    const r = whole <= 0 || /[1-9]/.test(significant.slice(whole)) ? 1n : 0n;
    return negative ? { floor: -q - r, ceil: -q } : { floor: q, ceil: q + r };
}

/** A bound's exact floor and ceiling. Infinite bounds stay `±Infinity`;
 *  `undefined` when the bound is no number, or NaN. */
function boundFloorCeil(b: unknown): { floor: bigint | number; ceil: bigint | number } | undefined {
    if (typeof b === 'string') {
        const exact = decimalFloorCeil(b.trim());
        if (exact) return exact;
    }
    const n = numBoundValue(b);
    if (n === undefined || Number.isNaN(n)) return undefined;
    if (!Number.isFinite(n)) return { floor: n, ceil: n };
    return { floor: BigInt(Math.floor(n)), ceil: BigInt(Math.ceil(n)) };
}

/** A set of integers `{ n : lo ≤ n ≤ hi }`; an absent side is unbounded. */
export type IntInterval = { lo?: bigint; hi?: bigint };

/** The integers `n` with `n op bound`, exactly, as a union of intervals
 *  (`[]` ⇔ none). A fractional bound moves to the nearest integer that
 *  keeps the comparison's meaning (`n >= 2.5` ⇔ `n >= 3`). */
function compareIntervals(op: '=' | '!=' | '<' | '<=' | '>' | '>=', bound: unknown): IntInterval[] {
    const fc = boundFloorCeil(bound);
    if (!fc) return [];
    const { floor, ceil } = fc;
    const from = (x: bigint | number, shift: bigint): IntInterval[] =>
        typeof x === 'bigint' ? [{ lo: x + shift }] : x > 0 ? [] : [{}];
    const upTo = (x: bigint | number, shift: bigint): IntInterval[] =>
        typeof x === 'bigint' ? [{ hi: x + shift }] : x > 0 ? [{}] : [];
    switch (op) {
        case '>=': return from(ceil, 0n);
        case '>': return from(floor, 1n);
        case '<=': return upTo(floor, 0n);
        case '<': return upTo(ceil, -1n);
        case '=': return typeof floor === 'bigint' && floor === ceil ? [{ lo: floor, hi: floor }] : [];
        case '!=': return typeof floor === 'bigint' && floor === ceil
            ? [{ hi: floor - 1n }, { lo: floor + 1n }] : [{}];
    }
}

/**
 * The integers a numeric predicate keeps, as a union of at most two
 * inclusive intervals (`[]` ⇔ none). This is what `num*` filters mean on
 * an Int64 / Uint64 column: the bound's real value against each stored
 * integer, with no rounding to double on either side. Shared by the
 * engine and by Copy as R code (`r-code.ts`), so the two agree.
 *
 * A bound that is no number (a `null` from a lossy transport, NaN)
 * yields `[]` for every operator, `!=` included.
 */
export function int64Intervals(
    p: Extract<FilterPredicate, { kind: 'numCompare' | 'numBetween' | 'numNotBetween' }>,
): IntInterval[] {
    if (p.kind === 'numCompare') return compareIntervals(p.op, p.value);
    if (boundFloorCeil(p.lo) === undefined || boundFloorCeil(p.hi) === undefined) return [];
    if (p.kind === 'numNotBetween') {
        return [
            ...compareIntervals(p.inclusive ? '<' : '<=', p.lo),
            ...compareIntervals(p.inclusive ? '>' : '>=', p.hi),
        ];
    }
    const hiIncl = p.upperInclusive ?? p.inclusive;
    const [a] = compareIntervals(p.inclusive ? '>=' : '>', p.lo);
    const [b] = compareIntervals(hiIncl ? '<=' : '<', p.hi);
    if (!a || !b) return [];
    // `a` is unbounded above and `b` below (or either is everything).
    const lo = a.lo, hi = b.hi;
    if (lo !== undefined && hi !== undefined && lo > hi) return [];
    return [{ ...(lo !== undefined ? { lo } : {}), ...(hi !== undefined ? { hi } : {}) }];
}

function intervalTest({ lo, hi }: IntInterval): (v: bigint) => boolean {
    if (lo !== undefined && hi !== undefined) return lo === hi ? (v) => v === lo : (v) => v >= lo && v <= hi;
    if (lo !== undefined) return (v) => v >= lo;
    if (hi !== undefined) return (v) => v <= hi;
    return () => true;
}

/** The integer a set-filter value names, or undefined when it names
 *  none (or isn't a value at all: a `null` from a lossy transport must
 *  match nothing, not 0). */
function setValueInteger(v: unknown): bigint | undefined {
    if (typeof v === 'number' && Number.isInteger(v)) return BigInt(v);
    if (typeof v === 'string' && /^-?[0-9]+$/.test(v.trim())) return BigInt(v.trim());
    return undefined;
}

/** A set-filter value as an integer64's decimal text, or undefined when
 *  no integer64 can equal it. */
export function int64SetKey(v: unknown): string | undefined {
    const b = setValueInteger(v);
    // No integer64 lies outside ±(2^63 − 1): -2^63 is bit64's NA, and
    // as.integer64() turns it (or anything further out) into NA, which
    // would match the missing rows in R.
    if (b === undefined || b > INT64_MAX || b < -INT64_MAX) return undefined;
    return b.toString();
}
const INT64_MAX = (1n << 63n) - 1n;

/** A set-filter value that reads as a number: a number, or numeric text
 *  (`"Infinity"`, `"3"`). Anything else, `null` included, is not one. */
export function isNumberLike(v: unknown): v is number | string {
    if (typeof v === 'number') return true;
    return typeof v === 'string' && v.trim() !== '' && !Number.isNaN(Number(v));
}

function allZero(m: Uint8Array): boolean {
    for (let i = 0; i < m.length; i++) {
        if (m[i] !== 0) return false;
    }
    return true;
}

function compact(mask: Uint8Array): Uint32Array {
    let count = 0;
    for (let i = 0; i < mask.length; i++) {
        if (mask[i]) count++;
    }
    const out = new Uint32Array(count);
    let j = 0;
    for (let i = 0; i < mask.length; i++) {
        if (mask[i]) out[j++] = i;
    }
    return out;
}
