//! MIME as Python's `email` package reads it, as far as the outbound bridge uses it: the same parts, the same body and
//! attachment choice, the same decoding. The reference is the comparison test, which runs both over the same messages.

mod charsets;
pub mod decode;
pub mod header;
mod neutral;
mod tables;
mod tree;

pub use neutral::{Attachment, Calendar, Inline, Message, Text, parse_message};
pub use tree::{Body, Part, parse};
