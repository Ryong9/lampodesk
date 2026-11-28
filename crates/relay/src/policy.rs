//! Where a relay may send to and take from.
//!
//! A relay passes packets between its client and whatever address the client names. Named an
//! address inside the server's own network, it would carry the client in there: to the
//! server's other services on its loopback address, to machines beside it that trust their
//! neighbours. Whoever holds an account could look around a network they are not in. So the
//! addresses a relay deals with are those a stranger on the internet could reach anyway.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

#[derive(Debug, Clone, Copy)]
pub struct PeerPolicy {
    /// Relay to private and loopback addresses as well. For a server that serves one private
    /// network, and for tests on one machine.
    pub allow_private: bool,
}

impl PeerPolicy {
    pub fn allows(&self, ip: IpAddr) -> bool {
        match ip {
            IpAddr::V4(v4) => self.allows_v4(v4),
            IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
                // An IPv4 address in IPv6 clothes is judged as what it is.
                Some(v4) => self.allows_v4(v4),
                None => self.allows_v6(v6),
            },
        }
    }

    fn allows_v4(&self, ip: Ipv4Addr) -> bool {
        // Nowhere, everywhere, and many places at once are not peers under any setting.
        if ip.is_unspecified() || ip.is_broadcast() || ip.is_multicast() {
            return false;
        }
        if self.allow_private {
            return true;
        }
        let [a, b, ..] = ip.octets();
        let inside = ip.is_loopback()
            || ip.is_private()
            || ip.is_link_local()
            // Shared address space of carriers (100.64.0.0/10) and what is reserved (240.0.0.0/4).
            || (a == 100 && (64..128).contains(&b))
            || a >= 240
            // 0.0.0.0/8: "this network".
            || a == 0;
        !inside
    }

    fn allows_v6(&self, ip: Ipv6Addr) -> bool {
        if ip.is_unspecified() || ip.is_multicast() {
            return false;
        }
        if self.allow_private {
            return true;
        }
        let first = ip.segments()[0];
        let inside = ip.is_loopback()
            // Unique local (fc00::/7) and link-local (fe80::/10).
            || (first & 0xfe00) == 0xfc00
            || (first & 0xffc0) == 0xfe80;
        !inside
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn allows(policy: PeerPolicy, ip: &str) -> bool {
        policy.allows(ip.parse().unwrap())
    }

    #[test]
    fn a_relay_on_the_internet_stays_out_of_the_networks_behind_it() {
        let public = PeerPolicy { allow_private: false };
        for outside in ["203.0.113.7", "8.8.8.8", "100.63.255.255", "100.128.0.1", "2001:db8::1", "2606:4700::1111"] {
            assert!(allows(public, outside), "{outside}");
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
            "::1",
            "::",
            "fc00::1",
            "fd12:3456::1",
            "fe80::1",
            "ff02::1",
            "::ffff:127.0.0.1",
            "::ffff:10.0.0.1",
            "::ffff:192.168.0.1",
        ] {
            assert!(!allows(public, inside), "{inside}");
        }
        assert!(allows(public, "::ffff:203.0.113.7"));
    }

    #[test]
    fn a_relay_for_a_private_network_serves_it_and_still_not_nowhere() {
        let private = PeerPolicy { allow_private: true };
        for peer in ["127.0.0.1", "10.0.0.5", "192.168.1.1", "203.0.113.7", "::1", "fd12:3456::1"] {
            assert!(allows(private, peer), "{peer}");
        }
        for never in ["0.0.0.0", "255.255.255.255", "224.0.0.1", "::", "ff02::1"] {
            assert!(!allows(private, never), "{never}");
        }
    }
}
