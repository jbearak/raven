// `prepare_svg` keeps the data marks of a large plot away from DOMPurify. It
// is a sanitizer, so its one requirement is that nobody can tell: for every
// input the result is the string the whole-document path gives. The reasoning
// is on `prepare_dense_svg`; this file is the evidence.
import { beforeAll, describe, expect, test } from 'bun:test';
import { join } from 'node:path';
import { HOSTILE, httpgd_document, svg_fuzzer } from './_helpers/svg-fuzz';
import { install_plot_dom } from './_helpers/plot-dom';
import {
    prepare_dense_svg, prepare_svg, prepare_whole_svg,
} from '../../editors/vscode/src/plot/webview/prepare-svg';

beforeAll(install_plot_dom);

const REAL = await Promise.all(
    ['base-httpgd-2.1.4', 'ggplot-httpgd-2.1.4', 'base-httpgd-3.0.0', 'ggplot-httpgd-3.0.0'].map(async name => ({
        name,
        text: await Bun.file(join(import.meta.dir, '..', 'fixtures', 'httpgd', `dense-${name}.svg`)).text(),
    })),
);

const POINT = (i: number) => `<circle cx="${i}.25" cy="${i % 7}.50" r="2.70" style="stroke-width: 0.75;fill: #${(i % 9).toString().repeat(6)};"/>`;
const POINTS = (n: number) => Array.from({ length: n }, (_, i) => POINT(i)).join('\n');

/** The dense path's answer, checked against the whole-document one. */
function dense(text: string, min_run = 1): string | null {
    const result = prepare_dense_svg(text, min_run);
    if (result !== null) expect(result).toBe(prepare_whole_svg(text));
    return result;
}

describe("httpgd's own documents take the dense path and come out the same", () => {
    test.each(REAL)('$name', ({ text }) => {
        const result = dense(text);
        expect(result).not.toBeNull();
        expect(result).toContain('raven-bg');
        expect(result).not.toContain('raven-marks');
    });
});

describe('hostile documents', () => {
    test.each(HOSTILE)('%s', (_name, text) => {
        for (const min_run of [1, 2, 8]) {
            const result = dense(text, min_run) ?? prepare_whole_svg(text);
            expect(result).not.toMatch(/<script|<style|<foreignobject|\son[a-z]+=|url\(\/\/|javascript:/i);
        }
    });

    test('fuzz: 1,500 documents from a fixed seed', () => {
        const fuzzer = svg_fuzzer(20261225, REAL.map(r => r.text));
        let took_dense_path = 0;
        for (let i = 0; i < 1500; i++) {
            if (dense(fuzzer.next(), 1 + (i % 3)) !== null) took_dense_path++;
        }
        // Most inputs are meant to be refused, but not nearly all of them.
        expect(took_dense_path).toBeGreaterThan(200);
    }, 60_000);
});

describe('large documents', () => {
    /**
     * How much text DOMPurify parsed while `run` works: what it returned, as
     * the tagger receives it. (DOMPurify itself keeps the window of whichever
     * test file used it first, so it can't be watched from here.)
     */
    function parsed_by(run: () => void): number {
        const { Element } = (globalThis as unknown as { window: { Element: { prototype: Element } } }).window;
        const inner_html = Object.getOwnPropertyDescriptor(Element.prototype, 'innerHTML')!;
        let total = 0;
        Object.defineProperty(Element.prototype, 'innerHTML', {
            ...inner_html,
            set(this: Element, text: string) {
                total += text.length;
                inner_html.set!.call(this, text);
            },
        });
        try { run(); } finally { Object.defineProperty(Element.prototype, 'innerHTML', inner_html); }
        return total;
    }

    test('DOMPurify parses the structure and one mark of each kind, not the marks', () => {
        const text = httpgd_document(`${POINTS(3000)}\n<g><text x="1.00">a &lt;b&gt;</text></g>\n${POINTS(20)}`);
        expect(text.length).toBeGreaterThan(200_000);
        let result = '';
        const parsed = parsed_by(() => { result = prepare_svg(text); });
        expect(parsed).toBeGreaterThan(500);
        expect(parsed).toBeLessThan(2500);
        expect(result).toBe(prepare_whole_svg(text));
        expect(result.match(/<circle /g)).toHaveLength(3020);
    });

    test('small documents, and large ones without marks, are parsed whole', () => {
        const small = httpgd_document(POINTS(20));
        expect(parsed_by(() => prepare_svg(small))).toBeGreaterThan(small.length * 0.8);
        const words = httpgd_document(Array(1200).fill('<g><text x="1.00" y="2.00" style="font-size: 9.00px;">some words, some words, some words, some words</text></g>').join('\n'));
        expect(prepare_dense_svg(words)).toBeNull();
        expect(prepare_svg(words)).toBe(prepare_whole_svg(words));
    });

    test('a kind of mark that the reference path would change stays in', () => {
        // The tagger marks a rect with no linejoin as a background.
        const rects = Array(50).fill('<rect x="1.00" y="2.00" width="3.00" height="4.00" style="fill: #FFFFFF;"/>').join('\n');
        expect(prepare_dense_svg(httpgd_document(rects))).toBeNull();
        const both = dense(httpgd_document(`${rects}\n${POINTS(50)}`));
        expect(both?.match(/<rect [^>]*class="raven-bg"/g)).toHaveLength(51);
    });

    test('more kinds of marks than httpgd has', () => {
        const props = ['fill', 'stroke', 'opacity', 'color', 'stroke-width'];
        const marks: string[] = [];
        for (const a of props) for (const b of props) for (const c of props) {
            marks.push(`<circle cx="1.00" cy="2.00" r="3.00" style="${a}: 1;${b}: 2;${c}: 3;"/>`);
        }
        expect(dense(httpgd_document(marks.join('\n')))).not.toBeNull();
    });

    test('text that looks like a placeholder is refused, without searching for another', () => {
        // Growing the placeholder until it was unique took 4 s for this.
        const text = httpgd_document(`${POINTS(1200)}\nraven-marks${'-'.repeat(160_000)}`);
        const start = performance.now();
        expect(prepare_dense_svg(text)).toBeNull();
        expect(performance.now() - start).toBeLessThan(1000);
    });

    test('a line of 200,000 points in one element', () => {
        const points = Array.from({ length: 200_000 }, (_, i) => `${i % 900}.25,${i % 600}.50`).join(' ');
        const line = `<polyline points="${points}" style="stroke-width: 0.75;"/>`;
        expect(dense(httpgd_document(Array(2).fill(line).join('\n')))).not.toBeNull();
    });
});
