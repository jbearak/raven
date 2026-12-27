import { SvelteMap } from 'svelte/reactivity';
import type { ActiveSessionInfo } from '../messages';

export type Phase = 'loading' | 'empty' | 'viewing' | 'disconnected';

/**
 * Single SVG bytes + the upid they were rendered against. Stored in the
 * webview's svgCache keyed by `${sessionId}:${plotId}:${width}:${height}`
 * — see `svg_cache_key`. The `upid` field distinguishes in-place updates
 * of the same plotId (e.g. `points()` after `plot()`); a cache entry
 * whose upid doesn't match the live session's upid is refetched, and until
 * then shown only as an outdated copy (see `pick_current_svg`).
 */
export type SvgEntry = {
    svgText: string;
    upid: number;
};

export type ViewerState = {
    phase: Phase;
    activeSession: ActiveSessionInfo | null;
    plotIds: string[];
    /** httpgd's upid when it sent `plotIds`; null before the first list. */
    plotIdsUpid: number | null;
    currentIndex: number;
    sessionEnded: boolean;
    /** Mirrors host globalState (`raven.plot.applyVSCodeTheme`); toggled by the
     *  toolbar button and broadcast via `state-update`. Default false. */
    themeApplied: boolean;
    /**
     * Cache of fetched (and sanitized) SVG documents, keyed by
     * `${sessionId}:${plotId}:${width}:${height}` (see `svg_cache_key`).
     * Replaces the prior `<img>`-driven implicit browser cache with
     * an explicit FIFO bound (`SVG_CACHE_CAP`) so memory doesn't grow
     * unboundedly over a long R session.
     *
     * Eviction is FIFO over insertion order, with a per-plot
     * additional rule: at most one entry per `(sessionId, plotId)`
     * prefix survives a new insert (older sizes for the same plot are
     * stale once the panel has re-fetched). This prevents a resize
     * gesture from blowing the cap and evicting other plots' history.
     */
    svgCache: SvelteMap<string, SvgEntry>;
};

export type ViewerAction =
    | { type: 'SET_ACTIVE_SESSION'; activeSession: ActiveSessionInfo | null; sessionEnded: boolean }
    | { type: 'SET_PLOT_IDS'; plotIds: string[]; upid?: number }
    | { type: 'GO_PREV' }
    | { type: 'GO_NEXT' }
    | { type: 'SESSION_ENDED' }
    | { type: 'SET_THEME_APPLIED'; themeApplied: boolean }
    | { type: 'SET_SVG_CACHE_ENTRY'; cacheKey: string; entry: SvgEntry };

export const SVG_CACHE_CAP = 50;

/**
 * Bound on the characters in the cache. A plot with a photo in it can have
 * tens of millions, so counting plots isn't enough.
 */
export const SVG_CACHE_MAX_CHARS = 64_000_000;

/**
 * Cache key shape — single source of truth so the fetch effect, the
 * reducer dispatch, and the selector all agree. Including width/height
 * means resize triggers a refetch (httpgd bakes those into the SVG at
 * render time, so the same plotId at a different size IS a different
 * image).
 */
export function svg_cache_key(
    sessionId: string,
    plotId: string,
    width: number,
    height: number,
): string {
    return `${sessionId}:${plotId}:${width}:${height}`;
}

/**
 * The size an httpgd SVG was drawn at, from its root element, or null.
 *
 * It isn't always the size asked for: while R is busy, httpgd 3 answers with
 * the plot at the size it was last drawn. Caching that under the requested
 * size would pass it off as the finished redraw, and it would never be
 * fetched again.
 */
export function svg_size(svgText: string): { width: number; height: number } | null {
    const m = /^\s*<svg\b[^>]*?\swidth="([\d.]+)"\s+height="([\d.]+)"/.exec(svgText.slice(0, 1024));
    if (!m) return null;
    const width = Math.round(Number(m[1]));
    const height = Math.round(Number(m[2]));
    return width > 0 && height > 0 ? { width, height } : null;
}

/**
 * How long to wait before asking for a plot again, after `attempts` fetches
 * in a row that didn't bring the version the panel needs. It never gives up
 * (a forwarded port can be gone for minutes), so the delay is capped, not the
 * number of attempts.
 */
export function refetch_delay_ms(attempts: number): number {
    return Math.min(30_000, 500 * 2 ** Math.min(attempts, 6));
}

export function initial_state(): ViewerState {
    return {
        phase: 'loading',
        activeSession: null,
        plotIds: [],
        plotIdsUpid: null,
        currentIndex: 0,
        sessionEnded: false,
        themeApplied: false,
        svgCache: new SvelteMap<string, SvgEntry>(),
    };
}

/** Drop the oldest entries over either bound. The newest always stays, whatever its size. */
function evict_oldest(cache: SvelteMap<string, SvgEntry>): SvelteMap<string, SvgEntry> {
    let chars = 0;
    for (const entry of cache.values()) chars += entry.svgText.length;
    // We re-create the iterator each pass (`cache.entries().next()`) rather
    // than hoisting one outside the loop. Map iteration with concurrent
    // `delete` is defined to skip deleted entries on the next `next()`,
    // but the per-pass form is clearer about intent and doesn't lean on
    // that subtlety. Do not refactor.
    while (cache.size > SVG_CACHE_CAP || (chars > SVG_CACHE_MAX_CHARS && cache.size > 1)) {
        const oldest = cache.entries().next().value;
        if (oldest === undefined) break;
        chars -= oldest[1].svgText.length;
        cache.delete(oldest[0]);
    }
    return cache;
}

/**
 * Drop any prior cache entries for the same `(sessionId, plotId)` prefix
 * EXCEPT the one we just inserted. Keeps the cache bounded at "one entry
 * per plot" across a resize gesture so an unsettled drag doesn't evict
 * other plots' history.
 *
 * Cache-key shape: "sessionId:plotId:w:h" — the prefix to match is
 * everything up to the second-to-last `:`.
 */
function purge_other_sizes(cache: SvelteMap<string, SvgEntry>, newCacheKey: string): void {
    const lastSep = newCacheKey.lastIndexOf(':');
    if (lastSep < 0) return;
    const secondLastSep = newCacheKey.lastIndexOf(':', lastSep - 1);
    if (secondLastSep < 0) return;
    const prefix = newCacheKey.slice(0, secondLastSep + 1); // "sessionId:plotId:"
    for (const key of Array.from(cache.keys())) {
        if (key !== newCacheKey && key.startsWith(prefix)) cache.delete(key);
    }
}

/** Whether both sessions draw on the same httpgd device. */
function same_device(a: ActiveSessionInfo | null, b: ActiveSessionInfo | null): boolean {
    return a !== null && b !== null
        && a.sessionId === b.sessionId
        && a.httpgdBaseUrl === b.httpgdBaseUrl
        && a.httpgdToken === b.httpgdToken;
}

function active_session_equal(
    a: ActiveSessionInfo | null,
    b: ActiveSessionInfo | null,
): boolean {
    if (a === b) return true;
    return same_device(a, b) && a?.upid === b?.upid;
}

/**
 * True when only `upid` differs between two non-null sessions
 * (sessionId, baseUrl, token unchanged). httpgd bumps `upid` on every
 * /plot-available, so the host re-broadcasts a state-update on every
 * plot event — without this branch, the reducer would treat each one
 * as a full session swap and clear `plotIds` / `currentIndex` until
 * the WebSocket-driven `refresh_plots` re-fills them, producing a
 * brief "empty" flash on every plot update.
 */
function only_upid_changed(
    a: ActiveSessionInfo | null,
    b: ActiveSessionInfo | null,
): boolean {
    return same_device(a, b) && a?.upid !== b?.upid;
}

export function reduce(state: ViewerState, action: ViewerAction): ViewerState {
    switch (action.type) {
        case 'SET_ACTIVE_SESSION': {
            // No-op short-circuit: a redundant `state-update` (e.g. the
            // broadcast echo where activeSession/sessionEnded are
            // unchanged from what's already in state) returns the SAME
            // reference so Svelte's $state proxy skips the cascade.
            if (
                active_session_equal(state.activeSession, action.activeSession)
                && state.sessionEnded === action.sessionEnded
            ) {
                return state;
            }
            // upid-only change: every /plot-available event broadcasts a
            // state-update with a bumped upid. Without this branch, the
            // reducer falls through to the full "session swap" path and
            // resets `plotIds: []`, `currentIndex: 0` — the user's view
            // momentarily empties on every plot update until
            // `refresh_plots` re-fills via the WebSocket subscription.
            // Update only `activeSession` and preserve everything else.
            if (
                !action.sessionEnded
                && !state.sessionEnded
                && only_upid_changed(state.activeSession, action.activeSession)
            ) {
                return { ...state, activeSession: action.activeSession };
            }
            // Preserve plot history when transitioning to a session-ended
            // state so the "Showing last plot" banner has a plot to show.
            // SESSION_ENDED follows this dispatch and flips the phase to
            // 'disconnected' (see App.svelte attach_session).
            if (action.sessionEnded) {
                return {
                    ...state,
                    activeSession: action.activeSession,
                    sessionEnded: true,
                };
            }
            const phase: Phase = action.activeSession ? 'empty' : 'loading';
            // Drop any cached entries for sessions other than the one
            // we're now bound to. The svgCache key shape is
            // `${sessionId}:${plotId}:${w}:${h}`, so prefix-matching by
            // the new sessionId keeps the entries we'll re-display (if
            // we ever loop back) and evicts dead-session bytes that
            // would otherwise linger until FIFO eviction at cap 50.
            // When `action.activeSession` is null (disconnect), drop
            // everything — there's nothing valid to keep. The same goes
            // for a new httpgd device in the same session: it numbers its
            // plots from 0 again, so an old entry would be another plot.
            const newSessionId = action.activeSession?.sessionId;
            let svgCache = state.svgCache;
            if (state.svgCache.size > 0 && !same_device(state.activeSession, action.activeSession)) {
                const nextCache = new SvelteMap<string, SvgEntry>();
                if (newSessionId !== undefined && newSessionId !== state.activeSession?.sessionId) {
                    const keep = `${newSessionId}:`;
                    for (const [k, v] of state.svgCache) {
                        if (k.startsWith(keep)) nextCache.set(k, v);
                    }
                }
                svgCache = nextCache;
            }
            return {
                ...state,
                activeSession: action.activeSession,
                sessionEnded: false,
                phase,
                plotIds: [],
                plotIdsUpid: null,
                currentIndex: 0,
                svgCache,
            };
        }
        case 'SET_PLOT_IDS': {
            // Filter out any plotIds containing `:` — the svgCache key
            // shape is `${sessionId}:${plotId}:${w}:${h}`, so a plotId
            // with an embedded `:` would corrupt prefix matching in
            // `purge_other_sizes` and `pick_current_svg`'s post-quit
            // walk. httpgd plotIds are short UUIDs without colons, so
            // this filter is defensive (no observed regressions); if
            // a future httpgd version ever emits colon-bearing ids,
            // we'd just lose history for those plots rather than
            // corrupt the cache for others.
            const plotIds = action.plotIds.filter(id => !id.includes(':'));
            const plotIdsUpid = action.upid ?? null;
            // httpgd 2 announces a state change for every redraw at a new
            // size, though no plot changed (same ids, same upid). Moving to
            // the newest plot then would take the user off the older plot
            // they just resized or went back to, as soon as R redraws it.
            if (
                state.phase === 'viewing'
                && plotIdsUpid !== null
                && plotIdsUpid === state.plotIdsUpid
                && plotIds.length === state.plotIds.length
                && plotIds.every((id, i) => id === state.plotIds[i])
            ) {
                return state;
            }
            if (plotIds.length === 0) {
                return {
                    ...state,
                    plotIds: [],
                    plotIdsUpid,
                    currentIndex: 0,
                    phase: state.activeSession ? 'empty' : state.phase,
                };
            }
            return {
                ...state,
                plotIds,
                plotIdsUpid,
                currentIndex: plotIds.length - 1,
                phase: 'viewing',
            };
        }
        case 'GO_PREV':
            return { ...state, currentIndex: Math.max(0, state.currentIndex - 1) };
        case 'GO_NEXT': {
            if (state.plotIds.length === 0) {
                return { ...state, currentIndex: 0 };
            }
            return {
                ...state,
                currentIndex: Math.min(state.plotIds.length - 1, state.currentIndex + 1),
            };
        }
        case 'SESSION_ENDED':
            return { ...state, phase: 'disconnected', sessionEnded: true };
        case 'SET_THEME_APPLIED': {
            // No-op short-circuit: when a broadcast echoes back the same
            // value (panel A flips, host broadcasts to A and B, A sees its
            // own value), return the SAME state reference so Svelte's
            // $state skips the cascade. Without this, every broadcast
            // would trigger a full reactive pass for every open panel,
            // including the originator.
            if (state.themeApplied === action.themeApplied) return state;
            return { ...state, themeApplied: action.themeApplied };
        }
        case 'SET_SVG_CACHE_ENTRY': {
            // Bytes-identical short-circuit: skip the Map rebuild if the
            // incoming entry equals the existing one. The fetch effect's
            // cache-hit short-circuit already prevents this for the
            // bytes-identical case in production, but the guard is
            // defensive for a future `bg_for_fetch` divergence that
            // could dispatch under an identical-byte cache hit.
            const existing = state.svgCache.get(action.cacheKey);
            if (
                existing
                && existing.upid === action.entry.upid
                && existing.svgText === action.entry.svgText
            ) {
                return state;
            }
            const next = new SvelteMap(state.svgCache);
            // delete-before-set: Map.set on an existing key updates the
            // value but does NOT change insertion order. To refresh the
            // entry's FIFO position (so an in-place upid bump moves it
            // to most-recent), we must delete and re-insert.
            next.delete(action.cacheKey);
            next.set(action.cacheKey, action.entry);
            // Per-plot eviction: drop any prior entries for the same
            // (sessionId, plotId) prefix so a resize gesture doesn't
            // accumulate stale sizes.
            purge_other_sizes(next, action.cacheKey);
            return { ...state, svgCache: evict_oldest(next) };
        }
    }
}

/** What the viewer shows for the current plot. */
export type ShownPlot = {
    entry: SvgEntry;
    /** Drawn at another size than the panel's, so shown scaled to fit. */
    scaled: boolean;
    /** Fetched before the session's latest plot change, which it may lack. */
    outdated: boolean;
};

/**
 * Resolve what to render for the current `(plotId, dimensions)`: the cached
 * copy of that plot, and whether it is the finished one.
 *
 * Live session: the fetch effect refetches when the size or the upid differs,
 * and httpgd draws a new size on R's main thread, so while R is computing that
 * fetch waits until R is idle. Showing nothing meanwhile would hide the plot
 * for as long as R is busy, so an unfinished copy is returned and flagged:
 *  - `scaled` alone: the right plot, drawn for another size.
 *  - `outdated`: `upid` moved on. upid counts changes to any plot of the
 *    session, so this one may or may not have changed; the viewer must mark it
 *    as an older copy and never pass it off as current.
 *
 * Post-quit (`state.sessionEnded === true`): httpgd is dead and the cached
 * bytes are the best we have. `upid` having moved on means a change never
 * arrived only for the newest plot, the one R was drawing on. For an older one
 * it just means that later plots followed, so it isn't flagged.
 *
 * Branching on `state.sessionEnded` (not `state.activeSession`) is
 * load-bearing: `SET_ACTIVE_SESSION { sessionEnded: true }` PRESERVES
 * `activeSession` (see the reducer).
 */
export function pick_current_svg(
    state: ViewerState,
    dimensions: { width: number; height: number },
): ShownPlot | null {
    if (state.plotIds.length === 0) return null;
    const id = state.plotIds[state.currentIndex];
    const session = state.activeSession;
    if (!session) return null;
    const exact = state.svgCache.get(
        svg_cache_key(session.sessionId, id, dimensions.width, dimensions.height),
    );
    const entry = exact ?? newest_entry_of(state.svgCache, `${session.sessionId}:${id}:`);
    if (!entry) return null;        // never fetched
    return {
        entry,
        scaled: !exact,
        outdated: entry.upid !== session.upid
            && (!state.sessionEnded || state.currentIndex === state.plotIds.length - 1),
    };
}

/** The most recently inserted entry whose key starts with `prefix`. */
function newest_entry_of(
    cache: SvelteMap<string, SvgEntry>,
    prefix: string,
): SvgEntry | undefined {
    const entries = Array.from(cache.entries());
    for (let i = entries.length - 1; i >= 0; i--) {
        const [key, entry] = entries[i];
        if (key.startsWith(prefix)) return entry;
    }
    return undefined;
}

/**
 * The note shown over a live plot that isn't the finished one, or null.
 * `failing` means that the last fetches for it failed.
 */
export function plot_status_text(shown: ShownPlot, failing: boolean): string | null {
    if (shown.outdated) {
        return failing
            ? "Older copy. Couldn't update this plot, retrying…"
            : 'Older copy, updating…';
    }
    if (shown.scaled) {
        return failing
            ? "Scaled copy. Couldn't redraw this plot, retrying…"
            : 'Scaled copy, redrawing…';
    }
    return null;
}

/**
 * Background-color query parameter for the httpgd fetch URL.
 *
 * Today both branches return '#ffffff'. Why not omit `bg` and let httpgd
 * pick a default: that default is unspecified by Raven (it could be
 * `transparent`, `white`, or something else depending on httpgd
 * version). Passing an explicit white locks the behavior down across
 * httpgd versions.
 *
 * Toggle OFF: R's canvas <rect fill="white"> + httpgd's #ffffff bg =
 * white plot. Matches today.
 *
 * Toggle ON: CSS overlay hides the canvas rect; webview body's
 * `--vscode-editor-background` shows through. The fetched SVG bytes
 * are unchanged (so the cache key correctly excludes `themeApplied`).
 *
 * A future change wanting a different toggle-on bg would update this
 * single function AND extend the svgCache key to include themeApplied
 * (since the rendered SVG bytes would then diverge).
 */
export function bg_for_fetch(_themeApplied: boolean): string {
    return '#ffffff';
}
