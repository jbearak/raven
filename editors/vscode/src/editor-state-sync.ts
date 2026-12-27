import * as vscode from 'vscode';
import { BurstThrottle } from './burst-throttle';
import {
    diagnosticResourceUris,
    forgetResolvedEditorOptions,
    isIndentUnitDocument,
} from './extensionHelpers';

/**
 * Whether a document has a visible editor or may have Problems entries (see
 * {@link diagnosticResourceUris}, which leaves out a diff's original side).
 */
function isShownInEditorUi(document: vscode.TextDocument): boolean {
    return vscode.window.visibleTextEditors.some((editor) => editor.document === document)
        || diagnosticResourceUris().includes(document.uri.toString());
}

/**
 * Tell the server about editors, tabs and indent units as they change.
 *
 * `sendIndentUnits` covers every open document, so its cost grows with their
 * number, and Replace All opens and closes one hidden document per file. Those
 * events are therefore merged; any send also serves the events still waiting.
 *
 * Only hidden documents may wait. The server must have a document's indent
 * unit before it may publish diagnostics for it: a lint that starts with the
 * placeholder unit can finish after the real one arrives, and then the wrong
 * diagnostics stay until the next edit. So a document shown in the UI is sent
 * at once, and whatever is waiting is sent before `sendActivity` makes more
 * documents eligible for diagnostics.
 *
 * The caller uses the returned throttle to send after other changes.
 */
export function registerEditorStateSync(
    context: Pick<vscode.ExtensionContext, 'subscriptions'>,
    sendIndentUnits: () => void,
    sendActivity: () => void,
): BurstThrottle {
    const indentUnits = new BurstThrottle(sendIndentUnits);
    const reportActivity = () => {
        indentUnits.flush();
        sendActivity();
    };

    context.subscriptions.push(
        indentUnits,
        // A hidden text model can be opened by another extension without
        // appearing in visible editors, so tab changes are the authoritative
        // diagnostic-ownership signal.
        vscode.window.onDidChangeActiveTextEditor(reportActivity),
        vscode.window.tabGroups.onDidChangeTabs(reportActivity),
        vscode.window.onDidChangeVisibleTextEditors((editors) => {
            reportActivity();
            // A document can be opened first as a hidden text model. Initial
            // TextEditor creation does not guarantee an options-change event,
            // so visibility is the first reliable point at which
            // detectIndentation/status-bar-resolved values can be observed.
            if (editors.some((editor) => isIndentUnitDocument(editor.document))) {
                indentUnits.run_now();
            }
        }),
        vscode.window.onDidChangeTextEditorOptions((event) => {
            if (isIndentUnitDocument(event.textEditor.document)) {
                indentUnits.run_now();
            }
        }),
        vscode.workspace.onDidOpenTextDocument((doc) => {
            if (!isIndentUnitDocument(doc)) return;
            // A document can open with a tab (one restored with the window) or
            // a visible editor (switching its language closes and reopens it)
            // and no tab or editor event to follow.
            if (isShownInEditorUi(doc)) {
                indentUnits.run_now();
            } else {
                indentUnits.request();
            }
        }),
        vscode.workspace.onDidCloseTextDocument((doc) => {
            if (!isIndentUnitDocument(doc)) return;
            forgetResolvedEditorOptions(doc.uri.toString());
            indentUnits.request();
        }),
    );
    return indentUnits;
}
