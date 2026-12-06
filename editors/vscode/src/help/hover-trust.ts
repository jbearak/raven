/**
 * Which part of a hover may carry command-link trust.
 *
 * The language server heads an R help hover with a link that opens the
 * topic in the help panel (`build_help_panel_link` in
 * `crates/raven/src/handlers.rs`):
 *
 * ```text
 * **[`pkg::topic`](command:raven.openHelpPanel?<percent-encoded JSON>)**\n\n
 * ```
 *
 * The rest of a hover is built from workspace and package text (definition
 * statements, parameter defaults, roxygen, package names). The server
 * escapes that text, but the client does not rely on it: only a value that
 * starts with exactly this heading has the heading split off, and only the
 * heading is trusted. The server percent-encodes the arguments with every
 * non-alphanumeric byte escaped and strips backticks from the label, so the
 * pattern admits nothing else.
 *
 * Kept free of `vscode` imports so Bun can test it directly.
 */

const HELP_HEADING =
    /^\*\*\[`[^`\r\n]*`\]\(command:raven\.openHelpPanel\?[A-Za-z0-9%]*\)\*\*\n\n/;

/** The server's help-panel heading at the start of `value`, and what
 *  follows it; `undefined` when `value` does not start with one. */
export function splitHelpHeading(value: string): { heading: string; body: string } | undefined {
    const m = HELP_HEADING.exec(value);
    if (!m) return undefined;
    return { heading: m[0], body: value.slice(m[0].length) };
}
