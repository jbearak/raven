# Regenerates the files beside this script: installed-package metadata and
# save() files written by R itself, for the tests of r_serialize.rs and
# r_metadata.rs. Run from this directory:
#
#   R --vanilla --slave -f make.R
#
# `library/` holds three small packages as R installs them, reduced to the files
# Raven reads. Their timestamps change on every run.

here <- getwd()
source_dir <- tempfile("source")
built <- tempfile("built")
dir.create(source_dir)
dir.create(built)

package <- function(name, namespace, code, description = character()) {
  root <- file.path(source_dir, name)
  dir.create(file.path(root, "R"), recursive = TRUE)
  writeLines(c(paste("Package:", name), "Version: 1.0.0", "Title: Fixture",
               "Description: Fixture.", "Author: Raven", "Maintainer: Raven <raven@example.org>",
               "License: GPL-3", "Encoding: UTF-8", description),
             file.path(root, "DESCRIPTION"))
  writeLines(namespace, file.path(root, "NAMESPACE"))
  writeLines(code, file.path(root, "R", "code.R"))
  root
}

# Everything R exports from this one is in its files.
root <- package(
  "rvplain",
  c("export(listed)", "exportPattern(\"^[^\\\\.]\")", "exportPattern(\"^\\\\.shown[[:digit:]]+$\")"),
  c("listed <- function(x, ...) x", "matched <- function() NULL", "`%op%` <- function(a, b) a",
    ".hidden <- 1", ".shown1 <- 2", ".shownX <- 3", "`assign<-` <- function(x, value) x",
    ".onAttach <- function(...) NULL"),
  c("LazyData: true", "Depends: R (>= 3.5)")
)
internal_object <- 1
save(internal_object, file = file.path(root, "R", "sysdata.rda"))
dir.create(file.path(root, "data"))
single <- data.frame(a = 1:2)
first <- 1
second <- 2
save(single, file = file.path(root, "data", "single.rda"))
save(first, second, file = file.path(root, "data", "pair.rda"))

# Loading this one creates an object that no file lists.
package("rvloads", "exportPattern(\"^[^.]\")",
        c("written <- function() NULL",
          ".onLoad <- function(libname, pkgname)",
          "  assign(\"made_on_load\", 1, envir = parent.env(environment()))"))

# This one has S4 metadata.
package("rvclasses", c("exportPattern(\"^[^.]\")", "exportClasses(Shape)", "import(methods)"),
        c("Shape <- setClass(\"Shape\", representation(sides = \"numeric\"))",
          "setGeneric(\"area\", function(x) standardGeneric(\"area\"))"))

for (name in c("rvplain", "rvloads", "rvclasses")) {
  install.packages(file.path(source_dir, name), lib = built, repos = NULL, type = "source", quiet = TRUE)
}
unlink(file.path(here, "library"), recursive = TRUE)
for (name in c("rvplain", "rvloads", "rvclasses")) {
  code <- file.path(name, "R", c(name, paste0(name, ".rdx"), paste0(name, ".rdb"), "sysdata.rdx", "sysdata.rdb"))
  keep <- c(file.path(name, c("DESCRIPTION", "NAMESPACE", "Meta/nsInfo.rds", "Meta/data.rds")), code,
            file.path(name, "data", c("Rdata.rdb", "Rdata.rdx", "Rdata.rds")))
  keep <- keep[file.exists(file.path(built, keep))]
  for (file in keep) {
    to <- file.path(here, "library", file)
    dir.create(dirname(to), recursive = TRUE, showWarnings = FALSE)
    file.copy(file.path(built, file), to)
  }
}

# save() files holding one value of each kind that the reader must skip.
number <- c(1.5, NA)
integers <- 1:10
compact <- 1:500
text <- c("plain", NA, "caf\u00e9", iconv("d\u00e9j\u00e0", "UTF-8", "latin1"))
complex_numbers <- c(1i, 2 + 3i)
raw_bytes <- as.raw(0:255)
frame <- data.frame(x = 1:3, y = letters[1:3], z = factor(c("a", "b", "a")))
nested <- list(a = list(b = list(c = list(d = list(e = list(f = 1))))), g = NULL)
interpreted <- function(x, y = 2) { x + y }
compiled <- compiler::cmpfun(function(n) { for (i in 1:n) if (i %% 2 == 0) next else print(i); lapply(1:n, function(j) j^2) })
formula <- y ~ a + b * log(c)
environment(formula) <- globalenv()
parsed <- parse(text = "f(x); g(y, z = 1)", keep.source = TRUE)
quoted <- quote(if (a) b else c[[1]]$d)
own_environment <- new.env(parent = baseenv())
assign("inside", own_environment, own_environment)
lockEnvironment(own_environment)
base_closure <- base::Reduce
namespace_closure <- stats::sd
namespace_itself <- asNamespace("stats")
base_namespace <- baseenv()
package_environment <- as.environment("package:stats")
primitives <- list(sum, `if`, `[`)
methods::setClass("FixtureClass", representation(slot = "numeric"), where = globalenv())
s4_object <- methods::new("FixtureClass", slot = 3)
missing_argument <- alist(a = , b = 1)
pairs <- pairlist(a = 1, 2, b = "x")
pointer <- methods::new("externalptr")
.dotted <- "not listed by ls()"
`odd name` <- TRUE
unlisted <- c("here", "source_dir", "built", "package", "root", "internal_object", "single", "first",
              "second", "name", "code", "keep", "file", "to", "compress")
objects <- setdiff(ls(all.names = TRUE), c(unlisted, ".Random.seed", ".__C__FixtureClass", ".Last.value"))
objects <- setdiff(objects, "objects")
for (compress in c("gzip", "bzip2", "xz")) {
  save(list = objects, file = file.path(here, paste0("values-", compress, ".rda")), compress = compress)
}
save(list = objects, file = file.path(here, "values-plain.rda"), compress = FALSE)
save(list = objects, file = file.path(here, "values-version2.rda"), version = 2)
save(list = "number", file = file.path(here, "values-ascii.rda"), ascii = TRUE)
writeLines(sort(objects, method = "radix"), file.path(here, "values.txt"))
