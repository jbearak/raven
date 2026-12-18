import * as yaml from 'js-yaml';

const MarkdownIt = require('markdown-it') as new (options?: { html?: boolean }) => {
    parse(source: string, env: Record<string, never>): MarkdownItToken[];
};

interface MarkdownItToken {
    type: string;
    map: [number, number] | null;
    info: string;
    markup: string;
    content: string;
}

const markdown_parser = new MarkdownIt({ html: true });

/**
 * Code-chunk detection for R Markdown / Quarto fenced blocks, regular Markdown
 * fenced code blocks, and `.R` cell markers.
 *
 * Pure functions (no VS Code dependency) — unit-testable from `tests/bun/`.
 *
 * Chunk forms supported:
 *   - Rmd/Qmd fenced block: ```` ```{r ...} ```` … ```` ``` ```` (backticks or tildes,
 *     fence must start at column 0; closing fence must use the same character and be
 *     at least as long as the opener).
 *   - Markdown fenced block: ```` ```r ```` … ```` ``` ```` (backticks or tildes,
 *     case-insensitive language tag, with up to three leading spaces as CommonMark
 *     permits for a top-level fence).
 *   - `.R` cell marker: a line matching `/^#+\s*%%/` starts a new cell that extends
 *     until the next marker or end-of-file.
 *
 * The `language` field is normalized to lower case. For `.R` cells it is always `'r'`.
 */

export type ChunkKind = 'rmd' | 'markdown' | 'r';
export type DocumentKind = ChunkKind;

export interface Chunk {
    /** 0-based line index of the chunk header (fence or `# %%` line). */
    header_line: number;
    /**
     * 0-based line index of the last content line (inclusive).
     * For a fenced chunk, this is one line above `closing_fence_line` when the
     * fence is present, or the last line of the file when unclosed.
     * For a `.R` cell, this is the line above the next cell marker (or EOF).
     */
    end_line: number;
    /**
     * 0-based line index of the closing fence. `null` for `.R` cells and for
     * unclosed fenced chunks that run off the end of the file.
     */
    closing_fence_line: number | null;
    /** Language tag from the chunk header, lower-cased. `.R` cells are always `'r'`. */
    language: string;
    /** Optional first identifier in the header (e.g. `setup` in `{r setup, eval=FALSE}`). */
    label: string | null;
    /** Parsed `key=value` options from the header (unquoted, trimmed). */
    options: Record<string, string>;
    /** Static eval flag, with leading YAML body options overriding the header. */
    is_eval_false: boolean;
    /** Marker for which detection path produced this chunk. */
    kind: ChunkKind;
    /** Parser-normalized body for Markdown fences. */
    executable_code?: string;
}

// Groups: fence, language tag, and the rest of the braces. The rest must not
// start with a language-tag character, which pins the tag to its longest run
// (the only split that could match) instead of retrying every shorter one, a
// quadratic search on an unclosed header such as "```{aaaa…".
const FENCE_HEADER_RE = /^(`{3,}|~{3,})\s*\{([A-Za-z0-9_+.\-]+)((?![A-Za-z0-9_+.\-])[^}]*)\}\s*$/;
const FENCE_CLOSE_RE = /^(`{3,}|~{3,})\s*$/;
// Cell marker: a comment line that starts with `# %%` (any number of leading `#`),
// followed by end-of-line or whitespace. This avoids matching `# %%%` (three or
// more `%`) or `# %%inline-text` which are not cell delimiters in VS Code's
// interactive-cell convention. Note: `# %%----` (no space) is NOT a cell marker —
// it falls through to `is_section_divider` and acts as a cell-end boundary instead.
const CELL_MARKER_RE = /^#+\s*%%(?!%)(?:\s.*)?$/;
/** Match a fenced chunk header: groups are fence, language tag, and the rest of the braces. */
export function match_fence_header(line: string): RegExpExecArray | null {
    return FENCE_HEADER_RE.exec(line);
}

const SECTION_DIVIDER_BOUNDARY = '-#+=*';
const LINE_TERMINATOR_RE = /[\n\r\u2028\u2029]/;

/**
 * Whether `line` is an RStudio-style section divider: a comment line ending in
 * 4+ consecutive boundary characters from the set { - # + = * }, with optional
 * title text in between. Examples: "# Title ====", "# Setup ----",
 * "## Section #####". Recognized as a cell-END marker only when mixing with
 * `# %%` cells in `.R` files (parity with vscode-R). A line that matches both
 * `CELL_MARKER_RE` and this test is treated as a cell marker —
 * `CELL_MARKER_RE` is tested first.
 *
 * Accepts exactly the lines `/^#+(?!')\s*.*[-#+=*]{4,}\s*$/` accepts. That
 * regex backtracked cubically (a 4,000-character line of `#` took 26 s on the
 * extension host), so the same rule is written out here:
 *
 * - `\s*$`: the boundary run ends at the last non-whitespace character, and
 *   `trimEnd` strips the same characters as `\s`.
 * - The run cannot use the first `#`, so `####` is not a divider but `#####` is.
 * - `(?!')` excludes roxygen doc comments (`#' @param x A value -----`). Only a
 *   single leading `#` followed by `'` is excluded: with two or more, `#+` can
 *   stop before the last `#`, so `##' x ----` is a divider.
 * - Between `#+` and the run, `\s*` may cross a line terminator (VS Code keeps
 *   U+2028 inside a line) but `.*` may not.
 */
export function is_section_divider(line: string): boolean {
    const body = line.trimEnd();
    const run_start = body.length - 4;
    let hashes = 0;
    while (hashes < body.length && body[hashes] === '#') hashes++;
    if (hashes === 0 || run_start < 1) return false;
    for (let i = run_start; i < body.length; i++) {
        if (!SECTION_DIVIDER_BOUNDARY.includes(body[i])) return false;
    }
    // `#+` stops before the last leading `#`: nothing for `\s*`, all text for `.*`.
    if (hashes >= 2 && !LINE_TERMINATOR_RE.test(body.slice(hashes, run_start))) return true;
    // `#+` takes every leading `#`.
    return hashes <= run_start
        && body[hashes] !== "'"
        && !LINE_TERMINATOR_RE.test(body.slice(hashes, run_start).trimStart());
}

/**
 * Classify a document path (or URI string) by file extension.
 * Falls back to `'r'` so behavior in unknown contexts is predictable.
 */
export function classify_chunk_document(file_name_or_uri: string): DocumentKind {
    const lower = file_name_or_uri.toLowerCase();
    if (lower.endsWith('.rmd') || lower.endsWith('.rmarkdown') || lower.endsWith('.qmd')) return 'rmd';
    if (lower.endsWith('.md') || lower.endsWith('.markdown')) return 'markdown';
    return 'r';
}

/**
 * Classify a document by inspecting both its languageId and its URI. Used at
 * the VS Code adapter layer (commands, CodeLens, decorations) where we have
 * a full `TextDocument`. Language IDs classify untitled buffers, while saved
 * Rmd/Qmd paths retain their extension-backed classification if another
 * extension or user association reports them as generic Markdown.
 */
export function classify_chunk_document_for_document(
    document: { languageId: string; uri: { fsPath: string; path: string } },
): DocumentKind {
    const lang = document.languageId.toLowerCase();
    if (lang === 'rmd' || lang === 'quarto') return 'rmd';
    if (lang === 'markdown') {
        // Saved Rmd/Qmd files can be claimed as generic Markdown by a user
        // association or sibling extension. Preserve their extension-backed
        // knitr classification; the languageId path is authoritative for
        // untitled Markdown buffers and ordinary Markdown paths.
        const path_kind = classify_chunk_document(document.uri.fsPath || document.uri.path);
        return path_kind === 'rmd' ? 'rmd' : 'markdown';
    }
    return classify_chunk_document(document.uri.fsPath || document.uri.path);
}

/**
 * Cheap substring screen for "does this document contain any chunk anchors?".
 * Lets callers skip the per-line detector loop on plain `.R` files that never
 * use cell markers and on prose-only `.Rmd` / `.Rmarkdown` documents.
 *
 * The screen is intentionally coarse: returning `true` only guarantees that an
 * anchor character sequence is present somewhere in the text, not that any
 * valid chunk will actually be detected. Use the result as a fast-path gate,
 * not as authoritative chunk presence.
 */
export function has_chunk_anchor(text: string, kind: DocumentKind): boolean {
    if (kind === 'r') return text.includes('%%');
    return text.includes('```') || text.includes('~~~');
}

/**
 * Parse the body of a chunk header (everything between `{` and `}`, excluding the
 * leading language tag). Returns the optional label (first bare identifier) and a
 * map of `key=value` options. Values are returned unquoted and trimmed.
 */
function parse_header_options(rest: string): { label: string | null; options: Record<string, string> } {
    const options: Record<string, string> = {};
    let label: string | null = null;
    const trimmed = rest.trim();
    if (trimmed.length === 0) return { label, options };

    // Split on commas while keeping nested parens/brackets/braces and quoted
    // strings intact, so values like `fig.dim=c(5, 6)` or `lab="a,b"` survive.
    // Backslash-escaped quotes inside a quoted span are respected.
    const parts: string[] = [];
    let current = '';
    let in_quote: '"' | "'" | null = null;
    let depth = 0;
    for (let i = 0; i < trimmed.length; i++) {
        const ch = trimmed[i];
        if (in_quote) {
            current += ch;
            if (ch === '\\' && i + 1 < trimmed.length) {
                current += trimmed[i + 1];
                i++;
                continue;
            }
            if (ch === in_quote) in_quote = null;
            continue;
        }
        if (ch === '"' || ch === "'") {
            in_quote = ch;
            current += ch;
            continue;
        }
        if (ch === '(' || ch === '[' || ch === '{') {
            depth++;
            current += ch;
            continue;
        }
        if (ch === ')' || ch === ']' || ch === '}') {
            if (depth > 0) depth--;
            current += ch;
            continue;
        }
        if (ch === ',' && depth === 0) {
            parts.push(current);
            current = '';
            continue;
        }
        current += ch;
    }
    if (current.length > 0) parts.push(current);

    for (const raw of parts) {
        const part = raw.trim();
        if (part.length === 0) continue;
        const eq = part.indexOf('=');
        if (eq === -1) {
            // Bare token: the first one is the label.
            if (label === null) {
                label = part;
            }
            continue;
        }
        const key = part.slice(0, eq).trim();
        let value = part.slice(eq + 1).trim();
        // Strip surrounding quotes for convenience.
        if ((value.startsWith('"') && value.endsWith('"')) ||
            (value.startsWith("'") && value.endsWith("'"))) {
            value = value.slice(1, -1);
        }
        if (key.length > 0) options[key] = value;
    }

    return { label, options };
}

function eval_false_from_options(options: Record<string, string>): boolean {
    const raw = options.eval;
    if (raw === undefined) return false;
    const v = raw.trim().toUpperCase();
    return v === 'F' || v === 'FALSE';
}

/** ASCII option names, excluding scalar spellings even when quoted. */
function body_option_key_supported(key: unknown): boolean {
    return typeof key === 'string' && /^[A-Za-z_][A-Za-z0-9_.-]*$/.test(key)
        && !/^(?:null|Null|NULL|true|True|TRUE|false|False|FALSE)$/.test(key);
}

/**
 * Inspect the leading contiguous `#| ` YAML block using knitr/xfun's first-line
 * discriminator. Body options override the fence header. Undefined means no
 * override; false keeps analysis enabled for unknown or invalid metadata.
 *
 * Parse structure so nested values and multiline strings cannot masquerade as
 * eval options. Infer only YAML boolean scalars, never execute tags, and
 * reject anchors/aliases. Size/depth limits bound work during editor updates.
 * Keep this contract aligned with chunks::body_eval_false in Rust.
 */
function body_eval_false(lines: string[], start: number, end: number): boolean | undefined {
    if (start >= end || !lines[start].startsWith('#| ')) return undefined;
    if (!/^[^ :]+:(?:\s|$)/.test(lines[start].slice(3))) return false;

    const parts: string[] = [];
    let bytes = 0;
    for (let i = start; i < end && lines[i].startsWith('#| '); i++) {
        const option = lines[i].slice(3);
        bytes += Buffer.byteLength(option, 'utf8') + 1;
        if (bytes > 64 * 1024) return false;
        parts.push(option);
    }
    try {
        const frames: {
            start: number;
            child_end: number;
            key: boolean;
            valid_keys: boolean;
            objects?: Set<object>;
        }[] = [];
        const value = yaml.load(parts.join('\n'), {
            schema: yaml.JSON_SCHEMA,
            listener: (event, state) => {
                if (event === 'open') {
                    if (frames.length > 32) throw new Error('Chunk option depth limit');
                    // A ':' between sibling nodes marks a mapping value. Flow
                    // mappings may consume whitespace/comments before opening
                    // it. Explicit keys with omitted values have no callback,
                    // so alternating key/value callbacks is not sufficient.
                    const parent = frames[frames.length - 1];
                    const separator = parent ? state.input.slice(parent.child_end, state.position) : '';
                    frames.push({
                        start: state.position,
                        child_end: state.position,
                        key: !/^(?:\s|#[^\r\n]*(?:\r?\n|$))*:/.test(separator),
                        valid_keys: true,
                    });
                } else {
                    const frame = frames.pop()!;
                    if (state.kind === 'mapping' && !frame.valid_keys) {
                        throw new Error('Unsupported chunk option key');
                    }
                    // Compact pairs such as [name: value] create map objects
                    // without a mapping callback. Require explicit {...} nodes
                    // so key and depth validation sees every mapping.
                    if (state.kind === 'sequence' && (state.result as unknown[]).some(item =>
                        item !== null && typeof item === 'object' && !frame.objects?.has(item))) {
                        throw new Error('Implicit flow mapping is unsupported');
                    }
                    const parent = frames[frames.length - 1];
                    if (parent && frame.key && (state.kind !== 'scalar'
                        || !body_option_key_supported(state.result))) {
                        parent.valid_keys = false;
                    }
                    if (parent) {
                        parent.child_end = state.position;
                        if (state.result !== null && typeof state.result === 'object') {
                            (parent.objects ??= new Set()).add(state.result);
                        }
                    }
                    if (frames.length === 32 && state.kind !== 'scalar' && state.kind !== null) {
                        throw new Error('Chunk option depth limit');
                    }
                    if (/^(?:\s|#[^\r\n]*(?:\r?\n|$))*!/.test(state.input.slice(frame.start, state.position))) {
                        throw new Error('Chunk option tags are unsupported');
                    }
                    // js-yaml exposes anchor in listener state; @types omits it.
                    if ((state as yaml.State & { anchor: string | null }).anchor !== null) {
                        throw new Error('Chunk option anchors are unsupported');
                    }
                }
            },
        });
        if (value === null || typeof value !== 'object' || Array.isArray(value)) return false;
        const options = value as Record<string, unknown>;
        return Object.prototype.hasOwnProperty.call(options, 'eval') ? options.eval === false : undefined;
    } catch {
        return false;
    }
}

/**
 * Detect all chunks in the document, in source order.
 * `kind` controls which form to look for (caller decides via `classify_chunk_document`).
 */
export function detect_chunks(lines: string[], kind: DocumentKind): Chunk[] {
    if (kind === 'rmd') return detect_rmd_chunks(lines);
    if (kind === 'markdown') return detect_markdown_chunks(lines);
    return detect_r_cells(lines);
}

/** Detect fenced chunks; resolve eval inside each body without changing its bounds. */
function detect_rmd_chunks(lines: string[]): Chunk[] {
    const chunks: Chunk[] = [];
    let i = 0;
    while (i < lines.length) {
        const header_match = match_fence_header(lines[i]);
        if (!header_match) {
            i++;
            continue;
        }
        const fence = header_match[1];
        const lang = header_match[2].toLowerCase();
        const { label, options } = parse_header_options(header_match[3] ?? '');

        // Find a matching closing fence (same char, at least as long).
        const fence_char = fence[0];
        const min_len = fence.length;
        let closing_line: number | null = null;
        for (let j = i + 1; j < lines.length; j++) {
            const close_match = FENCE_CLOSE_RE.exec(lines[j]);
            if (close_match && close_match[1][0] === fence_char && close_match[1].length >= min_len) {
                closing_line = j;
                break;
            }
        }
        const end_line = closing_line !== null ? closing_line - 1 : lines.length - 1;
        chunks.push({
            header_line: i,
            end_line: Math.max(end_line, i),
            closing_fence_line: closing_line,
            language: lang,
            label,
            options,
            is_eval_false: body_eval_false(lines, i + 1, closing_line ?? lines.length)
                ?? eval_false_from_options(options),
            kind: 'rmd',
        });
        i = closing_line !== null ? closing_line + 1 : lines.length;
    }
    return chunks;
}

/**
 * Detect ordinary Markdown fenced code blocks from their first info-string
 * token. Unlike knitr chunks, these use a bare language tag (` ```r ` rather
 * than ` ```{r} `) and carry no Raven-interpreted chunk options.
 *
 * `markdown-it` supplies CommonMark-compatible block parsing and source maps,
 * so fences inside containers and raw HTML follow the same core block parsing
 * used by VS Code's Markdown rendering. The CodeLens provider later filters
 * the returned fence tokens through `is_runnable_chunk`.
 */
function detect_markdown_chunks(lines: string[]): Chunk[] {
    const chunks: Chunk[] = [];
    const parse_lines = mask_markdown_frontmatter(lines);
    for (const token of markdown_parser.parse(parse_lines.join('\n'), {})) {
        if (token.type !== 'fence' || token.map === null) continue;
        const [header_line, block_end] = token.map;
        const raw_info = token.info.trim();
        const language = (raw_info.split(/[ \t]/, 1)[0] ?? '').toLowerCase();
        const executable_code = token.content.endsWith('\n')
            ? token.content.slice(0, -1)
            : token.content;
        const content_line_count = executable_code.length === 0
            ? 0
            : executable_code.split('\n').length;
        const closing_fence_line = block_end > header_line + content_line_count + 1
            ? block_end - 1
            : null;
        chunks.push({
            header_line,
            end_line: content_line_count === 0 ? header_line : header_line + content_line_count,
            closing_fence_line,
            language,
            label: null,
            options: {},
            is_eval_false: false,
            kind: 'markdown',
            executable_code,
        });
    }
    return chunks;
}

/** Blank terminated leading YAML front matter while preserving source lines. */
function mask_markdown_frontmatter(lines: string[]): string[] {
    if (lines.length === 0 || !/^---[ \t]*$/.test(lines[0].replace(/^\uFEFF/, ''))) {
        return lines;
    }
    for (let i = 1; i < lines.length; i++) {
        if (!/^(?:---|\.\.\.)[ \t]*$/.test(lines[i])) continue;
        const masked = lines.slice();
        for (let j = 0; j <= i; j++) masked[j] = '';
        return masked;
    }
    return lines;
}

function detect_r_cells(lines: string[]): Chunk[] {
    const chunks: Chunk[] = [];

    // Pass 1: enumerate cell markers (cell-START lines) and section dividers
    // (cell-END-only lines). A line that matches CELL_MARKER_RE is always a
    // marker even if `is_section_divider` would also accept it — that lets users
    // write headers like `# %% ====` without losing the cell-start meaning.
    const marker_lines: number[] = [];
    const divider_lines = new Set<number>();
    for (let i = 0; i < lines.length; i++) {
        if (CELL_MARKER_RE.test(lines[i])) {
            marker_lines.push(i);
        } else if (is_section_divider(lines[i])) {
            divider_lines.add(i);
        }
    }

    // Pass 2: for each cell marker, find the cell end — whichever comes
    // first: the next cell marker, a section divider, or EOF. When a section
    // divider closes the cell, the divider line itself is the last line of
    // the cell (end_line === divider_line). Content between a divider and
    // the next `# %%` is not part of any cell.
    for (let m = 0; m < marker_lines.length; m++) {
        const header_line = marker_lines[m];
        const next_marker = m + 1 < marker_lines.length ? marker_lines[m + 1] : lines.length;
        let end_line = next_marker - 1;
        for (let i = header_line + 1; i < next_marker; i++) {
            if (divider_lines.has(i)) {
                end_line = i;
                break;
            }
        }
        chunks.push({
            header_line,
            end_line: Math.max(end_line, header_line),
            closing_fence_line: null,
            language: 'r',
            label: null,
            options: {},
            is_eval_false: false,
            kind: 'r',
        });
    }
    return chunks;
}

/**
 * Find the chunk that contains a given 0-based line index, or `null` if the line
 * is outside any chunk. The header and closing-fence lines are considered
 * "inside" fenced chunks.
 */
export function find_chunk_at_line(chunks: Chunk[], line: number): Chunk | null {
    for (const c of chunks) {
        const last = c.closing_fence_line ?? c.end_line;
        if (line >= c.header_line && line <= last) return c;
    }
    return null;
}

/**
 * Return chunks whose last line is strictly above the cursor line. When the cursor
 * sits inside a chunk, that chunk is NOT included in the result.
 */
export function chunks_above(chunks: Chunk[], line: number): Chunk[] {
    const out: Chunk[] = [];
    for (const c of chunks) {
        const last = c.closing_fence_line ?? c.end_line;
        if (last < line) out.push(c);
    }
    return out;
}

/**
 * Return chunks whose header line is strictly below the cursor line. When the cursor
 * sits inside a chunk, that chunk is NOT included in the result.
 */
export function chunks_below(chunks: Chunk[], line: number): Chunk[] {
    const out: Chunk[] = [];
    for (const c of chunks) {
        if (c.header_line > line) out.push(c);
    }
    return out;
}

/**
 * Find the runnable chunk immediately above the cursor line. When the cursor
 * sits inside a chunk, that chunk itself is skipped — "previous" means the
 * chunk before it. Non-runnable chunks (e.g. `{python}`) are skipped as well.
 * Returns `null` if there is no runnable chunk above.
 */
export function previous_runnable_chunk(chunks: Chunk[], line: number): Chunk | null {
    let candidate: Chunk | null = null;
    for (const c of chunks) {
        const last = c.closing_fence_line ?? c.end_line;
        if (last < line && is_runnable_chunk(c)) {
            candidate = c;
        } else if (c.header_line > line) {
            break;
        }
    }
    return candidate;
}

/**
 * Find the runnable chunk immediately below the cursor line. When the cursor
 * sits inside a chunk, that chunk itself is skipped — "next" means the chunk
 * after it. Non-runnable chunks are skipped as well.
 * Returns `null` if there is no runnable chunk below.
 */
export function next_runnable_chunk(chunks: Chunk[], line: number): Chunk | null {
    for (const c of chunks) {
        if (c.header_line > line && is_runnable_chunk(c)) return c;
    }
    return null;
}

/**
 * Return the executable code inside the chunk, joined with `\n`.
 * Excludes the header/fence lines.
 */
export function extract_chunk_code(lines: string[], chunk: Chunk): string {
    if (chunk.kind === 'markdown' && chunk.executable_code !== undefined) {
        return chunk.executable_code;
    }
    const start = chunk.header_line + 1;
    const end = chunk.end_line;
    if (start > end) return '';
    return lines.slice(start, end + 1).join('\n');
}

/**
 * Whether the chunk's language is something Raven can run in R (i.e. R itself).
 * Non-R language tags (python, julia, bash, …) are recognized for navigation/outline
 * purposes but not sent to the R terminal.
 */
export function is_runnable_chunk(chunk: Chunk): boolean {
    return chunk.language === 'r';
}
