/**
 * Large figures in the Knit Preview.
 *
 * Raven draws HTML figures as SVG unless the document picks a device, so the
 * theme toggle can recolor them. An SVG holds every plotted point (about 400
 * bytes each), and the panel inlines all figures into one string: six scatter
 * plots of 54,000 points made a 184 MB document that took 1.3 GB of renderer
 * memory, and eighteen passed V8's string limit, so nothing was shown.
 *
 * `LARGE_FIGURES_R` runs inside the knit. When a figure's SVG is large, it
 * draws the same recorded plot as a 2x PNG and puts the PNG inside a small SVG
 * **at the same path, with the same width, height, and viewBox**. Because the
 * name and the intrinsic size never change, nothing downstream has to know: the
 * Markdown is identical, and `out.width`, captions, `fig_chunk()`, and knitr's
 * caches work as they do for any other SVG. Only two consumers look at the marker
 * (`RASTER_FIGURE_MARKER`): the panel, which must not try to recolor the
 * figure (`isRasterFigure`), and Word export (`WORD_FIGURES_LUA`).
 *
 * Why the R side is built the way it is:
 *
 *   - No documented knitr hook receives the recorded plot. `fig.process` and
 *     the `plot` hook get a file path, and option hooks run before the plot
 *     exists. So the script wraps the `sew` method that saves recorded plots
 *     and hands the plot to `fig.process` through a closure. Everything it
 *     needs is checked first; if anything is missing (knitr 1.30 has no
 *     exported `sew`), the script changes nothing and figures stay SVG.
 *   - Only Raven's own default is touched, never a device the author chose,
 *     including `opts_chunk$set(dev = "svg")` in a setup chunk or a sourced
 *     file. The default carries a `comment` attribute, which R doesn't print,
 *     and an option hook removes it before knitr hashes the options, so
 *     existing caches stay valid.
 *   - Size alone must not decide. Redrawing dots costs about 0.02 s per MB of
 *     SVG, but one noisy 100,000-point line (2.4 MB) takes R's PNG device over
 *     50 s. `cheap_to_redraw` leaves such figures as SVG, which the panel
 *     shows quickly because a line is a single element.
 *   - The decision uses the finished SVG, not the size of the recorded plot: a
 *     facet plot of 234 points records as 4 MB and draws as 0.3 MB. Writing a
 *     huge SVG only to measure it would cost more R time than the panel saves,
 *     so `count_dots` recognizes the common case first, a plot that is nearly
 *     all points, and knitr is given a blank page to save in its place. The
 *     count reads R's display list, whose format isn't documented; anything it
 *     doesn't recognize counts as zero, and the SVG is written and measured.
 *   - `type = "cairo"` is the library behind `svg()`, so text and shapes match
 *     and it works wherever `svg()` did. The default device on macOS is
 *     quadratic in the length of a line.
 *
 * No `vscode` dependency, so this is unit-tested under `bun test`.
 */

import * as fs from 'fs';
import * as path from 'path';

/** File names of the helper scripts Raven writes into the preview directory. */
export const LARGE_FIGURES_R_FILENAME = 'raven-large-figures.R';
export const WORD_FIGURES_LUA_FILENAME = 'raven-word-figures.lua';

/**
 * One SVG of this size (about 13,000 points) shows in 0.14 s, against 0.13 s
 * for one of 1 MB. Drawing a PNG takes R 0.1 to 0.5 s, so a lower limit would
 * cost more time than it saves, and lose the recoloring.
 */
export const FIGURE_SVG_LIMIT_BYTES = 5_000_000;
/** Total SVG a document may keep before the stricter per-figure limit applies. */
export const DOCUMENT_SVG_LIMIT_BYTES = 20_000_000;
/** The per-figure limit after that. Below this a PNG is hardly smaller. */
export const FIGURE_SVG_LIMIT_OVER_BUDGET_BYTES = 250_000;

/**
 * A plot with this many points inside its axes is drawn as PNG without writing
 * the SVG first. A point takes at least 190 bytes of SVG, so this is safely
 * over `FIGURE_SVG_LIMIT_BYTES`.
 */
const CERTAINLY_LARGE_DOTS = 27_000;

/** Attribute on the root element of an SVG that only wraps a PNG. */
export const RASTER_FIGURE_MARKER = 'data-raven-raster';

/** How far into the file the marker can be: XML declaration plus `<svg …>`. */
const MARKER_SEARCH_BYTES = 512;

/**
 * True for an SVG written by `LARGE_FIGURES_R`. The panel's recoloring removes
 * `<image>` elements, so such a figure must stay an ordinary image.
 */
export function isRasterFigure(svg: Buffer): boolean {
    return svg.subarray(0, MARKER_SEARCH_BYTES).includes(RASTER_FIGURE_MARKER);
}

/** Whether any SVG under `dir` is a raster figure. A missing directory has none. */
export async function hasRasterFigure(dir: string): Promise<boolean> {
    let entries: fs.Dirent[];
    try {
        entries = await fs.promises.readdir(dir, { withFileTypes: true });
    } catch {
        return false;
    }
    for (const entry of entries) {
        const full = path.join(dir, entry.name);
        if (entry.isDirectory()) {
            if (await hasRasterFigure(full)) return true;
        } else if (entry.isFile() && entry.name.toLowerCase().endsWith('.svg')) {
            const file = await fs.promises.open(full, 'r').catch(() => null);
            if (!file) continue;
            try {
                const head = Buffer.alloc(MARKER_SEARCH_BYTES);
                const { bytesRead } = await file.read(head, 0, head.length, 0);
                if (isRasterFigure(head.subarray(0, bytesRead))) return true;
            } finally {
                await file.close();
            }
        }
    }
    return false;
}

/**
 * Pandoc filter for Word export. Pandoc stores an SVG in a `.docx` as is, and
 * whether Word draws an image nested in an SVG depends on its version, so the
 * filter gives Pandoc the PNG itself, at the size of the SVG. HTML and PDF
 * export use the SVG unchanged.
 */
export const WORD_FIGURES_LUA = `-- Written by Raven for one Word export.
function Image(img)
  local path = img.src:gsub('%%(%x%x)', function(hex) return string.char(tonumber(hex, 16)) end)
  if not path:lower():match('%.svg$') then return nil end
  local file = io.open(path, 'rb')
  if not file then return nil end
  local head = file:read(${MARKER_SEARCH_BYTES}) or ''
  local svg = head:find('${RASTER_FIGURE_MARKER}', 1, true) and head .. (file:read('*a') or '') or ''
  file:close()
  local png = svg:match('"(data:image/png;base64,[^"]+)"')
  if not png then return nil end
  local width, height = svg:match('viewBox="0 0 ([%d.]+) ([%d.]+)"')
  if width and not img.attributes.width and not img.attributes.height then
    img.attributes.width = width .. 'pt'
    img.attributes.height = height .. 'pt'
  end
  img.src = png
  return img
end
`;

/** R script the knit expression loads with `sys.source`. See the module doc. */
export const LARGE_FIGURES_R = `# Written by Raven for one knit. It draws very large default SVG figures as PNG.
(function() {
    knitr_ns <- asNamespace("knitr")
    if (!all(c("sew", "opts_hooks", "image_uri") %in% getNamespaceExports("knitr"))) return()
    knitr_sew <- utils::getS3method("sew", "recordedplot", optional = TRUE, envir = knitr_ns)
    if (!is.function(knitr_sew) || !all(c("x", "options") %in% names(formals(knitr_sew)))) return()

    kept <- 0                       # bytes of figures in the document so far
    raven_default <- new.env()      # chunk label -> did Raven choose the device?
    key <- function(options) paste0("chunk ", options$label)

    # Points that are certain to be drawn, or 0 when the plot holds much else.
    # Limits are 0 to 1 in a ggplot2 panel; other grid plots count too few.
    count_dots <- function(plot) {
        dots <- other <- 0
        xlim <- ylim <- NA
        inside <- function(at, lim) {
            at <- as.numeric(at)
            !is.na(at) & at >= min(lim) & at <= max(lim)
        }
        # Points in an invisible color aren't drawn. One is enough to doubt all.
        visible <- function(col, alpha) {
            if (is.factor(col)) col <- as.integer(col)
            isTRUE(all(grDevices::col2rgb(col, alpha = TRUE)["alpha", ] > 0, alpha > 0))
        }
        count <- function(x, y, pch, col, alpha = 1) {
            if (!anyNA(c(xlim, ylim, pch)) && visible(col, alpha)) {
                dots <<- dots + sum(inside(x, xlim) & inside(y, ylim))
            }
        }
        walk <- function(part) {
            if (is.atomic(part)) {
                other <<- other + length(part)
            } else if (inherits(part, "points") && inherits(part, "grob")) {
                xlim <<- ylim <<- 0:1
                count(part$x, part$y, part$pch, part$gp$col, part$gp$alpha)
            } else if (is.list(part) || is.pairlist(part)) {
                part <- as.list(unclass(part))
                call <- if (length(part) && inherits(part[[1]], "NativeSymbolInfo")) part[[1]]$name else ""
                if (call == "C_plot_window") {
                    xlim <<- part[[2]]
                    ylim <<- part[[3]]
                }
                if (call == "C_plotXY" && identical(part[[3]], "p")) {
                    count(part[[2]]$x, part[[2]]$y, part[[4]], part[[6]])
                } else for (p in part) walk(p)
            }
        }
        walk(plot[[1]])
        if (other <= 20000) dots else 0
    }

    # Dots, tiles, and text redraw quickly. Long or many-cornered open lines do
    # not, so refuse a figure with more than 250 KB of them. R's svg device
    # writes one element per line of the file.
    cheap_to_redraw <- function(svg) {
        has <- function(text) grepl(text, svg, fixed = TRUE, useBytes = TRUE)
        bytes <- nchar(svg, "bytes")
        slow <- bytes > 1000
        open <- which(!slow & has("<path") & !has(" Z") & !has(" C "))
        slow[open] <- grepl("(?: L [^L]*){5}", svg[open], perl = TRUE, useBytes = TRUE)
        sum(bytes[slow]) <= 250000
    }

    should_redraw <- function(path) {
        size <- file.size(path)
        limit <- if (kept + size > ${DOCUMENT_SVG_LIMIT_BYTES}) ${FIGURE_SVG_LIMIT_OVER_BUDGET_BYTES} else ${FIGURE_SVG_LIMIT_BYTES}
        size > limit && cheap_to_redraw(readLines(path, warn = FALSE))
    }

    svg_args <- function(options) {
        args <- as.list(options$dev.args)
        if (length(args) && all(vapply(args, is.list, NA))) args <- as.list(args[["svg"]])
        args
    }

    get_seed <- function() get0(".Random.seed", globalenv(), inherits = FALSE)
    set_seed <- function(seed) {
        if (!is.null(seed)) assign(".Random.seed", seed, globalenv())
        else if (!is.null(get_seed())) rm(".Random.seed", envir = globalenv())
    }

    draw <- function(plot, device, args) {
        before <- grDevices::dev.cur()
        on.exit(if (before > 1L && before %in% grDevices::dev.list()) grDevices::dev.set(before))
        do.call(device, args)
        opened <- grDevices::dev.cur()
        if (opened == before) stop("no graphics device")
        tryCatch(print(plot), finally = grDevices::dev.off(opened))
    }

    # Evaluate \`use()\` with an empty page open on a device that writes no file.
    on_scratch_page <- function(use) {
        hooks <- c("before.plot.new", "plot.new")
        saved <- lapply(hooks, getHook)
        before <- grDevices::dev.cur()
        for (hook in hooks) setHook(hook, NULL, "replace")
        grDevices::pdf(NULL)
        on.exit({
            grDevices::dev.off()
            if (before > 1L) grDevices::dev.set(before)
            for (i in seq_along(hooks)) setHook(hooks[i], saved[[i]], "replace")
        })
        grDevices::dev.control("enable")
        graphics::par(mar = c(0, 0, 0, 0))
        graphics::plot.new()
        use()
    }

    # R remembers the size of an "M" and can't tell a new png(type = "cairo")
    # from the svg() that was just closed, though their units differ. That
    # moves text and margins, in the PNG or in the next figure. Measuring on a
    # PDF device makes R forget.
    forget_text_size <- function() on_scratch_page(function() graphics::strheight("M"))

    blank <- NULL
    blank_page <- function() {
        if (is.null(blank)) blank <<- on_scratch_page(grDevices::recordPlot)
        blank
    }

    # Replace the SVG at \`path\` with a small one of the same size that holds
    # the plot as a PNG, if that takes fewer than \`max_bytes\`.
    wrap_png <- function(path, plot, options, max_bytes) {
        root <- grep("^<svg [^>]*>$", readLines(path, n = 3L, warn = FALSE), value = TRUE)
        box <- as.numeric(regmatches(root, regexec('viewBox="0 0 ([0-9.]+) ([0-9.]+)"', root))[[1]][2:3])
        if (anyNA(box) || !grepl("xmlns:xlink", root, fixed = TRUE)) return(FALSE)
        files <- c(tempfile(fileext = ".png"), paste0(path, ".tmp"))
        on.exit(unlink(files))
        shared <- svg_args(options)
        shared <- shared[names(shared) %in% c("pointsize", "bg", "family", "antialias", "symbolfamily")]
        forget_text_size()
        on.exit(forget_text_size(), add = TRUE)
        suppressWarnings(suppressMessages(draw(plot, grDevices::png, c(list(filename = files[1],
            width = box[1] / 72, height = box[2] / 72, units = "in", res = 192, type = "cairo"), shared))))
        writeLines(c(
            '<?xml version="1.0" encoding="UTF-8"?>',
            sub("<svg ", '<svg ${RASTER_FIGURE_MARKER}="png" ', root, fixed = TRUE),
            paste0('<image width="', box[1], '" height="', box[2],
                '" preserveAspectRatio="none" xlink:href="', knitr::image_uri(files[1]), '"/>'),
            "</svg>"), files[2])
        file.size(files[2]) < max_bytes && file.rename(files[2], path)
    }

    # Any failure to make the PNG leaves the SVG knitr would have written.
    # Drawing a plot can use random numbers, and later chunks must see the same
    # ones as without this script: as if knitr had drawn the plot once.
    finish <- function(path, plot, options, dots) {
        seed <- get_seed()
        wrap <- function(max_bytes) {
            isTRUE(tryCatch(wrap_png(path, plot, options, max_bytes), error = function(e) FALSE))
        }
        if (dots > 0) {
            # knitr saved a blank page. A dot takes at least 190 bytes of SVG.
            if (!wrap(dots * 190)) {
                set_seed(seed)
                draw(plot, grDevices::svg, c(list(path, width = options$fig.width,
                    height = options$fig.height), svg_args(options)))
            }
        } else if (isTRUE(tryCatch(should_redraw(path), error = function(e) FALSE))) {
            wrap(file.size(path))
            set_seed(seed)
        }
        kept <<- sum(kept, file.size(path), na.rm = TRUE)
    }

    sew_plot <- function(x, options, ...) {
        if (isTRUE(raven_default[[key(options)]]) && identical(options$dev, "svg") &&
            identical(options$fig.ext, "svg") && is.null(options$fig.process) &&
            !identical(options$fig.show, "animate") && !isTRUE(options$fig.showtext) &&
            length(options$fig.width) == 1L && length(options$fig.height) == 1L) {
            plot <- x
            dots <- tryCatch(count_dots(plot), error = function(e) 0)
            # Far over the limit: don't write tens of MB of SVG just to measure it.
            page <- if (dots >= ${CERTAINLY_LARGE_DOTS}) tryCatch(blank_page(), error = function(e) NULL)
            if (is.null(page)) dots <- 0 else x <- page
            chunk <- options
            options$fig.process <- function(.raven_path) {
                finish(.raven_path, plot, chunk, dots)
                .raven_path
            }
        }
        knitr_sew(x, options, ...)
    }

    mark <- "Raven default"
    knitr::opts_hooks$set(dev = function(options) {
        ours <- identical(comment(options$dev), mark)
        assign(key(options), ours, envir = raven_default)
        if (ours) comment(options$dev) <- NULL
        options
    })
    registerS3method("sew", "recordedplot", sew_plot, envir = knitr_ns)
    knitr::opts_chunk$set(dev = \`comment<-\`("svg", mark))
})()
`;
