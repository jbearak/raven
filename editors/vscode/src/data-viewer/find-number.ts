/**
 * Whether a number's displayed text contains a query, decided from its
 * rounded digits instead of formatting it (Find in grid, `find.ts`).
 *
 * This restates what `formatNumber` prints for the common shapes, so it
 * must stay in step with it: `data-viewer-find-equivalence.test.ts`
 * compares the two on random values. It answers only when it is sure and
 * otherwise returns undefined, and the caller formats the cell:
 *
 *   - Whole numbers under 1e15, which print as their digits.
 *   - Fractions printed with a fixed number of decimals, when the value
 *     scaled to a whole number stays under {@link MAX_SCALED} (its rounding
 *     error is then under {@link TIE_MARGIN}) and isn't that close to a
 *     tie. One that rounds to zero prints in scientific: not decided.
 *   - Source formats that are plain decimals (`F8.2`, `%9.2f`). Percent,
 *     thousands, zero-padded and significant-digit formats: not decided.
 */
import type { ColumnSchema } from './arrow-reader';
import { sourceFormat } from './display-format';
import type { NumberFormatSpec } from './display-format';

/** Whole numbers from here on can print an exponent. */
const MAX_WHOLE = 1e15;
const MAX_SCALED = 1e13;
const TIE_MARGIN = 2e-3;
const MAX_DECIMALS = 12;
/** Powers of ten and the digit counts below stay exact in a double. */
const MAX_DIGITS = 15;
const POW10 = Array.from({ length: MAX_DIGITS + 1 }, (_, i) => Number(`1e${i}`));

/** `floor(a / b)` and `a mod b` in floating point are exact here: every
 *  caller keeps `a` under 2^53 and `b` a power of ten up to 1e15. `%` on
 *  doubles is a slow library call. */
function lastDigits(a: number, pow: number): number {
    return a - Math.floor(a / pow) * pow;
}

/** A query made of digits, with an optional leading `-` and one `.`. */
class DigitQuery {
    private constructor(
        private readonly negative: boolean,
        private readonly dot: boolean,
        /** Digits before the `.` (all of them without one): count, value,
         *  and 10^count. */
        private readonly intLen: number,
        private readonly intVal: number,
        private readonly intPow: number,
        /** Digits after the `.`. */
        private readonly fracLen: number,
        private readonly fracVal: number,
        /** The digits before the `.` could be a number's first ones: no
         *  leading zero, except `0` itself. */
        private readonly canLead: boolean,
    ) {}

    /** Undefined when no text of up to 15 digits on either side of the
     *  point can contain `needle`. */
    static parse(needle: string): DigitQuery | undefined {
        const m = /^(-?)([0-9]*)(\.?)([0-9]*)$/.exec(needle);
        if (!m) return undefined;
        const [, sign, int, dot, frac] = m;
        if (int.length > MAX_DIGITS || frac.length > MAX_DIGITS) return undefined;
        return new DigitQuery(
            sign === '-', dot === '.',
            int.length, Number(int), POW10[int.length],
            frac.length, Number(frac),
            int === '0' || /^[1-9]/.test(int),
        );
    }

    /** Whether `[-]w` contains the query, `w` a whole number. */
    inWhole(negative: boolean, w: number): boolean {
        if (this.dot) return false;
        if (this.negative) return negative && this.leads(w);
        return this.within(w);
    }

    /** Whether `[-]w.f` contains the query, `f` printed as exactly
     *  `decimals` digits. */
    inFixed(negative: boolean, w: number, f: number, decimals: number): boolean {
        if (this.dot) {
            if (this.fracLen > decimals) return false;
            if (Math.floor(f / POW10[decimals - this.fracLen]) !== this.fracVal) return false;
            return this.negative ? negative && this.canLead && w === this.intVal : this.ends(w);
        }
        if (this.negative) return negative && this.leads(w);
        if (this.within(w)) return true;
        // Among the decimals, leading zeros included.
        for (let left = decimals - this.intLen, g = f; left >= 0; left--) {
            if (lastDigits(g, this.intPow) === this.intVal) return true;
            g = Math.floor(g / 10);
        }
        return false;
    }

    /** `w` starts with the query's digits (all of them, after a `-`). */
    private leads(w: number): boolean {
        if (this.intLen === 0) return true;
        if (!this.canLead) return false;
        while (w >= this.intPow) w = Math.floor(w / 10);
        return w === this.intVal;
    }

    /** `w` ends with the query's digits. */
    private ends(w: number): boolean {
        return this.hasDigits(w) && lastDigits(w, this.intPow) === this.intVal;
    }

    /** `w` contains the query's digits. */
    private within(w: number): boolean {
        while (this.hasDigits(w)) {
            if (lastDigits(w, this.intPow) === this.intVal) return true;
            if (w < 10) return false;
            w = Math.floor(w / 10);
        }
        return false;
    }

    /** `w` prints at least as many digits as the query has. */
    private hasDigits(w: number): boolean {
        return this.intLen <= 1 || w >= this.intPow / 10;
    }
}

/** Decides the finite numbers of one column (see the module doc). */
export class NumberQuery {
    /** Undefined when no plainly printed number contains the query: it
     *  has an `e`, a `+`, a second `-`, ... */
    private readonly digits: DigitQuery | undefined;
    /** The query can only lie in an exponent, if in a number at all. */
    private readonly notPlain: boolean;
    /** Decimals a fraction prints, or -1 when it prints in full. */
    private readonly decimals: number;
    private readonly pow: number;
    /** Whole numbers print their decimals too (`5.00`). */
    private readonly padded: boolean;
    /** False when the column's format isn't one this decides. */
    private readonly known: boolean;

    constructor(col: ColumnSchema, opts: { formatOn: boolean; digits: number }, needle: string) {
        this.digits = DigitQuery.parse(needle);
        this.notPlain = !/^-?[0-9]*\.?[0-9]*$/.test(needle);
        const spec = opts.formatOn ? sourceFormat(col) : undefined;
        const decimals = !opts.formatOn ? -1
            : spec ? (isPlainDecimals(spec) ? spec.decimals : NaN)
                : col.isInteger ? -1 : opts.digits;
        this.known = Number.isInteger(decimals) && decimals <= MAX_DECIMALS;
        this.decimals = this.known ? decimals : 0;
        this.pow = POW10[Math.max(0, this.decimals)];
        this.padded = spec !== undefined;
    }

    /** Whether finite `x` shows the query; undefined when not decided. */
    test(x: number): boolean | undefined {
        if (!this.known) return undefined;
        const a = Math.abs(x);
        const whole = Math.floor(a) === a;
        if (whole && !this.padded) {
            return a < MAX_WHOLE ? this.digits !== undefined && this.digits.inWhole(x < 0, a) : undefined;
        }
        if (this.decimals < 0) {
            // Printed in full, without an exponent in this range.
            return this.notPlain && a >= 1e-6 && a < 1e21 ? false : undefined;
        }
        const scaled = a * this.pow;
        if (!(scaled < MAX_SCALED)) return undefined;
        const low = Math.floor(scaled);
        const rest = scaled - low;
        if (Math.abs(rest - 0.5) < TIE_MARGIN) return undefined;
        const n = rest > 0.5 ? low + 1 : low;
        if (n === 0 && a !== 0) return undefined;
        if (this.digits === undefined) return false;
        if (this.decimals === 0) return this.digits.inWhole(x < 0, n);
        const w = Math.floor(n / this.pow);
        return this.digits.inFixed(x < 0, w, n - w * this.pow, this.decimals);
    }
}

/** Fixed decimals and nothing else: no scale, separator, prefix or
 *  suffix. */
function isPlainDecimals(spec: NumberFormatSpec): spec is Extract<NumberFormatSpec, { kind: 'fixed' }> {
    return spec.kind === 'fixed' && spec.scale === 1 && !spec.thousands
        && spec.prefix === '' && spec.suffix === '' && spec.negative === 'minus';
}

/** Whether a finite number of the column could show `needle` (lower-cased).
 *  False means no value needs a look: the needle has a character or an
 *  arrangement `formatNumber` never prints there. */
export function numberCanShow(col: ColumnSchema, formatOn: boolean, needle: string): boolean {
    if (!col.arrowType.startsWith('Float')) return /^-?[0-9]*$/.test(needle);
    const spec = formatOn ? sourceFormat(col) : undefined;
    // Any piece of `-1.23e-10`, its exponent included.
    if (spec?.kind !== 'fixed') return /^[-+]?[0-9]*\.?[0-9]*(e[-+]?[0-9]*)?$/.test(needle);
    const chars = `0123456789-.e+,()${spec.prefix}${spec.suffix}`.toLowerCase();
    for (const c of needle) if (!chars.includes(c)) return false;
    return true;
}
