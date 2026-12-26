//! The Argus wire port (MT-215 AC215-2): one MCP server for every desktop host.
//!
//! The transport, sessions, leases, attribution, tools, binding file and window registry were moved here from the egui
//! host without changing any request or response. A host implements [`WireHost`]; the egui host keeps thin adapters in
//! `handshake_native::mcp`, and a toolkit-free host uses the ready-made [`plain`] facade.

pub mod argus;
pub mod attribution;
pub mod binding;
pub mod diagnostics;
pub mod host;
pub mod leases;
pub mod plain;
pub mod server;
pub mod session;
pub mod tools;

pub use host::*;
