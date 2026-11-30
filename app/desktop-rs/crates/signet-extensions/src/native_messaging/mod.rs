//! Native messaging: host manifests, stdio framing and the host process, as Chrome does them.
//!
//! `manifest` finds and checks the host manifest (`<name>.json`) in the OS locations Chrome uses, `frame` is the wire
//! format (a 4 byte native endian length, then UTF-8 JSON), `process` runs the host and ties its life to the port.
//! The error texts are Chrome's.

pub mod frame;
pub mod manifest;
pub mod process;

/// The host name is not a valid one.
pub const INVALID_NAME: &str = "Invalid native messaging host name specified.";
/// No manifest of that name in any location.
pub const NOT_FOUND: &str = "Specified native messaging host not found.";
/// The manifest does not list the extension in `allowed_origins`.
pub const FORBIDDEN: &str = "Access to the specified native messaging host is forbidden.";
/// The process could not be started.
pub const START_FAILED: &str = "Failed to start native messaging host.";
/// The process ended while the port was open.
pub const HOST_EXITED: &str = "Native host has exited.";
/// A frame was too large or not JSON.
pub const COMMUNICATION: &str = "Error when communicating with the native messaging host.";
