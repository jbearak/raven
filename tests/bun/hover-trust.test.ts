/**
 * `splitHelpHeading`: the only hover text the client lets run
 * `raven.openHelpPanel` is the server's help-panel heading.
 */
import { describe, expect, test } from 'bun:test';
import { splitHelpHeading } from '../../editors/vscode/src/help/hover-trust';

// `build_help_panel_link("mean", "base")`, pinned by the Rust test
// `test_build_help_panel_link_matches_client_heading`.
const HEADING = '**[`base::mean`](command:raven.openHelpPanel?%5B%22mean%22%2C%22base%22%5D)**\n\n';

describe('splitHelpHeading', () => {
    test('splits the server heading from the body', () => {
        expect(splitHelpHeading(HEADING + '```\nhelp\n```')).toEqual({ heading: HEADING, body: '```\nhelp\n```' });
        expect(splitHelpHeading(HEADING)).toEqual({ heading: HEADING, body: '' });
    });

    test('ignores the body, even when it holds another command link', () => {
        const body = '```r\nx\n```\n\nfrom {[x](command:raven.openHelpPanel?%5B%5D)}';
        expect(splitHelpHeading(HEADING + body)?.heading).toBe(HEADING);
    });

    test.each([
        ['no heading', '```r\nf <- function(x) x\n```\n\nthis file, line 1'],
        ['link not at the start', 'x ' + HEADING],
        ['a link without the heading markup', '[a](command:raven.openHelpPanel?%5B%5D)\n\n'],
        ['another command', '**[`a::b`](command:workbench.action.terminal.new?%5B%5D)**\n\n'],
        ['a command with a longer name', '**[`a::b`](command:raven.openHelpPanelX?%5B%5D)**\n\n'],
        ['raw punctuation in the arguments', '**[`a::b`](command:raven.openHelpPanel?["a","b"])**\n\n'],
        ['a title after the destination', '**[`a::b`](command:raven.openHelpPanel?%5B%5D "t")**\n\n'],
        ['a line feed in the label', '**[`a\nb::c`](command:raven.openHelpPanel?%5B%5D)**\n\n'],
        ['a carriage return in the label', '**[`a\rb::c`](command:raven.openHelpPanel?%5B%5D)**\n\n'],
        ['a missing blank line after it', '**[`a::b`](command:raven.openHelpPanel?%5B%5D)**\nx'],
    ])('rejects %s', (_name, value) => {
        expect(splitHelpHeading(value)).toBeUndefined();
    });
});
