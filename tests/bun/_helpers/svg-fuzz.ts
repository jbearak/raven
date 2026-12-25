/**
 * Inputs for comparing `prepare_dense_svg` with `prepare_whole_svg`: hostile
 * documents, random edits of real ones, and random documents built to pass the
 * dense path's checks, which is where a wrong answer would come from. Pure and
 * seeded, so the Bun test and the long run in Chromium
 * (`tests/bun/bench/plot-svg-fuzz.ts`) use the same generator.
 */

const MARK = '<circle cx="1.00" cy="2.00" r="3.00" style="stroke-width: 0.75;fill: #000000;"/>';
const MARKS = Array(3).fill(MARK).join('\n');
const HEAD = '<svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink" class="httpgd" width="900.00" height="670.00" viewBox="0 0 900.00 670.00">\n'
    + "<defs>\n  <style type='text/css'><![CDATA[\n    .httpgd line, .httpgd rect {\n      fill: none;\n    }\n  ]]></style>\n"
    + '<clipPath id="c0"><rect x="0.00" y="0.00" width="900.00" height="670.00"/></clipPath>\n</defs>\n'
    + '<rect width="100%" height="100%" style="stroke: none;fill: #FFFFFF;"/>\n<g clip-path="url(#c0)">\n';
const TAIL = '\n</g>\n</svg>';

/** An httpgd 2 document with this body. */
export const httpgd_document = (body: string) => HEAD + body + TAIL;

/** Bodies that must not reach the page through the dense path, by name. */
export const HOSTILE: [string, string][] = ([
    ['script around marks', `<script>alert(1)\n${MARKS}\n</script>`],
    ['raw-text style around marks', `<style>\n${MARKS}\n</style>`],
    ['comment around marks', `<!--\n${MARKS}\n-->`],
    ['comment closed by a mark run', `<!--\n${MARKS}\n--!>\n${MARKS}`],
    ['title, an HTML integration point', `<title>\n${MARKS}\n</title>`],
    ['desc, an HTML integration point', `<desc>\n${MARKS}\n</desc>`],
    ['foreignObject', `<foreignObject>\n${MARKS}\n</foreignObject>`],
    ['foreignObject with HTML', `<foreignObject><div>\n${MARKS}\n</div></foreignObject>\n${MARKS}`],
    ['HTML that ends the SVG', `<div>\n${MARKS}\n</div>`],
    ['font with a colour, which ends the SVG', `<font color="red">\n${MARKS}\n</font>`],
    ['paragraph end tag, which ends the SVG', `</p>\n${MARKS}`],
    ['link around marks', `<a href="javascript:alert(1)">\n${MARKS}\n</a>`],
    ['math', `<math>\n${MARKS}\n</math>`],
    ['template', `<template>\n${MARKS}\n</template>`],
    ['noscript', `<noscript>\n${MARKS}\n</noscript>`],
    ['textarea', `<textarea>\n${MARKS}\n</textarea>`],
    ['table', `<table>\n${MARKS}\n</table>`],
    ['select', `<select>\n${MARKS}\n</select>`],
    ['nested svg', `<svg>\n${MARKS}\n</svg>`],
    ['CDATA around marks', `<![CDATA[\n${MARKS}\n]]>`],
    ['processing instruction', `<?xml\n${MARKS}\n?>`],
    ['attribute value across lines', `<g onload="\n${MARKS}\n">`],
    ['single-quoted value across lines', `<g class='\n${MARKS}\n'></g>`],
    ['tag across lines', `<g\n${MARKS}\n>`],
    ['value ending in style=', `<g class="x style=">\n${MARKS}\n</g>`],
    ['value ending in style=, short run', `<g class="x style=">\n${MARK}\n</g>\n${MARKS}`],
    ['style=" in text', `<g><text> style="</text></g>\n${MARKS}`],
    ["style=' in a value", `<g class="a style='b">\n${MARKS}\n</g>`],
    ['marks after the document', `</g></svg>\n${MARKS}\n<svg><g>`],
    ['marks after an extra end tag', `</g>\n${MARKS}\n<g>`],
    ['marks in defs', `<defs>\n${MARKS}\n</defs>`],
    ['marks in text', `<text x="1.00">\n${MARKS}\n</text>`],
    ['shape left open', `<rect x="1.00" y="1.00">\n${MARKS}\n</rect>`],
    ['image left open', `<g><image x="1.00">\n${MARKS}\n</image></g>`],
    ['event handler on a mark', `<circle cx="1" cy="2" r="3" onclick="x" style="fill: red;"/>\n${MARKS}`],
    ['event handler on a group', `<g onclick="alert(1)">\n${MARKS}\n</g>`],
    ['url() in a style', `<circle cx="1" cy="2" r="3" style="fill: url(//evil);"/>\n${MARKS}`],
    ['escaped url() in a style', `<circle cx="1" cy="2" r="3" style="fill: \\75rl(//evil);"/>\n${MARKS}`],
    ['entity in a style', `<circle cx="1" cy="2" r="3" style="fill: java&#115;cript:1;"/>\n${MARKS}`],
    ['the same property twice', `<circle cx="1" cy="2" r="3" style="fill: red;fill: blue;"/>\n${MARKS}`],
    ['upper-case property', `<circle cx="1" cy="2" r="3" style="FILL: red;"/>\n${MARKS}`],
    ['unknown property', `<circle cx="1" cy="2" r="3" style="position: fixed;"/>\n${MARKS}`],
    ['empty style', `<circle cx="1" cy="2" r="3" style=""/>\n<circle cx="1" cy="2" r="3"/>\n${MARKS}`],
    ['spaces around a value', `<circle cx=" 1" cy="2 " r="3"/>\n${MARKS}`],
    // The first mark of a kind vouches for the others, so an odd one comes later.
    ...['2 ', ' 2', '&#50;', '2\t', '', '\u00a02'].map(odd => [
        `later mark of a kind with the value ${JSON.stringify(odd)}`,
        `${MARKS}\n${MARK.replace('"2.00"', `"${odd}"`)}\n${MARK.replace('0.75', odd)}\n${MARKS}`,
    ]),
    ['no-break space around a value', `<circle cx="1" cy="2" r="3" style="fill: \u00a0red\u00a0;"/>\n${MARKS}`],
    ['carriage returns', `${MARK}\r\n${MARK}\r${MARK}\n${MARKS}`],
    ['null characters', `${MARK}\0\n\0${MARK}\n${MARKS}`],
    ['line separators', `${MARK}\u2028${MARK}\u2029\n${MARKS}`],
    ['a rect the tagger tags', `<rect x="0" y="0" width="9" height="9" style="fill: #EBEBEB;"/>\n${MARKS}`],
    ['a rect the tagger leaves', `<rect x="0" y="0" width="9" height="9" style="stroke-linejoin: miter;"/>\n${MARKS}`],
    ['the placeholder itself', `<g class="raven-marks"></g>\n${MARKS}\n<g class="raven&#45;marks"></g>\n${MARKS}`],
    ['a group of its own', `<g class="raven-marks"/>\n${MARKS}`],
    ['600 levels deep', `${'<g>'.repeat(600)}\n${MARKS}\n${'</g>'.repeat(600)}`],
] as [string, string][]).map(([name, body]) => [name, httpgd_document(body)]);
HOSTILE.push(
    ['no canvas', `<svg>\n<defs>\n</defs>\n<g>\n${MARKS}\n</g>\n</svg>`],
    ['value ending in style= on the root', httpgd_document(MARKS).replace('class="httpgd"', 'class="httpgd style="')],
    ['CSS that ends its CDATA', httpgd_document(MARKS).replace('fill: none', ']]><script>alert(1)</script><![CDATA[')],
    ['text after the document', `${httpgd_document(MARKS)}\n`],
    ['a second document', `${httpgd_document(MARKS)}${httpgd_document(MARKS)}`],
    ['marks only', MARKS],
);

/** Elements that leave SVG, hold HTML or raw text, or that DOMPurify removes. */
const CONTAINERS = [
    'title', 'desc', 'foreignObject', 'style', 'script', 'a', 'p', 'font', 'div', 'svg', 'image', 'use', 'math', 'template', 'noscript',
    'textarea', 'table', 'select', 'iframe', 'xmp', 'plaintext', 'symbol', 'switch', 'rect', 'form', 'body',
];
// Inside a group, where the dense path looks for marks.
for (const name of CONTAINERS) {
    HOSTILE.push([`${name} around a group of marks`, httpgd_document(`<${name}>\n<g>\n${MARKS}\n</g>\n</${name}>\n${MARKS}`)]);
}

const FRAGMENTS = [
    '<', '>', '"', "'", '&', '/', ';', ':', '=', '\n', '\r', ' ', '\t', '\\', '%', '-', '.', 'M', 'é', '\0', '\u00a0', '\u2028',
    '--', '<!--', '-->', ']]>', '<![CDATA[', '</g>', '<g>', '<g class="raven-marks"></g>', '</svg>', '<svg>', '<text>', '</text>',
    '<script>', '</script>', '<style>', '</style>', '<a>', '<p>', '<title>', '<image x="1.00"/>', 'url(', ' style=', ' style="',
    " style='", ' style="fill: red;"', ' style="fill: red;stroke: blue;"', ' onload="a"', ' id="body"', '&quot;', '&#45;',
    `${MARK}\n`, `\n${MARK}`, '<rect x="0" y="0" width="1" height="1" style="fill: red;"/>\n', '<circle cx="1" cy="1" r="1"/>\n',
];

export type Fuzzer = { next: () => string };

/** Documents from `seed` on, the same ones each time. `real` are httpgd's own. */
export function svg_fuzzer(seed: number, real: string[]): Fuzzer {
    // mulberry32
    let state = seed >>> 0;
    const random = () => {
        state = (state + 0x6d2b79f5) >>> 0;
        let t = state;
        t = Math.imul(t ^ (t >>> 15), t | 1);
        t ^= t + Math.imul(t ^ (t >>> 7), t | 61);
        return ((t ^ (t >>> 14)) >>> 0) / 2 ** 32;
    };
    const upto = (n: number) => Math.floor(random() * n);
    const pick = <T>(from: readonly T[]): T => from[upto(from.length)];
    const times = (n: number, f: () => string, by = '') => Array.from({ length: n }, f).join(by);
    const documents = [...real, ...HOSTILE.map(([, text]) => text)];

    /** A few edits somewhere in a real or hostile document. */
    const edited = () => {
        let text = pick(documents);
        for (let k = 1 + upto(3); k > 0; k--) {
            const at = upto(text.length + 1);
            switch (upto(6)) {
                case 0: text = text.slice(0, at) + text.slice(at + 1 + upto(20)); break;
                case 1: {
                    const lines = text.split('\n');
                    const [from, to] = [upto(lines.length), upto(lines.length)];
                    if (random() < 0.5) lines[to] = lines[from];
                    else lines.splice(to, 0, ...lines.splice(from, 1 + upto(4)));
                    text = lines.join('\n');
                    break;
                }
                case 2: {
                    const other = pick(documents).split('\n');
                    const lines = text.split('\n');
                    lines.splice(upto(lines.length), upto(3), ...other.slice(upto(other.length)).slice(0, 1 + upto(5)));
                    text = lines.join('\n');
                    break;
                }
                default: text = text.slice(0, at) + pick(FRAGMENTS) + text.slice(at);
            }
        }
        return text;
    };

    /** Mostly ordinary parts, or no document would pass the checks. */
    const odd = (usual: () => string, unusual: () => string) => (random() < 0.06 ? unusual() : usual());
    const number = () => odd(() => pick([
        () => (random() * 900).toFixed(2),
        () => String(upto(9)),
        () => times(1 + upto(6), () => pick([...'0123456789.,-MLZ'])),
        () => `${upto(9)} ${pick(['', ' '])}${upto(9)}`,
    ])(), () => pick(['-inf', 'nan', '', ' ', '1 ', ' 1', '1e5', '50%', '&#49;', 'url(#c0)', 'javascript:1']));
    const property = () => pick([
        'fill', 'stroke', 'stroke-width', 'stroke-linejoin', 'stroke-linecap', 'stroke-dasharray', 'stroke-opacity', 'fill-opacity',
        'fill-rule', 'stroke-miterlimit', 'opacity', 'color', 'visibility', 'font-family', 'font-variant', 'alignment-baseline',
        'Fill', 'style', 'class', 'x', 'position', '',
    ]);
    const value = () => odd(() => pick([
        () => `#${times(6, () => pick([...'0123456789ABCDEF']))}`,
        () => (random() * 9).toFixed(2),
        () => pick(['none', 'round', 'miter', 'butt', 'evenodd', 'currentColor', 'a b', '4.00, 4.00', 'mailto', 'x.y-z', '-', '#']),
    ])(), () => pick(['', ' ', 'url(#x)', 'URL (x)', 'javascript:x', '@import', 'red !important', '"', '&quot;', '&lt;b', 'a&#58;b', 'é', '\u00a0x', '\tx', 'x=', 'f(x)', '%']));
    const style = () => times(upto(4), () => `${pick(['', ' '])}${property()}${pick([':', ': ', ' : ', ''])}${value()}`, ';')
        + pick([';', '; ', '']);
    const style_attribute = () => random() < 0.15 ? '' : ` ${random() < 0.05 ? 'STYLE' : 'style'}="${style()}"`;
    const mark = () => pick([
        () => `<circle cx="${number()}" cy="${number()}" r="${number()}"`,
        () => `<line x1="${number()}" y1="${number()}" x2="${number()}" y2="${number()}"`,
        () => `<poly${pick(['line', 'gon'])} points="${times(1 + upto(3), number, ' ')}"`,
        () => `<path d="M${number()} ${number()}L${number()} ${number()}Z"`,
        () => `<rect x="${number()}" y="${number()}" width="${number()}" height="${number()}"`,
    ])() + style_attribute() + odd(() => pick(['/>', ' />']), () => pick(['>', '  />', '/ >', '></circle>']));
    const attribute = () => ` ${pick(['class', 'id', 'style', 'transform', 'clip-path', 'onclick', 'href', 'xlink:href', 'font-family', 'x', 'textLength', 'stroke-linejoin', 'name', 'viewBox', 'attributeName', 'data-a', 'aria-label', 'is', 'slot'])}`
        + `="${pick([number, value, style, () => pick(random() < 0.8 ? ['raven-bg', 'body', 'translate(1,2) rotate(-90.00)', '--&gt;'] : ['raven-bg', 'x style=', 'body', 'data:image/png;base64,AA==', 'java\tscript:x', '&#106;avascript:x', '--&gt;', 'translate(1,2) rotate(-90.00)'])])()}"`;
    const attributes = () => times(upto(3), attribute);
    const text = () => times(1 + upto(3), () => pick(['a', ' ', '&lt;b&gt;', '&amp;', '&quot;', '&', '&#x3c;script&#x3e;', 'é漢😀', '\r', '\0', '{{x}}', '&nbsp;', '&copy', '\t']));

    /** A document laid out as httpgd's, with odd contents. */
    const built = () => {
        const lines: string[] = [];
        const open: string[] = [];
        for (let k = 1 + upto(8); k > 0; k--) {
            switch (upto(7)) {
                case 0: {
                    const name = odd(() => pick(['g', 'g', 'g', 'text', 'defs', 'clipPath']), () => pick(CONTAINERS));
                    lines.push(`<${name}${attributes()}>`);
                    open.push(name);
                    // Marks are looked for in groups only.
                    if (name !== 'g' && random() < 0.5) {
                        lines.push('<g>', MARKS);
                        open.push('g');
                    }
                    break;
                }
                case 1: if (open.length > 0) lines.push(`</${open.pop()}>`); break;
                case 2: lines.push(`<g><text${attributes()}>${text()}</text></g>`); break;
                case 3: lines.push(pick([
                    () => `<g><image ${attributes()}/></g>`,
                    () => `</g><g${attributes()}>`,
                    () => `<g${attributes()}/>`,
                    () => `<rect${attributes()}/>`,
                    () => text(),
                    () => '',
                ])()); break;
                default: {
                    // The same kind of mark with other values, as in a scatter plot.
                    const one = mark();
                    lines.push(one, ...Array.from({ length: upto(4) }, () => random() < 0.5
                        ? one
                        : one.replace(/\d+\.\d\d/g, () => (random() * 9).toFixed(2))));
                }
            }
        }
        while (open.length > 0) lines.push(`</${open.pop()}>`);
        return httpgd_document(lines.join('\n'));
    };
    return { next: () => (random() < 0.4 ? edited() : built()) };
}
