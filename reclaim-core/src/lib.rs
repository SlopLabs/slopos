//! Which file page goes when memory is short, and when memory is really out.
//!
//! Plain values in, plain values out: no clock is read, no lock taken and no
//! page touched here. The caller passes the time and does what the answer says.

#![no_std]
#![forbid(unsafe_code)]

pub mod page;
pub mod pressure;
