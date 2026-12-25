// `fetch_svg_text` asks httpgd for the gzipped SVG and unpacks it itself. The
// text must be what plain SVG would have been, whatever answers.
import { afterEach, describe, expect, test } from 'bun:test';
import { fetch_svg_text } from '../../editors/vscode/src/plot/webview/httpgd-client';

const URL_SVG = 'http://127.0.0.1:9/plot?id=0&renderer=svg&width=800&height=600&token=t&c=5';
const TEXT = `<svg class="httpgd"><text>é 漢字 😀</text>${'<circle cx="1.00"/>\n'.repeat(5000)}</svg>`;
const GZIPPED = Bun.gzipSync(TEXT);
const real_fetch = globalThis.fetch;
const real_decompression = globalThis.DecompressionStream;
afterEach(() => {
    globalThis.fetch = real_fetch;
    globalThis.DecompressionStream = real_decompression;
});

/** Serve these replies by renderer, and note what was asked for. */
function httpgd(replies: { svgz?: () => Response | Promise<Response>; svg?: () => Response }): string[] {
    const asked: string[] = [];
    globalThis.fetch = (async (input: string, init: { signal: AbortSignal }) => {
        const url = new URL(input);
        const renderer = url.searchParams.get('renderer') ?? '';
        asked.push(renderer);
        url.searchParams.set('renderer', 'svg');
        expect(url.toString()).toBe(URL_SVG);
        init.signal.throwIfAborted();
        return (replies[renderer as 'svg' | 'svgz'] ?? (() => new Response('', { status: 404 })))();
    }) as unknown as typeof fetch;
    return asked;
}
const signal = () => new AbortController().signal;

describe('fetch_svg_text', () => {
    test('unpacks svgz to the same text, in one request', async () => {
        const asked = httpgd({ svgz: () => new Response(GZIPPED) });
        expect(await fetch_svg_text(URL_SVG, signal())).toBe(TEXT);
        expect(asked).toEqual(['svgz']);
    });

    test('takes svgz that something on the way already unpacked', async () => {
        const asked = httpgd({ svgz: () => new Response(TEXT) });
        expect(await fetch_svg_text(URL_SVG, signal())).toBe(TEXT);
        expect(asked).toEqual(['svgz']);
    });

    test.each([
        ['the svgz renderer is missing', undefined],
        ['svgz is damaged', () => new Response(GZIPPED.map((b, i) => (i === 200 ? b ^ 0xff : b)))],
        ['svgz is cut short', () => new Response(GZIPPED.slice(0, GZIPPED.length / 2))],
        ['svgz has only its first bytes', () => new Response(GZIPPED.slice(0, 2))],
    ])('asks for plain SVG when %s', async (_name, svgz) => {
        const asked = httpgd({ svgz, svg: () => new Response(TEXT) });
        expect(await fetch_svg_text(URL_SVG, signal())).toBe(TEXT);
        expect(asked).toEqual(['svgz', 'svg']);
    });

    test('asks only for plain SVG where there is no DecompressionStream', async () => {
        const asked = httpgd({ svg: () => new Response(TEXT) });
        (globalThis as { DecompressionStream?: unknown }).DecompressionStream = undefined;
        expect(await fetch_svg_text(URL_SVG, signal())).toBe(TEXT);
        expect(asked).toEqual(['svg']);
    });

    test('is null when httpgd has no such plot', async () => {
        httpgd({});
        expect(await fetch_svg_text(URL_SVG, signal())).toBeNull();
    });

    test('stops unpacking past the size limit, and does not ask for the plain SVG', async () => {
        const bomb = Bun.gzipSync(new Uint8Array(50_000_000));
        expect(bomb.length).toBeLessThan(100_000);
        const asked = httpgd({ svgz: () => new Response(bomb), svg: () => new Response(TEXT) });
        await expect(fetch_svg_text(URL_SVG, signal(), 1_000_000)).rejects.toThrow('larger than 1000000 bytes');
        expect(asked).toEqual(['svgz']);
        expect(await fetch_svg_text(URL_SVG, signal(), 50_000_000)).toHaveLength(50_000_000);
    });

    test('a dropped connection or an abort is an error, not a second request', async () => {
        const dropped = httpgd({ svgz: () => Promise.reject(new TypeError('Failed to fetch')), svg: () => new Response(TEXT) });
        await expect(fetch_svg_text(URL_SVG, signal())).rejects.toThrow('Failed to fetch');
        expect(dropped).toEqual(['svgz']);
        const aborted = httpgd({ svgz: () => new Response(GZIPPED), svg: () => new Response(TEXT) });
        await expect(fetch_svg_text(URL_SVG, AbortSignal.abort())).rejects.toThrow();
        expect(aborted).toEqual(['svgz']);
    });
});
