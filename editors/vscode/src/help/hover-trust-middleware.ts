import * as vscode from 'vscode';
import { splitHelpHeading } from './hover-trust';

type Provider = (
    doc: vscode.TextDocument,
    pos: vscode.Position,
    tok: vscode.CancellationToken,
) => Promise<vscode.Hover | null | undefined>;

/**
 * Wraps a hover provider so that the server's help-panel heading, and
 * nothing else, can run `raven.openHelpPanel`.
 *
 * VS Code blocks `command:` links in hover markdown unless
 * `MarkdownString.isTrusted` allows them. `isTrusted: true` would allow
 * every command; the narrow `{ enabledCommands: [...] }` form allows only
 * the listed ones. Even that is granted only to the heading
 * ({@link splitHelpHeading}): a MarkdownString that starts with it is split
 * in two, the heading trusted and the body (R help text, definition
 * statements, package names) left untrusted, so a link that workspace text
 * smuggles into the body cannot run the command. Every other hover part is
 * left untrusted.
 *
 * Installed in the LSP client's hover middleware (`extension.ts`).
 */
export function wrapHoverWithHelpTrust(next: Provider): Provider {
    return async (doc, pos, tok) => {
        const hover = await next(doc, pos, tok);
        if (!hover) return hover;
        let changed = false;
        const contents: (vscode.MarkdownString | vscode.MarkedString)[] = [];
        for (const c of hover.contents) {
            const split = c instanceof vscode.MarkdownString ? splitHelpHeading(c.value) : undefined;
            if (!split || !(c instanceof vscode.MarkdownString)) {
                contents.push(c);
                continue;
            }
            changed = true;
            const heading = copyMarkdownOptions(c, new vscode.MarkdownString(split.heading));
            heading.isTrusted = { enabledCommands: ['raven.openHelpPanel'] };
            contents.push(heading);
            if (split.body.length > 0) {
                const body = copyMarkdownOptions(c, new vscode.MarkdownString(split.body));
                body.isTrusted = false;
                contents.push(body);
            }
        }
        return changed ? new vscode.Hover(contents, hover.range) : hover;
    };
}

/** `to` with `from`'s rendering options (not its trust). */
function copyMarkdownOptions(from: vscode.MarkdownString, to: vscode.MarkdownString): vscode.MarkdownString {
    to.supportThemeIcons = from.supportThemeIcons;
    to.supportHtml = from.supportHtml;
    to.baseUri = from.baseUri;
    return to;
}
