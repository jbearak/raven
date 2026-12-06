/**
 * Pure path / hash helpers for the per-session knit temp-dir layout.
 *
 * Layout:
 *   <knit root>/<workspaceHash>/<sessionId>/
 *     preview/<sourceHash>/   ← stable per R Markdown source, scoped to this VS Code window
 *     export/<uuid>/          ← throwaway, per editor-toolbar export invocation
 *
 * The knit root is private to the current OS user (see `ravenKnitRoot`):
 * `<os.tmpdir()>/raven-knit-<uid>` on POSIX, created 0700 and verified
 * before use. On Linux, WSL, and remote SSH hosts `os.tmpdir()` is a
 * shared `/tmp`, so a predictable shared root would let another local
 * account read rendered reports, plant symlinks that redirect Raven's
 * writes, or steer the stale-session sweep's recursive delete. Invariants:
 *
 *  - Nothing under the knit root is created, read, or deleted unless the
 *    root passed `checkPrivateOwnedDir` (real directory, not a symlink,
 *    owned by this uid, no group/other permission bits). Everything below
 *    a verified root was created by this user, so it needs no re-check.
 *  - A root that fails the check is never modified (no chmod, no sweep);
 *    Raven uses a fresh `mkdtemp` directory for this process instead.
 *  - The legacy shared `<tmp>/raven-knit` root is ignored entirely.
 *
 * Keeping this module free of `vscode` imports lets it be unit-tested
 * under `bun test`.
 */

import * as path from 'path';
import * as crypto from 'crypto';
import * as fs from 'fs';
import * as os from 'os';

interface UriLike {
    fsPath: string;
}

/**
 * Stable per-document key used by the OperationController registry.
 *
 * Normalizes path separators (so `./foo.Rmd` and `foo.Rmd` collapse) and
 * lowercases on Windows (NTFS is case-insensitive, so the same file under
 * different casings must collapse to one controller). On POSIX-like
 * filesystems case is preserved.
 */
export function canonicalOpKey(uri: UriLike, platform: NodeJS.Platform = process.platform): string {
    const normalized = path.normalize(uri.fsPath);
    return platform === 'win32' ? normalized.toLowerCase() : normalized;
}

/** SHA-256 of the workspace folder's URI (string). Stable per workspace. */
export function computeWorkspaceHash(workspaceUri: string): string {
    return crypto.createHash('sha256').update(workspaceUri).digest('hex');
}

/** SHA-256 of an absolute R Markdown source path. Stable per source file. */
export function computeSourceHash(absPath: string): string {
    return crypto.createHash('sha256').update(absPath).digest('hex');
}

/**
 * True when `absPath` resolves to a path inside `root` (or equal to it).
 * Used to gate YAML-supplied CSS paths against traversal-escape attacks.
 *
 * Resolves symlinks on both sides via `fs.realpathSync.native` before
 * the containment comparison so a symlink at `workspace/css/x.css`
 * pointing to `/etc/passwd` is rejected — a syntactic check on the
 * lexical path would have passed. If either side cannot be realpath'd
 * (file does not exist, EACCES on a parent directory), we fall back to
 * the lexical comparison; the only realistic case is `absPath` pointing
 * at a not-yet-created CSS file, which Pandoc will reject downstream.
 */
export function isUnderContainmentRoot(absPath: string, root: string): boolean {
    let resolvedAbs = path.normalize(absPath);
    let resolvedRoot = path.normalize(root);
    try {
        resolvedAbs = fs.realpathSync.native(resolvedAbs);
    } catch {
        // Leaf may not exist yet; keep the lexical form. The dirname
        // check below catches symlink escape via an intermediate dir
        // even when the leaf is missing.
        try {
            const parent = path.dirname(resolvedAbs);
            const base = path.basename(resolvedAbs);
            resolvedAbs = path.join(fs.realpathSync.native(parent), base);
        } catch {
            // Parent unreachable too — fall through to lexical check.
        }
    }
    try {
        resolvedRoot = fs.realpathSync.native(resolvedRoot);
    } catch {
        // Root must exist for containment to be meaningful, but if it
        // doesn't the lexical compare is the conservative fallback.
    }
    const rel = path.relative(resolvedRoot, resolvedAbs);
    if (rel === '') return true;
    return !rel.startsWith('..') && !path.isAbsolute(rel);
}

/** Result of `checkPrivateOwnedDir`. */
export type PrivateDirCheck = { ok: true } | { ok: false; reason: string };

/**
 * True when `dir` is safe to hold private knit artifacts: a real
 * directory (not a symlink), owned by `uid`, with no group or other
 * permission bits. Never modifies `dir`.
 *
 * POSIX only; on Windows `os.tmpdir()` is already per-user and POSIX
 * modes are not meaningful, so a plain directory (not a symlink or
 * junction) passes.
 *
 * The check opens the path with `O_NOFOLLOW | O_DIRECTORY` and `fstat`s
 * the descriptor, so a symlink is rejected by the kernel (`ELOOP` on
 * Linux, `ENOTDIR` on macOS) rather than by a separate `lstat` that could
 * race with a swap.
 */
export function checkPrivateOwnedDir(
    dir: string,
    uid: number | undefined = process.getuid?.(),
): PrivateDirCheck {
    if (process.platform === 'win32' || uid === undefined) {
        try {
            const st = fs.lstatSync(dir);
            return st.isDirectory() && !st.isSymbolicLink()
                ? { ok: true }
                : { ok: false, reason: 'not a real directory' };
        } catch (err) {
            return { ok: false, reason: errCode(err) };
        }
    }
    let fd: number;
    try {
        fd = fs.openSync(
            dir,
            fs.constants.O_RDONLY | fs.constants.O_DIRECTORY | fs.constants.O_NOFOLLOW,
        );
    } catch (err) {
        // ELOOP/ENOTDIR: a symlink (errno varies by OS). ENOTDIR: a file.
        // ENOENT: missing.
        return { ok: false, reason: errCode(err) };
    }
    try {
        const st = fs.fstatSync(fd);
        if (!st.isDirectory()) return { ok: false, reason: 'not a directory' };
        if (st.uid !== uid) return { ok: false, reason: `owned by uid ${st.uid}, not ${uid}` };
        if ((st.mode & 0o077) !== 0) {
            return { ok: false, reason: `mode ${(st.mode & 0o777).toString(8)} grants group/other access` };
        }
        return { ok: true };
    } catch (err) {
        return { ok: false, reason: errCode(err) };
    } finally {
        fs.closeSync(fd);
    }
}

function errCode(err: unknown): string {
    const code = (err as NodeJS.ErrnoException | null)?.code;
    return code ?? (err instanceof Error ? err.message : String(err));
}

/**
 * Outcome of `resolveRavenKnitRoot`.
 *
 * - `canonical`: the stable per-user root (`raven-knit-<uid>`), so
 *   persisted previews from earlier sessions are restorable and old
 *   sessions are swept.
 * - `fallback`: the canonical root failed `checkPrivateOwnedDir` (e.g.
 *   another account pre-created it); `root` is a fresh private
 *   `mkdtemp` directory used for this process only. `reason` says why.
 */
export interface KnitRootResolution {
    root: string;
    status: 'canonical' | 'fallback';
    reason?: string;
}

/**
 * Create (0700) or verify the per-user knit root under `opts.tmpdir`.
 * Throws only when no private directory can be created at all (the temp
 * directory is unwritable).
 *
 * The canonical root is created with a non-recursive `mkdir` so an
 * existing path, whoever made it, goes through `checkPrivateOwnedDir`
 * and is never chmod-ed into shape: a loose root owned by this user may
 * already hold another account's planted symlinks, so it is refused too.
 */
export function resolveRavenKnitRoot(opts: { tmpdir?: string } = {}): KnitRootResolution {
    const tmp = opts.tmpdir ?? os.tmpdir();
    const uid = process.getuid?.();
    if (process.platform === 'win32' || uid === undefined) {
        // Windows: `os.tmpdir()` is %LOCALAPPDATA%\Temp, already per-user.
        const root = path.join(tmp, 'raven-knit');
        fs.mkdirSync(root, { recursive: true });
        const check = checkPrivateOwnedDir(root, uid);
        if (check.ok) return { root, status: 'canonical' };
        // A symlink or junction: use a fresh directory, as on POSIX.
        return { root: fs.mkdtempSync(`${root}-`), status: 'fallback', reason: `${root}: ${check.reason}` };
    }
    const canonical = path.join(tmp, `raven-knit-${uid}`);
    let reason: string | undefined;
    try {
        fs.mkdirSync(canonical, { mode: 0o700 });
    } catch (err) {
        if ((err as NodeJS.ErrnoException).code !== 'EEXIST') reason = errCode(err);
    }
    if (reason === undefined) {
        const check = checkPrivateOwnedDir(canonical, uid);
        if (check.ok) return { root: canonical, status: 'canonical' };
        reason = check.reason;
    }
    // mkdtemp creates the directory 0700 with an unpredictable name.
    const root = fs.mkdtempSync(`${canonical}-`);
    return { root, status: 'fallback', reason: `${canonical}: ${reason}` };
}

let resolvedRoot: KnitRootResolution | null = null;

/**
 * The per-user knit root resolution for this process, computed (and the
 * directory created) on first use, then memoized so every consumer —
 * `sessionRoot`, the activation sweep, the deactivation cleanup, the
 * persistence containment check, and the webview `localResourceRoots`
 * derived from preview paths — sees the same root. The memoized root is
 * re-checked with `checkPrivateOwnedDir` on each call and re-resolved if
 * it no longer passes. A failure is not memoized, so a transiently
 * unwritable temp dir is retried.
 */
export function ravenKnitRootResolution(): KnitRootResolution {
    // Re-verify the memoized root on every use: a system temp cleaner can
    // delete it while VS Code idles, and another account could then
    // recreate the same path before the next knit.
    if (resolvedRoot !== null && !checkPrivateOwnedDir(resolvedRoot.root).ok) {
        resolvedRoot = null;
    }
    resolvedRoot ??= resolveRavenKnitRoot();
    return resolvedRoot;
}

/**
 * Root under which every per-session knit artifact lives. The single
 * source of truth for this path. See `ravenKnitRootResolution` and the
 * module doc for the privacy invariants. Throws when no private
 * directory can be created.
 */
export function ravenKnitRoot(): string {
    return ravenKnitRootResolution().root;
}

/** Root of all per-session artifacts: `<knit root>/<workspaceHash>/<sessionId>/`. */
export function sessionRoot(workspaceHash: string, sessionId: string): string {
    return path.join(ravenKnitRoot(), workspaceHash, sessionId);
}

/** `<sessionRoot>/preview/<sourceHash>/`. Stable per R Markdown source for the session. */
export function previewDirFor(workspaceHash: string, sessionId: string, sourceHash: string): string {
    return path.join(sessionRoot(workspaceHash, sessionId), 'preview', sourceHash);
}

/** `<sessionRoot>/export/<uuid>/`. Throwaway per editor-toolbar export. */
export function exportDirFor(workspaceHash: string, sessionId: string, uuid: string): string {
    return path.join(sessionRoot(workspaceHash, sessionId), 'export', uuid);
}

export interface PreviewArtifactPaths {
    previewDir: string;
    mdPath: string;
    htmlPath: string;
    figDir: string;
    /** SHA-256 of the absolute R Markdown source path. Used as the refcount key in OperationRegistry. */
    previewKey: string;
}

/**
 * Resolve every per-source artifact path for the given R Markdown source.
 *
 * Requires `initSessionState` to have been called (i.e., the extension
 * is active). The optional `sessionInfo` parameter accepts an explicit
 * `(workspaceHash, sessionId)` pair so unit tests can drive the
 * function without going through `session-state.ts` — production
 * callers should omit it and let the function consult the live session.
 *
 * `workspaceHash` is resolved via `workspaceHashFor(rmdAbsPath)` when
 * no explicit pair is given, which means single-file mode (no
 * workspace) cleanly falls back to a per-source-parent-dir hash.
 */
export function previewArtifactPaths(
    rmdAbsPath: string,
    sessionInfo?: { workspaceHash: string; sessionId: string },
): PreviewArtifactPaths {
    const sourceHash = computeSourceHash(rmdAbsPath);
    const resolved = sessionInfo ?? resolveSessionForSource(rmdAbsPath);
    const previewDir = previewDirFor(resolved.workspaceHash, resolved.sessionId, sourceHash);
    const baseName = path
        .basename(rmdAbsPath)
        .replace(/\.(?:[Rr][Mm][Dd]|[Rr][Mm][Aa][Rr][Kk][Dd][Oo][Ww][Nn])$/, '');
    return {
        previewDir,
        mdPath: path.join(previewDir, `${baseName}.md`),
        htmlPath: path.join(previewDir, `${baseName}.html`),
        figDir: path.join(previewDir, 'figure'),
        previewKey: sourceHash,
    };
}

/**
 * Late-bound import to avoid a circular dependency between
 * `raven-knit-paths` and `session-state` (the latter already imports
 * `computeSourceHash` from this module).
 */
function resolveSessionForSource(rmdAbsPath: string): { workspaceHash: string; sessionId: string } {
    // eslint-disable-next-line @typescript-eslint/no-var-requires
    const { currentSession, workspaceHashFor } = require('./session-state') as typeof import('./session-state');
    return { workspaceHash: workspaceHashFor(rmdAbsPath), sessionId: currentSession().sessionId };
}
