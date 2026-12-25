/** Give DOMPurify and the background tagger a DOM, as the webview would. */
import { JSDOM } from 'jsdom';

export function install_plot_dom(): void {
    const { window } = new JSDOM('<!doctype html><html><body></body></html>');
    const g = globalThis as Record<string, unknown>;
    g.window = window;
    for (const name of [
        'document', 'Node', 'NodeFilter', 'HTMLElement', 'SVGElement', 'DocumentFragment', 'trustedTypes',
    ]) g[name] = (window as unknown as Record<string, unknown>)[name];
}
