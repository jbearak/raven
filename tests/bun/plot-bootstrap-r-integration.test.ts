import { describe, expect, test } from 'bun:test';
import { spawn } from 'bun';
import { mkdirSync, mkdtempSync, writeFileSync } from 'node:fs';
import * as net from 'node:net';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import {
    generate_profile_source,
    write_profile_file,
} from '../../editors/vscode/src/plot/r-bootstrap-profile';

const R_BIN = process.env.RAVEN_TEST_R_BIN ?? 'R';

async function r_with_httpgd_available(): Promise<boolean> {
    try {
        const proc = spawn({
            cmd: [
                R_BIN,
                '--vanilla',
                '--no-echo',
                '--quiet',
                '-e',
                'cat(requireNamespace("httpgd", quietly = TRUE) && utils::packageVersion("httpgd") >= "2.0.2")',
            ],
            stdout: 'pipe',
            stderr: 'pipe',
        });
        const out = await new Response(proc.stdout).text();
        await proc.exited;
        return out.trim().includes('TRUE');
    } catch {
        return false;
    }
}

const HAS_R_HTTPGD = await r_with_httpgd_available();

async function r_available(): Promise<boolean> {
    try {
        const proc = spawn({ cmd: [R_BIN, '--version'], stdout: 'ignore', stderr: 'ignore' });
        return (await proc.exited) === 0;
    } catch {
        return false;
    }
}

const HAS_R = await r_available();

type CapturedRequest = { headers: string; body: string };

async function start_capture_server(
    status: (r: CapturedRequest) => string = () => '200 OK',
): Promise<{
    port: number;
    requests: CapturedRequest[];
    waitForRequest: (
        predicate: (r: CapturedRequest) => boolean,
        timeoutMs: number,
    ) => Promise<CapturedRequest>;
    close: () => Promise<void>;
}> {
    const requests: CapturedRequest[] = [];
    const sockets = new Set<net.Socket>();
    const waiters: { predicate: (r: CapturedRequest) => boolean; resolve: (r: CapturedRequest) => void }[] = [];
    const server = net.createServer(socket => {
        sockets.add(socket);
        let buf = Buffer.alloc(0);
        let done = false;
        // Reply only once the whole body is in, as the extension's server
        // does. R closes without reading the reply; replying early resets
        // the connection and can drop the body.
        socket.on('data', chunk => {
            buf = Buffer.concat([buf, chunk]);
            const text = buf.toString('utf8');
            const sep = text.indexOf('\r\n\r\n');
            if (done || sep < 0) return;
            const headers = text.slice(0, sep);
            const length = Number(/^Content-Length: (\d+)$/im.exec(headers)?.[1] ?? 0);
            if (buf.length < sep + 4 + length) return;
            done = true;
            const req: CapturedRequest = { headers, body: text.slice(sep + 4) };
            requests.push(req);
            for (let i = waiters.length - 1; i >= 0; i--) {
                if (waiters[i].predicate(req)) {
                    waiters[i].resolve(req);
                    waiters.splice(i, 1);
                }
            }
            socket.end(`HTTP/1.0 ${status(req)}\r\nContent-Length: 0\r\n\r\n`);
        });
        socket.on('error', () => {});
        socket.on('close', () => sockets.delete(socket));
    });
    const port = await new Promise<number>(resolve => {
        server.listen(0, '127.0.0.1', () => {
            resolve((server.address() as net.AddressInfo).port);
        });
    });
    return {
        port,
        requests,
        waitForRequest(predicate, timeoutMs) {
            const existing = requests.find(predicate);
            if (existing) return Promise.resolve(existing);
            return new Promise<CapturedRequest>((resolve, reject) => {
                const entry = { predicate, resolve };
                waiters.push(entry);
                const timer = setTimeout(() => {
                    const idx = waiters.indexOf(entry);
                    if (idx >= 0) waiters.splice(idx, 1);
                    reject(new Error(`waitForRequest timed out after ${timeoutMs}ms`));
                }, timeoutMs);
                const wrapped = entry.resolve;
                entry.resolve = req => {
                    clearTimeout(timer);
                    wrapped(req);
                };
            });
        },
        close: () =>
            new Promise<void>(resolve => {
                for (const s of sockets) s.destroy();
                server.close(() => resolve());
            }),
    };
}

describe('R bootstrap end-to-end (real R subprocess)', () => {
    test.skipIf(!HAS_R_HTTPGD)(
        'sources profile cleanly and POSTs /session-ready without binary-connection error',
        async () => {
            const cap = await start_capture_server();
            const tmp = mkdtempSync(join(tmpdir(), 'raven-bootstrap-int-'));
            const profile_path = await write_profile_file(tmp, generate_profile_source());

            const proc = spawn({
                cmd: [
                    R_BIN,
                    '--interactive',
                    '--quiet',
                    '--no-save',
                    '--no-restore',
                ],
                cwd: tmp,
                env: {
                    ...process.env,
                    R_PROFILE_USER: profile_path,
                    RAVEN_ORIGINAL_R_PROFILE_USER: '',
                    RAVEN_SESSION_PORT: String(cap.port),
                    RAVEN_SESSION_TOKEN: 'test-token-deadbeef',
                    RAVEN_R_SESSION_ID: 'test-session-id-1',
                },
                stdin: 'pipe',
                stdout: 'pipe',
                stderr: 'pipe',
            });
            proc.stdin.write('invisible(NULL)\nq("no")\n');
            proc.stdin.end();
            // Wait for the /session-ready POST before tearing down the
            // capture server, instead of a flaky fixed-timer sleep.
            const ready = await cap.waitForRequest(
                r => r.headers.includes('POST /session-ready'),
                15_000,
            );

            const stderr = await new Response(proc.stderr).text();
            await new Response(proc.stdout).text();
            await proc.exited;
            await cap.close();

            // Bug guards: the previous text-mode socketConnection produced
            // these messages on every R startup and every plot.
            expect(stderr).not.toContain('session POST failed');
            expect(stderr).not.toContain('can only write to a binary connection');

            // Functional guard: the POST actually arrived with the right
            // token, session id, and httpgd endpoint fields.
            expect(ready.headers).toContain(
                'X-Raven-Session-Token: test-token-deadbeef',
            );
            expect(ready.body).toContain('test-session-id-1');
            expect(ready.body).toContain('"httpgdHost"');
            expect(ready.body).toContain('"httpgdPort"');
            expect(ready.body).toContain('"httpgdToken"');
        },
        20_000,
    );
});

type Session = { exit: number | null; output: string; posts: string[]; servers: string[] };

/**
 * Runs `lines` as top-level commands of an interactive R that loads the
 * generated profile. `posts` lists the bridge's POSTs in order:
 * `session-ready`, or `hsize/upid` for a plot-available. `servers` lists the
 * port and token of each session-ready. `exit` is null when R crashed or hung;
 * its crash menu waits for input, so R is killed.
 */
async function run_session(
    lines: string[],
    { user_profile = '', env = {}, status }: {
        user_profile?: string;
        env?: Record<string, string>;
        status?: (r: CapturedRequest) => string;
    } = {},
): Promise<Session> {
    const cap = await start_capture_server(status);
    const tmp = mkdtempSync(join(tmpdir(), 'raven-plot-hook-'));
    const user_profile_path = join(tmp, 'user-profile.R');
    writeFileSync(user_profile_path, user_profile);
    const proc = spawn({
        cmd: [R_BIN, '--interactive', '--quiet', '--no-save', '--no-restore'],
        cwd: tmp,
        env: {
            ...process.env,
            R_PROFILE_USER: await write_profile_file(tmp, generate_profile_source()),
            RAVEN_ORIGINAL_R_PROFILE_USER: user_profile_path,
            RAVEN_SESSION_PORT: String(cap.port),
            RAVEN_SESSION_TOKEN: 'test-token',
            RAVEN_R_SESSION_ID: 'test-session',
            RAVEN_DATA_VIEWER_DIR: '',
            ...env,
        },
        stdin: 'pipe',
        stdout: 'pipe',
        stderr: 'pipe',
    });
    let killed = false;
    const kill = () => {
        killed = true;
        proc.kill('SIGKILL');
    };
    const timer = setTimeout(kill, 20_000);
    let output = '';
    const collect = async (stream: ReadableStream<Uint8Array>) => {
        const decoder = new TextDecoder();
        for await (const chunk of stream) {
            output += decoder.decode(chunk, { stream: true });
            if (output.includes('*** caught ')) kill();
        }
    };
    proc.stdin.write([...lines, 'q("no")', ''].join('\n'));
    proc.stdin.flush();
    await Promise.all([collect(proc.stdout), collect(proc.stderr)]);
    const code = await proc.exited;
    clearTimeout(timer);
    // R closed every POST before it exited; let the last one be parsed.
    await Bun.sleep(50);
    await cap.close();
    const posts = cap.requests.map(r => {
        const path = /^POST \/(\S+)/.exec(r.headers)?.[1] ?? '?';
        if (path !== 'plot-available') return path;
        const body = JSON.parse(r.body) as { hsize: number; upid: number };
        return `${body.hsize}/${body.upid}`;
    });
    const servers = cap.requests.filter(r => r.headers.startsWith('POST /session-ready')).map(r => {
        const body = JSON.parse(r.body) as { httpgdPort: number; httpgdToken: string };
        return `${body.httpgdPort} ${body.httpgdToken}`;
    });
    return { exit: killed ? null : code, output, posts, servers };
}

const pages = (posts: string[]) => posts.map(p => p.split('/')[0]);

describe('plot hook with another graphics device open (real httpgd)', () => {
    test.skipIf(!HAS_R_HTTPGD)(
        'pdf() and png() leave R running, and later plots still reach the viewer',
        async () => {
            const s = await run_session([
                'plot(1)',
                'pdf("a.pdf")',
                'plot(2)',
                'invisible(dev.off())',
                'plot(3)',
                'png("b.png")',
                'plot(4)',
                'invisible(dev.off())',
                'cat(file.size("a.pdf") > 0, file.size("b.png") > 0, "\\n")',
                'points(1, 1)',
            ]);
            expect(s.output).not.toContain('*** caught');
            expect(s.exit).toBe(0);
            expect(s.output).toContain('TRUE TRUE');
            // plot(1), plot(3), then points() on the same page.
            expect(pages(s.posts)).toEqual(['session-ready', '1', '2', '2']);
        },
        25_000,
    );

    test.skipIf(!HAS_R_HTTPGD)(
        'closing the httpgd device is silent, and a reopened one is followed',
        async () => {
            const s = await run_session([
                'plot(1)',
                'graphics.off()',
                'x <- 1',
                'pdf("a.pdf")', // reuses httpgd's device number
                'plot(2)',
                'invisible(dev.off())',
                'httpgd::hgd(silent = TRUE)',
                'x <- 2',
                'plot(3)',
                'plot(4)',
                // In one command, and back at the page and update counts of before.
                '{ dev.off(); httpgd::hgd(silent = TRUE); plot(5); plot(6) }',
                'd <- httpgd::hgd_details(); cat("LAST", d$port, d$token, "\\n")',
            ]);
            expect(s.output).not.toContain('Raven:');
            expect(s.exit).toBe(0);
            expect(pages(s.posts)).toEqual([
                'session-ready', '1', 'session-ready', '1', '2', 'session-ready', '2',
            ]);
            expect(new Set(s.servers).size).toBe(3);
            expect(s.output).toContain(`LAST ${s.servers[2]} \n`);
        },
        25_000,
    );

    test.skipIf(!HAS_R_HTTPGD)(
        'the viewer may load plots, from the first device and from a reopened one',
        async () => {
            // The viewer's page has another origin than httpgd. httpgd 3 sends
            // no CORS headers unless asked, and the page then can't load plots.
            const check = 'local({ d <- httpgd::hgd_details(); con <- socketConnection("127.0.0.1", d$port, blocking = TRUE, open = "r+", timeout = 5); '
                + 'cat("GET /plots?token=", d$token, " HTTP/1.1\\r\\nHost: 127.0.0.1\\r\\nOrigin: http://viewer\\r\\nConnection: close\\r\\n\\r\\n", sep = "", file = con); '
                + 'cat("CORS", any(grepl("^access-control-allow-origin: [*]", readLines(con, 8), ignore.case = TRUE)), "\\n"); close(con) })';
            const s = await run_session([
                check,
                'invisible(dev.off())',
                'httpgd::hgd(silent = TRUE)',
                check,
            ]);
            expect(s.exit).toBe(0);
            expect(s.output.match(/CORS (TRUE|FALSE)/g)).toEqual(['CORS TRUE', 'CORS TRUE']);
        },
        25_000,
    );
});

/**
 * Installs stand-ins for httpgd and unigd, so the hook is tested where the
 * real ones aren't installed (CI). Like httpgd 2.x, `hgd_details()` and
 * `hgd_url()` end R (status 70) when the device isn't httpgd's.
 */
async function install_stubs(unigd_exports: string): Promise<string> {
    const root = mkdtempSync(join(tmpdir(), 'raven-httpgd-stub-'));
    const lib = join(root, 'lib');
    mkdirSync(lib);
    const pkg = (name: string, version: string, imports: string, ns: string, code: string) => {
        const dir = join(root, name);
        mkdirSync(join(dir, 'R'), { recursive: true });
        writeFileSync(
            join(dir, 'DESCRIPTION'),
            `Package: ${name}\nVersion: ${version}\nTitle: Stub\nDescription: Stub.\n` +
                `License: GPL-3\nAuthor: Raven\nMaintainer: Raven <raven@example.invalid>\n${imports}`,
        );
        writeFileSync(join(dir, 'NAMESPACE'), ns);
        writeFileSync(join(dir, 'R', 'stub.R'), code);
        return dir;
    };
    const unigd = pkg('unigd', '0.1.0', '', unigd_exports, `
state <- new.env()
state$hsize <- state$upid <- 0L
draw <- function(new_page) {
    if (new_page) state$hsize <- state$hsize + 1L
    state$upid <- state$upid + 1L
    invisible()
}
ugd_id <- function(index = 0, limit = 1, which = grDevices::dev.cur(), state = FALSE) {
    if (names(which) != "unigd") stop("Device is not of type unigd.")
    s <- get("state", envir = topenv())
    list(state = list(hsize = s$hsize, upid = s$upid, active = TRUE), plots = list())
}
`);
    const httpgd = pkg('httpgd', '2.0.2', 'Imports: unigd\n', 'import(unigd)\nexport(hgd, hgd_details, hgd_url)\n', `
hgd <- function(..., cors = getOption("httpgd.cors", FALSE)) {
    s <- asNamespace("unigd")$state
    s$hsize <- s$upid <- 0L
    s$port <- if (is.null(s$port)) 9L else s$port + 1L
    s$cors <- cors
    grDevices::pdf(NULL)
    d <- .Devices
    d[[grDevices::dev.cur()]] <- "unigd"
    assign(".Devices", d, envir = baseenv())
    invisible()
}
hgd_details <- function(which = grDevices::dev.cur()) {
    if (!identical(names(which), "unigd")) {
        cat("STUB CRASH\\n")
        quit("no", status = 70, runLast = FALSE)
    }
    list(host = "127.0.0.1", port = asNamespace("unigd")$state$port, token = "tok")
}
hgd_url <- function(endpoint = "live", which = grDevices::dev.cur()) {
    d <- hgd_details(which)
    paste0("http://", d$host, ":", d$port, "/", endpoint)
}
`);
    const proc = spawn({
        cmd: [R_BIN, 'CMD', 'INSTALL', '--no-docs', `--library=${lib}`, unigd, httpgd],
        env: { ...process.env, R_LIBS: lib },
        stdout: 'pipe',
        stderr: 'pipe',
    });
    const [err] = await Promise.all([
        new Response(proc.stderr).text(),
        new Response(proc.stdout).text(),
    ]);
    if ((await proc.exited) !== 0) throw new Error(`stub install failed:\n${err}`);
    return lib;
}

describe('plot hook with stub httpgd and unigd (any R)', () => {
    test.skipIf(!HAS_R)(
        'never asks httpgd about another device, and posts each change once',
        async () => {
            const lib = await install_stubs('export(ugd_id)\n');
            const s = await run_session(
                [
                    'draw <- unigd:::draw',
                    'draw(TRUE)',
                    'x <- 1',
                    'draw(FALSE)',
                    'pdf(NULL)',
                    'x <- 2',
                    'invisible(dev.off())',
                    'draw(TRUE)',
                    'f <- function() { pdf(NULL); stop("left open") }',
                    'f()',
                    'x <- 3',
                    'graphics.off()',
                    'x <- 4',
                    'draw(TRUE)',
                    'cat("END", "OK\\n")',
                ],
                { env: { R_LIBS: lib } },
            );
            expect(s.output).not.toContain('STUB CRASH');
            expect(s.output).toContain('END OK');
            expect(s.output).not.toContain('Raven:');
            expect(s.exit).toBe(0);
            expect(s.posts).toEqual(['session-ready', '1/1', '1/2', '2/3']);
        },
        40_000,
    );

    test.skipIf(!HAS_R)(
        'announces a reopened device with its first plot, and again only if that failed',
        async () => {
            const lib = await install_stubs('export(ugd_id)\n');
            let refused = 0;
            const s = await run_session(
                [
                    'draw <- unigd:::draw',
                    'cors <- function() cat("CORS", unigd:::state$cors, "\\n")',
                    'cors()',
                    'draw(TRUE)',
                    'invisible(dev.off())',
                    'httpgd::hgd()',
                    'cors()',
                    'x <- 1',
                    'draw(TRUE)', // same counts as the first device
                    'draw(FALSE)',
                    '{ dev.off(); httpgd::hgd(); draw(TRUE) }', // refused
                    'x <- 2',
                    'draw(FALSE)',
                    'cat("END", "OK\\n")',
                ],
                {
                    env: { R_LIBS: lib },
                    status: r => r.body.includes('"httpgdPort":11,') && refused++ === 0
                        ? '400 Bad Request' : '200 OK',
                },
            );
            expect(s.output).toContain('END OK');
            expect(s.output).not.toContain('Raven:');
            expect(s.exit).toBe(0);
            expect(s.output.match(/CORS (TRUE|FALSE)/g)).toEqual(['CORS TRUE', 'CORS TRUE']);
            expect(s.posts).toEqual([
                'session-ready', '1/1',
                'session-ready', '1/1', '1/2',
                'session-ready', 'session-ready', '1/2',
            ]);
            expect(s.servers).toEqual(['9 tok', '10 tok', '11 tok', '11 tok']);
        },
        40_000,
    );

    test.skipIf(!HAS_R)(
        "keeps the user's httpgd.cors for devices they open",
        async () => {
            const lib = await install_stubs('export(ugd_id)\n');
            const s = await run_session(
                ['x <- unigd:::state$cors', 'httpgd::hgd()', 'cat("CORS", x, unigd:::state$cors, "\\n")'],
                { user_profile: 'options(httpgd.cors = FALSE)\n', env: { R_LIBS: lib } },
            );
            expect(s.output).toContain('CORS TRUE FALSE');
        },
        40_000,
    );

    test.skipIf(!HAS_R)(
        "survives httpgd failing to start while the user's profile has a device open",
        async () => {
            const lib = await install_stubs('export(ugd_id)\n');
            const s = await run_session(['cat("END", "OK\\n")'], {
                user_profile: 'for (i in 1:62) grDevices::pdf(NULL)\n',
                env: { R_LIBS: lib },
            });
            expect(s.output).not.toContain('STUB CRASH');
            expect(s.output).toContain('Raven: could not start httpgd: too many open devices');
            expect(s.output).toContain('END OK');
            expect(s.exit).toBe(0);
            expect(s.posts).toEqual([]);
        },
        40_000,
    );

    test.skipIf(!HAS_R)(
        'stays off, and leaves the default device alone, when unigd has no ugd_id()',
        async () => {
            const lib = await install_stubs('');
            const s = await run_session(
                ['cat("DEVICES", length(dev.list()), "\\n")', 'pdf(NULL)', 'cat("END", "OK\\n")'],
                { env: { R_LIBS: lib } },
            );
            expect(s.output.match(/Raven: .*no ugd_id\(\)/g)).toHaveLength(1);
            expect(s.output).toContain('DEVICES 0');
            expect(s.output).toContain('END OK');
            expect(s.exit).toBe(0);
            expect(s.posts).toEqual([]);
        },
        40_000,
    );
});
