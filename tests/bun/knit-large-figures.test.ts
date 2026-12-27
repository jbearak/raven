/**
 * Large figures in the Knit Preview (`editors/vscode/src/knit/large-figures.ts`).
 *
 * The first half needs no R. The second half knits real documents and skips
 * without R and knitr; each document is knitted with and without the script,
 * so "unchanged" always means byte-for-byte equal to a knit that never heard
 * of it. Only base graphics are used, so knitr is the one package needed.
 */
import { afterAll, beforeEach, describe, expect, it, mock } from 'bun:test';
import { execFile, spawnSync } from 'node:child_process';
import * as fs from 'node:fs';
import * as os from 'node:os';
import * as path from 'node:path';
import { promisify } from 'node:util';
import { inlineLocalImagesAsDataUrls } from '../../editors/vscode/src/knit/inline-images';
import {
    hasRasterFigure,
    isRasterFigure,
    LARGE_FIGURES_R,
    LARGE_FIGURES_R_FILENAME,
    RASTER_FIGURE_MARKER,
    WORD_FIGURES_LUA,
} from '../../editors/vscode/src/knit/large-figures';
import { buildKnitExpression, type KnitExpressionInput } from '../../editors/vscode/src/knit/r-expression';
import {
    __resetSessionStateForTests,
    cleanupCurrentSession,
    initSessionState,
} from '../../editors/vscode/src/knit/session-state';

const scratch = fs.mkdtempSync(path.join(os.tmpdir(), 'raven-large-figures-'));
afterAll(() => fs.rmSync(scratch, { recursive: true, force: true }));

const PNG_1X1 = 'iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==';
const RASTER_SVG = `<?xml version="1.0" encoding="UTF-8"?>
<svg ${RASTER_FIGURE_MARKER}="png" xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink" width="288pt" height="216pt" viewBox="0 0 288 216">
<image width="288" height="216" preserveAspectRatio="none" xlink:href="data:image/png;base64,${PNG_1X1}"/>
</svg>
`;
const VECTOR_SVG = '<?xml version="1.0" encoding="UTF-8"?>\n<svg xmlns="http://www.w3.org/2000/svg" width="9pt" height="9pt" viewBox="0 0 9 9">\n</svg>\n';

function writeFigure(dir: string, name: string, svg: string): void {
    fs.mkdirSync(path.join(dir, 'figure'), { recursive: true });
    fs.writeFileSync(path.join(dir, 'figure', name), svg);
}

function newDir(name: string): string {
    return fs.mkdtempSync(path.join(scratch, `${name}-`));
}

describe('raster figures downstream', () => {
    it('recognizes the marker only on the root element', () => {
        expect(isRasterFigure(Buffer.from(RASTER_SVG))).toBe(true);
        expect(isRasterFigure(Buffer.from(VECTOR_SVG))).toBe(false);
        const late = VECTOR_SVG.replace('</svg>', `${' '.repeat(600)}<text>${RASTER_FIGURE_MARKER}</text></svg>`);
        expect(isRasterFigure(Buffer.from(late))).toBe(false);
    });

    it('finds a raster figure in nested figure directories', async () => {
        const dir = newDir('find');
        expect(await hasRasterFigure(path.join(dir, 'missing'))).toBe(false);
        writeFigure(dir, 'a-1.svg', VECTOR_SVG);
        expect(await hasRasterFigure(dir)).toBe(false);
        fs.mkdirSync(path.join(dir, 'figure', 'sub'));
        fs.writeFileSync(path.join(dir, 'figure', 'sub', 'b-1.svg'), RASTER_SVG);
        expect(await hasRasterFigure(dir)).toBe(true);
    });

    // The shell replaces marked images with sanitized SVG nodes, and the
    // sanitizer drops <image>, so marking one would blank the plot.
    it('does not offer a raster figure for recoloring', () => {
        const dir = newDir('inline');
        writeFigure(dir, 'vector.svg', VECTOR_SVG);
        writeFigure(dir, 'raster.svg', RASTER_SVG);
        const html = inlineLocalImagesAsDataUrls(
            '<img src="figure/vector.svg"><img src="figure/raster.svg">', dir, undefined, { markSvgPlots: true },
        );
        const [vector, raster] = html.split('><');
        expect(vector).toContain('data-raven-plot-svg="true"');
        expect(raster).toContain('src="data:image/svg+xml;base64,');
        expect(raster).not.toContain('data-raven-plot-svg');
    });
});

// --- The commands around it, with a fake `vscode` ---------------------------

interface FakeWebview { html: string; cspSource: string }
const panels: Array<{ webview: FakeWebview; title: string }> = [];
let settings: Record<string, unknown> = {};
/** Makes the next build of the panel's HTML fail, as V8 does past 512 MB. */
let failNextShell: Error | null = null;
const event = () => ({ dispose() {} });
const uri = (fsPath: string) => ({ fsPath, path: fsPath, scheme: 'file', toString: () => `file://${fsPath}` });

mock.module('vscode', () => ({
    ColorThemeKind: { Light: 1, Dark: 2, HighContrast: 3, HighContrastLight: 4 },
    ProgressLocation: { Notification: 15 },
    ThemeIcon: class { constructor(readonly id: string) {} },
    Uri: { file: uri, joinPath: (base: { fsPath: string }, ...parts: string[]) => uri(path.join(base.fsPath, ...parts)) },
    ViewColumn: { Beside: -2, One: 1 },
    version: '1.110.0',
    commands: { executeCommand: async () => undefined, registerCommand: event },
    env: { remoteName: undefined },
    extensions: { all: [], getExtension: () => undefined, onDidChange: event },
    window: {
        activeColorTheme: { kind: 1 },
        onDidChangeActiveColorTheme: event,
        showErrorMessage: async () => undefined,
        showInformationMessage: async () => undefined,
        showWarningMessage: async () => undefined,
        withProgress: async (_o: unknown, task: (p: unknown, t: unknown) => Promise<unknown>) =>
            task({}, { onCancellationRequested: event }),
        createWebviewPanel: () => {
            const webview = {
                html: '',
                get cspSource() {
                    const err = failNextShell;
                    failNextShell = null;
                    if (err) throw err;
                    return 'https://csp';
                },
                asWebviewUri: (u: unknown) => u,
                onDidReceiveMessage: event,
                postMessage: async () => true,
            };
            const panel = {
                webview, title: '', viewColumn: 1, iconPath: undefined,
                onDidChangeViewState: event, onDidDispose: event, reveal() {}, dispose() {},
            };
            panels.push(panel);
            return panel;
        },
    },
    workspace: {
        isTrusted: true,
        textDocuments: [],
        workspaceFolders: undefined,
        getConfiguration: (section?: string) => ({
            get: (key: string, fallback: unknown) => settings[section ? `${section}.${key}` : key] ?? fallback,
        }),
        getWorkspaceFolder: () => undefined,
        onDidChangeConfiguration: event,
        openTextDocument: async (u: { fsPath: string }) => ({
            uri: u, isDirty: false, languageId: 'rmd', getText: () => fs.readFileSync(u.fsPath, 'utf8'),
        }),
    },
}));

function outputChannel() {
    const lines: string[] = [];
    return { lines, append() {}, appendLine: (line: string) => { lines.push(line); }, show() {} };
}

describe('which knits load the script', () => {
    beforeEach(async () => {
        settings = { 'raven.rConsole.activation': 'enabled' };
        await cleanupCurrentSession(false);
        __resetSessionStateForTests();
        initSessionState({ sessionId: `large-${process.pid}`, workspaceUri: null });
    });
    afterAll(async () => {
        await cleanupCurrentSession(false);
        __resetSessionStateForTests();
    });

    async function expressionFor(yaml: string): Promise<{ expression: string; output: ReturnType<typeof outputChannel> }> {
        const { __runKnitCommandForTest } = await import('../../editors/vscode/src/knit/knit-commands');
        const doc = path.join(newDir('cmd'), 'report.Rmd');
        fs.writeFileSync(doc, `---\n${yaml}\n---\n\nBody\n`);
        const output = outputChannel();
        let expression = '';
        await __runKnitCommandForTest({
            uri: uri(doc) as never,
            output: output as never,
            inFlight: new Set(),
            context: { subscriptions: [], extensionUri: uri(scratch) } as never,
            deps: {
                runKnit: async (o: { expression: string }) => {
                    expression = o.expression;
                    const script = /sys\.source\('([^']+)'/.exec(o.expression);
                    if (script) expect(fs.readFileSync(script[1], 'utf8')).toBe(LARGE_FIGURES_R);
                    return { exitCode: 1, signal: null, stdout: '', stderr: '', cancelled: false, timedOut: false };
                },
                getLanguageClient: () => undefined,
                runPostKnitRender: async () => undefined,
                showOrUpdatePanel: async () => ({ ok: true }),
            } as never,
        });
        expect(expression).toContain('knitr::knit(');
        return { expression, output };
    }

    it('loads it when SVG is only Raven\'s default', async () => {
        const { expression } = await expressionFor('output: html_document');
        expect(expression).toContain(LARGE_FIGURES_R_FILENAME);
        // After the options it changes, before the knit it changes.
        expect(expression.indexOf('dev = .raven_dev')).toBeLessThan(expression.indexOf('sys.source'));
        expect(expression.indexOf('sys.source')).toBeLessThan(expression.indexOf('knitr::knit('));
    });

    it.each([
        ['a supported device', 'svg'],
        ['another supported device', 'png'],
        ['a device Raven ignores', 'svglite'],
    ])('leaves the document alone when the YAML names %s', async (_label, dev) => {
        const { expression } = await expressionFor(`output:\n  html_document:\n    dev: ${dev}`);
        expect(expression).not.toContain('sys.source');
    });

    // R drops an `-e` expression over 10,000 bytes, then waits for input.
    it('keeps the script itself out of the R command line', async () => {
        const { expression } = await expressionFor('output: html_document');
        expect(expression.length).toBeLessThan(2500);
    });
});

describe('a report too large for the panel', () => {
    async function show(html: string) {
        const { KnitOutputPanel } = await import('../../editors/vscode/src/knit/knit-output-panel');
        const dir = newDir('panel');
        const outputPath = path.join(dir, 'report.html');
        fs.writeFileSync(outputPath, html);
        const output = outputChannel();
        const result = await KnitOutputPanel.showOrUpdate(
            { subscriptions: [], extensionUri: uri(scratch) } as never,
            { sourceUri: uri(path.join(dir, 'report.Rmd')) as never, outputPath, output: output as never },
        );
        return { result, output, html: panels.at(-1)!.webview.html };
    }

    // Fails before the fix: the RangeError escaped and the panel stayed empty.
    it('says so in the panel, with the toolbar still there', async () => {
        failNextShell = new RangeError('Invalid string length');
        const { result, output, html } = await show('<p>REPORT BODY</p>');
        expect(result).toEqual({ ok: true });
        expect(html).toContain('This report is too large to preview.');
        expect(html).toContain('dev: png');
        expect(html).toContain('raven-knit-refresh');
        expect(html).not.toContain('REPORT BODY');
        expect(output.lines.join('\n')).toContain('Invalid string length');
    });

    it('does not blame the size for any other failure', async () => {
        failNextShell = new Error('something else');
        const { html, output } = await show('<p>REPORT BODY</p>');
        expect(html).toContain('Raven could not show this preview.');
        expect(html).not.toContain('too large');
        expect(output.lines.join('\n')).toContain('something else');
    });

    it('shows an ordinary report unchanged', async () => {
        const { html } = await show('<p>REPORT BODY</p>');
        expect(html).toContain('REPORT BODY');
        expect(html).not.toContain('too large');
    });
});

const PANDOC = spawnSync('pandoc', ['--version']).status === 0;

describe.skipIf(!PANDOC)('Word export', () => {
    it('gives Pandoc the PNG at the figure\'s size, and leaves other images alone', () => {
        const dir = newDir('word');
        writeFigure(dir, 'big one-1.svg', RASTER_SVG);
        writeFigure(dir, 'small-1.svg', VECTOR_SVG);
        fs.writeFileSync(path.join(dir, 'filter.lua'), WORD_FIGURES_LUA);
        const out = spawnSync('pandoc', ['-f', 'markdown', '-t', 'json', '--lua-filter=filter.lua'], {
            cwd: dir,
            encoding: 'utf8',
            input: '![a](<figure/big one-1.svg>)\n\n![b](figure/small-1.svg)\n\n![c](figure/missing.svg)\n\n'
                + '![d](<figure/big one-1.svg>){width=50%}\n',
        });
        expect(out.stderr).toBe('');
        const images: Array<{ src: string; attributes: string[][] }> = [];
        JSON.parse(out.stdout, (_key, value) => {
            if (value && value.t === 'Image') images.push({ src: value.c[2][0], attributes: value.c[0][2] });
            return value;
        });
        const png = `data:image/png;base64,${PNG_1X1}`;
        expect(images).toEqual([
            { src: png, attributes: [['width', '288pt'], ['height', '216pt']] },
            { src: 'figure/small-1.svg', attributes: [] },
            { src: 'figure/missing.svg', attributes: [] },
            { src: png, attributes: [['width', '50%']] },
        ]);
    });
});

// --- Real knits --------------------------------------------------------------

const R = process.env.RAVEN_TEST_R_BIN ?? 'R';
const KNITR = spawnSync(R, ['--vanilla', '--no-echo', '-e',
    'cat(requireNamespace("knitr", quietly = TRUE) && "sew" %in% getNamespaceExports("knitr") && capabilities("cairo"))'],
{ encoding: 'utf8' }).stdout?.endsWith('TRUE') ?? false;

interface Knit { markdown: string; figures: Map<string, Buffer>; cacheFiles: string[] }

/** Knit `source` in a directory of its own, as Raven does, `times` times. */
async function knit(source: string, withScript: boolean, times = 1): Promise<Knit> {
    const dir = newDir('knit');
    const doc = path.join(dir, 'doc.Rmd');
    fs.writeFileSync(doc, source);
    const input: KnitExpressionInput = {
        filePath: doc, outputPath: path.join(dir, 'out.md'), format: 'html_document',
        knitRootDir: dir, baseDir: dir, figPath: 'figure/', chunkOpts: { dev: 'svg' },
    };
    if (withScript) {
        input.largeFiguresScript = path.join(dir, LARGE_FIGURES_R_FILENAME);
        fs.writeFileSync(input.largeFiguresScript, LARGE_FIGURES_R);
    }
    for (let i = 0; i < times; i++) {
        // Rejects, with R's stderr in the message, when the knit fails.
        await promisify(execFile)(R, ['--no-save', '--no-restore', '--no-echo', '-e', buildKnitExpression(input)],
            { cwd: dir, timeout: 45_000 });
    }
    const figures = new Map<string, Buffer>();
    for (const name of fs.readdirSync(path.join(dir, 'figure')).sort()) {
        figures.set(name, fs.readFileSync(path.join(dir, 'figure', name)));
    }
    const cache = path.join(dir, 'cache');
    const cacheFiles = fs.existsSync(cache) ? fs.readdirSync(cache).sort() : [];
    return { markdown: fs.readFileSync(input.outputPath, 'utf8'), figures, cacheFiles };
}

/** Knit both ways, check the Markdown and file names match, and list the raster figures. */
async function compare(source: string, times = 1): Promise<{ raster: string[]; before: Knit; after: Knit }> {
    const [before, after] = await Promise.all([knit(source, false, times), knit(source, true, times)]);
    expect(after.markdown).toBe(before.markdown);
    expect([...after.figures.keys()]).toEqual([...before.figures.keys()]);
    expect(after.cacheFiles).toEqual(before.cacheFiles); // the names hold a hash of the chunk options
    const raster: string[] = [];
    for (const [name, bytes] of after.figures) {
        if (isRasterFigure(bytes)) {
            raster.push(name);
            expect(bytes.length).toBeLessThan(before.figures.get(name)!.length);
        } else {
            expect(bytes.equals(before.figures.get(name)!)).toBe(true);
        }
    }
    return { raster, before, after };
}

const chunk = (label: string, code: string, options = '') => `\`\`\`{r ${label}${options ? `, ${options}` : ''}}\n${code}\n\`\`\`\n\n`;
const DATA = chunk('data', 'set.seed(1)\nx <- rnorm(30000)\ny <- rnorm(30000)');
const TIMEOUT = 60_000;

describe.skipIf(!KNITR)('large figures in a real knit', () => {
    it('shrinks only the large figures and keeps their size', async () => {
        const { raster, before, after } = await compare(DATA
            + chunk('small', 'plot(cars)')
            + chunk('certain', 'plot(x, y, col = factor(x > 0))', 'fig.width=5, fig.height=3, fig.cap="A caption"') // counted, SVG never written
            + chunk('measured', 'plot(x[1:20000], y[1:20000])', 'out.width="50%"')               // SVG written, then replaced
            + chunk('zoomed', 'plot(x, y, xlim = c(3, 4))')                                    // many points, few drawn
            + chunk('faint', 'plot(x, y, col = ifelse(x > 3, "red", NA))')                      // the same
            + chunk('clear', 'grid::grid.points(x, y, gp = grid::gpar(alpha = 0))')
            + chunk('hidden', 'plot(x, y)', 'fig.show="hide"')
            // The second plot is sized by text and drawn right after a PNG, when
            // R may still have the PNG's text size (see `forget_text_size`).
            + chunk('text', 'plot(x, y)\nlibrary(grid); grid.newpage(); grid.rect(width = 0.5, height = unit(8, "strheight", "M"))')
            + chunk('after', 'plot(cars, main = "Mgy")\nknitr::opts_chunk$get("dev")\nruntime <- runif(2); runtime'));
        expect(raster).toEqual(['certain-1.svg', 'hidden-1.svg', 'measured-1.svg', 'text-1.svg']);
        const root = (svg: Buffer) => /width="[^"]+" height="[^"]+" viewBox="[^"]+"/.exec(svg.subarray(0, 400).toString())![0];
        for (const name of raster) {
            expect(root(after.figures.get(name)!)).toBe(root(before.figures.get(name)!));
            const png = Buffer.from(/base64,([^"]+)"/.exec(after.figures.get(name)!.toString())![1], 'base64');
            const inches = name.startsWith('certain') ? [5, 3] : [7, 7];
            expect([png.readUInt32BE(16), png.readUInt32BE(20)]).toEqual(inches.map((side) => side * 192));
        }
    }, TIMEOUT);

    it('never touches a device the author chose', async () => {
        const setup = chunk('setup', 'writeLines("knitr::opts_chunk$set(dev = \\"svg\\")", "setup.R")\nsource("setup.R")');
        expect((await compare(DATA
            + chunk('own', 'plot(x, y)', 'dev="svg"')
            + chunk('two', 'plot(x, y)', 'dev=c("svg", "png")')
            + chunk('process', 'plot(x, y)', 'fig.process=function(path) path')
            + chunk('animate', 'plot(x, y)', 'fig.show="animate", animation.hook=function(x, options) x')
            + setup
            + chunk('later', 'plot(x, y)'))).raster).toEqual([]);
    }, TIMEOUT);

    // Both SVGs are over the limit, but drawing a noisy line of 100,000 points
    // as a PNG takes R most of a minute, and time grows faster than length.
    // Without the guard this test times out.
    it('leaves dense lines as SVG instead of stalling on them', async () => {
        const { raster, after } = await compare(DATA
            + chunk('line', 'plot(rnorm(250000), type = "l")')
            + chunk('mixed', 'plot(x, y); lines(seq(-4, 4, length.out = 1e5), rnorm(1e5))'));
        expect(raster).toEqual([]);
        for (const svg of after.figures.values()) expect(svg.length).toBeGreaterThan(5_000_000);
    }, TIMEOUT);

    it.each(['TRUE', '2', '1'])('gives the same figures from the cache (cache=%s)', async (cache) => {
        const source = chunk('data', 'set.seed(1); x <- rnorm(30000)', `cache=${cache}`)
            + chunk('certain', 'plot(x)', `cache=${cache}`)
            + chunk('measured', 'plot(x[1:20000])', `cache=${cache}`);
        const { raster, after } = await compare(source, 2);
        expect(raster).toEqual(['certain-1.svg', 'measured-1.svg']);
        expect(after.cacheFiles.length).toBeGreaterThan(0);
    }, TIMEOUT);

    // A grob may use random numbers while it draws, and drawing the PNG must
    // not change what later chunks get. `fails` also covers the fallback: the
    // PNG can't be drawn, so the figure has to be the SVG knitr would write.
    it.each([[30000, false], [20000, false], [30000, true], [20000, true]])(
        'keeps random numbers and falls back to SVG (%i points, PNG fails: %p)', async (points, fails) => {
            const source = chunk('data', `set.seed(1); x <- rnorm(${points})`)
                + chunk('random', `library(grid)
draws <- function(x) {
  jitter <- runif(3)
  if (${fails ? 'TRUE' : 'FALSE'} && grepl("png", names(dev.cur()), ignore.case = TRUE)) stop("no PNG")
  setChildren(x, gList(pointsGrob(jitter, jitter)))
}
registerS3method("makeContent", "ravendraws", draws, envir = asNamespace("grid"))
plot(x); grid.draw(gTree(cl = "ravendraws"))`)
                + chunk('after', 'runif(3)');
            expect((await compare(source)).raster).toEqual(fails ? [] : ['random-1.svg']);
        }, TIMEOUT);

    it('stops keeping SVG once a document holds too much of it', async () => {
        const figures = Array.from({ length: 14 }, (_, i) =>
            chunk(`f${String(i).padStart(2, '0')}`, `plot(x[1:5500] + ${i}, y[1:5500])`)).join('');
        // Each is about 1.7 MB: under the limit for one figure, 24 MB together.
        expect((await compare(DATA + figures + chunk('small', 'plot(cars)'))).raster)
            .toEqual(['f11-1.svg', 'f12-1.svg', 'f13-1.svg']);
    }, TIMEOUT);

    it('leaves the knit alone when the script fails to load or knitr is too old', () => {
        const dir = newDir('old');
        // `sew` missing from the exports is what an old knitr looks like.
        const oldKnitr = LARGE_FIGURES_R.replace('"sew", "opts_hooks"', '"sew_missing", "opts_hooks"');
        for (const [name, script] of [['old.R', oldKnitr], ['broken.R', 'stop("broken")'], ['syntax.R', 'f <- (']]) {
            fs.writeFileSync(path.join(dir, name), script);
            const check = spawnSync(R, ['--no-save', '--no-restore', '--no-echo', '-e',
                `before <- knitr::opts_hooks$get(); knitr::opts_chunk$set(dev = "svg"); `
                + `m <- utils::getS3method("sew", "recordedplot", envir = asNamespace("knitr")); `
                + `try(sys.source("${path.join(dir, name)}", envir = new.env(parent = baseenv())), silent = TRUE); `
                + `cat(identical(before, knitr::opts_hooks$get()), is.null(comment(knitr::opts_chunk$get("dev"))), `
                + `identical(m, utils::getS3method("sew", "recordedplot", envir = asNamespace("knitr"))))`],
            { encoding: 'utf8' });
            expect(check.stdout).toBe('TRUE TRUE TRUE');
        }
    }, TIMEOUT);
});
