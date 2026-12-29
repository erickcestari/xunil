//! The network stack, from Ethernet frames up.
//!
//! It does no I/O and never reads a clock: frames go through [`Device`] and the
//! caller passes the time in. That lets the same code run over a Linux TAP
//! device (`examples/hello_server/`) and in the kernel, and lets tests simulate
//! loss and timeouts without waiting.

#![no_std]

#[cfg(test)]
extern crate std;

mod arp;
mod arp_table;
mod buffer;
mod checksum;
mod connection;
mod device;
mod ethernet;
mod icmp;
mod ipv4;
mod rtt;
mod stack;
mod summary;
mod tcp;

pub use connection::Connection;
pub use device::{Device, MAX_FRAME, TransmitError};
pub use ethernet::EthernetFrame;
pub use ipv4::Ipv4Config;
pub use stack::{ConnectionId, Stack};
