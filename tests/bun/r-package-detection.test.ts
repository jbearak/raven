import { describe, expect, mock, test } from 'bun:test';

const FileType = { Unknown: 0, File: 1, Directory: 2, SymbolicLink: 64 };
const limit = 1024 * 1024;
let stat: { type: number; size: number };
let description = 'Package: example\n';
const readFile = mock(async () => Buffer.from(description));

mock.module('vscode', () => ({
    FileType,
    Uri: { joinPath: (base: string, name: string) => `${base}/${name}` },
    workspace: {
        isTrusted: false,
        workspaceFolders: [{ uri: '/workspace' }],
        getConfiguration: () => ({ get: () => 'auto' }),
        fs: { stat: async () => stat, readFile },
    },
}));

const { detect_r_package, has_package_field } = await import('../../editors/vscode/src/r-package-detection');
const { all_strings, disagreements, random_strings, timed } = await import('./_helpers/regex-equivalence');

// The pattern `has_package_field` used before it was rewritten to run in
// linear time. Kept as an oracle: the rewrite must accept exactly the same text.
const OLD_PACKAGE_FIELD_RE = /^Package:\s*(\S.*?)\s*$/m;

describe('automatic DESCRIPTION detection', () => {
    for (const [name, type, size, accepted] of [
        ['non-file', FileType.Unknown, 0, false],
        ['link to a non-file', FileType.SymbolicLink, 0, false],
        ['oversized file', FileType.File, limit + 1, false],
        ['regular file', FileType.File, 17, true],
        ['link to a file at the limit', FileType.File | FileType.SymbolicLink, limit, true],
    ] as const) {
        test(name, async () => {
            stat = { type, size };
            readFile.mockClear();
            const result = await detect_r_package();
            expect(readFile).toHaveBeenCalledTimes(accepted ? 1 : 0);
            expect(result).toBe(accepted);
        });
    }
});

describe('has_package_field', () => {
    test('accepts a non-empty Package field', () => {
        for (const text of [
            'Package: example\n',
            'Package: example',
            'Package: example  \r\nVersion: 1.0\r\n',
            'Title: Example\nPackage:example\n',
            'Package:\texample.pkg \t\n',
            // A DCF continuation line carries the value.
            'Package:\n  example\n',
        ]) {
            expect([text, has_package_field(text)]).toEqual([text, true]);
        }
    });

    test('rejects a missing or blank Package field', () => {
        for (const text of ['', 'Title: Example\n', 'Package:', 'Package:   \n', ' Package: example\n', 'package: example\n', 'Packages: x\n']) {
            expect([text, has_package_field(text)]).toEqual([text, false]);
        }
    });

    test('matches the original pattern on every short text', () => {
        const old = (s: string) => OLD_PACKAGE_FIELD_RE.test(s);
        const tokens = ['Package:', 'Package', ':', ' ', '\t', '\n', '\r', '\u2028', 'a', 'Version: 1'];
        expect(disagreements(all_strings(tokens, 5), has_package_field, old)).toEqual([]);
        expect(disagreements(random_strings(3, 50_000, tokens, 12), has_package_field, old)).toEqual([]);
    });

    test('a value padded with a long run of spaces finishes quickly', async () => {
        // The original pattern took about 90 s on this text (quadratic backtracking).
        description = 'Package: a' + ' '.repeat(300_000) + 'b\n';
        stat = { type: FileType.File, size: description.length };
        const start = performance.now();
        const result = await detect_r_package();
        expect(result).toBe(true);
        expect(performance.now() - start).toBeLessThan(1_000);
        expect(timed(() => has_package_field(description)).ms).toBeLessThan(1_000);
    });
});
