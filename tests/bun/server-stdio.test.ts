import { describe, test, expect } from 'bun:test';
import { PassThrough } from 'stream';
import { forwardServerOutputLines } from '../../editors/vscode/src/server-stdio';

/**
 * Server stderr reaches the Raven output channel one info entry per line.
 * vscode-languageclient 12's default would log each line with `error()`,
 * mislabeling the server's ordinary log output.
 */
describe('forwardServerOutputLines', () => {
    test('logs each line at info level, across chunk boundaries and CRLF', async () => {
        const info: string[] = [];
        const error: string[] = [];
        const channel = { info: (m: string) => info.push(m), error: (m: string) => error.push(m) };
        const input = new PassThrough();
        forwardServerOutputLines(input, channel);

        const closed = new Promise<void>((resolve) => input.on('end', () => resolve()));
        input.write('[INFO raven] first line\n[DEB');
        input.write('UG raven::backend] second\r\nthird without newline');
        input.end();
        await closed;
        // readline emits the final partial line on 'close', after 'end'.
        await new Promise((resolve) => setImmediate(resolve));

        expect(info).toEqual([
            '[INFO raven] first line',
            '[DEBUG raven::backend] second',
            'third without newline',
        ]);
        expect(error).toEqual([]);
    });
});
