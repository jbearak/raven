import * as vscode from 'vscode';
import { register_chunk_commands } from './chunk-commands';
import { register_chunk_codelens } from './chunk-codelens';
import { register_chunk_navigation } from './chunk-navigation';
import { register_chunk_decorations } from './chunk-highlighting';

/**
 * Register the chunk features Positron and its Quarto extension also provide:
 *
 *   - Navigation commands (`raven.goToNextChunk`, `raven.goToPreviousChunk`,
 *     `raven.selectCurrentChunk`).
 *   - Background-tint decorations and the active-cell indicator.
 *   - The chunk CodeLens provider (button set is user-configurable via
 *     `raven.chunks.codeLens.commands`).
 *
 * Callers register them only when `resolveRConsoleActivation()` is `enabled`,
 * so Positron users don't get two of each.
 */
export function register_chunk_surfaces(
    context: vscode.ExtensionContext,
): void {
    register_chunk_navigation(context);
    register_chunk_decorations(context);
    register_chunk_codelens(context);
}

/**
 * Register the chunk run commands (`raven.runCurrentChunk` and friends, plus
 * the positional variants the CodeLens invokes). They send code to an R
 * console, so callers must have called `register_r_terminal` first.
 */
export function register_chunk_run_commands(
    context: vscode.ExtensionContext,
): void {
    register_chunk_commands(context);
}
