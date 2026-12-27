// The R `View()` writer's file contract (design F1), checked with a real R
// subprocess through the bootstrap profile. No session port is set, so
// View() writes its Arrow file and skips the POST (no local socket needed).
// Skipped when R or the arrow package is unavailable.
import { describe, expect, test } from 'bun:test';
import { spawn } from 'bun';
import { mkdirSync, mkdtempSync, readFileSync, readdirSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { ArrowSliceReader } from '../../editors/vscode/src/data-viewer/arrow-reader';
import { formatCell } from '../../editors/vscode/src/data-viewer/display-format';
import {
    generate_profile_source,
    write_profile_file,
} from '../../editors/vscode/src/plot/r-bootstrap-profile';
import { rng } from './_helpers/arrow-fixture-writer';

const R_BIN = process.env.RAVEN_TEST_R_BIN ?? 'R';

async function rWith(pkg: string): Promise<boolean> {
    try {
        const p = spawn({
            cmd: [R_BIN, '--vanilla', '--quiet', '--no-echo', '-e',
                `cat(if (requireNamespace("${pkg}", quietly = TRUE)) "OK" else "NO")`],
            stdout: 'pipe', stderr: 'pipe',
        });
        const out = await new Response(p.stdout).text();
        await p.exited;
        return out.includes('OK');
    } catch {
        return false;
    }
}

const HAS_ARROW = await rWith('arrow');
const HAS_HAVEN = HAS_ARROW && (await rWith('haven'));

// CI sets RAVEN_TEST_REQUIRE_LIVE_SUITES=1: a missing R or arrow fails here
// instead of skipping every test below. (haven stays optional.)
test.if(process.env.RAVEN_TEST_REQUIRE_LIVE_SUITES === '1')('prerequisites (required on this run)', () => {
    expect({ R_with_arrow: HAS_ARROW }).toEqual({ R_with_arrow: true });
});

async function runR(rCode: string): Promise<{ stdout: string; stderr: string; files: string[] }> {
    const tmp = mkdtempSync(join(tmpdir(), 'raven-dv-writer-'));
    const dv = join(tmp, 'dv');
    mkdirSync(dv);
    const profile = await write_profile_file(tmp, generate_profile_source());
    const p = spawn({
        cmd: [R_BIN, '--quiet', '--no-save', '--no-restore', '-e', rCode],
        cwd: tmp,
        env: {
            ...process.env,
            R_PROFILE_USER: profile,
            RAVEN_ORIGINAL_R_PROFILE_USER: '',
            RAVEN_DATA_VIEWER_DIR: dv,
            RAVEN_R_SESSION_ID: 'writer',
            RAVEN_SESSION_PORT: '',
            RAVEN_SESSION_TOKEN: '',
        },
        stdout: 'pipe', stderr: 'pipe',
    });
    const stdout = await new Response(p.stdout).text();
    const stderr = await new Response(p.stderr).text();
    await p.exited;
    const files = readdirSync(dv).filter(f => f.endsWith('.arrow')).map(f => join(dv, f));
    return { stdout, stderr, files };
}

function schemaMd(r: ArrowSliceReader): Map<string, string> {
    return (r as any).reader.schema.metadata;
}

function fieldsMd(r: ArrowSliceReader): Record<string, Record<string, string>> {
    return JSON.parse(schemaMd(r).get('raven.fields') ?? '{}');
}

describe('View() writer (real R)', () => {
    test.skipIf(!HAS_ARROW)('viewing never touches .Random.seed', async () => {
        const r = await runR([
            'set.seed(42); s0 <- .Random.seed',
            'View(data.frame(x = 1:3, y = c("a", "b", "c")))',
            'View(mtcars)',
            'cat("SEED_SAME=", identical(s0, .Random.seed), "\\n", sep = "")',
            // A session that never used the RNG must not gain a seed.
            'rm(.Random.seed, envir = globalenv()); View(1:5)',
            'cat("SEED_ABSENT=", !exists(".Random.seed", envir = globalenv()), "\\n", sep = "")',
        ].join('\n'));
        expect(r.stdout).toContain('SEED_SAME=TRUE');
        expect(r.stdout).toContain('SEED_ABSENT=TRUE');
        expect(r.files.length).toBe(3);
    }, 60_000);

    test.skipIf(!HAS_ARROW)('schema metadata: nrow, chunk_rows, session zone; type tags; subsecond digits', async () => {
        const r = await runR([
            'n <- 3L',
            'df <- data.frame(i = 1:3, d = c(1.5, NA, 3), s = c("a", NA, "c"), l = c(TRUE, NA, FALSE),',
            '  f = factor(c("x", "y", NA)), o = factor(c("x", "y", "x"), ordered = TRUE),',
            '  dt = as.Date("2024-01-01") + 0:2,',
            '  t0 = as.POSIXct("2024-01-01 12:00:00", tz = "UTC") + 0:2,',
            '  t3 = as.POSIXct("2024-01-01 12:00:00", tz = "UTC") + c(0, 0.5, 0.123),',
            '  t6 = as.POSIXct("2024-01-01 12:00:00", tz = "UTC") + c(0, 0.000001, NA),',
            '  dur = as.difftime(c(1, 2.25, 3), units = "mins"),',
            '  stringsAsFactors = FALSE)',
            'df$cp <- complex(real = 1:3, imaginary = 1)',
            'df$lst <- I(list(1, "a", TRUE))',
            'View(df)',
            'tz <- tryCatch(Sys.timezone(), error = function(e) NA_character_)',
            'if (is.null(tz) || length(tz) != 1L || is.na(tz) || !nzchar(tz)) tz <- Sys.getenv("TZ")',
            'if (!nzchar(tz)) tz <- "UTC"',
            'cat("SESSION_TZ=", tz, "\\n", sep = "")',
        ].join('\n'));
        expect(r.files.length).toBe(1);
        const reader = await ArrowSliceReader.open(r.files[0]);
        const md = schemaMd(reader);
        expect(md.get('raven.nrow')).toBe('3');
        expect(md.get('raven.chunk_rows')).toBe('65536');
        const tz = /^SESSION_TZ=(.*)$/m.exec(r.stdout)?.[1]?.trim();
        expect(md.get('raven.session_tz')).toBe(tz);
        const f = fieldsMd(reader);
        const tags = Object.fromEntries(Object.entries(f).map(([k, v]) => [k, v['raven.type_tag']]));
        expect(tags).toEqual({
            i: '<int>', d: '<dbl>', s: '<chr>', l: '<lgl>', f: '<fct>', o: '<ord>', dt: '<date>',
            t0: '<dttm>', t3: '<dttm>', t6: '<dttm>', dur: '<drtn mins>', cp: '<cpl>', lst: '<list>',
        });
        expect(f.t0['raven.subsecond_digits']).toBe('0');
        expect(f.t3['raven.subsecond_digits']).toBe('3');
        expect(f.t6['raven.subsecond_digits']).toBe('6');
        expect(f.dur['raven.subsecond_digits']).toBe('0');   // 2.25 min = 135 s
        expect(f.d['raven.subsecond_digits']).toBeUndefined();
        // Existing conventions survive alongside the new keys.
        expect(f.o['raven.original_class']).toBe('ordered/factor');
        expect(reader.geometrySource).toBe('metadata');
        await reader.close();
    }, 60_000);

    test.skipIf(!HAS_HAVEN)('value-labelled columns get +lbl tags', async () => {
        const r = await runR([
            'df <- data.frame(id = 1:2)',
            'df$a <- haven::labelled(c(1, 2), c(lo = 1, hi = 2))',
            'df$b <- haven::labelled(c(1L, 2L), c(lo = 1L, hi = 2L))',
            'df$c <- haven::labelled(c("x", "y"), c(Ex = "x"))',
            'View(df)',
        ].join('\n'));
        const reader = await ArrowSliceReader.open(r.files[0]);
        const f = fieldsMd(reader);
        expect(f.a['raven.type_tag']).toBe('<dbl+lbl>');
        expect(f.b['raven.type_tag']).toBe('<int+lbl>');
        expect(f.c['raven.type_tag']).toBe('<chr+lbl>');
        await reader.close();
    }, 60_000);

    test.skipIf(!HAS_ARROW)('chunk_rows scales with width: 1,024-row batches at 2,100 doubles', async () => {
        const r = await runR([
            'm <- matrix(as.double(seq_len(2100L * 2500L)), nrow = 2500L)',
            'df <- as.data.frame(m)',
            'View(df)',
        ].join('\n'));
        const reader = await ArrowSliceReader.open(r.files[0]);
        // max(1024, min(65536, 2^21 %/% 2100)) = 1024.
        expect(schemaMd(reader).get('raven.chunk_rows')).toBe('1024');
        expect(reader.geometrySource).toBe('metadata');
        expect(Array.from(reader.batchStarts)).toEqual([0, 1024, 2048, 2500]);
        await reader.close();
    }, 60_000);

    test.skipIf(!HAS_ARROW)('arrow never writes a batch longer than chunk_size, even for a chunked column', async () => {
        // The premise behind arithmetic batch starts. A character column over
        // 2 GB arrives as a multi-chunk array; arrow then splits batches at
        // chunk boundaries too, so batches can be shorter (irregular) but
        // never longer. The reader's checks must reject the metadata then.
        const r = await runR([
            'tbl <- arrow::Table$create(',
            '  s = arrow::chunked_array(as.character(1:3), as.character(4:7), as.character(8:10)),',
            '  x = arrow::chunked_array(1:10))',
            'tbl <- tbl$ReplaceSchemaMetadata(list("raven.nrow" = "10", "raven.chunk_rows" = "4"))',
            'arrow::write_feather(tbl, file.path(Sys.getenv("RAVEN_DATA_VIEWER_DIR"), "chunked.arrow"),',
            '  chunk_size = 4L, compression = "uncompressed")',
        ].join('\n'));
        const reader = await ArrowSliceReader.open(r.files[0]);
        const starts = Array.from(reader.batchStarts);
        const lengths = starts.slice(1).map((s, i) => s - starts[i]);
        expect(Math.max(...lengths)).toBeLessThanOrEqual(4);
        expect(lengths.reduce((a, b) => a + b, 0)).toBe(10);
        // Irregular (3/4/3 or finer), so the metadata check fails and the
        // reader parsed headers instead of trusting chunk_rows.
        expect(reader.geometrySource).toBe('headers');
        const out = await reader.getRows({ start: 0, end: 10, columns: [0, 1], viewportGeneration: 1 });
        expect(out.rows.map(row => row[0])).toEqual(Array.from({ length: 10 }, (_, i) => String(i + 1)));
        await reader.close();
    }, 60_000);

    test.skipIf(!HAS_ARROW)('rownames: explicit kept, compact and zero-row never materialized', async () => {
        const r = await runR([
            'View(mtcars)',                                     // explicit character rownames
            'View(data.frame(x = 1:3))',                        // compact automatic
            'View(data.frame(x = integer()))',                  // zero rows
            'View(data.frame(x = 1:3, row.names = c(5L, 7L, 9L)))', // explicit integer rownames
        ].join('\n'));
        expect(r.files.length).toBe(4);
        const readers = await Promise.all(r.files.sort().map(f => ArrowSliceReader.open(f)));
        const [mt, compact, empty, intRn] = readers;
        const mtCols = mt.schema.columns;
        expect(mtCols[0].name).toBe('rowname');
        expect(mtCols[0].isRowname).toBe(true);
        expect(mtCols[0].typeTag).toBe('<chr>');
        expect(mtCols.slice(1).map(c => c.name)).toEqual(
            ['mpg', 'cyl', 'disp', 'hp', 'drat', 'wt', 'qsec', 'vs', 'am', 'gear', 'carb']);
        const first = await mt.getRows({ start: 0, end: 2, columns: [0, 1], viewportGeneration: 1 });
        expect(first.rows).toEqual([['Mazda RX4', 21], ['Mazda RX4 Wag', 21]]);
        expect(compact.schema.columns.map(c => c.name)).toEqual(['x']);
        expect(empty.schema.columns.map(c => c.name)).toEqual(['x']);
        expect(intRn.schema.columns.map(c => c.name)).toEqual(['rowname', 'x']);
        const ir = await intRn.getRows({ start: 0, end: 3, columns: [0], viewportGeneration: 1 });
        expect(ir.rows.map(row => row[0])).toEqual(['5', '7', '9']);
        await Promise.all(readers.map(x => x.close()));
    }, 60_000);

    test.skipIf(!HAS_ARROW)('rownames: an existing rowname column becomes .rowname, then ..rowname', async () => {
        const r = await runR([
            'df <- data.frame(rowname = c("p", "q"), v = 1:2, row.names = c("a", "b"))',
            'View(df)',
            'df2 <- data.frame(rowname = 1:2, .rowname = 3:4, row.names = c("a", "b"))',
            'View(df2)',
            'm <- matrix(1:4, 2, dimnames = list(c("r1", "r2"), c("rowname", "z")))',
            'View(m)',
        ].join('\n'));
        const readers = await Promise.all(r.files.sort().map(f => ArrowSliceReader.open(f)));
        const [a, b, m] = readers;
        expect(a.schema.columns.map(c => c.name)).toEqual(['.rowname', 'rowname', 'v']);
        expect(a.schema.columns.map(c => !!c.isRowname)).toEqual([true, false, false]);
        expect(b.schema.columns.map(c => c.name)).toEqual(['..rowname', 'rowname', '.rowname']);
        expect(m.schema.columns.map(c => c.name)).toEqual(['.rowname', 'rowname', 'z']);
        expect(m.schema.columns[0].isRowname).toBe(true);
        const rows = await a.getRows({ start: 0, end: 2, columns: [0, 1], viewportGeneration: 1 });
        expect(rows.rows).toEqual([['a', 'p'], ['b', 'q']]);
        await Promise.all(readers.map(x => x.close()));
    }, 60_000);

    test.skipIf(!HAS_ARROW)('rownames keep column attributes (labels, factor levels) intact', async () => {
        const r = await runR([
            'df <- data.frame(f = factor(c("lo", "hi")), n = c(1.5, 2), row.names = c("a", "b"))',
            'attr(df$n, "label") <- "A number"',
            'View(df)',
        ].join('\n'));
        const reader = await ArrowSliceReader.open(r.files[0]);
        const cols = reader.schema.columns;
        expect(cols.map(c => c.name)).toEqual(['rowname', 'f', 'n']);
        expect(cols[1].typeTag).toBe('<fct>');
        expect(cols[1].dictionary).toEqual(['hi', 'lo']);
        expect(cols[2].variableLabel).toBe('A number');
        await reader.close();
    }, 60_000);

    test.skipIf(!HAS_ARROW)('compact rownames at 1e7 rows are never materialized', async () => {
        // A materialized character rowname column would add ~80 MB and
        // seconds; the frame must come through with just its own column.
        const r = await runR([
            'df <- data.frame(x = seq_len(1e7))',
            't0 <- proc.time()[["elapsed"]]',
            'stopifnot(.row_names_info(df, 1L) < 0L)',
            'View(df)',
            'cat("ELAPSED=", proc.time()[["elapsed"]] - t0, "\\n", sep = "")',
        ].join('\n'));
        const reader = await ArrowSliceReader.open(r.files[0]);
        expect(reader.schema.columns.map(c => c.name)).toEqual(['x']);
        expect(reader.nrow).toBe(10_000_000);
        const elapsed = Number(/ELAPSED=([\d.]+)/.exec(r.stdout)?.[1]);
        expect(elapsed).toBeLessThan(20);
        await reader.close();
    }, 120_000);

    test.skipIf(!HAS_ARROW)('POSIXct without a tzone takes the session zone; NA and NaN round-trip distinctly', async () => {
        const r = await runR([
            'Sys.setenv(TZ = "America/Chicago")',
            // as.POSIXct() without tz gives tzone "", which arrow writes
            // with no zone: R shows it in the session zone.
            't <- as.POSIXct(c("2024-07-01 09:00:00", "2024-07-02 09:00:00"))',
            'stopifnot(identical(attr(t, "tzone"), ""))',
            'df <- data.frame(t = t, u = as.POSIXct(c("2024-07-01", "2024-07-02"), tz = "Asia/Tokyo"),',
            '  d = c(NA_real_, NaN))',
            'View(df)',
        ].join('\n'));
        const reader = await ArrowSliceReader.open(r.files[0]);
        const [t, u] = reader.schema.columns;
        expect(u.timeZone).toBe('Asia/Tokyo');
        expect(u.timeZoneSource).toBe('column');
        expect(t.timeZoneSource).toBe('session');
        expect(t.timeZone).toBe(schemaMd(reader).get('raven.session_tz'));
        const rows = await reader.getRows({ start: 0, end: 2, columns: [2], viewportGeneration: 1 });
        expect(rows.rows.map(x => x[0])).toEqual([null, { _: 'nan' }]);
        await reader.close();
    }, 60_000);

    test.skipIf(!HAS_ARROW)('a difftime column reads back in its own units, as its <drtn unit> tag says', async () => {
        const r = await runR([
            'View(data.frame(h = as.difftime(c(1, 2), units = "hours"),',
            '                m = as.difftime(c(1.5, NA), units = "mins")))',
        ].join('\n'));
        expect(r.files.length).toBe(1);
        const reader = await ArrowSliceReader.open(r.files[0]);
        const cols = reader.schema.columns;
        expect(cols.map(c => c.typeTag)).toEqual(['<drtn hours>', '<drtn mins>']);
        const cells = async (col: number) => [
            (await reader.getCellText(0, col, 100)).text,
            (await reader.getCellText(1, col, 100)).text,
        ];
        expect(await cells(0)).toEqual(['1', '2']);
        expect(await cells(1)).toEqual(['1.5', null]);
        await reader.close();
    }, 60_000);

    test.skipIf(!HAS_ARROW)('a difftime column keeps its variable label and its class', async () => {
        const r = await runR([
            'df <- data.frame(h = as.difftime(c(1, 2), units = "hours"))',
            'attr(df$h, "label") <- "Hours worked"',
            'attr(df$h, "labels") <- c(short = 1)',
            'View(df)',
        ].join('\n'));
        const reader = await ArrowSliceReader.open(r.files[0]);
        const f = fieldsMd(reader);
        expect(f.h['raven.variable_label']).toBe('Hours worked');
        expect(f.h['raven.original_class']).toBe('difftime');
        expect(JSON.parse(f.h['raven.value_labels'])).toEqual({ '1': 'short' });
        await reader.close();
    }, 60_000);

    // haven's read_xpt() drops the trailing dot and a default width
    // (`PERCENT8`, `PERCENTN`, `DOLLAR`), so the formats the viewer reads
    // after a normal XPT import are these spellings.
    test.skipIf(!HAS_HAVEN)('SAS formats after a write_xpt / read_xpt round trip', async () => {
        const fmts: [string, number, string][] = [
            ['PERCENT8.2', 0.25, '25.00%'],
            ['PERCENT8.', 0.25, '25%'],
            ['PERCENT.', -0.25, '(25%)'],
            ['PERCENTN10.1', -0.25, '-25.0%'],
            ['PERCENTN.', 0.25, '25%'],
            ['DOLLAR10.2', 1234.5, '$1,234.50'],
            ['DOLLAR.', 1234.5, '$1,235'],
            ['COMMA10.2', 1234.5, '1,234.50'],
            ['COMMA9.', 1234.5, '1,235'],
            ['F8.', 3.6, '4'],
            ['Z5.', 42, '00042'],
            // Not in the table: the toolbar digits.
            ['BEST12.', 1.23456, '1.235'],
        ];
        const r = await runR([
            `fmts <- c(${fmts.map(f => JSON.stringify(f[0])).join(', ')})`,
            `vals <- c(${fmts.map(f => String(f[1])).join(', ')})`,
            'df <- as.data.frame(setNames(as.list(vals), paste0("v", seq_along(vals))))',
            'for (i in seq_along(fmts)) attr(df[[i]], "format.sas") <- fmts[i]',
            // Dates come back as Date, whatever their format.
            'df$d <- as.Date("2024-03-05"); attr(df$d, "format.sas") <- "DATE9."',
            'p <- tempfile(fileext = ".xpt"); haven::write_xpt(df, p)',
            'x <- haven::read_xpt(p)',
            'cat("FORMATS=", paste(vapply(x, function(c) attr(c, "format.sas"), ""), collapse = ","), "\\n", sep = "")',
            'View(x)',
        ].join('\n'));
        // The spellings haven produces, for the record.
        expect(r.stdout).toContain('FORMATS=PERCENT8.2,PERCENT8,PERCENT,PERCENTN10.1,PERCENTN,DOLLAR10.2,DOLLAR,COMMA10.2,COMMA9,F8,Z5,BEST12,DATE9');
        const reader = await ArrowSliceReader.open(r.files[0]);
        const cols = reader.schema.columns;
        const batch = await reader.getBatch(0);
        for (let i = 0; i < fmts.length; i++) {
            const x = batch.getChildAt(i)!.get(0) as number;
            expect([cols[i].format, formatCell(x, cols[i], undefined, { labelsOn: true, formatOn: true, digits: 3 }).text])
                .toEqual([fmts[i][0].replace(/\.$/, ''), fmts[i][2]]);
        }
        expect(cols[fmts.length].arrowType.startsWith('Date')).toBe(true);
        await reader.close();
    }, 60_000);

    // The writer addresses columns by position: a name would reach the
    // first of two columns that share it, or no column for an empty name.
    test.skipIf(!HAS_ARROW)('duplicate names: each column gets its own conversion and metadata', async () => {
        const r = await runR([
            'df <- data.frame(id = 1:2)',
            'df$a <- as.difftime(c(1, 2), units = "hours")',
            'df$b <- as.difftime(c(1, 2), units = "mins")',
            'attr(df$b, "label") <- "Minutes"',
            'names(df) <- c("id", "d", "d")',
            'View(df)',
        ].join('\n'));
        expect(r.files).toHaveLength(1);
        const reader = await ArrowSliceReader.open(r.files[0]);
        const cols = reader.schema.columns;
        expect(cols.map(c => c.name)).toEqual(['id', 'd', 'd']);
        expect(cols.map(c => c.typeTag)).toEqual(['<int>', '<drtn hours>', '<drtn mins>']);
        expect(cols.map(c => c.variableLabel)).toEqual([undefined, undefined, 'Minutes']);
        const cell = async (row: number, col: number) => (await reader.getCellText(row, col, 100)).text;
        expect([await cell(0, 1), await cell(0, 2), await cell(1, 2)]).toEqual(['1', '1', '2']);
        await reader.close();
    }, 60_000);

    test.skipIf(!HAS_ARROW)('an empty column name opens', async () => {
        const r = await runR([
            'df <- data.frame(id = 1:3, x = c(10, 20, 30), y = c("a", "b", "c"))',
            'names(df)[2] <- ""',
            // R echoes its input, so the marker is assembled at run time.
            'tryCatch(View(df), error = function(e) cat(paste0("VIEW_", "ERROR="), conditionMessage(e), sep = ""))',
        ].join('\n'));
        expect(r.stdout).not.toContain('VIEW_ERROR');
        expect(r.files).toHaveLength(1);
        const reader = await ArrowSliceReader.open(r.files[0]);
        expect(reader.schema.columns.map(c => [c.name, c.typeTag])).toEqual([['id', '<int>'], ['', '<dbl>'], ['y', '<chr>']]);
        expect((await reader.getCellText(2, 1, 100)).text).toBe('30');
        await reader.close();
    }, 60_000);
});

// The writer quotes whole vectors of labels at once, encodes a frame's
// columns in a plain list, and describes most list cells without format().
// These tests hold the plain rules it must agree with, on random data:
//   RAVEN_VIEW_SEED=7 bun test ./tests/bun/data-viewer-writer-r.test.ts
const SEED = Number(process.env.RAVEN_VIEW_SEED ?? 1);

/** Runs R code that is too long for a command line. */
function runScript(code: string): ReturnType<typeof runR> {
    const path = join(mkdtempSync(join(tmpdir(), 'raven-dv-script-')), 'script.R');
    writeFileSync(path, code);
    return runR(`source(${JSON.stringify(path)})`);
}

/** A JSON string as View() must write it: ASCII only, one character at a
 *  time. */
function quoted(text: string): string {
    const short: Record<string, string> = { '"': '\\"', '\\': '\\\\', '\b': '\\b', '\t': '\\t', '\n': '\\n', '\f': '\\f', '\r': '\\r' };
    let out = '"';
    for (let i = 0; i < text.length; i++) {
        const code = text.charCodeAt(i);
        out += short[text[i]] ?? (code >= 32 && code < 127 ? text[i] : `\\u${code.toString(16).padStart(4, '0')}`);
    }
    return `${out}"`;
}

const jsonMap = (entries: [string, string][]): string => `{${entries.map(([k, v]) => `${quoted(k)}:${v}`).join(',')}}`;

describe('View() writer against the plain rules (real R)', () => {
    test.skipIf(!HAS_ARROW)('names, labels and factor levels are quoted character by character', async () => {
        const g = rng(SEED);
        const pieces = [...'ab Z09~!#[]^_`{}|:,', '"', '\\', '\\"', '\n', '\t', '\r', '\f', '\b', '\u0001', '\u007f', 'é', 'ÿ', '你', '😀', '\u2028', '\ufeff', 'NA'];
        const text = (): string => Array.from({ length: Math.floor(g() * 6) }, () => pieces[Math.floor((g() < 0.6 ? 0.4 : 1) * g() * pieces.length)]).join('');
        const texts = (n: number): string[] => {
            const out = new Set<string>();
            while (out.size < n) out.add(text());
            return [...out];
        };
        // One in five of the texts Latin-1 can hold is marked as that.
        const inR = (t: string): string => {
            const utf8 = t === '' ? '""' : `intToUtf8(c(${[...t].map(c => c.codePointAt(0)).join(',')}))`;
            return /^[\x01-\x7e\xa1-\xff]*$/.test(t) && g() < 0.2 ? `iconv(${utf8}, "UTF-8", "latin1")` : utf8;
        };
        const vector = (ts: string[]): string => `c(${ts.map(inR).join(',\n')})`;
        const levels = texts(300), plain = Array.from({ length: 200 }, (_, i) => `id-${i}`), labels = texts(40);
        const names = texts(5).map((t, i) => `${t}${i}`), label = `${text()}x`;
        const r = await runScript([
            `df <- data.frame(a = factor(1:3, levels = 1:300), b = factor(1:3, levels = 1:200), c = c(1, 2.5, 3), d = 1:3, e = 1:3)`,
            `levels(df$a) <- ${vector(levels)}`,
            `levels(df$b) <- sprintf("id-%d", 0:199)`,
            `attr(df$c, "labels") <- setNames(seq(0.5, by = 0.5, length.out = 40), ${vector(labels)})`,
            `attr(df$d, "label") <- ${inR(label)}`,
            `names(df) <- ${vector(names)}`,
            'View(df)',
            // The same names twice, so that metadata goes by position.
            `names(df)[5] <- names(df)[1]`,
            'View(df)',
        ].join('\n'));
        expect(r.stderr).not.toContain('Error');
        const byCode = (ls: string[]): string => jsonMap(ls.map((l, i) => [String(i + 1), quoted(l)]));
        const factor: [string, string][] = [['raven.original_class', quoted('factor')], ['raven.type_tag', quoted('<fct>')]];
        const integer: [string, string][] = [['raven.original_class', quoted('integer')], ['raven.type_tag', quoted('<int>')]];
        const fields = [
            jsonMap([['raven.value_labels', quoted(byCode(levels))], ...factor]),
            jsonMap([['raven.value_labels', quoted(byCode(plain))], ...factor]),
            jsonMap([
                ['raven.value_labels', quoted(jsonMap(labels.map((l, i) => [String((i + 1) / 2), quoted(l)])))],
                ['raven.original_class', quoted('numeric')], ['raven.type_tag', quoted('<dbl+lbl>')],
            ]),
            jsonMap([['raven.variable_label', quoted(label)], ...integer]),
            jsonMap(integer),
        ];
        const [byName, byPosition] = await Promise.all(r.files.sort().map(f => ArrowSliceReader.open(f)));
        expect(schemaMd(byName).get('raven.fields')).toBe(jsonMap(names.map((n, i) => [n, fields[i]])));
        expect(schemaMd(byPosition).get('raven.fields_by_position')).toBe(`[${fields.join(',')}]`);
        expect(byName.schema.columns.map(c => c.name)).toEqual(names);
        await Promise.all([byName.close(), byPosition.close()]);
    }, 60_000);

    test.skipIf(!HAS_ARROW)('50,000 factor levels are not quoted one by one', async () => {
        // Quoting a text by itself calls utf8ToInt().
        const r = await runR([
            'n <- 50000L; quoted <- 0L',
            'trace("utf8ToInt", quote(assign("quoted", quoted + 1L, globalenv())), print = FALSE, where = baseenv())',
            'View(data.frame(id = factor(sprintf("id-%05d", seq_len(n)))))',
            'cat("QUOTED=", quoted, ";\\n", sep = "")',
            'View(data.frame(id = factor("\\u00e9")))',
            'cat("ACCENTED=", quoted, ";\\n", sep = "")',
        ].join('\n'));
        expect(r.stdout).toContain('QUOTED=0;');
        // The count works: an accented level is quoted by itself.
        expect(r.stdout).toMatch(/ACCENTED=[1-9]/);
        expect(r.files).toHaveLength(2);
    }, 60_000);

    test.skipIf(!HAS_ARROW)('a class with a slow [[<- gives the same file, without calling it', async () => {
        // dplyr's [[<- on a grouped tibble regroups every row.
        const r = await runR([
            `set.seed(${SEED}); n <- 3000L; pick <- function(x) sample(x, n, TRUE)`,
            'df <- data.frame(d = pick(c(rnorm(50), NA, NaN, Inf)), i = pick(c(1:9, NA)), s = pick(c("a", "\\u00e9", NA)), l = pick(c(TRUE, NA)),',
            '  f = factor(pick(c("u", "v", NA))), day = as.Date("2024-01-01") + pick(0:99), at = as.POSIXct("2024-01-01", tz = "UTC") + pick(0:99) / 4,',
            '  took = as.difftime(pick(1:9), units = "hours"))',
            'df$cp <- complex(real = pick(1:3), imaginary = 1)',
            'df$l2 <- lapply(pick(0:2), seq_len)',
            'attr(df$i, "labels") <- c(One = 1L); attr(df$i, "label") <- "Count"; attr(df$d, "format.stata") <- "%9.2f"',
            'assigned <- 0L',
            '`[[<-.slow` <- function(x, i, value) { assigned <<- assigned + 1L; NextMethod() }',
            'View(df)',
            'class(df) <- c("slow", "data.frame"); View(df)',
            'cat("ASSIGNED=", assigned, ";\\n", sep = "")',
        ].join('\n'));
        expect(r.stdout).toContain('ASSIGNED=0;');
        expect(r.files).toHaveLength(2);
        const [plain, slow] = r.files.sort().map(f => readFileSync(f));
        expect(plain.length).toBeGreaterThan(100_000);
        expect(slow.equals(plain)).toBe(true);
    }, 60_000);

    test.skipIf(!HAS_ARROW)('a list cell shows its value, or its type and size as a tibble does', async () => {
        const cells: [string, string | null][] = [
            // One value, or one text, shows itself.
            ['1.5', '1.5'], ['"a"', 'a'], ['TRUE', 'TRUE'], ['c(name = 2L)', '2'], ['as.Date("2024-01-02")', '2024-01-02'], ['factor("u")', 'u'],
            ['y ~ x', 'y ~ x'], ['quote(f(x))', 'f(x)'], ['list(1:2)', '1, 2'], ['1i', '0+1i'], ['strrep("z", 3000)', `${'z'.repeat(256)}…`],
            ['structure(1:2, class = "one_text")', 'one text'],
            // Missing.
            ['NULL', null], ['NA', null], ['NA_character_', null], ['list(NA)', null],
            // More than one value. These showed NA.
            ['1:3', '<int [3]>'], ['c(1.5, NA)', '<dbl [2]>'], ['c("a", "b")', '<chr [2]>'], ['c(NA, NA)', '<lgl [2]>'], ['character()', '<chr [0]>'],
            ['c(1i, 2i)', '<cpl [2]>'], ['as.raw(1:2)', '<raw [2]>'], ['seq_len(1234)', '<int [1,234]>'], ['matrix(1:6, 2)', '<int [2 × 3]>'],
            ['factor(c("u", "v"))', '<fct [2]>'], ['factor(c("u", "v"), ordered = TRUE)', '<ord [2]>'], ['as.Date("2024-01-01") + 0:1', '<date [2]>'],
            ['as.POSIXct(0:1, tz = "UTC")', '<dttm [2]>'], ['as.POSIXlt(as.POSIXct(0:1, tz = "UTC"))', '<dttm [2]>'],
            ['as.difftime(1:2, units = "mins")', '<drtn mins [2]>'], ['structure(c(1, 2), labels = c(A = 1), class = "haven_labelled")', '<dbl+lbl [2]>'],
            ['list()', '<list [0]>'], ['list(1, "a")', '<list [2]>'], ['list(a = 1, b = 2)', '<named list [2]>'], ['I(list(1, 2))', '<list [2]>'], ['I(1:3)', '<int [3]>'],
            ['data.frame(x = 1:2, y = 1)', '<df [2 × 2]>'], ['data.frame()', '<df [0 × 0]>'],
            ['structure(data.frame(x = 1:2, y = 1), class = c("tbl_df", "tbl", "data.frame"))', '<tibble [2 × 2]>'],
            // With these in a list column View() stopped with an error.
            ['data.frame(x = 1:3)', '<df [3 × 1]>'], ['data.frame(x = 1)', '<df [1 × 1]>'],
            // No size.
            ['lm(mpg ~ wt, mtcars)', '<lm>'], ['function(x) {\nx + 1\n}', '<fn>'], ['quote({ a; b })', '<language>'],
            ['structure(1:2, class = "no_text")', '<int [2]>'],
        ];
        const r = await runR([
            'format.one_text <- function(x, ...) "one text"; format.no_text <- function(x, ...) stop("no")',
            // A comma for decimals must not reach the sizes.
            'options(OutDec = ",")',
            `cells <- list(${cells.map(c => c[0]).join(', ')})`,
            'df <- data.frame(i = seq_along(cells)); df$cell <- cells; options(OutDec = ".")',
            'View(df); options(OutDec = ","); View(df)',
            // Its columns are not its rows.
            'df <- data.frame(i = 1:4); df$packed <- data.frame(a = 1:4, b = 1:4); View(df)',
        ].join('\n'));
        expect(r.stderr).not.toContain('big.mark');
        const files = r.files.sort();
        expect(files).toHaveLength(3);
        const column = async (file: string): Promise<(string | null)[]> => {
            const reader = await ArrowSliceReader.open(file);
            const texts = await Promise.all(Array.from({ length: reader.nrow }, async (_, i) => (await reader.getCellText(i, 1, 2000)).text));
            await reader.close();
            return texts;
        };
        const shown = await column(files[0]);
        expect(cells.map(([code], i) => [code, shown[i]])).toEqual(cells);
        expect((await column(files[1])).filter(t => t?.startsWith('<'))).toEqual(cells.map(c => c[1]).filter(t => t?.startsWith('<')) as string[]);
        expect(await column(files[2])).toEqual([null, null, null, null]);
    }, 60_000);

    test.skipIf(!HAS_ARROW)('random list cells agree with format(), which is not asked about data frames', async () => {
        const r = await runR([
            `set.seed(${SEED}); n <- 600L`,
            'kinds <- list(int = function(k) sample(9L, k, TRUE), dbl = function(k) round(rnorm(k), 3), chr = function(k) sample(c("a", "\\u00e9", ""), k, TRUE),',
            '  lgl = function(k) sample(c(TRUE, FALSE, NA), k, TRUE), fct = function(k) factor(sample(c("u", "v"), k, TRUE)),',
            '  date = function(k) as.Date("2024-01-01") + sample(99L, k, TRUE), list = function(k) as.list(sample(9L, k, TRUE)),',
            '  df = function(k) data.frame(a = seq_len(k), b = seq_len(k)), own_df = function(k) structure(data.frame(a = seq_len(k)), class = c("own_df", "data.frame")))',
            'kind <- sample(names(kinds), n, TRUE)',
            'cells <- lapply(kind, function(k) kinds[[k]](sample(0:4, 1L)))',
            // The plain rule: one text shows itself, the rest its type and size.
            'plain <- mapply(function(v, k) {',
            '  if (!is.data.frame(v)) { if (length(v) == 1L && is.na(v)) return(NA_character_); s <- format(v); if (length(s) == 1L) return(unname(s)) }',
            '  paste0("<", k, " [", paste(if (is.null(dim(v))) length(v) else dim(v), collapse = " \\u00d7 "), "]>")',
            '}, cells, kind)',
            'df <- data.frame(plain = plain); df$cell <- cells',
            'formatted <- 0L; format.data.frame <- format.own_df <- function(x, ...) { formatted <<- formatted + 1L; "text" }',
            'View(df); cat("FORMATTED=", formatted, ";\\n", sep = "")',
        ].join('\n'));
        expect(r.stdout).toContain('FORMATTED=0;');
        const reader = await ArrowSliceReader.open(r.files[0]);
        const { rows } = await reader.getRows({ start: 0, end: 600, columns: [0, 1], viewportGeneration: 1 });
        await reader.close();
        expect(rows.length).toBe(600);
        expect(rows.map(row => row[1])).toEqual(rows.map(row => row[0]));
        expect(new Set(rows.map(row => String(row[0]).replace(/\d+/g, ''))).size).toBeGreaterThan(9);
    }, 60_000);
});
