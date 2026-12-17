//! Equivalence of the outline nesting in [`HierarchyBuilder`] with the
//! quadratic algorithm it replaced.
//!
//! `Reference` below is the previous `compute_section_ranges`,
//! `nest_in_sections`, and `nest_in_functions`, copied unchanged (doc comments
//! dropped). The new passes index each list instead of scanning it, and must
//! give the same tree, child order included, for every input: real R, R
//! Markdown, JAGS, and Stan outlines, and random flat symbol sets whose ranges
//! overlap, tie, and nest in ways extraction rarely produces.
use super::{
    DocumentSymbolKind, HierarchyBuilder, LSP_EOL_CHARACTER, RawSymbol, raw_document_symbols,
};
use crate::state::Document;
use proptest::prelude::*;
use tower_lsp::lsp_types::{DocumentSymbol, Position, Range, Url};

struct Reference {
    symbols: Vec<RawSymbol>,
    line_count: u32,
}

fn range_contains_position(range: &Range, position: Position) -> bool {
    HierarchyBuilder::position_leq(range.start, position)
        && HierarchyBuilder::position_leq(position, range.end)
}

impl Reference {
    fn compute_section_ranges(&mut self) {
        // Collect indices of section symbols (Module or Heading with a level)
        let mut section_indices: Vec<usize> = self
            .symbols
            .iter()
            .enumerate()
            .filter(|(_, sym)| HierarchyBuilder::is_section_symbol(sym))
            .map(|(idx, _)| idx)
            .collect();

        // If no sections, nothing to do
        if section_indices.is_empty() {
            return;
        }

        // Sort section indices by their start line
        section_indices.sort_by_key(|&idx| self.symbols[idx].range.start.line);

        // Compute the end line for each section (level-aware, stack-based O(n)).
        // Stack holds indices into section_indices for "open" sections whose end
        // line hasn't been determined yet. Each section is pushed and popped at
        // most once, so the total work is O(n).
        let eof_line = if self.line_count > 0 {
            self.line_count - 1
        } else {
            0
        };
        let mut stack: Vec<usize> = Vec::new();

        for &current_idx in &section_indices {
            let current_level = self.symbols[current_idx]
                .section_level
                .expect("section_level must be Some for symbols in section_indices");
            let current_start = self.symbols[current_idx].range.start.line;

            if let Some(block_pos) = stack.iter().rposition(|&idx| {
                self.symbols[idx]
                    .section_level
                    .expect("section_level must be Some for symbols in section_indices")
                    == 0
            }) {
                let block_idx = stack[block_pos];
                if current_start > self.symbols[block_idx].range.end.line {
                    while stack.len() > block_pos {
                        let top_idx = stack.pop().expect("stack entry exists");
                        let top_level = self.symbols[top_idx]
                            .section_level
                            .expect("section_level must be Some for symbols in section_indices");
                        if top_level > 0 {
                            self.symbols[top_idx].range.end = self.symbols[block_idx].range.end;
                        }
                    }
                }
            }

            while let Some(&top_idx) = stack.last() {
                let top_level = self.symbols[top_idx]
                    .section_level
                    .expect("section_level must be Some for symbols in section_indices");
                if top_level >= current_level {
                    if top_level > 0 {
                        let end_line = if current_start > 0 {
                            current_start - 1
                        } else {
                            0
                        };
                        self.symbols[top_idx].range.end = Position {
                            line: end_line,
                            character: LSP_EOL_CHARACTER,
                        };
                    }
                    stack.pop();
                } else {
                    break;
                }
            }

            stack.push(current_idx);
        }

        let mut current_fixed_end = Position {
            line: eof_line,
            character: LSP_EOL_CHARACTER,
        };
        for &idx in &stack {
            let level = self.symbols[idx]
                .section_level
                .expect("section_level must be Some for symbols in section_indices");
            if level == 0 {
                current_fixed_end =
                    HierarchyBuilder::min_position(current_fixed_end, self.symbols[idx].range.end);
            } else {
                self.symbols[idx].range.end = current_fixed_end;
            }
        }

        let section_starts: Vec<(usize, Position)> = section_indices
            .iter()
            .map(|&idx| (idx, self.symbols[idx].range.start))
            .collect();

        for (idx, section_start) in section_starts {
            if self.symbols[idx].section_level == Some(0) {
                continue;
            }

            let container_end = self
                .symbols
                .iter()
                .enumerate()
                .filter(|(other_idx, other)| {
                    *other_idx != idx
                        && HierarchyBuilder::is_section_container_boundary(other)
                        && HierarchyBuilder::position_leq(other.range.start, section_start)
                        && range_contains_position(&other.range, section_start)
                })
                .map(|(_, other)| other.range.end)
                .reduce(HierarchyBuilder::min_position);

            if let Some(container_end) = container_end {
                self.symbols[idx].range.end =
                    HierarchyBuilder::min_position(self.symbols[idx].range.end, container_end);
            }
        }
    }

    fn nest_in_sections(&mut self) {
        if self.symbols.is_empty() {
            return;
        }

        // Take ownership of symbols
        let mut symbols = std::mem::take(&mut self.symbols);

        // Sort by start line
        symbols.sort_by_key(|s| s.range.start.line);

        // Separate sections from non-sections
        let (sections, non_sections): (Vec<_>, Vec<_>) =
            symbols.into_iter().partition(|s| s.section_level.is_some());

        // Build section hierarchy
        let mut root_sections = Self::build_section_hierarchy(sections);

        // Insert non-section symbols into their containing sections
        for symbol in non_sections {
            Self::insert_symbol_into_hierarchy(&mut root_sections, symbol);
        }

        self.symbols = root_sections;
    }

    fn build_section_hierarchy(mut sections: Vec<RawSymbol>) -> Vec<RawSymbol> {
        if sections.is_empty() {
            return Vec::new();
        }

        sections.sort_by_key(|section| section.range.start.line);
        let mut result: Vec<RawSymbol> = Vec::new();
        for section in sections {
            Self::insert_section_into_hierarchy(&mut result, section);
        }

        result
    }

    fn insert_section_into_hierarchy(sections: &mut Vec<RawSymbol>, section: RawSymbol) {
        let section_line = section.range.start.line;
        let section_level = section
            .section_level
            .expect("section hierarchy only contains sections");

        for parent in sections.iter_mut().rev() {
            let parent_level = parent
                .section_level
                .expect("section hierarchy only contains sections");
            if parent_level < section_level
                && section_line >= parent.range.start.line
                && section_line <= parent.range.end.line
            {
                Self::insert_section_into_hierarchy(&mut parent.children, section);
                return;
            }
        }

        sections.push(section);
    }

    fn insert_symbol_into_hierarchy(sections: &mut Vec<RawSymbol>, symbol: RawSymbol) {
        let symbol_line = symbol.range.start.line;

        // Try to find a section that contains this symbol
        for section in sections.iter_mut() {
            if Self::try_insert_into_section(section, symbol.clone(), symbol_line) {
                return;
            }
        }

        // No section contains this symbol - add to root level
        sections.push(symbol);
    }

    fn try_insert_into_section(
        section: &mut RawSymbol,
        symbol: RawSymbol,
        symbol_line: u32,
    ) -> bool {
        // Check if this section contains the symbol
        if symbol_line < section.range.start.line || symbol_line > section.range.end.line {
            return false;
        }

        // This section contains the symbol
        // Check if any child section also contains it (for nested sections)
        for child in section.children.iter_mut() {
            if child.section_level.is_some()
                && Self::try_insert_into_section(child, symbol.clone(), symbol_line)
            {
                return true;
            }
        }

        // No child section contains it, add to this section
        section.children.push(symbol);
        true
    }

    fn nest_in_functions(&mut self) {
        self.symbols =
            Self::nest_symbols_in_containers_recursive(std::mem::take(&mut self.symbols));
    }

    fn nest_symbols_in_containers_recursive(symbols: Vec<RawSymbol>) -> Vec<RawSymbol> {
        if symbols.is_empty() {
            return symbols;
        }

        // First, recursively process children of all symbols
        let mut symbols: Vec<RawSymbol> = symbols
            .into_iter()
            .map(|mut sym| {
                sym.children =
                    Self::nest_symbols_in_containers_recursive(std::mem::take(&mut sym.children));
                sym
            })
            .collect();

        // Sort by start line for consistent processing
        symbols.sort_by_key(|s| s.range.start.line);

        // Build the hierarchy by finding which symbols are contained by which containers.
        // A symbol is contained by a container if it starts after the container starts
        // and ends before or at the function's end line

        loop {
            let container_indices: Vec<usize> = symbols
                .iter()
                .enumerate()
                .filter(|(_, s)| HierarchyBuilder::is_container_symbol(s))
                .map(|(i, _)| i)
                .collect();

            let mut nested_indices: Vec<usize> = Vec::new();

            for (i, sym) in symbols.iter().enumerate() {
                for &container_idx in &container_indices {
                    if i == container_idx {
                        continue;
                    }
                    let container = &symbols[container_idx];
                    if HierarchyBuilder::can_contain(container, sym) {
                        nested_indices.push(i);
                        break;
                    }
                }
            }

            if nested_indices.is_empty() {
                // No more nesting needed
                return symbols;
            }

            let nested_set: std::collections::HashSet<usize> =
                nested_indices.iter().cloned().collect();

            let mut to_nest: Vec<RawSymbol> = Vec::new();
            let mut remaining: Vec<RawSymbol> = Vec::new();

            for (i, sym) in symbols.into_iter().enumerate() {
                if nested_set.contains(&i) {
                    to_nest.push(sym);
                } else {
                    remaining.push(sym);
                }
            }

            for sym in to_nest {
                let mut inserted = false;
                for container in remaining.iter_mut() {
                    if HierarchyBuilder::can_contain(container, &sym) {
                        Self::insert_into_innermost_container(&mut container.children, sym.clone());
                        inserted = true;
                        break;
                    }
                }
                if !inserted {
                    // Shouldn't happen, but add to remaining just in case
                    remaining.push(sym);
                }
            }

            symbols = remaining;
            symbols.sort_by_key(|s| s.range.start.line);
        }
    }

    fn insert_into_innermost_container(children: &mut Vec<RawSymbol>, symbol: RawSymbol) {
        for child in children.iter_mut() {
            if HierarchyBuilder::can_contain(child, &symbol) {
                Self::insert_into_innermost_container(&mut child.children, symbol);
                return;
            }
        }

        children.push(symbol);
    }
}

fn convert(symbols: &[RawSymbol]) -> Vec<DocumentSymbol> {
    HierarchyBuilder::convert_to_document_symbols(symbols.to_vec())
}

/// Run each pass of the new builder and of `Reference` on the same input and
/// assert that every intermediate list matches, so a mismatch names its pass.
fn assert_same_outline(symbols: Vec<RawSymbol>, line_count: u32, label: &str) {
    let mut new = HierarchyBuilder::new(symbols.clone(), line_count);
    let mut old = Reference {
        symbols,
        line_count,
    };
    new.compute_section_ranges();
    old.compute_section_ranges();
    assert_eq!(
        convert(&new.symbols),
        convert(&old.symbols),
        "{label}: compute_section_ranges differs"
    );
    new.nest_in_sections();
    old.nest_in_sections();
    assert_eq!(
        convert(&new.symbols),
        convert(&old.symbols),
        "{label}: nest_in_sections differs"
    );
    new.nest_in_functions();
    old.nest_in_functions();
    assert_eq!(
        convert(&new.symbols),
        convert(&old.symbols),
        "{label}: nest_in_functions differs"
    );
}

fn assert_same_document_outline(name: &str, text: &str) {
    let uri = Url::parse(&format!("file:///{name}")).unwrap();
    let doc = Document::new_with_uri(text, None, &uri);
    let (symbols, line_count) = raw_document_symbols(&doc).expect("document has a tree");
    assert!(!symbols.is_empty(), "{name}: no symbols extracted");
    assert_same_outline(symbols, line_count, name);
}

const R_SCRIPT: &str = r#"# Setup ----
library(stats)
a <- 1; b <- 2
x <- local({
  y <- 1
  y + 1
})

## Helpers ----
#' Add two numbers
#' @param a,b numbers
#' @export
add <- function(a, b = 2) {
  inner <- function(z) {
    w <- z * 2
    # Inside a function ----
    deep <- w
    w
  }
  total <- inner(a) + b
  for (i in seq_len(3)) {
    total <- total + i
    while (TRUE) {
      stop_here <- TRUE
      break
    }
  }
  total
}

### Deeper ####
deeper_value <- 3
#### Deepest ----
deepest <- function() NULL

## Classes ----
Person <- R6::R6Class("Person",
  public = list(
    name = NULL,
    initialize = function(name) {
      self$name <- name
    },
    greet = function() {
      cat("Hello,", self$name, "\n")
    }
  )
)
Account <- setRefClass("Account",
  fields = list(balance = "numeric"),
  methods = list(
    deposit = function(x) {
      balance <<- balance + x
    }
  )
)
setClass("Point", representation(x = "numeric", y = "numeric"))
setGeneric("area", function(shape) standardGeneric("area"))
setMethod("area", "Point", function(shape) 0)

# Second top section ----
f1 <- function(x) x; f2 <- function(y) {
  y
}
z <- if (TRUE) {
  zz <- 1
} else {
  zz <- 2
}
# ---- Bare divider ----
last <- NULL
"#;

const R_CELLS: &str = r#"# %% Load
data <- read.csv("x.csv")
helper <- function(d) {
  # Section inside a cell function ----
  d2 <- d
  d2
}

# Analysis ----
# %% Fit
fit <- lm(y ~ x, data)
for (k in 1:3) {
  # %% not a cell inside a loop
  kk <- k
}

## Sub ----
# %%
summary(fit)
"#;

const RMD: &str = r#"---
title: "Report"
---

# Introduction

Some prose.

```{r setup}
library(dplyr)
# Chunk section ----
setup_value <- 1
```

## Methods

```{r}
model <- function(df) {
  fitted <- lm(y ~ x, df)
  fitted
}
```

### Details

```{r details}
for (i in 1:2) {
  inner_i <- i
}
```

# Results

```{r}
res <- model(data)
```
"#;

const JAGS: &str = r#"model {
  # Priors ----
  mu ~ dnorm(0, 0.001)
  tau ~ dgamma(0.01, 0.01)
  # Likelihood ----
  for (i in 1:N) {
    # --- inside loop ---
    y[i] ~ dnorm(mu_i[i], tau)
    mu_i[i] <- alpha + beta * x[i]
    for (j in 1:M) {
      z[i, j] ~ dnorm(0, 1)
    }
  }
  sigma <- 1 / sqrt(tau)
}
data {
  for (k in 1:K) {
    w[k] <- k
  }
}
"#;

const STAN: &str = r#"functions {
  real twice(real x) {
    return 2 * x;
  }
  // --- helpers ---
  vector scale(vector v, real s) {
    return v * s;
  }
}
data {
  int<lower=0> N;
  vector[N] y;
}
parameters {
  real mu;
  real<lower=0> sigma;
}
model {
  // Priors ----
  mu ~ normal(0, 10);
  sigma ~ cauchy(0, 5);
  for (n in 1:N) {
    // --- per observation ---
    y[n] ~ normal(mu, sigma);
    for (m in 1:2) {
      target += 0;
    }
  }
}
generated quantities {
  real y_rep = normal_rng(mu, sigma);
}
"#;

#[test]
fn outline_matches_reference_for_r_script() {
    assert_same_document_outline("script.R", R_SCRIPT);
}

#[test]
fn outline_matches_reference_for_r_cells() {
    assert_same_document_outline("cells.R", R_CELLS);
}

#[test]
fn outline_matches_reference_for_rmd_and_quarto() {
    assert_same_document_outline("report.Rmd", RMD);
    assert_same_document_outline("report.qmd", RMD);
}

#[test]
fn outline_matches_reference_for_jags() {
    assert_same_document_outline("model.jags", JAGS);
}

#[test]
fn outline_matches_reference_for_stan() {
    assert_same_document_outline("model.stan", STAN);
}

/// The repository's own R, R Markdown, Quarto, JAGS, and Stan fixtures.
#[test]
fn outline_matches_reference_for_repository_fixtures() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut checked = 0;
    for dir in ["crates/raven/tests", "docs", "editors/vscode/src/test"] {
        for entry in walkdir_files(&root.join(dir)) {
            let Some(ext) = entry.extension().and_then(|e| e.to_str()) else {
                continue;
            };
            if !matches!(
                ext,
                "R" | "r" | "Rmd" | "rmd" | "qmd" | "jags" | "bug" | "stan"
            ) {
                continue;
            }
            let Ok(text) = std::fs::read_to_string(&entry) else {
                continue;
            };
            let uri = Url::from_file_path(&entry).unwrap();
            let doc = Document::new_with_uri(&text, None, &uri);
            if let Some((symbols, line_count)) = raw_document_symbols(&doc) {
                assert_same_outline(symbols, line_count, &entry.display().to_string());
                checked += 1;
            }
        }
    }
    assert!(checked > 20, "only {checked} fixture files were checked");
}

fn walkdir_files(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut files = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                if path.file_name().is_some_and(|n| n == "node_modules") {
                    continue;
                }
                stack.push(path);
            } else {
                files.push(path);
            }
        }
    }
    files.sort();
    files
}

/// Kinds weighted toward the ones the nesting rules treat specially.
fn kind_strategy() -> impl Strategy<Value = DocumentSymbolKind> {
    prop_oneof![
        3 => Just(DocumentSymbolKind::Function),
        2 => Just(DocumentSymbolKind::Loop),
        2 => Just(DocumentSymbolKind::Chunk),
        3 => Just(DocumentSymbolKind::Module),
        2 => Just(DocumentSymbolKind::Heading),
        3 => Just(DocumentSymbolKind::Variable),
        1 => Just(DocumentSymbolKind::Class),
        1 => Just(DocumentSymbolKind::Method),
    ]
}

/// A flat symbol on a small line space, so starts tie and ranges overlap.
/// Sections are `Module`/`Heading` with a level (0 is a Stan/JAGS block);
/// occasionally another kind carries a level too, and occasionally a range
/// ends before it starts.
fn symbol_strategy() -> impl Strategy<Value = (DocumentSymbolKind, u32, u32, u32, u32, Option<u32>)>
{
    (
        kind_strategy(),
        0u32..30,
        0u32..4,
        -2i32..12,
        0u32..4,
        prop_oneof![3 => Just(None), 4 => (0u32..4).prop_map(Some)],
    )
        .prop_map(|(kind, start, start_char, len, end_char, level)| {
            let end = (start as i32 + len).max(0) as u32;
            (kind, start, start_char, end, end_char, level)
        })
}

fn build_symbols(
    specs: Vec<(DocumentSymbolKind, u32, u32, u32, u32, Option<u32>)>,
) -> Vec<RawSymbol> {
    specs
        .into_iter()
        .enumerate()
        .map(|(i, (kind, start, start_char, end, end_char, level))| {
            let section_level = match kind {
                DocumentSymbolKind::Module | DocumentSymbolKind::Heading => level,
                // Rarely a non-section kind carries a level.
                _ if i % 11 == 0 => level,
                _ => None,
            };
            RawSymbol {
                name: format!("s{i}"),
                kind,
                range: Range {
                    start: Position {
                        line: start,
                        character: start_char,
                    },
                    end: Position {
                        line: end,
                        character: end_char,
                    },
                },
                selection_range: Range {
                    start: Position {
                        line: start,
                        character: start_char,
                    },
                    end: Position {
                        line: start,
                        character: start_char + 1,
                    },
                },
                detail: (i % 3 == 0).then(|| format!("d{i}")),
                section_level,
                children: Vec::new(),
            }
        })
        .collect()
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(2000))]

    /// Random flat symbol sets through all three passes.
    #[test]
    fn outline_matches_reference_for_random_symbols(
        specs in prop::collection::vec(symbol_strategy(), 0..40),
        line_count in 0u32..40,
    ) {
        assert_same_outline(build_symbols(specs), line_count, "random");
    }

    /// `nest_in_functions` alone on random trees: the reference's section
    /// nesting supplies pre-nested input, including children that are not in
    /// line order, as callers that nest by hand also do.
    #[test]
    fn nest_in_functions_matches_reference_on_pre_nested_input(
        specs in prop::collection::vec(symbol_strategy(), 0..40),
        line_count in 0u32..40,
    ) {
        let mut pre = Reference { symbols: build_symbols(specs), line_count };
        pre.compute_section_ranges();
        pre.nest_in_sections();
        let input = pre.symbols;
        let mut new = HierarchyBuilder::new(input.clone(), line_count);
        let mut old = Reference { symbols: input, line_count };
        new.nest_in_functions();
        old.nest_in_functions();
        prop_assert_eq!(convert(&new.symbols), convert(&old.symbols));
    }
}

/// Texts whose line endings, byte-order marks, and characters stress the
/// line lookups of the outline extractors.
const LINE_EDGE_CASES: &[&str] = &[
    "# Sec ----\r\nf <- function(a) {\r\n  for (i in 1:3) {\r\n    x <- i\r\n  }\r\n}\r\n",
    "\u{feff}f <- function() {\n  for (é in 1:2) {\n    y <- 1\n  }\n}\n",
    "x <- 1\nfor (i in\n  1:3)\n{\n  z <- i\n}",
    "é <- 1; ü <- function() { for (ä in 1:2) { ö <- ä } }\nwhile (TRUE) { b <- 1; break }\nrepeat {\n  r <- 1\n  break\n}\n",
    "for (i in c(1,\r\n  2,\r\n  3)) {\r\n  a <- i\r\n}\r\nfor (j in 1:2)\n\n{\n  b <- j\n}\n",
    "model {\r\n  for (i in 1:N) {\r\n    y[i] ~ dnorm(mü, tau)\r\n  }\r\n  mü ~ dnorm(0, 1); v <- 2\r\n}\r\n",
    "\u{feff}model {\n  for (i in 1:N) {\n    y[i] ~ dnorm(0, 1)\n  }\n}",
];

fn all_nodes(tree: &tree_sitter::Tree) -> Vec<tree_sitter::Node<'_>> {
    let mut nodes = Vec::new();
    let mut cursor = tree.walk();
    'walk: loop {
        nodes.push(cursor.node());
        if cursor.goto_first_child() {
            continue;
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                break 'walk;
            }
        }
    }
    nodes
}

/// `extract_loop_header` reads rows forward from the loop's own line; it must
/// return what `extract_header` returns from the full `lines()` list.
#[test]
fn loop_headers_match_the_full_line_lookup() {
    let mut loops = 0;
    for (text, file_type) in LINE_EDGE_CASES.iter().flat_map(|text| {
        [
            crate::file_type::FileType::R,
            crate::file_type::FileType::Jags,
        ]
        .map(|ft| (*text, ft))
    }) {
        let doc = Document::new_with_file_type(text, None, file_type);
        let text = doc.analysis_text();
        for node in all_nodes(doc.tree.as_ref().unwrap()) {
            if matches!(
                node.kind(),
                "for_statement" | "while_statement" | "repeat_statement"
            ) {
                assert_eq!(
                    super::extract_loop_header(node, &text),
                    super::extract_header(node, &text),
                    "{text:?} at {:?}",
                    node.start_position()
                );
                loops += 1;
            }
        }
    }
    assert!(loops >= 10, "only {loops} loops checked");
}

/// `jags_node_range` reads each node's line from its byte offsets; it must
/// match the `text.split('\n').nth(row)` lookup it replaced.
#[test]
fn jags_ranges_match_the_split_line_lookup() {
    use crate::utf16::byte_offset_to_utf16_column;
    let mut checked = 0;
    for text in LINE_EDGE_CASES {
        let doc = Document::new_with_file_type(text, None, crate::file_type::FileType::Jags);
        let text = doc.analysis_text();
        for node in all_nodes(doc.tree.as_ref().unwrap()) {
            let column = |point: tree_sitter::Point| {
                byte_offset_to_utf16_column(
                    text.split('\n').nth(point.row).unwrap_or(""),
                    point.column,
                )
            };
            let (start, end) = (node.start_position(), node.end_position());
            let expected = Range::new(
                Position::new(start.row as u32, column(start)),
                Position::new(end.row as u32, column(end)),
            );
            assert_eq!(super::jags_node_range(node, &text), expected, "{text:?}");
            checked += 1;
        }
    }
    assert!(checked > 100, "only {checked} nodes checked");
}
