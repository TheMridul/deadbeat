//! deadbeat: watches long jobs and says when they stall, finish or fail.
//!
//! A library only so that the tests can drive real jobs with a clock of their
//! own; the binary is the product.

pub mod check;
pub mod cli;
pub mod clock;
pub mod probe;
pub mod store;
