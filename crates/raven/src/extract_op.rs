//! Shared AST-shape predicate for the RHS of R's `extract_operator`
//! (`obj$field`, `obj@slot`).
//!
//! Centralized here so both `is_structural_non_reference` (in `handlers.rs`)
//! and `qualified_resolve::resolve_qualified_member` cannot drift in their
//! understanding of "this identifier is the structural member-name half of
//! `$`/`@`, not a free-variable reference".

use tree_sitter::Node;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExtractOp {
    Dollar,
    At,
}

/// If `node` is the RHS identifier of an `extract_operator` (`foo$bar` or
/// `foo@bar`), return the LHS node and the operator kind. Otherwise `None`.
///
/// Tree-sitter-r exposes the operator's children via `child_by_field_name`
/// (`lhs`, `rhs`, `operator`); we use those rather than positional indexing.
pub fn extract_operator_rhs(node: Node) -> Option<(Node, ExtractOp)> {
    if node.kind() != "identifier" {
        return None;
    }
    extract_operator_rhs_under(node, node.parent())
}

/// [`extract_operator_rhs`] for a caller that already holds `node.parent()`
/// as `parent`, which saves the descent from the root that finding it costs.
pub(crate) fn extract_operator_rhs_under<'a>(
    node: Node<'a>,
    parent: Option<Node<'a>>,
) -> Option<(Node<'a>, ExtractOp)> {
    if node.kind() != "identifier" {
        return None;
    }
    let parent = parent?;
    if parent.kind() != "extract_operator" {
        return None;
    }
    let rhs = parent.child_by_field_name("rhs")?;
    if rhs.id() != node.id() {
        return None;
    }
    let lhs = parent.child_by_field_name("lhs")?;
    let op_node = parent.child_by_field_name("operator")?;
    let op = op_from_node(op_node)?;
    Some((lhs, op))
}

/// Map a `$`/`@` operator node to [`ExtractOp`]. Returns `None` for any other
/// node kind.
pub fn op_from_node(op_node: Node) -> Option<ExtractOp> {
    match op_node.kind() {
        "$" => Some(ExtractOp::Dollar),
        "@" => Some(ExtractOp::At),
        _ => None,
    }
}
