//! stepcast records a browser session as a local, redacted, step-by-step report.
//!
//! The binary is a thin wrapper around this library so each part can be
//! tested on its own.

pub mod cli;
pub mod host;
pub mod image;
pub mod json;
pub mod mcp;
pub mod paths;
pub mod protocol;
pub mod redact;
pub mod report;
