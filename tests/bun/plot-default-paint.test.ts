// httpgd writes only the properties that differ from its defaults, and sends
// the defaults in a `<style>` that `sanitize_svg` removes. App.svelte repeats
// them. Without them `plot(1:10)`, `geom_line()`, `theme_bw()` and every
// lattice plot are black shapes.
//
// These tests work out the paint each shape ends up with, once from httpgd's
// document and its own `<style>`, once from the sanitized document and
// App.svelte's CSS, and compare the two. jsdom has no CSS engine that knows
// SVG, so `paint` below applies the cascade for the few properties involved.

import { beforeAll, describe, expect, test } from 'bun:test';
import { JSDOM } from 'jsdom';
import { readFileSync } from 'node:fs';
import { resolve } from 'node:path';

const ROOT = resolve((import.meta as unknown as { dir: string }).dir, '..', '..');
const WEBVIEW = resolve(ROOT, 'editors/vscode/src/plot/webview');
const FIXTURES = resolve(ROOT, 'tests/fixtures/httpgd');

let sanitize_svg: (text: string) => string;
let tag_background_rects: (text: string) => string;

beforeAll(async () => {
    const { window } = new JSDOM('<!doctype html><html><body></body></html>');
    const g = globalThis as Record<string, unknown>;
    g.window = window;
    for (const name of ['document', 'Node', 'NodeFilter', 'HTMLElement', 'SVGElement', 'Element', 'DocumentFragment']) {
        g[name] = (window as unknown as Record<string, unknown>)[name];
    }
    ({ sanitize_svg } = await import('../../editors/vscode/src/plot/webview/sanitize'));
    ({ tag_background_rects } = await import('../../editors/vscode/src/plot/webview/tag-backgrounds'));
});

/** SVG's own defaults. Every property here is inherited. */
const INITIAL: Record<string, string> = {
    'fill': '#000000',
    'fill-opacity': '1',
    'fill-rule': 'nonzero',
    'stroke': 'none',
    'stroke-width': '1',
    'stroke-opacity': '1',
    'stroke-linecap': 'butt',
    'stroke-linejoin': 'miter',
    'stroke-miterlimit': '4',
    'stroke-dasharray': 'none',
};
const SHAPES = 'line, polyline, polygon, path, rect, circle, text';

type Rule = { selector: string; specificity: number; declarations: Map<string, string> };

function parse_declarations(text: string): Map<string, string> {
    return new Map(text.split(';').filter(d => d.includes(':')).map(d => {
        const colon = d.indexOf(':');
        return [d.slice(0, colon).trim(), d.slice(colon + 1).trim()];
    }));
}

function parse_rules(css: string): Rule[] {
    return [...css.replace(/\/\*[\s\S]*?\*\//g, '').matchAll(/([^{}]+)\{([^{}]*)\}/g)].flatMap(m =>
        m[1].split(',').map(s => s.trim()).map(selector => ({
            selector,
            specificity: 100 * (selector.match(/[.[]/g)?.length ?? 0)
                + (selector.match(/(^|[\s>])[a-z]/g)?.length ?? 0),
            declarations: parse_declarations(m[2]),
        })));
}

/** The value of `property` on `element`: inline style, then rules, then the attribute, then the parent's. */
function paint(element: Element, property: string, rules: Rule[]): string {
    let value = parse_declarations(element.getAttribute('style') ?? '').get(property);
    let best = -1;
    if (value === undefined) {
        for (const rule of rules) {
            const declared = rule.declarations.get(property);
            if (declared === undefined || rule.specificity < best || !element.matches(rule.selector)) continue;
            best = rule.specificity;
            value = declared;
        }
    }
    value ??= element.getAttribute(property) ?? undefined;
    if (value === undefined || value === 'inherit') {
        const parent = element.parentElement;
        return parent === null || element.localName === 'svg'
            ? INITIAL[property]
            : paint(parent, property, rules);
    }
    return /^[\d.]+$/.test(value) ? String(Number(value)) : value;
}

function parse_body(html: string): Element {
    return new JSDOM(`<!doctype html><html><body>${html}</body></html>`).window.document.body;
}

/**
 * Each drawn shape with its paint, as text. Shapes in a clipPath aren't drawn,
 * and without a stroke the other line properties change nothing.
 */
function painted_shapes(body: Element, rules: Rule[]): string[] {
    return [...body.querySelectorAll(SHAPES)].filter(e => !e.closest('defs')).map(e => {
        const stroked = paint(e, 'stroke', rules) !== 'none';
        const properties = Object.keys(INITIAL).filter(p => stroked || p === 'stroke' || p.startsWith('fill'));
        return `${e.localName} ${properties.map(p => `${p}=${paint(e, p, rules)}`).join(' ')}`;
    });
}

/** App.svelte's rules, without those of the theme toggle. */
function viewer_rules(): Rule[] {
    const style = /<style>([\s\S]*?)<\/style>/.exec(readFileSync(resolve(WEBVIEW, 'App.svelte'), 'utf8'));
    if (!style) throw new Error('App.svelte: no <style> block');
    return parse_rules(style[1].replace(/:global\(((?:[^()]|\([^()]*\))*)\)/g, '$1'))
        .filter(r => r.selector.startsWith('.plot-host') && !r.selector.includes('.apply-vscode-theme'));
}

const FILES = [
    'base-shapes-httpgd-2.1.4.svg',
    'base-shapes-httpgd-3.0.0.svg',
    'lattice-httpgd-2.1.4.svg',
    'lattice-httpgd-3.0.0.svg',
];

describe('plot viewer paint without the theme toggle', () => {
    for (const file of FILES) {
        test(`${file}: every shape is painted as httpgd meant it`, () => {
            const text = readFileSync(resolve(FIXTURES, file), 'utf8');
            const original = parse_body(text);
            const expected = painted_shapes(original, parse_rules(original.querySelector('style')?.textContent
                ?.replace(/^\s*<!\[CDATA\[|\]\]>\s*$/g, '') ?? ''));
            const viewer = parse_body(`<div class="plot-host">${tag_background_rects(sanitize_svg(text))}</div>`);
            expect(viewer.querySelector('style')).toBeNull();

            expect(expected.length).toBeGreaterThan(20);
            // The case that was black: a shape with no fill and a black outline.
            expect(expected.some(s => /fill=none .*stroke=#000000/.test(s))).toBe(true);
            expect(painted_shapes(viewer, viewer_rules())).toEqual(expected);
        });
    }
});
