/**
 * The Knit Preview cache must live in a per-user, owner-only directory.
 *
 * On multi-user POSIX hosts (Linux, WSL, remote SSH) `os.tmpdir()` is a
 * shared, world-writable `/tmp`. A predictable shared root would let
 * another local account read rendered reports, plant symlinks that
 * redirect Raven's writes, or point the stale-session sweep's recursive
 * delete somewhere else. These tests pin the defenses:
 *
 *   - the root is `<tmp>/raven-knit-<uid>`, created 0700;
 *   - a pre-existing root that is a symlink, has group/other permission
 *     bits, or belongs to another uid is refused (a fresh `mkdtemp`
 *     directory is used instead) and never modified;
 *   - the reclaimers (`listSessionDirs`, `sweepStaleSessions`) enumerate
 *     and delete nothing under a root that fails the same check;
 *   - rendered HTML is written 0600.
 */
import { describe, it, expect, afterAll } from 'bun:test';
import * as fs from 'fs';
import * as os from 'os';
import * as path from 'path';
import {
    checkPrivateOwnedDir,
    ravenKnitRoot,
    ravenKnitRootResolution,
    resolveRavenKnitRoot,
} from '../../editors/vscode/src/knit/raven-knit-paths';
import { listSessionDirs } from '../../editors/vscode/src/knit/preview-persistence';
import { sweepStaleSessions } from '../../editors/vscode/src/knit/session-state';
import { writePrivateFileAtomic } from '../../editors/vscode/src/knit/private-file';

const posix = process.platform !== 'win32';
const uid = posix ? process.getuid!() : -1;
const scratch: string[] = [];

function scratchDir(label: string): string {
    const d = fs.mkdtempSync(path.join(os.tmpdir(), `raven-knit-priv-${label}-`));
    scratch.push(d);
    return d;
}

function mode(p: string): number {
    return fs.lstatSync(p).mode & 0o777;
}

/** Seed `<root>/wh/stale-sess/preview/h/doc.html` with mtimes 30 days old. */
function seedStaleSession(root: string): string {
    const sess = path.join(root, 'wh', 'stale-sess');
    const leaf = path.join(sess, 'preview', 'h');
    fs.mkdirSync(leaf, { recursive: true });
    fs.writeFileSync(path.join(leaf, 'doc.html'), 'private report');
    const old = new Date(Date.now() - 30 * 24 * 60 * 60 * 1000);
    for (const p of [leaf, path.join(sess, 'preview'), sess]) fs.utimesSync(p, old, old);
    return sess;
}

afterAll(() => {
    for (const d of scratch) {
        try { fs.rmSync(d, { recursive: true, force: true }); } catch { /* best-effort */ }
    }
});

describe.skipIf(!posix)('resolveRavenKnitRoot (POSIX)', () => {
    it('creates <tmp>/raven-knit-<uid> with mode 0700', () => {
        const tmp = scratchDir('fresh');
        const r = resolveRavenKnitRoot({ tmpdir: tmp });
        expect(r.status).toBe('canonical');
        expect(r.root).toBe(path.join(tmp, `raven-knit-${uid}`));
        expect(fs.lstatSync(r.root).isDirectory()).toBe(true);
        expect(mode(r.root)).toBe(0o700);
    });

    it('reuses an existing private root owned by the current user', () => {
        const tmp = scratchDir('reuse');
        const canonical = path.join(tmp, `raven-knit-${uid}`);
        fs.mkdirSync(canonical, { mode: 0o700 });
        fs.writeFileSync(path.join(canonical, 'keep.txt'), 'x');
        const r = resolveRavenKnitRoot({ tmpdir: tmp });
        expect(r).toEqual({ root: canonical, status: 'canonical' });
        expect(fs.existsSync(path.join(canonical, 'keep.txt'))).toBe(true);
    });

    it('refuses a world-writable pre-created root and falls back to a private mkdtemp dir', () => {
        const tmp = scratchDir('loose');
        const canonical = path.join(tmp, `raven-knit-${uid}`);
        fs.mkdirSync(canonical);
        fs.chmodSync(canonical, 0o777);
        const r = resolveRavenKnitRoot({ tmpdir: tmp });
        expect(r.status).toBe('fallback');
        expect(r.root).not.toBe(canonical);
        expect(path.dirname(r.root)).toBe(tmp);
        expect(mode(r.root)).toBe(0o700);
        // The refused root is left exactly as found.
        expect(mode(canonical)).toBe(0o777);
    });

    it('refuses a root that is a symlink, without touching its target', () => {
        const tmp = scratchDir('link');
        const target = scratchDir('link-target');
        fs.chmodSync(target, 0o755);
        const canonical = path.join(tmp, `raven-knit-${uid}`);
        fs.symlinkSync(target, canonical);
        const r = resolveRavenKnitRoot({ tmpdir: tmp });
        expect(r.status).toBe('fallback');
        expect(r.root).not.toBe(canonical);
        expect(fs.lstatSync(canonical).isSymbolicLink()).toBe(true);
        expect(mode(target)).toBe(0o755);
    });

    it('uses a per-user name, not the legacy shared raven-knit', () => {
        const tmp = scratchDir('legacy');
        fs.mkdirSync(path.join(tmp, 'raven-knit'), { mode: 0o777 });
        const r = resolveRavenKnitRoot({ tmpdir: tmp });
        expect(path.basename(r.root)).toBe(`raven-knit-${uid}`);
    });

    it('the process-wide ravenKnitRoot() is a private directory', () => {
        const root = ravenKnitRoot();
        expect(path.basename(root).startsWith(`raven-knit-${uid}`)).toBe(true);
        expect(checkPrivateOwnedDir(root)).toEqual({ ok: true });
        expect(mode(root)).toBe(0o700);
    });
});

describe.skipIf(!posix)('checkPrivateOwnedDir (POSIX)', () => {
    it('accepts a 0700 directory owned by the caller', () => {
        const d = scratchDir('ok');
        fs.chmodSync(d, 0o700);
        expect(checkPrivateOwnedDir(d)).toEqual({ ok: true });
    });

    it('rejects a directory owned by another uid', () => {
        const d = scratchDir('uid');
        fs.chmodSync(d, 0o700);
        expect(checkPrivateOwnedDir(d, uid + 1).ok).toBe(false);
    });

    it('rejects group/other permission bits', () => {
        const d = scratchDir('bits');
        fs.chmodSync(d, 0o750);
        expect(checkPrivateOwnedDir(d).ok).toBe(false);
    });

    it('rejects a symlink to a private directory', () => {
        const target = scratchDir('sym-target');
        fs.chmodSync(target, 0o700);
        const link = path.join(scratchDir('sym'), 'root');
        fs.symlinkSync(target, link);
        expect(checkPrivateOwnedDir(link).ok).toBe(false);
    });

    it('rejects a regular file and a missing path', () => {
        const f = path.join(scratchDir('file'), 'f');
        fs.writeFileSync(f, 'x');
        expect(checkPrivateOwnedDir(f).ok).toBe(false);
        expect(checkPrivateOwnedDir(path.join(f, 'missing')).ok).toBe(false);
    });
});

describe.skipIf(!posix)('reclaimers refuse an unverified root (POSIX)', () => {
    it('sweepStaleSessions removes a stale session under a private root (control)', async () => {
        const root = scratchDir('sweep-ok');
        fs.chmodSync(root, 0o700);
        const sess = seedStaleSession(root);
        expect((await listSessionDirs(root)).map((s) => s.sessionId)).toEqual(['stale-sess']);
        await sweepStaleSessions(root);
        expect(fs.existsSync(sess)).toBe(false);
    });

    it('does not enumerate or delete through a symlinked root', async () => {
        const victim = scratchDir('sweep-victim');
        fs.chmodSync(victim, 0o700);
        const sess = seedStaleSession(victim);
        const link = path.join(scratchDir('sweep-link'), 'root');
        fs.symlinkSync(victim, link);
        expect(await listSessionDirs(link)).toEqual([]);
        await sweepStaleSessions(link);
        expect(fs.existsSync(path.join(sess, 'preview', 'h', 'doc.html'))).toBe(true);
    });

    it('does not enumerate or delete under a world-writable root', async () => {
        const root = scratchDir('sweep-loose');
        const sess = seedStaleSession(root);
        fs.chmodSync(root, 0o777);
        expect(await listSessionDirs(root)).toEqual([]);
        await sweepStaleSessions(root);
        expect(fs.existsSync(sess)).toBe(true);
    });
});

describe('writePrivateFileAtomic', () => {
    it.skipIf(!posix)('writes the file 0600 regardless of a permissive umask', async () => {
        const d = scratchDir('write');
        const dest = path.join(d, 'doc.html');
        const prev = process.umask(0o022);
        try {
            await writePrivateFileAtomic(dest, '<html>report</html>');
        } finally {
            process.umask(prev);
        }
        expect(fs.readFileSync(dest, 'utf-8')).toBe('<html>report</html>');
        expect(mode(dest)).toBe(0o600);
        // Only the destination remains; the sibling temp file was renamed.
        expect(fs.readdirSync(d)).toEqual(['doc.html']);
    });

    it('replaces an existing file in place', async () => {
        const d = scratchDir('replace');
        const dest = path.join(d, 'doc.html');
        fs.writeFileSync(dest, 'old');
        await writePrivateFileAtomic(dest, 'new');
        expect(fs.readFileSync(dest, 'utf-8')).toBe('new');
        if (posix) expect(mode(dest)).toBe(0o600);
    });
});

describe('ravenKnitRootResolution (memoized root)', () => {
    // Runs in a subprocess with TMPDIR pointed at a scratch directory, so
    // the process-wide memoized root is a throwaway one, never the
    // developer's real cache.
    it.skipIf(process.platform === 'win32')('re-verifies the memoized root before each use', () => {
        const scratch = fs.mkdtempSync(path.join(os.tmpdir(), 'raven-knit-memo-'));
        const modulePath = path.resolve(__dirname, '../../editors/vscode/src/knit/raven-knit-paths.ts');
        const script = `
            const fs = require('fs');
            const { ravenKnitRootResolution, checkPrivateOwnedDir } = require(${JSON.stringify(modulePath)});
            const path = require('path');
            const first = ravenKnitRootResolution().root;
            // Never delete outside the scratch dir, even if TMPDIR is ignored.
            if (fs.realpathSync(path.dirname(first)) !== fs.realpathSync(${JSON.stringify(scratch)})) {
                throw new Error('resolved root is outside the scratch dir: ' + first);
            }
            // A temp cleaner deletes the root; another account recreates
            // the same path loosely before the next knit.
            fs.rmSync(first, { recursive: true, force: true });
            fs.mkdirSync(first);
            fs.chmodSync(first, 0o777);
            const second = ravenKnitRootResolution().root;
            console.log(JSON.stringify({ first, second, ok: checkPrivateOwnedDir(second).ok }));
        `;
        try {
            const proc = Bun.spawnSync([process.execPath, '-e', script], {
                env: { ...process.env, TMPDIR: scratch },
            });
            expect(proc.exitCode).toBe(0);
            const out = JSON.parse(proc.stdout.toString().trim());
            expect(out.first.startsWith(fs.realpathSync(scratch)) || out.first.startsWith(scratch)).toBe(true);
            expect(out.second).not.toBe(out.first);
            expect(out.ok).toBe(true);
        } finally {
            fs.rmSync(scratch, { recursive: true, force: true });
        }
    });
});
