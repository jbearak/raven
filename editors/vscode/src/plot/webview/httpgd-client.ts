import type { SaveFormat } from '../messages';

export type PlotRenderOpts = {
    format: SaveFormat;
    width: number;
    height: number;
    bg: string | null;
    /** httpgd's update id for the session. Forwarded as `c=<upid>` to bust the
     *  browser cache when an existing plot id is updated in-place (e.g.
     *  `points()` after `plot()`). Omitted when 0 (no plots yet). */
    upid?: number;
};

export function plot_url(
    base: string,
    token: string,
    id: string,
    opts: PlotRenderOpts,
): string {
    const u = new URL(`${base}/plot`);
    u.searchParams.set('id', id);
    u.searchParams.set('renderer', opts.format);
    u.searchParams.set('width', String(opts.width));
    u.searchParams.set('height', String(opts.height));
    if (opts.bg !== null) u.searchParams.set('bg', opts.bg);
    u.searchParams.set('token', token);
    if (opts.upid !== undefined && opts.upid > 0) {
        u.searchParams.set('c', String(opts.upid));
    }
    return u.toString();
}

/** V8's longest string. A plot larger than this could not be shown anyway. */
const MAX_SVG_BYTES = 2 ** 29 - 24;

/**
 * Fetch the SVG text of a plot, given its `plot_url` for `svg`. Null if httpgd
 * has no such plot.
 *
 * It asks for `svgz` first, the same document gzipped: 100,000 points are 8 MB
 * as SVG and 0.8 MB as SVGZ, and in a remote window they cross a port forward
 * that may not compress them. httpgd sends SVGZ without a `Content-Encoding`,
 * so the browser doesn't unpack it. If something on the way did, the bytes
 * already are the SVG. If httpgd has no `svgz` renderer (every version Raven
 * accepts has it), or the reply can't be unpacked, it asks for plain SVG.
 */
export async function fetch_svg_text(
    url: string,
    signal: AbortSignal,
    max_bytes = MAX_SVG_BYTES,
): Promise<string | null> {
    if (typeof DecompressionStream !== 'undefined') {
        const svgz_url = new URL(url);
        svgz_url.searchParams.set('renderer', 'svgz');
        const r = await fetch(svgz_url.toString(), { signal });
        if (r.ok) {
            const bytes = new Uint8Array(await r.arrayBuffer());
            if (bytes[0] !== 0x1f || bytes[1] !== 0x8b) return new TextDecoder().decode(bytes);
            const text = await gunzip_text(bytes, max_bytes);
            if (text !== null) return text;
        }
    }
    const r = await fetch(url, { signal });
    return r.ok ? r.text() : null;
}

/**
 * Unpack gzipped UTF-8. Null if it is damaged. Throws if it unpacks to more
 * than `max_bytes`, as soon as it does: a small reply can unpack to anything.
 */
async function gunzip_text(bytes: Uint8Array<ArrayBuffer>, max_bytes: number): Promise<string | null> {
    const reader = new Blob([bytes]).stream()
        .pipeThrough(new DecompressionStream('gzip'))
        .getReader();
    const decoder = new TextDecoder();
    const parts: string[] = [];
    let size = 0;
    for (;;) {
        let chunk;
        try {
            chunk = await reader.read();
        } catch {
            return null;
        }
        if (chunk.done) break;
        size += chunk.value.byteLength;
        if (size > max_bytes) {
            void reader.cancel().catch(() => {});
            throw new Error(`plot is larger than ${max_bytes} bytes`);
        }
        parts.push(decoder.decode(chunk.value, { stream: true }));
    }
    parts.push(decoder.decode());
    return parts.join('');
}

export function plots_list_url(base: string, token: string): string {
    const u = new URL(`${base}/plots`);
    u.searchParams.set('token', token);
    return u.toString();
}

export function ws_url(base: string, token: string): string {
    const u = new URL(base);
    u.protocol = u.protocol === 'https:' ? 'wss:' : 'ws:';
    u.searchParams.set('token', token);
    // httpgd's WS endpoint is the server root.
    return u.toString();
}

export function remove_url(base: string, token: string, id: string): string {
    const u = new URL(`${base}/remove`);
    u.searchParams.set('id', id);
    u.searchParams.set('token', token);
    return u.toString();
}

export type PlotList = {
    ids: string[];
    /** httpgd's update id for this list; undefined if it sent none. */
    upid: number | undefined;
};

// Live client used in the webview. Subscribes to httpgd's WebSocket and
// resolves a callback with the latest plot list when state changes.
export type HttpgdClient = {
    subscribe: (onChange: () => void) => void;
    fetchPlotIds: () => Promise<PlotList>;
    remove: (id: string) => Promise<void>;
    close: () => void;
};

export function create_httpgd_client(base: string, token: string): HttpgdClient {
    let ws: WebSocket | null = null;
    let listener: (() => void) | null = null;

    return {
        subscribe(onChange) {
            if (ws) {
                ws.close();
                ws = null;
            }
            listener = onChange;
            ws = new WebSocket(ws_url(base, token));
            ws.addEventListener('message', () => listener?.());
            ws.addEventListener('open', () => listener?.());
            ws.addEventListener('close', () => { /* webview decides */ });
        },
        async fetchPlotIds() {
            const r = await fetch(plots_list_url(base, token));
            if (!r.ok) throw new Error(`httpgd /plots ${r.status}`);
            const body = await r.json() as {
                plots?: { id: string }[];
                state?: { upid?: number };
            };
            return { ids: (body.plots ?? []).map(p => p.id), upid: body.state?.upid };
        },
        async remove(id: string) {
            const r = await fetch(remove_url(base, token, id));
            if (!r.ok) throw new Error(`httpgd /remove ${r.status}`);
        },
        close() {
            ws?.close();
            ws = null;
            listener = null;
        },
    };
}
