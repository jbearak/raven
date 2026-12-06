/**
 * Runtime check for messages the Data Viewer webview posts to the host.
 *
 * `WebviewToExtension` is a compile-time type only; `onDidReceiveMessage`
 * hands the host whatever arrived. `panel.ts` treats the webview as a trust
 * boundary, so it runs {@link isWebviewToExtension} on every message (after
 * `decodeNonFinite`) and drops one that fails before dispatching it.
 *
 * The check covers every field the dispatcher and its handlers read
 * directly: the type tag, scalar fields, arrays of column or row indices,
 * and nested state down to each filter predicate's operator and operands
 * (`saveFilter` persists entries, and a disabled entry is never evaluated,
 * so the filter engine cannot be the check). Indices, request ids and
 * generations must be safe integers. Unknown extra keys are allowed and
 * ignored: nothing reads them.
 */

import type { WebviewToExtension } from './messages';
import type { ToolbarState } from './toolbar-state';

type Rec = Record<string, unknown>;

function isRecord(v: unknown): v is Rec {
    return typeof v === 'object' && v !== null && !Array.isArray(v);
}

const num = (v: unknown): v is number => typeof v === 'number' && Number.isFinite(v);
const int = (v: unknown): v is number => Number.isSafeInteger(v);
const str = (v: unknown): v is string => typeof v === 'string';
const bool = (v: unknown): v is boolean => typeof v === 'boolean';
const intArray = (v: unknown): v is number[] => Array.isArray(v) && v.every(int);
const opt = (v: unknown, check: (x: unknown) => boolean): boolean => v === undefined || check(v);
const oneOf = (...values: readonly unknown[]) => (v: unknown): boolean => values.includes(v);

const stringOrder = oneOf('natural', 'locale', 'c');
/** Display digits, within `raven.dataViewer.defaultDigits`' range. A value
 *  outside it makes `toFixed` throw while the grid renders. */
const digits = (v: unknown): boolean => int(v) && v >= 0 && v <= 15;

function isSortKey(v: unknown): boolean {
    return isRecord(v) && int(v.columnIndex) && oneOf('asc', 'desc')(v.direction);
}

function isSortKeys(v: unknown): boolean {
    return Array.isArray(v) && v.every(isSortKey);
}

function isSortState(v: unknown): boolean {
    return isRecord(v) && isSortKeys(v.keys) && bool(v.labelsOnWhenSorted)
        && opt(v.stringOrder, stringOrder);
}

/** A numeric filter bound: any number (±Infinity and NaN come from typed
 *  bounds and Value Counts picks, after `decodeNonFinite`), decimal text
 *  for an Int64 bound, or `null` (a non-finite number sent without its
 *  sentinel, which `nullBoundsToNaN` in `filter-state.ts` turns into NaN
 *  before anything reads it). */
const numBound = (v: unknown): boolean => typeof v === 'number' || typeof v === 'string' || v === null;
const setValue = (v: unknown): boolean => typeof v === 'number' || typeof v === 'string';
const compareOp = oneOf('=', '!=', '<', '<=', '>', '>=');

const PREDICATE: Record<string, (p: Rec) => boolean> = {
    isEmpty: () => true,
    isNotEmpty: () => true,
    numCompare: p => compareOp(p.op) && numBound(p.value),
    numBetween: p => numBound(p.lo) && numBound(p.hi) && bool(p.inclusive) && opt(p.upperInclusive, bool),
    numNotBetween: p => numBound(p.lo) && numBound(p.hi) && bool(p.inclusive),
    setIn: p => Array.isArray(p.values) && p.values.every(setValue),
    setNotIn: p => Array.isArray(p.values) && p.values.every(setValue),
    strCompare: p => oneOf('=', '!=')(p.op) && str(p.value) && bool(p.caseSensitive),
    strContains: p => str(p.value) && bool(p.caseSensitive) && bool(p.negate),
    strStartsWith: p => str(p.value) && bool(p.caseSensitive),
    strEndsWith: p => str(p.value) && bool(p.caseSensitive),
    strRegex: p => str(p.pattern) && bool(p.caseSensitive),
    dateCompare: p => compareOp(p.op) && str(p.value),
    dateBetween: p => str(p.lo) && str(p.hi) && bool(p.inclusive),
    dateNotBetween: p => str(p.lo) && str(p.hi) && bool(p.inclusive),
    bool: p => bool(p.value),
};

function isPredicate(v: unknown): boolean {
    return isRecord(v) && str(v.kind) && Object.prototype.hasOwnProperty.call(PREDICATE, v.kind)
        && PREDICATE[v.kind](v);
}

function isFilterEntry(v: unknown): boolean {
    return isRecord(v) && str(v.id) && int(v.columnIndex) && bool(v.enabled)
        && bool(v.includeMissing) && isPredicate(v.predicate);
}

function isFilterEntries(v: unknown): boolean {
    return Array.isArray(v) && v.every(isFilterEntry);
}

function isFilterState(v: unknown): boolean {
    return isRecord(v) && isFilterEntries(v.entries) && bool(v.labelsOnWhenFiltered);
}

/** Column widths are keyed by column index (a JSON object key, so a
 *  decimal string). */
function isColumnWidths(v: unknown): boolean {
    return isRecord(v) && Object.entries(v).every(([k, w]) => /^(0|[1-9][0-9]*)$/.test(k) && num(w));
}

function isLayout(v: unknown): boolean {
    return isRecord(v) && isColumnWidths(v.columnWidths)
        && intArray(v.hiddenColumns) && opt(v.pinnedColumns, intArray);
}

/** A well-formed {@link ToolbarState}; also checks one read back from
 *  persistence (`ToolbarStateStore.load`). */
export function isToolbarState(v: unknown): v is ToolbarState {
    return isRecord(v) && bool(v.labelsOn) && bool(v.formatOn) && digits(v.digits)
        && opt(v.sortOrder, stringOrder) && opt(v.summariesOn, bool);
}

function isRange(v: unknown): boolean {
    return isRecord(v) && int(v.start) && int(v.end);
}

function isCopyRange(v: unknown): boolean {
    return isRecord(v) && int(v.rowStart) && int(v.rowEnd) && intArray(v.colIndices);
}

/** Per-type body checks. `panelGeneration` (all but `webviewReady`) is
 *  checked once by the caller. */
const BODY: Record<WebviewToExtension['type'], (m: Rec) => boolean> = {
    webviewReady: m => opt(m.adoptsTransforms, bool),
    adopted: m => int(m.transformGeneration),
    // Trace-only apart from the ranges and focus cell, which the handler
    // already narrows field by field; NaN in the webview arrives as null.
    lifecycle: m => str(m.event),
    getRows: m => int(m.requestId) && int(m.viewportGeneration) && int(m.start) && int(m.end)
        && intArray(m.columns) && opt(m.columnRange, isRange) && opt(m.transformGeneration, int),
    getLabels: m => int(m.requestId) && int(m.columnIndex) && intArray(m.indices),
    getHistogram: m => int(m.requestId) && int(m.columnIndex),
    setProfileInterest: m => intArray(m.columns),
    getValueCounts: m => int(m.requestId) && int(m.columnIndex) && oneOf('asc', 'desc')(m.order),
    saveLayout: m => str(m.schemaHash) && isLayout(m.layout),
    saveToolbar: m => str(m.schemaHash) && isToolbarState(m.toolbar),
    copy: m => int(m.requestId) && isCopyRange(m.range) && bool(m.labelsOn) && bool(m.formatOn)
        && digits(m.digits) && bool(m.includeHeader) && opt(m.rowNumbers, bool)
        && opt(m.transformGeneration, int),
    getCellDetail: m => int(m.requestId) && int(m.row) && int(m.columnIndex)
        && opt(m.transformGeneration, int),
    copyText: m => str(m.text),
    setSort: m => int(m.requestId) && opt(m.rollbackBaseRequestId, int) && isSortKeys(m.keys)
        && bool(m.labelsOn) && bool(m.formatOn) && digits(m.digits) && opt(m.stringOrder, stringOrder),
    saveSort: m => str(m.schemaHash) && isSortState(m.sort),
    setFilters: m => int(m.requestId) && opt(m.rollbackBaseRequestId, int)
        && isFilterEntries(m.entries) && bool(m.labelsOn),
    saveFilter: m => str(m.schemaHash) && isFilterState(m.filter),
    find: m => int(m.requestId) && str(m.query) && intArray(m.columns) && bool(m.labelsOn)
        && bool(m.formatOn) && digits(m.digits) && int(m.from) && opt(m.transformGeneration, int),
    findStep: m => int(m.requestId) && int(m.from) && oneOf(1, -1)(m.direction),
    cancelFind: () => true,
    goToRow: m => int(m.requestId) && int(m.rowNumber) && opt(m.transformGeneration, int),
    copyAsCode: m => int(m.requestId) && oneOf('dplyr', 'base', 'data.table')(m.flavor)
        && intArray(m.hiddenColumns),
    refresh: () => true,
    openHelp: m => m.topic === 'text-order',
    cancelRestore: m => int(m.restoreId),
};

/** True when `value` is a well-formed {@link WebviewToExtension}. */
export function isWebviewToExtension(value: unknown): value is WebviewToExtension {
    if (!isRecord(value) || !str(value.type)) return false;
    if (!Object.prototype.hasOwnProperty.call(BODY, value.type)) return false;
    const type = value.type as WebviewToExtension['type'];
    if (type !== 'webviewReady' && !int(value.panelGeneration)) return false;
    return BODY[type](value);
}
