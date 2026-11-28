//! Where a relay may send to and take from.
//!
//! A relay passes packets between its client and whatever address the client names. Named an
//! address inside the server's own network, it would carry the client in there: to the
//! server's other services on its loopback address, to machines beside it that trust their
//! neighbours. Whoever holds an account could look around a network they are not in. So the
//! addresses a relay deals with are those a stranger on the internet could reach anyway.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::str::FromStr;

/// A range of addresses: an address and how many of its leading bits count.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Network {
    address: IpAddr,
    prefix: u8,
}

impl Network {
    pub fn contains(&self, ip: IpAddr) -> bool {
        match (self.address, ip) {
            (IpAddr::V4(network), IpAddr::V4(ip)) => {
                let mask = u32::MAX.checked_shl(32 - u32::from(self.prefix)).unwrap_or(0);
                u32::from(network) & mask == u32::from(ip) & mask
            }
            (IpAddr::V6(network), IpAddr::V6(ip)) => {
                let mask = u128::MAX.checked_shl(128 - u32::from(self.prefix)).unwrap_or(0);
                u128::from(network) & mask == u128::from(ip) & mask
            }
            _ => false,
        }
    }
}

impl FromStr for Network {
    type Err = String;

    /// `203.0.113.0/24`, `2001:db8::/32`, or one address.
    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let wrong = || format!("{text:?} is not an address or a range of addresses like 203.0.113.0/24");
        let (address, prefix) = match text.split_once('/') {
            Some((address, prefix)) => (address, Some(prefix)),
            None => (text, None),
        };
        let address: IpAddr = address.trim().parse().map_err(|_| wrong())?;
        let most = if address.is_ipv4() { 32 } else { 128 };
        let prefix = match prefix {
            Some(prefix) => prefix.trim().parse::<u8>().ok().filter(|p| *p <= most).ok_or_else(wrong)?,
            None => most,
        };
        Ok(Self { address: plain(address), prefix })
    }
}

/// An IPv4 address in IPv6 clothes is what it is.
fn plain(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(ip, IpAddr::V4),
        IpAddr::V4(_) => ip,
    }
}

#[derive(Debug, Clone)]
pub struct PeerPolicy {
    /// Relay to private and loopback addresses as well. For a server that serves one private
    /// network, and for tests on one machine.
    pub allow_private: bool,
    /// The server's own address as clients and peers see it.
    pub own: IpAddr,
    /// The port the server listens on for clients.
    pub listen_port: u16,
    /// The ports relays are opened on, first and last.
    pub relay_ports: (u16, u16),
    /// Addresses no relay deals with, whatever else is allowed.
    pub denied: Vec<Network>,
}

impl PeerPolicy {
    pub fn allows(&self, peer: SocketAddr) -> bool {
        let ip = plain(peer.ip());
        if peer.port() == 0 || self.denied.iter().any(|network| network.contains(ip)) {
            return false;
        }
        if ip == plain(self.own) {
            return self.allows_own(peer.port());
        }
        match ip {
            IpAddr::V4(v4) => self.allows_v4(v4),
            IpAddr::V6(v6) => self.allows_v6(v6),
        }
    }

    /// The server's own address is a peer where its relays are: when both ends of a session
    /// use this server, each one's relay is the other's peer. Its other ports are whatever
    /// else runs on this machine, reached from inside, where a firewall does not look. And the
    /// port it listens on is never one: a relay sending there would be the server talking to
    /// itself.
    fn allows_own(&self, port: u16) -> bool {
        if port == self.listen_port {
            return false;
        }
        self.allow_private || (self.relay_ports.0..=self.relay_ports.1).contains(&port)
    }

    fn allows_v4(&self, ip: Ipv4Addr) -> bool {
        // Nowhere, everywhere, and many places at once are not peers under any setting.
        if ip.is_unspecified() || ip.is_broadcast() || ip.is_multicast() {
            return false;
        }
        if self.allow_private {
            return true;
        }
        let [a, b, c, _] = ip.octets();
        let inside = ip.is_loopback()
            || ip.is_private()
            || ip.is_link_local()
            // Shared address space of carriers (100.64.0.0/10) and what is reserved (240.0.0.0/4).
            || (a == 100 && (64..128).contains(&b))
            || a >= 240
            // 0.0.0.0/8: "this network".
            || a == 0
            // Set aside for protocols between a network's own machines (192.0.0.0/24), and for
            // measuring between them (198.18.0.0/15).
            || (a == 192 && b == 0 && c == 0)
            || (a == 198 && (18..20).contains(&b));
        !inside
    }

    fn allows_v6(&self, ip: Ipv6Addr) -> bool {
        if ip.is_unspecified() || ip.is_multicast() {
            return false;
        }
        if self.allow_private {
            return true;
        }
        let segments = ip.segments();
        let first = segments[0];
        let inside = ip.is_loopback()
            // Unique local (fc00::/7), link-local (fe80::/10) and the old site-local (fec0::/10).
            || (first & 0xfe00) == 0xfc00
            || (first & 0xffc0) == 0xfe80
            || (first & 0xffc0) == 0xfec0
            // IPv4 addresses written as IPv6 in the ways that are not the mapped one: the old
            // "compatible" form (::/96), and through a translator (64:ff9b::/96 and
            // 64:ff9b:1::/48). Either could name an address of the kind refused above.
            || segments[..6] == [0, 0, 0, 0, 0, 0]
            || (first == 0x64 && segments[1] == 0xff9b);
        !inside
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy(allow_private: bool) -> PeerPolicy {
        PeerPolicy { allow_private, own: "203.0.113.9".parse().unwrap(), listen_port: 3478, relay_ports: (49152, 65535), denied: Vec::new() }
    }

    fn allows(policy: &PeerPolicy, ip: &str) -> bool {
        policy.allows(SocketAddr::new(ip.parse().unwrap(), 50000))
    }

    #[test]
    fn a_relay_on_the_internet_stays_out_of_the_networks_behind_it() {
        let public = policy(false);
        for outside in ["203.0.113.7", "8.8.8.8", "100.63.255.255", "100.128.0.1", "192.0.1.1", "198.17.255.255", "198.20.0.1", "2001:db8::1", "2606:4700::1111"] {
            assert!(allows(&public, outside), "{outside}");
        }
        for inside in [
            "127.0.0.1",
            "10.0.0.5",
            "172.16.3.4",
            "172.31.255.255",
            "192.168.1.1",
            "169.254.169.254",
            "100.64.0.1",
            "100.127.255.255",
            "0.0.0.0",
            "0.1.2.3",
            "255.255.255.255",
            "224.0.0.1",
            "240.0.0.1",
            "192.0.0.8",
            "198.18.0.1",
            "198.19.255.255",
            "::1",
            "::",
            "fc00::1",
            "fd12:3456::1",
            "fe80::1",
            "fec0::1",
            "ff02::1",
            "::ffff:127.0.0.1",
            "::ffff:10.0.0.1",
            "::ffff:192.168.0.1",
            "::10.0.0.1",
            "::127.0.0.1",
            "64:ff9b::a00:1",
            "64:ff9b:1::a00:1",
        ] {
            assert!(!allows(&public, inside), "{inside}");
        }
        assert!(allows(&public, "::ffff:203.0.113.7"));
        // No port is no peer.
        assert!(!public.allows("203.0.113.7:0".parse().unwrap()));
    }

    #[test]
    fn a_relay_for_a_private_network_serves_it_and_still_not_nowhere() {
        let private = policy(true);
        for peer in ["127.0.0.1", "10.0.0.5", "192.168.1.1", "203.0.113.7", "::1", "fd12:3456::1"] {
            assert!(allows(&private, peer), "{peer}");
        }
        for never in ["0.0.0.0", "255.255.255.255", "224.0.0.1", "::", "ff02::1"] {
            assert!(!allows(&private, never), "{never}");
        }
    }

    #[test]
    fn the_servers_own_address_is_a_peer_only_where_its_relays_are() {
        let public = policy(false);
        let own = |port: u16| SocketAddr::new("203.0.113.9".parse().unwrap(), port);
        // The other end's relay on this same server.
        assert!(public.allows(own(49152)) && public.allows(own(60000)) && public.allows(own(65535)));
        // Whatever else runs on this machine, and the server itself.
        for port in [22, 53, 443, 8443, 49151, 3478] {
            assert!(!public.allows(own(port)), "{port}");
        }
        // The same address in IPv6 clothes is the same address.
        assert!(!public.allows(SocketAddr::new("::ffff:203.0.113.9".parse().unwrap(), 22)));
        // The neighbour's address is not the server's.
        assert!(public.allows(SocketAddr::new("203.0.113.10".parse().unwrap(), 22)));
        // A server for one private network (and a test on one machine) reaches its own
        // address too, and still never the port it listens on.
        let private = policy(true);
        assert!(private.allows(own(22)) && private.allows(own(50000)));
        assert!(!private.allows(own(3478)));
    }

    #[test]
    fn addresses_named_in_the_configuration_are_never_peers() {
        let network = |text: &str| text.parse::<Network>().unwrap();
        let mut policy = policy(true);
        policy.denied = vec![network("198.51.100.0/24"), network("192.0.2.7"), network("2001:db8:5::/48")];
        for denied in ["198.51.100.1", "198.51.100.255", "192.0.2.7", "::ffff:192.0.2.7", "2001:db8:5:1::9"] {
            assert!(!allows(&policy, denied), "{denied}");
        }
        for other in ["198.51.101.1", "192.0.2.8", "2001:db8:6::1", "10.0.0.1"] {
            assert!(allows(&policy, other), "{other}");
        }
        // Everything, and one address.
        assert!(network("0.0.0.0/0").contains("8.8.8.8".parse().unwrap()));
        assert!(!network("0.0.0.0/0").contains("::1".parse().unwrap()), "of the other kind");
        assert!(network("::/0").contains("2001:db8::1".parse().unwrap()));
        assert_eq!(network(" 10.1.2.3 / 8 "), network("10.1.2.3/8"));
        for wrong in ["", "10.0.0.0/33", "::/129", "10.0.0.0/-1", "ten", "10.0.0.0/"] {
            assert!(wrong.parse::<Network>().is_err(), "{wrong:?}");
        }
    }
}
