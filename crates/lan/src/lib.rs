//! LAN play: the one door other PCs on the same network use to reach this server, and
//! the rules both ends follow. The game and web listeners themselves never leave
//! 127.0.0.1; the door carries proven LAN connections to them.
//!
//! A connection is let in only from this PC or from the physical network this PC is
//! plugged into ([`Network::admits`]), only over one hop ([`ONE_HOP`]), and only when
//! nothing between the two ends has rewritten an address ([`Hello`]).
mod awake;
mod door;
mod network;
mod program;
mod wire;

pub use door::{BoundDoor, Door, OwnPorts, bind_door};
pub use network::{Adapter, Network, hardware_address};
pub use program::{is_eve, listening_program, peer_program, running_programs};
pub use wire::{
    Channel, HELLO_BYTES, Hello, Identity, PROBE_BYTES, Refusal, SIGNATURE_BYTES, ServerCard,
    parse_probe, parse_reply, probe, server_id, verify_hello,
};

/// The server's LAN door, TCP and UDP.
pub const PORT: u16 = 26002;
/// Where a joining PC's own EVE connects: that PC's link, never the server directly.
pub const LINK_GAME_PORT: u16 = 26100;
pub const LINK_WEB_PORT: u16 = 26101;
/// The IP time-to-live of every LAN packet. A router drops a packet that arrives with
/// one hop left, so nothing sent here can leave the local network.
pub const ONE_HOP: u32 = 1;
