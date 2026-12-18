// Input generators for proving a linear-time rewrite of a regex matches the
// same strings as the original pattern, which the test keeps as an oracle.

/** Every string over `alphabet` (single characters or tokens) of up to `max_len` items, shortest first. */
export function all_strings(alphabet: readonly string[], max_len: number): string[] {
    const out = [''];
    let layer = [''];
    for (let n = 1; n <= max_len; n++) {
        const next: string[] = [];
        for (const prefix of layer) {
            for (const item of alphabet) next.push(prefix + item);
        }
        out.push(...next);
        layer = next;
    }
    return out;
}

/** `count` reproducible random strings of up to `max_len` items drawn from `alphabet`. */
export function random_strings(
    seed: number,
    count: number,
    alphabet: readonly string[],
    max_len: number,
): string[] {
    // mulberry32
    let state = seed >>> 0;
    const next = (): number => {
        state = (state + 0x6d2b79f5) >>> 0;
        let t = state;
        t = Math.imul(t ^ (t >>> 15), t | 1);
        t ^= t + Math.imul(t ^ (t >>> 7), t | 61);
        return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
    };
    const out: string[] = [];
    for (let i = 0; i < count; i++) {
        const len = Math.floor(next() * (max_len + 1));
        let s = '';
        for (let j = 0; j < len; j++) s += alphabet[Math.floor(next() * alphabet.length)];
        out.push(s);
    }
    return out;
}

/** Inputs where `actual` and `expected` disagree, as JSON for a readable failure. */
export function disagreements<T>(
    inputs: readonly string[],
    actual: (s: string) => T,
    expected: (s: string) => T,
    limit = 10,
): { input: string; actual: string; expected: string }[] {
    const out: { input: string; actual: string; expected: string }[] = [];
    for (const input of inputs) {
        const a = JSON.stringify(actual(input));
        const e = JSON.stringify(expected(input));
        if (a !== e) {
            out.push({ input, actual: a, expected: e });
            if (out.length >= limit) break;
        }
    }
    return out;
}

/** Run `f` and return its result with the elapsed wall time in milliseconds. */
export function timed<T>(f: () => T): { result: T; ms: number } {
    const start = performance.now();
    const result = f();
    return { result, ms: performance.now() - start };
}
