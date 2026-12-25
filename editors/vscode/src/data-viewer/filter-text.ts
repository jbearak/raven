/**
 * Which rows of an Arrow Utf8 chunk pass a filter, decoding as few of them
 * as possible (`filter-scan.ts`).
 *
 * A chunk's strings are contiguous UTF-8 bytes. Most text predicates ask
 * whether a row's bytes equal, start with, end with or contain some other
 * bytes ({@link TextMatch}), and that needs no JS string per row. The answer
 * is the one the decoded text gives:
 *
 *   - **UTF-8 synchronizes itself.** A character's bytes never match in the
 *     middle of another character, even beside invalid bytes.
 *     {@link utf8Needle} refuses the texts this isn't true of: U+FFFD (what
 *     invalid bytes decode to), U+FEFF (dropped at the start of a text) and
 *     half a surrogate pair (no bytes at all).
 *   - **A byte order mark** at the start of a row is dropped when the row is
 *     decoded. Rows with one are decoded, unless the match can sit anywhere
 *     or at the end.
 *   - **Ignoring case**, the needle is ASCII. Two characters outside ASCII
 *     lower-case to it, `İ` (to `i` and a combining dot) and the Kelvin sign
 *     (to `k`); rows where one could matter are decoded.
 *   - **A match belongs to one row.** The offsets say which row it starts
 *     in; one that runs past that row's end doesn't count.
 *
 * Everything else (regexes, value labels, ignoring case beyond ASCII) is
 * asked of the decoded text. A regex or a label lookup is asked once per
 * distinct text, up to {@link MEMO_MAX}.
 *
 * Text is turned into strings a block at a time. Blocks are capped in bytes,
 * not rows: a chunk of long texts can pass V8's longest string.
 */
import { isAscii } from 'node:buffer';

/** Texts are joined into blocks of at most this many bytes. A longer text
 *  is a block of its own. */
const BLOCK_BYTES = 64 * 1024;
/** Past this many list entries, rows are looked up in a set instead of
 *  being compared with each entry. */
const MAX_COMPARED = 16;
/** Distinct texts whose answer is remembered. Past it, a column has too
 *  many distinct values to gain from it. */
const MEMO_MAX = 100_000;

const LATIN1_KELVIN = Buffer.from('\u212A').toString('latin1');
const LATIN1_DOTTED_I = Buffer.from('\u0130').toString('latin1');

/** Where a text must hold one of `needles` (UTF-8) to match. */
export type TextMatch = {
    where: 'anywhere' | 'start' | 'end' | 'whole';
    needles: Uint8Array[];
    /** Ignore case: every needle is then lower-case ASCII. */
    fold: boolean;
    /** Whether matching rows are the ones to keep. */
    keep: boolean;
};

/** What a filter asks of a text. */
export type TextTest = {
    /** The answer for one decoded text. */
    value: (text: string) => boolean;
    /** The same answer, from the bytes. */
    match?: TextMatch;
    /** A lower-cased needle outside ASCII: a text that doesn't contain it
     *  when lower-cased is kept or not as `keep` says. Rules out whole
     *  blocks of rows. */
    unless?: { needle: string; keep: boolean };
};

/** The bytes to look for in place of `text`, or undefined when a row can
 *  hold it without holding its bytes, or the reverse. */
export function utf8Needle(text: string): Uint8Array | undefined {
    const bytes = Buffer.from(text, 'utf8');
    return /[\ufffd\ufeff]/.test(text) || bytes.toString('utf8') !== text ? undefined : new Uint8Array(bytes);
}

/** Whether no other text lower-cases to one that shows `text`, so that case
 *  can be ignored by comparing it as it is: digits, or a script without case.
 *  A combining dot is all that `İ` leaves outside the characters that have an
 *  upper case (the equivalence test looks at every character). */
export function isCaseless(text: string): boolean {
    return text.toLowerCase() === text && text.toUpperCase() === text && !text.includes('\u0307');
}

/** Whether the lower-cased form of a joined block shows what its rows show.
 *  A sigma folds by its neighbours, and invalid bytes at two rows' edges can
 *  join into a character. */
export function canRuleOut(needle: string): boolean {
    return !/[\u03c3\u03c2\ufffd]/.test(needle);
}

/** Row offsets of a Utf8 or LargeUtf8 chunk; undefined for another layout. */
function textOffsets(data: any, length: number): Int32Array | Float64Array | undefined {
    const o = data.valueOffsets;
    if (!(data.values instanceof Uint8Array) || !(o?.length > length)) return undefined;
    if (o instanceof Int32Array) return o;
    return o instanceof BigInt64Array ? Float64Array.from(o.subarray(0, length + 1), Number) : undefined;
}

/** One predicate over a text column, scanned a chunk at a time. */
export class TextScan {
    /** Answers by text, when one costs more than looking it up. */
    private readonly memo: Map<string, boolean> | undefined;
    private readonly match: TextMatch | undefined;
    /** Many whole texts to compare with, as Latin-1 strings of their bytes. */
    private readonly wanted: Set<string> | undefined;

    /** @param pause  called between blocks; throws to cancel */
    constructor(private readonly test: TextTest, private readonly pause: () => void) {
        this.match = test.match;
        if (!test.match && !test.unless) this.memo = new Map();
        if (this.match?.where === 'whole' && this.match.needles.length > MAX_COMPARED) {
            this.wanted = new Set(this.match.needles.map(n => Buffer.from(n).toString('latin1')));
        }
    }

    /**
     * Set `pass[r]` for the rows of `child`, a one-chunk vector. What it
     * says about missing rows means nothing. Returns false, having done
     * nothing, when the chunk's layout isn't one it reads.
     */
    scan(child: any, length: number, pass: Uint8Array): boolean {
        const data = child.data[0];
        const offsets = textOffsets(data, length);
        if (!offsets) return false;
        const values = data.values as Uint8Array;
        const { match } = this;
        if (match && match.where !== 'anywhere' && !this.wanted) {
            this.compare(child, values, offsets, length, match, pass);
            return true;
        }
        const buf = Buffer.from(values.buffer, values.byteOffset, values.byteLength);
        for (let from = 0; from < length;) {
            const base = offsets[from];
            let to = length;
            while (to > from + 1 && offsets[to] - base > BLOCK_BYTES) to = (from + to) >>> 1;
            const bytes = buf.subarray(base, offsets[to]);
            if (!match) this.decode(child, bytes, offsets, from, to, pass);
            else if (this.wanted) this.lookUp(child, bytes, offsets, from, to, match, pass);
            else this.search(child, bytes, offsets, from, to, match, pass);
            this.pause();
            from = to;
        }
        return true;
    }

    /** Rows that start with, end with or equal a needle: a few bytes each. */
    private compare(
        child: any, values: Uint8Array, offsets: Int32Array | Float64Array, length: number, m: TextMatch, pass: Uint8Array,
    ): void {
        const { where, needles, fold } = m;
        const hit = m.keep ? 1 : 0;
        for (let r = 0; r < length; r++) {
            const start = offsets[r], end = offsets[r + 1];
            let found: Found = where !== 'end' && hasByteOrderMark(values, start, end) ? UNSURE : NO;
            for (let k = 0; k < needles.length && found === NO; k++) {
                found = where === 'end'
                    ? endsWith(values, start, end, needles[k], fold)
                    : startsWith(values, start, end, needles[k], fold);
                if (found === YES && where === 'whole' && end - start !== needles[k].length) found = NO;
            }
            pass[r] = found === UNSURE ? this.decoded(child, r) : found === YES ? hit : 1 - hit;
        }
    }

    /** Rows that contain the needle, found in one string per block. */
    private search(
        child: any, bytes: Buffer, offsets: Int32Array | Float64Array, from: number, to: number, m: TextMatch, pass: Uint8Array,
    ): void {
        const needle = Buffer.from(m.needles[0]).toString('latin1');
        const hit = m.keep ? 1 : 0;
        pass.fill(needle === '' ? hit : 1 - hit, from, to);
        if (needle === '') return;
        const text = bytes.toString('latin1');
        eachRowWith(m.fold ? text.toLowerCase() : text, needle, offsets, from, to, r => { pass[r] = hit; });
        const decode = (r: number): void => { pass[r] = this.decoded(child, r); };
        if (m.fold && needle.includes('k')) eachRowWith(text, LATIN1_KELVIN, offsets, from, to, decode);
        if (m.fold && needle.includes('i')) eachRowWith(text, LATIN1_DOTTED_I, offsets, from, to, decode);
    }

    /** Rows that equal one of many texts. */
    private lookUp(
        child: any, bytes: Buffer, offsets: Int32Array | Float64Array, from: number, to: number, m: TextMatch, pass: Uint8Array,
    ): void {
        const text = bytes.toString('latin1');
        const base = offsets[from];
        for (let r = from; r < to; r++) {
            const start = offsets[r] - base, end = offsets[r + 1] - base;
            pass[r] = hasByteOrderMark(bytes, start, end) ? this.decoded(child, r)
                : this.wanted!.has(text.slice(start, end)) === m.keep ? 1 : 0;
        }
    }

    /** Rows that need their text. */
    private decode(
        child: any, bytes: Buffer, offsets: Int32Array | Float64Array, from: number, to: number, pass: Uint8Array,
    ): void {
        const { unless } = this.test;
        const ascii = isAscii(bytes);
        if (unless && (ascii || !bytes.toString('utf8').toLowerCase().includes(unless.needle))) {
            pass.fill(unless.keep ? 1 : 0, from, to);
            return;
        }
        if (!ascii) {
            for (let r = from; r < to; r++) pass[r] = this.decoded(child, r);
            return;
        }
        const { memo } = this;
        const text = bytes.toString('latin1');
        const base = offsets[from];
        for (let r = from; r < to; r++) {
            const row = text.slice(offsets[r] - base, offsets[r + 1] - base);
            const known = memo?.get(row);
            if (known !== undefined) pass[r] = known ? 1 : 0;
            // In the memo a slice would keep its whole block alive, so a text
            // to remember is decoded on its own.
            else pass[r] = memo && memo.size < MEMO_MAX ? this.decoded(child, r) : this.test.value(row) ? 1 : 0;
        }
    }

    private decoded(child: any, r: number): 0 | 1 {
        const text = child.get(r);
        if (typeof text !== 'string') return 0;
        let keep = this.memo?.get(text);
        if (keep === undefined) {
            keep = this.test.value(text);
            if (this.memo && this.memo.size < MEMO_MAX) this.memo.set(text, keep);
        }
        return keep ? 1 : 0;
    }
}

type Found = 0 | 1 | 2;
const NO = 0, YES = 1;
/** The bytes can't tell: decode the row. */
const UNSURE = 2;

function hasByteOrderMark(values: Uint8Array, start: number, end: number): boolean {
    return values[start] === 0xef && end - start >= 3 && values[start + 1] === 0xbb && values[start + 2] === 0xbf;
}

function startsWith(values: Uint8Array, start: number, end: number, needle: Uint8Array, fold: boolean): Found {
    for (let i = 0; i < needle.length; i++) {
        const at = start + i;
        if (at >= end) return NO;
        const b = values[at];
        if (b === needle[i] || (fold && b >= 0x41 && b <= 0x5a && b + 32 === needle[i])) continue;
        return fold && foldsToAscii(values, at, end) ? UNSURE : NO;
    }
    return YES;
}

function endsWith(values: Uint8Array, start: number, end: number, needle: Uint8Array, fold: boolean): Found {
    for (let i = 1; i <= needle.length; i++) {
        const at = end - i;
        if (at < start) return NO;
        const b = values[at], want = needle[needle.length - i];
        if (b === want || (fold && b >= 0x41 && b <= 0x5a && b + 32 === want)) continue;
        // `İ` ends in a combining dot once folded, so only the Kelvin sign
        // can end an ASCII match.
        return fold && b === 0xaa && at - 2 >= start && foldsToAscii(values, at - 2, end) ? UNSURE : NO;
    }
    return YES;
}

/** Whether `İ` or the Kelvin sign starts at `at`. */
function foldsToAscii(values: Uint8Array, at: number, end: number): boolean {
    const b = values[at];
    return (b === 0xc4 && at + 1 < end && values[at + 1] === 0xb0)
        || (b === 0xe2 && at + 2 < end && values[at + 1] === 0x84 && values[at + 2] === 0xaa);
}

/** Call `found` for each row of `[from, to)` that holds `seq`. `text` is
 *  those rows, one character per byte. */
function eachRowWith(
    text: string, seq: string, offsets: Int32Array | Float64Array, from: number, to: number, found: (row: number) => void,
): void {
    const base = offsets[from];
    let r = from;
    for (let at = text.indexOf(seq); at >= 0;) {
        while (offsets[r + 1] - base <= at) r++;
        const end = offsets[r + 1] - base;
        // One that runs into the next row doesn't count, and neither would a
        // later one in this row.
        if (at + seq.length <= end) found(r);
        if (++r >= to) return;
        at = text.indexOf(seq, end);
    }
}
