import * as fs from 'fs/promises';
import * as path from 'path';

export const RAVEN_PROFILE_FILENAME = 'r-profile.R';

export type BuildEnvInputs = {
    profile_path: string;
    session_port: number;
    session_token: string;
    r_session_id: string;
    previous_r_profile_user: string | undefined;
    /** Absolute path to the per-extension data-viewer storage directory.
     *  The R View() override writes its Arrow files here. May be empty
     *  when the data viewer is disabled. */
    data_viewer_dir?: string;
};

export type RavenPlotEnv = {
    R_PROFILE_USER: string;
    RAVEN_ORIGINAL_R_PROFILE_USER: string;
    RAVEN_SESSION_PORT: string;
    RAVEN_SESSION_TOKEN: string;
    RAVEN_R_SESSION_ID: string;
    RAVEN_DATA_VIEWER_DIR: string;
};

export function build_terminal_env(inputs: BuildEnvInputs): RavenPlotEnv {
    return {
        R_PROFILE_USER: inputs.profile_path,
        RAVEN_ORIGINAL_R_PROFILE_USER: inputs.previous_r_profile_user ?? '',
        RAVEN_SESSION_PORT: String(inputs.session_port),
        RAVEN_SESSION_TOKEN: inputs.session_token,
        RAVEN_R_SESSION_ID: inputs.r_session_id,
        RAVEN_DATA_VIEWER_DIR: inputs.data_viewer_dir ?? '',
    };
}

/** Writes the profile, unless it already has this content, and returns its path. */
export async function write_profile_file(
    global_storage_dir: string,
    content: string,
): Promise<string> {
    await fs.mkdir(global_storage_dir, { recursive: true });
    const profile_path = path.join(global_storage_dir, RAVEN_PROFILE_FILENAME);
    if (await fs.readFile(profile_path, 'utf8').catch(() => null) === content) return profile_path;
    const tmp_path = `${profile_path}.tmp.${process.pid}`;
    await fs.writeFile(tmp_path, content, { encoding: 'utf8' });
    try {
        await fs.rename(tmp_path, profile_path);
    } catch (err) {
        await fs.unlink(tmp_path).catch(() => undefined);
        throw err;
    }
    return profile_path;
}

/**
 * Returns the static R source code Raven writes to its bootstrap profile.
 *
 * Content depends only on the extension version, so concurrent regeneration is
 * idempotent within a version. Callers write it at every launch, because a
 * window on another version may have written its own. Per-session state
 * (port/token/session id) is read at runtime from environment variables, not
 * embedded here.
 */
export function generate_profile_source(): string {
    return `# Raven bootstrap profile. Do not edit; regenerated each terminal launch.

# Source the user's original .Rprofile exactly once, before either bridge,
# so neither block needs to gate on profile-loaded state and the data viewer
# block isn't suppressed by a plot-bridge early return.
local({
    .raven_log <- function(msg) message(paste0("Raven: ", msg))
    .raven_orig <- Sys.getenv("RAVEN_ORIGINAL_R_PROFILE_USER")
    .raven_candidate <- if (nzchar(.raven_orig)) {
        .raven_orig
    } else if (file.exists(".Rprofile")) {
        ".Rprofile"
    } else if (file.exists("~/.Rprofile")) {
        path.expand("~/.Rprofile")
    } else {
        ""
    }
    if (nzchar(.raven_candidate) && file.access(.raven_candidate, mode = 4) == 0) {
        tryCatch(sys.source(.raven_candidate, envir = globalenv()),
                  error = function(e) {
                      .raven_log(paste0(
                          "could not source user profile '", .raven_candidate,
                          "': ", conditionMessage(e)
                      ))
                  })
    }
})

# Raven data viewer block — overrides View() in globalenv so the Raven
# extension renders data.frames and matrices in a virtualized webview.
# Independent of the plot bridge: a missing httpgd does not affect this.
local({
    .raven_log <- function(msg) message(paste0("Raven: ", msg))

    .raven_dv_dir <- Sys.getenv("RAVEN_DATA_VIEWER_DIR")
    if (!nzchar(.raven_dv_dir)) {
        # Data viewer is disabled in this terminal — stay silent so users
        # who never opted in don't see the "install arrow" message.
        return(invisible(NULL))
    }
    # The folder holds a full copy of every data frame viewed, so it must be
    # private to this user, as editors/vscode/src/data-viewer/private-dir.ts
    # also checks: created 0700, or an existing folder of this user's set to
    # 0700. A symlink, or a folder of another user's, is refused and left
    # alone. TRUE when the folder is ready. Windows: any real folder.
    .raven_dv_private_dir <- function() {
        d <- .raven_dv_dir
        if (!dir.exists(d)) {
            tryCatch(dir.create(d, recursive = TRUE, showWarnings = FALSE, mode = "0700"),
                     error = function(e) {})
        }
        if (nzchar(Sys.readlink(d))) return(FALSE)
        info <- file.info(d, extra_cols = TRUE)
        if (!isTRUE(info$isdir)) return(FALSE)
        if (.Platform$OS.type != "unix") return(TRUE)
        # This process created its session temp folder, so that folder's
        # owner is the effective user (base R has no getuid()).
        me <- file.info(tempdir(check = TRUE), extra_cols = TRUE)$uid
        if (!isTRUE(info$uid == me)) return(FALSE)
        private <- function() isTRUE(as.integer(file.info(d)$mode) %% 512L == 448L) # 0700
        if (!private()) {
            ok <- tryCatch(Sys.chmod(d, "0700", use_umask = FALSE), error = function(e) FALSE)
            if (!isTRUE(ok) || !private()) return(FALSE)
        }
        TRUE
    }
    .raven_dv_private_dir()

    .raven_session_id <- Sys.getenv("RAVEN_R_SESSION_ID")

    # ----- helpers ---------------------------------------------------------

    # POST body_str; returns the HTTP status, or NA when there was no
    # answer (no session server, or it didn't reply within the timeout).
    .raven_post <- function(path, body_str) {
        port <- as.integer(Sys.getenv("RAVEN_SESSION_PORT"))
        token <- Sys.getenv("RAVEN_SESSION_TOKEN")
        if (is.na(port) || port <= 0L || !nzchar(token)) return(NA_integer_)
        tryCatch({
            con <- socketConnection(host = "127.0.0.1", port = port,
                                     blocking = TRUE, open = "r+b", timeout = 2)
            on.exit(close(con), add = TRUE)
            body_bytes <- charToRaw(body_str)
            hdr <- paste0(
                "POST ", path, " HTTP/1.0\\r\\n",
                "Host: 127.0.0.1\\r\\n",
                "X-Raven-Session-Token: ", token, "\\r\\n",
                "Content-Type: application/json\\r\\n",
                "Content-Length: ", length(body_bytes), "\\r\\n",
                "Connection: close\\r\\n",
                "\\r\\n"
            )
            writeBin(charToRaw(hdr), con)
            writeBin(body_bytes, con)
            flush(con)
            status_line <- readLines(con, n = 1L, warn = FALSE)
            if (length(status_line) == 0L) return(NA_integer_)
            suppressWarnings(as.integer(strsplit(status_line, " ", fixed = TRUE)[[1L]][2L]))
        }, error = function(e) {
            .raven_log(paste0("data viewer POST failed: ", conditionMessage(e)))
            NA_integer_
        })
    }

    # JSON string literal for each element of x (NA -> ""). Escapes the
    # quote, backslash and every control character, and writes all other
    # non-ASCII as \\u escapes (a surrogate pair past U+FFFF), so the body
    # is pure ASCII: valid JSON whatever the text, and a byte length that
    # doesn't depend on the session's encoding. Built from intToUtf8() so
    # the R source needs no backslash escapes inside this template.
    .raven_json_str <- function(x) {
        bs <- intToUtf8(92L)
        q <- intToUtf8(34L)
        named <- c("8" = "b", "9" = "t", "10" = "n", "12" = "f", "13" = "r",
                   "34" = q, "92" = bs)
        one <- function(s) {
            if (is.na(s)) return(paste0(q, q))
            cp <- utf8ToInt(enc2utf8(s))
            if (anyNA(cp)) cp <- utf8ToInt(iconv(s, "", "UTF-8", sub = "?"))
            if (anyNA(cp)) cp <- 63L
            plain <- cp >= 32L & cp < 127L & cp != 34L & cp != 92L
            if (all(plain)) return(paste0(q, intToUtf8(cp), q))
            out <- character(length(cp))
            out[plain] <- intToUtf8(cp[plain], multiple = TRUE)
            key <- as.character(cp)
            nm <- !plain & key %in% names(named)
            out[nm] <- paste0(bs, named[key[nm]])
            u <- !plain & !nm & cp <= 65535L
            out[u] <- sprintf("%su%04x", bs, cp[u])
            a <- !plain & !nm & cp > 65535L
            v <- cp[a] - 65536L
            out[a] <- sprintf("%su%04x%su%04x", bs, 55296L + v %/% 1024L,
                              bs, 56320L + v %% 1024L)
            paste0(q, paste(out, collapse = ""), q)
        }
        x <- as.character(x)
        if (length(x) == 0L) return(paste0(q, q))
        # Whole vectors at once where that is enough, since a factor can have
        # 100,000 levels: first texts with nothing to escape (no quote, no
        # backslash; "[", "]" and "^" are left out only because they sit
        # around it), then the rest of printable ASCII. useBytes: the classes
        # are those bytes, whatever the encoding.
        if (!anyNA(x) && !any(grepl("[^ !#-Z_-~]", x, perl = TRUE, useBytes = TRUE))) {
            return(paste0(q, x, q))
        }
        ascii <- !is.na(x) & !grepl("[^ -~]", x, perl = TRUE, useBytes = TRUE)
        out <- character(length(x))
        esc <- gsub(bs, paste0(bs, bs), x[ascii], fixed = TRUE)
        esc <- gsub(q, paste0(bs, q), esc, fixed = TRUE)
        out[ascii] <- paste0(q, esc, q)
        out[!ascii] <- vapply(x[!ascii], one, character(1L), USE.NAMES = FALSE)
        out
    }

    .raven_truncate_utf8 <- function(s, max_bytes = 1024L) {
        if (length(s) == 0L || is.na(s)) return(s)
        # Treat each element scalar.
        out <- s
        bytes <- nchar(s, type = "bytes")
        too_long <- which(!is.na(bytes) & bytes > max_bytes)
        for (i in too_long) {
            chars <- s[i]
            # Successively shorter substrings until under the byte limit
            # by codepoint count. UTF-8 worst case 4 bytes per char.
            keep <- as.integer(max_bytes / 4L)
            while (keep > 0L && nchar(substr(chars, 1L, keep), type = "bytes") > max_bytes - 3L) {
                keep <- keep - 1L
            }
            out[i] <- paste0(substr(chars, 1L, keep), "\\u2026")
        }
        out
    }

    # Detect non-auto-generated rownames (non-NULL, character, and not the
    # default "1".."N" sequence).
    .raven_meaningful_rownames <- function(x) {
        rn <- rownames(x)
        if (is.null(rn)) return(FALSE)
        n <- nrow(x)
        if (length(rn) != n) return(FALSE)
        any(rn != as.character(seq_len(n)))
    }

    # Name for a materialized rownames column: "rowname", or ".rowname",
    # "..rowname", ... when the frame already has a column by that name.
    .raven_rowname_name <- function(existing) {
        nm <- "rowname"
        while (nm %in% existing) nm <- paste0(".", nm)
        nm
    }

    # Prepend a data frame's explicit row names as a leading character
    # column. .row_names_info(type = 1L) is negative for compact automatic
    # row names, zero for zero-row frames, and positive only for explicit
    # ones, so automatic row names are never materialized (rstudio#1705).
    # Returns list(df, rowname column name or NULL).
    .raven_df_with_rownames <- function(x) {
        if (.row_names_info(x, type = 1L) <= 0L) return(list(x, NULL))
        nm <- .raven_rowname_name(names(x))
        # as.list() keeps each column's attributes (labels, formats,
        # factor levels); .raven_bare_df restamps without coercion.
        cols <- c(stats::setNames(list(as.character(rownames(x))), nm), as.list(x))
        list(.raven_bare_df(cols, nrow(x)), nm)
    }

    # Stamp a named list of equal-length columns as an n-row data.frame
    # WITHOUT data.frame() — a bare class assignment preserves each
    # column's class/attributes (factor levels, haven_labelled labels) so
    # they survive into .raven_encode_col, which data.frame() would coerce
    # away.
    .raven_bare_df <- function(cols, n) {
        class(cols) <- "data.frame"
        attr(cols, "row.names") <- .set_row_names(n)
        cols
    }

    # Build a 1- or 2-column data.frame from an atomic / factor /
    # haven_labelled vector: a leading "name" column when names() is
    # non-NULL, plus a "value" (length 1) / "values" column.
    .raven_vector_to_df <- function(x) {
        n <- length(x)
        cols <- list()
        nm <- names(x)
        if (!is.null(nm)) cols[["name"]] <- as.character(nm)
        cols[[if (n == 1L) "value" else "values"]] <- unname(x)
        .raven_bare_df(cols, n)
    }

    # Is a list element a plain scalar/vector (so a flat list can become a
    # table)? NULL is allowed (→ an all-NA column). Nested lists,
    # data.frames, multi-dimensional objects, and raw are rejected.
    .raven_list_elem_ok <- function(el) {
        is.null(el) ||
            ((is.atomic(el) || is.factor(el) || inherits(el, "haven_labelled")) &&
             is.null(dim(el)) && !is.raw(el))
    }

    # Pad a single scalar/vector element to length n, preserving class.
    # We index with NA for the out-of-range positions rather than
    # over-indexing (el[seq_len(n)]): base vectors and factors NA-pad on
    # over-index, but vctrs/haven_labelled's [ method ERRORS on
    # out-of-bounds subscripts. Indexing existing positions plus NA works
    # for all three and keeps factor levels / haven_labelled labels.
    .raven_pad_to <- function(el, n) {
        if (is.null(el)) return(rep(NA, n))
        idx <- seq_len(n)
        idx[idx > length(el)] <- NA_integer_
        unname(el[idx])
    }

    # Build a data.frame from a flat (non-recursive) list: one column per
    # element, NA-padded to the longest element (see .raven_pad_to). A
    # literal NULL element has no type and becomes a logical NA column.
    # Column names come from names(); blank/NA names are filled "V<i>".
    # Explicit names are authoritative: the "V<i>" placeholders are made
    # unique against them first, so a user's real column named e.g. "V1"
    # keeps its name and the placeholder yields (not the reverse).
    .raven_list_to_df <- function(x) {
        k <- length(x)
        n <- max(c(0L, lengths(x)))
        nm <- names(x)
        if (is.null(nm)) nm <- rep("", k)
        blank <- is.na(nm) | !nzchar(nm)
        if (any(blank)) {
            fill <- make.unique(c(nm[!blank], paste0("V", seq_len(k))))
            nm[blank] <- tail(fill, k)[blank]
        }
        nm <- make.unique(nm)
        cols <- vector("list", k)
        for (i in seq_len(k)) cols[[i]] <- .raven_pad_to(x[[i]], n)
        names(cols) <- nm
        .raven_bare_df(cols, n)
    }

    # Pre-encode one column for arrow:
    # - factor: keep as-is (arrow handles dictionary)
    # - haven_labelled: strip class, keep underlying numeric/character
    # - integer/double/logical/character/Date/POSIXct: keep
    # - list / S4 / complex / raw / unrecognized: a text per element
    #   (.raven_list_cell), 1 KiB-truncated
    .raven_encode_col <- function(col) {
        cls <- class(col)
        if (is.factor(col)) return(col)
        # difftime: the numbers in the column's own units, as R prints them
        # and as its "<drtn unit>" type tag says (arrow would write a
        # Duration in seconds).
        # Labels are kept, as for haven_labelled below.
        if (inherits(col, "difftime")) {
            x <- as.numeric(unclass(col))
            attr(x, "label") <- attr(col, "label", exact = TRUE)
            attr(x, "labels") <- attr(col, "labels", exact = TRUE)
            return(x)
        }
        if ("haven_labelled" %in% cls) {
            x <- unclass(col)
            # exact = TRUE: a bare attr(col, "label") partial-matches the
            # "labels" attribute when there is no variable label, which
            # would stamp a bogus length-2 "label" onto the encoded column.
            attr(x, "label") <- attr(col, "label", exact = TRUE)
            attr(x, "labels") <- attr(col, "labels", exact = TRUE)
            return(x)
        }
        if (is.integer(col) || is.double(col) || is.logical(col) ||
            is.character(col) || inherits(col, "Date") || inherits(col, "POSIXct")) {
            return(col)
        }
        out <- vapply(col, .raven_list_cell, character(1L))
        # A data frame packed into one column: these are its columns, not its
        # rows, so they say nothing about a row.
        if (is.data.frame(col) && nrow(col) != 1L) out[] <- NA_character_
        out
    }

    # What one element of a list column shows. A single value, and anything
    # that format() makes one text of (a formula, an sf geometry), shows that
    # text. The rest shows its type and size as in a tibble, <int [3]> or
    # <tibble [5 x 2]>. NULL is missing.
    #
    # format() is skipped where it is known to give a text per element:
    # it takes milliseconds for a tibble, and nest() makes one per group.
    .raven_list_cell <- function(v) {
        if (is.null(v)) return(NA_character_)
        one_each <- length(v) != 1L && (is.atomic(v) || is.list(v)) &&
            (!is.object(v) ||
             inherits(v, c("factor", "Date", "POSIXt", "difftime", "haven_labelled", "integer64")) ||
             !.raven_has_format_method(v))
        if (!one_each && !is.data.frame(v)) {
            s <- tryCatch({
                if (length(v) == 1L && isTRUE(is.na(v)[1L])) return(NA_character_)
                format(v)
            }, error = function(e) NULL)
            if (is.character(s) && length(s) == 1L) return(.raven_truncate_utf8(s)[1L])
        }
        if (!is.object(v)) return(.raven_shape_tag(v))
        tryCatch(.raven_truncate_utf8(.raven_shape_tag(v)), error = function(e) NA_character_)
    }

    .raven_has_format_method <- function(v) {
        any(vapply(class(v), function(k) {
            !is.null(utils::getS3method("format", k, optional = TRUE))
        }, logical(1L)))
    }

    # An object's type and size as a tibble shows them in a list column. One
    # that isn't a vector or a table (a model, a function) has no size.
    .raven_shape_tag <- function(v) {
        if (is.function(v)) return("<fn>")
        type <- if (is.atomic(v) && !is.object(v)) {
            switch(typeof(v), integer = "int", double = "dbl", character = "chr", logical = "lgl",
                   complex = "cpl", typeof(v))
        } else if (is.atomic(v) || inherits(v, "POSIXt")) {
            tag <- .raven_type_tag(v)
            substr(tag, 2L, nchar(tag) - 1L)
        } else {
            cls <- if (is.object(v)) c(setdiff(class(v), "AsIs"), typeof(v)) else typeof(v)
            if (is.data.frame(v)) {
                switch(cls[[1L]], tbl_df = "tibble", data.table = "dt", data.frame = "df", cls[[1L]])
            } else if (is.list(v) && (cls[[1L]] == "list" || inherits(v, "list"))) {
                if (is.null(names(v))) "list" else "named list"
            } else {
                return(paste0("<", cls[[1L]], ">"))
            }
        }
        size <- if (is.null(dim(v))) length(v) else dim(v)
        if (any(size >= 1000L)) {
            size <- format(size, big.mark = ",", decimal.mark = ".", trim = TRUE, scientific = FALSE)
        }
        paste0("<", type, " [", paste(size, collapse = " \\u00d7 "), "]>")
    }

    .raven_value_labels_json <- function(col) {
        if (is.factor(col)) {
            lv <- levels(col)
            if (length(lv) == 0L) return("")
            # 1-based codes mapped to level strings (matches as.integer(factor))
            entries <- paste0("\\"", seq_along(lv), "\\":", .raven_json_str(lv))
            return(paste0("{", paste(entries, collapse = ","), "}"))
        }
        # exact = TRUE so a "label" / "labelsomething" attribute can't
        # partial-match where an exact "labels" is absent.
        labs <- attr(col, "labels", exact = TRUE)
        if (is.null(labs)) labs <- attr(col, "value.labels", exact = TRUE)
        if (is.null(labs) || is.null(names(labs))) return("")
        entries <- vapply(seq_along(labs), function(i) {
            key <- as.character(labs[[i]])
            paste0(.raven_json_str(key), ":", .raven_json_str(names(labs)[[i]]))
        }, character(1L))
        paste0("{", paste(entries, collapse = ","), "}")
    }

    .raven_field_metadata <- function(name, col) {
        md <- list()
        # exact = TRUE: without it, attr(col, "label") partial-matches the
        # "labels" (value-label) attribute on a haven_labelled column that
        # has no variable label, returning a length-2 vector that then
        # breaks the && below. The length(lbl) == 1L guard is belt-and-
        # suspenders against a non-standard multi-element "label" attribute
        # (same hazard guarded in the format.* loop below).
        lbl <- attr(col, "label", exact = TRUE)
        if (!is.null(lbl) && length(lbl) == 1L && nzchar(as.character(lbl))) {
            md[["raven.variable_label"]] <- as.character(lbl)
        }
        vlj <- .raven_value_labels_json(col)
        if (nzchar(vlj)) md[["raven.value_labels"]] <- vlj
        oc <- paste(class(col), collapse = "/")
        if (nzchar(oc)) md[["raven.original_class"]] <- oc
        # Source-file format string. Try Stata, SAS (haven::read_xpt),
        # SPSS (haven::read_sav) in that order; the first non-empty wins.
        # Used downstream to detect integer-formatted Float columns
        # (e.g. SAS "F8.0" — stored as double, intended as integer).
        for (attr_nm in c("format.stata", "format.sas", "format.spss")) {
            # exact = TRUE + the length(fmt) == 1L guard: attr_nm is a
            # variable, so partial matching is live; a partial match could
            # return a length>1 vector and turn the nzchar() check into a
            # length>1 condition (a hard error in the && on R >= 4.4).
            fmt <- attr(col, attr_nm, exact = TRUE)
            if (!is.null(fmt) && length(fmt) == 1L && nzchar(as.character(fmt))) {
                md[["raven.format"]] <- as.character(fmt)
                break
            }
        }
        md
    }

    # pillar-style type tag from the column's R class, taken BEFORE
    # .raven_encode_col strips haven_labelled / stringifies list columns.
    # Value-labelled columns (haven_labelled, or a "labels" /
    # "value.labels" attribute) get a "+lbl" suffix on dbl/int/chr.
    .raven_type_tag <- function(col) {
        if (is.factor(col)) return(if (is.ordered(col)) "<ord>" else "<fct>")
        base <- if (inherits(col, "POSIXt")) "dttm"
            else if (inherits(col, "Date")) "date"
            else if (inherits(col, "difftime")) paste("drtn", units(col))
            else if (is.list(col)) "list"
            else if (is.complex(col)) "cpl"
            else if (is.logical(col)) "lgl"
            else if (is.integer(col)) "int"
            else if (is.double(col)) "dbl"
            else if (is.character(col)) "chr"
            else class(col)[[1L]]
        labelled <- inherits(col, "haven_labelled") ||
            !is.null(attr(col, "labels", exact = TRUE)) ||
            !is.null(attr(col, "value.labels", exact = TRUE))
        if (labelled && base %in% c("dbl", "int", "chr")) base <- paste0(base, "+lbl")
        paste0("<", base, ">")
    }

    # Fewest fractional-second digits (0, 3 or 6) that show every value of
    # a POSIXct / difftime column exactly. One vectorized pass over integer
    # microseconds: 0.1 s isn't exactly representable as a double, so
    # testing x %% 1 directly would misreport. NULL for other classes.
    .raven_subsecond_digits <- function(col) {
        x <- if (inherits(col, "POSIXct")) {
            as.numeric(unclass(col))
        } else if (inherits(col, "difftime")) {
            as.numeric(col, units = "secs")
        } else {
            return(NULL)
        }
        x <- x[is.finite(x)]
        if (length(x) == 0L) return(0L)
        us <- round(x * 1e6) %% 1e6
        if (all(us == 0)) 0L else if (all(us %% 1000 == 0)) 3L else 6L
    }

    # Estimated decoded bytes per row of an ENCODED frame: fixed-width
    # columns count their Arrow width; character columns count 4 bytes of
    # offset plus the mean byte length of up to 1,000 evenly spaced
    # values (no RNG, so .Random.seed is untouched).
    .raven_row_bytes <- function(df) {
        n <- nrow(df)
        idx <- if (n > 1000L) unique(as.integer(round(seq(1, n, length.out = 1000L)))) else seq_len(n)
        total <- 0
        for (i in seq_along(df)) {
            col <- df[[i]]
            total <- total + if (is.factor(col) || is.integer(col) || inherits(col, "Date")) {
                4
            } else if (is.logical(col)) {
                1
            } else if (is.character(col)) {
                s <- col[idx]
                s <- s[!is.na(s)]
                4 + if (length(s) > 0L) mean(nchar(s, type = "bytes")) else 0
            } else {
                8
            }
        }
        total
    }

    # Rows per record batch: max(1024, min(65536, 2^21 %/% w)) with w the
    # estimated bytes per row / 8. Targets ~16 MB per decoded batch; it is
    # not a bound (skewed strings can exceed it), the reader's byte-bounded
    # caches are.
    .raven_chunk_rows <- function(df) {
        w <- max(1, .raven_row_bytes(df) / 8)
        as.integer(max(1024, min(65536, floor(2^21 / w))))
    }

    # Zone R displays POSIXct in when a column has no tzone: Sys.timezone(),
    # then TZ, then UTC.
    .raven_session_tz <- function() {
        tz <- tryCatch(Sys.timezone(), error = function(e) NA_character_)
        if (is.null(tz) || length(tz) != 1L || is.na(tz) || !nzchar(tz)) tz <- Sys.getenv("TZ")
        if (!nzchar(tz)) tz <- "UTC"
        tz
    }

    # Write an encoded frame as an uncompressed Arrow IPC file. Schema
    # metadata the JS reader relies on:
    # - raven.nrow / raven.chunk_rows: batch geometry. Every batch has
    #   exactly chunk_rows rows except the last, so the reader computes
    #   batch starts without reading headers (it verifies the footer's
    #   block count and the last batch's length, and falls back to parsing
    #   headers when either check fails).
    # - raven.session_tz: the session zone for POSIXct without a tzone.
    # - raven.fields: per-column metadata as one JSON object keyed by
    #   column name (see below), or, when names repeat or are empty,
    #   raven.fields_by_position: a JSON array with one object per column,
    #   merged with extra_field_md (type tags, subsecond digits) computed
    #   from the pre-encode columns.
    .raven_write_arrow <- function(df, file_path, schema_md = list(), extra_field_md = list()) {
        # Per-field metadata isn't settable through the public R arrow API
        # (Field$create's metadata arg raises "metadata= is currently
        # ignored" through 2025-era versions). Encode per-field metadata
        # as a single JSON blob attached to the schema-level KV metadata
        # under the key "raven.fields"; the JS reader unpacks it into
        # ColumnSchema fields.
        tbl <- arrow::arrow_table(df)
        # By position: a name reaches only the first of two columns that
        # share it, and no column at all when it is empty.
        # extra_field_md is a list by position too.
        per_field <- vector("list", length(df))
        for (i in seq_along(df)) {
            md <- .raven_field_metadata(names(df)[[i]], df[[i]])
            # extra_field_md (from the columns before encoding) wins.
            extra <- if (i <= length(extra_field_md)) extra_field_md[[i]] else NULL
            for (k in names(extra)) md[[k]] <- extra[[k]]
            if (length(md) > 0L) per_field[[i]] <- md
        }
        chunk_rows <- .raven_chunk_rows(df)
        meta <- as.list(schema_md)
        meta[["raven.nrow"]] <- format(nrow(df), scientific = FALSE)
        meta[["raven.chunk_rows"]] <- as.character(chunk_rows)
        meta[["raven.session_tz"]] <- .raven_session_tz()
        field_json <- function(fld) {
            if (length(fld) == 0L) return("{}")
            values <- vapply(fld, as.character, character(1L))
            paste0("{", paste0(.raven_json_str(names(fld)), ":", .raven_json_str(values), collapse = ","), "}")
        }
        nms <- names(df)
        if (anyDuplicated(nms) > 0L || any(!nzchar(nms))) {
            # Names can't key the map: one object per column, in order.
            meta[["raven.fields_by_position"]] <- paste0(
                "[", paste(vapply(per_field, field_json, character(1L)), collapse = ","), "]")
        } else {
            keep <- which(lengths(per_field) > 0L)
            if (length(keep) > 0L) {
                entries <- paste0(.raven_json_str(nms[keep]), ":",
                                  vapply(per_field[keep], field_json, character(1L)))
                meta[["raven.fields"]] <- paste0("{", paste(entries, collapse = ","), "}")
            }
        }
        tbl <- tbl$ReplaceSchemaMetadata(meta)
        # Readable only by this user, whatever the umask: created empty and
        # set to 0600 first, then written in place.
        if (.Platform$OS.type == "unix") {
            if (!file.create(file_path, showWarnings = FALSE) ||
                !isTRUE(Sys.chmod(file_path, "0600", use_umask = FALSE))) {
                stop("cannot create ", file_path, call. = FALSE)
            }
        }
        # apache-arrow JS does not ship LZ4/Zstd codecs, so write uncompressed.
        # Random access by byte offset needs it uncompressed too.
        arrow::write_feather(tbl, file_path, chunk_size = chunk_rows, compression = "uncompressed")
    }

    # Per-view file-name counter. File names must be unique without
    # sample.int(): viewing data must never advance .Random.seed.
    .raven_view_seq <- 0L

    .raven_view <- function(x, title) {
        if (!requireNamespace("arrow", quietly = TRUE)) {
            msg <- "Raven data viewer requires the 'arrow' package. Install with: install.packages(\\"arrow\\")"
            warning(msg, call. = FALSE)
            .raven_post("/data-viewer-warning", paste0(
                "{",
                "\\"sessionId\\":", .raven_json_str(.raven_session_id), ",",
                "\\"reason\\":\\"missing-arrow\\",",
                "\\"message\\":", .raven_json_str(msg),
                "}"
            ))
            return(invisible(NULL))
        }
        # Resolve panel name.
        panel_name <- if (!missing(title) && !is.null(title)) {
            as.character(title)[[1L]]
        } else {
            s <- tryCatch(deparse1(substitute(x), collapse = " "),
                          error = function(e) "View")
            if (nchar(s, type = "bytes") > 256L) {
                # truncate_utf8 already appends a single "…" when it cuts.
                s <- .raven_truncate_utf8(s, 256L)
            }
            s
        }
        if (length(panel_name) != 1L || is.na(panel_name) || !nzchar(panel_name)) {
            panel_name <- "View"
        }
        # The expression itself, untruncated, as R source that evaluates to
        # x (Copy as R code and Refresh re-evaluate it): backtick = TRUE
        # quotes a non-syntactic name such as \`my table\`, which deparse
        # leaves bare when x is a symbol, and deparse's lines are joined
        # with newlines because a multi-line call (local({ a <- 1; a }))
        # doesn't parse joined with spaces. Dropped below if the request
        # would not fit.
        expr_text <- tryCatch(deparse1(substitute(x), collapse = "\n", backtick = TRUE),
                              error = function(e) "")
        # Refresh re-runs the expression at the console prompt, in the
        # global environment. Called from any other frame (a function,
        # local(), with(), a magrittr pipe's \`.\`), it may name a different
        # object there, so send none: Refresh and Copy as R code then say
        # there is no expression. Sourced code and |> run in globalenv.
        if (!identical(parent.frame(), globalenv())) expr_text <- ""

        # Type dispatch: matrix and data.frame are tested first (a
        # data.frame is also a list). Then an atomic / factor /
        # haven_labelled vector OR a 1-D array — the !is.null(x) guard
        # matters because is.atomic(NULL) is TRUE on R < 4.4; the
        # length(dim(x)) <= 1L guard admits plain vectors (dim NULL ->
        # length 0) and 1-D arrays (dim length 1) while excluding the
        # length-2 dim of a matrix and the length->=3 dim of a higher
        # array; and !is.raw(x) excludes raw (no NA for ragged-list
        # padding). Then a list (flat -> rendered; empty or non-flat ->
        # a content-specific error naming the offending element). Then a
        # >2-D array (a dimensionality error). Anything else errors with
        # the Positron-style class message.
        rowname_col <- NULL
        source_kind <- if (is.matrix(x)) "matrix"
            else if (is.data.frame(x)) "data.frame"
            else if (is.list(x)) "list"
            else "vector"
        df <- if (is.matrix(x)) {
            d <- as.data.frame(x, stringsAsFactors = FALSE)
            rownames(d) <- NULL
            if (.raven_meaningful_rownames(x)) {
                rowname_col <- .raven_rowname_name(names(d))
                cols <- c(stats::setNames(list(as.character(rownames(x))), rowname_col), as.list(d))
                d <- .raven_bare_df(cols, nrow(d))
            }
            d
        } else if (is.data.frame(x)) {
            with_rn <- .raven_df_with_rownames(x)
            rowname_col <- with_rn[[2L]]
            with_rn[[1L]]
        } else if (!is.null(x) && length(dim(x)) <= 1L && !is.raw(x) &&
                   (is.atomic(x) || is.factor(x) || inherits(x, "haven_labelled"))) {
            if (length(dim(x)) == 1L) {
                # 1-D array: render it as a vector. Carry dimnames[[1]]
                # over to names() first, then drop dim (which also drops
                # dimnames) -- this preserves the underlying type and any
                # non-dim attributes (factor levels, haven_labelled
                # labels), unlike as.vector(). unname()/names() in
                # .raven_vector_to_df otherwise trips over a leftover dim.
                dn <- dimnames(x)
                dim(x) <- NULL
                if (!is.null(dn)) names(x) <- dn[[1L]]
            }
            .raven_vector_to_df(x)
        } else if (is.list(x)) {
            # data.frames are caught above, so this is a non-data.frame
            # list. A flat list renders; otherwise stop with a reason.
            if (length(x) == 0L) {
                stop("Can't \`View()\` an empty list.", call. = FALSE)
            }
            ok <- vapply(x, .raven_list_elem_ok, logical(1L))
            if (!all(ok)) {
                i <- which(!ok)[[1L]]
                nm <- names(x)
                # !is.null(nm) must come first: nm[[i]] errors on a
                # fully-unnamed list (names() is NULL). A blank, NA, or
                # backtick-containing name (which would break the
                # backtick quoting below) falls through to the
                # unambiguous positional "element <i>".
                label <- if (!is.null(nm) && !is.na(nm[[i]]) && nzchar(nm[[i]]) &&
                             !grepl("\`", nm[[i]], fixed = TRUE)) {
                    paste0("element \`", nm[[i]], "\`")
                } else {
                    paste0("element ", i)
                }
                stop("Can't \`View()\` this list: ", label, " has class \`",
                     paste(class(x[[i]]), collapse = "/"),
                     "\`. Only flat lists (every element a vector) are supported.",
                     call. = FALSE)
            }
            .raven_list_to_df(x)
        } else if (is.array(x) && length(dim(x)) > 2L) {
            # is.array tests the dim attribute (admits base arrays and
            # tables, excludes S4 objects whose dim() is only a method).
            stop("Can't \`View()\` an array with ", length(dim(x)),
                 " dimensions; the data viewer shows 2-dimensional tables only.",
                 call. = FALSE)
        } else {
            stop("Can't \`View()\` an object of class \`",
                 paste(class(x), collapse = "/"), "\`", call. = FALSE)
        }
        # Class-derived metadata comes from the columns as the user has
        # them; encoding below strips haven_labelled and stringifies lists.
        # By position throughout: names can repeat or be empty.
        extra_md <- vector("list", length(df))
        for (i in seq_along(df)) {
            col <- df[[i]]
            md <- list("raven.type_tag" = .raven_type_tag(col))
            # Encoding turns a difftime into a plain number; keep its class.
            if (inherits(col, "difftime")) {
                md[["raven.original_class"]] <- paste(class(col), collapse = "/")
            }
            ssd <- .raven_subsecond_digits(col)
            if (!is.null(ssd)) md[["raven.subsecond_digits"]] <- as.character(ssd)
            if (identical(names(df)[[i]], rowname_col)) md[["raven.rowname"]] <- "true"
            extra_md[[i]] <- md
        }
        # Pre-encode every column, in a plain list: assigning into a grouped
        # tibble regroups all its rows, once per column.
        nr <- nrow(df)
        cols <- lapply(as.list(df), .raven_encode_col)
        # Only a data frame packed into one column gives another length. The
        # frame's own assignment recycles it or stops.
        for (i in which(vapply(cols, NROW, integer(1L)) != nr)) {
            df[[i]] <- cols[[i]]
            cols[[i]] <- df[[i]]
        }
        df <- .raven_bare_df(cols, nr)

        .raven_view_seq <<- .raven_view_seq + 1L
        path <- file.path(.raven_dv_dir,
                           paste0(.raven_session_id, "-",
                                   format(as.numeric(Sys.time()) * 1e6, scientific = FALSE),
                                   "-", Sys.getpid(), "-", .raven_view_seq, ".arrow"))

        # The session server refuses a body over 64 KiB (MAX_BODY_BYTES in
        # r-session-server/index.ts), so the budget is the whole encoded
        # request. An expression that doesn't fit is dropped (the viewer
        # opens without Copy as R code and Refresh), then an over-long
        # title is truncated; the viewer itself is never lost to size.
        # Built before the file is written, so nothing is left behind.
        make_body <- function(expr, name) paste0(
            "{",
            "\\"sessionId\\":", .raven_json_str(.raven_session_id), ",",
            "\\"panelName\\":", .raven_json_str(name), ",",
            "\\"expression\\":", .raven_json_str(expr), ",",
            "\\"sourceKind\\":", .raven_json_str(source_kind), ",",
            "\\"filePath\\":", .raven_json_str(path), ",",
            "\\"nrow\\":", as.character(nr),
            "}"
        )
        max_body <- 65536L
        body <- make_body(expr_text, panel_name)
        if (nchar(body, type = "bytes") > max_body) body <- make_body("", panel_name)
        if (nchar(body, type = "bytes") > max_body) {
            body <- make_body("", .raven_truncate_utf8(panel_name, 256L))
        }

        if (!.raven_dv_private_dir()) {
            stop("the data viewer folder ", .raven_dv_dir, " is not private to you ",
                 "(it is a symlink, or another user's), so View() does not write there",
                 call. = FALSE)
        }
        tryCatch(
            .raven_write_arrow(df, path, extra_field_md = extra_md),
            error = function(e) {
                stop("data viewer write failed: ", conditionMessage(e), call. = FALSE)
            })

        status <- .raven_post("/view-data", body)
        if (!is.na(status) && (status < 200L || status > 299L)) {
            # Refused: nothing will ever read the file.
            unlink(path)
            .raven_log(paste0("the data viewer refused this View() (HTTP ", status, ")"))
        }
        invisible(NULL)
    }

    assign("View", .raven_view, envir = globalenv())
})

# Plot bridge block — depends on httpgd. Independent of the data viewer
# block above; if httpgd is missing, View() still works.
# Skip entirely in non-interactive R processes (e.g. R CMD INSTALL subprocesses
# spawned by install.packages): those inherit R_PROFILE_USER but must not load
# or lock the httpgd namespace.
local({
    if (!interactive()) return(invisible(NULL))
    .raven_log <- function(msg) {
        message(paste0("Raven: ", msg))
    }

    # With wait = TRUE, waits for the answer (at most the 2 s timeout) and
    # returns whether the extension took the request.
    .raven_post <- function(path, body_str, wait = FALSE) {
        port <- as.integer(Sys.getenv("RAVEN_SESSION_PORT"))
        token <- Sys.getenv("RAVEN_SESSION_TOKEN")
        if (is.na(port) || port <= 0L || !nzchar(token)) {
            return(invisible(FALSE))
        }
        tryCatch({
            con <- socketConnection(host = "127.0.0.1", port = port,
                                     blocking = TRUE, open = "r+b",
                                     timeout = 2)
            on.exit(close(con), add = TRUE)
            body_bytes <- charToRaw(body_str)
            hdr <- paste0(
                "POST ", path, " HTTP/1.0\\r\\n",
                "Host: 127.0.0.1\\r\\n",
                "X-Raven-Session-Token: ", token, "\\r\\n",
                "Content-Type: application/json\\r\\n",
                "Content-Length: ", length(body_bytes), "\\r\\n",
                "Connection: close\\r\\n",
                "\\r\\n"
            )
            writeBin(charToRaw(hdr), con)
            writeBin(body_bytes, con)
            flush(con)
            invisible(!wait || isTRUE(grepl(" 200 ", readLines(con, n = 1L, warn = FALSE), fixed = TRUE)))
        }, error = function(e) {
            .raven_log(paste0("session POST failed: ", conditionMessage(e)))
            invisible(FALSE)
        })
    }

    # JSON string literal for each element of x (NA -> ""). Escapes the
    # quote, backslash and every control character, and writes all other
    # non-ASCII as \\u escapes (a surrogate pair past U+FFFF), so the body
    # is pure ASCII: valid JSON whatever the text, and a byte length that
    # doesn't depend on the session's encoding. Built from intToUtf8() so
    # the R source needs no backslash escapes inside this template.
    .raven_json_str <- function(x) {
        bs <- intToUtf8(92L)
        q <- intToUtf8(34L)
        named <- c("8" = "b", "9" = "t", "10" = "n", "12" = "f", "13" = "r",
                   "34" = q, "92" = bs)
        one <- function(s) {
            if (is.na(s)) return(paste0(q, q))
            cp <- utf8ToInt(enc2utf8(s))
            if (anyNA(cp)) cp <- utf8ToInt(iconv(s, "", "UTF-8", sub = "?"))
            if (anyNA(cp)) cp <- 63L
            plain <- cp >= 32L & cp < 127L & cp != 34L & cp != 92L
            if (all(plain)) return(paste0(q, intToUtf8(cp), q))
            out <- character(length(cp))
            out[plain] <- intToUtf8(cp[plain], multiple = TRUE)
            key <- as.character(cp)
            nm <- !plain & key %in% names(named)
            out[nm] <- paste0(bs, named[key[nm]])
            u <- !plain & !nm & cp <= 65535L
            out[u] <- sprintf("%su%04x", bs, cp[u])
            a <- !plain & !nm & cp > 65535L
            v <- cp[a] - 65536L
            out[a] <- sprintf("%su%04x%su%04x", bs, 55296L + v %/% 1024L,
                              bs, 56320L + v %% 1024L)
            paste0(q, paste(out, collapse = ""), q)
        }
        x <- as.character(x)
        if (length(x) == 0L) return(paste0(q, q))
        vapply(x, one, character(1L), USE.NAMES = FALSE)
    }

    # The current device when it is unigd's (the device httpgd draws on), else
    # NULL. Before httpgd 3.0, hgd_details() and hgd_url() read any device as
    # if it were unigd's, so calling them while pdf(), png() or another device
    # is current crashes R and the user loses the workspace. Every httpgd or
    # unigd call here that takes a device must pass the one this returns.
    .raven_unigd_device <- function() {
        dev <- grDevices::dev.cur()
        if (identical(names(dev), "unigd")) dev else NULL
    }

    # The host, port and token of the current device's httpgd server, or NULL
    # when it has none (another kind of device, or a plain unigd::ugd()).
    .raven_httpgd_details <- function() {
        dev <- .raven_unigd_device()
        if (is.null(dev)) return(NULL)
        tryCatch(httpgd::hgd_details(dev)[c("host", "port", "token")], error = function(e) NULL)
    }

    # Tells the extension which httpgd server has this session's plots.
    .raven_post_session_ready <- function(session_id, details, wait = FALSE) {
        .raven_post("/session-ready", paste0(
            "{",
            "\\"sessionId\\":", .raven_json_str(session_id), ",",
            "\\"httpgdHost\\":", .raven_json_str(as.character(details$host)), ",",
            "\\"httpgdPort\\":", as.integer(details$port), ",",
            "\\"httpgdToken\\":", .raven_json_str(as.character(details$token)),
            "}"
        ), wait)
    }

    # 2. Start httpgd device, post session-ready, and register the
    #    plot-available callback. Factored out so it can be called both at
    #    startup and by the retry callback after install.packages("httpgd").
    .raven_init_httpgd <- function() {
        # Every unigd release so far has ugd_id(). Without it there is no safe
        # way to see new plots, so leave plots on R's default device.
        if (is.null(tryCatch(unigd::ugd_id, error = function(e) NULL))) {
            .raven_log("R plots won't show in VS Code: the installed unigd package has no ugd_id()")
            return(invisible(NULL))
        }

        # The viewer's page has another origin than httpgd, so it can load
        # plots only when httpgd sends CORS headers. httpgd 3 does so only on
        # request; httpgd 2 always does. Every request needs the token either
        # way. The option is for a device the user opens later with hgd().
        if (is.null(getOption("httpgd.cors"))) options(httpgd.cors = TRUE)
        tryCatch({
            httpgd::hgd(host = "127.0.0.1", port = 0, cors = TRUE, token = TRUE, silent = TRUE)
        }, error = function(e) {
            .raven_log(paste0("could not start httpgd: ", conditionMessage(e)))
        })

        # If hgd() failed, a device opened by the user's profile can be current.
        .raven_details <- .raven_httpgd_details()
        if (is.null(.raven_details)) {
            .raven_log("httpgd_details() unavailable; aborting plot bridge")
            return(invisible(NULL))
        }

        .raven_session_id <- Sys.getenv("RAVEN_R_SESSION_ID")
        if (!nzchar(.raven_session_id)) return(invisible(NULL))

        # 3. POST session-ready.
        .raven_post_session_ready(.raven_session_id, .raven_details)

        # 4. addTaskCallback to push plot-available on state changes. It runs
        #    after every top-level command, so it must be cheap and must never
        #    crash R:
        #    - It reads the counters in process. A GET of httpgd's /state goes
        #      through http_proxy even for 127.0.0.1: an unreachable proxy held
        #      each command for 60 s, and a reachable one saw httpgd's token.
        #    - It calls ugd_id(state = TRUE), not ugd_state(). The counters are
        #      the same, but before unigd 1.0 ugd_state() also returns a string
        #      the garbage collector may already have freed.
        #    - It looks up unigd:: on every call. A saved function would point
        #      at unmapped native code once the user unloads the package.
        #    A device opened later, as in dev.off() and then hgd(), has its own
        #    server, and counts from 0 again. The extension hears of it with
        #    the device's first plot. It must have handled that before the
        #    plot-available, or it would ask the old server for the plot.
        .raven_seen <- .raven_details
        .raven_state <- list(hsize = -1L, upid = -1L)
        addTaskCallback(function(...) {
            tryCatch({
                dev <- .raven_unigd_device()
                details <- .raven_httpgd_details()
                state <- if (!is.null(details)) unigd::ugd_id(which = dev, state = TRUE)$state
                if (!is.null(details) && !identical(details, .raven_seen)) {
                    .raven_seen <<- details
                    .raven_state <<- list(hsize = -1L, upid = -1L)
                }
                hsize <- as.integer(state$hsize)
                upid  <- as.integer(state$upid)
                if (length(hsize) == 1L && length(upid) == 1L &&
                    !is.na(hsize) && !is.na(upid) &&
                    (hsize != .raven_state$hsize || upid != .raven_state$upid)) {
                    .raven_state$hsize <<- hsize
                    .raven_state$upid  <<- upid
                    if (hsize > 0L && !identical(details, .raven_details) &&
                        .raven_post_session_ready(.raven_session_id, details, wait = TRUE)) {
                        .raven_details <<- details
                    }
                    if (hsize > 0L && identical(details, .raven_details)) {
                        .raven_post("/plot-available", paste0(
                            "{",
                            "\\"sessionId\\":", .raven_json_str(.raven_session_id), ",",
                            "\\"hsize\\":", hsize, ",",
                            "\\"upid\\":", upid,
                            "}"
                        ))
                    }
                }
            }, error = function(e) {
                .raven_log(paste0("plot-available callback error: ", conditionMessage(e)))
            })
            TRUE
        }, name = "raven-plot-bridge")

        invisible(NULL)
    }

    # Helper: defer the VS Code popup to the user's first plot attempt, and
    # warn on every subsequent plot until httpgd is installed. Combines:
    #   - A permanent PDF fallback in options(device=) so plot() never errors
    #     with "no active device" — output is discarded since there's no UI
    #     to render to until httpgd is available.
    #   - Hooks on plot.new and grid.newpage so the warning fires on every
    #     plot (base R + grid/ggplot2), not just the first.
    # The VS Code popup is posted only on the first plot to avoid stacking
    # notifications. Both the hook and the popup self-disable once httpgd
    # becomes available, so installing it mid-session doesn't require a
    # restart.
    .raven_deferred_warn <- function(msg, reason) {
        .raven_original_device <- getOption("device")
        options(device = function() {
            try(grDevices::pdf(tempfile(fileext = ".pdf")), silent = TRUE)
        })
        .raven_first_plot <- TRUE
        .raven_warn_hook <- function(...) {
            # Once httpgd is available, become a no-op so plots flow through
            # to the VS Code panel normally.
            if (requireNamespace("httpgd", quietly = TRUE) &&
                utils::packageVersion("httpgd") >= "2.0.2") {
                return(invisible(NULL))
            }
            if (.raven_first_plot) {
                .raven_post("/plot-warning", paste0(
                    "{",
                    "\\"sessionId\\":", .raven_json_str(Sys.getenv("RAVEN_R_SESSION_ID")), ",",
                    "\\"reason\\":", .raven_json_str(reason), ",",
                    "\\"message\\":", .raven_json_str(msg),
                    "}"
                ))
                .raven_first_plot <<- FALSE
            }
            warning(msg, call. = FALSE)
        }
        setHook("plot.new", .raven_warn_hook)
        setHook("grid.newpage", .raven_warn_hook)
        .raven_original_device
    }

    .raven_register_httpgd_retry <- function(.raven_original_device) {
        # Retry after each R expression: initialize the plot bridge as soon as
        # httpgd is available and new enough (e.g. after install.packages("httpgd")).
        addTaskCallback(function(...) {
            if (!requireNamespace("httpgd", quietly = TRUE)) return(TRUE)
            if (!(utils::packageVersion("httpgd") >= "2.0.2")) return(TRUE)
            # Remove the device wrapper now that httpgd is ready.
            options(device = .raven_original_device)
            .raven_init_httpgd()
            FALSE
        }, name = "raven-httpgd-pending")
    }

    # 5. Verify httpgd >= 2.0.2 is available.
    if (!requireNamespace("httpgd", quietly = TRUE)) {
        # Console: full context. Popup: short enough to fit on one VS Code
        # notification line without the user needing to expand it.
        .raven_log("To view R plots in VS Code, install the httpgd package: install.packages(\\"httpgd\\")")
        # Show the VS Code popup only when the user first tries to plot, not at
        # session start, to avoid overwhelming new users during setup.
        .raven_original_device <- .raven_deferred_warn(
            "To view R plots in VS Code: install.packages(\\"httpgd\\")", "missing-httpgd")
        .raven_register_httpgd_retry(.raven_original_device)
        return(invisible(NULL))
    }
    if (!(utils::packageVersion("httpgd") >= "2.0.2")) {
        .raven_log(paste0(
            "To view R plots in VS Code, update httpgd to >= 2.0.2 (installed: ",
            as.character(utils::packageVersion("httpgd")), "): install.packages(\\"httpgd\\")"
        ))
        .raven_original_device <- .raven_deferred_warn(
            "To view R plots in VS Code, update httpgd: install.packages(\\"httpgd\\")", "outdated-httpgd")
        .raven_register_httpgd_retry(.raven_original_device)
        return(invisible(NULL))
    }

    .raven_init_httpgd()
    invisible(NULL)
})
`;
}
