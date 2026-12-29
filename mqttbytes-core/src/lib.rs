#![no_std]
#![deny(clippy::std_instead_of_core)]
#![deny(clippy::std_instead_of_alloc)]
#![doc = include_str!("../README.md")]

#[cfg(feature = "alloc")]
extern crate alloc;

pub mod cursor;
pub mod ping;
pub mod primitives;
pub mod qos;
pub mod topic;

pub use cursor::{ReadCursor, WriteCursor, checked_add, write_remaining_length};
pub use qos::{QoS, qos};
pub use topic::{has_wildcards, matches, valid_filter, valid_topic};
