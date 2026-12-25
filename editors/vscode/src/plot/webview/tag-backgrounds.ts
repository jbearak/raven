/**
 * Tag the background rects of a sanitized httpgd SVG, so the plot viewer's
 * "Apply VS Code theme" overlay can hide them and let the editor background
 * show through:
 *
 *   - `raven-bg`: hide the rect.
 *   - `raven-bg-fill`: hide its fill and keep its outline. This is a rect
 *     filled with the page color: the box of base R's `legend()`, or a white
 *     bar.
 *
 * Every other rect is data (bars, tiles, `rect()`), and hiding data is the
 * worse mistake. When in doubt, a rect is kept.
 *
 * The rules look at structure, not at a list of colors, which would miss
 * every theme that isn't on it and hide data that is:
 *
 *   1. The first `<rect>` child of the `<svg>` is httpgd's page.
 *   2. ggplot2 draws data rects with mitred joins and butt ends, and
 *      backgrounds with R's round ones. httpgd writes a join or an end only
 *      when it isn't round, so a rect that has one is data.
 *   3. Of the others, a rect that covers its whole clip region is a
 *      background: a plot, panel or facet strip background, a panel border.
 *   4. The rest are legend boxes and keys in ggplot2, but data in base R and
 *      lattice, which draw bars with round joins. A ggplot2 plot is told
 *      apart by its filled `plot.background`, which covers the page.
 *   5. httpgd 3 writes no join for a rect without an outline, so there rule
 *      2 can't tell a ggplot2 bar from a legend key. A key is drawn outside
 *      the panels, and has the color of one of the backgrounds found so far.
 *
 * A rect is judged by its own attributes, its parents, the clip regions and
 * the other rects that rule 2 leaves over, never by the shapes around it.
 */
export function tag_background_rects(svgText: string): string {
    if (!svgText) return svgText;
    // The webview's document is the real browser document; in bun tests
    // it's jsdom's document installed into globalThis via beforeAll.
    const doc = (globalThis as { document?: Document }).document;
    if (!doc) return svgText;

    // Parse via a detached <div> + innerHTML: DOMPurify's output is
    // HTML-style (not strictly well-formed XML), and the HTML parser
    // is the forgiving path. `<svg>` triggers foreign-content insertion,
    // so the SVG namespace and element semantics are preserved.
    const container = doc.createElement('div');
    container.innerHTML = svgText;
    const svg = container.querySelector('svg');
    if (!svg) return svgText;

    const page_rect = [...svg.children].find(e => e.localName === 'rect');
    page_rect?.classList.add('raven-bg');
    tag_rects_in_groups(svg, page_rect ? painted(page_rect, 'fill') : null);

    // Serialize the SVG element directly, not the wrapping <div>.
    // Reading `container.innerHTML` would re-serialize the SVG inside
    // the HTML <div>, which in some browsers strips the `xmlns`
    // declaration when the namespace is implicit. `svg.outerHTML`
    // preserves attribute fidelity.
    return svg.outerHTML;
}

type Box = { x: number; y: number; right: number; bottom: number };

function tag_rects_in_groups(svg: Element, page_color: string | null): void {
    const [, , width, height] = (svg.getAttribute('viewBox') ?? '').split(/[\s,]+/).map(Number);
    const page: Box = { x: 0, y: 0, right: width, bottom: height };
    const clips = new Map<string, Box | null>();
    for (const clip of svg.querySelectorAll('clipPath')) {
        const shape = clip.children.length === 1 ? clip.children[0] : null;
        clips.set(`url(#${clip.id})`, shape?.localName === 'rect' ? box_of(shape) : null);
    }

    const undecided: { rect: Element; clip: Box }[] = [];
    const background_colors = new Set([page_color]);
    let is_ggplot = false;
    for (const rect of svg.querySelectorAll('rect')) {
        if (rect.parentElement?.localName !== 'g') continue;
        if (own_or_group(rect, 'stroke-linejoin') !== null) continue;
        if (own_or_group(rect, 'stroke-linecap') !== null) continue;
        const box = box_of(rect);
        const clip = clips.get(rect.closest('[clip-path]')?.getAttribute('clip-path') ?? '');
        if (box && clip && !covers(box, clip)) {
            undecided.push({ rect, clip });
            continue;
        }
        // Without a readable box and clip region (httpgd always writes
        // them), rule 2 decides alone.
        rect.classList.add('raven-bg');
        const fill = painted(rect, 'fill');
        if (fill) background_colors.add(fill);
        if (fill && box && covers(box, page)) is_ggplot = true;
    }

    for (const { rect, clip } of undecided) {
        const fill = painted(rect, 'fill');
        const stroke = painted(rect, 'stroke');
        // httpgd 3 leaves out all line properties when there is no outline.
        const join_is_known = stroke !== null || own_or_group(rect, 'stroke-width') !== null;
        const is_background = is_ggplot && join_is_known
            || stroke === null && covers(clip, page) && background_colors.has(fill)
            || stroke === page_color && fill === page_color;
        if (is_background) {
            rect.classList.add('raven-bg');
        } else if (fill !== null && fill === page_color && stroke !== null) {
            rect.classList.add('raven-bg-fill');
        }
    }
}

/** An attribute of the shape, or of the group in which httpgd 3 puts shapes of the same style. */
function own_or_group(shape: Element, name: string): string | null {
    return shape.getAttribute(name) ?? shape.parentElement?.getAttribute(name) ?? null;
}

/**
 * The color a shape is painted with, or null for none. httpgd leaves out the
 * defaults: no fill, and a black outline.
 */
function painted(shape: Element, property: 'fill' | 'stroke'): string | null {
    const color = own_or_group(shape, property) ?? (property === 'fill' ? 'none' : '#000000');
    return color === 'none' ? null : color;
}

function box_of(rect: Element): Box | null {
    const [x, y, width, height] = ['x', 'y', 'width', 'height'].map(name => {
        const value = rect.getAttribute(name);
        return value ? Number(value) : NaN;
    });
    const box = { x, y, right: x + width, bottom: y + height };
    return Object.values(box).every(Number.isFinite) ? box : null;
}

/** Whether `outer` covers `inner`, up to rounding (httpgd writes two decimals). */
function covers(outer: Box, inner: Box): boolean {
    const slack = 0.1;
    return outer.x <= inner.x + slack && outer.y <= inner.y + slack
        && outer.right >= inner.right - slack && outer.bottom >= inner.bottom - slack;
}
