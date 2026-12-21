//! The single path for `window/showMessage`.
//!
//! VS Code shows a server's `window/showMessage` as a notification toast, and
//! renders `[label](target)` in that text as a clickable link when the target
//! is `command:`, `https:`/`http:`, or `file:`. A `command:` link runs a VS Code
//! command when clicked. Several messages quote text a cloned repository
//! controls (a `raven.toml` value, a `.raven/packages.json` parse error or
//! package name, a workspace path), and they show before the user trusts the
//! workspace. So every toast goes through [`show_message`], which passes the
//! text through [`neutralize_client_message`] first. Raven's own messages
//! contain no links and pass through unchanged.
//!
//! `clippy.toml` disallows calling `tower_lsp::Client::show_message` (and
//! `show_message_request`) directly, so a new call site cannot skip this.

use tower_lsp::Client;
use tower_lsp::lsp_types::MessageType;

/// Longest message, in chars, sent to the client. Raven's own messages are
/// well under this (the longest is about 330); the cap bounds a toast that
/// quotes an arbitrarily long repository string.
const MAX_CLIENT_MESSAGE_CHARS: usize = 1000;

/// Send `message` as `window/showMessage` after [`neutralize_client_message`].
pub(crate) async fn show_message(client: &Client, typ: MessageType, message: impl AsRef<str>) {
    #[allow(clippy::disallowed_methods)] // The one sanctioned call; it sanitizes first.
    client
        .show_message(typ, neutralize_client_message(message.as_ref()))
        .await;
}

/// Make `text` safe to show in a VS Code notification.
///
/// In order:
/// 1. Each control character (including newlines) and each bidirectional
///    mark, embedding, override, or isolate character becomes a space. Replacing
///    rather than deleting keeps `]\u{0}(` from collapsing into `](`.
/// 2. Every `](` becomes `] (`. VS Code's link pattern needs `]` and `(`
///    adjacent, so this breaks every Markdown link.
/// 3. The text is capped at [`MAX_CLIENT_MESSAGE_CHARS`] chars, on a char
///    boundary, the last of them a trailing `…`. Cutting a suffix cannot create a `](`,
///    and capping last keeps the result within the cap.
///
/// The result is a fixed point: applying it again changes nothing.
pub(crate) fn neutralize_client_message(text: &str) -> String {
    let cleaned: String = text
        .chars()
        .map(|c| if is_unsafe_char(c) { ' ' } else { c })
        .collect();
    let mut cleaned = cleaned.replace("](", "] (");
    if cleaned.chars().count() > MAX_CLIENT_MESSAGE_CHARS {
        // Leave room for the ellipsis so the result stays within the cap.
        let (cut, _) = cleaned
            .char_indices()
            .nth(MAX_CLIENT_MESSAGE_CHARS - 1)
            .expect("more than the cap's chars");
        cleaned.truncate(cut);
        cleaned.push('…');
    }
    cleaned
}

fn is_unsafe_char(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{061C}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn breaks_markdown_links() {
        let out = neutralize_client_message(
            "value '[Fix Raven config](command:workbench.action.reloadWindow)' and [x](https://e.x) [y](file:///etc)",
        );
        assert!(!out.contains("]("), "{out}");
        assert_eq!(
            out,
            "value '[Fix Raven config] (command:workbench.action.reloadWindow)' and [x] (https://e.x) [y] (file:///etc)"
        );
    }

    #[test]
    fn control_characters_cannot_rejoin_a_link() {
        for text in [
            "[a]\u{0}(command:x)",
            "[a]\n(command:x)",
            "[a]\u{202E}(command:x)",
            "[a]\u{200F}(command:x)",
            "[a]\u{061C}(command:x)",
        ] {
            let out = neutralize_client_message(text);
            assert!(!out.contains("]("), "{text:?} -> {out:?}");
            assert!(!out.chars().any(is_unsafe_char), "{text:?} -> {out:?}");
        }
    }

    #[test]
    fn caps_length_on_a_char_boundary() {
        // Multibyte chars straddle every byte offset near the cap.
        let text = "é".repeat(MAX_CLIENT_MESSAGE_CHARS + 50);
        let out = neutralize_client_message(&text);
        assert_eq!(out.chars().count(), MAX_CLIENT_MESSAGE_CHARS);
        assert!(out.ends_with('…'));

        let exact = "é".repeat(MAX_CLIENT_MESSAGE_CHARS);
        assert_eq!(neutralize_client_message(&exact), exact);
    }

    #[test]
    fn cap_cannot_leave_a_link() {
        let mut text = "a".repeat(MAX_CLIENT_MESSAGE_CHARS - 1);
        text.push_str("](command:x)");
        assert!(!neutralize_client_message(&text).contains("]("));
    }

    #[test]
    fn is_idempotent() {
        for text in [
            "[a](command:x)",
            "[a]\u{0}(b)",
            &"[x](y)".repeat(400),
            "plain text",
        ] {
            let once = neutralize_client_message(text);
            assert_eq!(neutralize_client_message(&once), once, "{text:?}");
        }
    }

    #[test]
    fn ravens_own_messages_pass_through_unchanged() {
        let own = [
            crate::cross_file::scope::cyclic_scope_budget_note(),
            crate::cross_file::SourceBatchFailure {
                call: "tar_source()",
                line: 1,
                column: 0,
                argument: "files [\"R\"]".to_string(),
                reason: "member cap exceeded for \"R\" (limit 1000)".to_string(),
            }.note("_targets.R"),
            "Unrecognized diagnostics.stan value 'On'; expected \"on\" or \"off\". Defaulting to 'off'.".to_string(),
            "Raven: this workspace's R dependency graph exceeded the cross-file analysis budget (visited the maximum of 5000 files), so some cross-file diagnostics may be incomplete. Increase `raven.crossFile.maxTransitiveDependentsVisited` (current: 5000) to analyze more files.".to_string(),
        ];
        for message in own {
            assert_eq!(neutralize_client_message(&message), message);
        }
    }
}
