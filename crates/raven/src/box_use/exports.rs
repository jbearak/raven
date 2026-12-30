//
// box_use/exports.rs
//
// Parse a box module's exported interface.
//

//! Box module export parsing.
//!
//! A box module declares what it exports through one of two explicit
//! mechanisms, or falls back to a legacy default:
//!
//! 1. **`box::export(a, b, c)`** — unquoted static names. The union over all
//!    **top-level** `box::export()` calls in the file is the export set;
//!    `box::export()` calls nested inside a function body do **not** count.
//!    `box::export()` with no arguments is an explicit *empty* export set (a
//!    fully private module).
//! 2. **`#' @export`** roxygen tags on top-level definitions and on top-level
//!    `box::use()` imports (the latter *re-exports* the imported names).
//!
//! These two mechanisms are **mutually exclusive**, and `box::export()`
//! **overrides** `#' @export`: box itself consults `@export` tags only when the
//! module contains no `box::export()` call. So when any top-level
//! `box::export()` call is present, the export set is exactly the union of
//! those calls' names and every `#' @export` tag is ignored (issue #662, draft
//! problem #3). Only when there is no such call do `#' @export` tags define the
//! interface. A call in a block, such as an `if`, may not run:
//! it overrides nothing, but no name can then be proved absent.
//!
//! If **either** explicit mechanism appears, the export set is authoritative
//! ([`ExportMode::Explicit`]), or may be missing names
//! ([`ExportMode::ExplicitIncomplete`]). If **neither** appears, the module
//! exports every default-visible top-level name — i.e. every top-level binding
//! whose name does not begin with a dot. That marker-less default is
//! deliberately **not** computed here from a parallel assignment parser: it is
//! derived at resolution time from Raven's live, function-scope- and
//! `rm()`-aware top-level artifacts (see
//! [`super::resolve::resolve_module_export_set`] and
//! [`crate::cross_file::scope::live_top_level_exports`]).
//!
//! # Re-exports
//!
//! A `#' @export` on a `box::use()` re-exports what the import brought in.
//! Package and explicit-relative namespace aliases are known immediately.
//! Qualified namespace aliases and named, renamed, and wildcard attachments
//! are recorded symbolically in [`BoxExports::reexports`] and
//! resolved against the imported source's export boundary. This prevents a
//! stale/private source member from being re-exported merely because its name
//! appeared in the declaration, while preserving wildcard re-exports exactly.
//!
//! Privacy is preserved: a non-exported top-level name never crosses the
//! boundary, and a transitively-imported name is exported only when it is
//! explicitly re-exported.

use std::collections::BTreeSet;

use tree_sitter::{Node, Tree};

use super::detect::{is_box_use_call, parse_use_call_node};
use super::{BoxExports, BoxImport};
use serde::{Deserialize, Serialize};

/// How a module's export set was determined.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ExportMode {
    /// At least one `box::export()` call or `#' @export` tag was present; the
    /// set is authoritative (absence may be diagnosed).
    Explicit,
    /// Export markers are present, but the set may be missing names, so it is not
    /// authoritative for absence. Either a `#' @export` tag marks an expression
    /// whose name can't be read, such as `setGeneric("area", ...)`, or a
    /// `box::export()` call or a tag may not take effect.
    ExplicitIncomplete,
    /// No export marker is sure to take effect, so the set is every
    /// default-visible top-level name, which resolution adds. Not authoritative
    /// for absence (dynamic bindings may be missed).
    LegacyDefault,
}

/// Parse a module's *explicit* export set.
///
/// Returns `Some` only when the file uses an explicit export mechanism
/// (`box::export()` and/or `#' @export`). When none is sure to take effect, the
/// mode is [`ExportMode::LegacyDefault`] and resolution adds the default names.
/// Returns `None` for a marker-less file; the marker-less legacy default is
/// derived at resolution time from live top-level artifacts, not here (see
/// [`super::resolve::resolve_module_export_set`]).
///
/// This split keeps [`CrossFileMetadata`](crate::cross_file::CrossFileMetadata)
/// from labelling every ordinary R script as a module: only files with box
/// export markers carry a stored export set.
///
/// Precedence (draft problem #3): a top-level `box::export()` call **overrides**
/// `#' @export`. If any is present, the result is exactly the union of the calls
/// and all `#' @export` tags are ignored; otherwise `#' @export` tags define the
/// set. A call inside a block or another call, such as an `if`, may not run. It
/// makes the set incomplete, and overrides nothing by itself.
pub fn parse_box_exports(tree: &Tree, content: &str) -> Option<BoxExports> {
    let root = tree.root_node();

    // (1) box::export(...) calls. A top-level one overrides @export entirely: the
    // export set is exactly their union and #' @export tags are not consulted.
    let calls = box_export_calls(root, content);
    if calls.certain {
        return Some(BoxExports {
            members: calls.members,
            mode: calls.mode,
            reexports: Vec::new(),
        });
    }

    // (2) #' @export tags on top-level definitions and box::use imports.
    let lines: Vec<&str> = content.lines().collect();
    let mut members = calls.members;
    let mut reexports: Vec<BoxImport> = Vec::new();
    let mut saw_export_tag = false;
    let mut mode = calls.mode;
    for child in root.children(&mut root.walk()) {
        // Skip comments before scanning upward for a tag: each scan crosses
        // every comment line above, so scanning from each of N consecutive
        // comments was quadratic.
        if child.kind() == "comment" {
            continue;
        }
        let start_line = child.start_position().row;
        let Some(tag) = export_tag_above(&lines, start_line) else {
            continue;
        };
        let plain = tag == ExportTag::Plain;
        if !plain {
            mode = ExportMode::ExplicitIncomplete;
        }
        if is_box_use_call(child, content) {
            saw_export_tag |= plain;
            // Re-export: the local names this import binds. Re-exports are
            // module-level, so function_scoped is false here.
            for imp in parse_use_call_node(child, content, false) {
                // Qualified imports may have no known search root and remain
                // inert. Keep their namespace aliases symbolic until detached
                // resolution, just as attachments need their source boundary.
                let qualified = matches!(imp.spec, super::BoxSpec::SearchPathModule { .. });
                if !qualified && let Some(alias) = imp.effective_alias() {
                    members.insert(alias);
                }
                if qualified || !imp.attach.is_empty() {
                    reexports.push(imp);
                }
            }
        } else if let Some(name) = top_level_defined_name(child, content) {
            saw_export_tag |= plain;
            members.insert(name);
        } else {
            mode = ExportMode::ExplicitIncomplete;
        }
    }

    if !saw_export_tag {
        // Nothing certain replaces the marker-less rule. A marker that may take
        // effect still adds to it, since that rule leaves out dot names and
        // imports.
        if mode == ExportMode::Explicit {
            return None;
        }
        mode = ExportMode::LegacyDefault;
    }
    Some(BoxExports {
        members,
        mode,
        reexports,
    })
}

/// The `box::export(...)` calls outside function bodies.
struct BoxExportCalls {
    members: BTreeSet<String>,
    /// Whether any call is a top-level statement, and so certain to run.
    certain: bool,
    /// Incomplete when any call isn't.
    mode: ExportMode,
}

fn box_export_calls(root: Node, content: &str) -> BoxExportCalls {
    let mut found = BoxExportCalls {
        members: BTreeSet::new(),
        certain: false,
        mode: ExportMode::Explicit,
    };
    if !content.contains("export") {
        return found;
    }
    let mut cursor = root.walk();
    loop {
        let node = cursor.node();
        if is_box_export_call(node, content) {
            if cursor.depth() == 1 {
                found.certain = true;
            } else {
                found.mode = ExportMode::ExplicitIncomplete;
            }
            if let Some(args) = node.child_by_field_name("arguments") {
                for child in args.children(&mut args.walk()) {
                    // Only positional, statically-named arguments.
                    if child.kind() == "argument"
                        && child.child_by_field_name("name").is_none()
                        && let Some(value) = child.child_by_field_name("value")
                        && let Some(name) = static_name(value, content)
                    {
                        found.members.insert(name);
                    }
                }
            }
        } else if node.kind() != "function_definition" && cursor.goto_first_child() {
            continue;
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                return found;
            }
        }
    }
}

/// True when `node` is a `call` whose function is `box::export`.
pub(crate) fn is_box_export_call(node: Node, content: &str) -> bool {
    node.kind() == "call"
        && node
            .child_by_field_name("function")
            .is_some_and(|function| is_box_export_function(function, content))
}

/// True for a call-function node spelling `box::export`.
fn is_box_export_function(node: Node, content: &str) -> bool {
    if node.kind() != "namespace_operator" {
        return false;
    }
    let side = |field: &str| {
        node.child_by_field_name(field)
            .map(|n| &content[n.byte_range()])
    };
    side("lhs") == Some("box") && side("rhs") == Some("export")
}

/// The static name expressed by an identifier or string-literal node.
fn static_name(node: Node, content: &str) -> Option<String> {
    match node.kind() {
        "identifier" => {
            let raw = &content[node.byte_range()];
            Some(
                raw.strip_prefix('`')
                    .and_then(|inner| inner.strip_suffix('`'))
                    .unwrap_or(raw)
                    .to_string(),
            )
        }
        "string" => {
            let raw = &content[node.byte_range()];
            let bytes = raw.as_bytes();
            if bytes.len() >= 2 {
                let first = bytes[0];
                let last = bytes[bytes.len() - 1];
                if (first == b'"' || first == b'\'' || first == b'`') && first == last {
                    return Some(raw[1..raw.len() - 1].to_string());
                }
            }
            Some(raw.to_string())
        }
        _ => None,
    }
}

/// The name a top-level statement binds, if any.
///
/// Handles `name <- ...`, `name = ...`, `name <<- ...`, and the right-assign
/// forms `... -> name`, `... ->> name`. The name side must be a bare identifier
/// or a string literal.
fn top_level_defined_name(node: Node, content: &str) -> Option<String> {
    if node.kind() != "binary_operator" {
        return None;
    }
    let op = node.child_by_field_name("operator")?;
    let op_text = &content[op.byte_range()];
    let name_node = match op_text {
        "<-" | "=" | "<<-" => node.child_by_field_name("lhs")?,
        "->" | "->>" => node.child_by_field_name("rhs")?,
        _ => return None,
    };
    static_name(name_node, content)
}

/// How a `#' @export` tag is written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExportTag {
    Plain,
    /// Whitespace follows the tag. Box's parser means to allow that, but box
    /// 1.2.3 ignores such a tag, so whether it counts depends on the version.
    TrailingSpace,
}

/// The `#' @export` roxygen tag in the comment lines immediately above (0-based)
/// `def_line`, if any.
///
/// Scans upward through the source region since the previous expression. Blank
/// and comment-only lines are permitted, matching `{box}`'s `add_comments()` /
/// `has_export_tag()` parser; a preceding non-comment expression ends the region.
fn export_tag_above(lines: &[&str], def_line: usize) -> Option<ExportTag> {
    let mut found = None;
    let mut i = def_line;
    while i > 0 {
        i -= 1;
        let trimmed = lines.get(i).map(|l| l.trim_start()).unwrap_or("");
        match export_tag(trimmed) {
            Some(ExportTag::Plain) => return Some(ExportTag::Plain),
            Some(ExportTag::TrailingSpace) => found = Some(ExportTag::TrailingSpace),
            None => {}
        }
        if trimmed.starts_with('#') || trimmed.is_empty() {
            // Comments and whitespace-only lines remain in the source region
            // attached to the next expression.
            continue;
        }
        // A preceding non-comment expression ends the region.
        break;
    }
    found
}

/// The `@export` tag that `line` holds, if it is a `#'` comment with one (and no
/// trailing name, as box's `@export` takes no argument). Like roxygen2, box
/// accepts more than one leading `#`.
fn export_tag(line: &str) -> Option<ExportTag> {
    let rest = line
        .strip_prefix('#')?
        .trim_start_matches('#')
        .strip_prefix('\'')?
        .trim_start()
        .strip_prefix("@export")?;
    match rest {
        "" => Some(ExportTag::Plain),
        _ if rest.trim().is_empty() => Some(ExportTag::TrailingSpace),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tree_sitter::Parser;

    fn parse(code: &str) -> Tree {
        let mut parser = Parser::new();
        parser
            .set_language(&tree_sitter_r::LANGUAGE.into())
            .unwrap();
        parser.parse(code, None).unwrap()
    }

    fn explicit(code: &str) -> Option<BoxExports> {
        parse_box_exports(&parse(code), code)
    }

    #[test]
    fn box_export_call_union() {
        let code = "box::export(a, b)\nbox::export(c)\n";
        let ex = explicit(code).unwrap();
        assert_eq!(ex.mode, ExportMode::Explicit);
        assert_eq!(
            ex.members,
            ["a", "b", "c"].into_iter().map(String::from).collect()
        );
        assert!(ex.reexports.is_empty());
    }

    #[test]
    fn backticked_exports_use_bare_member_identity() {
        let code = "box::export(`%>%`)\n#' @export\n`pipe op` <- function(x) x\n";
        let ex = explicit(code).unwrap();
        assert_eq!(
            ex.members,
            ["%>%"].into_iter().map(String::from).collect(),
            "box::export overrides the roxygen export and strips syntax backticks"
        );

        let tagged = explicit("#' @export\n`pipe op` <- function(x) x\n").unwrap();
        assert_eq!(
            tagged.members,
            ["pipe op"].into_iter().map(String::from).collect()
        );
    }

    #[test]
    fn empty_box_export_is_explicit_zero() {
        let ex = explicit("box::export()\nfoo <- function() 1\n").unwrap();
        assert_eq!(ex.mode, ExportMode::Explicit);
        assert!(ex.members.is_empty());
    }

    #[test]
    fn box_export_overrides_export_tags() {
        // Draft problem #3: a box::export() call wins; the #' @export tag on
        // `bar` is ignored and does NOT union in.
        let code = "#' @export\nbar <- function() 2\nbox::export(a)\n";
        let ex = explicit(code).unwrap();
        assert_eq!(ex.mode, ExportMode::Explicit);
        assert_eq!(ex.members, ["a"].into_iter().map(String::from).collect());
        assert!(!ex.members.contains("bar"));
    }

    #[test]
    fn box_export_inside_function_is_ignored() {
        // A box::export() nested in a function body does not count; the
        // top-level #' @export tag governs instead.
        let code = "#' @export\nfoo <- function() {\n  box::export(hidden)\n}\n";
        let ex = explicit(code).unwrap();
        assert_eq!(ex.members, ["foo"].into_iter().map(String::from).collect());
        assert!(!ex.members.contains("hidden"));
    }

    #[test]
    fn export_tag_on_definition() {
        let code = "#' @export\nfoo <- function() 1\n\nbar <- function() 2\n";
        let ex = explicit(code).unwrap();
        assert_eq!(ex.mode, ExportMode::Explicit);
        assert_eq!(ex.members, ["foo"].into_iter().map(String::from).collect());
    }

    #[test]
    fn export_tag_with_intervening_doc_lines() {
        let code = "#' Title.\n#'\n#' @export\nfoo <- function() 1\n";
        let ex = explicit(code).unwrap();
        assert_eq!(ex.members, ["foo"].into_iter().map(String::from).collect());
    }

    #[test]
    fn export_tag_reexports_box_use() {
        let code = "#' @export\nbox::use(dr = dplyr, ./mod[helper])\n";
        let ex = explicit(code).unwrap();
        assert!(ex.members.contains("dr"));
        assert!(!ex.members.contains("helper"));
        assert_eq!(ex.reexports.len(), 1);
    }

    #[test]
    fn wildcard_reexport_is_recorded_symbolically() {
        // Draft problem #4: `#' @export box::use(./mod[...])` cannot enumerate
        // members statically, so it is recorded as a symbolic re-export rather
        // than silently dropped.
        let code = "#' @export\nbox::use(./mod[...])\n";
        let ex = explicit(code).unwrap();
        assert_eq!(ex.reexports.len(), 1);
        assert!(matches!(
            ex.reexports[0].spec,
            crate::box_use::BoxSpec::LocalModule { .. }
        ));
        assert!(
            ex.reexports[0]
                .attach
                .iter()
                .any(|a| matches!(a, crate::box_use::BoxAttach::Wildcard))
        );
    }

    #[test]
    fn no_markers_yields_none() {
        // Marker-less file: no stored export set; the legacy default is derived
        // from live artifacts at resolution time, not here.
        let code = "foo <- function() 1\n.private <- 2\nbar = 3\n";
        assert!(explicit(code).is_none());
    }

    #[test]
    fn right_assign_export_tag_defines_name() {
        // top_level_defined_name handles right-assign under an @export tag.
        let code = "#' @export\n1 -> foo\n";
        let ex = explicit(code).unwrap();
        assert!(ex.members.contains("foo"));
    }

    #[test]
    fn export_tag_crosses_blank_and_plain_comment_lines() {
        let code = "#' @export\n\n# explanatory comment\n\nfoo <- 1\n";
        let ex = explicit(code).expect("blank/comment-only lines stay in the export region");
        assert_eq!(ex.members, ["foo"].into_iter().map(String::from).collect());
    }

    #[test]
    fn a_tagged_expression_without_a_readable_name_makes_the_set_incomplete() {
        let code = "#' @export\nf <- 1\n#' @export\nsetGeneric(\"area\", g)\nprivate <- 2\n";
        let ex = explicit(code).unwrap();
        assert_eq!(ex.mode, ExportMode::ExplicitIncomplete);
        assert!(ex.members.iter().eq(["f"]));
        assert_eq!(ex.to_export_set().membership("area"), None);
    }

    #[test]
    fn a_conditional_box_export_makes_the_set_incomplete() {
        let code =
            "box::export(a)\nif (x) {\n  box::export(b)\n}\nf <- function() box::export(c)\n";
        let ex = explicit(code).unwrap();
        assert_eq!(ex.mode, ExportMode::ExplicitIncomplete);
        assert!(ex.members.iter().eq(["a", "b"]));
    }

    #[test]
    fn markers_that_may_not_take_effect_keep_the_marker_less_rule() {
        for code in [
            "if (x) box::export(a)\na <- 1\n",
            "#' @export \na <- 1\nb <- 2\n",
        ] {
            let ex = explicit(code).unwrap();
            assert_eq!(ex.mode, ExportMode::LegacyDefault, "{code:?}");
            assert!(ex.members.iter().eq(["a"]), "{code:?}");
        }
        let ex = explicit("#' @export\nsetGeneric(\".area\", g)\n").unwrap();
        assert_eq!(ex.mode, ExportMode::LegacyDefault);
        assert!(ex.members.is_empty());
        for code in [
            "#' @export\na <- 1\nif (x) box::export(b)\n",
            "#' @export\na <- 1\n#' @export \nb <- 2\n",
        ] {
            let ex = explicit(code).unwrap();
            assert_eq!(ex.mode, ExportMode::ExplicitIncomplete, "{code:?}");
            assert!(ex.members.iter().eq(["a", "b"]), "{code:?}");
        }
    }

    #[test]
    fn an_export_tag_may_have_more_than_one_hash() {
        let ex = explicit("#' @export\na <- 1\n##' @export\nb <- 2\n## @export\nc <- 3\n").unwrap();
        assert!(ex.members.iter().eq(["a", "b"]));
        assert_eq!(ex.mode, ExportMode::Explicit);
    }
}
