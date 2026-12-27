/**
 * Which rows of an Arrow Utf8 chunk contain a query, ignoring case, without
 * decoding a JS string per row (Find in grid, `find.ts`).
 *
 * A chunk's strings are contiguous bytes, so rows are searched a block at a
 * time: one string per block, and `indexOf` over it. The result is the same
 * as `text.toLowerCase().includes(needle)` on each row:
 *
 *   - **A match belongs to one row.** The offsets say which row a match
 *     starts in; one that runs past that row's end doesn't count.
 *   - **ASCII queries** search the bytes as Latin-1, one character per
 *     byte, so offsets hold and lower-casing keeps every length. In UTF-8 an
 *     ASCII byte is always an ASCII character, even beside invalid bytes.
 *     Two other characters lower-case to ASCII, `İ` (to `i` and a combining
 *     dot) and the Kelvin sign (to `k`): rows holding one are decoded.
 *   - **Other queries** are tested row by row, since case folding can change
 *     a string's length and `Σ` folds by its neighbours. A block is decoded
 *     whole first, only to rule its rows out, and never for a query holding
 *     a sigma (the neighbours differ) or U+FFFD (invalid bytes at a row's
 *     edge can read as a character across it).
 *
 * Blocks are bounded in bytes as well as rows: a chunk of long texts can
 * pass V8's longest string.
 */
import { isAscii } from 'node:buffer';
import { isNullAt } from './sort';

const BLOCK_ROWS = 1024;
const BLOCK_BYTES = 256 * 1024;
/** A block with fewer than one candidate per this many rows is tested row
 *  by row: a refined search has few left. */
const SPARSE = 16;

const KELVIN_BYTES = Buffer.from('\u212A').toString('latin1');
const DOTTED_I_BYTES = Buffer.from('\u0130').toString('latin1');

export class TextQuery {
    private readonly ascii: boolean;
    private readonly fold: boolean;
    private readonly blockRulesOut: boolean;
    /** Byte sequences whose rows need decoding (ASCII queries). */
    private readonly decode: string[] = [];
    /** Per row of the current block: 1 contains the query, 2 decode it. */
    private readonly found = new Uint8Array(BLOCK_ROWS);

    /** @param needle  the query, lower-cased and not empty */
    constructor(private readonly needle: string) {
        this.ascii = isAscii(Buffer.from(needle));
        this.fold = /[a-z]/.test(needle);
        this.blockRulesOut = !/[\u03c3\u03c2\ufffd]/.test(needle);
        if (needle.includes('k')) this.decode.push(KELVIN_BYTES);
        if (needle.includes('i')) this.decode.push(DOTTED_I_BYTES);
    }

    /** Whether {@link scan} can read this chunk: 32-bit offsets, whole. */
    static canScan(data: any): boolean {
        return data.valueOffsets instanceof Int32Array && data.valueOffsets.length > data.length;
    }

    /** Whether one string contains the query. */
    matches(text: string): boolean {
        return text.toLowerCase().includes(this.needle);
    }

    /**
     * Drop the rows of `rows[0, n)` (ascending) whose text contains the
     * query, and the missing ones when `naHit`; return how many are left.
     * `child` is a one-chunk Utf8 vector and `pause` is called between
     * blocks.
     */
    scan(child: any, rows: Int32Array, n: number, naHit: boolean, pause: () => void): number {
        const data = child.data[0];
        const offsets = data.valueOffsets as Int32Array;
        const values = data.values as Uint8Array;
        const buf = Buffer.from(values.buffer, values.byteOffset, values.byteLength);
        const hasNulls = data.nullCount !== 0;
        const { found } = this;
        let kept = 0;
        for (let k = 0; k < n;) {
            const from = rows[k];
            const base = offsets[from];
            let e = k + 1;
            while (e < n && rows[e] < from + BLOCK_ROWS && offsets[rows[e] + 1] - base <= BLOCK_BYTES) e++;
            const to = rows[e - 1] + 1;
            const sparse = (e - k) * SPARSE < to - from || (e - k === 1 && offsets[to] - base > BLOCK_BYTES);
            if (sparse) found.fill(2, 0, to - from);
            else this.search(buf.subarray(base, offsets[to]), offsets, from, to);
            for (; k < e; k++) {
                const r = rows[k];
                const hit = hasNulls && isNullAt(data, r) ? naHit
                    : found[r - from] === 2 ? this.matches(String(child.get(r)))
                        : found[r - from] === 1;
                if (!hit) rows[kept++] = r;
            }
            pause();
        }
        return kept;
    }

    /** Set `found` for rows `[from, to)`, whose text is `bytes`. */
    private search(bytes: Buffer, offsets: Int32Array, from: number, to: number): void {
        const { found, needle } = this;
        found.fill(0, 0, to - from);
        if (this.ascii) {
            const raw = bytes.toString('latin1');
            for (const seq of this.decode) markRows(raw, seq, offsets, from, to, found, 2);
            markRows(this.fold ? raw.toLowerCase() : raw, needle, offsets, from, to, found, 1);
        } else if (!isAscii(bytes) && !(this.blockRulesOut && !this.matches(bytes.toString('utf8')))) {
            found.fill(2, 0, to - from);
        }
    }
}

/** Set `found[r - from]` for each row of `[from, to)` with `seq` in it.
 *  `text` holds those rows, one character per byte. */
function markRows(
    text: string, seq: string, offsets: Int32Array, from: number, to: number, found: Uint8Array, mark: number,
): void {
    const base = offsets[from];
    let r = from;
    for (let at = text.indexOf(seq); at >= 0;) {
        while (offsets[r + 1] - base <= at) r++;
        const end = offsets[r + 1] - base;
        if (at + seq.length <= end) found[r - from] = mark;
        // A later match in this row changes nothing, whichever it was.
        if (++r >= to) return;
        at = text.indexOf(seq, end);
    }
}
