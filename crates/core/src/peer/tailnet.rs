//! Tailscale Tailnet interface discovery and strict peer listener bind policy (`M6-02`).
//!
//! Security boundary:
//! - Default production binding strictly accepts ONLY Tailscale Tailnet addresses:
//!   - IPv4 CGNAT `100.64.0.0/10` (`100.64.0.0` ..= `100.127.255.255`)
//!   - IPv6 Tailscale ULA `fd7a:115c:a1e0::/48`
//! - Wildcard addresses (`0.0.0.0`, `::`), ordinary LAN (`192.168.x.x`, `10.x.x.x`, `172.16.x.x`),
//!   and public routable IPs are unconditionally rejected.
//! - Loopback (`127.0.0.1`, `::1`) is rejected by default and permitted ONLY when
//!   `allow_loopback_for_test = true`.

use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::process::Command;

use serde::Deserialize;

use super::PeerError;

/// Structured rejection error returned by [`validate_peer_bind_addr`] and
/// [`select_default_peer_bind_addr`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PeerBindError {
    UnspecifiedAddressForbidden(IpAddr),
    LoopbackRequiresTestMode(IpAddr),
    NonTailnetAddressForbidden(IpAddr),
    NoTailnetInterfaceFound,
}

impl fmt::Display for PeerBindError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnspecifiedAddressForbidden(ip) => write!(
                f,
                "wildcard bind address '{ip}' is forbidden; bind exclusively to a Tailscale Tailnet interface"
            ),
            Self::LoopbackRequiresTestMode(ip) => write!(
                f,
                "loopback bind address '{ip}' is disabled in production mode (requires allow_loopback_for_test)"
            ),
            Self::NonTailnetAddressForbidden(ip) => write!(
                f,
                "non-tailnet bind address '{ip}' is forbidden; expected 100.64.0.0/10 or fd7a:115c:a1e0::/48"
            ),
            Self::NoTailnetInterfaceFound => f.write_str(
                "no local Tailscale Tailnet interface (100.64.0.0/10 or fd7a:115c:a1e0::/48) found",
            ),
        }
    }
}

impl std::error::Error for PeerBindError {}

/// Returns `true` if `ip` belongs to the Tailscale IPv4 CGNAT range `100.64.0.0/10`.
pub const fn is_tailnet_ipv4(ip: Ipv4Addr) -> bool {
    let octets = ip.octets();
    octets[0] == 100 && (octets[1] & 0b1100_0000) == 64
}

/// Returns `true` if `ip` belongs to the Tailscale IPv6 ULA prefix `fd7a:115c:a1e0::/48`.
pub const fn is_tailnet_ipv6(ip: Ipv6Addr) -> bool {
    let segs = ip.segments();
    segs[0] == 0xfd7a && segs[1] == 0x115c && segs[2] == 0xa1e0
}

/// Returns `true` if `ip` is a valid Tailscale Tailnet IPv4 or IPv6 address.
pub const fn is_tailnet_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_tailnet_ipv4(v4),
        IpAddr::V6(v6) => is_tailnet_ipv6(v6),
    }
}

/// Validates whether `addr` is permitted for the peer mTLS listener.
///
/// Hard-rejects `0.0.0.0`, `::`, LAN, and public IPs. Permits `127.0.0.1` / `::1` ONLY when
/// `allow_loopback_for_test` is `true`.
pub fn validate_peer_bind_addr(
    addr: SocketAddr,
    allow_loopback_for_test: bool,
) -> Result<SocketAddr, PeerBindError> {
    let ip = addr.ip();
    if ip.is_unspecified() {
        return Err(PeerBindError::UnspecifiedAddressForbidden(ip));
    }
    if is_tailnet_ip(ip) {
        return Ok(addr);
    }
    if ip.is_loopback() {
        if allow_loopback_for_test {
            return Ok(addr);
        }
        return Err(PeerBindError::LoopbackRequiresTestMode(ip));
    }
    Err(PeerBindError::NonTailnetAddressForbidden(ip))
}

/// Validates `addr` through [`validate_peer_bind_addr`] before binding a Tokio `TcpListener`.
pub async fn bind_peer_tcp_listener(
    addr: SocketAddr,
    allow_loopback_for_test: bool,
) -> Result<tokio::net::TcpListener, PeerError> {
    let validated = validate_peer_bind_addr(addr, allow_loopback_for_test)?;
    let listener = tokio::net::TcpListener::bind(validated).await?;
    Ok(listener)
}

#[derive(Debug, Deserialize)]
struct TailscaleStatusDoc {
    #[serde(rename = "Self")]
    self_node: Option<TailscaleSelfNode>,
}

#[derive(Debug, Deserialize)]
struct TailscaleSelfNode {
    #[serde(rename = "TailscaleIPs", default)]
    tailscale_ips: Vec<String>,
}

/// Parses the JSON output of `tailscale status --json` and returns deduplicated Tailnet IPs
/// (IPv4 first, then IPv6), strictly filtered through [`is_tailnet_ip`].
pub fn parse_tailscale_status_json(raw_json: &str) -> Result<Vec<IpAddr>, PeerError> {
    let doc: TailscaleStatusDoc = serde_json::from_str(raw_json).map_err(|err| {
        PeerError::InvalidInput(format!("failed to parse tailscale status JSON: {err}"))
    })?;
    let mut ips = Vec::new();
    if let Some(self_node) = doc.self_node {
        for raw in self_node.tailscale_ips {
            if let Ok(ip) = raw.trim().parse::<IpAddr>()
                && is_tailnet_ip(ip)
            {
                push_unique_ip(&mut ips, ip);
            }
        }
    }
    sort_tailnet_ips(&mut ips);
    Ok(ips)
}

fn push_unique_ip(list: &mut Vec<IpAddr>, ip: IpAddr) {
    if !list.contains(&ip) {
        list.push(ip);
    }
}

fn sort_tailnet_ips(list: &mut [IpAddr]) {
    list.sort_by(|a, b| match (a, b) {
        (IpAddr::V4(va), IpAddr::V4(vb)) => va.cmp(vb),
        (IpAddr::V4(_), IpAddr::V6(_)) => std::cmp::Ordering::Less,
        (IpAddr::V6(_), IpAddr::V4(_)) => std::cmp::Ordering::Greater,
        (IpAddr::V6(va), IpAddr::V6(vb)) => va.cmp(vb),
    });
}

fn query_tailscale_cli_ips() -> Vec<IpAddr> {
    let candidates = [
        "tailscale",
        #[cfg(target_os = "macos")]
        "/Applications/Tailscale.app/Contents/MacOS/Tailscale",
        #[cfg(target_os = "macos")]
        "/opt/homebrew/bin/tailscale",
        #[cfg(target_os = "macos")]
        "/usr/local/bin/tailscale",
        #[cfg(windows)]
        r"C:\Program Files\Tailscale\tailscale.exe",
    ];
    for bin in candidates {
        let mut cmd = Command::new(bin);
        cmd.args(["status", "--json"]);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x0800_0000);
        }
        let Ok(output) = cmd.output() else {
            continue;
        };
        if !output.status.success() {
            continue;
        }
        if let Ok(text) = std::str::from_utf8(&output.stdout)
            && let Ok(ips) = parse_tailscale_status_json(text)
            && !ips.is_empty()
        {
            return ips;
        }
    }
    Vec::new()
}

/// Enumerates local network adapter unicast addresses and returns all Tailscale Tailnet IPs.
pub fn discover_local_interface_tailnet_ips() -> Vec<IpAddr> {
    #[cfg(windows)]
    {
        windows_if::discover_tailnet_unicast_ips()
    }
    #[cfg(all(unix, not(target_os = "android")))]
    {
        let mut head: *mut libc::ifaddrs = std::ptr::null_mut();
        // SAFETY: getifaddrs initializes the list on success. All pointers below
        // belong to that list and are used only before the matching freeifaddrs.
        if unsafe { libc::getifaddrs(&mut head) } != 0 || head.is_null() {
            return Vec::new();
        }
        let mut ips = Vec::new();
        let mut current = head;
        while let Some(interface) = unsafe { current.as_ref() } {
            current = interface.ifa_next;
            let addr = interface.ifa_addr;
            if addr.is_null() {
                continue;
            }
            // SAFETY: sa_family identifies the concrete sockaddr type. IPv4's
            // s_addr stores network-order octets in a native integer.
            let ip = unsafe {
                match i32::from((*addr).sa_family) {
                    libc::AF_INET => {
                        let raw = (*addr.cast::<libc::sockaddr_in>()).sin_addr.s_addr;
                        IpAddr::V4(Ipv4Addr::from(raw.to_ne_bytes()))
                    }
                    libc::AF_INET6 => {
                        let raw = (*addr.cast::<libc::sockaddr_in6>()).sin6_addr.s6_addr;
                        IpAddr::V6(Ipv6Addr::from(raw))
                    }
                    _ => continue,
                }
            };
            if is_tailnet_ip(ip) {
                push_unique_ip(&mut ips, ip);
            }
        }
        unsafe { libc::freeifaddrs(head) };
        sort_tailnet_ips(&mut ips);
        ips
    }
    #[cfg(any(target_os = "android", not(any(windows, unix))))]
    {
        Vec::new()
    }
}

/// Discovers local Tailscale Tailnet IPs by combining local adapter enumeration and
/// `tailscale status --json`, filtered strictly through [`is_tailnet_ip`].
pub fn discover_tailnet_ips() -> Vec<IpAddr> {
    let mut ips = discover_local_interface_tailnet_ips();
    for ip in query_tailscale_cli_ips() {
        if is_tailnet_ip(ip) {
            push_unique_ip(&mut ips, ip);
        }
    }
    sort_tailnet_ips(&mut ips);
    ips
}

/// Selects the default peer listener bind address on `port` from discovered local Tailnet IPs.
///
/// Never falls back to `0.0.0.0` or `::`.
pub fn select_default_peer_bind_addr(port: u16) -> Result<SocketAddr, PeerBindError> {
    let ips = discover_tailnet_ips();
    let Some(&ip) = ips.first() else {
        return Err(PeerBindError::NoTailnetInterfaceFound);
    };
    validate_peer_bind_addr(SocketAddr::new(ip, port), false)
}

#[cfg(windows)]
mod windows_if {
    use std::ffi::c_void;
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
    use std::ptr::null_mut;

    use super::{is_tailnet_ip, push_unique_ip, sort_tailnet_ips};

    const AF_UNSPEC: u32 = 0;
    const AF_INET: u16 = 2;
    const AF_INET6: u16 = 23;
    const GAA_FLAG_SKIP_ANYCAST: u32 = 0x0002;
    const GAA_FLAG_SKIP_MULTICAST: u32 = 0x0004;
    const GAA_FLAG_SKIP_DNS_SERVER: u32 = 0x0008;
    const ERROR_SUCCESS: u32 = 0;
    const ERROR_BUFFER_OVERFLOW: u32 = 111;

    #[repr(C)]
    struct SocketAddress {
        lp_sockaddr: *const SockAddrHeader,
        i_sockaddr_length: i32,
    }

    #[repr(C)]
    struct SockAddrHeader {
        sa_family: u16,
    }

    #[repr(C)]
    struct SockAddrIn {
        sin_family: u16,
        sin_port: u16,
        sin_addr: [u8; 4],
        sin_zero: [u8; 8],
    }

    #[repr(C)]
    struct SockAddrIn6 {
        sin6_family: u16,
        sin6_port: u16,
        sin6_flowinfo: u32,
        sin6_addr: [u8; 16],
        sin6_scope_id: u32,
    }

    #[repr(C)]
    struct IpAdapterUnicastAddressPrefix {
        alignment: u64,
        next: *const IpAdapterUnicastAddressPrefix,
        address: SocketAddress,
    }

    #[repr(C)]
    struct IpAdapterAddressesPrefix {
        alignment: u64,
        next: *const IpAdapterAddressesPrefix,
        adapter_name: *const u8,
        first_unicast_address: *const IpAdapterUnicastAddressPrefix,
    }

    #[link(name = "iphlpapi")]
    unsafe extern "system" {
        fn GetAdaptersAddresses(
            family: u32,
            flags: u32,
            reserved: *mut c_void,
            adapter_addresses: *mut c_void,
            size_pointer: *mut u32,
        ) -> u32;
    }

    pub(super) fn discover_tailnet_unicast_ips() -> Vec<IpAddr> {
        let flags = GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER;
        let mut buf_len: u32 = 16 * 1024;
        let mut buf = vec![0u64; (buf_len as usize).div_ceil(8)];

        let mut rc = unsafe {
            GetAdaptersAddresses(
                AF_UNSPEC,
                flags,
                null_mut(),
                buf.as_mut_ptr().cast(),
                &mut buf_len,
            )
        };
        if rc == ERROR_BUFFER_OVERFLOW && buf_len > 0 {
            buf = vec![0u64; (buf_len as usize).div_ceil(8)];
            rc = unsafe {
                GetAdaptersAddresses(
                    AF_UNSPEC,
                    flags,
                    null_mut(),
                    buf.as_mut_ptr().cast(),
                    &mut buf_len,
                )
            };
        }
        if rc != ERROR_SUCCESS {
            return Vec::new();
        }

        let mut ips = Vec::new();
        let mut adapter = buf.as_ptr().cast::<IpAdapterAddressesPrefix>();
        while !adapter.is_null() {
            let mut unicast = unsafe { (*adapter).first_unicast_address };
            while !unicast.is_null() {
                let sa = unsafe { &(*unicast).address };
                if !sa.lp_sockaddr.is_null() && sa.i_sockaddr_length >= 16 {
                    let family = unsafe { (*sa.lp_sockaddr).sa_family };
                    if family == AF_INET {
                        let v4 = unsafe { &*(sa.lp_sockaddr.cast::<SockAddrIn>()) };
                        let ip = IpAddr::V4(Ipv4Addr::from(v4.sin_addr));
                        if is_tailnet_ip(ip) {
                            push_unique_ip(&mut ips, ip);
                        }
                    } else if family == AF_INET6 && sa.i_sockaddr_length >= 28 {
                        let v6 = unsafe { &*(sa.lp_sockaddr.cast::<SockAddrIn6>()) };
                        let ip = IpAddr::V6(Ipv6Addr::from(v6.sin6_addr));
                        if is_tailnet_ip(ip) {
                            push_unique_ip(&mut ips, ip);
                        }
                    }
                }
                unicast = unsafe { (*unicast).next };
            }
            adapter = unsafe { (*adapter).next };
        }
        sort_tailnet_ips(&mut ips);
        ips
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_peer_bind_addr_enforces_tailnet_only_and_rejects_wildcards_and_lan() {
        // Hard-reject wildcard bindings even in test mode.
        assert_eq!(
            validate_peer_bind_addr("0.0.0.0:41234".parse().unwrap(), false),
            Err(PeerBindError::UnspecifiedAddressForbidden(IpAddr::V4(
                Ipv4Addr::UNSPECIFIED
            )))
        );
        assert_eq!(
            validate_peer_bind_addr("0.0.0.0:41234".parse().unwrap(), true),
            Err(PeerBindError::UnspecifiedAddressForbidden(IpAddr::V4(
                Ipv4Addr::UNSPECIFIED
            )))
        );
        assert_eq!(
            validate_peer_bind_addr("[::]:41234".parse().unwrap(), true),
            Err(PeerBindError::UnspecifiedAddressForbidden(IpAddr::V6(
                Ipv6Addr::UNSPECIFIED
            )))
        );

        // Hard-reject LAN and public IPs.
        assert_eq!(
            validate_peer_bind_addr("192.168.1.10:41234".parse().unwrap(), true),
            Err(PeerBindError::NonTailnetAddressForbidden(
                "192.168.1.10".parse().unwrap()
            ))
        );
        assert_eq!(
            validate_peer_bind_addr("10.0.0.8:41234".parse().unwrap(), false),
            Err(PeerBindError::NonTailnetAddressForbidden(
                "10.0.0.8".parse().unwrap()
            ))
        );
        assert_eq!(
            validate_peer_bind_addr("100.63.255.255:41234".parse().unwrap(), false),
            Err(PeerBindError::NonTailnetAddressForbidden(
                "100.63.255.255".parse().unwrap()
            ))
        );
        assert_eq!(
            validate_peer_bind_addr("100.128.0.1:41234".parse().unwrap(), false),
            Err(PeerBindError::NonTailnetAddressForbidden(
                "100.128.0.1".parse().unwrap()
            ))
        );

        // Accept Tailscale IPv4 CGNAT (100.64.0.0/10) and IPv6 ULA (fd7a:115c:a1e0::/48).
        let ts_v4: SocketAddr = "100.64.0.1:41234".parse().unwrap();
        let ts_v4_hi: SocketAddr = "100.127.255.254:41234".parse().unwrap();
        let ts_v6: SocketAddr = "[fd7a:115c:a1e0::1]:41234".parse().unwrap();
        assert_eq!(validate_peer_bind_addr(ts_v4, false), Ok(ts_v4));
        assert_eq!(validate_peer_bind_addr(ts_v4_hi, false), Ok(ts_v4_hi));
        assert_eq!(validate_peer_bind_addr(ts_v6, false), Ok(ts_v6));

        // Loopback requires explicit test mode.
        let lo_v4: SocketAddr = "127.0.0.1:41234".parse().unwrap();
        let lo_v6: SocketAddr = "[::1]:41234".parse().unwrap();
        assert_eq!(
            validate_peer_bind_addr(lo_v4, false),
            Err(PeerBindError::LoopbackRequiresTestMode(lo_v4.ip()))
        );
        assert_eq!(validate_peer_bind_addr(lo_v4, true), Ok(lo_v4));
        assert_eq!(validate_peer_bind_addr(lo_v6, true), Ok(lo_v6));
    }

    #[test]
    fn parse_tailscale_status_json_filters_and_orders_tailnet_ips() {
        let sample = r#"{
            "Self": {
                "HostName": "home-win",
                "TailscaleIPs": [
                    "fd7a:115c:a1e0::ab12",
                    "192.168.1.99",
                    "0.0.0.0",
                    "100.88.12.34",
                    "100.88.12.34"
                ]
            }
        }"#;
        let ips = parse_tailscale_status_json(sample).expect("parse tailscale json");
        assert_eq!(
            ips,
            vec![
                "100.88.12.34".parse::<IpAddr>().unwrap(),
                "fd7a:115c:a1e0::ab12".parse::<IpAddr>().unwrap(),
            ]
        );

        // Local interface probe must only ever return valid tailnet IPs (never panic).
        for ip in discover_local_interface_tailnet_ips() {
            assert!(is_tailnet_ip(ip), "non-tailnet ip leaked: {ip}");
        }
    }
}
