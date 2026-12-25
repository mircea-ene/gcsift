//! Output formats.

mod chart;
mod content;
mod html;
mod json;
mod text;

pub(crate) use content::NEEDS_UPTIME;
pub use content::printable;
pub use html::html;
pub use json::json;
pub use text::text;
