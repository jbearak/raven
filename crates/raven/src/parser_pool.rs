//
// parser_pool.rs
//
// Thread-local parser pool for efficient parser reuse
//

use std::cell::RefCell;
use tree_sitter::{Parser, Tree};

thread_local! {
    static PARSER: RefCell<Parser> = RefCell::new({
        let mut parser = Parser::new();
        parser.set_language(&tree_sitter_r::LANGUAGE.into())
            .expect("Failed to set R language");
        parser
    });
}

/// Execute a function with a thread-local parser instance.
/// The parser is reused across calls on the same thread.
/// Production analysis must use `parse_r` so the tree is depth-checked.
pub fn with_parser<F, R>(f: F) -> R
where
    F: FnOnce(&mut Parser) -> R,
{
    PARSER.with(|parser| f(&mut parser.borrow_mut()))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct NestingError {
    pub(crate) depth: usize,
    pub(crate) limit: usize,
}

impl std::fmt::Display for NestingError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "File is nested too deeply to analyze (depth {}, limit {})",
            self.depth, self.limit
        )
    }
}

/// Parse R for analysis, including stand-alone snippets and closed files.
pub(crate) fn parse_r(text: &str) -> Result<Tree, NestingError> {
    parse_r_with_old_tree(text, None)
}

pub(crate) fn parse_r_with_old_tree(
    text: &str,
    old_tree: Option<&Tree>,
) -> Result<Tree, NestingError> {
    let tree = with_parser(|parser| parser.parse(text, old_tree))
        .expect("the R parser has a language and no timeout");
    check_depth(tree)
}

/// Reject the tree before even the first package or metadata walk. Count
/// edges from the root, including anonymous tokens and recovery nodes.
pub(crate) fn check_depth(tree: Tree) -> Result<Tree, NestingError> {
    let limit = crate::analysis_stack::nesting_limit();
    match walk_depth(&tree, limit).over_limit {
        Some(depth) => Err(NestingError { depth, limit }),
        None => Ok(tree),
    }
}

/// What [`walk_depth`] found, and how many nodes it visited to find it.
struct DepthWalk {
    /// The tree's depth, exact, when it exceeds the limit.
    over_limit: Option<usize>,
    #[cfg_attr(not(test), expect(dead_code, reason = "tests check the pruning"))]
    visited: usize,
}

/// Find whether `tree` is deeper than `limit`, without descending into any
/// subtree that cannot be. Every parse and every on-type indentation reparse
/// runs this, so it must not cost a visit per node. A subtree of `n` nodes
/// reaches at most `n - 1` levels below its root, and tree-sitter stores each
/// node's `descendant_count`, so a typical file costs one visit per top-level
/// statement. Only subtrees that fit are skipped, so when the tree exceeds the
/// limit, the deepest path is walked and the reported depth is exact.
///
/// Depth is tracked on each move: `TreeCursor::depth()` scans the cursor
/// stack, which would make this walk quadratic on precisely the chains it
/// must handle.
fn walk_depth(tree: &Tree, limit: usize) -> DepthWalk {
    let mut cursor = tree.walk();
    let mut depth = 0;
    let mut max_depth = 0;
    let mut visited = 0;
    'walk: loop {
        visited += 1;
        let deepest_possible = depth + cursor.node().descendant_count() - 1;
        if deepest_possible > limit && cursor.goto_first_child() {
            depth += 1;
            max_depth = max_depth.max(depth);
            continue;
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                break 'walk;
            }
            depth -= 1;
        }
    }
    DepthWalk {
        over_limit: (max_depth > limit).then_some(max_depth),
        visited,
    }
}

/// Collect non-extra (non-comment) children of a tree-sitter node.
///
/// Filters out "extra" nodes (comments, whitespace injections) so that
/// positional indexing into the child list is reliable.
pub(crate) fn non_extra_children<'a>(
    node: tree_sitter::Node<'a>,
    cursor: &mut tree_sitter::TreeCursor<'a>,
) -> Vec<tree_sitter::Node<'a>> {
    node.children(cursor).filter(|c| !c.is_extra()).collect()
}

/// The ancestors of `node`, nearest first: its parent, then its grandparent,
/// and so on up to the root. Yields exactly the nodes that repeated
/// [`tree_sitter::Node::parent`] calls return.
///
/// Use this for any loop that climbs more than one level. Tree-sitter nodes
/// store no parent pointer, so each `Node::parent` call descends from the root
/// to find it. A climb written as `while let Some(parent) = current.parent()`
/// therefore costs one root descent per level, which is quadratic in the
/// node's depth. This function pays for a single descent however far the caller
/// climbs, the same price as one `Node::parent` call. On a 2000-term `+` chain
/// that turns minutes of per-identifier climbing into milliseconds (issue #882).
pub(crate) fn ancestors<'tree>(
    node: tree_sitter::Node<'tree>,
) -> impl Iterator<Item = tree_sitter::Node<'tree>> {
    // SAFETY: `node` borrows its tree for `'tree`, so the tree pointer inside
    // the raw node is live for that lifetime. `ts_tree_root_node` only reads the
    // tree, and the root it returns belongs to that same tree.
    let root = unsafe {
        tree_sitter::Node::from_raw(tree_sitter::ffi::ts_tree_root_node(node.into_raw().tree))
    };
    // Same walk as tree-sitter's `ts_node_parent`, keeping every node it passes
    // instead of only the last one. Ordinary code nests well under 32 levels,
    // so this is one allocation.
    let mut chain = Vec::with_capacity(32);
    if root.id() != node.id() {
        let mut current = root;
        loop {
            chain.push(current);
            match current.child_with_descendant(node) {
                Some(next) if next.id() != node.id() => current = next,
                _ => break,
            }
        }
    }
    chain.into_iter().rev()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nesting_limit_counts_depth_not_siblings_and_is_inclusive() {
        // Exercise only the iterative check here. Recursive analysis of
        // a tree at the limit needs the binary's large stacks.
        let limit = crate::analysis_stack::nesting_limit();
        let sum = |terms| format!("1\n{}1\n2\n", "1 + ".repeat(terms - 1));
        assert!(parse_r(&sum(limit)).is_ok());
        assert_eq!(
            parse_r(&sum(limit + 1)).unwrap_err(),
            NestingError {
                depth: limit + 1,
                limit
            }
        );
    }

    /// The depth of `tree` from a walk of every node.
    fn full_depth(tree: &tree_sitter::Tree) -> usize {
        let mut cursor = tree.walk();
        let mut depth = 0;
        let mut max_depth = 0;
        loop {
            if cursor.goto_first_child() {
                depth += 1;
                max_depth = max_depth.max(depth);
                continue;
            }
            while !cursor.goto_next_sibling() {
                if !cursor.goto_parent() {
                    return max_depth;
                }
                depth -= 1;
            }
        }
    }

    #[test]
    fn pruned_depth_walk_matches_a_full_walk() {
        let chain = |terms: usize| format!("{}1\n", "1 + ".repeat(terms));
        let flat = "x <- f(a, b[1])\n".repeat(2000);
        let deep_among_shallow = format!("{flat}{}{flat}", chain(300));
        let nested_calls = format!("{}x{}\n", "f(".repeat(200), ")".repeat(200));
        let malformed = format!("{flat}x <- ]] {}x{}\n", "f(".repeat(200), ")".repeat(150));
        let parse = |code: &str| with_parser(|parser| parser.parse(code, None)).unwrap();
        let mut trees = vec![
            ("chain", parse(&chain(300))),
            ("flat", parse(&flat)),
            ("deep among shallow", parse(&deep_among_shallow)),
            ("nested calls", parse(&nested_calls)),
            ("malformed", parse(&malformed)),
        ];
        assert!(trees[4].1.root_node().has_error());

        // An incremental reparse that deepens the chain, as on-type
        // indentation reparses an edited tree.
        let mut old_tree = parse(&deep_among_shallow);
        let at = tree_sitter::Point::new(2000, 0);
        old_tree.edit(&tree_sitter::InputEdit {
            start_byte: flat.len(),
            old_end_byte: flat.len(),
            new_end_byte: flat.len() + 4,
            start_position: at,
            old_end_position: at,
            new_end_position: tree_sitter::Point::new(2000, 4),
        });
        let edited = format!("{flat}1 + {}{flat}", chain(300));
        let reparsed = with_parser(|parser| parser.parse(&edited, Some(&old_tree))).unwrap();
        assert_eq!(full_depth(&reparsed), full_depth(&parse(&edited)));
        trees.push(("incremental", reparsed));

        for (shape, tree) in &trees {
            let depth = full_depth(tree);
            for limit in [0, 1, 2, depth / 2, depth - 1, depth, depth + 1, 10_000] {
                assert_eq!(
                    walk_depth(tree, limit).over_limit,
                    (depth > limit).then_some(depth),
                    "{shape}: limit {limit}, depth {depth}"
                );
            }
        }

        // A shallow file costs one visit per statement plus the root.
        assert_eq!(walk_depth(&trees[1].1, 100).visited, 2001);
    }

    /// Every node of `tree`, in preorder, without recursion.
    fn all_nodes(tree: &tree_sitter::Tree) -> Vec<tree_sitter::Node<'_>> {
        let mut nodes = Vec::new();
        let mut cursor = tree.walk();
        loop {
            nodes.push(cursor.node());
            if cursor.goto_first_child() {
                continue;
            }
            while !cursor.goto_next_sibling() {
                if !cursor.goto_parent() {
                    return nodes;
                }
            }
        }
    }

    fn assert_ancestors_match_parent_calls(code: &str) {
        let tree = with_parser(|parser| parser.parse(code, None)).expect("parse should succeed");
        for node in all_nodes(&tree) {
            let mut expected = Vec::new();
            let mut current = node;
            while let Some(parent) = current.parent() {
                expected.push(parent.id());
                current = parent;
            }
            let actual: Vec<usize> = ancestors(node).map(|ancestor| ancestor.id()).collect();
            assert_eq!(
                actual,
                expected,
                "ancestors of {} node at bytes {:?} in {code:?}",
                node.kind(),
                node.byte_range()
            );
        }
    }

    #[test]
    fn ancestors_match_repeated_parent_calls() {
        for code in [
            "",
            "x",
            "x <- 1",
            "f <- function(a, b = a + 1) {\n  if (a) b else g(a)[[1]]$name\n}\n",
            "library(dplyr)\nmtcars |> filter(mpg > 20) |> summarise(n = n())\n",
            "y ~ a + b + c + (d | e)",
            "# only a comment\n",
            "x <- c(1, # trailing comment\n  2)\n",
            r#"s <- r"(raw string)"; t <- 'two' ; `back tick` <- NULL"#,
        ] {
            assert_ancestors_match_parent_calls(code);
        }
    }

    /// Zero-width MISSING nodes and ERROR subtrees take the special paths in
    /// tree-sitter's descent, so they are where the single descent could
    /// disagree with repeated `Node::parent` calls.
    #[test]
    fn ancestors_match_repeated_parent_calls_on_malformed_code() {
        for code in [
            "f(",
            "f(a, ",
            "x <- ",
            "if (",
            "function(x",
            "a +",
            "((((",
            "))))",
            "x[[1",
            "f(a = , b)",
            "x <- function(a) { if (a) { b } else",
            "1 +* 2\ny <- )\nz <- 3",
            "foo(bar(baz(",
            "x <- 'unterminated\ny <- 2",
            "for (i in ) {}",
            "a %>% \n",
        ] {
            assert_ancestors_match_parent_calls(code);
        }
    }

    /// The same equivalence over every R file in the repo's fixture, demo, and
    /// docs-example corpora, so real code (not only hand-picked snippets) backs
    /// the claim that `ancestors` is a drop-in for a `Node::parent` climb.
    #[test]
    fn ancestors_match_repeated_parent_calls_across_the_corpus() {
        let repo = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let mut pending = vec![
            repo.join("crates/raven/tests/fixtures"),
            repo.join("demo"),
            repo.join("docs/examples"),
        ];
        let mut files = 0;
        while let Some(dir) = pending.pop() {
            for entry in std::fs::read_dir(&dir).expect("corpus directory is readable") {
                let path = entry.expect("corpus entry is readable").path();
                if path.is_dir() {
                    pending.push(path);
                } else if path
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("r"))
                    && let Ok(code) = std::fs::read_to_string(&path)
                {
                    assert_ancestors_match_parent_calls(&code);
                    files += 1;
                }
            }
        }
        assert!(files > 50, "corpus walk found only {files} R files");
    }

    #[test]
    fn ancestors_of_root_is_empty() {
        let tree = with_parser(|parser| parser.parse("x <- 1", None)).expect("parse");
        assert_eq!(ancestors(tree.root_node()).count(), 0);
    }

    #[test]
    fn test_parser_initialized_with_r_language() {
        // Parser should be able to parse R code
        let result = with_parser(|parser| parser.parse("x <- 1", None).is_some());
        assert!(result, "Parser should successfully parse R code");
    }

    #[test]
    fn test_parser_reuse_on_same_thread() {
        // Multiple calls should succeed (reusing same parser)
        let result1 = with_parser(|parser| parser.parse("a <- 1", None).is_some());
        let result2 = with_parser(|parser| parser.parse("b <- 2", None).is_some());
        let result3 = with_parser(|parser| parser.parse("c <- 3", None).is_some());

        assert!(result1 && result2 && result3, "All parses should succeed");
    }

    #[test]
    fn test_parser_state_reset_between_uses() {
        // Parse a complete program
        let tree1 = with_parser(|parser| parser.parse("function(x) { x + 1 }", None));
        assert!(tree1.is_some());

        // Parse a different program - should work independently
        let tree2 = with_parser(|parser| parser.parse("y <- 42", None));
        assert!(tree2.is_some());

        // Verify trees are independent by checking their structure differs
        let tree1 = tree1.unwrap();
        let tree2 = tree2.unwrap();
        let root1 = tree1.root_node();
        let root2 = tree2.root_node();
        // Both roots are "program", but their children should differ
        assert_eq!(root1.kind(), "program");
        assert_eq!(root2.kind(), "program");
        // First child of tree1 is a function_definition, tree2 is a binary_operator (assignment)
        let child1 = root1.child(0).map(|n| n.kind());
        let child2 = root2.child(0).map(|n| n.kind());
        assert_ne!(child1, child2, "Trees should have different structure");
    }

    #[test]
    fn test_non_extra_children_filters_comments() {
        // R code with a comment between assignment children
        let code = "x <- # a comment\n  1";
        let tree = with_parser(|p| p.parse(code, None)).expect("parse should succeed");
        let root = tree.root_node();
        // The program root's first non-extra child is the binary_operator (assignment)
        let mut cursor = root.walk();
        let top_children = non_extra_children(root, &mut cursor);
        assert_eq!(top_children.len(), 1);
        let assignment = top_children[0];
        assert_eq!(assignment.kind(), "binary_operator");

        // The binary_operator has 3 real children (lhs, op, rhs) plus the comment
        let total = assignment.child_count();
        let mut cursor2 = assignment.walk();
        let filtered = non_extra_children(assignment, &mut cursor2);
        assert_eq!(filtered.len(), 3, "should have lhs, op, rhs");
        assert!(
            total > 3,
            "unfiltered count ({total}) should exceed 3 because of the comment"
        );
    }
}

// ============================================================================
// Property Tests for Parser Instance Reuse
// Property 3: Parser Instance Reuse - validates Requirements 2.1, 2.2
// ============================================================================

#[cfg(test)]
mod property_tests {
    use super::*;
    use proptest::prelude::*;

    /// Generate valid R code snippets for parsing
    fn r_code_snippet() -> impl Strategy<Value = String> {
        prop_oneof![
            "[a-z][a-z0-9_]{0,5}".prop_map(|name| format!("{} <- 1", name)),
            "[a-z][a-z0-9_]{0,5}".prop_map(|name| format!("{} <- function(x) x + 1", name)),
            "[a-z][a-z0-9_]{0,5}".prop_map(|name| format!("print({})", name)),
            Just("x <- 1\ny <- 2".to_string()),
            Just("for (i in 1:10) print(i)".to_string()),
        ]
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(100))]

        /// Property 3: For any sequence of R code snippets parsed on the same thread,
        /// the parser instance should be reused and all parses should succeed.
        #[test]
        fn prop_parser_instance_reuse(
            snippets in prop::collection::vec(r_code_snippet(), 1..10)
        ) {
            // All parses should succeed using the same thread-local parser
            for snippet in &snippets {
                let result = with_parser(|parser| parser.parse(snippet, None));
                prop_assert!(result.is_some(), "Parser should successfully parse: {}", snippet);
            }
        }

        /// Property 3 extended: Parser should handle varied code complexity
        #[test]
        fn prop_parser_handles_varied_complexity(
            simple in r_code_snippet(),
            complex in r_code_snippet()
        ) {
            // Parse simple code first
            let result1 = with_parser(|parser| parser.parse(&simple, None));
            prop_assert!(result1.is_some());

            // Parse complex code - should work independently
            let result2 = with_parser(|parser| parser.parse(&complex, None));
            prop_assert!(result2.is_some());

            // Parse simple again - parser state should not affect result
            let result3 = with_parser(|parser| parser.parse(&simple, None));
            prop_assert!(result3.is_some());
        }
    }
}
