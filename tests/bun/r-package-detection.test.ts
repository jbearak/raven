import { describe, expect, mock, test } from 'bun:test';

const FileType = { Unknown: 0, File: 1, Directory: 2, SymbolicLink: 64 };
const limit = 1024 * 1024;
let stat: { type: number; size: number };
const readFile = mock(async () => Buffer.from('Package: example\n'));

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

const { detect_r_package } = await import('../../editors/vscode/src/r-package-detection');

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
