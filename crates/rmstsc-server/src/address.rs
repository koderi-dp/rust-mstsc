//! Which client addresses may connect at all.

use std::net::IpAddr;

/// Which client addresses the server accepts connections from. A connection from any other
/// address is closed as soon as it is accepted, before anything is read from it.
#[derive(Clone, Copy, Debug, Default)]
pub enum AddressPolicy {
    /// Loopback, private (RFC 1918), link-local, and IPv6 unique-local and link-local addresses:
    /// the machine itself and the networks a home or office router hands out.
    #[default]
    PrivateNetworks,
    /// Any address. The server is then reachable from wherever its port is.
    Any,
    /// The addresses this function allows (an embedder's own rule; tests).
    Custom(fn(IpAddr) -> bool),
}

impl AddressPolicy {
    pub fn allows(&self, ip: IpAddr) -> bool {
        match self {
            Self::PrivateNetworks => is_private_or_local(ip),
            Self::Any => true,
            Self::Custom(allows) => allows(ip.to_canonical()),
        }
    }
}

/// Loopback, private, link-local or IPv6 unique-local. An IPv4 address mapped into IPv6
/// (`::ffff:a.b.c.d`) is judged as the IPv4 address.
pub fn is_private_or_local(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(v4) => v4.is_loopback() || v4.is_private() || v4.is_link_local(),
        IpAddr::V6(v6) => v6.is_loopback() || v6.is_unique_local() || v6.is_unicast_link_local(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(text: &str) -> IpAddr {
        text.parse().expect("test address")
    }

    #[test]
    fn private_and_local_addresses_are_allowed_by_default() {
        let policy = AddressPolicy::default();
        for allowed in [
            "127.0.0.1",
            "127.5.6.7",
            "10.0.0.1",
            "10.255.255.255",
            "172.16.0.1",
            "172.31.255.254",
            "192.168.1.20",
            "169.254.10.10",
            "::1",
            "fd00::1",
            "fc12:3456::1",
            "fe80::1",
            "::ffff:192.168.1.20",
            "::ffff:127.0.0.1",
        ] {
            assert!(policy.allows(ip(allowed)), "{allowed} must be allowed");
        }
    }

    #[test]
    fn public_and_odd_addresses_are_refused_by_default() {
        let policy = AddressPolicy::default();
        for refused in [
            "8.8.8.8",
            "1.1.1.1",
            "172.15.255.255",
            "172.32.0.1",
            "192.169.0.1",
            "100.64.0.1",
            "0.0.0.0",
            "255.255.255.255",
            "224.0.0.1",
            "2001:db8::1",
            "2a00:1450:4001::1",
            "::",
            "ff02::1",
            "fec0::1",
            "::ffff:8.8.8.8",
        ] {
            assert!(!policy.allows(ip(refused)), "{refused} must be refused");
        }
    }

    #[test]
    fn any_allows_everything() {
        assert!(AddressPolicy::Any.allows(ip("8.8.8.8")));
        assert!(AddressPolicy::Any.allows(ip("2001:db8::1")));
    }

    #[test]
    fn a_custom_rule_sees_mapped_addresses_as_ipv4() {
        let policy = AddressPolicy::Custom(|ip| ip == IpAddr::from([10, 1, 2, 3]));
        assert!(policy.allows(ip("::ffff:10.1.2.3")));
        assert!(!policy.allows(ip("127.0.0.1")));
    }
}
