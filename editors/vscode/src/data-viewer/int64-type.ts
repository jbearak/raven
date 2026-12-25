/**
 * Its own module because the webview's test page bundles `histograms.ts` for
 * a browser, and `filter.ts` reaches Node's `Buffer` through `filter-text.ts`.
 */

/** An Arrow Int64 / Uint64 column (a `bit64::integer64` in R). */
export function isInt64Type(arrowType: string): boolean {
    return /^U?[Ii]nt64$/.test(arrowType);
}
