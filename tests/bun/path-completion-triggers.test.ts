import { describe, expect, test } from 'bun:test';
import {
    shouldTriggerDirectivePathSuggest,
    shouldTriggerNestedPathSuggest,
} from '../../editors/vscode/src/pathCompletionTriggers';
import { timed } from './_helpers/regex-equivalence';

// The Mocha suite (editors/vscode/src/test/pathCompletionTriggers.test.ts)
// covers trigger behavior; these tests cover input size.
describe('path completion triggers on long lines', () => {
    test('ordinary prefixes still trigger', () => {
        expect(shouldTriggerDirectivePathSuggest(' ', '# raven: source ')).toBe(true);
        expect(shouldTriggerNestedPathSuggest('R/', '# raven: source R/')).toBe(true);
        expect(shouldTriggerNestedPathSuggest('R/', "source('R/")).toBe(true);
        expect(shouldTriggerNestedPathSuggest('R/', 'source(local = TRUE, file = "R/')).toBe(true);
        const padded = 'x <- 1; '.repeat(400) + "source('R/";
        expect(shouldTriggerNestedPathSuggest('R/', padded)).toBe(true);
    });

    test('a nested trigger works up to a 4096-character line prefix', () => {
        const tail = "source('R/";
        const at = (length: number) => 'x'.repeat(length - tail.length - 1) + ';' + tail;
        expect(at(4096)).toHaveLength(4096);
        expect(shouldTriggerNestedPathSuggest('R/', at(4096))).toBe(true);
        expect(shouldTriggerNestedPathSuggest('R/', at(4097))).toBe(false);
    });

    test('a paste into a very long directive line finishes quickly', () => {
        // The original pattern took about 38 s on this line in V8 (quadratic backtracking).
        const line = '# raven: source' + ' '.repeat(300_000) + '"a"/';
        const { result, ms } = timed(() => shouldTriggerNestedPathSuggest('a/', line));
        expect(result).toBe(false);
        expect(ms).toBeLessThan(1_000);
    });

    test('a paste into a line of repeated source( calls finishes quickly', () => {
        const line = 'source('.repeat(100_000) + 'x/';
        const { result, ms } = timed(() => shouldTriggerNestedPathSuggest('x/', line));
        expect(result).toBe(false);
        expect(ms).toBeLessThan(1_000);
    });
});
