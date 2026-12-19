/**
 * How the language server's stdout and stderr reach the Raven output channel.
 *
 * vscode-languageclient 12 logs each stderr line with `error()` unless the
 * client passes `stdioOptions`. The server writes its `env_logger` output to
 * stderr at every level, and each line already names its own level, so the
 * library default would mark every log line as an error. Before version 12
 * the client appended stderr to the channel with no level. Logging each line
 * at info level is the closest match a log output channel allows.
 *
 * This module imports nothing from `vscode`, so bun can test it.
 */

import * as readline from 'readline';
import type { Readable } from 'stream';

/** The part of a `vscode.LogOutputChannel` that server output is written to. */
export interface ServerOutputSink {
    info(message: string): void;
}

/**
 * Forward a server output stream to `channel`, one `info` entry per line.
 *
 * Used for both `stdioOptions` handlers. On the stdio transport Raven uses,
 * stdout carries the protocol and the library never passes it here; the
 * library requires both handlers anyway.
 */
export function forwardServerOutputLines(input: Readable, channel: ServerOutputSink): void {
    readline
        .createInterface({ input, crlfDelay: Infinity, terminal: false, historySize: 0 })
        .on('line', (line) => channel.info(line));
}
