import * as assert from 'assert';
import * as vscode from 'vscode';
import { wrapHoverWithHelpTrust } from '../help/hover-trust-middleware';

// `build_help_panel_link("mean", "base")` in crates/raven/src/handlers.rs.
const HEADING = '**[`base::mean`](command:raven.openHelpPanel?%5B%22mean%22%2C%22base%22%5D)**\n\n';

async function hoverOf(...contents: vscode.MarkdownString[]): Promise<vscode.Hover | null | undefined> {
    const wrapped = wrapHoverWithHelpTrust(async () => new vscode.Hover(contents));
    return wrapped(
        {} as vscode.TextDocument,
        new vscode.Position(0, 0),
        new vscode.CancellationTokenSource().token,
    );
}

function trustedCommands(c: unknown): string[] | undefined {
    const t = (c as vscode.MarkdownString).isTrusted;
    return typeof t === 'object' && t !== null ? (t as { enabledCommands: string[] }).enabledCommands : undefined;
}

suite('help-trust-middleware', () => {
    test('trusts only the help heading, for raven.openHelpPanel only', async () => {
        const result = await hoverOf(new vscode.MarkdownString(HEADING + '```\nhelp text\n```'));
        assert.ok(result);
        assert.strictEqual(result.contents.length, 2);
        const [heading, body] = result.contents as vscode.MarkdownString[];
        assert.strictEqual(heading.value, HEADING);
        assert.deepStrictEqual(trustedCommands(heading), ['raven.openHelpPanel']);
        assert.strictEqual(body.value, '```\nhelp text\n```');
        assert.ok(!body.isTrusted);
    });

    test('leaves hovers without the heading untrusted', async () => {
        const local = new vscode.MarkdownString(
            '```r\nf <- 1\n```\n\n[click](command:raven.openHelpPanel?%5B%5D)',
        );
        const result = await hoverOf(local);
        assert.ok(result);
        assert.strictEqual(result.contents.length, 1);
        assert.ok(!(result.contents[0] as vscode.MarkdownString).isTrusted);
    });

    test('returns null hover unchanged', async () => {
        const wrapped = wrapHoverWithHelpTrust(async () => null);
        const result = await wrapped(
            {} as vscode.TextDocument,
            new vscode.Position(0, 0),
            new vscode.CancellationTokenSource().token,
        );
        assert.strictEqual(result, null);
    });
});
