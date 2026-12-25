/**
 * One filter over one column, a record batch at a time (`filter.ts`).
 *
 * {@link ColumnScan} reads a chunk's typed arrays once and writes 1 or 0 for
 * every row straight into the filter's mask. apache-arrow's `Vector.get`
 * costs a call, a validity check and often a `bigint` or a decoded string per
 * cell, so it is only the fallback, for column types R's writer never makes.
 * No array of a column's values outlives its batch.
 *
 * **`ColumnTest.value` is the definition.** It takes a present value as `get`
 * returns it. `numbers` and `text` are shortcuts that must agree with it, and
 * `tests/bun/data-viewer-filter-equivalence.test.ts` compares every column
 * type and predicate with reading each cell through `get`.
 *
 * A missing value is a null (validity bit, a null factor level or a code
 * without a level) or, in a Float column, NaN.
 */
import { TimeUnit, Type } from 'apache-arrow';
import type { ArrowSliceReader } from './arrow-reader';
import { TextScan } from './filter-text';
import type { TextTest } from './filter-text';

/** Which doubles to keep: those in an interval or a list, or (`keep` false)
 *  the others. Only asked about numbers that aren't NaN. */
export type NumberTest = { keep: boolean } & (
    | { lo: number; hi: number; loOpen: boolean; hiOpen: boolean }
    | { oneOf: readonly number[] }
);

/** What a filter asks of a column. */
export type ColumnTest = {
    /** The answer for one present value, as apache-arrow's `get` returns it.
     *  A factor gives its level, and the level's code. */
    value: (v: any, code?: number) => boolean;
    /** The same answer for a value of a number, date or date-time column. */
    numbers?: NumberTest;
    /** The same answer for a value of a text column, from its bytes. */
    text?: Omit<TextTest, 'value'>;
};

/** Past this many entries a list of numbers is looked up in a `Set`. */
const MAX_COMPARED = 8;

/** Codes of {@link ColumnScan}'s level table. */
const LEVEL_MISSING = 2;

export class ColumnScan {
    private readonly isFloat: boolean;
    private readonly textScan: TextScan;
    private readonly wanted: Set<number> | undefined;
    /** Per factor level: 1 keep, 0 drop, {@link LEVEL_MISSING}. */
    private levels: Uint8Array | undefined;
    /** Room for a batch of converted numbers. */
    private scratch = new Float64Array(0);

    /**
     * @param missing  what a missing row gets
     * @param pause    called now and then; throws to cancel
     */
    constructor(
        private readonly reader: ArrowSliceReader,
        private readonly columnIndex: number,
        private readonly test: ColumnTest,
        private readonly missing: 0 | 1,
        pause: () => void,
    ) {
        this.isFloat = reader.schema.columns[columnIndex].arrowType.startsWith('Float');
        this.textScan = new TextScan({ value: test.value, ...test.text }, pause);
        const { numbers } = test;
        if (numbers && 'oneOf' in numbers && numbers.oneOf.length > MAX_COMPARED) this.wanted = new Set(numbers.oneOf);
    }

    /** Fill `pass` with the answers for `child`, a one-chunk vector of
     *  `length` rows. */
    scan(child: any, length: number, pass: Uint8Array): void {
        const data = child.data[0];
        const { value } = this.test;
        const { typeId, bitWidth } = data.type;
        const { values } = data;
        if (typeId === Type.Dictionary) {
            this.scanCodes(data, length, pass);
        } else if (typeId === Type.Bool) {
            const yes = value(true) ? 1 : 0, no = value(false) ? 1 : 0;
            for (let r = 0, at = data.offset; r < length; r++, at++) pass[r] = (values[at >> 3] >> (at & 7)) & 1 ? yes : no;
        } else if (typeId === Type.Int && bitWidth === 64) {
            for (let r = 0; r < length; r++) pass[r] = value(values[r]) ? 1 : 0;
        } else if (typeId === Type.Utf8 || typeId === Type.LargeUtf8) {
            if (!this.textScan.scan(child, length, pass)) return this.scanCells(child, length, pass);
        } else {
            const numbers = this.numbers(data, length);
            if (!numbers) return this.scanCells(child, length, pass);
            this.scanNumbers(numbers, length, pass);
        }
        overlayNulls(data, length, this.missing, pass);
    }

    /** The slow way, for any column type. */
    private scanCells(child: any, length: number, pass: Uint8Array): void {
        const { missing, isFloat } = this;
        const { value } = this.test;
        for (let r = 0; r < length; r++) {
            const v = child.get(r);
            pass[r] = v === null || v === undefined || (isFloat && Number.isNaN(v)) ? missing : value(v) ? 1 : 0;
        }
    }

    private scanCodes(data: any, length: number, pass: Uint8Array): void {
        const levels = this.levels ??= this.levelTable();
        const { missing } = this;
        const codes = data.values;
        for (let r = 0; r < length; r++) {
            const p = levels[Number(codes[r])] ?? LEVEL_MISSING;
            pass[r] = p === LEVEL_MISSING ? missing : p;
        }
    }

    private levelTable(): Uint8Array {
        const dict = this.reader.dictionaryVector(this.columnIndex);
        const table = new Uint8Array(dict?.length ?? 0);
        for (let code = 0; code < table.length; code++) {
            const level = dict.get(code);
            table[code] = level === null || level === undefined ? LEVEL_MISSING : this.test.value(level, code) ? 1 : 0;
        }
        return table;
    }

    /** `x` holds no NaN unless this is a Float column, where it is missing. */
    private scanNumbers(x: Float64Array, length: number, pass: Uint8Array): void {
        const { missing, wanted } = this;
        const { numbers, value } = this.test;
        if (!numbers) {
            for (let r = 0; r < length; r++) pass[r] = x[r] !== x[r] ? missing : value(x[r]) ? 1 : 0;
            return;
        }
        const hit = numbers.keep ? 1 : 0, miss = 1 - hit;
        if (wanted) {
            for (let r = 0; r < length; r++) pass[r] = x[r] !== x[r] ? missing : wanted.has(x[r]) ? hit : miss;
        } else if ('oneOf' in numbers) {
            const list = Float64Array.from(numbers.oneOf);
            for (let r = 0; r < length; r++) {
                const v = x[r];
                let p = v !== v ? missing : miss;
                for (let k = 0; k < list.length; k++) if (v === list[k]) p = hit;
                pass[r] = p;
            }
        } else {
            const { lo, hi, loOpen, hiOpen } = numbers;
            for (let r = 0; r < length; r++) {
                const v = x[r];
                pass[r] = v !== v ? missing
                    : (loOpen ? v > lo : v >= lo) && (hiOpen ? v < hi : v <= hi) ? hit : miss;
            }
        }
    }

    /** The chunk's values as `get` returns them, when those are numbers in a
     *  layout this reads. Dates and date-times are in milliseconds. */
    private numbers(data: any, length: number): Float64Array | undefined {
        const { type, values } = data;
        if (type.typeId === Type.Float) {
            // Not Float16, stored as Uint16.
            if (values instanceof Float64Array) return values;
            return values instanceof Float32Array ? this.converted(values, length) : undefined;
        }
        if (type.typeId === Type.Int) return this.converted(values, length);
        const out = this.room(length);
        if (type.typeId === Type.Date && values instanceof Int32Array) {
            for (let r = 0; r < length; r++) out[r] = values[r] * 86_400_000;
            return out;
        }
        if (!(values instanceof BigInt64Array)) return undefined;
        if (type.typeId === Type.Timestamp && type.unit === TimeUnit.MICROSECOND) {
            microsToMs(values, length, out);
            return out;
        }
        const ms = type.typeId === Type.Date ? 1 : type.typeId === Type.Timestamp ? MS_PER_UNIT[type.unit] : undefined;
        if (ms === undefined) return undefined;
        for (let r = 0; r < length; r++) {
            out[r] = ms >= 1 ? Number(values[r]) * ms
                : Number(values[r] / 1_000_000n) + Number(values[r] % 1_000_000n) / 1_000_000;
        }
        return out;
    }

    private converted(values: ArrayLike<number> & { subarray(from: number, to: number): ArrayLike<number> }, length: number): Float64Array {
        const out = this.room(length);
        out.set(values.subarray(0, length));
        return out;
    }

    private room(length: number): Float64Array {
        if (this.scratch.length < length) this.scratch = new Float64Array(length);
        return this.scratch;
    }
}

const MS_PER_UNIT: Record<number, number> = {
    [TimeUnit.SECOND]: 1000,
    [TimeUnit.MILLISECOND]: 1,
    [TimeUnit.NANOSECOND]: 1e-6,
};

const TWO_32 = 4_294_967_296;

/**
 * Microseconds to milliseconds as apache-arrow's `get` converts them, the
 * whole milliseconds and the rest (both toward zero) each as a double:
 * `Number(us / 1000n) + Number(us % 1000n) / 1000`. This works on each
 * integer's two halves, without a `bigint` per value.
 *
 * `get` throws past 2^53 ms (the year 287396). Here such an instant is
 * rounded instead, which leaves it on the right side of every bound a filter
 * can have: none is past 8.64e15 ms, the last a `Date` holds.
 */
export function microsToMs(us: BigInt64Array, length: number, out: Float64Array): void {
    const halves = new Int32Array(us.buffer, us.byteOffset, length * 2);
    for (let r = 0; r < length; r++) {
        const high = halves[2 * r + 1];
        // us = 1000 * thousands * 2^32 + rest, with 0 <= rest < 1000 * 2^32.
        const thousands = Math.floor(high / 1000);
        const rest = (high - thousands * 1000) * TWO_32 + (halves[2 * r] >>> 0);
        let quotient = Math.floor(rest / 1000);
        let micros = rest - quotient * 1000;
        if (high < 0 && micros > 0) { quotient += 1; micros -= 1000; }
        out[r] = (thousands * TWO_32 + quotient) + micros / 1000;
    }
}

/** Overwrite `pass` with `missing` where the validity bitmap has a null. */
function overlayNulls(data: any, length: number, missing: 0 | 1, pass: Uint8Array): void {
    const bits = data.nullBitmap as Uint8Array | undefined;
    if (!bits || bits.length === 0 || data.nullCount === 0) return;
    const offset: number = data.offset;
    for (let r = 0; r < length; r++) {
        const at = offset + r;
        const byte = bits[at >> 3];
        if (byte === 0xff && (at & 7) === 0) { r += 7; continue; }
        if (((byte >> (at & 7)) & 1) === 0) pass[r] = missing;
    }
}
