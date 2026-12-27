/**
 * A folder of sourced scripts that disappears, as when switching branches.
 * VS Code reports only the folder (`watchDeletedPaths` in `extension.ts`).
 */

import * as assert from 'assert';
import * as fs from 'fs/promises';
import * as path from 'path';
import * as vscode from 'vscode';
import { activate, waitForDiagnosticsMatching } from './helper';

suite('deleted folder', function (this: Mocha.Suite) {
    this.timeout(120000);

    const root = path.resolve(__dirname, '..', '..', 'src', 'test', 'fixtures');
    const folder = path.join(root, 'deleted_folder');
    const main = path.join(root, 'deleted_folder_main.R');

    suiteSetup(async () => {
        await activate();
        await fs.mkdir(folder, { recursive: true });
        await fs.writeFile(path.join(folder, 'helper.R'), 'folder_helper <- function() 1\n');
        await fs.writeFile(main, 'source("deleted_folder/helper.R")\nfolder_helper()\nnot_defined_here()\n');
    });

    suiteTeardown(async () => {
        await vscode.commands.executeCommand('workbench.action.closeAllEditors');
        await fs.rm(folder, { recursive: true, force: true });
        await fs.rm(main, { force: true });
    });

    test('its functions are no longer defined', async () => {
        const uri = vscode.Uri.file(main);
        const flagged = (name: string) => (diagnostics: vscode.Diagnostic[]): boolean =>
            diagnostics.some(d => d.message.includes(name));
        await vscode.window.showTextDocument(await vscode.workspace.openTextDocument(uri));
        const before = await waitForDiagnosticsMatching(uri, flagged('not_defined_here'), 30000);
        assert.ok(flagged('not_defined_here')(before), 'the file should be checked');
        assert.ok(!flagged('folder_helper')(before), 'folder_helper comes from the folder');

        await fs.rm(folder, { recursive: true });
        assert.ok(
            flagged('folder_helper')(await waitForDiagnosticsMatching(uri, flagged('folder_helper'), 30000)),
            'folder_helper should be flagged once its folder is gone',
        );
    });
});
