// Validation utilities
use crate::error::{Error, Result};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use tracing::warn;
use url::{Host, Url};

// List of commonly blocked ports
const BLOCKED_PORTS: &[u16] = &[
    22,    // SSH
    23,    // Telnet
    25,    // SMTP
    3306,  // MySQL
    5432,  // PostgreSQL
    6379,  // Redis
    27017, // MongoDB
];

/// Whether an address is one a fetch of someone else's URL may connect to.
///
/// Anything that is not globally routable is refused: loopback, private and
/// link-local ranges (which include cloud metadata endpoints), carrier-grade
/// NAT, multicast and the reserved blocks. IPv6 forms that carry an IPv4
/// address are judged by the address they carry.
pub fn is_public_ip(ip: &IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_public_ipv4(v4),
        IpAddr::V6(v6) => is_public_ipv6(v6),
    }
}

fn is_public_ipv4(ip: &Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();

    let non_public = a == 0 // 0.0.0.0/8 "this network"
        || a == 10 // 10.0.0.0/8 private
        || (a == 100 && (64..=127).contains(&b)) // 100.64.0.0/10 carrier-grade NAT
        || a == 127 // 127.0.0.0/8 loopback
        || (a == 169 && b == 254) // 169.254.0.0/16 link-local, cloud metadata
        || (a == 172 && (16..=31).contains(&b)) // 172.16.0.0/12 private
        || (a == 192 && b == 0 && c == 0) // 192.0.0.0/24 protocol assignments
        || (a == 192 && b == 0 && c == 2) // 192.0.2.0/24 documentation
        || (a == 192 && b == 168) // 192.168.0.0/16 private
        || (a == 198 && (18..=19).contains(&b)) // 198.18.0.0/15 benchmarking
        || (a == 198 && b == 51 && c == 100) // 198.51.100.0/24 documentation
        || (a == 203 && b == 0 && c == 113) // 203.0.113.0/24 documentation
        || a >= 224; // multicast, reserved and broadcast

    !non_public
}

fn is_public_ipv6(ip: &Ipv6Addr) -> bool {
    let seg = ip.segments();

    // ::ffff:a.b.c.d (IPv4-mapped) and the deprecated ::a.b.c.d form. The
    // latter also covers :: and ::1, which embed 0.0.0.0 and 0.0.0.1.
    if seg[..5] == [0, 0, 0, 0, 0] && (seg[5] == 0xffff || seg[5] == 0) {
        return is_public_ipv4(&embedded_ipv4(seg[6], seg[7]));
    }
    // 64:ff9b::/96, NAT64: a gateway forwards to the embedded IPv4 address.
    if seg[..6] == [0x64, 0xff9b, 0, 0, 0, 0] {
        return is_public_ipv4(&embedded_ipv4(seg[6], seg[7]));
    }
    // 2002::/16, 6to4: likewise routed to the embedded IPv4 address.
    if seg[0] == 0x2002 {
        return is_public_ipv4(&embedded_ipv4(seg[1], seg[2]));
    }

    let non_public = (seg[0] & 0xfe00) == 0xfc00 // fc00::/7 unique local
        || (seg[0] & 0xffc0) == 0xfe80 // fe80::/10 link-local
        || (seg[0] & 0xffc0) == 0xfec0 // fec0::/10 site-local (deprecated)
        || (seg[0] & 0xff00) == 0xff00 // ff00::/8 multicast
        || (seg[0] == 0x64 && seg[1] == 0xff9b && seg[2] == 1) // 64:ff9b:1::/48 local NAT64
        || (seg[0] == 0x2001 && seg[1] == 0xdb8); // 2001:db8::/32 documentation

    !non_public
}

fn embedded_ipv4(high: u16, low: u16) -> Ipv4Addr {
    let [a, b] = high.to_be_bytes();
    let [c, d] = low.to_be_bytes();
    Ipv4Addr::new(a, b, c, d)
}

/// Whether a host name is `localhost` or inside the `.localhost` zone, which
/// resolvers answer with loopback addresses.
fn is_localhost_name(domain: &str) -> bool {
    let name = domain.trim_end_matches('.').to_ascii_lowercase();
    name == "localhost" || name.ends_with(".localhost")
}

/// Validate a URL is valid, uses http/https scheme, and doesn't point to private resources.
///
/// This only sees what is written in the URL. A host *name* that resolves to
/// an internal address passes here and is caught when the connection is made:
/// fetch through [`crate::utils::safe_http`], which also applies this check to
/// every redirect.
pub fn validate_url(url_str: &str) -> Result<Url> {
    let url = Url::parse(url_str)?;

    // Check scheme
    match url.scheme() {
        "http" | "https" => {}
        _ => {
            warn!(
                "Security: Blocked non-HTTP(S) URL scheme: {} in URL: {}",
                url.scheme(),
                url_str
            );
            return Err(Error::Validation(format!(
                "URL must use http or https scheme: {url_str}"
            )));
        }
    }

    // The parsed host, not the host string: the parser has already turned
    // spellings such as `2130706433` and `0x7f.1` into the address they mean.
    let ip = match url.host() {
        None => return Err(Error::Validation("URL must have a valid host".to_string())),
        Some(Host::Domain(domain)) => {
            if is_localhost_name(domain) {
                warn!("Security: Blocked localhost URL: {}", url_str);
                return Err(Error::Validation(
                    "Localhost URLs are not allowed".to_string(),
                ));
            }
            None
        }
        Some(Host::Ipv4(ip)) => Some(IpAddr::V4(ip)),
        Some(Host::Ipv6(ip)) => Some(IpAddr::V6(ip)),
    };

    if let Some(ip) = ip {
        if !is_public_ip(&ip) {
            warn!(
                "Security: Blocked non-public IP: {} in URL: {}",
                ip, url_str
            );
            return Err(Error::Validation(
                "Private, loopback and other non-public IP addresses are not allowed".to_string(),
            ));
        }
    }

    // Check port restrictions
    if let Some(port) = url.port() {
        if BLOCKED_PORTS.contains(&port) {
            warn!(
                "Security: Blocked restricted port {} in URL: {}",
                port, url_str
            );
            return Err(Error::Validation(format!(
                "Port {port} is not allowed for security reasons"
            )));
        }
    }

    Ok(url)
}

/// Validate difficulty level
pub fn validate_difficulty(difficulty: &str) -> Result<()> {
    match difficulty {
        "easy" | "medium" | "hard" => Ok(()),
        _ => Err(Error::Validation(format!(
            "Invalid difficulty level: {difficulty}. Must be easy, medium, or hard"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_validate_url() {
        // Valid URLs
        assert!(validate_url("https://example.com").is_ok());
        assert!(validate_url("http://example.com").is_ok());
        assert!(validate_url("https://example.com:8080").is_ok());

        // Invalid schemes
        assert!(validate_url("ftp://example.com").is_err());
        assert!(validate_url("not-a-url").is_err());

        // Localhost and loopback addresses
        assert!(validate_url("http://localhost").is_err());
        assert!(validate_url("http://127.0.0.1").is_err());
        assert!(validate_url("http://[::1]").is_err());
        assert!(validate_url("http://0.0.0.0").is_err());

        // Private IP ranges
        assert!(validate_url("http://10.0.0.1").is_err());
        assert!(validate_url("http://172.16.0.1").is_err());
        assert!(validate_url("http://192.168.1.1").is_err());
        assert!(validate_url("http://169.254.169.254").is_err()); // AWS metadata

        // Blocked ports
        assert!(validate_url("http://example.com:22").is_err()); // SSH
        assert!(validate_url("http://example.com:3306").is_err()); // MySQL
        assert!(validate_url("http://example.com:5432").is_err()); // PostgreSQL
    }

    #[test]
    fn rejects_ipv4_mapped_ipv6_spellings_of_internal_addresses() {
        assert!(validate_url("http://[::ffff:127.0.0.1]/").is_err());
        assert!(validate_url("http://[::ffff:169.254.169.254]/").is_err());
        assert!(validate_url("http://[::ffff:10.0.0.1]/").is_err());
    }

    #[test]
    fn rejects_ipv6_addresses_that_embed_an_internal_ipv4_address() {
        assert!(validate_url("http://[64:ff9b::7f00:1]/").is_err()); // NAT64
        assert!(validate_url("http://[2002:7f00:1::]/").is_err()); // 6to4
    }

    #[test]
    fn rejects_other_non_public_address_ranges() {
        assert!(validate_url("http://0.1.2.3/").is_err()); // "this network"
        assert!(validate_url("http://100.64.0.1/").is_err()); // carrier-grade NAT
        assert!(validate_url("http://224.0.0.1/").is_err()); // multicast
        assert!(validate_url("http://255.255.255.255/").is_err()); // broadcast
        assert!(validate_url("http://[ff02::1]/").is_err()); // IPv6 multicast
        assert!(validate_url("http://[fd00::1]/").is_err()); // IPv6 unique local
        assert!(validate_url("http://[fe80::1]/").is_err()); // IPv6 link-local
    }

    #[test]
    fn rejects_alternative_spellings_of_loopback() {
        assert!(validate_url("http://2130706433/").is_err()); // 127.0.0.1 as an integer
        assert!(validate_url("http://0x7f.1/").is_err());
        assert!(validate_url("http://localhost./").is_err());
        assert!(validate_url("http://LOCALHOST/").is_err());
        assert!(validate_url("http://feeds.localhost/").is_err());
    }

    #[test]
    fn accepts_public_addresses() {
        assert!(validate_url("http://8.8.8.8/").is_ok());
        assert!(validate_url("http://[2606:4700:4700::1111]/").is_ok());
        assert!(validate_url("https://localhost.example.com/").is_ok());
    }

    #[test]
    fn test_validate_difficulty() {
        assert!(validate_difficulty("easy").is_ok());
        assert!(validate_difficulty("medium").is_ok());
        assert!(validate_difficulty("hard").is_ok());
        assert!(validate_difficulty("impossible").is_err());
    }
}
