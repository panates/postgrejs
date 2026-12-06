//! The client's address when a load balancer stands in front of the relay. The TCP peer is then
//! the balancer, so the limits per address would count every client as one. A balancer in
//! `trusted_proxies` may say who the client is, in one of two ways:
//!
//! - With `proxy_protocol`, every connection from it starts with a PROXY protocol header, version 1
//!   or 2, as HAProxy, nginx and AWS's network load balancers send it. The header comes before
//!   TLS, so the limits still act before the handshake.
//! - Without it, the `X-Forwarded-For` header of the WebSocket handshake names the client. That
//!   suits a balancer that ends TLS itself, so the relay does no TLS of its own and nothing is lost
//!   by waiting for the HTTP request. The rightmost address that is not a trusted proxy is the
//!   client's: everything left of it, the client could have written.
//!
//! A peer that is not trusted is a client, whatever it sends.

use std::net::{IpAddr, SocketAddr};

use tokio::io::{AsyncRead, AsyncReadExt};

/// A network such as `10.0.0.0/8` or `2001:db8::/32`, or one address.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cidr {
    network: IpAddr,
    prefix: u8,
}

impl std::str::FromStr for Cidr {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, String> {
        let (address, prefix) = match text.split_once('/') {
            Some((address, prefix)) => (address, Some(prefix)),
            None => (text, None),
        };
        let network: IpAddr = address
            .parse()
            .map_err(|_| format!("{text} is not an address or a network such as 10.0.0.0/8"))?;
        let bits = if network.is_ipv4() { 32 } else { 128 };
        let prefix = match prefix {
            None => bits,
            Some(p) => p
                .parse::<u8>()
                .ok()
                .filter(|p| *p <= bits)
                .ok_or_else(|| format!("{text}: the prefix must be 0 to {bits}"))?,
        };
        Ok(Self { network, prefix })
    }
}

impl std::fmt::Display for Cidr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/{}", self.network, self.prefix)
    }
}

impl Cidr {
    /// Whether `address` is in this network. An IPv4 address written as IPv6 (`::ffff:a.b.c.d`)
    /// counts as the IPv4 one.
    pub fn contains(&self, address: IpAddr) -> bool {
        let address = match address {
            IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(address, IpAddr::V4),
            v4 => v4,
        };
        let shift = |bits: u32| bits.checked_sub(u32::from(self.prefix));
        match (self.network, address) {
            (IpAddr::V4(net), IpAddr::V4(a)) => {
                shift(32).is_none_or(|s| u32::from(net).checked_shr(s) == u32::from(a).checked_shr(s))
            }
            (IpAddr::V6(net), IpAddr::V6(a)) => {
                shift(128).is_none_or(|s| u128::from(net).checked_shr(s) == u128::from(a).checked_shr(s))
            }
            _ => false,
        }
    }
}

/// Which peers may say who the client is, and how.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ClientAddresses {
    pub trusted_proxies: Vec<Cidr>,
    /// Connections from a trusted proxy start with a PROXY protocol header. Without it, the
    /// handshake's `X-Forwarded-For` is read.
    pub proxy_protocol: bool,
}

impl ClientAddresses {
    /// Whether `peer` may say who the client is.
    pub fn trusts(&self, peer: IpAddr) -> bool {
        self.trusted_proxies.iter().any(|net| net.contains(peer))
    }

    /// The client's address from the `X-Forwarded-For` values `headers`, joined in order: the
    /// rightmost that is not a trusted proxy, or the leftmost when all are. `None` when there is
    /// no address in them.
    pub fn forwarded_for<'a>(&self, headers: impl Iterator<Item = &'a str>) -> Option<IpAddr> {
        let addresses: Vec<IpAddr> = headers
            .flat_map(|value| value.split(','))
            .filter_map(|entry| parse_forwarded(entry.trim()))
            .collect();
        addresses
            .iter()
            .rev()
            .find(|a| !self.trusts(**a))
            .or(addresses.first())
            .copied()
    }
}

/// One `X-Forwarded-For` entry: an address, with a port or in brackets as some balancers write it.
fn parse_forwarded(entry: &str) -> Option<IpAddr> {
    entry
        .parse()
        .ok()
        .or_else(|| entry.parse::<SocketAddr>().ok().map(|s| s.ip()))
        .or_else(|| entry.strip_prefix('[')?.strip_suffix(']')?.parse().ok())
}

/// The start of a PROXY protocol version 2 header.
const V2_SIGNATURE: [u8; 12] = *b"\r\n\r\n\0\r\nQUIT\n";
/// The longest version 1 header, `\r\n` included.
const V1_MAX: usize = 107;

/// Reads the PROXY protocol header a connection from a trusted proxy starts with, and nothing
/// after it, so that the TLS handshake or the HTTP request follows untouched. `Ok(None)` when the
/// header names no client: a version 2 `LOCAL` command, which a balancer's health check sends, or
/// version 1 `UNKNOWN`.
///
/// # Errors
///
/// When the connection does not start with a header, or the header is malformed.
pub async fn read_proxy_header<S: AsyncRead + Unpin>(stream: &mut S) -> Result<Option<SocketAddr>, String> {
    let mut head = [0u8; 12];
    stream
        .read_exact(&mut head)
        .await
        .map_err(|e| format!("no PROXY protocol header: {e}"))?;
    if head == V2_SIGNATURE {
        return read_v2(stream).await;
    }
    if !head.starts_with(b"PROXY ") {
        return Err("the connection does not start with a PROXY protocol header".to_string());
    }
    let mut line = head.to_vec();
    while !line.ends_with(b"\r\n") {
        if line.len() >= V1_MAX {
            return Err("the PROXY protocol header is longer than 107 bytes".to_string());
        }
        let mut byte = [0u8];
        stream
            .read_exact(&mut byte)
            .await
            .map_err(|e| format!("the PROXY protocol header ends early: {e}"))?;
        line.push(byte[0]);
    }
    parse_v1(&line[..line.len() - 2])
}

/// `PROXY TCP4 <source> <destination> <source port> <destination port>`, without its `\r\n`.
fn parse_v1(line: &[u8]) -> Result<Option<SocketAddr>, String> {
    let text = std::str::from_utf8(line).map_err(|_| "the PROXY protocol header is not text".to_string())?;
    let fields: Vec<&str> = text.split(' ').collect();
    match fields.as_slice() {
        ["PROXY", "UNKNOWN", ..] => Ok(None),
        ["PROXY", family @ ("TCP4" | "TCP6"), source, _, port, _] => {
            let ip: IpAddr = source
                .parse()
                .map_err(|_| format!("{source} in the PROXY protocol header is not an address"))?;
            if ip.is_ipv4() != (*family == "TCP4") {
                return Err(format!("{source} is not a {family} address"));
            }
            let port: u16 = port
                .parse()
                .map_err(|_| format!("{port} in the PROXY protocol header is not a port"))?;
            Ok(Some(SocketAddr::new(ip, port)))
        }
        _ => Err(format!("the PROXY protocol header {text:?} is malformed")),
    }
}

/// The rest of a version 2 header, after its signature.
async fn read_v2<S: AsyncRead + Unpin>(stream: &mut S) -> Result<Option<SocketAddr>, String> {
    let mut fixed = [0u8; 4];
    stream
        .read_exact(&mut fixed)
        .await
        .map_err(|e| format!("the PROXY protocol header ends early: {e}"))?;
    let [version_command, family, high, low] = fixed;
    if version_command >> 4 != 2 {
        return Err(format!("PROXY protocol version {} is not 2", version_command >> 4));
    }
    let mut body = vec![0u8; usize::from(u16::from_be_bytes([high, low]))];
    stream
        .read_exact(&mut body)
        .await
        .map_err(|e| format!("the PROXY protocol header ends early: {e}"))?;
    match version_command & 0x0f {
        // LOCAL: the balancer speaking for itself.
        0 => return Ok(None),
        1 => {}
        command => return Err(format!("PROXY protocol command {command} is neither LOCAL nor PROXY")),
    }
    // The high nibble is the address family, the low one the transport; any transport will do.
    let source = match family >> 4 {
        1 if body.len() >= 12 => {
            let ip: [u8; 4] = body[..4].try_into().expect("four bytes");
            SocketAddr::new(IpAddr::from(ip), u16::from_be_bytes([body[8], body[9]]))
        }
        2 if body.len() >= 36 => {
            let ip: [u8; 16] = body[..16].try_into().expect("sixteen bytes");
            SocketAddr::new(IpAddr::from(ip), u16::from_be_bytes([body[32], body[33]]))
        }
        // AF_UNSPEC, a Unix socket: no address to go by.
        0 | 3 => return Ok(None),
        _ => return Err("the PROXY protocol header's addresses are cut short".to_string()),
    };
    Ok(Some(source))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cidr(text: &str) -> Cidr {
        text.parse().unwrap()
    }

    fn ip(text: &str) -> IpAddr {
        text.parse().unwrap()
    }

    #[test]
    fn reads_networks_and_addresses() {
        assert!(cidr("10.0.0.0/8").contains(ip("10.200.3.4")));
        assert!(!cidr("10.0.0.0/8").contains(ip("11.0.0.1")));
        assert!(cidr("192.0.2.7").contains(ip("192.0.2.7")));
        assert!(!cidr("192.0.2.7").contains(ip("192.0.2.8")));
        assert!(cidr("0.0.0.0/0").contains(ip("203.0.113.9")));
        assert!(cidr("2001:db8::/32").contains(ip("2001:db8:1::5")));
        assert!(!cidr("2001:db8::/32").contains(ip("2001:db9::5")));
        assert!(cidr("10.0.0.0/8").contains(ip("::ffff:10.1.2.3")));
        assert!(!cidr("10.0.0.0/8").contains(ip("2001:db8::1")));
        assert_eq!(cidr("10.0.0.0/8").to_string(), "10.0.0.0/8");
        assert_eq!(
            "10.0.0.0/33".parse::<Cidr>().unwrap_err(),
            "10.0.0.0/33: the prefix must be 0 to 32"
        );
        assert_eq!(
            "gateway".parse::<Cidr>().unwrap_err(),
            "gateway is not an address or a network such as 10.0.0.0/8"
        );
    }

    #[test]
    fn takes_the_rightmost_address_no_trusted_proxy_wrote() {
        let addresses = ClientAddresses {
            trusted_proxies: vec![cidr("10.0.0.0/8")],
            proxy_protocol: false,
        };
        // The client wrote 1.1.1.1 itself; the balancer at 10.0.0.2 added 203.0.113.5.
        let headers = ["1.1.1.1, 203.0.113.5", "10.0.0.2"];
        assert_eq!(addresses.forwarded_for(headers.into_iter()), Some(ip("203.0.113.5")));
        assert_eq!(
            addresses.forwarded_for(["10.0.0.3, 10.0.0.2"].into_iter()),
            Some(ip("10.0.0.3"))
        );
        assert_eq!(
            addresses.forwarded_for(["[2001:db8::7]", "203.0.113.5:4711"].into_iter()),
            Some(ip("203.0.113.5"))
        );
        assert_eq!(addresses.forwarded_for(["unknown"].into_iter()), None);
        assert_eq!(addresses.forwarded_for(std::iter::empty()), None);
    }

    async fn header(bytes: &[u8]) -> (Result<Option<SocketAddr>, String>, Vec<u8>) {
        let mut stream = bytes;
        let header = read_proxy_header(&mut stream).await;
        (header, stream.to_vec())
    }

    #[tokio::test]
    async fn reads_a_version_1_header_and_nothing_after_it() {
        let (source, rest) = header(b"PROXY TCP4 203.0.113.5 10.0.0.1 51234 443\r\n\x16\x03\x01").await;
        assert_eq!(source, Ok(Some("203.0.113.5:51234".parse().unwrap())));
        assert_eq!(rest, b"\x16\x03\x01");
        let (source, _) = header(b"PROXY TCP6 2001:db8::7 2001:db8::1 51234 443\r\n").await;
        assert_eq!(source, Ok(Some("[2001:db8::7]:51234".parse().unwrap())));
        assert_eq!(header(b"PROXY UNKNOWN\r\nGET").await.0, Ok(None));
        assert!(header(b"PROXY TCP4 2001:db8::7 10.0.0.1 1 2\r\n").await.0.is_err());
        assert!(header(b"PROXY TCP4 203.0.113.5 10.0.0.1 port 443\r\n").await.0.is_err());
        assert!(header(&[b"PROXY ".as_slice(), &[b'x'; 120]].concat()).await.0.is_err());
        assert_eq!(
            header(b"GET / HTTP/1.1\r\n").await.0,
            Err("the connection does not start with a PROXY protocol header".to_string())
        );
        assert!(
            header(b"PROXY")
                .await
                .0
                .unwrap_err()
                .starts_with("no PROXY protocol header")
        );
    }

    fn v2(command: u8, family: u8, body: &[u8]) -> Vec<u8> {
        let mut bytes = V2_SIGNATURE.to_vec();
        bytes.push(0x20 | command);
        bytes.push(family);
        bytes.extend_from_slice(&(body.len() as u16).to_be_bytes());
        bytes.extend_from_slice(body);
        bytes
    }

    #[tokio::test]
    async fn reads_a_version_2_header_and_skips_its_extensions() {
        // 203.0.113.5:51234 to 10.0.0.1:443, then a TLV the relay has no use for.
        let mut body = vec![203, 0, 113, 5, 10, 0, 0, 1, 0xc8, 0x22, 0x01, 0xbb];
        body.extend_from_slice(&[0x04, 0x00, 0x01, 0xff]);
        let mut bytes = v2(1, 0x11, &body);
        bytes.extend_from_slice(b"\x16\x03\x01");
        let (source, rest) = header(&bytes).await;
        assert_eq!(source, Ok(Some("203.0.113.5:51234".parse().unwrap())));
        assert_eq!(rest, b"\x16\x03\x01");

        let mut six = [0u8; 36];
        six[..16].copy_from_slice(&"2001:db8::7".parse::<std::net::Ipv6Addr>().unwrap().octets());
        six[32..34].copy_from_slice(&51234u16.to_be_bytes());
        assert_eq!(
            header(&v2(1, 0x21, &six)).await.0,
            Ok(Some("[2001:db8::7]:51234".parse().unwrap()))
        );
        // A health check from the balancer itself.
        assert_eq!(header(&v2(0, 0x00, &[])).await.0, Ok(None));
        assert!(header(&v2(1, 0x11, &[1, 2, 3])).await.0.is_err());
        assert!(header(&v2(5, 0x11, &body)).await.0.is_err());
        let mut v3 = v2(1, 0x11, &body);
        v3[12] = 0x31;
        assert!(header(&v3).await.0.is_err());
    }
}
