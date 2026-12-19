import { describe, test, expect } from 'bun:test';
import * as fs from 'fs';
import * as path from 'path';
import { parse } from 'jsonc-parser';

/**
 * The extension's minimum VS Code version is stated in three places that must
 * agree: `engines.vscode`, the `@types/vscode` range, and the `@types/vscode`
 * version the lockfile installs. The typings must be the floor version, not
 * newer, so `tsc` rejects APIs that the oldest supported VS Code lacks.
 *
 * The floor must also satisfy vscode-languageclient's own `engines.vscode`:
 * its `LanguageClient` constructor throws on an older VS Code, so the server
 * would never start there.
 *
 * Finally, `tsconfig.json` maps the language client's packages to their
 * typings by path, because they publish typings only through `exports`. Under
 * `skipLibCheck` a mapping whose target moved would silently type everything
 * from that package as `any`, so each target is checked against the
 * `exports` entry it stands in for.
 */
const VSCODE_ROOT = path.resolve(__dirname, '..', '..', 'editors', 'vscode');

function readJson(file: string): any {
    return JSON.parse(fs.readFileSync(path.join(VSCODE_ROOT, file), 'utf8'));
}

/** `^1.91.0` -> `1.91.0`. Only caret ranges are used for these fields. */
function caretFloor(range: string): string {
    const match = /^\^(\d+\.\d+\.\d+)$/.exec(range);
    if (!match) throw new Error(`expected a caret range like ^1.91.0, got ${range}`);
    return match[1];
}

function compareVersions(a: string, b: string): number {
    const pa = a.split('.').map(Number);
    const pb = b.split('.').map(Number);
    for (let i = 0; i < 3; i++) {
        if (pa[i] !== pb[i]) return pa[i] - pb[i];
    }
    return 0;
}

describe('VS Code engine floor', () => {
    const pkg = readJson('package.json');
    const lock = readJson('package-lock.json');
    const engine: string = pkg.engines.vscode;
    const floor = caretFloor(engine);

    test('@types/vscode range matches engines.vscode', () => {
        expect(pkg.devDependencies['@types/vscode']).toBe(engine);
    });

    test('lockfile installs @types/vscode at exactly the floor', () => {
        expect(lock.packages['']?.engines?.vscode).toBe(engine);
        expect(lock.packages['node_modules/@types/vscode'].version).toBe(floor);
    });

    test("floor satisfies vscode-languageclient's engines.vscode", () => {
        const client = lock.packages['node_modules/vscode-languageclient'];
        const required = caretFloor(client.engines.vscode);
        expect(compareVersions(floor, required)).toBeGreaterThanOrEqual(0);
    });
});

describe('tsconfig paths for the language client packages', () => {
    const tsconfig = parse(fs.readFileSync(path.join(VSCODE_ROOT, 'tsconfig.json'), 'utf8'));
    const paths: Record<string, string[]> = tsconfig.compilerOptions.paths;

    const required = [
        'vscode-languageclient/node',
        'vscode-languageserver-protocol',
        'vscode-languageserver-protocol/node',
        'vscode-jsonrpc',
        'vscode-jsonrpc/node',
    ];

    test('maps every language client package specifier', () => {
        expect(Object.keys(paths).sort()).toEqual([...required].sort());
    });

    for (const specifier of required) {
        const targets = paths[specifier] ?? [];
        test(`${specifier} points at the typings its exports entry names`, () => {
            const [pkgName, ...rest] = specifier.split('/');
            const subpath = rest.length === 0 ? '.' : `./${rest.join('/')}`;
            const pkgJson = readJson(path.join('node_modules', pkgName, 'package.json'));
            const exported: string = pkgJson.exports[subpath].types;
            expect(targets).toHaveLength(1);
            const mapped = path.resolve(VSCODE_ROOT, targets[0]);
            expect(mapped).toBe(path.resolve(VSCODE_ROOT, 'node_modules', pkgName, exported));
            expect(fs.existsSync(mapped)).toBe(true);
        });
    }
});
