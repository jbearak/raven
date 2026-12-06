/**
 * Atomic, owner-only file writes for knit artifacts Raven writes itself
 * (the rendered preview HTML). No `vscode` dependency, so it is
 * unit-tested under `bun test`.
 */

import * as crypto from 'crypto';
import * as fs from 'fs';
import * as path from 'path';

/**
 * Write `content` to `destPath` atomically, with mode 0600 on POSIX.
 *
 * Two failure modes the naïve `writeFile` exposes:
 *   1. Partial write — if the process dies (or the disk fills) mid-
 *      write, the destination is truncated and the panel reads a
 *      half-baked file.
 *   2. Concurrent-write race — a second knit of the same source
 *      could overlap the first knit's panel read. The panel uses
 *      `fs.readFileSync`, so a write that happens to clobber the
 *      file at the same moment can yield a partial read.
 *
 * Standard fix: write to a sibling temp file in the destination's
 * directory, then `rename` over the destination. POSIX rename is
 * atomic, and Node's `fs.promises.rename` uses MoveFileExW with
 * `MOVEFILE_REPLACE_EXISTING` on Windows. The destination is either
 * the previous version or the new complete version — never a
 * truncation.
 *
 * Temp file lives next to the destination so the rename is on the
 * same filesystem (cross-device rename would fall back to copy +
 * unlink, losing the atomicity guarantee).
 *
 * The temp file is created exclusively (`wx`) with mode 0600, and the
 * rename carries that inode over, so the destination ends up 0600 even
 * when it previously existed with looser bits. A rendered report can
 * hold private data; its directory is already owner-only
 * (`ravenKnitRoot`), and the file mode keeps it private if it is ever
 * copied or moved elsewhere with its permissions.
 */
export async function writePrivateFileAtomic(destPath: string, content: string): Promise<void> {
    const dir = path.dirname(destPath);
    const tmp = path.join(
        dir,
        `.${path.basename(destPath)}.${process.pid}.${crypto.randomBytes(6).toString('hex')}.tmp`,
    );
    try {
        await fs.promises.writeFile(tmp, content, { encoding: 'utf-8', mode: 0o600, flag: 'wx' });
        await fs.promises.rename(tmp, destPath);
    } catch (err) {
        // Best-effort cleanup of the temp file on any failure. The
        // rename may have succeeded after a partial-write — in which
        // case unlinking the (now-orphaned) temp is the right move.
        try { await fs.promises.unlink(tmp); } catch { /* ignore */ }
        throw err;
    }
}
