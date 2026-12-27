/**
 * The long run of the fuzzer in `tests/bun/plot-webview-dense-svg.test.ts`, in
 * a real browser. The test uses jsdom's HTML parser; the webview uses
 * Chromium's, and equality has to hold there.
 *
 *   bun tests/bun/bench/plot-svg-fuzz.ts [seed] [seconds]
 *
 * It writes a page and prints its path. Open that in Chrome: it compares the
 * dense path with the whole-document one for that long (default 60 s) and
 * shows the counts, with the first few differences if there are any. Not part
 * of `bun test`.
 */
import { createRequire } from 'node:module';
import { mkdtempSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { Glob } from 'bun';

const root = join(import.meta.dir, '..', '..', '..');
const seed = Number(process.argv[2] ?? 1);
const seconds = Number(process.argv[3] ?? 60);
const fixtures = join(root, 'tests', 'fixtures', 'httpgd');
const real = await Promise.all(
    [...new Glob('dense-*.svg').scanSync(fixtures)].sort().map(f => Bun.file(join(fixtures, f)).text()),
);
const { buildSync } = createRequire(join(root, 'editors', 'vscode', 'package.json'))('esbuild');
const code: string = buildSync({
    stdin: {
        contents: `
            import { prepare_dense_svg, prepare_whole_svg } from './editors/vscode/src/plot/webview/prepare-svg';
            import { HOSTILE, svg_fuzzer } from './tests/bun/_helpers/svg-fuzz';
            const real = ${JSON.stringify(real)};
            const count = { documents: 0, dense: 0, different: 0, scripts_run: 0 };
            const examples = [];
            window.alert = () => { count.scripts_run++; };
            function compare(text, min_run) {
                count.documents++;
                const dense = prepare_dense_svg(text, min_run);
                if (dense === null) return;
                count.dense++;
                const whole = prepare_whole_svg(text);
                if (dense === whole) return;
                if (count.different++ < 3) examples.push({ text, dense, whole });
            }
            for (const text of [...real, ...HOSTILE.map(h => h[1])]) for (const run of [1, 2, 8]) compare(text, run);
            const fuzzer = svg_fuzzer(${seed}, real);
            const end = performance.now() + ${seconds * 1000};
            const out = document.querySelector('pre');
            (function slice(done) {
                const until = Math.min(end, performance.now() + 500);
                while (performance.now() < until) compare(fuzzer.next(), 1 + count.documents % 3);
                done = performance.now() >= end;
                out.textContent = JSON.stringify({ done, seed: ${seed}, ...count, examples }, null, 2);
                if (!done) setTimeout(slice);
            })();`,
        resolveDir: root,
        loader: 'js',
    },
    bundle: true,
    format: 'iife',
    write: false,
    nodePaths: [join(root, 'editors', 'vscode', 'node_modules')],
}).outputFiles[0].text;
const page = join(mkdtempSync(join(tmpdir(), 'raven-svg-fuzz-')), 'index.html');
await Bun.write(page, `<!doctype html><meta charset="utf-8"><title>Plot SVG fuzz</title><pre></pre><script>${code.replaceAll('</script', '<\\/script')}</script>`);
console.log(page);
