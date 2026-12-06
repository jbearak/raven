import * as vscode from 'vscode';
import {
    detect_r_statement,
    get_upward_bounds,
    get_downward_bounds,
} from './statement-detector';
import { choose_r_console } from './r-terminal-manager';
import { send_code, location_in } from './send-code';
import { send_options_for, send_to_r_console } from './console-send';
import type { SendLocation } from './console-ipc';
import { R_CONSOLE_FEATURE, refuse_in_restricted_mode } from '../workspace-trust';

type SendMode = 'statement' | 'upward' | 'downward' | 'file';

function get_lines(document: vscode.TextDocument): string[] {
    const lines: string[] = [];
    for (let i = 0; i < document.lineCount; i++) {
        lines.push(document.lineAt(i).text);
    }
    return lines;
}

function advance_cursor(
    editor: vscode.TextEditor,
    end_line: number
): void {
    const config = vscode.workspace.getConfiguration('raven.sendToR');
    if (!config.get<boolean>('advanceCursorOnSend', true)) return;

    const next = end_line + 1;
    if (next >= editor.document.lineCount) return;

    const pos = new vscode.Position(next, 0);
    editor.selection = new vscode.Selection(pos, pos);
    editor.revealRange(new vscode.Range(pos, pos));
}

async function compute_send_payload(
    editor: vscode.TextEditor,
    mode: SendMode,
): Promise<{ code: string; advance_to_line: number | null; location?: SendLocation } | null> {
    const document = editor.document;

    if (mode === 'file') {
        if (document.isUntitled || document.isDirty) {
            const saved = await document.save();
            if (!saved) return null;
        }
        if (document.isUntitled) return null;
        return {
            code: `source(${JSON.stringify(document.uri.fsPath)}, echo = TRUE)`,
            advance_to_line: null,
        };
    }

    if (mode === 'statement') {
        if (!editor.selection.isEmpty) {
            return {
                code: document.getText(editor.selection),
                advance_to_line: null,
                location: location_in(document, editor.selection.start),
            };
        }
        const lines = get_lines(document);
        const bounds = detect_r_statement(lines, editor.selection.active.line);
        return {
            code: lines.slice(bounds.start_line, bounds.end_line + 1).join('\n'),
            advance_to_line: bounds.end_line,
            location: location_in(document, new vscode.Position(bounds.start_line, 0)),
        };
    }

    const lines = get_lines(document);
    const bounds = mode === 'upward'
        ? get_upward_bounds(lines, editor.selection.active.line)
        : get_downward_bounds(lines, editor.selection.active.line);
    return {
        code: lines.slice(bounds.start_line, bounds.end_line + 1).join('\n'),
        advance_to_line: null,
        location: location_in(document, new vscode.Position(bounds.start_line, 0)),
    };
}

async function handle_send(mode: SendMode): Promise<void> {
    const editor = vscode.window.activeTextEditor;
    if (!editor) return;
    // Before Source File saves the document.
    if (refuse_in_restricted_mode(R_CONSOLE_FEATURE)) return;

    const payload = await compute_send_payload(editor, mode);
    if (!payload) return;
    const { code, advance_to_line, location } = payload;

    const sent = await send_to_r_console(code, {
        how: mode === 'file' ? 'text' : 'code',
        location,
    });

    if (sent && advance_to_line !== null) {
        advance_cursor(editor, advance_to_line);
    }
}

async function handle_terminal_send(mode: SendMode): Promise<void> {
    const editor = vscode.window.activeTextEditor;
    if (!editor) return;
    if (refuse_in_restricted_mode(R_CONSOLE_FEATURE)) return;

    const terminal = vscode.window.activeTerminal;
    if (!terminal) {
        vscode.window.showErrorMessage('No active terminal. Open a terminal first.');
        return;
    }

    const payload = await compute_send_payload(editor, mode);
    if (!payload) return;
    const { code, advance_to_line, location } = payload;

    terminal.show(true);
    const sent = send_code(terminal, code, send_options_for(mode === 'file' ? 'text' : 'code'), location);

    if (sent && advance_to_line !== null) {
        advance_cursor(editor, advance_to_line);
    }
}

export function register_send_to_r_commands(
    context: vscode.ExtensionContext
): void {
    const commands: Array<[string, SendMode]> = [
        ['raven.runLineOrSelection', 'statement'],
        ['raven.runUpwardLines', 'upward'],
        ['raven.runDownwardLines', 'downward'],
        ['raven.sourceFile', 'file'],
    ];

    for (const [id, mode] of commands) {
        context.subscriptions.push(
            vscode.commands.registerCommand(id, () => handle_send(mode))
        );
    }

    context.subscriptions.push(
        // Its picker probes the shell for consoles, and the choice is moot
        // while no console may start.
        vscode.commands.registerCommand('raven.chooseRConsole', () =>
            refuse_in_restricted_mode(R_CONSOLE_FEATURE) ? undefined : choose_r_console()),
    );

    // Terminal submenu: send to active terminal using the configured send method.
    const terminal_commands: Array<[string, SendMode]> = [
        ['raven.terminal.runLineOrSelection', 'statement'],
        ['raven.terminal.runUpwardLines', 'upward'],
        ['raven.terminal.runDownwardLines', 'downward'],
        ['raven.terminal.sourceFile', 'file'],
    ];

    for (const [id, mode] of terminal_commands) {
        context.subscriptions.push(
            vscode.commands.registerCommand(id, () => handle_terminal_send(mode))
        );
    }
}
