# Compares the console's completion (src/console/helpers.R, given as the first
# argument) with R's own completer. Prints one line per difference, then
# `differences: N`. Run by `argument_completion_matches_r` in console_pty.rs.
#
# This file's own functions live above base, out of reach of the masks it
# defines in the global environment and attaches.
options(warn = -1)
here <- new.env(parent = baseenv())
local(envir = here, {
    # In the global environment, as the console does.
    helpers <- eval(parse(commandArgs(TRUE)[[1L]]), globalenv())
    utils_ns <- asNamespace("utils")
    differences <- 0L
    differs <- function(...) {
        differences <<- differences + 1L
        cat("different:", ..., "\n")
    }
    # What R's own completer answers, asked as a terminal running R asks it.
    r_completes <- function(line) tryCatch({
        utils:::.assignLinebuffer(line)
        utils:::.assignEnd(nchar(line, type = "chars"))
        token <- utils:::.guessTokenFromLine()
        utils:::.completeToken()
        c(token, utils:::.retrieveCompletions())
    }, error = function(e) character())
    # `lines` complete as in R; the answers include `names`.
    compare <- function(state, lines, names = NULL) for (line in lines) {
        expected <- r_completes(line)
        # Twice: the names looked up, then the names kept from that.
        first <- helpers$complete(line)
        again <- helpers$complete(line, "same")
        if (!identical(expected, first) || !identical(expected, again)) differs(state, line)
        if (!all(names %in% expected)) differs(state, line, "lacks", setdiff(names, expected))
    }
    # Whether completion takes the fast way rather than R's own completer.
    is_fast <- function() {
        completer <- environment(helpers$complete)$completer
        identical(parent.env(environment(completer)), utils_ns)
    }
    # Runs `code` with another version of the function `name` in utils.
    with_another <- function(name, value) {
        old <- get(name, envir = utils_ns)
        unlockBinding(name, utils_ns)
        assign(name, value, envir = utils_ns)
        compare(paste("another", name), c("mean(", "print("))
        if (is_fast()) differs("another", name, "went unnoticed")
        assign(name, old, envir = utils_ns)
    }
})
compare <- here$compare

lines <- c("print(", "print(x, d", "mean(", "summary(x, ", "stats::sd(", "print.data.frame(", "nosuch(", "sum(", "df$", "me",
           "print(\"", "c(1, ", "`my f`(")
df <- data.frame(column = 1)
compare("a fresh session", lines)
if (!here$is_fast()) here$differs("this version of R completes arguments another way, so completion is slow")

# Work: R's completer lists every attached package once per method.
for (i in 1:20) attach(NULL, name = paste0("frame", i))
calls <- 0
counted <- base::ls
body(counted) <- bquote({
    base::assign("calls", base::get("calls", envir = globalenv()) + 1, envir = globalenv())
    .(body(base::ls))
})
real_ls <- base::ls
unlockBinding("ls", baseenv())
assign("ls", counted, envir = baseenv())
invisible(here$helpers$complete("print("))
assign("ls", real_ls, envir = baseenv())
base::cat("listed:", calls, "of", length(search()), "frames\n")
for (i in 1:20) detach(paste0("frame", i), character.only = TRUE)

# Generics the user redefines, with and without methods of their own.
mean <- function(x, mine) x
print.zzz <- function(x, zzarg, ...) 1
compare("a user's mean and print method", c("mean(", "print(", "print.zzz("), "x=")
compare("a user's mean and print method", "print(", "zzarg=")
mean <- function(x, mygeneric, ...) UseMethod("mean")
print <- function(x, mygeneric, ...) UseMethod("print")
compare("a user's own generics", c("mean(", "print("), "mygeneric=")
summary <- 5
compare("a variable named like a generic", "summary(")

# S4 generics and methods, reference classes, functions in a list.
invisible(setGeneric("area", function(shape, s4arg, ...) standardGeneric("area")))
invisible(setMethod("area", "numeric", function(shape, s4arg, ...) shape))
invisible(setMethod("summary", "numeric", function(object, s4sum, ...) object))
compare("S4", c("area(", "summary(", "show("))
compare("S4", "area(", "s4arg=")
Account <- setRefClass("Account", fields = list(total = "numeric"),
                       methods = list(add = function(refarg) total <<- total + refarg))
account <- Account$new(total = 1)
object <- list(add = function(listarg) 1)
compare("methods of an object", c("account$add(", "account$", "object$add(", "Account$new("))

# Bindings that run code, and names that need quoting.
makeActiveBinding("active", function() function(activearg) 1, globalenv())
delayedAssign("lazy", function(lazyarg) 1)
`print.a b` <- function(x, spacearg, ...) 1
compare("active, lazy and quoted names", c("active(", "lazy(", "print("))

# Attached packages: named like the functions completion uses, exporting
# them, twice under one name, and attached between two keys.
stop_all <- function(...) stop("a masked function was called")
hostile <- c("find", "ls", "get", "exists", "search", "body", "lapply", "mget", "is.null", "identical", "argNames",
             "getAnywhere", "methods", "loadedNamespaces", "kept", "chain", "seen", "completer")
attach(c(sapply(hostile, function(name) stop_all), list(mean = function(x, attached1) 1)),
       name = "package:find", warn.conflicts = FALSE)
base::attach(list(mean = function(x, attached2) 1, print.att = function(x, attached3, ...) 1),
             name = "package:find", warn.conflicts = FALSE)
compare("hostile packages", c("mean(", "print(", "find(", "kept(", "ls("))
compare("hostile packages", "mean(", c("attached1=", "attached2="))
detach("package:find")
compare("a package detached between two keys", "mean(", "attached1=")
attach(list(mean = function(x, attached4) 1), name = "package:late", warn.conflicts = FALSE)
if (!base::is.element("attached4=", here$helpers$complete("mean(", "same"))) {
    here$differs("a package attached between two keys")
}

# A function redefined at an earlier prompt than the one where completing a
# package name comes first.
redefined <- function(oldarg) 1
compare("a function", "redefined(", "oldarg=")
redefined <- function(newarg) 1
invisible(here$helpers$complete("library(stat"))
if (!base::identical(here$helpers$complete("redefined(", "same"), here$r_completes("redefined("))) {
    here$differs("a function redefined before a package name was completed")
}

# The user's own definitions of the functions completion calls.
for (name in hostile) assign(name, stop_all, envir = globalenv())
compare("masked in the global environment", c("mean(", "print("), "x=")
base::rm(list = hostile)

# Versions of R that complete another way: R's completer runs unchanged.
find2 <- utils::find
body(find2) <- quote({
    has <- vapply(seq_along(search()), function(i) any(ls(pos = i, all.names = TRUE) == what), NA)
    if (numeric) structure(which(has), names = search()[has]) else search()[has]
})
here$with_another("find", find2)
here$with_another("argNames", function(fname, use.arg.db = TRUE) c("from", "patched"))
here$with_another("functionArgs", function(fun, text, ...) paste0(fun, text, "patched="))
own <- getFromNamespace("argsAnywhere", "utils")
environment(own) <- list2env(list(getAnywhere = function(x) utils:::getAnywhere("sum")), parent = asNamespace("utils"))
here$with_another("argsAnywhere", own)
compare("utils restored", c("mean(", "print("))
if (!here$is_fast()) here$differs("still slow after utils was restored")
cat("differences:", here$differences, "\n")
