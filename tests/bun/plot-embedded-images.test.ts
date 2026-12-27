// httpgd draws every raster image of a plot (`rasterImage()`,
// `geom_raster()`, the color bar of a legend, a map) as an `<image>` whose
// address is the PNG itself. `sanitize_svg` has to keep those, and nothing
// that makes the browser load something.

import { beforeAll, describe, expect, test } from 'bun:test';
import { JSDOM } from 'jsdom';
import { readFileSync } from 'node:fs';
import { resolve } from 'node:path';

const FIXTURES = resolve((import.meta as unknown as { dir: string }).dir, '..', 'fixtures/httpgd');
const PNG = 'data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==';
const EVIL = 'http://evil.invalid/track';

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

function parse(svg: string): Element {
    return new JSDOM(`<!doctype html><body>${svg}</body>`).window.document.body;
}

/** The attributes of the one element `selector` finds in the sanitized `svg`. */
function attributes(svg: string, selector: string): Record<string, string> {
    const found = parse(sanitize_svg(svg)).querySelectorAll(selector);
    expect(found.length).toBe(1);
    return Object.fromEntries([...found[0].attributes].map(a => [a.name, a.value]));
}

describe('images that httpgd draws', () => {
    for (const version of ['2.1.4', '3.0.0']) {
        test(`rasterImage() from httpgd ${version} is unchanged`, () => {
            const svg = readFileSync(resolve(FIXTURES, `raster-image-httpgd-${version}.svg`), 'utf8');
            const drawn = parse(svg).querySelector('image');
            const shown = parse(tag_background_rects(sanitize_svg(svg))).querySelector('image');
            expect(drawn?.getAttribute('xlink:href')).toStartWith('data:image/png;base64,');
            expect(shown?.outerHTML).toBe(drawn!.outerHTML);
        });
    }

    test('a photo of tens of megabytes is kept', () => {
        const photo = PNG.replace('ErkJggg==', 'A'.repeat(40_000_000));
        const { href } = attributes(`<svg><image href="${photo}"/></svg>`, 'image');
        // Not toBe: a failure would print both.
        expect(href === photo).toBe(true);
    });
});

describe('an <image> loses any other address', () => {
    const svg_file = `<svg xmlns="http://www.w3.org/2000/svg"><image href="${EVIL}"/></svg>`;
    const addresses: Record<string, string> = {
        'web': EVIL,
        'same scheme': '//evil.invalid/track',
        'the page itself': '#x',
        'upper case': EVIL.toUpperCase(),
        'leading space': ` \t${EVIL}`,
        'character references': EVIL.replace('h', '&#104;'),
        'SVG file': `data:image/svg+xml;base64,${btoa(svg_file)}`,
        'SVG file that claims to be a PNG': `data:image/png;base64,${btoa(svg_file)}`,
        'another image format': 'data:image/gif;base64,R0lGODlhAQABAAAAACw=',
        'something after the PNG': `${PNG} ${EVIL}`,
        'PNG that is not base64': `data:image/png,${EVIL}`,
        'blob': 'blob:http://evil.invalid/1',
        'script': 'javascript:alert(1)',
    };
    for (const [name, address] of Object.entries(addresses)) {
        test(name, () => {
            expect(attributes(`<svg><image width="9" href="${address}"/></svg>`, 'image')).toEqual({ width: '9' });
            expect(attributes(`<svg><image width="9" XLINK:HREF="${address}"/></svg>`, 'image')).toEqual({ width: '9' });
        });
    }

    test('each address is judged by itself', () => {
        expect(attributes(`<svg><image href="${PNG}" xlink:href="${EVIL}"/></svg>`, 'image')).toEqual({ href: PNG });
        expect(attributes(`<svg><image href="${EVIL}" xlink:href="${PNG}"/></svg>`, 'image')).toEqual({ 'xlink:href': PNG });
    });

    test('nothing else on it loads or runs', () => {
        const svg = `<svg><image href="${PNG}" src="${EVIL}" srcset="${EVIL}" onload="alert(1)" style="mask: url(${EVIL})">`
            + `<animate attributeName="href" to="${EVIL}"/><set attributeName="href" to="${EVIL}"/></image></svg>`;
        expect(attributes(svg, 'image')).toEqual({ href: PNG });
        expect(sanitize_svg(svg)).not.toContain('evil');
    });
});

describe('no attribute of any shape loads something', () => {
    const paints = ['fill', 'stroke', 'filter', 'clip-path', 'mask', 'marker-start', 'marker-mid', 'marker-end'];

    test('web addresses are stripped, however they are written', () => {
        const forms = [
            `url(${EVIL})`, `URL('${EVIL}')`, `url(${EVIL}#a)`, `u\\72l(${EVIL})`, `\\75 rl(${EVIL})`,
            `image-set('${EVIL}' 1x)`, `url(#a), url(${EVIL})`, `url(#a) url(${EVIL})`,
        ];
        for (const name of paints) {
            for (const form of forms) {
                expect(attributes(`<svg><rect x="1" ${name}="${form}"/></svg>`, 'rect')).toEqual({ x: '1' });
            }
        }
    });

    test('an address in a style="" is stripped, however it is written', () => {
        expect(attributes(`<svg><rect x="1" style="fill: u\\72l(${EVIL})"/></svg>`, 'rect')).toEqual({ x: '1' });
    });

    test('references inside the plot are kept, web references are not', () => {
        for (const name of paints) {
            expect(attributes(`<svg><g ${name}="url(#c0-1)"/></svg>`, 'g')).toEqual({ [name]: 'url(#c0-1)' });
        }
        expect(attributes('<svg><textPath href="#line"/></svg>', 'textPath')).toEqual({ href: '#line' });
        expect(attributes(`<svg><textPath href="${EVIL}#line"/></svg>`, 'textPath')).toEqual({});
    });

    test('colors are kept', () => {
        for (const color of ['#1f77b4', 'none', 'red', 'currentColor', 'rgb(1, 2, 3)', 'rgba(1,2,3,0.5)', 'hsl(120 50% 50% / 0.3)']) {
            expect(attributes(`<svg><rect fill="${color}" stroke="${color}"/></svg>`, 'rect')).toEqual({ fill: color, stroke: color });
        }
    });
});
