# Raven console helpers. Evaluated once at startup into a private environment
# that is attached nowhere; the console calls these functions through its C
# shim. Every entry point catches its own errors so the shim's last-resort
# jump guard is never the normal error path.
#
# The functions close over an environment whose parent is base, so a user's
# own `get` or `search` can't shadow what they call.
base::local(envir = base::new.env(parent = base::baseenv()), {
    env <- new.env(parent = baseenv())

    # Completion for the text left of the cursor. Returns c(token, candidates):
    # `token` is the suffix of `line` the candidates replace. `same` is "same"
    # when no R code can have run since the last call (see `kept`).
    env$complete <- function(line, same = "") {
        # First, because the caller says it once, whatever happens below.
        if (!identical(same, "same")) seen <<- NULL
        tryCatch({
            pkg <- regmatches(line, regexec(
                "(?:library|require|requireNamespace|loadNamespace)\\(\\s*['\"]?([A-Za-z0-9._]*)$",
                line, perl = TRUE))[[1L]]
            if (length(pkg) == 2L) {
                tok <- pkg[[2L]]
                all <- env$installed_packages()
                return(c(tok, all[startsWith(all, tok)]))
            }
            utils:::.assignLinebuffer(line)
            utils:::.assignEnd(nchar(line, type = "chars"))
            token <- utils:::.guessTokenFromLine()
            complete_token()
            c(token, utils:::.retrieveCompletions())
        }, error = function(e) character(), interrupt = function(e) character())
    }

    # utils:::.completeToken(), made faster inside the call of an S3 generic.
    # There R's completer looks up the generic and its every method with
    # getAnywhere(), whose find() lists the contents of every attached package
    # each time: over a second for `print(` with ten packages attached.
    #
    # R's own functions still do the work. `chain` is the way from
    # .completeToken() to find(), each function calling the next. They run as
    # copies in an environment in front of utils' namespace, where two things
    # differ: find() asks each package whether it has the name instead of
    # listing it, and each function's argument names are kept (`kept`) for the
    # keys typed while the menu is open.
    #
    # That environment holds only names utils has too. methods() and
    # getS3method() look functions up from their caller's frame, so another
    # name there could change what they find. For the same reason methods()
    # itself must not be cached: called from a caching wrapper instead of
    # functionArgs(), it starts at the wrong frame and finds a user's own
    # `mean`, which has no methods, before base's.
    chain <- c(".completeToken", "functionArgs", "argNames", "argsAnywhere", "getAnywhere", "find")

    # `e` with each call identical to `from` replaced by `to`.
    swap <- function(e, from, to) {
        if (identical(e, from)) to else if (is.call(e)) as.call(lapply(e, swap, from, to)) else e
    }
    # The fast completer made from `funs`, utils' functions named in `chain`.
    # Stops, for the caller to use R's completer instead, when they don't fit
    # together as described above: a version of R that completes another way.
    fast_completer <- function(funs) {
        utils_ns <- asNamespace("utils")
        for (f in funs) stopifnot(is.function(f), identical(environment(f), utils_ns))
        for (i in seq_along(chain)[-1L]) {
            stopifnot(chain[[i]] %in% all.names(body(funs[[i - 1L]])))
        }
        listed <- quote(what %in% ls(pos = i, all.names = TRUE))
        fast <- swap(body(funs$find), listed, quote(exists(what, where = i, inherits = FALSE)))
        stopifnot(!identical(fast, swap(body(funs$find), listed, listed)))
        body(funs$find) <- fast
        front <- new.env(parent = utils_ns)
        for (f in chain) {
            environment(funs[[f]]) <- front
            assign(f, funs[[f]], envir = front)
        }
        arg_names <- funs$argNames
        front$argNames <- function(fname, ...) {
            if (nargs() != 1L || !is.character(fname) || length(fname) != 1L) return(arg_names(fname, ...))
            known <- kept[[fname]]
            if (is.null(known)) assign(fname, known <- list(arg_names(fname)), envir = kept)
            known[[1L]]
        }
        front$.completeToken
    }

    # While the caller knows that no R code has run since the last call, no
    # function can have changed and the names kept then still hold. Loaded
    # namespaces and the search path are compared all the same, because
    # completing `pkg::` loads a namespace. utils' functions are compared so
    # that patching one (trace(), assignInNamespace()) works as it does in R.
    kept <- NULL
    made_from <- NULL
    seen <- NULL
    completer <- NULL
    complete_token <- function() {
        funs <- mget(chain, envir = asNamespace("utils"), ifnotfound = list(NULL))
        if (is.null(completer) || !identical(funs, made_from)) {
            completer <<- tryCatch(fast_completer(funs), error = function(e) funs$.completeToken)
            made_from <<- funs
        }
        now <- list(search(), loadedNamespaces())
        if (!identical(now, seen)) {
            kept <<- new.env(parent = emptyenv())
            seen <<- now
        }
        completer()
    }

    # Installed packages, cached until a library directory changes.
    env$pkg_cache <- NULL
    env$installed_packages <- function() {
        libs <- .libPaths()
        key <- paste(libs, file.mtime(libs), collapse = "\r")
        if (is.null(env$pkg_cache) || !identical(env$pkg_cache$key, key)) {
            env$pkg_cache <- list(key = key, pkgs = sort(unique(.packages(all.available = TRUE))))
        }
        env$pkg_cache$pkgs
    }

    # Keep options(width) equal to the terminal width, unless the user has set
    # it to something else themselves since we last set it.
    env$last_width <- NULL
    env$set_width <- function(w) {
        tryCatch({
            w <- max(10L, min(10000L, as.integer(w)))
            cur <- getOption("width")
            if (is.null(env$last_width) || identical(cur, env$last_width)) {
                if (!identical(cur, w)) options(width = w)
                env$last_width <- w
            }
            invisible(NULL)
        }, error = function(e) NULL)
    }

    # R's condition headers in the session's language, for stderr styling.
    # Returns c("E", <error headers>, "W", <warning headers>).
    env$headers <- function() {
        tryCatch({
            g <- function(x) {
                s <- gettext(x, domain = "R")
                s <- sub("\n$", "", s)
                sub("%.*$", "", s)
            }
            err <- unique(c(g("Error in "), g("Error: "), "Error in ", "Error: "))
            warn <- unique(c(g("Warning message:\n"), g("Warning messages:\n"),
                             g("Warning in %s :"), g("Warning: %s\n"), g("In addition: "),
                             "Warning message", "Warning in ", "Warning: ", "In addition: "))
            c("E", err[nzchar(err)], "W", warn[nzchar(warn)])
        }, error = function(e) character())
    }

    # Another package (colorout) replaced the console's output hook. Ask it
    # to restore the previous hook; returns the package name for the notice.
    env$release_output_hook <- function() {
        tryCatch({
            if ("colorout" %in% loadedNamespaces()) {
                getExportedValue("colorout", "noColorOut")()
                return("colorout")
            }
            ""
        }, error = function(e) "")
    }

    env
})
