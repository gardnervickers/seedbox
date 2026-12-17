//! Allocation-free instruction decoding for the experimental PV guest.
//! The boundary example owns layout, emission and the test ELF.
#![no_std]
#![forbid(unsafe_code)]

pub mod aarch64;
pub mod block;
pub mod policy;
