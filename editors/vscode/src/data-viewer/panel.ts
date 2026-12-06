/**
 * DataViewerPanel — owns one webview tab keyed by panel name.
 *
 * Generations: every dataset replace and webviewReady lifecycle increments
 * `generation`. The handle() method captures the current generation before
 * any await, and drops the reply if a replace or reload landed in the
 * meantime. The webview also tags its requests with the generation it last
 * received and silently ignores responses tagged with an older one.
 */

import * as vscode from 'vscode';
import { R_CONSOLE_FEATURE, refuse_in_restricted_mode } from '../workspace-trust';
import * as fs from 'node:fs/promises';
import { existsSync } from 'node:fs';

import { ArrowSliceReader, ColumnSchema } from './arrow-reader';
import {
    CELL_DETAIL_LIMIT_BYTES,
    COPY_CELL_LIMIT,
    EMPTY_FILTER,
    EMPTY_SORT,
    ExtensionToWebview,
    FilterEntry,
    FilterState,
    HistogramBin,
    Layout,
    Settings,
    SortState,
    WebviewToExtension,
} from './messages';
import { decodeNonFinite, encodeNonFinite, encodeNonFiniteIfAny } from './wire-format';
import { isWebviewToExtension } from './webview-message-guard';
import { composeEffectivePermutation } from './effective-permutation';
import { isAbortError, isInterruption } from './abort';
import { isNumericArrowType } from './histograms';
import { ProfileScheduler } from './profile-scheduler';
import { VALUE_COUNTS_LIMIT } from './profile';
import type { ValueCounts } from './profile';
import { LocalEngine } from './engine';
import type { ComputedTransform, DataEngine } from './engine';
import { WorkerEngine } from './worker-engine';
import type { TransformCoordinator, Descriptor } from './transform-coordinator';
import type { TransformRequest, TransformSpec } from './scan-core';
import { hasRegex } from './scan-core';
import { sharePerm } from './perm-buffer';
import type { SortContext } from './sort';
import type { FilterContext } from './filter';
import { LayoutStore, schemaHash } from './layout-state';
import { ToolbarState, ToolbarStateStore } from './toolbar-state';
import { SortStateStore } from './sort-state';
import { FilterStateStore, nullBoundsToNaN } from './filter-state';
import { build_csp } from './csp';
import { prependRowNumbers, render_tsv, ResolvedLabels } from './tsv';
import { generateRCode, rString } from './r-code';
import { terminal_for_session } from '../send-to-r/r-terminal-manager';
import { get_send_options, send_code } from '../send-to-r/send-code';
import { applyViewerTabIcon } from '../viewer-tab-icon';

let dataViewerTraceOutput: vscode.OutputChannel | undefined;

/** A rollback target for the sort: the sort state, and the committed
 *  generation it was recorded at (its descriptor holds a registry
 *  reference while the snapshot lives). Rolling back installs it through
 *  the commit protocol, never by assignment. */
type SortSnapshot = {
    sort: SortState;
    desc?: Descriptor;
};

type FilterSnapshot = {
    filter: FilterState;
    desc?: Descriptor;
};

/** A task running past this is stopped by terminating the scan worker. */
const TRANSFORM_DEADLINE_MS = 10 * 60 * 1000;
/** The data viewer's user docs; `openHelp` topics are anchors in it. */
const DATA_VIEWER_DOCS_URL = 'https://github.com/jbearak/raven/blob/main/docs/data-viewer.md';

/** Natural and Locale sorts running past this offer "Switch to C order". */
const SLOW_SORT_MS = 3000;

/** What `View()` was called with: the deparsed expression and the kind
 *  of object (see `ViewDataEvent`). Copy as R code and Refresh use it. */
export type ViewSource = {
    expression?: string;
    sourceKind?: string;
    /** The R session that called `View()`; Refresh re-runs it there. Set
     *  with the data on every replacement, since a same-name `View()` from
     *  another session takes the panel over. */
    sessionId?: string;
};

/** A refresh carries the current sort and filter to the re-run when the
 *  schema hash still matches; past this it lapses. */
const REFRESH_CARRY_MS = 10 * 60 * 1000;

/** Engine factory: the worker engine when its bundles are on disk, else
 *  the in-process engine (headless tests). */
export type EngineFactory = (reader: ArrowSliceReader, filePath: string) => Promise<DataEngine>;

function workerEngineFactory(extensionUri: vscode.Uri, log: (line: string) => void): EngineFactory | undefined {
    const dist = vscode.Uri.joinPath(extensionUri, 'dist').fsPath;
    const readerScript = `${dist}/data-viewer-reader.js`;
    const scanScript = `${dist}/data-viewer-worker.js`;
    if (!existsSync(readerScript) || !existsSync(scanScript)) return undefined;
    return async (reader, filePath) => {
        try {
            return await WorkerEngine.start({
                filePath, nrow: reader.nrow, readerScript, scanScript, log,
            });
        } catch (err) {
            log(`data viewer: worker threads failed to start (${String(err)}); using the extension host`);
            return new LocalEngine(reader);
        }
    };
}

function specKey(sort: SortState, filter: FilterState): string {
    // encodeNonFinite: JSON.stringify writes Inf, -Inf and NaN all as null.
    return JSON.stringify(encodeNonFinite([sort.keys, sort.stringOrder ?? 'natural', filter.entries]));
}

function cloneSortState(sort: SortState): SortState {
    if (sort.keys.length === 0) return EMPTY_SORT;
    return {
        keys: sort.keys.map(k => ({ ...k })),
        labelsOnWhenSorted: sort.labelsOnWhenSorted,
        ...(sort.stringOrder ? { stringOrder: sort.stringOrder } : {}),
    };
}

function cloneFilterEntry(entry: FilterEntry): FilterEntry {
    const predicate = entry.predicate.kind === 'setIn' || entry.predicate.kind === 'setNotIn'
        ? { ...entry.predicate, values: [...entry.predicate.values] }
        : { ...entry.predicate };
    return {
        ...entry,
        predicate: predicate as FilterEntry['predicate'],
    };
}

function cloneFilterState(filter: FilterState): FilterState {
    if (filter.entries.length === 0) return EMPTY_FILTER;
    return {
        entries: filter.entries.map(cloneFilterEntry),
        labelsOnWhenFiltered: filter.labelsOnWhenFiltered,
    };
}


export class DataViewerPanel {
    readonly panelName: string;
    private readonly webviewPanel: vscode.WebviewPanel;
    private reader: ArrowSliceReader;
    private filePath: string;
    private generation = 0;
    private webviewReady = false;
    private webviewInitialized = false;
    private disposed = false;
    private nullCountAbort: AbortController | null = null;
    private nullCountCache: { reader: ArrowSliceReader; counts: Float64Array } | null = null;
    private dictionaries: Record<number, string[]> = {};
    private columns: ColumnSchema[] = [];
    private layout: Layout = { columnWidths: {}, hiddenColumns: [] };
    /** Current sort state. Mirrors what the webview sees in its header
     *  glyphs and toolbar chip strip. Updated by `setSort` and by
     *  init/replace's restore path. */
    private sort: SortState = EMPTY_SORT;
    /** Backing store for {@link permutation}; written only via its setter. */
    private permutationValue: Uint32Array | undefined;
    /** Monotonic request token — bumped for every setSort and lifecycle
     *  abort so stale async sort work can be detected and dropped. */
    private sortGeneration = 0;
    /** Generation-local rollback snapshots keyed by request id. The webview
     *  tells us which accepted id to roll back to on a later failure; keeping
     *  this host-side preserves the already-built permutation. Key 0 is the
     *  current init/replace baseline. */
    private sortSnapshots = new Map<number, SortSnapshot>([[0, { sort: EMPTY_SORT }]]);
    /** Current filter state. Mirrors what the webview shows in the chip
     *  strip. Updated by `setFilters` and by init/replace's restore path. */
    private filter: FilterState = EMPTY_FILTER;
    /** Backing store for {@link filteredIndices}; written only via its setter. */
    private filteredIndicesValue: Uint32Array | undefined;
    /** Monotonic counter — bumped on every setFilters call so stale
     *  async results can be detected and dropped. */
    private filterGeneration = 0;
    /** Generation-local rollback snapshots keyed by request id. The webview
     *  tells us which accepted id to roll back to on a later failure; keeping
     *  this host-side preserves the already-built filtered index. Key 0 is
     *  the current init/replace baseline. */
    private filterSnapshots = new Map<number, FilterSnapshot>([[0, { filter: EMPTY_FILTER }]]);
    /** Per-column numeric histogram cache, keyed by column index, for the
     *  current reader. Populated lazily by the `getHistogram` handler (a
     *  histogram costs two full column scans, so we never recompute one).
     *  Cleared on `replace()` because the new reader is a different dataset. */
    private histogramCache = new Map<number, HistogramBin[]>();
    private readonly traceId = `${Date.now().toString(36)}-${Math.random().toString(36).slice(2, 8)}`;
    /** Latest visible-row range observed via lifecycle events. Used by
     *  the integration test API. `undefined` until the first lifecycle
     *  message arrives; cleared on `replace()` so a stale range from the
     *  previous dataset is never returned for the new one. */
    private lastVisibleRange: { start: number; end: number } | undefined;
    /** Latest on-screen row range observed via lifecycle events. This
     *  excludes fetched-but-hidden overscan rows. */
    private lastViewportRange: { start: number; end: number } | undefined;
    /** Latest selected focus cell observed via lifecycle events. */
    private lastFocusCell: { row: number; col: number } | undefined;
    // --- Saved-sort/filter restore on open (#519) ---
    /** Controls the in-flight restore's column reads. A webview Cancel
     *  aborts it; cancellation is read from the captured signal, not a
     *  shared boolean, so a concurrent send can't erase an in-flight
     *  cancel. */
    private restoreAbort: AbortController | null = null;
    /** True while a cancellable restore is reading columns. Gates the
     *  in-flight vs. already-completed cancel paths and makes interactive
     *  setSort/setFilters no-op so a generation bump can't strand it. */
    private restoring = false;
    /** True once a restore in flight has posted its paint-enabling
     *  init/replace (so the webview can unblock and fire interactive
     *  sort/filter) but has not yet cleared {@link restoring} in
     *  `paintWithRestore`'s `finally`. In that window `handleSetSort` /
     *  `handleSetFilters` reconcile a dropped interactive request with a
     *  rollback ack instead of stranding its optimistic pill, whereas a
     *  pre-paint request is still dropped silently (the imminent paint
     *  resets the pill). See #550. */
    private restorePainted = false;
    /** Monotonic id of the active restore (-1 ⇔ none). The
     *  restorePending/cancelRestore handshake key. Kept distinct from
     *  `generation`, which invalidates stale webview messages across reloads
     *  and dataset replacement rather than identifying a specific restore. */
    private restoreId = -1;
    /** Source of {@link restoreId}; bumped per restore begun. */
    private restoreSeq = 0;
    /** True when the user clicked Cancel on an in-flight restore but the
     *  abort has not yet been observed by paintWithRestore. Lets a webview
     *  reload that races into that window honor the cancel (forget the
     *  prefs) instead of bailing stale and re-restoring them. */
    private restoreCancelRequested = false;
    /** Schema hashes whose persisted prefs a late clear-and-forget is
     *  durably clearing. A hash is added before the natural-order post and
     *  the store writes, and removed once they finish. A `webviewReady`/
     *  `replace()` that re-reads the store inside that window would otherwise
     *  load the still-saved prefs and re-restore exactly what the user
     *  cancelled; `paintWithRestore` honors this set and drops those prefs.
     *  A `Set` (not a single hash) so overlapping forgets for two different
     *  schemas cannot clobber each other's suppression. */
    private readonly pendingForgetHashes = new Set<string>();
    /** schemaHash → highest panel generation at which that schema's persisted
     *  sort/filter were forgotten. A `saveSort`/`saveFilter` whose issuing
     *  `panelGeneration` is below this epoch is a stale pre-forget write and is
     *  dropped, so a restore-cancel cannot be resurrected by a late or racing
     *  save (#552). Durable (never deleted) and monotonic — unlike
     *  {@link pendingForgetHashes}, which is transient and guards the restore
     *  *read* path during the clear window. The write-path guard moved here
     *  because the marker could neither suppress a save landing after it was
     *  deleted nor distinguish a stale save from a fresh post-cancel one.
     *
     *  Not pruned: an entry must outlive every late/debounced save for its
     *  schema, and a save for a no-longer-current schema can still arrive after
     *  a `replace()`, so pruning on dataset swap could reopen the resurrection
     *  window. Growth is bounded by the number of distinct schemas the panel
     *  ever forgets (one small number per schema) — negligible in practice —
     *  and the whole map is reclaimed when the panel is disposed. */
    private readonly lastForgetGen = new Map<string, number>();
    /** Active toolbar last shipped to the webview, captured so the late
     *  clear-and-forget can rebuild a `replace` without re-loading the
     *  store. */
    private lastToolbar: ToolbarState | undefined;
    /** Serializes sendInit/sendReplace so two restores never overlap (a
     *  reload mid-restore must not start a concurrent send that overwrites
     *  {@link restoreAbort}). */
    private sendChain: Promise<void> = Promise.resolve();
    /** FIFO queue for full-column scans (saved restore, sort/filter, and
     *  histogram). The Arrow IPC reader must not service two batch streams
     *  concurrently; preserving request order is preferable to letting a
     *  later transform observe a partially-aborted earlier one. Interactive
     *  sort/filter still post their pending status before entering the queue. */
    private transformChain: Promise<void> = Promise.resolve();
    /** FIFO chain serializing every sort/filter persisted-pref mutation (save
     *  AND clear). `onDidReceiveMessage` dispatches handlers without awaiting, so
     *  a `saveSort`/`saveFilter` and a restore-cancel's forget can be in flight
     *  at once; routing both through one chain makes the {@link lastForgetGen}
     *  epoch check atomic with the write (no stale save lands after a clear and
     *  resurrects a cancelled pref) and lets a forget enqueue its clear ahead of
     *  any fresh post-paint save (#552). Distinct from {@link transformChain}
     *  (column scans) — store writes must not wait on long column reads. */
    private prefStoreChain: Promise<void> = Promise.resolve();
    /** Abort controller for the active or queued interactive sort. A newer
     *  sort supersedes it; filters do not, because sort+filter compose. */
    private sortAbort: AbortController | null = null;
    /** Abort controller for the active or queued interactive filter. A newer
     *  filter supersedes it; sorts do not, because sort+filter compose. */
    private filterAbort: AbortController | null = null;
    /** Abort controllers for active or queued histogram scans. Histograms are
     *  on-demand full-column scans and are stale after reload/replace/close. */
    private histogramAborts = new Set<AbortController>();
    /** The data engine for {@link reader} (scan worker + reader thread +
     *  commit protocol). Created lazily in process when no factory set it. */
    private engineValue: DataEngine | undefined;
    private engineFactory: EngineFactory | undefined;
    /** Set while {@link installEngine} awaits the factory. Webview
     *  messages wait for it ({@link handle}), so nothing reaches the
     *  engine getter's in-process fallback during startup: a paint
     *  announced from that temporary engine names a transform generation
     *  the installed engine never committed, and every row request for it
     *  is dropped. */
    private engineStarting: Promise<void> | undefined;
    /** Whether the webview acks announcements with `adopted` (from its
     *  `webviewReady`). */
    private adoptsTransforms = false;
    /** Sort and filter contexts staged by restoreSort/restoreFilter for
     *  the single composed restore transform. */
    private restoreSortCtx: SortContext | undefined;
    private restoreFilterCtx: FilterContext | undefined;
    /** The computed restore transform, waiting for the paint's install. */
    private stagedTransform: ComputedTransform | undefined;
    /** The committed descriptor the host's mirrors were last set from. */
    private mirroredDesc: Descriptor | undefined;
    /** The reader whose dictionaries the current webview already has.
     *  Dictionaries go out once per webview and dataset; a repaint of the
     *  same data omits them. Reset when the webview reloads. */
    private dictionariesSentFor: ArrowSliceReader | undefined;
    /** Column profiles for the current engine's reader (summary band,
     *  sidebar); replaced with the engine. */
    private profileScheduler: ProfileScheduler | undefined;
    /** The `View()` call behind the current dataset. */
    private source: ViewSource = {};
    /** Set when the user confirms Refresh: the sort and filter to carry to
     *  the re-run's dataset if its schema hash matches, whatever the
     *  persistence settings say. Consumed by the next paint. */
    private refreshCarry: { hash: string; sort: SortState; filter: FilterState; at: number } | undefined;
    /** The running find, and the last find's matches (display positions
     *  in `findGeneration`'s order). */
    private findAbort: AbortController | null = null;
    private findMatches: { positions: Uint32Array; transformGeneration: number | undefined } | undefined;

    private constructor(
        panelName: string,
        webviewPanel: vscode.WebviewPanel,
        reader: ArrowSliceReader,
        filePath: string,
        private readonly store: LayoutStore,
        private readonly toolbarStore: ToolbarStateStore,
        private readonly sortStore: SortStateStore,
        private readonly filterStore: FilterStateStore,
        private readonly settings: Settings,
        private readonly disposeHook: () => void,
    ) {
        this.panelName = panelName;
        this.webviewPanel = webviewPanel;
        this.reader = reader;
        this.filePath = filePath;
        this.webviewPanel.onDidDispose(() => { void this.dispose(); });
        // Profiles run only while someone can see them.
        this.webviewPanel.onDidChangeViewState?.(e => {
            this.profileScheduler?.setActive(e.webviewPanel.visible);
        });
        // The webview encodes non-finite filter values (`Infinity` from a
        // typed bound or a Value Counts pick), which JSON would turn into
        // `null`; see `post` for the other direction. The webview is a trust
        // boundary: a message that fails the shape check is dropped, and a
        // handler failure is logged rather than left as an unhandled
        // rejection.
        this.webviewPanel.webview.onDidReceiveMessage((raw: unknown) => {
            const fail = (what: string, err: unknown) => {
                if (this.disposed) return;
                const why = err instanceof Error ? err.message : String(err);
                this.log(`data viewer ${this.panelName}: ${what} failed: ${why}`);
            };
            let m: unknown;
            try {
                m = decodeNonFinite(raw);
            } catch (err) {
                fail('decoding a webview message', err);
                return;
            }
            if (!isWebviewToExtension(m)) {
                this.log(`data viewer ${this.panelName}: ignored a malformed webview message`);
                return;
            }
            const msg: WebviewToExtension = m.type === 'setFilters'
                ? { ...m, entries: nullBoundsToNaN(m.entries) }
                : m.type === 'saveFilter'
                    ? { ...m, filter: { ...m.filter, entries: nullBoundsToNaN(m.filter.entries) } }
                    : m;
            this.handle(msg).catch((err: unknown) => fail(msg.type, err));
        });
    }

    /** Post to the webview. A message's `filter` (init, replace, rows,
     *  filterApplied, restorePending) can hold non-finite filter values,
     *  which go through sentinels; nothing else is copied. */
    private post(msg: ExtensionToWebview): Thenable<boolean> {
        const filter = (msg as { filter?: unknown }).filter;
        const encoded = filter === undefined ? filter : encodeNonFiniteIfAny(filter);
        return this.webviewPanel.webview.postMessage(encoded === filter ? msg : { ...msg, filter: encoded });
    }

    /** Host mirror of the committed sort's row order: the committed
     *  effective permutation while a sort is active, else `undefined`.
     *  Set from a committed descriptor ({@link applyCommitted}); the
     *  restore path stages through it before its install. */
    private get permutation(): Uint32Array | undefined { return this.permutationValue; }
    private set permutation(v: Uint32Array | undefined) { this.permutationValue = v; }

    /** Host mirror of the committed filter: the committed effective
     *  permutation (its length is the visible row count) while a filter is
     *  active, else `undefined`. */
    private get filteredIndices(): Uint32Array | undefined { return this.filteredIndicesValue; }
    private set filteredIndices(v: Uint32Array | undefined) { this.filteredIndicesValue = v; }

    static async create(
        panelName: string,
        reader: ArrowSliceReader,
        filePath: string,
        store: LayoutStore,
        toolbarStore: ToolbarStateStore,
        sortStore: SortStateStore,
        filterStore: FilterStateStore,
        settings: Settings,
        extensionUri: vscode.Uri,
        disposeHook: () => void,
        source: ViewSource = {},
    ): Promise<DataViewerPanel> {
        const webviewPanel = vscode.window.createWebviewPanel(
            'raven.dataViewer',
            panelName,
            vscode.ViewColumn.Active,
            {
                enableScripts: true,
                retainContextWhenHidden: true,
                localResourceRoots: [
                    vscode.Uri.joinPath(extensionUri, 'dist'),
                ],
            },
        );
        applyViewerTabIcon(webviewPanel, 'table');
        webviewPanel.webview.html = build_html(webviewPanel.webview, extensionUri);
        const panel = new DataViewerPanel(
            panelName, webviewPanel, reader, filePath,
            store, toolbarStore, sortStore, filterStore, settings, disposeHook,
        );
        panel.source = source;
        panel.engineFactory = workerEngineFactory(extensionUri, line => panel.log(line));
        await panel.installEngine(reader, filePath);
        panel.trace('create', { filePath, nrow: reader.nrow, columns: reader.schema.columns.length });
        return panel;
    }

    /** Whether the panel has been disposed (the tab closed). A panel
     *  closed while {@link create} was starting its engine is returned
     *  disposed; the manager must not register it. */
    get isDisposed(): boolean { return this.disposed; }

    /** Start the engine for `reader` and install it. Webview messages
     *  wait for this ({@link engineStarting}). If the tab closed or the
     *  reader changed meanwhile, the new engine is disposed instead of
     *  installed, so its threads never outlive the panel. */
    private async installEngine(reader: ArrowSliceReader, filePath: string): Promise<void> {
        const starting = (async () => {
            const engine = this.engineFactory
                ? await this.engineFactory(reader, filePath)
                : new LocalEngine(reader);
            if (this.disposed || reader !== this.reader) {
                await engine.dispose().catch(() => undefined);
                return;
            }
            this.setEngine(engine);
        })();
        this.engineStarting = starting;
        try {
            await starting;
        } finally {
            if (this.engineStarting === starting) this.engineStarting = undefined;
        }
    }

    /** The engine for the current reader. */
    private get engine(): DataEngine {
        if (!this.engineValue) this.setEngine(new LocalEngine(this.reader));
        return this.engineValue!;
    }

    private get coordinator(): TransformCoordinator {
        return this.engine.coordinator;
    }

    private setEngine(engine: DataEngine): void {
        this.engineValue = engine;
        engine.coordinator.adoptionRequired = this.adoptsTransforms === true;
        // Only the installed engine re-sends state: a superseded engine's
        // timeout (one being replaced, its successor still starting) would
        // paint from the getter's in-process fallback.
        engine.coordinator.onAdoptionTimeout = (gen) => {
            if (this.engineValue === engine) void this.onAdoptionLost(gen);
        };
        this.profileScheduler?.dispose();
        const ncol = this.reader.schema.columns.length;
        this.profileScheduler = new ProfileScheduler(
            (ci, signal) => {
                // panel.ts is the trust boundary: only profile real columns.
                if (ci >= ncol) return Promise.reject(new Error(`no column ${ci}`));
                return engine.profile(ci, signal);
            },
            updates => {
                if (this.disposed) return;
                const msg: ExtensionToWebview = {
                    type: 'profiles',
                    panelGeneration: this.generation,
                    updates: encodeNonFinite(updates),
                };
                void this.post(msg);
            },
            // Interrupted, not failed: a cancel or a worker restart (a
            // regex cancel or a deadline terminates the scan worker) is
            // retried under the scheduler's bounded policy.
            isInterruption,
        );
        if (this.webviewPanel.visible === false) this.profileScheduler.setActive(false);
    }

    /** An `adopted` ack never came: log it, then treat the webview as
     *  reloaded and re-send the current state, which installs and
     *  announces afresh. */
    private async onAdoptionLost(gen: number): Promise<void> {
        if (this.disposed) return;
        this.log(`data viewer ${this.panelName}: no adopted ack for transform ${gen} after 5 s; re-sending state`);
        this.generation += 1;
        const generation = this.generation;
        this.abortInteractiveTransforms();
        await this.enqueue(async () => {
            // A replace or reload since the timeout owns the next paint.
            if (this.disposed || generation !== this.generation) return;
            await this.postPaint(
                'replace', generation, this.currentSchemaHash(), this.lastToolbar ?? this.defaultToolbar(),
            );
        }).catch(() => undefined);
    }

    private log(line: string): void {
        if (!dataViewerTraceOutput) {
            dataViewerTraceOutput = vscode.window.createOutputChannel('Raven Data Viewer');
        }
        dataViewerTraceOutput.appendLine(line);
    }

    /** Replace the underlying reader. Old file is deleted; old generation
     *  is bumped so any in-flight reply is dropped.
     *
     *  Disposal can race with replace: the user may close the tab while a
     *  replace is in flight. If disposal happens before the swap, we own
     *  cleaning up the new reader/file (dispose() can't see them yet). If it
     *  happens after the swap, dispose() closes the new reader and unlinks
     *  the new path, but the old reader/file is still ours to clean up. */
    async replace(reader: ArrowSliceReader, filePath: string, source: ViewSource = {}): Promise<void> {
        if (this.disposed) {
            await reader.close().catch(() => undefined);
            try { await fs.unlink(filePath); } catch { /* ignore */ }
            return;
        }
        this.generation += 1;
        this.source = source;
        this.cancelFind();
        // Abort any in-flight restore from the previous dataset. The
        // generation bump above makes it bail *stale* (prefs intact); the
        // abort frees the serialized send chain so sendReplace below isn't
        // stuck behind the dropped read. But if the user had clicked Cancel
        // on that restore, honor it (forget the prev dataset's prefs) before
        // re-arming — abortAndClearRestore clears the flag, so capture it
        // (and the prev schema hash, while this.reader is still the old one)
        // first. Mirrors the webviewReady reload path.
        const restoreCancelled = this.restoreCancelRequested;
        // Hash the PREVIOUS dataset's schema now, while this.reader is still
        // the old one (the swap below makes currentSchemaHash() return the new
        // schema). Only needed when honoring a cancel, so skip it otherwise.
        const prevSchemaHash = restoreCancelled ? this.currentSchemaHash() : undefined;
        this.abortAndClearRestore();
        // Clear cached visible range so a stale range from the previous
        // dataset is never returned for the new one. The next lifecycle
        // event from the webview will repopulate it.
        this.lastVisibleRange = undefined;
        this.lastViewportRange = undefined;
        this.lastFocusCell = undefined;
        // Old permutation cannot be reused — sendReplace below will
        // attempt to restore a saved sort against the new reader.
        this.abortInteractiveTransforms();
        this.sort = EMPTY_SORT;
        this.permutation = undefined;
        this.sortGeneration += 1;
        // Old filtered indices cannot be reused — sendReplace below will
        // attempt to restore a saved filter against the new reader.
        this.filter = EMPTY_FILTER;
        this.filteredIndices = undefined;
        this.filterGeneration += 1;
        this.resetRollbackSnapshots();
        // Histograms are reader-scoped; the new reader is a different dataset.
        this.histogramCache.clear();
        const prevReader = this.reader;
        const prevPath = this.filePath;
        const prevEngine = this.engineValue;
        this.stagedTransform = undefined;
        this.mirroredDesc = undefined;
        this.reader = reader;
        this.filePath = filePath;
        // The new dataset gets its own threads; the old ones are released
        // (every pending adoption with them) before the new paint.
        this.engineValue = undefined;
        await this.installEngine(reader, filePath);
        await prevEngine?.dispose().catch(() => undefined);
        this.trace('replace', { filePath, nrow: reader.nrow, columns: reader.schema.columns.length });
        // Honor a cancel of the previous dataset's restore by forgetting its
        // prefs before sendReplace re-reads the store (so a same-schema reopen
        // does not silently re-apply what the user cancelled).
        // A store-write failure here must not skip the sendReplace / reader
        // cleanup below and strand the webview, so swallow it (worst case the
        // cancelled pref survives — same as the genuine-error "keep" path).
        if (restoreCancelled && prevSchemaHash !== undefined) {
            await this.forgetPersistedPrefsGuarded(prevSchemaHash).catch(() => undefined);
        }
        if (this.webviewReady && !this.disposed) await this.sendReplace();
        await prevReader.close().catch(() => undefined);
        try { await fs.unlink(prevPath); } catch { /* ignore */ }
    }

    reveal(): void { this.webviewPanel.reveal(); }

    /** The refresh carry for `hash`, consumed; a carry for another schema
     *  or past its lifetime is dropped. */
    private takeRefreshCarry(hash: string): { sort: SortState; filter: FilterState } | undefined {
        const c = this.refreshCarry;
        this.refreshCarry = undefined;
        if (!c || c.hash !== hash || Date.now() - c.at > REFRESH_CARRY_MS) return undefined;
        return { sort: c.sort, filter: c.filter };
    }

    /** Stop a running find and forget the last matches. */
    private cancelFind(): void {
        this.findAbort?.abort();
        this.findAbort = null;
        this.findMatches = undefined;
    }

    /** The match to select: the first at or after `from` (`direction` 0),
     *  or the next after / previous before it, wrapping. */
    private pickMatch(positions: Uint32Array, from: number, direction: 0 | 1 | -1): number {
        const n = positions.length;
        if (n === 0) return -1;
        // First index with positions[i] >= target.
        const lowerBound = (target: number): number => {
            let lo = 0, hi = n;
            while (lo < hi) {
                const mid = (lo + hi) >>> 1;
                if (positions[mid] < target) lo = mid + 1; else hi = mid;
            }
            return lo;
        };
        if (direction === -1) {
            const i = lowerBound(from) - 1;
            return i >= 0 ? i : n - 1;
        }
        const i = lowerBound(direction === 1 ? from + 1 : Math.max(0, from));
        return i < n ? i : 0;
    }

    private async handleFind(m: Extract<WebviewToExtension, { type: 'find' }>, gen: number): Promise<void> {
        this.cancelFind();
        if (m.query === '') return;
        const abort = new AbortController();
        this.findAbort = abort;
        const reader = this.reader;
        const perm = this.coordinator.permFor(m.transformGeneration);
        const reply = (r: Omit<Extract<ExtensionToWebview, { type: 'findResult' }>, 'type' | 'panelGeneration' | 'requestId'>) =>
            this.post({
                type: 'findResult', panelGeneration: gen, requestId: m.requestId, ...r,
            } satisfies ExtensionToWebview);
        if (perm === null) {
            await reply({ count: 0, position: -1, index: -1, error: 'The view changed; search again.' });
            return;
        }
        let positions: Uint32Array;
        try {
            positions = await this.engine.find({
                query: m.query,
                columns: m.columns.filter(c => Number.isInteger(c) && c >= 0 && c < reader.schema.columns.length),
                labelsOn: m.labelsOn,
                formatOn: m.formatOn,
                digits: m.digits,
            }, perm, abort.signal);
        } catch (err) {
            if (isAbortError(err) || abort.signal.aborted) return;
            if (gen !== this.generation || reader !== this.reader) return;
            await reply({ count: 0, position: -1, index: -1, error: err instanceof Error ? err.message : String(err) });
            return;
        }
        if (abort.signal.aborted || gen !== this.generation || reader !== this.reader) return;
        this.findAbort = null;
        this.findMatches = { positions, transformGeneration: m.transformGeneration };
        const index = this.pickMatch(positions, m.from, 0);
        await reply({
            count: positions.length,
            position: index >= 0 ? positions[index] : -1,
            index,
            transformGeneration: m.transformGeneration,
        });
    }

    private async handleFindStep(m: Extract<WebviewToExtension, { type: 'findStep' }>, gen: number): Promise<void> {
        const found = this.findMatches;
        if (!found) return;
        const index = this.pickMatch(found.positions, m.from, m.direction);
        await this.post({
            type: 'findResult',
            panelGeneration: gen,
            requestId: m.requestId,
            count: found.positions.length,
            position: index >= 0 ? found.positions[index] : -1,
            index,
            transformGeneration: found.transformGeneration,
        } satisfies ExtensionToWebview);
    }

    /** Display row of R row `rowNumber` under the generation on screen. */
    private async handleGoToRow(m: Extract<WebviewToExtension, { type: 'goToRow' }>, gen: number): Promise<void> {
        const nrow = this.reader.nrow;
        const target = m.rowNumber - 1;
        let position = -1;
        if (Number.isInteger(target) && target >= 0 && target < nrow) {
            const perm = this.coordinator.permFor(m.transformGeneration);
            if (perm === undefined) position = target;
            else if (perm !== null) position = perm.indexOf(target);
        }
        await this.post({
            type: 'rowPosition', panelGeneration: gen, requestId: m.requestId, rowNumber: m.rowNumber, position,
            ...(m.transformGeneration !== undefined ? { transformGeneration: m.transformGeneration } : {}),
        } satisfies ExtensionToWebview);
    }

    /** NaN-free columns, from profiles already computed. */
    private knownNoNaN(columnIndex: number): boolean {
        const p = this.profileScheduler?.resultFor(columnIndex);
        return p?.state === 'ready' && p.profile.nan === 0;
    }

    private async handleCopyAsCode(m: Extract<WebviewToExtension, { type: 'copyAsCode' }>, gen: number): Promise<void> {
        const result = generateRCode({
            expression: this.source.expression ?? '',
            sourceKind: this.source.sourceKind,
            columns: this.reader.schema.columns,
            sort: this.sort,
            filter: this.filter,
            hiddenColumns: m.hiddenColumns,
            locale: this.settings.uiLocale ?? 'en',
            noNaN: c => this.knownNoNaN(c),
        }, m.flavor);
        let ok = false;
        let error: string | undefined;
        if ('code' in result) {
            try {
                await vscode.env.clipboard.writeText(result.code);
                ok = true;
            } catch (err) {
                error = err instanceof Error ? err.message : String(err);
            }
        } else {
            error = result.error;
        }
        if (gen !== this.generation) return;
        const flavor = m.flavor === 'base' ? 'base R' : m.flavor;
        await this.post({
            type: 'notice',
            panelGeneration: gen,
            ok,
            message: ok ? `Copied as R code (${flavor})` : (error ?? 'Copy failed'),
        } satisfies ExtensionToWebview);
    }

    /** The `View()` call Refresh re-runs: the expression, with the panel
     *  title unless an untitled `View()` would name the panel the same, so
     *  the re-run lands in this panel. R cuts an untitled name past 256
     *  bytes but takes a title as is, so a long expression always passes
     *  the title (an untitled view's cut name, or a title equal to the
     *  whole expression). */
    refreshCall(): string | undefined {
        const expr = this.source.expression;
        if (!expr) return undefined;
        const untitled = expr === this.panelName && Buffer.byteLength(expr, 'utf8') <= 256;
        return untitled ? `View(${expr})` : `View(${expr}, title = ${rString(this.panelName)})`;
    }

    /** Show the `View()` call and ask before re-running it in the R
     *  console: the expression is evaluated again and can have side
     *  effects. On confirm, the current sort and filter carry over when
     *  the schema still matches (widths, pins and toolbar persist per
     *  schema anyway). */
    private async handleRefresh(gen: number): Promise<void> {
        const call = this.refreshCall();
        if (!call) {
            void vscode.window.showInformationMessage(
                'Raven data viewer: this view has no View() expression to re-run; call View() again from the console.',
            );
            return;
        }
        if (!this.originTerminal()) {
            this.reportOriginEnded();
            return;
        }
        if (refuse_in_restricted_mode(R_CONSOLE_FEATURE)) return;
        const choice = await vscode.window.showWarningMessage(
            `Re-run ${call.length > 120 ? `${call.slice(0, 117)}…` : call} in the R console?`,
            {
                modal: true,
                detail: `${call}\n\nThe expression is evaluated again, so anything it does (reading files, `
                    + 'changing variables) happens again. Sort, filter, widths and pins are kept when the columns are unchanged.',
            },
            'Re-run',
        );
        if (choice !== 'Re-run' || this.disposed || gen !== this.generation) return;
        // Re-run only in the session that made this view: elsewhere the
        // expression may not exist or may mean something else.
        const terminal = this.originTerminal();
        if (!terminal) {
            this.reportOriginEnded();
            return;
        }
        this.refreshCarry = {
            hash: this.currentSchemaHash(),
            sort: cloneSortState(this.sort),
            filter: cloneFilterState(this.filter),
            at: Date.now(),
        };
        send_code(terminal, call, get_send_options());
    }

    /** The live terminal running the R session that called `View()`. */
    private originTerminal(): vscode.Terminal | undefined {
        const session = this.source.sessionId;
        return session ? terminal_for_session(session) : undefined;
    }

    private reportOriginEnded(): void {
        void vscode.window.showInformationMessage(
            'Raven data viewer: the R session that opened this view has ended. Run View() again.',
        );
    }

    private defaultToolbar(): ToolbarState {
        return {
            labelsOn: true,
            formatOn: true,
            digits: this.settings.defaultDigits,
        };
    }

    /** The committed descriptor, when the host's mirrors match it (so a
     *  snapshot can name a real committed generation). */
    private committedDescForMirrors(): Descriptor | undefined {
        const d = this.engineValue?.coordinator.committed;
        if (!d || d !== this.mirroredDesc) return undefined;
        return specKey(d.spec.sort, d.spec.filter) === specKey(this.sort, this.filter) ? d : undefined;
    }

    private currentSortSnapshot(): SortSnapshot {
        return { sort: cloneSortState(this.sort), desc: this.committedDescForMirrors() };
    }

    private rollbackSortSnapshot(baseRequestId: number | undefined): SortSnapshot {
        if (baseRequestId !== undefined) {
            const snapshot = this.sortSnapshots.get(baseRequestId);
            if (snapshot) return { sort: cloneSortState(snapshot.sort), desc: snapshot.desc };
        }
        return this.currentSortSnapshot();
    }

    /** Record (or replace) a snapshot, holding a registry reference on its
     *  descriptor's buffer, and drop every other non-baseline snapshot. */
    private recordSnapshot<T extends { desc?: Descriptor }>(
        map: Map<number, T>,
        requestId: number,
        snapshot: T,
        keepBaseRequestId?: number,
    ): void {
        const registry = this.engineValue?.coordinator.registry;
        registry?.retain(snapshot.desc?.perm);
        const prev = map.get(requestId);
        map.set(requestId, snapshot);
        if (prev) registry?.release(prev.desc?.perm);
        for (const [key, snap] of [...map]) {
            if (key !== 0 && key !== requestId && key !== keepBaseRequestId) {
                map.delete(key);
                registry?.release(snap.desc?.perm);
            }
        }
    }

    private recordSortSnapshot(
        requestId: number,
        snapshot: SortSnapshot = this.currentSortSnapshot(),
        keepBaseRequestId?: number,
    ): void {
        this.recordSnapshot(this.sortSnapshots, requestId,
            { sort: cloneSortState(snapshot.sort), desc: snapshot.desc }, keepBaseRequestId);
    }

    private currentFilterSnapshot(): FilterSnapshot {
        return { filter: cloneFilterState(this.filter), desc: this.committedDescForMirrors() };
    }

    private rollbackFilterSnapshot(baseRequestId: number | undefined): FilterSnapshot {
        if (baseRequestId !== undefined) {
            const snapshot = this.filterSnapshots.get(baseRequestId);
            if (snapshot) return { filter: cloneFilterState(snapshot.filter), desc: snapshot.desc };
        }
        return this.currentFilterSnapshot();
    }

    private recordFilterSnapshot(
        requestId: number,
        snapshot: FilterSnapshot = this.currentFilterSnapshot(),
        keepBaseRequestId?: number,
    ): void {
        this.recordSnapshot(this.filterSnapshots, requestId,
            { filter: cloneFilterState(snapshot.filter), desc: snapshot.desc }, keepBaseRequestId);
    }

    private resetRollbackSnapshots(): void {
        const registry = this.engineValue?.coordinator.registry;
        for (const snap of this.sortSnapshots?.values() ?? []) registry?.release(snap.desc?.perm);
        for (const snap of this.filterSnapshots?.values() ?? []) registry?.release(snap.desc?.perm);
        this.sortSnapshots = new Map();
        this.filterSnapshots = new Map();
        this.recordSortSnapshot(0);
        this.recordFilterSnapshot(0);
    }

    /** Append `fn` to a FIFO promise chain: it runs after the prior op
     *  regardless of that op's outcome (a rejection on the consumed side is
     *  swallowed), and the chain tail is replaced with a rejection-isolated
     *  follow-on so this op's failure cannot stall later callers. `read`/`write`
     *  access the specific chain field. Shared by {@link enqueue},
     *  {@link enqueueTransform}, and {@link enqueuePrefMutation}. */
    private enqueueSerial<T>(
        read: () => Promise<void>,
        write: (tail: Promise<void>) => void,
        fn: () => Promise<T>,
    ): Promise<T> {
        const next = read().catch(() => {}).then(fn);
        write(next.then(() => {}, () => {}));
        return next;
    }

    // sendInit / sendReplace are serialized through `sendChain` so two
    // restores never overlap. The chain wraps only these public entry
    // points; internal delegation (an uninitialized replace) calls the
    // *impl* directly so it never awaits a job queued behind itself.
    private enqueue<T>(fn: () => Promise<T>): Promise<T> {
        return this.enqueueSerial(
            () => this.sendChain, (tail) => { this.sendChain = tail; },
            // A paint queued before a replace may reach the head while the
            // new engine starts; it must not install on the getter's
            // in-process fallback ({@link engineStarting}).
            async () => {
                if (this.engineStarting) await this.engineStarting.catch(() => undefined);
                return fn();
            },
        );
    }

    private enqueueTransform<T>(fn: () => Promise<T>): Promise<T> {
        return this.enqueueSerial(
            () => this.transformChain, (tail) => { this.transformChain = tail; }, fn,
        );
    }

    private sendInit(): Promise<boolean> {
        return this.enqueue(() => this.sendInitImpl());
    }

    private sendReplace(): Promise<void> {
        return this.enqueue(() => this.sendReplaceImpl());
    }

    private sendInitImpl(): Promise<boolean> {
        return this.paintWithRestore('init');
    }

    private async sendReplaceImpl(): Promise<void> {
        if (!this.webviewInitialized) {
            await this.sendInitImpl();
            return;
        }
        await this.paintWithRestore('replace');
    }

    /**
     * Load persisted state, (re)apply any saved sort/filter against the
     * current reader, and post the paint-enabling `init`/`replace`. When
     * a saved pref applies, a cancellable restore is begun first: a
     * `restorePending` precedes the (potentially long) column reads so the
     * webview can explain the wait and offer Cancel (#519).
     *
     * On Cancel the restore is abandoned, the in-memory sort/filter reset,
     * the persisted prefs forgotten, and the grid shown in natural order.
     * A genuine (non-abort) read failure instead keeps the prefs and warns.
     */
    private async paintWithRestore(kind: 'init' | 'replace'): Promise<boolean> {
        const generation = this.generation;
        const reader = this.reader;
        const columns = reader.schema.columns;
        const layoutHash = schemaHash(columns);
        const [layout, toolbar, savedSort, savedFilter] = await Promise.all([
            this.store.load(this.panelName, layoutHash),
            this.toolbarStore.load(this.panelName, layoutHash),
            this.settings.persistSort
                ? this.sortStore.load(this.panelName, layoutHash)
                : Promise.resolve(undefined),
            this.settings.persistFilters
                ? this.filterStore.load(this.panelName, layoutHash)
                : Promise.resolve(undefined),
        ]);
        if (generation !== this.generation || reader !== this.reader) return false;
        this.columns = columns;
        this.layout = layout ?? { columnWidths: {}, hiddenColumns: [] };
        this.dictionaries = this.collectDictionaries();
        const activeToolbar = toolbar ?? this.defaultToolbar();
        this.lastToolbar = activeToolbar;

        // If a late clear-and-forget is durably forgetting this schema's
        // prefs, the load above may have raced ahead of the store clears and
        // returned the cancelled prefs. Drop them so this paint shows natural
        // order instead of re-restoring what the user just cancelled; the
        // in-flight forget completes the durable clear.
        const forgetting = this.pendingForgetHashes.has(layoutHash);
        // A confirmed Refresh keeps the sort and filter shown before it
        // when the re-run has the same schema, even with persistence off.
        const carry = this.takeRefreshCarry(layoutHash);
        const sortToRestore = forgetting ? undefined
            : carry ? (carry.sort.keys.length > 0 ? carry.sort : undefined) : savedSort;
        const filterToRestore = forgetting ? undefined
            : carry ? (carry.filter.entries.length > 0 ? carry.filter : undefined) : savedFilter;

        // Begin a cancellable restore if saved prefs apply. `myAbort`
        // identifies this restore's controller; cancellation is read from
        // its own signal so a concurrent send reassigning this.restoreAbort
        // can't change what THIS call sees.
        const began = this.maybeBeginRestore(generation, sortToRestore, filterToRestore);
        const myAbort = began ? this.restoreAbort : null;
        const isCancelled = () => myAbort?.signal.aborted === true;
        try {
            // restoreSort/restoreFilter stage this.sort/filter (and their
            // contexts) as a side effect and return true only on a genuine
            // (non-abort) failure. The scan worker then computes both as ONE
            // composed transform, installed (prepare/commit) by postPaint.
            let sortFailed = await this.restoreSort(
                sortToRestore, activeToolbar, generation, reader, myAbort?.signal,
            );
            // A refresh/reload during the read supersedes this attempt; bail
            // *stale* (prefs intact) before the cancel path. A user Cancel
            // does NOT bump generation, so it falls through to forget below.
            if (generation !== this.generation || reader !== this.reader) return false;
            let filterFailed = false;
            if (!isCancelled()) {
                filterFailed = await this.restoreFilter(
                    filterToRestore, activeToolbar, generation, reader, myAbort?.signal,
                );
                if (generation !== this.generation || reader !== this.reader) return false;
            }
            if (!isCancelled()) {
                const computed = await this.computeRestoreTransform(generation, reader, myAbort?.signal);
                if (generation !== this.generation || reader !== this.reader) return false;
                sortFailed ||= computed.sortFailed;
                filterFailed ||= computed.filterFailed;
            }
            // Snapshot the cancel decision ONCE before the paint. The reads
            // are done; using a single snapshot for resetRestoredPrefs (below)
            // keeps the post/forget/filterApplied branches internally
            // consistent — re-reading the live isCancelled() across the
            // `await postPaint` could split-brain (e.g. suppress filterApplied
            // while leaving filteredIndices applied). A cancel that lands
            // *during* the paint is handled by the cancelledNow branch.
            const cancelledBeforePaint = isCancelled();
            if (cancelledBeforePaint) this.resetRestoredPrefs();

            await this.postPaint(kind, generation, layoutHash, activeToolbar);
            if (kind === 'init') this.webviewInitialized = true;

            // A lifecycle interruption (webview reload / replace()) during the
            // paint bumps generation and aborts our controller. That abort is
            // NOT a user Cancel, so bail *stale* here — before the cancel
            // branch below would misread the aborted signal as a Cancel and
            // wrongly forget the prefs. The interrupting path keeps the prefs
            // (or forgets them itself if the user had actually cancelled) and
            // the queued re-send re-restores. A genuine user Cancel never
            // bumps generation, so it falls through to the branches below.
            if (generation !== this.generation || reader !== this.reader) {
                return false;
            }

            // The paint-enabling init/replace is now posted, so the webview can
            // unblock and fire an interactive sort/filter before this restore's
            // `finally` clears `restoring`. From here on, handleSetSort/
            // handleSetFilters reconcile such a request with a rollback ack
            // rather than dropping it silently and stranding its pill (#550).
            this.restorePainted = true;

            if (cancelledBeforePaint) {
                // Persist the forget only after the paint, so a store-write
                // failure cannot strand the webview waiting on a message it
                // never receives. Guarded so a concurrent reload's re-read
                // cannot re-restore these prefs mid-clear.
                //
                // Unlike clearAndForgetNaturalOrder, this path forgets AFTER the
                // paint and does NOT bump `generation`, yet it needs no
                // enqueue-before-paint ordering: no save can race it. A
                // saveSort/saveFilter at this paint's `generation` requires the
                // webview to already hold that generation, which it only learns
                // from THIS paint (it was on the prior generation before).
                // Pre-paint saves therefore carry an older generation and are
                // dropped by the epoch; and from this paint until the `finally`
                // clears `restoring`, an interactive sort/filter is rolled back
                // (handleSetSort/handleSetFilters, restoring branch), and the
                // webview never persists a rollback ack (App.tsx). So the forget
                // here only ever clears a store with no concurrent writer.
                await this.forgetPersistedPrefsGuarded(layoutHash);
                // Cancel durably honored; clear the intent so it cannot linger
                // into a later replace()/reload (which would forget again).
                this.restoreCancelRequested = false;
            } else if (isCancelled()) {
                // The user cancelled during the paint (after the reads, before
                // the finally). The chips were already posted; honor the cancel
                // as a clear-and-forget so the grid ends in natural order.
                await this.clearAndForgetNaturalOrder(layoutHash);
            } else {
                // Normal completion. A restored filter changes the visible row
                // count; the webview learns the effective count from
                // filterApplied (metadata.nrow stays the full dataset size).
                if (this.filteredIndices) {
                    await this.post({
                        type: 'filterApplied',
                        panelGeneration: generation,
                        requestId: -1,
                        filter: this.filter,
                        nrowFiltered: this.filteredIndices.length,
                        fromPersistence: true,
                        transformGeneration: this.coordinator.committed.gen,
                    } satisfies ExtensionToWebview);
                    this.recordFilterSnapshot(-1, undefined, 0);
                    // The filterApplied post is the second (and last)
                    // post-decision await window. A cancel/lifecycle abort can
                    // land during it: a lifecycle abort bumped generation →
                    // bail stale (prefs intact); a user Cancel (no bump) →
                    // honor as clear-and-forget. Only one cancelRestore is ever
                    // sent, so this single recheck closes the window.
                    if (generation !== this.generation || reader !== this.reader) {
                        return false;
                    }
                    if (isCancelled()) {
                        await this.clearAndForgetNaturalOrder(layoutHash);
                        return true;
                    }
                }
                if (sortFailed || filterFailed) {
                    const what = sortFailed && filterFailed
                        ? 'sort and filter'
                        : sortFailed ? 'sort' : 'filter';
                    vscode.window.showWarningMessage(
                        `Could not reapply the saved ${what} for this dataset; `
                        + 'it was not applied.',
                    );
                }
            }
            return true;
        } finally {
            // Only the call that began this restore clears its state, and
            // only if a concurrent refresh hasn't swapped in a newer one.
            if (began && this.restoreAbort === myAbort) {
                this.restoring = false;
                this.restorePainted = false;
                this.restoreAbort = null;
            }
        }
    }

    /** Build and post the paint-enabling init/replace message from the
     *  current in-memory state (sort/filter are EMPTY after a cancel, so
     *  no chips render). */
    private async postPaint(
        kind: 'init' | 'replace',
        generation: number,
        layoutHash: string,
        activeToolbar: ToolbarState,
    ): Promise<void> {
        // Every paint installs the transform for the state it paints (the
        // identity included) and posts only after `committed`. Only panel or
        // reader supersession skips the paint; the superseding send installs
        // its own.
        if (!await this.installForPaint(generation)) return;
        const common = {
            panelGeneration: generation,
            nrow: this.reader.nrow,
            columns: this.columns,
            layout: this.layout,
            toolbar: activeToolbar,
            ...(this.dictionariesSentFor !== this.reader ? { dictionaries: this.dictionaries } : {}),
            schemaHash: layoutHash,
            sort: this.sort,
            filter: this.filter,
            transformGeneration: this.coordinator.committed.gen,
        };
        const msg: ExtensionToWebview = kind === 'init'
            ? { type: 'init', ...common, settings: this.settings }
            : { type: 'replace', ...common };
        this.trace(`post-${kind}`, {
            generation,
            nrow: this.reader.nrow,
            columns: this.columns.length,
            schemaHash: layoutHash,
            loadedLayoutHidden: this.layout.hiddenColumns,
            loadedToolbar: activeToolbar,
        });
        // The webview drops its profiles on every init/replace and
        // re-sends its interest.
        this.profileScheduler?.resetClient();
        await this.post(msg);
        this.dictionariesSentFor = this.reader;
        this.recordSortSnapshot(0);
        this.recordFilterSnapshot(0);
        this.startNullCountScan(generation);
    }

    /**
     * Header missing bars: sum each record batch's `FieldNode.null_count`
     * (`reader.nullCounts`, headers only) after first paint, posting
     * progress at most every 100 ms and the exact counts when done. The
     * webview treats `done: false` counts as lower bounds. Results are
     * cached per reader, so a repaint of the same data posts at once; a
     * new paint or a disposed panel aborts the scan.
     */
    private startNullCountScan(generation: number): void {
        this.nullCountAbort?.abort();
        const reader = this.reader;
        const post = (counts: ArrayLike<number>, done: boolean): void => {
            if (generation !== this.generation || reader !== this.reader || this.disposed) return;
            const msg: ExtensionToWebview = {
                type: 'nullCounts',
                panelGeneration: generation,
                counts: Array.from(counts),
                done,
            };
            void this.post(msg);
        };
        if (this.nullCountCache?.reader === reader) {
            post(this.nullCountCache.counts, true);
            return;
        }
        const abort = new AbortController();
        this.nullCountAbort = abort;
        const engine = this.engine;
        let lastPost = Date.now();
        // A macrotask first, so the paint's own getRows is served before
        // the scan starts reading headers.
        setTimeout(() => {
            if (abort.signal.aborted) return;
            Promise.resolve().then(() => engine.nullCounts(abort.signal, counts => {
                const now = Date.now();
                if (now - lastPost < 100) return;
                lastPost = now;
                post(counts, false);
            })).then(counts => {
                if (abort.signal.aborted) return;
                this.nullCountCache = { reader, counts: Float64Array.from(counts) };
                post(counts, true);
            }).catch(err => {
                if (!isAbortError(err)) this.trace('null-count-scan-failed', { error: String(err) });
            });
        }, 0);
    }

    // -------------------------------------------------------
    // Saved-preference restore handshake (#519)
    // -------------------------------------------------------

    /** Whether `saved` references only columns that still exist. */
    private columnsInRange(indices: number[]): boolean {
        const max = this.columns.length - 1;
        return indices.every(i => i >= 0 && i <= max);
    }

    /**
     * If a saved sort and/or filter applies to the current dataset, arm a
     * cancellable restore (fresh AbortController, fresh restoreId) and post
     * `restorePending` before the column reads. Returns whether one began.
     *
     * Applicability mirrors the real restore guards: a sort is applicable
     * iff it has keys all in range (restoreSort drops it otherwise); a
     * filter iff it has an in-range, enabled entry (restoreFilter rejects
     * any out-of-range entry, and computeFilteredIndices only reads when an
     * enabled entry survives) — so the banner appears iff a heavy read will
     * actually run.
     */
    private maybeBeginRestore(
        generation: number,
        savedSort: SortState | undefined,
        savedFilter: FilterState | undefined,
    ): boolean {
        const hasSort = this.settings.persistSort
            && !!savedSort
            && savedSort.keys.length > 0
            && this.columnsInRange(savedSort.keys.map(k => k.columnIndex));
        const hasFilter = this.settings.persistFilters
            && !!savedFilter
            && savedFilter.entries.length > 0
            && this.columnsInRange(savedFilter.entries.map(e => e.columnIndex))
            && savedFilter.entries.some(e => e.enabled);
        if (!hasSort && !hasFilter) return false;

        this.restoreAbort = new AbortController();
        this.restoreId = ++this.restoreSeq;
        this.restoring = true;
        this.restorePainted = false;
        this.restoreCancelRequested = false;
        // Fire-and-forget so the (potentially long) column reads start at
        // once; ordering before init/replace is preserved by the transport's
        // FIFO queue. Catch so a post to an already-disposed webview cannot
        // surface as an unhandled rejection (every other restore post is
        // awaited inside paintWithRestore's try).
        void this.post({
            type: 'restorePending',
            panelGeneration: generation,
            restoreId: this.restoreId,
            sort: hasSort,
            filter: hasFilter,
        } satisfies ExtensionToWebview).then(undefined, () => undefined);
        return true;
    }

    /** Drop the restored sort/filter from memory and consume the handshake
     *  (synchronous). The caller persists the forget separately. */
    private resetRestoredPrefs(): void {
        this.restoreId = -1;
        // NB: deliberately does NOT clear restoreCancelRequested. That flag is
        // the user's "forget" intent and is consumed only by maybeBeginRestore
        // (a fresh restore) or abortAndClearRestore (a lifecycle path reads it
        // first). Clearing it here would let a lifecycle interruption that
        // races the paint lose a cancel the user already requested.
        this.sort = EMPTY_SORT;
        this.permutation = undefined;
        this.sortGeneration += 1;
        this.filter = EMPTY_FILTER;
        this.filteredIndices = undefined;
        this.filterGeneration += 1;
        this.discardStagedTransform();
        this.resetRollbackSnapshots();
    }

    /** Drop the computed-but-uninstalled restore transform (the scan
     *  worker aborts its candidate; the buffer is released). */
    private discardStagedTransform(): void {
        const staged = this.stagedTransform;
        this.stagedTransform = undefined;
        this.restoreSortCtx = undefined;
        this.restoreFilterCtx = undefined;
        if (staged) this.engineValue?.discard(staged);
    }

    /** Consume the restore handshake because the user superseded the
     *  restored prefs (a new sort/filter), so a later cancelRestore with
     *  the old id can no longer reach the clear-and-forget branch. */
    private consumeRestoreHandshake(): void {
        this.restoreId = -1;
    }

    /** Abort the in-flight restore's reads and clear the handshake. Used by
     *  the lifecycle-interruption paths (a webview reload and replace()):
     *  both bump generation first, which makes the aborted restore bail
     *  *stale* (prefs intact), while the abort lets the serialized chain
     *  advance at once instead of waiting on the dropped read. */
    private abortAndClearRestore(): void {
        this.restoreAbort?.abort();
        this.restoreAbort = null;
        this.restoring = false;
        this.restorePainted = false;
        this.restoreId = -1;
        this.restoreCancelRequested = false;
    }

    /** Abort active or queued interactive transforms when the webview
     *  reloads/replaces/closes. The next init/replace is authoritative for
     *  display state; stale interactive acks from the old webview must not
     *  race into the new one. */
    private abortInteractiveTransforms(): void {
        this.sortAbort?.abort();
        this.sortAbort = null;
        this.sortGeneration += 1;
        this.filterAbort?.abort();
        this.filterAbort = null;
        this.filterGeneration += 1;
        for (const abort of this.histogramAborts) abort.abort();
        this.histogramAborts.clear();
    }

    /** Schema hash of the live reader — used by the late clear-and-forget
     *  path, which runs outside the send methods (where `layoutHash` is a
     *  local). */
    private currentSchemaHash(): string {
        return schemaHash(this.reader.schema.columns);
    }

    /** Forget the persisted sort/filter for this dataset × schema.
     *
     *  The two clears are attempted independently via `allSettled`: a
     *  rejection from one store must not skip the other, or honoring a
     *  Cancel that had both a saved sort AND filter could durably forget
     *  only one of them, leaving the survivor to re-trigger a restore on
     *  the next reload despite the user having already declined it. Writes
     *  are best-effort — every caller already tolerates a forget that
     *  cannot be persisted (the UI paint is posted first, so a write
     *  failure never strands the webview). */
    private async forgetPersistedPrefs(hash: string): Promise<void> {
        // Record the forget epoch synchronously, BEFORE enqueuing the clear, so a
        // racing save's in-chain check (see enqueuePrefMutation) observes it and a
        // stale pre-forget save cannot resurrect the cancelled pref (#552). The
        // epoch is the panel's current (post-bump, where a bump applies)
        // generation; saves issued from the pre-forget view carry a strictly
        // older generation and are dropped, saves issued after the webview adopts
        // the post-forget paint carry this generation or newer and are kept.
        // `Math.max` keeps the entry a non-decreasing high-water mark: `generation`
        // only ever increases, so this equals `this.generation` today, but the max
        // makes the epoch independent of call order rather than assuming it.
        this.lastForgetGen.set(
            hash,
            Math.max(this.lastForgetGen.get(hash) ?? -1, this.generation),
        );
        await this.enqueuePrefMutation(async () => {
            const clears: Promise<void>[] = [];
            if (this.settings.persistSort) {
                clears.push(this.sortStore.clear(this.panelName, hash));
            }
            if (this.settings.persistFilters) {
                clears.push(this.filterStore.clear(this.panelName, hash));
            }
            await Promise.allSettled(clears);
        });
    }

    /** Append a sort/filter persisted-pref mutation (save or clear) to
     *  {@link prefStoreChain}, serializing it against every other such mutation
     *  so the {@link lastForgetGen} epoch check is atomic with the write (#552). */
    private enqueuePrefMutation(op: () => Promise<void>): Promise<void> {
        return this.enqueueSerial(
            () => this.prefStoreChain, (tail) => { this.prefStoreChain = tail; }, op,
        );
    }

    /** Whether a `saveSort`/`saveFilter` is a stale pre-forget write for its
     *  schema — its issuing `panelGeneration` predates the schema's recorded
     *  forget epoch ({@link lastForgetGen}). Such a save would resurrect a
     *  cancelled pref and is dropped; a save at or above the epoch is a fresh
     *  post-cancel pref and is kept (#552). Single source of truth for the
     *  comparison so the fast-path and in-chain re-checks cannot drift. */
    private isStalePreForgetSave(panelGeneration: number, schemaHash: string): boolean {
        return panelGeneration < (this.lastForgetGen.get(schemaHash) ?? -1);
    }

    /** Persist (or clear) a sort/filter pref through the serialized chain,
     *  dropping a stale pre-forget save. Shared by the `saveSort`/`saveFilter`
     *  handlers; `mutate` performs the store-specific write. The epoch is
     *  re-checked inside the chained op so the decision is atomic with the
     *  write — a forget recorded after the fast-path but before this op runs
     *  still drops it (#552). */
    private persistPrefMutation(
        schemaHash: string,
        panelGeneration: number,
        enabled: boolean,
        mutate: () => Promise<void>,
    ): Promise<void> {
        // Fast-path drop (the in-chain re-check below is authoritative).
        if (this.isStalePreForgetSave(panelGeneration, schemaHash)) return Promise.resolve();
        if (!schemaHash || !enabled) return Promise.resolve();
        return this.enqueuePrefMutation(async () => {
            if (this.isStalePreForgetSave(panelGeneration, schemaHash)) return;
            await mutate();
        });
    }

    /** {@link forgetPersistedPrefs} wrapped in the {@link pendingForgetHashes}
     *  guard so a `webviewReady`/`replace()` whose `sendInit`/`sendReplace`
     *  re-reads the store while this clear is still in flight cannot load and
     *  re-restore the prefs being forgotten. Used by the lifecycle cancel
     *  paths (replace, webviewReady, cancel-before-paint), which forget
     *  outside `clearAndForgetNaturalOrder` (that path manages the marker
     *  itself because its window also spans a natural-order paint). */
    private async forgetPersistedPrefsGuarded(hash: string): Promise<void> {
        this.pendingForgetHashes.add(hash);
        try {
            await this.forgetPersistedPrefs(hash);
        } finally {
            this.pendingForgetHashes.delete(hash);
        }
    }

    /** Post a natural-order `replace` from in-memory state at the given
     *  (already-bumped) generation, so the webview adopts the new
     *  generation and drops chips. Used by the late clear-and-forget. */
    private async postReplaceNaturalOrder(generation: number): Promise<void> {
        await this.postPaint(
            'replace',
            generation,
            this.currentSchemaHash(),
            this.lastToolbar ?? this.defaultToolbar(),
        );
    }

    /**
     * Handle a webview Cancel of the saved-preference restore. Ignores a
     * stale/consumed id. While the restore is in flight, aborts the column
     * reads (paintWithRestore's cancelled path forgets + posts natural
     * order). If the restore already completed (the cross-window race),
     * honors the click as an explicit clear-and-forget so it is never
     * silently dropped.
     */
    private async handleCancelRestore(
        msg: Extract<WebviewToExtension, { type: 'cancelRestore' }>,
    ): Promise<void> {
        if (msg.restoreId !== this.restoreId) return;
        if (this.restoring) {
            // Record the cancel intent so a webview reload that races the
            // abort (and bumps generation, making paintWithRestore bail
            // stale) still forgets the prefs rather than re-restoring them.
            this.restoreCancelRequested = true;
            this.restoreAbort?.abort();
            return;
        }
        // The restore already completed (the cross-window race): honor the
        // click as a clear-and-forget so it is never silently dropped.
        await this.clearAndForgetNaturalOrder(this.currentSchemaHash());
    }

    /**
     * Drop the restored sort/filter to natural order and forget the
     * persisted prefs. Bumps the generation and clears the row state
     * synchronously (BEFORE awaiting the store writes) so an in-flight
     * getRows reply under the old effective permutation is dropped by the
     * generation gate, then posts a natural-order `replace` so the webview
     * adopts the new generation and drops the chips. Shared by the
     * late-cancel path and the cancel-during-paint path.
     */
    private async clearAndForgetNaturalOrder(hash: string): Promise<void> {
        this.resetRestoredPrefs();
        this.generation += 1;
        // Mark the forget as in flight BEFORE the awaits: a webviewReady or
        // replace() landing between the natural-order post and the store
        // clears completing would otherwise re-read the still-saved prefs and
        // re-restore the cancelled sort/filter. paintWithRestore honors this.
        this.pendingForgetHashes.add(hash);
        // Enqueue the store clear onto prefStoreChain BEFORE posting the
        // natural-order paint: a fresh post-cancel save can only be issued once
        // the webview adopts that paint, so it is necessarily appended to the
        // chain AFTER this clear and FIFO preserves it (#552). forgetPersistedPrefs
        // does its synchronous work (record epoch + enqueue) before its first
        // await, so the clear is in the chain by the time this returns. The clear
        // is awaited in the `finally` (not here) so the paint is still posted
        // first — its failure can't strand the webview — while the clear is
        // always observed and the marker is held until it completes.
        const cleared = this.forgetPersistedPrefs(hash);
        try {
            await this.postReplaceNaturalOrder(this.generation);
        } finally {
            // Await the (best-effort) clear here, even if the paint rejected, for
            // two reasons: it holds the read-path marker until the clear actually
            // completes so a concurrent re-read can't observe the still-saved
            // prefs mid-clear, and it observes `cleared` so a paint rejection
            // can't leave it as an unhandled rejection. `forgetPersistedPrefs`
            // is allSettled internally, so this never throws; swallow defensively
            // so the paint's error (if any) still propagates.
            await cleared.catch(() => undefined);
            // Always release the marker, even if the natural-order post rejects
            // (e.g. a disposed webview): a stuck entry would suppress every
            // future restore for this schema. Deleting only this call's own
            // hash leaves a concurrent forget for a different schema intact.
            this.pendingForgetHashes.delete(hash);
            // The cancel is now durably honored; clear the intent so it cannot
            // linger and cause a later replace()/reload to forget again.
            this.restoreCancelRequested = false;
        }
    }

    /** Stage a persisted sort for the composed restore transform: sets
     *  `this.sort` (and its context) as a side effect, for
     *  {@link computeRestoreTransform} to compute in the scan worker and the
     *  paint to install. Always recomputed against the current reader —
     *  schema-hash equality is not evidence that two datasets share row
     *  values, so the only persisted truth is the list of sort keys. The
     *  sort is dropped (no failure) when:
     *    - persistSort is off,
     *    - no saved state exists,
     *    - the saved state had no keys (already empty), or
     *    - any key references a column that no longer exists.
     *  Returns true iff staging itself failed (never, today); a read
     *  failure is reported by computeRestoreTransform. */
    private async restoreSort(
        saved: SortState | undefined,
        toolbar: ToolbarState,
        _generation: number,
        _reader: ArrowSliceReader,
        _signal?: AbortSignal,
    ): Promise<boolean> {
        this.sort = EMPTY_SORT;
        this.permutation = undefined;
        this.restoreSortCtx = undefined;
        if (!saved || saved.keys.length === 0) return false;
        const maxColIndex = this.columns.length - 1;
        for (const k of saved.keys) {
            if (k.columnIndex < 0 || k.columnIndex > maxColIndex) return false;
        }
        this.sort = {
            keys: saved.keys,
            labelsOnWhenSorted: toolbar.labelsOn,
            ...(saved.stringOrder && saved.stringOrder !== 'natural'
                ? { stringOrder: saved.stringOrder } : {}),
        };
        this.restoreSortCtx = this.sortContext(toolbar);
        this.sortGeneration += 1;
        return false;
    }

    /** Stage a persisted filter for the composed restore transform (see
     *  {@link restoreSort}). The filter is dropped (no failure) when:
     *    - persistFilters is off,
     *    - no saved state exists,
     *    - the saved state had no entries (already empty), or
     *    - any entry references a column that no longer exists. */
    private async restoreFilter(
        saved: FilterState | undefined,
        toolbar: ToolbarState,
        _generation: number,
        _reader: ArrowSliceReader,
        _signal?: AbortSignal,
    ): Promise<boolean> {
        this.filter = EMPTY_FILTER;
        this.filteredIndices = undefined;
        this.restoreFilterCtx = undefined;
        if (!saved || saved.entries.length === 0) return false;
        const maxColIndex = this.columns.length - 1;
        for (const e of saved.entries) {
            if (e.columnIndex < 0 || e.columnIndex > maxColIndex) return false;
        }
        this.filter = { entries: saved.entries, labelsOnWhenFiltered: toolbar.labelsOn };
        this.restoreFilterCtx = { labelsOn: toolbar.labelsOn, formatOn: toolbar.formatOn, digits: toolbar.digits };
        this.filterGeneration += 1;
        return false;
    }

    /**
     * Compute the staged restore (sort and filter) as one transform in the
     * scan worker, so the paint installs it with one prepare. Each
     * component reports its own failure: a failed sort with a working
     * filter still composes the filter (and the reverse), and the failed
     * one is dropped from `this.sort`/`this.filter` so the paint shows
     * what was applied. A cancel leaves the staged state for the caller's
     * cancel snapshot to reset. Caller re-checks generation afterwards.
     */
    private async computeRestoreTransform(
        generation: number,
        reader: ArrowSliceReader,
        signal?: AbortSignal,
    ): Promise<{ sortFailed: boolean; filterFailed: boolean }> {
        const sortCtx = this.restoreSortCtx;
        const filterCtx = this.restoreFilterCtx;
        this.restoreSortCtx = undefined;
        this.restoreFilterCtx = undefined;
        if (!sortCtx && !filterCtx) return { sortFailed: false, filterFailed: false };
        const sort = this.sort;
        const filter = this.filter;
        try {
            const t = await this.enqueueTransform(async () => {
                if (generation !== this.generation || reader !== this.reader || signal?.aborted) {
                    return undefined;
                }
                return this.engine.compute({
                    sort,
                    sortCtx: sortCtx ?? this.sortContext(this.lastToolbar ?? this.defaultToolbar()),
                    filter,
                    filterCtx: filterCtx ?? { labelsOn: true, formatOn: true, digits: this.settings.defaultDigits },
                }, {
                    signal,
                    partial: true,
                    deadlineMs: TRANSFORM_DEADLINE_MS,
                    terminateOnCancel: hasRegex(filter),
                });
            });
            if (!t) return { sortFailed: false, filterFailed: false };
            if (generation !== this.generation || reader !== this.reader) {
                this.engine.discard(t);
                return { sortFailed: false, filterFailed: false };
            }
            if (t.sortError) this.sort = EMPTY_SORT;
            if (t.filterError) this.filter = EMPTY_FILTER;
            if (this.stagedTransform) this.engine.discard(this.stagedTransform);
            this.stagedTransform = t;
            return { sortFailed: !!t.sortError, filterFailed: !!t.filterError };
        } catch (err) {
            // A user Cancel leaves the staged prefs for the cancel snapshot.
            // A genuine failure (a worker crash) drops both, warns, and keeps
            // the saved prefs for next time.
            if (isAbortError(err)) return { sortFailed: false, filterFailed: false };
            const failedSort = sort.keys.length > 0;
            const failedFilter = filter.entries.length > 0;
            this.sort = EMPTY_SORT;
            this.filter = EMPTY_FILTER;
            return { sortFailed: failedSort, filterFailed: failedFilter };
        }
    }

    /** Sort context from a toolbar snapshot, with the UI locale. */
    private sortContext(toolbar: Pick<ToolbarState, 'labelsOn' | 'formatOn' | 'digits'>): SortContext {
        return {
            labelsOn: toolbar.labelsOn,
            formatOn: toolbar.formatOn,
            digits: toolbar.digits,
            locale: this.settings.uiLocale,
        };
    }

    /**
     * Install the transform for the state about to be painted: the staged
     * restore transform when it matches `this.sort`/`this.filter`, else a
     * descriptor of the host's state (the committed generation re-used,
     * or natural order). Preempts any install still waiting to commit.
     * Resolves false when the panel or reader was superseded first.
     */
    private async installForPaint(generation: number): Promise<boolean> {
        const reader = this.reader;
        const staged = this.stagedTransform;
        this.stagedTransform = undefined;
        let desc: Descriptor;
        let fromHost = false;
        if (staged && specKey(staged.spec.sort, staged.spec.filter) === specKey(this.sort, this.filter)) {
            desc = staged;
        } else {
            if (staged) this.engine.discard(staged);
            desc = this.descriptorFromHostState();
            fromHost = true;
        }
        const ok = await this.coordinator.install(desc, {
            preempt: true,
            shouldAbort: () => this.disposed || generation !== this.generation || reader !== this.reader,
        });
        if (!ok) return false;
        this.applyCommitted(desc, fromHost);
        return true;
    }

    /** A descriptor (with its own registry reference) for the host's
     *  current sort/filter state. */
    private descriptorFromHostState(): Descriptor {
        const coordinator = this.coordinator;
        const committed = coordinator.committed;
        const spec: TransformSpec = {
            ...committed.spec,
            sort: this.sort,
            filter: this.filter,
        };
        if (committed === this.mirroredDesc
            && specKey(committed.spec.sort, committed.spec.filter) === specKey(this.sort, this.filter)) {
            return coordinator.reuse({ ...committed, spec });
        }
        const nrow = this.reader.nrow;
        const composed = composeEffectivePermutation(this.permutation, this.filteredIndices, nrow);
        const perm = composed ? sharePerm(composed, this.engine.counter) : undefined;
        coordinator.registry.retain(perm);
        return {
            gen: coordinator.allocGeneration(),
            perm,
            nrowFiltered: perm ? perm.length : nrow,
            spec,
        };
    }

    /** Set the host's mirrors from a committed descriptor. A descriptor
     *  built from host state keeps the mirrors it was built from. */
    private applyCommitted(desc: Descriptor, fromHost = false): void {
        this.mirroredDesc = desc;
        this.sort = desc.spec.sort;
        this.filter = desc.spec.filter;
        // The scan worker now holds each sorted column's key, which gives
        // exact quartiles where the profile had sampled ones.
        for (const k of desc.spec.sort.keys) this.profileScheduler?.refresh(k.columnIndex);
        if (fromHost) return;
        this.permutation = desc.spec.sort.keys.length > 0 ? desc.perm : undefined;
        this.filteredIndices = desc.spec.filter.entries.some(e => e.enabled) ? desc.perm : undefined;
    }

    /** Rows visible under the committed transform. */
    private visibleRowCount(): number {
        return this.filteredIndices?.length ?? this.reader.nrow;
    }

    private collectDictionaries(): Record<number, string[]> {
        const out: Record<number, string[]> = {};
        this.columns.forEach((c, i) => {
            if (c.dictionaryShipped && c.dictionary) out[i] = c.dictionary;
        });
        return out;
    }

    private async handle(m: WebviewToExtension): Promise<void> {
        if (this.disposed) return;
        // Messages wait for an engine being installed (create or replace),
        // in arrival order: each awaits the same promise.
        if (this.engineStarting) {
            await this.engineStarting.catch(() => undefined);
            if (this.disposed) return;
        }
        try {
            await this.handleInner(m);
        } catch (err) {
            // Reader operations can reject with EBADF if dispose() closes the
            // FileHandle mid-await. Swallow those — the webview is gone.
            if (this.disposed) return;
            throw err;
        }
    }

    private async handleInner(m: WebviewToExtension): Promise<void> {
        if (m.type === 'webviewReady') {
            this.generation += 1;
            this.trace('webview-ready', { generation: this.generation });
            this.webviewReady = true;
            // A reloaded webview can't ack what the old one was adopting:
            // release every pending adoption before this reload's install.
            this.adoptsTransforms = m.adoptsTransforms === true;
            this.dictionariesSentFor = undefined;
            this.coordinator.adoptionRequired = this.adoptsTransforms;
            this.coordinator.releaseAdoptions();
            // A webview reload mid-restore is a lifecycle interruption, not
            // a user Cancel: bump generation so the abandoned restore bails
            // *stale* (prefs intact) rather than taking the cancel/forget
            // path, then abort it so the serialized chain advances at once.
            // The queued sendInit re-reads from the store and re-restores
            // (raven has no one-shot restored flags).
            if (this.restoring) {
                // If the user had clicked Cancel on this restore, honor it:
                // forget the prefs durably before re-arming, so the queued
                // re-send shows natural order instead of re-restoring. A pure
                // reload (no pending cancel) keeps the prefs.
                const cancelled = this.restoreCancelRequested;
                const hash = this.currentSchemaHash();
                this.abortAndClearRestore();
                // Swallow a store-write failure so it cannot skip the sendInit
                // below and strand the reloaded webview on a permanent
                // Loading… (worst case the cancelled pref survives the reload).
                if (cancelled) await this.forgetPersistedPrefsGuarded(hash).catch(() => undefined);
            }
            this.abortInteractiveTransforms();
            await this.sendInit();
            return;
        }
        if (m.type === 'cancelRestore') {
            await this.handleCancelRestore(m);
            return;
        }
        if (m.type === 'adopted') {
            // Accepted from an older panel generation too: the webview may
            // ack an announcement it processed just before a newer paint
            // reached it, and an install may be waiting on exactly that.
            // Transform generations are unique per process, so a stale ack
            // from a replaced dataset can't match.
            if (m.panelGeneration <= this.generation) this.coordinator.adopted(m.transformGeneration);
            return;
        }
        if (m.type === 'lifecycle') {
            this.trace(`webview-${m.event}`, {
                generation: m.panelGeneration,
                nrow: m.nrow,
                columns: m.columns,
                visibleRows: m.visibleRows,
                visibleRangeStart: m.visibleRangeStart,
                visibleRangeEnd: m.visibleRangeEnd,
                viewportRangeStart: m.viewportRangeStart,
                viewportRangeEnd: m.viewportRangeEnd,
                focusCell: m.focusCell,
                timestamp: m.timestamp,
            });
            // Cache the range only when both fields are finite numbers.
            // panel.ts is the trust boundary for messages from the webview;
            // narrow defensively so a malformed message can never store
            // {start: NaN, end: undefined as number} into lastVisibleRange.
            if (m.panelGeneration === this.generation
                && Number.isFinite(m.visibleRangeStart)
                && Number.isFinite(m.visibleRangeEnd)) {
                this.lastVisibleRange = {
                    start: m.visibleRangeStart,
                    end: m.visibleRangeEnd,
                };
            }
            if (m.panelGeneration === this.generation
                && Number.isFinite(m.viewportRangeStart)
                && Number.isFinite(m.viewportRangeEnd)) {
                this.lastViewportRange = {
                    start: m.viewportRangeStart,
                    end: m.viewportRangeEnd,
                };
            }
            if (m.panelGeneration === this.generation) {
                this.lastFocusCell = m.focusCell
                    && Number.isFinite(m.focusCell.row)
                    && Number.isFinite(m.focusCell.col)
                    ? { row: m.focusCell.row, col: m.focusCell.col }
                    : undefined;
            }
            return;
        }
        // Save messages are keyed by their carried schemaHash, not by the
        // panel's current generation. A debounced saveLayout/saveToolbar
        // can land after a replace bumped the generation; it's still valid
        // for the schemaHash it was tagged with at schedule time.
        if (m.type === 'saveLayout') {
            this.trace('save-layout', {
                schemaHash: m.schemaHash,
                hidden: m.layout.hiddenColumns,
                widths: Object.keys(m.layout.columnWidths).length,
            });
            if (m.schemaHash) {
                this.layout = m.layout;
                await this.store.save(this.panelName, m.schemaHash, m.layout);
            }
            return;
        }
        if (m.type === 'saveToolbar') {
            this.trace('save-toolbar', {
                schemaHash: m.schemaHash,
                toolbar: m.toolbar,
            });
            if (m.schemaHash) {
                await this.toolbarStore.save(this.panelName, m.schemaHash, m.toolbar);
            }
            return;
        }
        if (m.type === 'saveSort') {
            this.trace('save-sort', {
                schemaHash: m.schemaHash,
                keys: m.sort.keys,
            });
            // Persist through the serialized chain, dropping a stale pre-forget
            // save so an interactive saveSort issued before a restore-cancel
            // cannot interleave its store write after the forget's clear and
            // resurrect the cancelled pref (handle() is not serialized — #552).
            await this.persistPrefMutation(
                m.schemaHash, m.panelGeneration, this.settings.persistSort,
                () => m.sort.keys.length === 0
                    ? this.sortStore.clear(this.panelName, m.schemaHash)
                    : this.sortStore.save(this.panelName, m.schemaHash, m.sort),
            );
            return;
        }
        if (m.type === 'saveFilter') {
            await this.persistPrefMutation(
                m.schemaHash, m.panelGeneration, this.settings.persistFilters,
                () => m.filter.entries.length === 0
                    ? this.filterStore.clear(this.panelName, m.schemaHash)
                    : this.filterStore.save(this.panelName, m.schemaHash, m.filter),
            );
            return;
        }
        if (m.panelGeneration !== this.generation) {
            if (m.type === 'copy') await this.postStaleCopyDone(m);
            return;
        }
        // Capture generation BEFORE any await so a replace mid-fetch causes
        // us to drop the stale response rather than post under the new
        // generation.
        const gen = this.generation;
        switch (m.type) {
            case 'getRows': {
                const reader = this.reader;
                const engine = this.engine;
                this.trace('get-rows', {
                    generation: m.panelGeneration,
                    requestId: m.requestId,
                    viewportGeneration: m.viewportGeneration,
                    start: m.start,
                    end: m.end,
                    columns: m.columns.length,
                });
                let out;
                const columnRange = validColumnRange(m.columnRange, m.columns.length);
                try {
                    // The reader thread serves exactly the generation the
                    // webview is showing (N−1 or N during an adoption
                    // interval).
                    out = await engine.getRows({
                        start: m.start,
                        end: m.end,
                        columns: m.columns,
                        columnRange,
                        viewportGeneration: m.viewportGeneration,
                    }, m.transformGeneration);
                } catch (err) {
                    if (gen !== this.generation || reader !== this.reader || this.disposed) return;
                    if (isProtocolError(err)) {
                        this.log(`data viewer ${this.panelName}: ${(err as Error).message}; request dropped`);
                        return;
                    }
                    throw err;
                }
                if (gen !== this.generation || reader !== this.reader) return;
                const reply: ExtensionToWebview = {
                    type: 'rows',
                    panelGeneration: gen,
                    requestId: m.requestId,
                    viewportGeneration: m.viewportGeneration,
                    start: m.start,
                    end: m.end,
                    rows: out.rows,
                    stale: out.stale,
                    originalRowIndices: out.originalRowIndices,
                    columnRange,
                };
                this.trace('post-rows', {
                    generation: gen,
                    requestId: m.requestId,
                    start: m.start,
                    end: m.end,
                    rows: out.rows.length,
                    stale: out.stale,
                });
                await this.post(reply);
                return;
            }
            case 'getLabels': {
                const labels = await this.reader.getLabels(m.columnIndex, m.indices);
                if (gen !== this.generation) return;
                const reply: ExtensionToWebview = {
                    type: 'labels',
                    panelGeneration: gen,
                    requestId: m.requestId,
                    columnIndex: m.columnIndex,
                    labels,
                };
                await this.post(reply);
                return;
            }
            case 'setProfileInterest': {
                if (!Array.isArray(m.columns)) return;
                this.profileScheduler?.setInterest(m.columns.slice(0, 4096));
                return;
            }
            case 'getValueCounts': {
                const reader = this.reader;
                const ci = m.columnIndex;
                const reply = (body: { result?: ValueCounts; error?: string }) => {
                    if (this.disposed || gen !== this.generation || reader !== this.reader) return;
                    const msg: ExtensionToWebview = {
                        type: 'valueCounts', panelGeneration: gen, requestId: m.requestId, columnIndex: ci,
                        ...encodeNonFinite(body),
                    };
                    void this.post(msg);
                };
                if (!Number.isInteger(ci) || ci < 0 || ci >= reader.schema.columns.length) {
                    reply({ error: `no column ${ci}` });
                    return;
                }
                const abort = new AbortController();
                this.histogramAborts.add(abort);
                try {
                    const result = await this.engine.valueCounts(
                        ci, m.order === 'asc' ? 'asc' : 'desc', VALUE_COUNTS_LIMIT, abort.signal,
                    );
                    reply({ result });
                } catch (err) {
                    if (!abort.signal.aborted && !isAbortError(err)) {
                        reply({ error: err instanceof Error ? err.message : String(err) });
                    }
                } finally {
                    this.histogramAborts.delete(abort);
                }
                return;
            }
            case 'getHistogram': {
                const reader = this.reader;
                const ci = m.columnIndex;
                let bins = this.histogramCache.get(ci);
                if (!bins) {
                    // panel.ts is the trust boundary for webview messages.
                    // Only scan a valid, numeric column; an out-of-range or
                    // non-numeric index (a malformed/future caller — the UI
                    // gates on colKind) degrades to an empty histogram without
                    // launching a wasted full-column scan. A decode error must
                    // likewise still produce a reply — otherwise the webview's
                    // in-flight marker for this column never clears and the
                    // brush stays blank forever with no retry (unlike getRows,
                    // a missing histogram reply is unrecoverable). All degrade
                    // to "no brush". The whole-grid getRows path would also be
                    // failing if a batch genuinely can't decode. A decode
                    // failure on a fixed Arrow file is deterministic, so the
                    // empty result from a failed scannable column is cached
                    // below rather than re-scanning on every popover reopen.
                    const cols = reader.schema.columns;
                    const scannable = Number.isInteger(ci) && ci >= 0 && ci < cols.length
                        && isNumericArrowType(cols[ci].arrowType);
                    if (!scannable) {
                        bins = [];
                    } else {
                        const abort = new AbortController();
                        this.histogramAborts.add(abort);
                        bins = await this.enqueueTransform(async () => {
                            if (this.disposed
                                || gen !== this.generation
                                || reader !== this.reader
                                || abort.signal.aborted) {
                                this.histogramAborts.delete(abort);
                                return undefined;
                            }
                            const cached = this.histogramCache.get(ci);
                            if (cached) {
                                this.histogramAborts.delete(abort);
                                return cached;
                            }
                            let computed: HistogramBin[];
                            try {
                                computed = await this.engine.histogram(ci, abort.signal);
                            } catch (err) {
                                if (abort.signal.aborted || isAbortError(err)) {
                                    this.histogramAborts.delete(abort);
                                    return undefined;
                                }
                                computed = [];
                            }
                            // After the await: drop if the panel was disposed
                            // or the dataset was swapped (mirrors getRows) —
                            // no reply is owed, the new generation's webview
                            // already cleared its in-flight marker.
                            if (this.disposed
                                || gen !== this.generation
                                || reader !== this.reader
                                || abort.signal.aborted) {
                                this.histogramAborts.delete(abort);
                                return undefined;
                            }
                            const existing = this.histogramCache.get(ci);
                            if (existing) {
                                this.histogramAborts.delete(abort);
                                return existing;
                            }
                            this.histogramCache.set(ci, computed);
                            this.histogramAborts.delete(abort);
                            return computed;
                        });
                        if (bins === undefined) return;
                    }
                }
                const reply: ExtensionToWebview = {
                    type: 'histogram',
                    panelGeneration: gen,
                    requestId: m.requestId,
                    columnIndex: ci,
                    bins,
                };
                await this.post(reply);
                return;
            }
            case 'copy': {
                await this.handleCopy(m, gen);
                return;
            }
            case 'getCellDetail': {
                const reader = this.reader;
                let got;
                try {
                    got = await this.engine.getCellText(
                        m.row, m.columnIndex, CELL_DETAIL_LIMIT_BYTES, m.transformGeneration,
                    );
                } catch (err) {
                    if (gen !== this.generation || reader !== this.reader || this.disposed) return;
                    if (isProtocolError(err)) return;
                    throw err;
                }
                if (gen !== this.generation || reader !== this.reader) return;
                const reply: ExtensionToWebview = {
                    type: 'cellDetail',
                    panelGeneration: gen,
                    requestId: m.requestId,
                    text: got.text,
                    truncated: got.truncated,
                };
                await this.post(reply);
                return;
            }
            case 'copyText': {
                await vscode.env.clipboard.writeText(m.text);
                return;
            }
            case 'find': {
                await this.handleFind(m, gen);
                return;
            }
            case 'findStep': {
                await this.handleFindStep(m, gen);
                return;
            }
            case 'cancelFind': {
                this.cancelFind();
                return;
            }
            case 'goToRow': {
                await this.handleGoToRow(m, gen);
                return;
            }
            case 'copyAsCode': {
                await this.handleCopyAsCode(m, gen);
                return;
            }
            case 'refresh': {
                await this.handleRefresh(gen);
                return;
            }
            case 'openHelp': {
                await vscode.env.openExternal(vscode.Uri.parse(`${DATA_VIEWER_DOCS_URL}#${m.topic}`));
                return;
            }
            case 'setSort': {
                await this.handleSetSort(m, gen);
                return;
            }
            case 'setFilters': {
                await this.handleSetFilters(m, gen);
                return;
            }
        }
    }

    private async handleSetSort(
        m: Extract<WebviewToExtension, { type: 'setSort' }>,
        gen: number,
    ): Promise<void> {
        // Ignore interactive sort while a saved-preference restore is in
        // flight: a generation bump here would make the restore discard its
        // result without posting init/replace, stranding the panel. The
        // restore posts authoritative state momentarily.
        if (this.restoring) {
            // Once the restore has painted (init/replace posted) but before its
            // `finally` clears `restoring`, the webview can unblock and fire
            // this request. Dropping it silently strands the optimistic
            // "Sorting…" pill, so roll the webview back to the painted,
            // authoritative sort instead (rollback ⇒ not re-persisted). A
            // pre-paint request needs no ack — the imminent paint resets the
            // pill. See #550.
            if (this.restorePainted) {
                const ack: ExtensionToWebview = {
                    type: 'sortApplied',
                    panelGeneration: gen,
                    requestId: m.requestId,
                    sort: cloneSortState(this.sort),
                    fromPersistence: false,
                    rollback: true,
                };
                void this.post(ack)
                    .then(undefined, () => undefined);
            }
            return;
        }
        // The user is superseding the restored prefs, so the restore
        // handshake is over — a delayed cancelRestore with the old id must
        // not reach the clear-and-forget branch and wipe this.
        this.consumeRestoreHandshake();

        // A newer sort supersedes this one: it aborts it if `commit` hasn't
        // been sent. The committed transform stays the rollback baseline
        // until the new one is committed.
        this.sortGeneration += 1;
        const mySortGen = this.sortGeneration;
        this.sortAbort?.abort();
        const abort = new AbortController();
        this.sortAbort = abort;
        if (m.keys.length > 0) {
            await this.post({
                type: 'sortStatus',
                panelGeneration: gen,
                requestId: m.requestId,
                state: 'pending',
            } satisfies ExtensionToWebview);
        }
        await this.enqueueTransform(() => this.runSetSort(m, gen, mySortGen, abort));
    }

    /**
     * Compute the sort in the scan worker (composed with the committed
     * filter, sorting only its survivors), install it, then announce it.
     * Clearing the sort (empty keys) is the same transform: it installs
     * whatever remains (the filter-only permutation, or identity). The
     * idle status, the snapshot and the `sortApplied` come only after
     * `committed`.
     */
    private async runSetSort(
        m: Extract<WebviewToExtension, { type: 'setSort' }>,
        gen: number,
        mySortGen: number,
        abort: AbortController,
    ): Promise<void> {
        const reader = this.reader;
        const superseded = () => gen !== this.generation
            || reader !== this.reader
            || mySortGen !== this.sortGeneration
            || this.disposed
            || abort.signal.aborted;
        const done = () => { if (this.sortAbort === abort) this.sortAbort = null; };
        if (superseded()) { done(); return; }

        const pending = m.keys.length > 0;
        const next: SortState = m.keys.length === 0 ? EMPTY_SORT : {
            keys: m.keys,
            labelsOnWhenSorted: m.labelsOn,
            ...(m.stringOrder && m.stringOrder !== 'natural' ? { stringOrder: m.stringOrder } : {}),
        };
        const engine = this.engine;
        if (pending && engine.takeScanRestarted()) {
            void this.post({
                type: 'sortStatus', panelGeneration: gen, requestId: m.requestId,
                state: 'pending', rebuildingKeys: true,
            } satisfies ExtensionToWebview).then(undefined, () => undefined);
        }
        // Natural and Locale string sorts can take tens of seconds on a
        // million distinct values; past 3 s the pill offers C order.
        const slowTimer = pending && (next.stringOrder ?? 'natural') !== 'c'
            && m.keys.some(k => isStringKey(this.columns[k.columnIndex], m.labelsOn))
            ? setTimeout(() => {
                if (superseded()) return;
                void this.post({
                    type: 'sortStatus', panelGeneration: gen, requestId: m.requestId,
                    state: 'pending', slow: true,
                } satisfies ExtensionToWebview).then(undefined, () => undefined);
            }, SLOW_SORT_MS)
            : undefined;

        let t: ComputedTransform;
        try {
            t = await engine.compute({
                sort: next,
                sortCtx: this.sortContext(m),
            }, { signal: abort.signal, deadlineMs: TRANSFORM_DEADLINE_MS });
        } catch (err) {
            // Drop the failure entirely if a newer setSort or a panel
            // replace landed while the sort was in flight — publishing a
            // stale idle/error pair would either clear a "Sorting…" pill
            // that belongs to a newer request or surface an error that's no
            // longer relevant.
            if (superseded() || isAbortError(err)) { done(); return; }
            await this.rollbackSort(m, gen, reader, mySortGen, err);
            done();
            return;
        } finally {
            if (slowTimer) clearTimeout(slowTimer);
        }

        if (superseded()) { engine.discard(t); done(); return; }
        const committed = await this.coordinator.install(t, { shouldAbort: superseded });
        if (!committed) { done(); return; }
        // Committed: announce, unless the panel or reader itself was
        // superseded (the superseding send installs and paints its own).
        this.applyCommitted(t);
        done();
        if (gen !== this.generation || reader !== this.reader || this.disposed) return;
        if (pending) {
            await this.post({
                type: 'sortStatus', panelGeneration: gen, requestId: m.requestId, state: 'idle',
            } satisfies ExtensionToWebview);
        }
        this.recordSortSnapshot(m.requestId, undefined, m.rollbackBaseRequestId);
        void this.post({
            type: 'sortApplied',
            panelGeneration: gen,
            requestId: m.requestId,
            sort: t.spec.sort,
            fromPersistence: false,
            transformGeneration: t.gen,
        } satisfies ExtensionToWebview).then(undefined, () => undefined);
    }

    /** A sort failed: install the rollback target (the snapshot the webview
     *  accepted, composed with the committed filter) and send a rollback
     *  ack carrying the error. */
    private async rollbackSort(
        m: Extract<WebviewToExtension, { type: 'setSort' }>,
        gen: number,
        reader: ArrowSliceReader,
        mySortGen: number,
        err: unknown,
    ): Promise<void> {
        const stale = () => gen !== this.generation || reader !== this.reader
            || mySortGen !== this.sortGeneration || this.disposed;
        if (m.keys.length > 0) {
            await this.post({
                type: 'sortStatus', panelGeneration: gen, requestId: m.requestId, state: 'idle',
            } satisfies ExtensionToWebview);
        }
        if (stale()) return;
        const snapshot = this.rollbackSortSnapshot(m.rollbackBaseRequestId);
        const desc = await this.rollbackDescriptor(
            snapshot.desc, { sort: snapshot.sort },
            d => sameJson(d.spec.filter.entries, this.coordinator.committed.spec.filter.entries),
        );
        if (stale()) { if (desc) this.engine.discard(desc as ComputedTransform); return; }
        if (desc && await this.coordinator.install(desc, { shouldAbort: stale })) {
            this.applyCommitted(desc);
        }
        if (gen !== this.generation || reader !== this.reader || this.disposed) return;
        this.recordSortSnapshot(m.requestId, undefined, m.rollbackBaseRequestId);
        void this.post({
            type: 'sortApplied',
            panelGeneration: gen,
            requestId: m.requestId,
            sort: cloneSortState(this.sort),
            fromPersistence: false,
            rollback: true,
            error: err instanceof Error ? err.message : String(err),
            transformGeneration: this.coordinator.committed.gen,
        } satisfies ExtensionToWebview).then(undefined, () => undefined);
    }

    /**
     * The descriptor to install for a rollback: the snapshot's own buffer
     * when its other component still matches the committed state
     * (`reusable`), else the snapshot's component recomputed by the scan
     * worker against the committed state (from cached keys and masks).
     * Undefined if that recompute fails (the committed state then stands).
     */
    private async rollbackDescriptor(
        snapshotDesc: Descriptor | undefined,
        req: TransformRequest,
        reusable: (d: Descriptor) => boolean,
    ): Promise<Descriptor | undefined> {
        if (snapshotDesc && reusable(snapshotDesc)) {
            const committed = this.coordinator.committed;
            return this.coordinator.reuse({
                ...snapshotDesc,
                spec: {
                    ...snapshotDesc.spec,
                    ...(req.sort ? { filter: committed.spec.filter } : { sort: committed.spec.sort }),
                },
            });
        }
        try {
            return await this.engine.compute(req, { deadlineMs: TRANSFORM_DEADLINE_MS });
        } catch {
            return undefined;
        }
    }

    private async handleSetFilters(
        m: Extract<WebviewToExtension, { type: 'setFilters' }>,
        gen: number,
    ): Promise<void> {
        // Ignore interactive filter while a restore is in flight (see
        // handleSetSort), then consume the handshake when superseding. Once the
        // restore has painted, roll the webview back to the painted filter so a
        // request fired in the pre-`finally` window clears its "Filtering…"
        // pill rather than stranding it (rollback ⇒ not re-persisted; #550).
        if (this.restoring) {
            if (this.restorePainted) {
                const ack: ExtensionToWebview = {
                    type: 'filterApplied',
                    panelGeneration: gen,
                    requestId: m.requestId,
                    filter: cloneFilterState(this.filter),
                    nrowFiltered: this.visibleRowCount(),
                    fromPersistence: false,
                    rollback: true,
                };
                void this.post(ack)
                    .then(undefined, () => undefined);
            }
            return;
        }
        this.consumeRestoreHandshake();

        this.filterGeneration += 1;
        const myFilterGen = this.filterGeneration;
        this.filterAbort?.abort();
        const abort = new AbortController();
        this.filterAbort = abort;
        const next: FilterState = { entries: m.entries, labelsOnWhenFiltered: m.labelsOn };
        const clearing = m.entries.length === 0 || m.entries.every(e => !e.enabled);
        if (!clearing) {
            await this.post({
                type: 'filterStatus', panelGeneration: gen, requestId: m.requestId, state: 'pending',
            } satisfies ExtensionToWebview);
        }
        await this.enqueueTransform(() =>
            this.runSetFilters(m, gen, myFilterGen, abort, next, !clearing));
    }

    /**
     * Compute the filter in the scan worker (composed with the committed
     * sort, which re-sorts only the survivors from cached keys), install
     * it, then announce it. Clearing the filter is the same transform: it
     * installs the sort-only permutation over all rows, or identity.
     */
    private async runSetFilters(
        m: Extract<WebviewToExtension, { type: 'setFilters' }>,
        gen: number,
        myFilterGen: number,
        abort: AbortController,
        next: FilterState,
        pending: boolean,
    ): Promise<void> {
        const reader = this.reader;
        const superseded = () => gen !== this.generation
            || reader !== this.reader
            || myFilterGen !== this.filterGeneration
            || this.disposed
            || abort.signal.aborted;
        const done = () => { if (this.filterAbort === abort) this.filterAbort = null; };
        if (superseded()) { done(); return; }
        const engine = this.engine;

        let t: ComputedTransform;
        try {
            t = await engine.compute({
                filter: next,
                filterCtx: { labelsOn: m.labelsOn, formatOn: true, digits: this.settings.defaultDigits },
            }, {
                signal: abort.signal,
                deadlineMs: TRANSFORM_DEADLINE_MS,
                // A regex can't check a cancel flag mid-match.
                terminateOnCancel: hasRegex(next),
            });
        } catch (err) {
            if (superseded() || isAbortError(err)) { done(); return; }
            if (pending) {
                await this.post({
                    type: 'filterStatus', panelGeneration: gen, requestId: m.requestId, state: 'idle',
                } satisfies ExtensionToWebview);
            }
            const stale = () => gen !== this.generation || reader !== this.reader
                || myFilterGen !== this.filterGeneration || this.disposed;
            if (stale()) { done(); return; }
            const snapshot = this.rollbackFilterSnapshot(m.rollbackBaseRequestId);
            const desc = await this.rollbackDescriptor(
                snapshot.desc, { filter: snapshot.filter },
                d => sameJson(d.spec.sort, this.coordinator.committed.spec.sort),
            );
            if (stale()) { if (desc) engine.discard(desc as ComputedTransform); done(); return; }
            if (desc && await this.coordinator.install(desc, { shouldAbort: stale })) {
                this.applyCommitted(desc);
            }
            done();
            if (gen !== this.generation || reader !== this.reader || this.disposed) return;
            this.recordFilterSnapshot(m.requestId, undefined, m.rollbackBaseRequestId);
            void this.post({
                type: 'filterApplied',
                panelGeneration: gen,
                requestId: m.requestId,
                filter: cloneFilterState(this.filter),
                nrowFiltered: this.visibleRowCount(),
                fromPersistence: false,
                rollback: true,
                error: err instanceof Error ? err.message : String(err),
                transformGeneration: this.coordinator.committed.gen,
            } satisfies ExtensionToWebview).then(undefined, () => undefined);
            return;
        }

        if (superseded()) { engine.discard(t); done(); return; }
        const committed = await this.coordinator.install(t, { shouldAbort: superseded });
        if (!committed) { done(); return; }
        this.applyCommitted(t);
        done();
        if (gen !== this.generation || reader !== this.reader || this.disposed) return;
        if (pending) {
            await this.post({
                type: 'filterStatus', panelGeneration: gen, requestId: m.requestId, state: 'idle',
            } satisfies ExtensionToWebview);
        }
        this.recordFilterSnapshot(m.requestId, undefined, m.rollbackBaseRequestId);
        void this.post({
            type: 'filterApplied',
            panelGeneration: gen,
            requestId: m.requestId,
            filter: next,
            nrowFiltered: t.nrowFiltered,
            fromPersistence: false,
            transformGeneration: t.gen,
        } satisfies ExtensionToWebview).then(undefined, () => undefined);
    }

    private async postCopyDone(
        m: Extract<WebviewToExtension, { type: 'copy' }>,
        gen: number,
        ok: boolean,
        error?: string,
    ): Promise<void> {
        await this.post({
            type: 'copyDone',
            panelGeneration: gen,
            requestId: m.requestId,
            ok,
            error,
        } satisfies ExtensionToWebview);
    }

    private async postStaleCopyDone(
        m: Extract<WebviewToExtension, { type: 'copy' }>,
    ): Promise<void> {
        await this.postCopyDone(
            m, m.panelGeneration, false, 'Data changed before copy completed',
        );
    }

    private async handleCopy(
        m: Extract<WebviewToExtension, { type: 'copy' }>,
        gen: number,
    ): Promise<void> {
        const cells = (m.range.rowEnd - m.range.rowStart) * m.range.colIndices.length;
        if (cells > COPY_CELL_LIMIT) {
            await this.postCopyDone(m, gen, false, 'Selection exceeds copy limit');
            return;
        }
        let got;
        try {
            got = await this.engine.getRows({
                start: m.range.rowStart,
                end: m.range.rowEnd,
                columns: m.range.colIndices,
                viewportGeneration: Number.MAX_SAFE_INTEGER,
            }, m.transformGeneration);
        } catch (err) {
            // Never leave the webview's copy waiting.
            await this.postCopyDone(m, gen, false,
                isProtocolError(err) ? 'Data changed before copy completed' : String(err));
            return;
        }
        if (gen !== this.generation) {
            await this.postStaleCopyDone(m);
            return;
        }

        // Resolve labels for any non-shipped dictionary columns in the
        // selection so a Labels-on copy renders the level strings the
        // grid is showing rather than the raw numeric indices.
        const resolved: ResolvedLabels = {};
        if (m.labelsOn) {
            for (let ci = 0; ci < m.range.colIndices.length; ci++) {
                const colIdx = m.range.colIndices[ci];
                const col = this.columns[colIdx];
                if (!col || col.dictionaryShipped
                    || !col.arrowType.startsWith('Dictionary')) continue;
                const indices = new Set<number>();
                for (const row of got.rows) {
                    const cell = row[ci];
                    if (typeof cell === 'number') indices.add(cell);
                }
                if (indices.size === 0) continue;
                const labels = await this.reader.getLabels(colIdx, [...indices]);
                if (gen !== this.generation) {
                    await this.postStaleCopyDone(m);
                    return;
                }
                resolved[colIdx] = labels;
            }
        }

        let tsv = render_tsv(
            got.rows, m.range.colIndices, this.columns, this.dictionaries,
            m.labelsOn, m.formatOn, m.digits, resolved, m.includeHeader,
        );
        if (m.rowNumbers) {
            tsv = prependRowNumbers(tsv, m.range.rowStart, got.originalRowIndices, m.includeHeader);
        }
        try {
            await vscode.env.clipboard.writeText(tsv);
            await this.postCopyDone(m, gen, true);
        } catch (err) {
            await this.postCopyDone(
                m, gen, false, err instanceof Error ? err.message : String(err),
            );
        }
    }

    /** Latest visible-row range from the most recent lifecycle message,
     *  or undefined if none has arrived yet. Used by the test harness to
     *  verify scroll position. Returns a defensive copy so callers cannot
     *  mutate the internal state. */
    getVisibleRange(): { start: number; end: number } | undefined {
        return this.lastVisibleRange
            ? { ...this.lastVisibleRange }
            : undefined;
    }

    /** Latest on-screen row range from the most recent lifecycle message,
     *  excluding overscan rows. */
    getViewportRange(): { start: number; end: number } | undefined {
        return this.lastViewportRange
            ? { ...this.lastViewportRange }
            : undefined;
    }

    /** Latest selected focus cell from the most recent lifecycle message. */
    getFocusCell(): { row: number; col: number } | undefined {
        return this.lastFocusCell
            ? { ...this.lastFocusCell }
            : undefined;
    }

    /** Test-only: post a `testKey` message to the webview so it dispatches
     *  a synthetic KeyboardEvent on `window`. Awaiting the returned promise
     *  waits for the message to be queued, not for any reply; tests should
     *  poll `getVisibleRange()` to observe the result. */
    async pressKey(key: string): Promise<void> {
        if (this.disposed) return;
        const msg: ExtensionToWebview = {
            type: 'testKey',
            panelGeneration: this.generation,
            key,
        };
        await this.post(msg);
    }

    /** Test-only: post a `testScrollToFraction` message to the webview
     *  so it scrolls through the grid's imperative scroll API. fraction=0
     *  jumps to top, fraction=1 jumps to bottom. Non-finite inputs are
     *  rejected, and finite values are clamped to [0, 1] to keep test
     *  behavior deterministic. Awaiting waits for the message to be
     *  queued, not for any reply; tests should poll
     *  `getVisibleRange()` to observe the result. */
    async dragScrollbar(fraction: number): Promise<void> {
        if (this.disposed) return;
        if (!Number.isFinite(fraction)) {
            throw new RangeError('fraction must be a finite number');
        }
        const clampedFraction = Math.min(1, Math.max(0, fraction));
        const msg: ExtensionToWebview = {
            type: 'testScrollToFraction',
            panelGeneration: this.generation,
            fraction: clampedFraction,
        };
        await this.post(msg);
    }

    /** Column names in schema order — used by the test harness. */
    getColumnNames(): string[] {
        return this.columns.map(c => c.name);
    }

    private async dispose(): Promise<void> {
        if (this.disposed) return;
        this.disposed = true;
        this.nullCountAbort?.abort();
        this.profileScheduler?.dispose();
        this.abortInteractiveTransforms();
        this.abortAndClearRestore();
        this.trace('dispose', {});
        await this.engineValue?.dispose().catch(() => undefined);
        await this.reader.close().catch(() => undefined);
        try { await fs.unlink(this.filePath); } catch { /* ignore */ }
        this.disposeHook();
    }

    private trace(event: string, details: Record<string, unknown>): void {
        const traceLevel = vscode.workspace.getConfiguration('raven')
            .get<string>('trace.server', 'off');
        if (traceLevel === 'off') return;
        const payload = {
            traceId: this.traceId,
            panelName: this.panelName,
            event,
            ...details,
        };
        console.info('[Raven data viewer]', payload);
        if (!dataViewerTraceOutput) {
            dataViewerTraceOutput = vscode.window.createOutputChannel('Raven Data Viewer');
        }
        dataViewerTraceOutput.appendLine(JSON.stringify(payload));
    }
}

/** Build the data-viewer webview HTML. Inline (mirrors plot-viewer-panel.ts). */
function build_html(webview: vscode.Webview, extensionUri: vscode.Uri): string {
    const { csp, nonce } = build_csp(webview);
    const jsUri = webview.asWebviewUri(vscode.Uri.joinPath(
        extensionUri, 'dist', 'webviews', 'data-viewer', 'index.js'));
    const cssUri = webview.asWebviewUri(vscode.Uri.joinPath(
        extensionUri, 'dist', 'webviews', 'data-viewer', 'index.css'));
    return `<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta http-equiv="Content-Security-Policy" content="${csp}">
<link rel="stylesheet" href="${cssUri}">
<title>Data Viewer</title>
</head>
<body>
<div id="root"></div>
<script nonce="${nonce}" type="module" src="${jsUri}"></script>
</body>
</html>`;
}

function sameJson(a: unknown, b: unknown): boolean {
    // encodeNonFinite: JSON.stringify writes Inf, -Inf and NaN all as null.
    return JSON.stringify(encodeNonFinite(a)) === JSON.stringify(encodeNonFinite(b));
}

/** Whether sorting `column` goes through a string rank (so its order
 *  depends on Natural/Locale/C). */
function isStringKey(column: ColumnSchema | undefined, labelsOn: boolean): boolean {
    if (!column) return false;
    const t = column.arrowType;
    if (t.startsWith('Dictionary')) return labelsOn;
    if (labelsOn && column.valueLabels) return true;
    return t === 'Utf8' || t === 'LargeUtf8';
}

function isProtocolError(err: unknown): boolean {
    return typeof err === 'object' && err !== null && (err as { name?: unknown }).name === 'ProtocolError';
}

/** A webview-supplied `columnRange`, clamped to `[0, ncols]`, or
 *  undefined when absent or malformed (panel.ts is the trust boundary). */
function validColumnRange(
    r: { start: number; end: number } | undefined,
    ncols: number,
): { start: number; end: number } | undefined {
    if (!r || !Number.isInteger(r.start) || !Number.isInteger(r.end)) return undefined;
    const start = Math.min(Math.max(0, r.start), ncols);
    return { start, end: Math.min(Math.max(start, r.end), ncols) };
}
