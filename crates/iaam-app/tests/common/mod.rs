//! Shared helpers for this crate's integration test binaries.

#[allow(dead_code)]
#[path = "../../src/test_log.rs"]
mod test_log;

pub(crate) use test_log::Log;
