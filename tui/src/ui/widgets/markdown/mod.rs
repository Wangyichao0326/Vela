//! Markdown, CJK column wrapping, and lazy syntax highlighting pipeline.

mod adapter;
mod highlight;
mod table;
mod wrap;

pub(crate) use adapter::render_mapped_markdown;
pub use highlight::{style_diff_or_preview_line, warm_up_highlighter};
pub(crate) use wrap::{mapped_spans, wrap_code_spans, wrap_plain_text_by, wrap_styled_spans};
pub use wrap::{truncate_with_ellipsis, wrap_plain_text};
