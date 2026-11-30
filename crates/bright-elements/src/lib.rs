//! The one crate that depends on Lunatui, the native client library.
//!
//! It holds the pinned dependency and nothing else. Nothing in the terminal,
//! the decoder, the holder or the sealed layers depends on this crate, so the
//! dependency is outside their closures. The scripting host or another feature
//! takes the dependency into the terminal later, in its own change.

#![forbid(unsafe_code)]

/// The Lunatui core types (cells, grid, styles, geometry), at the pinned
/// revision.
pub use lunatui_core as core;
