/**
 * The data-viewer folder holds a full copy of every data frame shown with
 * `View()`, so it must be readable only by its owner, also under the
 * common umask 022 on shared Linux hosts. These tests pin:
 *
 *   - a missing folder is created 0700, and an existing loose folder of
 *     this user's is set to 0700;
 *   - a symlinked folder is refused and left alone, and the activation
 *     sweep deletes nothing behind it;
 *   - the session server refuses `/view-data` for a folder it cannot make
 *     private.
 */
import { afterAll, afterEach, beforeEach, describe, expect, test } from 'bun:test';
import * as fs from 'node:fs';
import * as os from 'node:os';
import * as path from 'node:path';
import {
    ensurePrivateDataViewerDir,
    prepareDataViewerDir,
} from '../../editors/vscode/src/data-viewer/private-dir';
import { RSessionServer } from '../../editors/vscode/src/r-session-server';

const posix = process.platform !== 'win32';
const scratch: string[] = [];
let savedUmask = 0;

function scratchDir(): string {
    const d = fs.realpathSync(fs.mkdtempSync(path.join(os.tmpdir(), 'raven-dv-priv-')));
    scratch.push(d);
    return d;
}

const modeOf = (p: string) => fs.statSync(p).mode & 0o777;

beforeEach(() => { savedUmask = process.umask(0o022); });
afterEach(() => { process.umask(savedUmask); });
afterAll(() => {
    for (const d of scratch) fs.rmSync(d, { recursive: true, force: true });
});

describe.if(posix)('data-viewer folder privacy', () => {
    test('a missing folder is created 0700, with its missing parents', () => {
        const dir = path.join(scratchDir(), 'globalStorage', 'data-viewer');
        expect(ensurePrivateDataViewerDir(dir)).toEqual({ ok: true });
        expect(modeOf(dir)).toBe(0o700);
    });

    test('an existing folder readable by others is set to 0700', () => {
        const dir = path.join(scratchDir(), 'data-viewer');
        fs.mkdirSync(dir);
        fs.chmodSync(dir, 0o755);
        expect(ensurePrivateDataViewerDir(dir)).toEqual({ ok: true });
        expect(modeOf(dir)).toBe(0o700);
    });

    test('an owner-only folder missing write access is set to 0700', () => {
        const dir = path.join(scratchDir(), 'data-viewer');
        fs.mkdirSync(dir);
        fs.chmodSync(dir, 0o500);
        expect(ensurePrivateDataViewerDir(dir)).toEqual({ ok: true });
        expect(modeOf(dir)).toBe(0o700);
    });

    test('a symlinked folder is refused, left alone, and not swept', async () => {
        const root = scratchDir();
        const target = path.join(root, 'elsewhere');
        fs.mkdirSync(target);
        fs.chmodSync(target, 0o755);
        const old = path.join(target, 'unrelated.txt');
        fs.writeFileSync(old, 'keep me');
        const long_ago = new Date(Date.now() - 48 * 3600 * 1000);
        fs.utimesSync(old, long_ago, long_ago);
        const dir = path.join(root, 'data-viewer');
        fs.symlinkSync(target, dir);

        expect(ensurePrivateDataViewerDir(dir).ok).toBe(false);
        expect(await prepareDataViewerDir(dir, 24 * 3600 * 1000)).toBe(0);
        expect(fs.existsSync(old)).toBe(true);
        expect(modeOf(target)).toBe(0o755);
    });

    test('a private folder is swept of stale files', async () => {
        const dir = path.join(scratchDir(), 'data-viewer');
        fs.mkdirSync(dir, { mode: 0o755 });
        const stale = path.join(dir, 'old.arrow');
        fs.writeFileSync(stale, 'x');
        const long_ago = new Date(Date.now() - 48 * 3600 * 1000);
        fs.utimesSync(stale, long_ago, long_ago);
        expect(await prepareDataViewerDir(dir, 24 * 3600 * 1000)).toBe(1);
        expect(modeOf(dir)).toBe(0o700);
    });

    test('the session server refuses a file from a folder it cannot make private', async () => {
        const root = scratchDir();
        const target = path.join(root, 'elsewhere');
        fs.mkdirSync(target);
        const dir = path.join(root, 'data-viewer');
        fs.symlinkSync(target, dir);
        const file = path.join(target, 'snap.arrow');
        fs.writeFileSync(file, 'x');
        const server = new RSessionServer(dir);
        await server.start();
        const events: unknown[] = [];
        server.onEvent(e => events.push(e));
        try {
            const res = await fetch(`http://127.0.0.1:${server.port}/view-data`, {
                method: 'POST',
                headers: {
                    'content-type': 'application/json',
                    'x-raven-session-token': server.token,
                },
                body: JSON.stringify({
                    sessionId: 's', panelName: 'p', filePath: path.join(dir, 'snap.arrow'), nrow: 1,
                }),
            });
            expect(res.status).toBe(403);
            expect(events).toEqual([]);
        } finally {
            await server.stop();
        }
    });

    test('the session server refuses a request when the folder is a dangling symlink', async () => {
        const root = scratchDir();
        const dir = path.join(root, 'data-viewer');
        fs.symlinkSync(path.join(root, 'gone'), dir);
        const server = new RSessionServer(dir);
        await server.start();
        try {
            const res = await fetch(`http://127.0.0.1:${server.port}/view-data`, {
                method: 'POST',
                headers: {
                    'content-type': 'application/json',
                    'x-raven-session-token': server.token,
                },
                body: JSON.stringify({
                    sessionId: 's', panelName: 'p', filePath: path.join(dir, 'snap.arrow'), nrow: 1,
                }),
            });
            expect(res.status).toBe(403);
            expect(fs.existsSync(path.join(root, 'gone'))).toBe(false);
        } finally {
            await server.stop();
        }
    });

    test('the session server makes a loose folder private and accepts its file', async () => {
        const dir = path.join(scratchDir(), 'data-viewer');
        fs.mkdirSync(dir, { mode: 0o755 });
        const file = path.join(dir, 'snap.arrow');
        fs.writeFileSync(file, 'x');
        const server = new RSessionServer(dir);
        await server.start();
        try {
            const res = await fetch(`http://127.0.0.1:${server.port}/view-data`, {
                method: 'POST',
                headers: {
                    'content-type': 'application/json',
                    'x-raven-session-token': server.token,
                },
                body: JSON.stringify({ sessionId: 's', panelName: 'p', filePath: file, nrow: 1 }),
            });
            expect(res.status).toBe(200);
            expect(modeOf(dir)).toBe(0o700);
        } finally {
            await server.stop();
        }
    });
});
