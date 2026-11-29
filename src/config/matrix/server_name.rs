//! Validates a Matrix server name, the `host[:port]` that ends every user
//! and room ID (the "Server Name" appendix of the Matrix specification).

use std::net::Ipv6Addr;

/// The longest server name the specification allows, in characters.
const MAX_LEN: usize = 255;

/// Checks that `raw` is a Matrix server name and returns it unchanged.
///
/// A server name is an IPv4 literal, a bracketed IPv6 literal or a DNS name
/// (letters, digits, `-` and `.`), each optionally followed by `:port`, in
/// 1 to 255 characters. The error is the reason it is not.
pub(super) fn parse_server_name(raw: &str) -> Result<String, String> {
    if raw.is_empty() {
        return Err("it is empty".to_owned());
    }
    if raw.len() > MAX_LEN {
        return Err(format!("it is longer than {MAX_LEN} characters"));
    }
    let port = if let Some(rest) = raw.strip_prefix('[') {
        let Some((address, tail)) = rest.split_once(']') else {
            return Err("the IPv6 literal has no closing bracket".to_owned());
        };
        if address.parse::<Ipv6Addr>().is_err() {
            return Err("the IPv6 literal is not a valid address".to_owned());
        }
        match tail {
            "" => None,
            _ => Some(
                tail.strip_prefix(':')
                    .ok_or_else(|| "only a :port may follow the IPv6 literal".to_owned())?,
            ),
        }
    } else {
        let (host, port) = raw
            .split_once(':')
            .map_or((raw, None), |(host, port)| (host, Some(port)));
        check_dns_name(host)?;
        port
    };
    port.map_or(Ok(()), check_port)?;
    Ok(raw.to_owned())
}

/// Checks the DNS-name (or IPv4-literal) form of a host.
fn check_dns_name(host: &str) -> Result<(), String> {
    if host.is_empty() {
        return Err("the host is empty".to_owned());
    }
    if !host
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '.')
    {
        return Err("the host may only hold letters, digits, `-` and `.`".to_owned());
    }
    if host.split('.').any(str::is_empty) {
        return Err("the host has an empty label".to_owned());
    }
    Ok(())
}

/// Checks that `port` is a decimal number from 1 to 65535.
fn check_port(port: &str) -> Result<(), String> {
    let digits = !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit());
    if digits && port.parse::<u16>().is_ok_and(|number| number != 0) {
        Ok(())
    } else {
        Err("the port is not a number from 1 to 65535".to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_the_three_host_forms_with_and_without_a_port() {
        for raw in [
            "example.org",
            "Example.ORG",
            "matrix.example.org:8448",
            "localhost",
            "a-b.c",
            "1.2.3.4",
            "1.2.3.4:80",
            "[::1]",
            "[2001:db8::1]:8448",
            "[::ffff:1.2.3.4]:1",
        ] {
            assert_eq!(parse_server_name(raw).as_deref(), Ok(raw), "{raw} is valid");
        }
    }

    #[test]
    fn accepts_the_length_limit_and_refuses_one_more() {
        let longest = format!("{}.org", "a".repeat(MAX_LEN - 4));
        assert_eq!(longest.len(), MAX_LEN);
        assert!(parse_server_name(&longest).is_ok(), "255 characters");
        assert!(
            parse_server_name(&format!("a{longest}")).is_err(),
            "256 characters"
        );
    }

    #[test]
    fn refuses_what_is_not_a_server_name() {
        for raw in [
            "",
            ":8448",
            "example.org:",
            "example.org:0",
            "example.org:65536",
            "example.org:80a",
            "example.org:80:81",
            "example_org",
            "exa mple.org",
            "https://example.org",
            "example.org/path",
            "user@example.org",
            "example..org",
            ".example.org",
            "example.org.",
            "[::1",
            "[::1]8448",
            "[::1]:",
            "[not-an-address]",
            "[1.2.3.4]",
            "::1",
            "b\u{fc}cher.example",
        ] {
            assert!(parse_server_name(raw).is_err(), "{raw:?} is refused");
        }
    }
}
