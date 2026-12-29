//! One connection of a node as an operator reads it: whom it is with, who opened it and what
//! it is for.

use core::fmt;
use std::net::SocketAddr;

use crate::discovery_stats::DialKind;

/// Who opened a connection, and for one the node dialed what it is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConnectionKind {
    /// The peer dialed the node.
    Inbound,
    /// The node dialed the peer.
    Outbound(DialKind),
}

/// One connection of the node, the feeler's included.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ConnectionSummary {
    /// The address the connection is with: for a peer that dialed the node, the address it
    /// dialed from, not one it listens at.
    pub addr: SocketAddr,
    pub kind: ConnectionKind,
    /// Whether the node took the peer's handshake.
    pub is_handshaken: bool,
}

impl fmt::Display for ConnectionSummary {
    /// As a log shows it: `10.0.0.7:9000 outbound full_relay`, with ` no-handshake` after it
    /// until the node takes the peer's handshake.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self {
            addr,
            kind,
            is_handshaken,
        } = self;
        match kind {
            ConnectionKind::Inbound => write!(formatter, "{addr} inbound")?,
            ConnectionKind::Outbound(dial_kind) => {
                write!(formatter, "{addr} outbound {}", dial_kind.name())?;
            }
        }
        if !is_handshaken {
            formatter.write_str(" no-handshake")?;
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "connection_summary_test.rs"]
mod connection_summary_test;
