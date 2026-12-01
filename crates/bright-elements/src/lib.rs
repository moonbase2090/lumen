//! The one crate that depends on Lunatui, the native client library, and on
//! Graphite, the design-token library.
//!
//! It holds the pinned dependencies and nothing else. Nothing in the terminal,
//! the decoder, the holder or the sealed layers depends on this crate, so the
//! dependencies are outside their closures. The scripting host or another
//! feature takes them into the terminal later, in its own change.

#![forbid(unsafe_code)]

/// The Lunatui core types (cells, grid, styles, geometry), at the pinned
/// revision.
pub use lunatui_core as core;

/// The Graphite core types (design tokens), at the pinned revision.
pub use graphite_core as graphite;
