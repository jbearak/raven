/**
 * `isWebviewToExtension`: the Data Viewer host's runtime check on messages
 * its webview posts (`panel.ts` is the trust boundary). One well-formed
 * message of every type passes; shapes the dispatcher would trip over do
 * not.
 */
import { describe, expect, test } from 'bun:test';
import { isWebviewToExtension } from '../../editors/vscode/src/data-viewer/webview-message-guard';
import type { WebviewToExtension } from '../../editors/vscode/src/data-viewer/messages';

const SORT = { keys: [{ columnIndex: 0, direction: 'desc' as const }], labelsOnWhenSorted: true };
const ENTRY = {
    id: 'f1', columnIndex: 1, enabled: true, includeMissing: false,
    predicate: { kind: 'numBetween' as const, lo: -Infinity, hi: 3, inclusive: true },
};
const FILTER = { entries: [ENTRY], labelsOnWhenFiltered: true };

/** One message of every type. Typed against the union so a new or
 *  renamed message type breaks this file at compile time. */
const VALID: Record<WebviewToExtension['type'], WebviewToExtension> = {
    webviewReady: { type: 'webviewReady', adoptsTransforms: true },
    adopted: { type: 'adopted', panelGeneration: 1, transformGeneration: 2 },
    lifecycle: {
        type: 'lifecycle', event: 'paint', panelGeneration: 1, nrow: 5, columns: 2, visibleRows: 5,
        visibleRangeStart: 0, visibleRangeEnd: 5, viewportRangeStart: 0, viewportRangeEnd: 5,
        focusCell: { row: 0, col: 1 }, timestamp: 123,
    },
    getRows: {
        type: 'getRows', panelGeneration: 1, requestId: 1, viewportGeneration: 1, start: 0, end: 5,
        columns: [0, 1], columnRange: { start: 0, end: 1 }, transformGeneration: 3,
    },
    getLabels: { type: 'getLabels', panelGeneration: 1, requestId: 1, columnIndex: 0, indices: [1, 2] },
    getHistogram: { type: 'getHistogram', panelGeneration: 1, requestId: 1, columnIndex: 0 },
    setProfileInterest: { type: 'setProfileInterest', panelGeneration: 1, columns: [0] },
    getValueCounts: { type: 'getValueCounts', panelGeneration: 1, requestId: 1, columnIndex: 0, order: 'asc' },
    saveLayout: {
        type: 'saveLayout', panelGeneration: 1, schemaHash: 'h',
        layout: { columnWidths: { 0: 80 }, hiddenColumns: [1], pinnedColumns: [0] },
    },
    saveToolbar: {
        type: 'saveToolbar', panelGeneration: 1, schemaHash: 'h',
        toolbar: { labelsOn: true, formatOn: false, digits: 3, sortOrder: 'c', summariesOn: true },
    },
    copy: {
        type: 'copy', panelGeneration: 1, requestId: 1,
        range: { rowStart: 0, rowEnd: 2, colIndices: [0, 1] },
        labelsOn: true, formatOn: true, digits: 3, includeHeader: false, rowNumbers: true, transformGeneration: 3,
    },
    getCellDetail: { type: 'getCellDetail', panelGeneration: 1, requestId: 1, row: 0, columnIndex: 1 },
    copyText: { type: 'copyText', panelGeneration: 1, text: 'abc' },
    setSort: {
        type: 'setSort', panelGeneration: 1, requestId: 1, rollbackBaseRequestId: 0,
        keys: SORT.keys, labelsOn: true, formatOn: true, digits: 3, stringOrder: 'locale',
    },
    saveSort: { type: 'saveSort', panelGeneration: 1, schemaHash: 'h', sort: SORT },
    setFilters: { type: 'setFilters', panelGeneration: 1, requestId: 1, entries: [ENTRY], labelsOn: true },
    saveFilter: { type: 'saveFilter', panelGeneration: 1, schemaHash: 'h', filter: FILTER },
    find: {
        type: 'find', panelGeneration: 1, requestId: 1, query: 'a', columns: [0],
        labelsOn: true, formatOn: true, digits: 3, from: 0,
    },
    findStep: { type: 'findStep', panelGeneration: 1, requestId: 1, from: 0, direction: -1 },
    cancelFind: { type: 'cancelFind', panelGeneration: 1 },
    goToRow: { type: 'goToRow', panelGeneration: 1, requestId: 1, rowNumber: 2 },
    copyAsCode: { type: 'copyAsCode', panelGeneration: 1, requestId: 1, flavor: 'data.table', hiddenColumns: [] },
    refresh: { type: 'refresh', panelGeneration: 1 },
    openHelp: { type: 'openHelp', panelGeneration: 1, topic: 'text-order' },
    cancelRestore: { type: 'cancelRestore', panelGeneration: 1, restoreId: 4 },
};

/** `base` with `patch` applied; a `undefined` value deletes the key. */
function variant(type: WebviewToExtension['type'], patch: Record<string, unknown>): unknown {
    const out: Record<string, unknown> = { ...(VALID[type] as Record<string, unknown>) };
    for (const [k, v] of Object.entries(patch)) {
        if (v === undefined) delete out[k]; else out[k] = v;
    }
    return out;
}

describe('isWebviewToExtension', () => {
    test.each(Object.keys(VALID))('accepts a well-formed %s', (type) => {
        expect(isWebviewToExtension(VALID[type as WebviewToExtension['type']])).toBe(true);
    });

    test('accepts the minimal forms the webview sends', () => {
        expect(isWebviewToExtension({ type: 'webviewReady' })).toBe(true);
        expect(isWebviewToExtension(variant('lifecycle', { focusCell: null }))).toBe(true);
        expect(isWebviewToExtension(variant('getRows', { columnRange: undefined, transformGeneration: undefined }))).toBe(true);
        expect(isWebviewToExtension(variant('saveLayout', { layout: { columnWidths: {}, hiddenColumns: [] } }))).toBe(true);
        expect(isWebviewToExtension(variant('setSort', { keys: [], rollbackBaseRequestId: undefined, stringOrder: undefined }))).toBe(true);
    });

    test('accepts every filter predicate kind, with non-finite and decimal-text bounds', () => {
        const predicates = [
            { kind: 'isEmpty' }, { kind: 'isNotEmpty' },
            { kind: 'numCompare', op: '>=', value: Infinity },
            { kind: 'numCompare', op: '=', value: '9007199254740993' },
            { kind: 'numCompare', op: '<', value: null },
            { kind: 'numBetween', lo: -Infinity, hi: '12.5', inclusive: false, upperInclusive: true },
            { kind: 'numNotBetween', lo: 0, hi: 1, inclusive: true },
            { kind: 'setIn', values: ['a', 1, NaN] }, { kind: 'setNotIn', values: [] },
            { kind: 'strCompare', op: '!=', value: 'x', caseSensitive: false },
            { kind: 'strContains', value: 'x', caseSensitive: true, negate: true },
            { kind: 'strStartsWith', value: 'x', caseSensitive: true },
            { kind: 'strEndsWith', value: 'x', caseSensitive: false },
            { kind: 'strRegex', pattern: '^a', caseSensitive: true },
            { kind: 'dateCompare', op: '<', value: '2020-01-01' },
            { kind: 'dateBetween', lo: '2020-01-01', hi: '2021-01-01', inclusive: true },
            { kind: 'dateNotBetween', lo: '2020-01-01', hi: '2021-01-01', inclusive: false },
            { kind: 'bool', value: false },
        ];
        for (const predicate of predicates) {
            expect(isWebviewToExtension(variant('setFilters', { entries: [{ ...ENTRY, predicate }] }))).toBe(true);
        }
    });

    test('rejects non-objects and unknown or inherited types', () => {
        for (const v of [null, undefined, 0, 'getRows', [], true]) {
            expect(isWebviewToExtension(v)).toBe(false);
        }
        expect(isWebviewToExtension({})).toBe(false);
        expect(isWebviewToExtension({ type: 'nope', panelGeneration: 1 })).toBe(false);
        expect(isWebviewToExtension({ type: 'toString', panelGeneration: 1 })).toBe(false);
        expect(isWebviewToExtension({ type: '__proto__', panelGeneration: 1 })).toBe(false);
        expect(isWebviewToExtension({ type: 7 })).toBe(false);
    });

    test('rejects a missing or non-integer panelGeneration', () => {
        expect(isWebviewToExtension(variant('refresh', { panelGeneration: undefined }))).toBe(false);
        expect(isWebviewToExtension(variant('refresh', { panelGeneration: '1' }))).toBe(false);
        expect(isWebviewToExtension(variant('refresh', { panelGeneration: 1.5 }))).toBe(false);
        expect(isWebviewToExtension(variant('refresh', { panelGeneration: NaN }))).toBe(false);
    });

    test.each<[WebviewToExtension['type'], Record<string, unknown>]>([
        ['getRows', { columns: undefined }],
        ['getRows', { columns: 'all' }],
        ['getRows', { columns: [0, '1'] }],
        ['getRows', { columns: [0, Infinity] }],
        ['getRows', { start: undefined }],
        ['getRows', { requestId: Infinity }],
        ['getRows', { columnRange: { start: 0 } }],
        ['getRows', { transformGeneration: 'x' }],
        ['getLabels', { indices: undefined }],
        ['getHistogram', { columnIndex: null }],
        ['setProfileInterest', { columns: {} }],
        ['getValueCounts', { order: 'up' }],
        ['saveLayout', { layout: undefined }],
        ['saveLayout', { layout: { columnWidths: {} } }],
        ['saveLayout', { layout: { columnWidths: { 0: 'wide' }, hiddenColumns: [] } }],
        ['saveLayout', { schemaHash: 3 }],
        ['saveToolbar', { toolbar: null }],
        ['saveToolbar', { toolbar: { labelsOn: true, formatOn: true } }],
        ['saveToolbar', { toolbar: { labelsOn: true, formatOn: true, digits: -1 } }],
        ['saveToolbar', { toolbar: { labelsOn: true, formatOn: true, digits: 16 } }],
        ['copy', { digits: 1.5 }],
        ['setSort', { digits: -2 }],
        ['find', { digits: 99 }],
        ['saveSort', { sort: { keys: [] } }],
        ['saveFilter', { filter: { entries: [] } }],
        ['setFilters', { entries: [{ ...ENTRY, predicate: { kind: 'setIn', values: [null] } }] }],
        ['copy', { range: undefined }],
        ['copy', { range: { rowStart: 0, rowEnd: 1 } }],
        ['copy', { includeHeader: 'yes' }],
        ['getCellDetail', { row: undefined }],
        ['copyText', { text: 5 }],
        ['setSort', { keys: 'x' }],
        ['setSort', { keys: [{ columnIndex: 0, direction: 'sideways' }] }],
        ['setSort', { keys: [null] }],
        ['setSort', { stringOrder: 'random' }],
        ['saveSort', { sort: { labelsOnWhenSorted: true } }],
        ['setFilters', { entries: undefined }],
        ['setFilters', { entries: [{ ...ENTRY, predicate: null }] }],
        ['setFilters', { entries: [{ ...ENTRY, enabled: 'true' }] }],
        ['setFilters', { entries: [{ ...ENTRY, predicate: { kind: 'nope' } }] }],
        ['setFilters', { entries: [{ ...ENTRY, predicate: { kind: 'toString' } }] }],
        ['setFilters', { entries: [{ ...ENTRY, predicate: { kind: 'numCompare', op: '~', value: 1 } }] }],
        ['setFilters', { entries: [{ ...ENTRY, predicate: { kind: 'numBetween', lo: 1, inclusive: true } }] }],
        ['setFilters', { entries: [{ ...ENTRY, predicate: { kind: 'setIn', values: [{}] } }] }],
        ['setFilters', { entries: [{ ...ENTRY, predicate: { kind: 'strRegex', pattern: 1, caseSensitive: true } }] }],
        ['setFilters', { entries: [{ ...ENTRY, enabled: false, predicate: { kind: 'dateBetween', lo: '2020-01-01' } }] }],
        ['setFilters', { rollbackBaseRequestId: 'x' }],
        ['saveFilter', { filter: { entries: [{ ...ENTRY, predicate: { kind: 'bool', value: 'yes' } }], labelsOnWhenFiltered: true } }],
        ['getRows', { start: 0.5 }],
        ['getRows', { columns: [2 ** 60] }],
        ['saveLayout', { layout: { columnWidths: { x: 10 }, hiddenColumns: [] } }],
        ['saveFilter', { filter: { entries: 'x', labelsOnWhenFiltered: true } }],
        ['find', { query: undefined }],
        ['find', { columns: undefined }],
        ['findStep', { direction: 2 }],
        ['goToRow', { rowNumber: '2' }],
        ['copyAsCode', { flavor: 'tidyverse' }],
        ['copyAsCode', { hiddenColumns: undefined }],
        ['openHelp', { topic: 'other' }],
        ['cancelRestore', { restoreId: undefined }],
        ['lifecycle', { event: undefined }],
        ['adopted', { transformGeneration: undefined }],
        ['webviewReady', { adoptsTransforms: 'yes' }],
    ])('rejects %s with %p', (type, patch) => {
        expect(isWebviewToExtension(variant(type, patch))).toBe(false);
    });
});
