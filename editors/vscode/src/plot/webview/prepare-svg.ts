import { sanitize_svg, style_declarations_to_attributes } from './sanitize';
import { tag_background_rects } from './tag-backgrounds';

/**
 * Turn an SVG document fetched from httpgd into the string the viewer injects:
 * sanitized (`sanitize_svg`), with its background rects tagged
 * (`tag_background_rects`). Empty if nothing is left of it.
 */
export function prepare_svg(text: string): string {
    const many_lines = text.split('\n', DENSE_MIN_LINES).length === DENSE_MIN_LINES;
    return (many_lines ? prepare_dense_svg(text) : null) ?? prepare_whole_svg(text);
}

/** The reference: every byte goes through DOMPurify and the tagger. */
export function prepare_whole_svg(text: string): string {
    const sanitized = sanitize_svg(text);
    return sanitized ? tag_background_rects(sanitized) : '';
}

/** httpgd writes a mark per line. This many take DOMPurify about 10 ms. */
const DENSE_MIN_LINES = 1000;
/** Taking out a single mark, for a placeholder in its stead, gains nothing. */
const DENSE_MIN_RUN = 2;
/** httpgd writes about ten kinds of marks; a document with more isn't its. */
const MAX_MARK_KINDS = 64;
/** Holds the place of marks that were taken out. httpgd never writes it. */
const MARKER = 'raven-marks';
/** httpgd nests four deep. HTML parsers change the tree at depth 512. */
const MAX_DEPTH = 64;

/** Coordinates and path data. No space at either end: DOMPurify trims values. */
const NUMBERS = '"[0-9.,MLZ-](?:[0-9., MLZ-]*[0-9.,MLZ-])?"';
/** One data mark, alone on its line, as httpgd writes it. */
const MARK_RE = new RegExp(
    '^<('
    + `circle cx=${NUMBERS} cy=${NUMBERS} r=${NUMBERS}`
    + `|line x1=${NUMBERS} y1=${NUMBERS} x2=${NUMBERS} y2=${NUMBERS}`
    + `|poly(?:line|gon) points=${NUMBERS}`
    + `|path d=${NUMBERS}`
    + `|rect x=${NUMBERS} y=${NUMBERS} width=${NUMBERS} height=${NUMBERS}`
    + ')(?: style="([^"]*)")? ?/>$',
);
/** Attributes `style_declarations_to_attributes` made of plain values only. */
const PLAIN_ATTRIBUTES_RE = /^(?: [a-z-]+="[0-9A-Za-z#., -]+")*$/;

/** The start of an httpgd document, up to and including its `<style>`. */
const HEAD_RE =
    /^<svg(?: [A-Za-z:]+="[^"'<>&=]*")*>\n<defs>\n *<style type='text\/css'><!\[CDATA\[[^\]<"']*\]\]><\/style>\n/;
/** One tag, or text up to the next one, in a line that isn't a mark. */
const TOKEN_RE =
    /[^<>"']+|<(?:(rect|circle|line|polyline|polygon|path|image)|(\/?)(defs|clipPath|g|text))((?: +[A-Za-z][A-Za-z0-9:-]*="[^"'<>]*")*) ?(\/?)>/y;
/**
 * An attribute value that ends in ` style=`. `sanitize_svg` looks for
 * `style="..."` in the text, takes the closing quote for an opening one, and
 * reads on up to the next quote, maybe lines later.
 */
const STRAY_STYLE_RE = /\sstyle="[\s/>]/i;

/**
 * `prepare_whole_svg(text)`, computed without parsing the data marks, or null
 * if `text` doesn't qualify. In a large plot nearly every line is one mark (a
 * point, a line, a bar), and DOMPurify takes about 9 microseconds for each.
 *
 * Runs of marks are taken out, an empty `<g>` holding their place; the rest
 * goes through `prepare_whole_svg`; and each run's text goes back, in the
 * form that function would have given it. This is a sanitizer, so the result
 * must be the same string for EVERY input, not just httpgd's. Why it is:
 *
 *  1. A mark is an element of its own in the SVG. Everything around the marks
 *     is checked to be whole, balanced tags with names from a short list, in
 *     one `<svg>`: no comment, no raw-text element, no element that leaves SVG
 *     or holds HTML, and no quote that could run into another line. So at the
 *     start of every mark's line the HTML parser is between tags, inside a
 *     `<g>`, and the mark leaves it there, just as the empty `<g>` does.
 *  2. DOMPurify and the tagger judge each such element by itself, its
 *     attributes and its parent. The tagger may also look at the page, the
 *     clip regions and other rects that it might tag, and by 3 those all stay
 *     in. Taking out other elements changes nothing.
 *  3. What becomes of a mark depends on its KIND (element name and attribute
 *     names, in order), not on the values: they are made of characters that
 *     no parser, DOMPurify check or serializer treats specially (no colon,
 *     ampersand, angle bracket, parenthesis, quote, or space at the end). So
 *     one mark of each kind is run through `prepare_whole_svg` in every
 *     document. If the result isn't the text we would put back, marks of that
 *     kind stay in. A DOMPurify update that starts to drop an attribute, or a
 *     rect that the tagger wants to tag, is caught here.
 *
 * Any doubt gives null, and the caller takes the reference path.
 * `tests/bun/plot-webview-dense-svg.test.ts` compares the two on real
 * documents, hostile ones and random edits of both; run its fuzzer for longer
 * (see "Plot viewer internals" in docs/development.md) after touching this
 * file, `sanitize.ts`, `tag-backgrounds.ts` or the DOMPurify version.
 */
export function prepare_dense_svg(text: string, min_run = DENSE_MIN_RUN): string | null {
    const head = HEAD_RE.exec(text);
    if (!head) return null;
    if (text.includes(MARKER)) return null;
    const lines = text.slice(head[0].length).split('\n');
    const placeholder = `<g class="${MARKER}"></g>`;

    const styles = new Map<string, { attributes: string; names: string } | null>();
    const kinds = new Map<string, boolean>();
    /** `line` as `prepare_whole_svg` would write it, or null if it isn't a plain mark. */
    const plain_mark = (line: string): string | null => {
        const m = MARK_RE.exec(line);
        if (!m) return null;
        const declarations = m[2] ?? '';
        let style = styles.get(declarations);
        if (style === undefined) {
            const attributes = style_declarations_to_attributes(declarations);
            style = PLAIN_ATTRIBUTES_RE.test(attributes)
                ? { attributes, names: attributes.replace(/"[^"]*"/g, '') }
                : null;
            styles.set(declarations, style);
        }
        if (style === null) return null;
        const name = m[1].slice(0, m[1].indexOf(' '));
        const mark = `<${m[1]}${style.attributes}></${name}>`;
        const kind = name + style.names;
        let plain = kinds.get(kind);
        if (plain === undefined) {
            plain = kinds.size < MAX_MARK_KINDS
                && prepare_whole_svg(`<svg><g>\n${line}\n</g></svg>`) === `<svg><g>\n${mark}\n</g></svg>`;
            kinds.set(kind, plain);
        }
        return plain ? mark : null;
    };

    const open = ['svg', 'defs'];
    /** Check a line that stays, and follow its tags. False if it doesn't qualify. */
    const follow = (line: string): boolean => {
        if (STRAY_STYLE_RE.test(line)) return false;
        for (let at = 0; at < line.length;) {
            TOKEN_RE.lastIndex = at;
            const m = TOKEN_RE.exec(line);
            if (!m) {
                // The end of the document, and nothing after it.
                return line.slice(at) === '</svg>' && open.length === 1 && open.pop() === 'svg';
            }
            at = TOKEN_RE.lastIndex;
            const [, shape, close, container, attributes, empty] = m;
            if (shape !== undefined) {
                if (!empty) return false;
            } else if (close) {
                if (attributes || empty || open.pop() !== container) return false;
            } else if (container !== undefined && !empty) {
                if (open.push(container) > MAX_DEPTH) return false;
            }
        }
        return true;
    };

    const rest: string[] = [];
    const runs: string[] = [];
    let run: string[] = [];
    const end_run = (next: number) => {
        if (run.length >= min_run) {
            runs.push(run.join('\n'));
            rest.push(placeholder);
        } else {
            for (let i = next - run.length; i < next; i++) rest.push(lines[i]);
        }
        run = [];
    };
    for (let i = 0; i < lines.length; i++) {
        if (open.length === 0) return null;
        const mark = open[open.length - 1] === 'g' ? plain_mark(lines[i]) : null;
        if (mark !== null) {
            run.push(mark);
            continue;
        }
        if (run.length > 0) end_run(i);
        if (!follow(lines[i])) return null;
        rest.push(lines[i]);
    }
    if (open.length > 0 || runs.length === 0) return null;

    const pieces = prepare_whole_svg(head[0] + rest.join('\n')).split(placeholder);
    if (pieces.length !== runs.length + 1) return null;
    const out: string[] = [pieces[0]];
    for (let i = 0; i < runs.length; i++) out.push(runs[i], pieces[i + 1]);
    return out.join('');
}
