/**
 * The data-viewer folder (`<globalStorage>/data-viewer`) holds a full copy
 * of every data frame shown with `View()`, so it must be readable only by
 * the current OS user. On Linux and remote SSH hosts the default umask
 * (022) and traversable home folders would otherwise let other local
 * accounts read the snapshots.
 *
 * Invariants, shared with the R side (`.raven_dv_private_dir` in
 * `plot/r-bootstrap-profile.ts`, which checks the same before each write):
 *
 *  - The folder is created 0700. An existing folder that is a real
 *    directory owned by this user is set to exactly 0700 (`mkdir` alone
 *    never changes an existing folder's mode).
 *  - A folder that is a symlink, is not a directory, or belongs to
 *    another user is never changed, and nothing is swept from it or
 *    accepted from it: the activation sweep is skipped and the session
 *    server refuses `/view-data` requests.
 *  - The check opens the path with `O_NOFOLLOW | O_DIRECTORY` and works on
 *    the descriptor (`fstat`, `fchmod`), so what is checked is what is
 *    changed.
 *
 * On Windows the folder is under the per-user profile and POSIX modes do
 * not apply: a real directory (not a symlink or junction) passes.
 *
 * No `vscode` import, so `bun test` can load it.
 */

import * as fs from 'node:fs';
import { checkPrivateOwnedDir, type PrivateDirCheck } from '../knit/raven-knit-paths';
import { sweep_stale } from './sweep';

/**
 * Create `dir` (mode 0700) if missing and make it private to `uid`, as
 * described in the module doc. Synchronous: a handful of system calls,
 * cheap enough for the session server's request path.
 */
export function ensurePrivateDataViewerDir(
    dir: string,
    uid: number | undefined = process.getuid?.(),
): PrivateDirCheck {
    try {
        fs.mkdirSync(dir, { recursive: true, mode: 0o700 });
    } catch (err) {
        return { ok: false, reason: errCode(err) };
    }
    if (process.platform === 'win32' || uid === undefined) {
        return checkPrivateOwnedDir(dir, uid);
    }
    let fd: number;
    try {
        fd = fs.openSync(
            dir,
            fs.constants.O_RDONLY | fs.constants.O_DIRECTORY | fs.constants.O_NOFOLLOW,
        );
    } catch (err) {
        // ELOOP / ENOTDIR: a symlink (errno varies by OS) or a file.
        return { ok: false, reason: errCode(err) };
    }
    try {
        const st = fs.fstatSync(fd);
        if (!st.isDirectory()) return { ok: false, reason: 'not a directory' };
        if (st.uid !== uid) return { ok: false, reason: `owned by uid ${st.uid}, not ${uid}` };
        if ((st.mode & 0o777) !== 0o700) {
            fs.fchmodSync(fd, 0o700);
            const mode = fs.fstatSync(fd).mode & 0o777;
            if (mode !== 0o700) return { ok: false, reason: `mode ${mode.toString(8)} after chmod` };
        }
        return { ok: true };
    } catch (err) {
        return { ok: false, reason: errCode(err) };
    } finally {
        fs.closeSync(fd);
    }
}

/**
 * Activation-time setup: make the folder private, then sweep files older
 * than `maxAgeMs`. A folder that cannot be made private is not swept.
 * Resolves to the number of files removed.
 */
export async function prepareDataViewerDir(dir: string, maxAgeMs: number): Promise<number> {
    if (!ensurePrivateDataViewerDir(dir).ok) return 0;
    return sweep_stale(dir, maxAgeMs);
}

function errCode(err: unknown): string {
    const code = (err as NodeJS.ErrnoException | null)?.code;
    return code ?? (err instanceof Error ? err.message : String(err));
}
