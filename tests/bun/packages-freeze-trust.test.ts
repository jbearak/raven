/**
 * **Raven: Generate Package Database for CI** runs `raven packages freeze`,
 * which starts R in the workspace and so activates the project's renv
 * (`renv/activate.R`). In VS Code's Restricted Mode it must not start.
 */
import { afterAll, beforeEach, describe, expect, mock, test } from 'bun:test';
import { EventEmitter } from 'node:events';
import * as fs from 'node:fs';
import * as os from 'node:os';
import * as path from 'node:path';
import { make_fake_vscode } from './_helpers/fake-vscode-terminals';

const fake = make_fake_vscode();
mock.module('vscode', () => fake.module);

const freeze = await import('../../editors/vscode/src/packages-freeze');

const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'raven-freeze-test-'));
const binary = path.join(dir, 'raven');
fs.writeFileSync(binary, '#!/bin/sh\nexit 0\n');
fs.chmodSync(binary, 0o755);

type Spawned = { file: string; args: readonly string[]; cwd: unknown };
let spawned: Spawned[] = [];

/** Records the spawn and reports a clean exit. */
function fake_spawn(file: string, args: readonly string[], options: { cwd?: unknown }) {
    spawned.push({ file, args, cwd: options.cwd });
    const proc = new EventEmitter() as EventEmitter & { stderr: EventEmitter };
    proc.stderr = new EventEmitter();
    queueMicrotask(() => proc.emit('close', 0));
    return proc;
}

beforeEach(() => {
    fake.reset();
    spawned = [];
    fake.module.workspace.workspaceFolders = [{ uri: { fsPath: dir }, name: 'ws', index: 0 }];
});

afterAll(() => {
    fs.rmSync(dir, { recursive: true, force: true });
});

describe('Generate Package Database for CI', () => {
    test('runs nothing in Restricted Mode', async () => {
        fake.module.workspace.isTrusted = false;
        await freeze.run_packages_freeze(binary, { spawn: fake_spawn as never });
        expect(spawned).toEqual([]);
        expect(fake.infos).toEqual([
            'Raven: Generate Package Database for CI is disabled in untrusted workspaces.',
        ]);
    });

    test('runs `packages freeze` in a trusted workspace', async () => {
        await freeze.run_packages_freeze(binary, { spawn: fake_spawn as never });
        expect(spawned).toEqual([{ file: binary, args: ['packages', 'freeze', '--workspace', dir], cwd: dir }]);
        expect(fake.infos).toEqual(['Raven: wrote .raven/packages.json']);
    });

    test('a failed launch is reported once', async () => {
        const failing = () => {
            const proc = new EventEmitter() as EventEmitter & { stderr: EventEmitter };
            proc.stderr = new EventEmitter();
            queueMicrotask(() => {
                proc.emit('error', new Error('spawn EACCES'));
                proc.emit('close', -2);
            });
            return proc;
        };
        await freeze.run_packages_freeze(binary, { spawn: failing as never });
        expect(fake.errors).toEqual(['Raven: package database generation failed: spawn EACCES']);
    });
});
