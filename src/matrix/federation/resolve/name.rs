//! Parsing of Matrix server names: `<host>[:<port>]`.
//!
//! The grammar is the one in the spec's appendix: the host is an IPv4
//! literal, a bracketed IPv6 literal, or a DNS name; the port is optional.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

/// Longest DNS name the grammar allows.
const MAX_HOST_LEN: usize = 255;
/// Longest DNS label.
const MAX_LABEL_LEN: usize = 63;
/// Longest port text: `65535`.
const MAX_PORT_DIGITS: usize = 5;

/// The host half of a server name.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Host {
    /// An IPv4 or IPv6 literal.
    Ip(IpAddr),
    /// A DNS name, lowercased.
    Name(String),
}

/// A parsed server name.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ServerName {
    /// The host.
    host: Host,
    /// The explicit port, when the name carried one.
    port: Option<u16>,
}

impl ServerName {
    /// Parses `raw`, or `None` when it is not a valid server name.
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        if let Some(rest) = raw.strip_prefix('[') {
            let (inner, tail) = rest.split_once(']')?;
            let ip = inner.parse::<Ipv6Addr>().ok()?;
            let port = if tail.is_empty() {
                None
            } else {
                Some(parse_port(tail.strip_prefix(':')?)?)
            };
            return Some(Self {
                host: Host::Ip(IpAddr::V6(ip)),
                port,
            });
        }
        let (host_text, port) = match raw.split_once(':') {
            Some((host_text, port_text)) => (host_text, Some(parse_port(port_text)?)),
            None => (raw, None),
        };
        let host = if let Ok(v4) = host_text.parse::<Ipv4Addr>() {
            Host::Ip(IpAddr::V4(v4))
        } else if is_dns_name(host_text) {
            Host::Name(host_text.to_ascii_lowercase())
        } else {
            return None;
        };
        Some(Self { host, port })
    }

    /// The host.
    #[must_use]
    pub const fn host(&self) -> &Host {
        &self.host
    }

    /// The explicit port, if the name had one.
    #[must_use]
    pub const fn port(&self) -> Option<u16> {
        self.port
    }

    /// The host as `host[:port]` text, the form a `Host` header takes.
    ///
    /// An IPv6 literal keeps its brackets. `port` is passed in so callers
    /// choose whether the header carries one.
    #[must_use]
    pub fn authority(&self, port: Option<u16>) -> String {
        let host = match &self.host {
            Host::Ip(IpAddr::V6(v6)) => format!("[{v6}]"),
            Host::Ip(IpAddr::V4(v4)) => v4.to_string(),
            Host::Name(name) => name.clone(),
        };
        match port {
            Some(port) => format!("{host}:{port}"),
            None => host,
        }
    }
}

/// Parses a port: one to five ASCII digits, nonzero.
fn parse_port(text: &str) -> Option<u16> {
    if text.is_empty()
        || text.len() > MAX_PORT_DIGITS
        || !text.bytes().all(|byte| byte.is_ascii_digit())
    {
        return None;
    }
    text.parse::<u16>().ok().filter(|port| *port != 0)
}

/// Whether `text` is a DNS name: dot-separated labels of letters, digits
/// and hyphens, none empty or over 63 bytes, 255 bytes in all.
fn is_dns_name(text: &str) -> bool {
    !text.is_empty()
        && text.len() <= MAX_HOST_LEN
        && text.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= MAX_LABEL_LEN
                && label
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_dns_names_with_and_without_a_port() {
        let bare = ServerName::parse("Example.ORG").unwrap();
        assert_eq!(
            bare.host(),
            &Host::Name("example.org".to_owned()),
            "lowercased"
        );
        assert_eq!(bare.port(), None, "no port");
        let ported = ServerName::parse("matrix.example.org:8449").unwrap();
        assert_eq!(ported.port(), Some(8449), "explicit port");
        assert_eq!(
            ported.authority(ported.port()),
            "matrix.example.org:8449",
            "authority with port"
        );
        assert_eq!(
            ported.authority(None),
            "matrix.example.org",
            "authority without port"
        );
    }

    #[test]
    fn parses_ip_literals() {
        let v4 = ServerName::parse("1.2.3.4:8008").unwrap();
        assert_eq!(
            v4.host(),
            &Host::Ip(IpAddr::V4(Ipv4Addr::new(1, 2, 3, 4))),
            "v4"
        );
        assert_eq!(v4.port(), Some(8008), "v4 port");
        let v6 = ServerName::parse("[2001:db8::1]:9000").unwrap();
        assert_eq!(
            v6.host(),
            &Host::Ip(IpAddr::V6("2001:db8::1".parse().unwrap())),
            "v6"
        );
        assert_eq!(v6.authority(v6.port()), "[2001:db8::1]:9000", "v6 header");
        let v6_bare = ServerName::parse("[::1]").unwrap();
        assert_eq!(v6_bare.port(), None, "v6 without port");
        assert_eq!(v6_bare.authority(None), "[::1]", "brackets kept");
    }

    #[test]
    fn rejects_malformed_names() {
        for bad in [
            "",
            ":8448",
            "example.org:",
            "example.org:0",
            "example.org:65536",
            "example.org:+80",
            "example.org:80:80",
            "exa mple.org",
            "example..org",
            "-.org/",
            "::1",
            "[::1",
            "[::1]8448",
            "[1.2.3.4]",
            "[::1]:",
            "example.org/path",
        ] {
            assert_eq!(ServerName::parse(bad), None, "{bad} is not a server name");
        }
        let long_label = format!("{}.org", "a".repeat(64));
        assert_eq!(ServerName::parse(&long_label), None, "label over 63 bytes");
    }
}
