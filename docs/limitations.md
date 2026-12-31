# Limitations

[Docs](README.md) › Understanding Raven

This page lists what Raven doesn't do yet, or does differently from comparable tools, grouped by area, with a link to where each gap is discussed in context.

Most gaps share one cause: Raven reads code without running it, so it can't see what R decides only at runtime. If a gap affects you and another tool covers it, see [Using Raven with other R tools](coexistence.md) to run both.

## Language server

- **Session-aware completions.** Raven's completions are purely static. vscode-R can complete symbols from the live session's `globalenv()`, including column names of data frames that exist only at runtime. See [How Raven compares](comparison.md#language-intelligence).
- **Full lintr coverage.** Raven's opt-in style linter re-implements 18 of lintr's rules, most of its default set. vscode-R's [languageserver](https://github.com/REditorSupport/languageserver) runs lintr itself, including rules Raven doesn't have, such as `object_usage_linter`; you can run both. See [Linting](linting.md) and [Using Raven with other R tools](coexistence.md#language-servers-raven-alone-vs-both).
- **Stan is checked by name resolution, not compilation.** Raven reports syntax errors and undeclared variables in complete `.stan` programs, but doesn't type-check, compile, or expand `#include`. See [Diagnostics: Stan undeclared variables](diagnostics.md#stan-undeclared-variables).
- **Registered native routines look undefined.** When a package uses `useDynLib(pkg, .registration = TRUE)`, R creates bindings such as rlang's `ffi_enquo` at load time from C code, so Raven flags them as undefined. This mostly affects packages that call their own routines, such as rlang; silence them with `# raven: ignore-next` or a [directive](directives.md).
- **`data()` objects don't reach files that declare their parent.** When a parent calls `data(api, package = "survey")`, a child that inherits scope through `# raven: sourced-by` (or an inferred backward link) sees `api` but not the objects it loads, such as `apiclus1`. Children reached through `source()` see them all. See [Cross-file analysis](cross-file.md#base-packages) for workarounds.
- **Symlinked paths to closed files.** If you reach the same closed file through two different symlinked paths, Raven may treat them as two files. Open files are matched to their on-disk file. See [Cross-file analysis](cross-file.md#open-buffers-disk-state-and-closing-files).
- **Member navigation only for static names.** Go to definition, hover, and find references follow `foo$bar`, `foo@bar`, and `foo[["bar"]]`, but not subscripts R resolves only at runtime, such as `x[[i]]`, `x[[1]]`, or `x["bar"]`. See [Go to definition](go-to-definition.md#-and--member-resolution) and [Find references](find-references.md#scope-and-pooling).
- **Syntax nesting is limited to 8,192 levels.** Each term in a long `+`, `|>`, or `%>%` chain adds a level, so this is well above the roughly 5,000 terms R itself will evaluate. If a file exceeds the limit, `raven check` and the language server report its depth and skip analysis of that file, and `raven graph` lists it as incomplete. Split long expressions into intermediate assignments to resume analysis. Brackets nested more than 1,024 deep get the same diagnostic before the file is parsed, and so does a file the parser can't finish quickly because syntax errors leave thousands of brackets open.

<details markdown="1">
<summary>Exact rules for Stan, symlinks, member navigation, and nesting depth</summary>

**Stan.** Complete `.stan` programs get native syntax and undeclared-variable diagnostics. Raven does not type-check expressions, validate shapes or overloads, diagnose whether a called function or sampling distribution exists, preprocess `#include`, or assemble project-specific source fragments. A file with no real top-level Stan block is treated as a fragment and gets no undeclared-variable findings. Any `#include` turns off that check for the whole file, because the included file may supply declarations.

**Native routines.** The bindings live in the package's C source (for example `src/init.c`) and can't be derived from R code or the NAMESPACE file alone.

**Symlinks and path spelling.** Raven keeps each file under the path spelling it was reached by rather than resolving every path to one canonical form, because full canonicalization follows symlinks and could disagree with the paths in the workspace index. So closed files reached through different symlinked spellings can stay separate. An open file whose path differs from the on-disk file only by case or by a symlink stands in for that file while it is open, including for package-internal scope and for the workspace `.Rprofile`. Diagnostics still appear on the path the editor opened. When resolving `source()` paths, Raven may correct a case-only mismatch so it matches the on-disk spelling.

**Member navigation.** A member access is navigable only when it is statically a name: an identifier after `$` or `@` (`foo$bar`), or a single, positional, literal string inside `[[` (`foo[["bar"]]`, which extracts the same element as `$`). Raven does not follow computed indices (`x[[i]]`, `x[[paste0("a", "b")]]`), numeric indices (`x[[1]]`), named or multi-argument subscripts (`x[[name = "a"]]`, `x[["a", exact = FALSE]]`), strings with escapes, or single brackets (`x["bar"]`, which returns a sub-container, not the element).

**Nesting depth.** Raven counts from the root of the syntax tree. Assignments, calls, braces, and function definitions also add levels, so an 8,192-term sum in an assignment exceeds the limit. The `nesting-limit` diagnostic at the start of the file shows the measured depth and the limit in effect.

The limit is 64 levels for each MiB of stack Raven reserves per analysis thread, normally 128 MiB. Where address space is rationed, Raven reserves less so that it can still start. Under a `ulimit -v` limit, each of Raven's startup threads gets an equal share of half the limit. Fewer threads (`RAYON_NUM_THREADS` and `TOKIO_WORKER_THREADS`) leave a larger share for each. Under Linux strict overcommit (`vm.overcommit_memory = 2`), and under a very tight `ulimit -v`, Raven falls back to 2 MiB stacks and a limit of 128 levels. Ordinary code still fits: a 45-term model formula inside a function nests 52 levels deep, and a Shiny `renderPlot()` with 25 ggplot2 layers nests 39. Long generated formulas and pipelines get the `nesting-limit` diagnostic instead of analysis. Debug builds of Raven, used only for development, allow 20 levels per MiB.

Brackets have a separate limit. When `(`, `{`, `[`, and `[[` nest more than 1,024 deep, counted outside strings and comments, Raven refuses the file before parsing it. The parser can't follow brackets past that depth: it reads each further opener as a syntax error, and parsing deeply nested calls that way could take minutes. R itself stops at 50 nested brackets, so no working R code is affected. The diagnostic then shows the bracket depth and the 1,024 limit.

Syntax errors can fill the parser's brackets too. After an error, the parser may skip a closing bracket without closing the bracket it matches, so thousands of broken calls such as `f(if)` or `x <- f(})` leave thousands of brackets open, although no line nests deeply. Recovering from that takes time that grows with the square of the file's length: `raven check` took 44 seconds on 16,000 copies of `f(if)`. So Raven measures the parser's work by the memory it reallocates for large syntax nodes, stops any parse that passes 4 MiB plus 4,096 bytes for each byte of the file, and reports `nesting-limit` with "File is too costly to parse". Ordinary R stays far below that limit, even mid-edit with an unclosed bracket. Fix the syntax errors to restore analysis.

Raw strings that never close can slow parsing too. At each `r"(` and the like, the parser reads ahead to the end of the file looking for the raw string's end, so a file with thousands of unclosed raw strings is read thousands of times: `raven check` took 20 seconds on 40,000 lines of `r"("`. Raven adds up that rereading before it parses, and refuses the file with the same "File is too costly to parse" when the total passes 32 MiB plus 16 bytes for each byte of the file. It counts every apparent `r"(` with no closing delimiter after it, even inside strings, comments, and closed raw strings, but not where the `r` ends a name, as in `data$"year"[i]` or `data$"år"[i]`. A name read as `else` or a number just before the `r` doesn't count as one, so `data$"else1r"[i]` is counted. That exception covers names with up to 256 characters before the `r`, written in the identifier characters Raven recognizes: ASCII and Unicode below U+0870, such as Latin, Greek, Cyrillic, Hebrew, and Arabic letters. An `r` after a longer name, or after a later character, is counted. A one-letter name in quotes is no exception: a string can end in `$`, so the `r` in `data$"r"[i]` may start a raw string, and about 2,000 lines like it get a file refused. Write `data$r[i]` instead. Sixteen or fewer counted openers can't pass this limit, so a raw string you're still typing doesn't stop analysis. If the file really has unclosed raw strings, close them to restore analysis. If the counted text is data inside a string or a closed raw string, move it to a data file.

</details>

## box module system (`box::use`)

Raven understands the statically analyzable subset of [box](https://klmr.me/box/) modules in diagnostics, completion, hover, navigation, and `raven check`. See [box and import modules](modules.md#box-modules-boxuse).

- **Only literal `box::use()` calls.** Raven recognizes `box::use(...)` and `box:::use(...)` written out in the code, but not `do.call(box::use, ...)`, an alias for `box::use`, or arguments built at runtime.
- **Files with two roles.** Raven keeps the usual search path if another file also sources the module. It doesn't look for `source()` calls in R Markdown and Quarto files that aren't open. Package source files in `R/` keep their shared scope when the package has a `NAMESPACE` file. So do the test files that a test runner runs itself, such as `test-*.R` and `helper-*.R`, but not a fixture that a test imports.
- **Modules nothing imports.** When Raven finds no `box::use()` call for a file, the file may be a script, so Raven accepts names from stats, utils, and R's other default packages in it.
- **Module code that also runs as a script.** Inside `if (is.null(box::name())) { ... }` or `if (sys.nframe() == 0) { ... }`, Raven accepts names from R's default packages, because that code runs only when the file is a script. It still reports them in a function that only this code calls.
- **Imports that default arguments need.** Raven accepts `agg = median` when the function imports `median` anywhere in its body, even if it uses `agg` before that import.
- **Module code that runs elsewhere.** `callr::r(function(x) quantile(x))` works inside a module, because callr runs the function in a new session. Raven still reports `quantile`. Write `stats::quantile`.
- **Package attachments.** Raven still accepts names from `library()` and `require()` inside a module. Box can't see those attachments. Use `box::use()` or qualify the name with `::`.
- **Only direct `$` lookups.** Raven checks `module$name` while `module` refers to a box import. It skips `[[` and `@` and checks only the first member in `module$inner$name`.
- **A module name must have one meaning.** After `if (fast) box::use(io = ./a) else box::use(io = ./b)`, Raven can't tell which module `io` is, so it doesn't check `io$name`. The same goes for a name you also assign, such as `births <- births$load()`, in this file or in one it sources: Raven checks top-level code above the assignment, and nothing below it or in functions that might run later. It doesn't notice `births <<- ...` inside another function.
- **Data columns can share a module's name.** In `with(df, births$n)`, Raven reads `births` as the module even if `df` has a column called `births`.
- **Some export lists can't be read in full.** When `#' @export` marks a call such as `setGeneric("area", ...)`, or `box::export()` runs inside an `if`, Raven doesn't report names missing from that module.
- **Module search paths must be static.** Raven reads the nearest `rhino.yml`, the project's `box.searchPaths`, `R_BOX_PATH` at startup, and simple top-level assignments in the project `.Rprofile`. It ignores dynamic or conditional values, startup helpers, your home `.Rprofile`, `.Renviron`, and changes made while R runs. See [box and import modules](modules.md).
- **Relative module paths work differently from `source()`.** They resolve from the importing file's own directory, are case-sensitive, and ignore `# raven: cd`, the testthat working directory, and the workspace-root fallback.

<details markdown="1">
<summary>More on box path resolution</summary>

Raven does not synchronize with a running R session. A module path that exists only under a different letter case is reported as a mismatch, not silently corrected. Paths that match more than one file case-insensitively, which can only happen on a case-sensitive filesystem, stay unresolved. See [box and import modules](modules.md) for precedence, relative-path anchors, and file-watching limits.

</details>

## import package

- **Only the static part of `import::from()`, `import::here()`, and `import::into()`.** Raven follows literal package names, literal `.R` / `.r` script paths, literal `.directory` and named destinations, explicit and renamed selections, `.all`, and static `.except`. Calls it can't follow are ignored rather than partly guessed.
- **No runtime module execution.** Raven doesn't run module code, load or unload hooks, or other side effects, and doesn't see exports created at runtime.
- **Static member access only.** Completion, hover, navigation, and references on module members cover `$`, `@`, and a single literal-string `[[...]]`. Installed-package members complete and are checked, but don't navigate to package source.

<details markdown="1">
<summary>What Raven doesn't model in import calls</summary>

Raven does not model detach or S3 side effects, does not follow URL or pins modules, and does not evaluate dynamic `.character_only`, `.library`, `.directory`, `.into`, source, or member expressions. Environment-valued destinations and `import:::` internal imports are not modeled.

Modules with no explicit export list are treated as incomplete: known members are available, but Raven doesn't report a missing member unless the module declares its exports explicitly. Installed-package imports follow the same rule, using Raven's installed, frozen, or downloaded package export data. Computed subscripts and nested runtime values are not evaluated.

</details>

## targets and tarchetypes

- **Only statically written target calls.** Raven recognizes namespace-qualified calls, and bare calls when the package is attached at top level and the name isn't shadowed. Aliases, `do.call()`, partial argument names, calls inside functions or quoted code, and metaprogramming are ignored.
- **A limited `tar_map()` subset, all or nothing.** Raven expands `tar_map()` only for a literal table of values; if any generated name is unsupported, it expands none of them.
- **Report documents need a literal path.** `tar_render()`, `tar_knit()`, and `tar_quarto()` are linked only for a static target name and a literal `.Rmd`, `.Rmarkdown`, or single `.qmd` path. Raven doesn't render reports.

See [Cross-file analysis: tarchetypes target factories and report documents](cross-file.md#tarchetypes-target-factories-and-report-documents).

<details markdown="1">
<summary>Exact <code>tar_map()</code>, report, and <code>tar_load()</code> rules</summary>

**`tar_map()`.** The supported subset requires a literal `list()`, `data.frame()`, or `tibble()` table with named scalar or literal-vector columns; target-definition objects statically bound to `...`; a static, unshadowed column-name selection; compatible lengths; no collision between target names and value columns; and a literal delimiter. Raven does not keep partial targets or report links when one generated name is unsupported. It does not predict the runtime hash fallback, non-ASCII or locale-dependent `make.names()` results, dynamic values, selections, or delimiters, replication factories, or other dynamic branching. Raw and string-expression variants, `tar_eval()`, `tar_sub()`, syntax-tree walkers, and internal `_run` helpers are not modeled.

**Reports.** `tar_render()` and `tar_knit()` need a literal `.Rmd` or `.Rmarkdown` path; `tar_quarto()` needs a single `.qmd`, `.Rmd`, or `.Rmarkdown` file. Computed paths and Quarto project directories are not followed. Helpers sourced only by the report don't contribute target declarations back to the pipeline.

**`tar_load()`.** References are found only from a direct name or a literal, unshadowed `c(name, ...)`. Dynamic tidyselect expressions are not expanded.

</details>

## R6 classes

- **Bare instance members need `portable = FALSE` and inline member lists.** Computed lists, class aliases, runtime `$set()` changes, and methods supplied as separate function variables are not resolved.
- **Inheritance follows static class bindings only.** Raven follows superclasses bound at top level in the same file, in package source files, or through `source()` relationships. When an ancestor can't be resolved, the class's own members still work.
- **No live objects.** Raven doesn't inspect live R6 instances or synchronize with a running R session.

<details markdown="1">
<summary>When inherited R6 members are left out</summary>

Nested class factories, computed superclass expressions, an explicit `parent_env`, and ambiguous package class names contribute no inherited members. If a sibling class changes its creator environment through `source()`, imports, or removals, Raven needs that context in the current analysis; when it is unavailable or cut short, Raven adds no guessed inherited members. Conflicting writes in a sourcing file and the file it sources can leave superclass order uncertain, and those names contribute no inherited members. Inheritance is safe against cycles and is limited to 32 classes and 4,096 member entries.

</details>

## R Markdown / Quarto

R chunks in `.Rmd`, `.Rmarkdown`, and `.qmd` documents are fully analyzed as R code, with these gaps:

- **Inline R isn't analyzed.** Only fenced chunks (```` ```{r} ```` blocks) are treated as R, not `` `r expr` `` in prose.
- **An unclosed delimiter can spill into the next chunk.** Raven analyzes all chunks as one R program, so an unclosed `"`, `(`, or `{` can break parsing of the next chunk. The unclosed delimiter is itself flagged.
- **Non-R chunks aren't analyzed.** `{python}`, `{bash}`, `{julia}`, and other chunks are never analyzed or linted.
- **knitr chunk reuse isn't resolved.** `<<label>>` lines are treated as blank.
- **Quarto Preview has limits.** It isn't a Shiny lifecycle, can't preview formats such as DOCX and PPTX (use Render), needs a trusted workspace, and isn't guaranteed in Codespaces. See [Quarto: limitations](quarto.md#limitations).

<details markdown="1">
<summary>More on chunk analysis and Quarto Preview</summary>

The unclosed-delimiter behavior comes from analyzing chunks in one pass. knitr itself evaluates chunks one at a time and would stop at the chunk with the error.

Quarto Preview leaves refresh-on-save to Quarto's own file watcher. Raven rejects a document-level `server: shiny` on a best-effort basis and doesn't detect project-level Shiny configuration before launch. Formats a browser can't show, such as DOCX and PPTX, fail Preview with a 404 message. Preview belongs to the VS Code window that started it.

</details>

## R-session features

- **Debugger.** Breakpoints in code that's already loaded take effect when the code runs again. There are no data breakpoints, Restart Frame, or step back. See [Debugger: limitations](debugger.md#limitations).
- **No workspace viewer.** vscode-R has a sidebar panel showing the objects in the live session's `globalenv()` with their types and dimensions, plus attached and loaded namespaces. Raven has no equivalent. See [How Raven compares](comparison.md#what-reditorsupports-vs-code-extension-offers-that-raven-doesnt).
- **No htmlwidget or Shiny viewer.** vscode-R shows interactive HTML output (plotly, DT, profvis) and Shiny apps in webview panels. Raven has no equivalent.
- **Knit Preview doesn't refresh automatically.** Raven's [Knit Preview](knit.md) for `.Rmd` / `.Rmarkdown` re-knits when you click **Knit again** or press `Shift+Cmd+Enter` / `Shift+Ctrl+Enter`. vscode-R's preview has an opt-in auto-refresh mode. [Quarto Preview](quarto.md) does refresh `.qmd` output on save.
- **No list or environment viewer.** vscode-R's `View()` on a list or environment opens a collapsible tree. Raven's `View()` handles only data frames and matrices. See [Data viewer](data-viewer.md).

If you need the workspace viewer, the htmlwidget or Shiny viewer, or the list viewer, keep vscode-R installed next to Raven; see [Using Raven with other R tools](coexistence.md).

## See also

- [How Raven compares](comparison.md): where Raven overlaps with RStudio, Positron, vscode-R, lintr, Jarl, and Air.
- [Using Raven with other R tools](coexistence.md): run Raven next to tools that fill these gaps.
- [Diagnostics](diagnostics.md): silence a finding Raven gets wrong.
- [Directives](directives.md): declare what Raven can't see.
