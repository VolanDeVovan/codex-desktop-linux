//! The desktop Skydive runs on: what it offers (`survey`), which of its
//! monitors a session shares (`outputs`), the portal session that shares it
//! (`portal`), and what the model is told about it (`describe`).

pub mod describe;
pub mod outputs;
pub mod portal;
pub mod survey;

pub use outputs::{Output, Rect, SharedOutput, Transform};
pub use portal::{Bus, Refused, ScreenShare, Stream};
pub use survey::{Plan, Route, Surfaces, Survey, Unsupported, survey};
