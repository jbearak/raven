import * as assert from 'assert';
import * as fs from 'node:fs';
import * as path from 'node:path';
import * as vscode from 'vscode';
import {
    isPositron,
    rCommandsEnabled,
    readRConsoleActivation,
    resolveRConsoleActivation,
} from '../r-console-activation';

declare const suite: Mocha.SuiteFunction;
declare const test: Mocha.TestFunction;
declare const teardown: Mocha.HookFunction;

suite('Raven R-console activation', () => {
    teardown(async () => {
        await vscode.workspace
            .getConfiguration('raven.rConsole')
            .update('activation', undefined, vscode.ConfigurationTarget.Global);
    });

    test('readRConsoleActivation defaults to "auto"', () => {
        assert.strictEqual(readRConsoleActivation(), 'auto');
    });

    test('readRConsoleActivation reflects an explicit "enabled"', async () => {
        await vscode.workspace
            .getConfiguration('raven.rConsole')
            .update('activation', 'enabled', vscode.ConfigurationTarget.Global);
        assert.strictEqual(readRConsoleActivation(), 'enabled');
    });

    test('readRConsoleActivation reflects an explicit "disabled"', async () => {
        await vscode.workspace
            .getConfiguration('raven.rConsole')
            .update('activation', 'disabled', vscode.ConfigurationTarget.Global);
        assert.strictEqual(readRConsoleActivation(), 'disabled');
    });

    test('explicit "enabled" resolves to "enabled" regardless of REditorSupport / Positron', () => {
        assert.strictEqual(resolveRConsoleActivation('enabled'), 'enabled');
    });

    test('explicit "disabled" resolves to "disabled" regardless of REditorSupport / Positron', () => {
        assert.strictEqual(resolveRConsoleActivation('disabled'), 'disabled');
    });

    test('"auto" leaves what Positron doubles to Positron, and keeps the commands on', () => {
        assert.strictEqual(resolveRConsoleActivation('auto', 'Visual Studio Code'), 'enabled');
        assert.strictEqual(resolveRConsoleActivation('auto', 'Positron'), 'disabled');
        assert.strictEqual(resolveRConsoleActivation('enabled', 'Positron'), 'enabled');
        assert.strictEqual(rCommandsEnabled('auto'), true);
        assert.strictEqual(rCommandsEnabled('enabled'), true);
        assert.strictEqual(rCommandsEnabled('disabled'), false);
    });

    test('isPositron is case-insensitive on the appName substring', () => {
        assert.strictEqual(isPositron('Positron'), true);
        assert.strictEqual(isPositron('POSITRON'), true);
        assert.strictEqual(isPositron('positron'), true);
        assert.strictEqual(isPositron('Visual Studio Code'), false);
        assert.strictEqual(isPositron('Cursor'), false);
        assert.strictEqual(isPositron('Code - OSS'), false);
    });

    test('R-console editor affordances are hidden unless the resolved activation context is enabled', () => {
        const package_json_path = path.join(__dirname, '..', '..', 'package.json');
        const package_json = JSON.parse(fs.readFileSync(package_json_path, 'utf8')) as {
            contributes: {
                keybindings: Array<{ command: string; when?: string }>;
                menus: { 'editor/title': Array<{ submenu: string; when?: string }> };
            };
        };

        const editor_menu = package_json.contributes.menus['editor/title']
            .find(item => item.submenu === 'raven.sendToR');
        assert.ok(editor_menu, 'editor/title should contribute the Send to R submenu');
        assert.ok(
            editor_menu.when?.includes('raven.rCommandsEnabled'),
            'Send to R editor toolbar submenu must require the R commands context key',
        );

        for (const command of ['raven.runLineOrSelection', 'raven.sourceFile']) {
            const binding = package_json.contributes.keybindings
                .find(item => item.command === command);
            assert.ok(binding, `${command} should have a keybinding`);
            assert.ok(
                binding.when?.includes('raven.rConsoleEnabled'),
                `${command} keybinding must require the resolved R-console context key`,
            );
        }
    });
});
