//! Output formats.

mod json;
mod text;

pub use json::json;
pub(crate) use text::NEEDS_UPTIME;
pub use text::{printable, text};
