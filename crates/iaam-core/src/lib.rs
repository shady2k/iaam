//! Investment accounting core.
//!
//! Pure synchronous functions over a loaded data slice.
//! No I/O, `async`, `Mutex`, or dependencies on other workspace crates.
//! See §3.1 of the specification.

pub mod batch;
pub mod bond;
pub mod category;
pub mod contour;
pub mod custody;
pub mod dates;
pub mod event;
pub mod goal;
pub mod ids;
pub mod instrument;
pub mod money;
pub mod numeric;
pub mod operation;
pub mod perimeter;
pub mod period_close;
pub mod projection;
pub mod reconciliation;
pub mod report;
pub mod retirement;
pub mod retraction;
pub mod returns;
pub mod rules;
pub mod settlement;
pub mod valuation;
