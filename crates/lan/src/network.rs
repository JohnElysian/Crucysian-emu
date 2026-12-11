//! Which addresses are this PC's own local network: the physical adapters it is
//! plugged into, never a VPN or any other virtual one.
use anyhow::{Result, ensure};
use std::{
    net::{IpAddr, Ipv4Addr, SocketAddr},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::{ERROR_BUFFER_OVERFLOW, ERROR_SUCCESS},
    NetworkManagement::{
        IpHelper::{
            FreeMibTable, GAA_FLAG_INCLUDE_GATEWAYS, GAA_FLAG_SKIP_ANYCAST,
            GAA_FLAG_SKIP_DNS_SERVER, GAA_FLAG_SKIP_MULTICAST, GetAdaptersAddresses, GetIfEntry2,
            GetIfTable2, IP_ADAPTER_ADDRESSES_LH, MIB_IF_ROW2, MIB_IF_TABLE2, SendARP,
        },
        Ndis::IfOperStatusUp,
    },
    Networking::WinSock::{AF_INET, SOCKADDR, SOCKADDR_IN},
};

/// How long one look at the adapters is used for (a cable can be plugged in).
const FRESH: Duration = Duration::from_secs(2);
/// MIB_IF_ROW2's HardwareInterface flag: a real network card.
const HARDWARE: u8 = 1;
/// IANA interface types.
const IF_TYPE_LOOPBACK: u32 = 24;
const IF_TYPE_WIFI: u32 = 71;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Adapter {
    pub name: String,
    pub address: Ipv4Addr,
    pub prefix: u8,
    /// A real card (or Wi-Fi, or a switch standing in for a real card).
    pub physical: bool,
    pub wifi: bool,
    pub router: Option<Ipv4Addr>,
}
impl Adapter {
    fn holds(&self, ip: Ipv4Addr) -> bool {
        let mask = mask(self.prefix);
        u32::from(ip) & mask == u32::from(self.address) & mask
    }
    /// Everyone on this network.
    pub fn broadcast(&self) -> Ipv4Addr {
        Ipv4Addr::from(u32::from(self.address) | !mask(self.prefix))
    }
    /// The other addresses on this network, when there are few enough to ask each one.
    pub fn neighbours(&self) -> Vec<Ipv4Addr> {
        if !(22..=30).contains(&self.prefix) {
            return Vec::new();
        }
        let first = u32::from(self.address) & mask(self.prefix);
        let last = u32::from(self.broadcast());
        (first + 1..last)
            .map(Ipv4Addr::from)
            .filter(|ip| *ip != self.address)
            .collect()
    }
}
fn mask(prefix: u8) -> u32 {
    u32::MAX
        .checked_shl(32 - u32::from(prefix.min(32)))
        .unwrap_or(0)
}
fn home_address(ip: Ipv4Addr) -> bool {
    ip.is_private() || ip.is_link_local()
}

/// The network adapters that are up now.
#[derive(Clone, Debug, Default)]
pub struct Network {
    pub adapters: Vec<Adapter>,
}
impl Network {
    pub fn now() -> Result<Arc<Self>> {
        static LAST: Mutex<Option<(Instant, Arc<Network>)>> = Mutex::new(None);
        let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((at, network)) = last.as_ref()
            && at.elapsed() < FRESH
        {
            return Ok(Arc::clone(network));
        }
        let network = Arc::new(Self {
            adapters: windows::adapters()?,
        });
        *last = Some((Instant::now(), Arc::clone(&network)));
        Ok(network)
    }
    /// The adapters a LAN connection may use.
    pub fn local(&self) -> impl Iterator<Item = &Adapter> {
        self.adapters
            .iter()
            .filter(|a| a.physical && home_address(a.address))
    }
    /// The local adapter a neighbour is reached through.
    pub fn adapter_for(&self, peer: Ipv4Addr) -> Option<&Adapter> {
        self.local()
            .find(|a| peer != a.address && home_address(peer) && a.holds(peer))
    }
    /// This PC, or a neighbour on one of its physical networks.
    pub fn near(&self, peer: Ipv4Addr) -> bool {
        peer.is_loopback() || (home_address(peer) && self.local().any(|a| a.holds(peer)))
    }
    /// A connection between these two ends stays inside this PC, or comes from another
    /// PC on the one physical network this PC is on. A program here using this PC's own
    /// network address is neither.
    pub fn admits(&self, local: SocketAddr, peer: SocketAddr) -> bool {
        match (local.ip(), peer.ip()) {
            (IpAddr::V4(l), IpAddr::V4(p)) if l.is_loopback() || p.is_loopback() => {
                l.is_loopback() && p.is_loopback()
            }
            (IpAddr::V4(l), IpAddr::V4(p)) => {
                self.local()
                    .any(|a| a.address == l && home_address(p) && a.holds(p))
                    && !self.adapters.iter().any(|a| a.address == p)
            }
            _ => false,
        }
    }
}

/// The hardware address of whatever answers at `ip` on the network of the adapter at
/// `from`. Nothing can hide from this and still be on the network. May block for seconds.
pub fn hardware_address(ip: Ipv4Addr, from: Ipv4Addr) -> Option<[u8; 6]> {
    windows::hardware_address(ip, from)
}

#[allow(unsafe_code)]
mod windows {
    use super::*;

    pub(super) fn hardware_address(ip: Ipv4Addr, from: Ipv4Addr) -> Option<[u8; 6]> {
        let mut bytes = [0u8; 8];
        let mut length = bytes.len() as u32;
        // SAFETY: `length` bytes are writable at `bytes`.
        let status = unsafe {
            SendARP(
                u32::from(ip).to_be(),
                u32::from(from).to_be(),
                bytes.as_mut_ptr().cast(),
                &mut length,
            )
        };
        (status == ERROR_SUCCESS && length == 6).then(|| {
            let mut address = [0; 6];
            address.copy_from_slice(&bytes[..6]);
            address
        })
    }

    pub(super) fn adapters() -> Result<Vec<Adapter>> {
        let flags = GAA_FLAG_INCLUDE_GATEWAYS
            | GAA_FLAG_SKIP_ANYCAST
            | GAA_FLAG_SKIP_MULTICAST
            | GAA_FLAG_SKIP_DNS_SERVER;
        let mut size: u32 = 32 * 1024;
        // u64 keeps the structures aligned.
        let mut buffer: Vec<u64> = Vec::new();
        let mut status = ERROR_BUFFER_OVERFLOW;
        for _ in 0..4 {
            buffer.resize(size as usize / 8 + 1, 0);
            // SAFETY: `size` bytes are writable at `buffer`, which outlives every read below.
            status = unsafe {
                GetAdaptersAddresses(
                    u32::from(AF_INET),
                    flags,
                    std::ptr::null(),
                    buffer.as_mut_ptr().cast(),
                    &mut size,
                )
            };
            if status != ERROR_BUFFER_OVERFLOW {
                break;
            }
        }
        // ERROR_NO_DATA: no adapter has an address, so there is no network at all.
        if status == 232 {
            return Ok(Vec::new());
        }
        ensure!(
            status == ERROR_SUCCESS,
            "Windows could not list this PC's network adapters ({status})"
        );
        // A Hyper-V external switch takes over a real card's address and copies its MAC.
        let cards = hardware_macs();
        let mut adapters = Vec::new();
        let mut next: *const IP_ADAPTER_ADDRESSES_LH = buffer.as_ptr().cast();
        while !next.is_null() {
            // SAFETY: Windows linked these structures inside `buffer`.
            let adapter = unsafe { &*next };
            next = adapter.Next;
            if adapter.OperStatus != IfOperStatusUp || adapter.IfType == IF_TYPE_LOOPBACK {
                continue;
            }
            // SAFETY: both members of the union hold the same index.
            let index = unsafe { adapter.Anonymous1.Anonymous.IfIndex };
            let length = (adapter.PhysicalAddressLength as usize).min(8);
            let mac = &adapter.PhysicalAddress[..length];
            let physical = adapter.IfType == IF_TYPE_WIFI
                || is_hardware(index)
                || (length == 6 && cards.iter().any(|card| card == mac));
            // SAFETY: a null-terminated name inside `buffer`.
            let name = unsafe { wide(adapter.FriendlyName) };
            let mut router = None;
            let mut gateway = adapter.FirstGatewayAddress;
            while !gateway.is_null() && router.is_none() {
                // SAFETY: linked inside `buffer`, and null or valid.
                unsafe {
                    router = ipv4((*gateway).Address.lpSockaddr).filter(|ip| !ip.is_unspecified());
                    gateway = (*gateway).Next;
                }
            }
            let mut address = adapter.FirstUnicastAddress;
            while !address.is_null() {
                // SAFETY: as above.
                unsafe {
                    let entry = &*address;
                    address = entry.Next;
                    let Some(ip) = ipv4(entry.Address.lpSockaddr) else {
                        continue;
                    };
                    adapters.push(Adapter {
                        name: name.clone(),
                        address: ip,
                        prefix: entry.OnLinkPrefixLength,
                        physical,
                        wifi: adapter.IfType == IF_TYPE_WIFI,
                        router,
                    });
                }
            }
        }
        Ok(adapters)
    }
    /// SAFETY: `socket` is null, or a socket address of the family it says it is.
    unsafe fn ipv4(socket: *const SOCKADDR) -> Option<Ipv4Addr> {
        // SAFETY: as the caller promises; the family is checked first.
        unsafe {
            if socket.is_null() || (*socket).sa_family != AF_INET {
                return None;
            }
            let v4 = &*socket.cast::<SOCKADDR_IN>();
            Some(Ipv4Addr::from(u32::from_be(v4.sin_addr.S_un.S_addr)))
        }
    }

    fn is_hardware(index: u32) -> bool {
        // SAFETY: an all-zero MIB_IF_ROW2 with its index set is what GetIfEntry2 fills in.
        unsafe {
            let mut row: MIB_IF_ROW2 = std::mem::zeroed();
            row.InterfaceIndex = index;
            GetIfEntry2(&mut row) == ERROR_SUCCESS
                && row.InterfaceAndOperStatusFlags._bitfield & HARDWARE != 0
        }
    }
    /// The MAC of every real card that is up, including one whose address a switch took.
    fn hardware_macs() -> Vec<Vec<u8>> {
        let mut table: *mut MIB_IF_TABLE2 = std::ptr::null_mut();
        // SAFETY: Windows allocates the table; its rows are copied before it is freed.
        unsafe {
            if GetIfTable2(&mut table) != ERROR_SUCCESS || table.is_null() {
                return Vec::new();
            }
            let rows =
                std::slice::from_raw_parts((*table).Table.as_ptr(), (*table).NumEntries as usize);
            let macs = rows
                .iter()
                .filter(|row| {
                    row.InterfaceAndOperStatusFlags._bitfield & HARDWARE != 0
                        && row.OperStatus == IfOperStatusUp
                        && row.PhysicalAddressLength == 6
                        && row.PhysicalAddress[..6] != [0; 6]
                })
                .map(|row| row.PhysicalAddress[..6].to_vec())
                .collect();
            FreeMibTable(table.cast());
            macs
        }
    }
    unsafe fn wide(text: *const u16) -> String {
        if text.is_null() {
            return String::new();
        }
        let mut length = 0;
        // SAFETY: the caller passes a null-terminated string.
        unsafe {
            while length < 256 && *text.add(length) != 0 {
                length += 1;
            }
            String::from_utf16_lossy(std::slice::from_raw_parts(text, length))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn adapter(address: &str, prefix: u8, physical: bool) -> Adapter {
        Adapter {
            name: "test".into(),
            address: address.parse().unwrap(),
            prefix,
            physical,
            wifi: false,
            router: None,
        }
    }

    #[test]
    fn only_this_pc_and_its_own_physical_network_are_let_in() {
        let network = Network {
            adapters: vec![
                adapter("192.168.1.9", 24, true),
                adapter("10.147.20.3", 24, false), // a VPN
                adapter("81.2.69.160", 24, true),  // a public address on a real card
            ],
        };
        for (local, peer, expected) in [
            ("127.0.0.1:1", "127.0.0.1:2", true),
            ("192.168.1.9:1", "192.168.1.5:2", true),
            ("192.168.1.9:1", "192.168.2.5:2", false), // behind a router
            ("192.168.1.9:1", "8.8.8.8:2", false),     // the internet
            ("10.147.20.3:1", "10.147.20.7:2", false), // the VPN
            ("81.2.69.160:1", "81.2.69.142:2", false),
            ("127.0.0.1:1", "192.168.1.5:2", false),
            ("192.168.1.9:1", "127.0.0.1:2", false),
            ("192.168.1.9:1", "192.168.1.9:2", false),
        ] {
            assert_eq!(
                network.admits(local.parse().unwrap(), peer.parse().unwrap()),
                expected,
                "{local} {peer}"
            );
        }
        assert!(network.near(Ipv4Addr::new(192, 168, 1, 5)));
        assert!(!network.near(Ipv4Addr::new(10, 147, 20, 7)));
        assert!(!network.near(Ipv4Addr::new(81, 2, 69, 142)));
        let home = &network.adapters[0];
        assert_eq!(home.broadcast(), Ipv4Addr::new(192, 168, 1, 255));
        assert_eq!(home.neighbours().len(), 253);
        assert!(adapter("10.0.0.1", 8, true).neighbours().is_empty());
    }

    #[test]
    fn windows_lists_this_pcs_adapters() {
        let network = Network::now().unwrap();
        assert!(network.adapters.iter().all(|a| !a.address.is_loopback()));
        assert!(
            network
                .adapters
                .iter()
                .all(|a| a.router != Some(Ipv4Addr::UNSPECIFIED))
        );
    }
}
