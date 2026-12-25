//! R help text and HTML rendering.
//!
//! - `text` — plain Rd2txt rendering used by hover/completion.
//! - `html` — HTML rendering via R subprocess (`tools::Rd2HTML`).
//! - `validate` — input validation for help topic names.
//! - `runtime` — which R a lookup runs and how workspace trust starts it.
//! - `process` — the long-lived R that renders text; `text` falls back to one R
//!   per topic. HTML always runs one R per topic.

mod cache;
mod html;
mod process;
mod rewrite;
mod runtime;
mod sanitize;
mod text;
mod types;
mod validate;

pub use cache::HtmlHelpCache;
pub use html::get_help_html;
pub use runtime::HelpRuntime;
pub use text::*;
pub use types::{HelpHtml, HelpHtmlError};
pub use validate::is_valid_help_topic;
