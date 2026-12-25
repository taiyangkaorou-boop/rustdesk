//! Windows network adapter enumeration to pick the real physical LAN IPv4 even under TUN proxies.

use std::net::Ipv4Addr;

use crate::profiles::is_usable_lan_ipv4;

const VIRTUAL_KEYWORDS: &[&str] = &[
    "meta",
    "clash",
    "sing-box",
    "wintun",
    "wireguard",
    "tailscale",
    "zerotier",
    "hyper-v",
    "vethernet",
    "wsl",
    "vmware",
    "virtualbox",
    "loopback",
    "teredo",
];

const IF_TYPE_ETHERNET_CSMACD: u32 = 6;
const IF_TYPE_IEEE80211: u32 = 71;

/// Minimal snapshot of an active IPv4 adapter used for ranking.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AdapterCandidate {
    pub(crate) ip: Ipv4Addr,
    pub(crate) friendly_name: String,
    pub(crate) description: String,
    pub(crate) if_type: u32,
    pub(crate) has_gateway: bool,
}

/// Selects the highest-priority physical LAN IPv4 address from active adapter candidates.
pub(crate) fn select_best_lan_ipv4(candidates: &[AdapterCandidate]) -> Option<Ipv4Addr> {
    candidates
        .iter()
        .filter(|c| is_usable_lan_ipv4(c.ip) && !is_virtual_adapter(c))
        .max_by_key(|c| adapter_score(c))
        .map(|c| c.ip)
}

fn is_virtual_adapter(c: &AdapterCandidate) -> bool {
    let name = c.friendly_name.to_ascii_lowercase();
    let desc = c.description.to_ascii_lowercase();
    VIRTUAL_KEYWORDS
        .iter()
        .any(|kw| name.contains(kw) || desc.contains(kw))
}

const fn adapter_score(c: &AdapterCandidate) -> u32 {
    let mut score = 0u32;
    if c.has_gateway {
        score += 100;
    }
    if c.if_type == IF_TYPE_IEEE80211 || c.if_type == IF_TYPE_ETHERNET_CSMACD {
        score += 50;
    }
    if c.ip.is_private() {
        score += 20;
    }
    score
}

#[cfg(target_os = "windows")]
pub(crate) fn detect_windows_lan_ipv4() -> Option<Ipv4Addr> {
    use windows::Win32::Foundation::ERROR_BUFFER_OVERFLOW;
    use windows::Win32::NetworkManagement::IpHelper::{
        GAA_FLAG_INCLUDE_GATEWAYS, GetAdaptersAddresses, IP_ADAPTER_ADDRESSES_LH,
    };
    use windows::Win32::Networking::WinSock::{AF_INET, SOCKADDR_IN};

    const IF_OPER_STATUS_UP: i32 = 1;

    let mut size = 16 * 1024u32;
    let mut buf = vec![0u64; (size as usize).div_ceil(8)];
    let mut status;
    for _ in 0..3 {
        let ptr = buf.as_mut_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>();
        // SAFETY: `buf` is 8-byte aligned and at least `size` bytes long for `GetAdaptersAddresses`.
        status = unsafe {
            GetAdaptersAddresses(
                AF_INET.0.into(),
                GAA_FLAG_INCLUDE_GATEWAYS,
                None,
                Some(ptr),
                &mut size,
            )
        };
        if status == 0 {
            let mut candidates = Vec::new();
            let mut cur = ptr as *const IP_ADAPTER_ADDRESSES_LH;
            while !cur.is_null() {
                // SAFETY: `cur` walks a null-terminated linked list populated inside `buf`.
                let adapter = unsafe { &*cur };
                if adapter.OperStatus.0 == IF_OPER_STATUS_UP {
                    let friendly_name = wide_ptr_to_string(adapter.FriendlyName.0);
                    let description = wide_ptr_to_string(adapter.Description.0);
                    let has_gateway = !adapter.FirstGatewayAddress.is_null();
                    let mut uni = adapter.FirstUnicastAddress;
                    while !uni.is_null() {
                        // SAFETY: `uni` walks the adapter's unicast address list inside `buf`.
                        let ua = unsafe { &*uni };
                        let sock = ua.Address.lpSockaddr;
                        if !sock.is_null() {
                            // SAFETY: `AF_INET` query ensures IPv4 `SOCKADDR_IN` layout.
                            let sin = unsafe { &*sock.cast::<SOCKADDR_IN>() };
                            if sin.sin_family == AF_INET {
                                // SAFETY: Reads the 4-byte IPv4 octets from `S_un.S_addr`.
                                let octets = unsafe { sin.sin_addr.S_un.S_addr.to_ne_bytes() };
                                candidates.push(AdapterCandidate {
                                    ip: Ipv4Addr::from(octets),
                                    friendly_name: friendly_name.clone(),
                                    description: description.clone(),
                                    if_type: adapter.IfType,
                                    has_gateway,
                                });
                            }
                        }
                        uni = ua.Next;
                    }
                }
                cur = adapter.Next;
            }
            return select_best_lan_ipv4(&candidates);
        }
        if status != ERROR_BUFFER_OVERFLOW.0 {
            return None;
        }
        buf.resize((size as usize).div_ceil(8), 0);
    }
    None
}

#[cfg(target_os = "windows")]
fn wide_ptr_to_string(ptr: *const u16) -> String {
    if ptr.is_null() {
        return String::new();
    }
    let mut len = 0usize;
    // SAFETY: Walks a null-terminated UTF-16 string returned by `GetAdaptersAddresses`.
    unsafe {
        while *ptr.add(len) != 0 && len < 512 {
            len += 1;
        }
        String::from_utf16_lossy(std::slice::from_raw_parts(ptr, len))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn select_best_lan_ipv4_prefers_physical_wifi_over_tun_and_wsl() {
        let candidates = vec![
            AdapterCandidate {
                ip: Ipv4Addr::new(198, 18, 0, 1),
                friendly_name: "Meta".to_owned(),
                description: "Meta Tunnel".to_owned(),
                if_type: 53,
                has_gateway: true,
            },
            AdapterCandidate {
                ip: Ipv4Addr::new(172, 29, 224, 1),
                friendly_name: "vEthernet (WSL (Hyper-V firewall))".to_owned(),
                description: "Hyper-V Virtual Ethernet Adapter".to_owned(),
                if_type: IF_TYPE_ETHERNET_CSMACD,
                has_gateway: false,
            },
            AdapterCandidate {
                ip: Ipv4Addr::new(10, 22, 111, 23),
                friendly_name: "WLAN 2".to_owned(),
                description: "Intel(R) Wi-Fi 6 AX201".to_owned(),
                if_type: IF_TYPE_IEEE80211,
                has_gateway: false,
            },
        ];
        assert_eq!(
            select_best_lan_ipv4(&candidates),
            Some(Ipv4Addr::new(10, 22, 111, 23))
        );
    }
}
