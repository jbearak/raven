/**
 * The YAML schema and single-document loader Raven used under js-yaml 4,
 * rebuilt on the js-yaml 5 API.
 *
 * js-yaml 4's `JSON_SCHEMA` resolved `~`/`Null`/`TRUE`/`0x1F`/`0b101`/`.inf`
 * (it was the YAML 1.2 core schema under another name). js-yaml 5's
 * `JSON_SCHEMA` is strict JSON, so `knit: ~` would stop being null. Its
 * `CORE_SCHEMA` comes close but differs on numbers: it rejects signed
 * hex/octal and all binary integers, accepts `+.5`/`-.5` as floats, and
 * keeps `-0` negative. The int and float tags below port js-yaml 4's
 * `lib/type/int.js` and `lib/type/float.js` so values match exactly.
 * `legacyMapTag` keeps js-yaml 4's string coercion of complex keys, where
 * the 5.x default map throws. No merge (`<<`) tag, as in 4.x.
 *
 * `parseEventsV4` repairs the two well-formed layouts the 5.x parser
 * rejects and 4.x accepted. Known residual differences, all in malformed or
 * unusual input:
 * - error message wording and positions;
 * - an explicit `!!null ""` (4.x threw, 5.x gives null), and complex keys
 *   over 20 elements or 256 characters, which `legacyMapTag` truncates;
 * - 4.x parser bugs that 5.x fixed: `---x` read as a document marker, a
 *   tag alone on a line dropped (`!!str` then `1` on the next line gave 1),
 *   and top-level block scalars holding only whitespace;
 * - input 4.x accepted and 5.x rejects, as R's yaml also does for the
 *   first: a key right after a closing quote (`"a"name: 1`), an anchor or
 *   tag repeated on the next line, and an empty block scalar whose blank line
 *   is indented past a following comment;
 * - more than 64 lines needing a repair (each repair reparses the input);
 * - input 4.x rejected and 5.x accepts, such as an empty key (`: v`) or an
 *   empty block scalar (`|`).
 */

import * as yaml from 'js-yaml';

const INT_DIGITS: Record<string, RegExp> = { b: /^[01]+$/, x: /^[0-9a-fA-F]+$/, o: /^[0-7]+$/ };

function parseV4Integer(source: string): number {
    let value = source;
    let sign = 1;
    if (value[0] === '-' || value[0] === '+') {
        if (value[0] === '-') sign = -1;
        value = value.slice(1);
    }
    if (value === '0') return 0;
    if (value[0] === '0') {
        if (value[1] === 'b') return sign * parseInt(value.slice(2), 2);
        if (value[1] === 'x') return sign * parseInt(value.slice(2), 16);
        if (value[1] === 'o') return sign * parseInt(value.slice(2), 8);
    }
    return sign * parseInt(value, 10);
}

function resolveV4Integer(source: string): number | typeof yaml.NOT_RESOLVED {
    const unsigned = source[0] === '-' || source[0] === '+' ? source.slice(1) : source;
    if (unsigned === '0') return 0;
    const radix = unsigned[0] === '0' ? INT_DIGITS[unsigned[1]] : undefined;
    const ok = radix ? radix.test(unsigned.slice(2)) : /^[0-9]+$/.test(unsigned);
    if (!ok) return yaml.NOT_RESOLVED;
    const value = parseV4Integer(source);
    return Number.isFinite(value) ? value : yaml.NOT_RESOLVED;
}

const V4_FLOAT_PATTERN =
    /^(?:[-+]?(?:[0-9]+)(?:\.[0-9]*)?(?:[eE][-+]?[0-9]+)?|\.[0-9]+(?:[eE][-+]?[0-9]+)?|[-+]?\.(?:inf|Inf|INF)|\.(?:nan|NaN|NAN))$/;
const V4_FLOAT_SPECIAL_PATTERN = /^(?:[-+]?\.(?:inf|Inf|INF)|\.(?:nan|NaN|NAN))$/;

function resolveV4Float(source: string): number | typeof yaml.NOT_RESOLVED {
    if (!V4_FLOAT_PATTERN.test(source)) return yaml.NOT_RESOLVED;
    if (!Number.isFinite(parseFloat(source)) && !V4_FLOAT_SPECIAL_PATTERN.test(source)) {
        return yaml.NOT_RESOLVED;
    }
    let value = source.toLowerCase();
    const sign = value[0] === '-' ? -1 : 1;
    if (value[0] === '-' || value[0] === '+') value = value.slice(1);
    if (value === '.inf') return sign === 1 ? Number.POSITIVE_INFINITY : Number.NEGATIVE_INFINITY;
    if (value === '.nan') return NaN;
    return sign * parseFloat(value);
}

// Load-only tags: Raven never dumps with this schema.
const v4IntTag = yaml.defineScalarTag('tag:yaml.org,2002:int', {
    implicit: true,
    implicitFirstChars: ['-', '+', ...'0123456789'],
    resolve: resolveV4Integer,
    identify: () => false,
});

const v4FloatTag = yaml.defineScalarTag('tag:yaml.org,2002:float', {
    implicit: true,
    implicitFirstChars: ['-', '+', '.', ...'0123456789'],
    resolve: resolveV4Float,
    identify: () => false,
});

/** js-yaml 4's `JSON_SCHEMA`: null, bool, int, float; no merge, no `!!js/*`. */
export const V4_JSON_SCHEMA = yaml.CORE_SCHEMA.withTags(v4IntTag, v4FloatTag, yaml.legacyMapTag);

/**
 * Parse events, repairing the two layouts js-yaml 4 and R's yaml package
 * (libyaml) accept but js-yaml 5 rejects as "deficient indentation", with
 * no option to relax it:
 *
 * - a continuation line of a quoted scalar or flow collection indented no
 *   deeper than its parent block: `title: "A long\ntitle"`. Indent that line.
 * - a tab separating tokens on the first line of a flow collection in a
 *   block value: `k:\t[1, 2]`, `k: [1,\t2]`. Replace the tabs in that
 *   separator with spaces.
 *
 * Neither repair can change a value: flow line folding drops leading
 * whitespace, and separator whitespace is not content.
 *
 * Returns the events with the source they index, which may differ from the
 * input. Pass that source to `constructFromEvents` and `getScalarValue`.
 */
export function parseEventsV4(input: string): { source: string; events: yaml.Event[] } {
    let source = input;
    let last_line = -1;
    let step = 1;
    for (let attempt = 0; ; attempt++) {
        try {
            return { source, events: yaml.parseEvents(source, {}) };
        } catch (err) {
            const mark = err instanceof yaml.YAMLException ? err.mark : undefined;
            if (!mark || (err as yaml.YAMLException).reason !== 'deficient indentation' || attempt >= 64) {
                throw err;
            }
            const line_start = Math.max(
                source.lastIndexOf('\n', mark.position - 1),
                source.lastIndexOf('\r', mark.position - 1),
            ) + 1;
            const before = source.slice(line_start, mark.position);
            if (/^[ \t]*$/.test(before)) {
                // Indenting a document marker would make it content.
                if (/^(?:---|\.\.\.)(?:\s|$)/.test(source.slice(mark.position))) throw err;
                // Deeply nested parents need more than one space; double
                // the step while the same line keeps failing. Extra
                // indentation is harmless inside a flow node.
                step = mark.line === last_line ? step * 2 : 1;
                if (step > 128) throw err;
                last_line = mark.line;
                source = source.slice(0, line_start) + ' '.repeat(step) + source.slice(line_start);
                continue;
            }
            // A tab in the separator the parser just skipped, or in the one
            // before the opening bracket(s) the error lands inside.
            const separator = /[ \t]*\t[ \t]*$/.exec(before)
                ?? /[ \t]*\t[ \t]*(?=[[{][[{ \t]*$)/.exec(before);
            if (!separator) throw err;
            const at = line_start + separator.index;
            source = source.slice(0, at) + ' '.repeat(separator[0].length)
                + source.slice(at + separator[0].length);
        }
    }
}

/**
 * js-yaml 4's `load`: `undefined` for a stream with no document, the
 * document for one, and an error for more than one. js-yaml 5's `load`
 * throws on an empty stream instead. (4.x gave `null`, not `undefined`, for
 * a comment-only stream; callers treat the two alike.)
 */
export function loadV4(input: string): unknown {
    const { source, events } = parseEventsV4(input);
    return documentOf(yaml.constructFromEvents(events, { source, schema: V4_JSON_SCHEMA }));
}

/** Apply `loadV4`'s document-count rule to already-constructed documents. */
export function documentOf(documents: unknown[]): unknown {
    if (documents.length > 1) {
        throw new yaml.YAMLException('expected a single document in the stream, but found more');
    }
    return documents[0];
}
