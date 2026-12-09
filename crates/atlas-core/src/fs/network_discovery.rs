//! Local-network device discovery via WS-Discovery (UDP multicast 239.255.255.250:3702),
//! mDNS / DNS-SD (UDP multicast 224.0.0.251:5353), and Linux Avahi (`avahi-browse`).
//!
//! Runs all applicable protocols concurrently and returns a deduplicated list of
//! reachable LAN machines/file servers within ~1.5 seconds.

use atlas_model::network_share::{DiscoveredHost, DiscoveryProtocol};
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4, UdpSocket};
use std::time::{Duration, Instant};

const WSD_MULTICAST: SocketAddrV4 = SocketAddrV4::new(Ipv4Addr::new(239, 255, 255, 250), 3702);
const MDNS_MULTICAST: SocketAddrV4 = SocketAddrV4::new(Ipv4Addr::new(224, 0, 0, 251), 5353);

const MDNS_SERVICES: &[(&str, &str)] = &[
    ("_smb._tcp.local", "SMB"),
    ("_sftp-ssh._tcp.local", "SFTP"),
    ("_webdav._tcp.local", "WebDAV"),
    ("_ftp._tcp.local", "FTP"),
];

/// Run WS-Discovery, mDNS/DNS-SD, and (on Linux) Avahi discovery in parallel
/// for up to `timeout` (typically 1.5s–2.0s) and return deduplicated LAN hosts.
pub fn discover_network_hosts(timeout: Duration) -> Vec<DiscoveredHost> {
    let wsd_handle = std::thread::spawn(move || scan_ws_discovery(timeout));
    let mdns_handle = std::thread::spawn(move || scan_mdns(timeout));
    #[cfg(target_os = "linux")]
    let avahi_handle = std::thread::spawn(move || scan_avahi(timeout));

    let mut all = Vec::new();
    if let Ok(hosts) = wsd_handle.join() {
        all.extend(hosts);
    }
    if let Ok(hosts) = mdns_handle.join() {
        all.extend(hosts);
    }
    #[cfg(target_os = "linux")]
    if let Ok(hosts) = avahi_handle.join() {
        all.extend(hosts);
    }

    merge_discovered_hosts(all)
}

// ── WS-Discovery (Windows / Samba wsdd / NAS) ────────────────────────────────

fn build_wsd_probe(message_id: &str, types_ns_decl: &str, types_qname: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="utf-8"?><soap:Envelope xmlns:soap="http://www.w3.org/2003/05/soap-envelope" xmlns:wsa="http://schemas.xmlsoap.org/ws/2004/08/addressing" xmlns:wsd="http://schemas.xmlsoap.org/ws/2005/04/discovery" {types_ns_decl}><soap:Header><wsa:To>urn:schemas-xmlsoap-org:ws:2005:04:discovery</wsa:To><wsa:Action>http://schemas.xmlsoap.org/ws/2005/04/discovery/Probe</wsa:Action><wsa:MessageID>urn:uuid:{message_id}</wsa:MessageID></soap:Header><soap:Body><wsd:Probe><wsd:Types>{types_qname}</wsd:Types></wsd:Probe></soap:Body></soap:Envelope>"#
    )
}

fn scan_ws_discovery(timeout: Duration) -> Vec<DiscoveredHost> {
    let Ok(socket) = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0)) else {
        return Vec::new();
    };
    let _ = socket.set_multicast_ttl_v4(2);
    let _ = socket.set_read_timeout(Some(Duration::from_millis(150)));

    let probes = [
        build_wsd_probe(
            &uuid::Uuid::new_v4().to_string(),
            r#"xmlns:pub="http://schemas.microsoft.com/windows/pub/2005/07""#,
            "pub:Computer",
        ),
        build_wsd_probe(
            &uuid::Uuid::new_v4().to_string(),
            r#"xmlns:wsdp="http://schemas.xmlsoap.org/ws/2006/02/devprof""#,
            "wsdp:Device",
        ),
    ];

    for probe in &probes {
        let _ = socket.send_to(probe.as_bytes(), WSD_MULTICAST);
    }

    let deadline = Instant::now() + timeout;
    let mut buf = vec![0u8; 16 * 1024];
    let mut results = Vec::new();

    while Instant::now() < deadline {
        match socket.recv_from(&mut buf) {
            Ok((len, SocketAddr::V4(peer))) => {
                if let Ok(xml) = std::str::from_utf8(&buf[..len]) {
                    results.extend(parse_wsd_probe_match(xml, IpAddr::V4(*peer.ip())));
                }
            }
            Ok((len, SocketAddr::V6(peer))) => {
                if let Ok(xml) = std::str::from_utf8(&buf[..len]) {
                    results.extend(parse_wsd_probe_match(xml, IpAddr::V6(*peer.ip())));
                }
            }
            Err(_) => {}
        }
    }

    results
}

/// Extract the host portion of a WS-Discovery `XAddrs` URL while preserving
/// original hostname casing (e.g. `http://WORKSTATION-PC:5357/...` -> `WORKSTATION-PC`).
fn extract_xaddr_host(token: &str) -> Option<String> {
    let parsed = url::Url::parse(token).ok()?;
    let lower_host = parsed
        .host_str()?
        .trim_matches(['[', ']'])
        .trim_end_matches('.');
    if lower_host.is_empty() {
        return None;
    }
    if let Some((_, after_scheme)) = token.split_once("://") {
        let authority = after_scheme.split('/').next().unwrap_or("");
        let raw_host = if authority.starts_with('[') {
            authority
                .strip_prefix('[')
                .and_then(|s| s.split(']').next())
                .unwrap_or(lower_host)
        } else {
            authority.split(':').next().unwrap_or(lower_host)
        }
        .trim_end_matches('.');
        if raw_host.eq_ignore_ascii_case(lower_host) {
            return Some(raw_host.to_string());
        }
    }
    Some(lower_host.to_string())
}

/// Parse one SOAP/XML WS-Discovery `ProbeMatches` datagram.
pub fn parse_wsd_probe_match(xml: &str, sender: IpAddr) -> Vec<DiscoveredHost> {
    let Ok(doc) = roxmltree::Document::parse(xml) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for node in doc
        .descendants()
        .filter(|n| n.is_element() && n.tag_name().name() == "ProbeMatch")
    {
        let mut xaddrs_hosts: Vec<String> = Vec::new();
        let mut is_computer = false;

        for child in node.descendants().filter(|n| n.is_element()) {
            match child.tag_name().name() {
                "XAddrs" => {
                    if let Some(text) = child.text() {
                        for token in text.split_whitespace() {
                            if let Some(host) = extract_xaddr_host(token) {
                                xaddrs_hosts.push(host);
                            }
                        }
                    }
                }
                "Types" => {
                    if let Some(text) = child.text() {
                        if text.contains("Computer") {
                            is_computer = true;
                        }
                    }
                }
                _ => {}
            }
        }

        // Prefer a human-readable hostname from XAddrs over a raw IP; fall back to sender IP.
        let hostname = xaddrs_hosts
            .iter()
            .find(|h| h.parse::<IpAddr>().is_err())
            .cloned();
        let ip_from_xaddrs = xaddrs_hosts.iter().find_map(|h| h.parse::<IpAddr>().ok());
        let chosen_ip = ip_from_xaddrs.unwrap_or(sender);
        if chosen_ip.is_loopback() {
            continue;
        }

        let (name, host) = match hostname {
            Some(ref hn) => (
                hn.strip_suffix(".local").unwrap_or(hn).to_string(),
                if chosen_ip.is_ipv4() {
                    chosen_ip.to_string()
                } else {
                    hn.clone()
                },
            ),
            None => (chosen_ip.to_string(), chosen_ip.to_string()),
        };

        let mut services = Vec::new();
        if is_computer {
            services.push("SMB".to_string());
        }
        services.push("WSD".to_string());

        out.push(DiscoveredHost {
            name,
            host,
            protocol: DiscoveryProtocol::WsDiscovery,
            services,
        });
    }
    out
}

// ── mDNS / DNS-SD (RFC 6762 / 6763) ──────────────────────────────────────────

/// Build an RFC 6762 mDNS PTR query with the QU (unicast-response) bit set
/// so replies return cleanly to an ephemeral UDP socket without competing for port 5353.
pub fn build_mdns_ptr_query(service_name: &str) -> Vec<u8> {
    let mut pkt = Vec::with_capacity(64);
    // Header: ID=0, Flags=0, QDCOUNT=1, ANCOUNT=0, NSCOUNT=0, ARCOUNT=0
    pkt.extend_from_slice(&[0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0]);
    for label in service_name.trim_end_matches('.').split('.') {
        let bytes = label.as_bytes();
        if bytes.is_empty() || bytes.len() > 63 {
            continue;
        }
        pkt.push(bytes.len() as u8);
        pkt.extend_from_slice(bytes);
    }
    pkt.push(0); // root label
    pkt.extend_from_slice(&12u16.to_be_bytes()); // QTYPE = PTR
    pkt.extend_from_slice(&0x8001u16.to_be_bytes()); // QCLASS = IN | QU
    pkt
}

fn scan_mdns(timeout: Duration) -> Vec<DiscoveredHost> {
    let Ok(socket) = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0)) else {
        return Vec::new();
    };
    let _ = socket.set_multicast_ttl_v4(255);
    let _ = socket.set_read_timeout(Some(Duration::from_millis(150)));

    for &(service, _) in MDNS_SERVICES {
        let query = build_mdns_ptr_query(service);
        let _ = socket.send_to(&query, MDNS_MULTICAST);
    }

    let deadline = Instant::now() + timeout;
    let mut buf = vec![0u8; 8192];
    let mut results = Vec::new();

    while Instant::now() < deadline {
        match socket.recv_from(&mut buf) {
            Ok((len, peer)) => {
                results.extend(parse_mdns_response(&buf[..len], peer.ip()));
            }
            Err(_) => {}
        }
    }

    results
}

fn read_dns_name(packet: &[u8], start: usize) -> Option<(String, usize)> {
    let mut labels: Vec<String> = Vec::new();
    let mut pos = start;
    let mut end_after_name = None;
    let mut hops = 0usize;

    loop {
        if pos >= packet.len() || hops >= 32 {
            return None;
        }
        let len = packet[pos];
        if len == 0 {
            let final_pos = end_after_name.unwrap_or(pos + 1);
            return Some((labels.join("."), final_pos));
        }
        if len & 0xC0 == 0xC0 {
            if pos + 1 >= packet.len() {
                return None;
            }
            let ptr = (((len & 0x3F) as usize) << 8) | (packet[pos + 1] as usize);
            if ptr >= packet.len() {
                return None;
            }
            if end_after_name.is_none() {
                end_after_name = Some(pos + 2);
            }
            pos = ptr;
            hops += 1;
            continue;
        }
        if len & 0xC0 != 0 {
            return None;
        }
        let label_len = len as usize;
        let next = pos + 1 + label_len;
        if next > packet.len() {
            return None;
        }
        labels.push(String::from_utf8_lossy(&packet[pos + 1..next]).into_owned());
        pos = next;
    }
}

fn service_label_for_type(service_fqdn: &str) -> Option<&'static str> {
    let lower = service_fqdn.to_ascii_lowercase();
    if lower.contains("_smb._tcp") {
        Some("SMB")
    } else if lower.contains("_sftp-ssh._tcp") {
        Some("SFTP")
    } else if lower.contains("_webdav._tcp") || lower.contains("_webdavs._tcp") {
        Some("WebDAV")
    } else if lower.contains("_ftp._tcp") {
        Some("FTP")
    } else if lower.contains("_nfs._tcp") {
        Some("NFS")
    } else if lower.contains("_afpovertcp._tcp") {
        Some("AFP")
    } else {
        None
    }
}

/// Parse an mDNS response packet, correlating PTR, SRV, and A/AAAA records.
pub fn parse_mdns_response(packet: &[u8], _sender: IpAddr) -> Vec<DiscoveredHost> {
    if packet.len() < 12 {
        return Vec::new();
    }
    let flags = u16::from_be_bytes([packet[2], packet[3]]);
    if flags & 0x8000 == 0 {
        // Ignore query packets (QR bit == 0).
        return Vec::new();
    }
    let qdcount = u16::from_be_bytes([packet[4], packet[5]]) as usize;
    let ancount = u16::from_be_bytes([packet[6], packet[7]]) as usize;
    let nscount = u16::from_be_bytes([packet[8], packet[9]]) as usize;
    let arcount = u16::from_be_bytes([packet[10], packet[11]]) as usize;
    let total_rrs = ancount.saturating_add(nscount).saturating_add(arcount);

    let mut pos = 12usize;
    for _ in 0..qdcount {
        let Some((_, next)) = read_dns_name(packet, pos) else {
            return Vec::new();
        };
        if next + 4 > packet.len() {
            return Vec::new();
        }
        pos = next + 4;
    }

    let mut ptrs: Vec<(String, String)> = Vec::new();
    let mut srvs: HashMap<String, String> = HashMap::new();
    let mut addrs_v4: HashMap<String, Ipv4Addr> = HashMap::new();

    for _ in 0..total_rrs {
        let Some((name, next)) = read_dns_name(packet, pos) else {
            break;
        };
        if next + 10 > packet.len() {
            break;
        }
        let rtype = u16::from_be_bytes([packet[next], packet[next + 1]]);
        let rdlength = u16::from_be_bytes([packet[next + 8], packet[next + 9]]) as usize;
        let rdata_start = next + 10;
        let rdata_end = rdata_start.saturating_add(rdlength);
        if rdata_end > packet.len() {
            break;
        }
        match rtype {
            12 => {
                // PTR: service -> instance FQDN
                if let Some((target, _)) = read_dns_name(packet, rdata_start) {
                    ptrs.push((name, target));
                }
            }
            33 => {
                // SRV: priority(2) weight(2) port(2) target(name)
                if rdlength >= 6 {
                    if let Some((target, _)) = read_dns_name(packet, rdata_start + 6) {
                        srvs.insert(name.to_ascii_lowercase(), target);
                    }
                }
            }
            1 => {
                // A: IPv4
                if rdlength == 4 {
                    let ip = Ipv4Addr::new(
                        packet[rdata_start],
                        packet[rdata_start + 1],
                        packet[rdata_start + 2],
                        packet[rdata_start + 3],
                    );
                    if !ip.is_loopback() {
                        addrs_v4.insert(name.to_ascii_lowercase(), ip);
                    }
                }
            }
            _ => {}
        }
        pos = rdata_end;
    }

    let mut out = Vec::new();
    for (service_fqdn, instance_fqdn) in ptrs {
        let Some(service_label) = service_label_for_type(&service_fqdn) else {
            continue;
        };
        let instance_lower = instance_fqdn.to_ascii_lowercase();
        let target_host = srvs.get(&instance_lower).cloned();
        // Resolve the advertised SRV target; never substitute the responder's
        // address, which may belong to a proxy. DNS-SD replies may omit the
        // additional A record, so an unresolved service is left unresolved.
        let Some(resolved_ip) = target_host
            .as_ref()
            .and_then(|t| addrs_v4.get(&t.to_ascii_lowercase()).copied())
        else {
            continue;
        };

        let display_name = instance_fqdn
            .split('.')
            .next()
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| {
                target_host
                    .as_deref()
                    .map(|h| h.strip_suffix(".local").unwrap_or(h).to_string())
            })
            .unwrap_or_else(|| resolved_ip.to_string());

        let host = resolved_ip.to_string();
        if host.is_empty() || host == "127.0.0.1" || host == "::1" {
            continue;
        }

        out.push(DiscoveredHost {
            name: display_name,
            host,
            protocol: DiscoveryProtocol::Mdns,
            services: vec![service_label.to_string()],
        });
    }

    out
}

// ── Avahi (Linux `avahi-browse -a -r -p -t`) ─────────────────────────────────

#[cfg(target_os = "linux")]
fn scan_avahi(timeout: Duration) -> Vec<DiscoveredHost> {
    use std::process::{Command, Stdio};

    let Ok(mut child) = Command::new("avahi-browse")
        .args(["-a", "-r", "-p", "-t"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    else {
        return Vec::new();
    };

    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(50));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return Vec::new();
            }
        }
    }

    let Ok(output) = child.wait_with_output() else {
        return Vec::new();
    };
    parse_avahi_browse_output(&String::from_utf8_lossy(&output.stdout))
}

fn unescape_avahi_field(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 3 < bytes.len() {
            let digits = &bytes[i + 1..i + 4];
            if digits.iter().all(u8::is_ascii_digit) {
                if let Ok(text) = std::str::from_utf8(digits) {
                    if let Ok(val) = text.parse::<u8>() {
                        out.push(val);
                        i += 4;
                        continue;
                    }
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Parse semicolon-delimited output from `avahi-browse -a -r -p -t`.
pub fn parse_avahi_browse_output(stdout: &str) -> Vec<DiscoveredHost> {
    let mut out = Vec::new();
    for line in stdout.lines() {
        if !line.starts_with("=;") {
            continue;
        }
        let fields: Vec<&str> = line.split(';').collect();
        if fields.len() < 8 {
            continue;
        }
        let proto = fields[2];
        if proto != "IPv4" && proto != "IPv6" {
            continue;
        }
        let service_type = fields[4];
        let Some(service_label) = service_label_for_type(service_type) else {
            continue;
        };
        let address = fields[7].trim();
        if address.is_empty() || address.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback()) {
            continue;
        }
        let raw_name = unescape_avahi_field(fields[3].trim());
        let hostname = fields[6].trim().trim_end_matches('.');
        let display_name = if !raw_name.is_empty() {
            raw_name
        } else {
            hostname
                .strip_suffix(".local")
                .unwrap_or(hostname)
                .to_string()
        };
        out.push(DiscoveredHost {
            name: if display_name.is_empty() {
                address.to_string()
            } else {
                display_name
            },
            host: address.to_string(),
            protocol: DiscoveryProtocol::Avahi,
            services: vec![service_label.to_string()],
        });
    }
    out
}

// ── Deduplication & Merging ──────────────────────────────────────────────────

pub fn merge_discovered_hosts(hosts: Vec<DiscoveredHost>) -> Vec<DiscoveredHost> {
    let mut by_host: HashMap<String, DiscoveredHost> = HashMap::new();

    for item in hosts {
        let host_key = item.host.trim().to_ascii_lowercase();
        if host_key.is_empty()
            || host_key == "localhost"
            || host_key.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
        {
            continue;
        }
        if let Some(existing) = by_host.get_mut(&host_key) {
            // Upgrade raw-IP display names when another protocol (mDNS/Avahi/WSD)
            // provides a human-readable machine name for the same IP.
            let existing_is_ip = existing.name.parse::<IpAddr>().is_ok();
            let incoming_is_ip = item.name.parse::<IpAddr>().is_ok();
            if existing_is_ip && !incoming_is_ip {
                existing.name = item.name;
            }
            for svc in item.services {
                if !existing
                    .services
                    .iter()
                    .any(|s| s.eq_ignore_ascii_case(&svc))
                {
                    existing.services.push(svc);
                }
            }
        } else {
            by_host.insert(host_key, item);
        }
    }

    let mut list: Vec<DiscoveredHost> = by_host.into_values().collect();
    for item in &mut list {
        item.services.sort_by_key(|s| match s.as_str() {
            "SMB" => 0,
            "SFTP" => 1,
            "WebDAV" => 2,
            "FTP" => 3,
            "NFS" => 4,
            "WSD" => 5,
            _ => 6,
        });
    }
    list.sort_by(|a, b| {
        a.name
            .to_ascii_lowercase()
            .cmp(&b.name.to_ascii_lowercase())
            .then_with(|| a.host.cmp(&b.host))
    });
    list
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_wsd_computer_probe_match() {
        let xml = r#"<?xml version="1.0" encoding="utf-8"?>
<soap:Envelope xmlns:soap="http://www.w3.org/2003/05/soap-envelope"
  xmlns:d="http://schemas.xmlsoap.org/ws/2005/04/discovery"
  xmlns:pub="http://schemas.microsoft.com/windows/pub/2005/07">
  <soap:Body>
    <d:ProbeMatches>
      <d:ProbeMatch>
        <d:Types>pub:Computer</d:Types>
        <d:XAddrs>http://WORKSTATION-PC:5357/1234 http://192.168.1.42:5357/1234</d:XAddrs>
      </d:ProbeMatch>
    </d:ProbeMatches>
  </soap:Body>
</soap:Envelope>"#;
        let found = parse_wsd_probe_match(xml, IpAddr::V4(Ipv4Addr::new(192, 168, 1, 42)));
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].name, "WORKSTATION-PC");
        assert_eq!(found[0].host, "192.168.1.42");
        assert_eq!(found[0].protocol, DiscoveryProtocol::WsDiscovery);
        assert_eq!(found[0].services, vec!["SMB", "WSD"]);
    }

    #[test]
    fn builds_and_parses_mdns_ptr_srv_a_response_with_compression() {
        let query = build_mdns_ptr_query("_smb._tcp.local");
        assert!(query.len() > 20);
        // QCLASS has QU bit (0x8001)
        assert_eq!(&query[query.len() - 2..], &[0x80, 0x01]);

        // Craft an RFC 6762 response with 1 PTR, 1 SRV, and 1 A record using name compression.
        let mut pkt = Vec::new();
        // Header: ID=0, QR=1 (0x8400), QD=0, AN=1, NS=0, AR=2
        pkt.extend_from_slice(&[0, 0, 0x84, 0x00, 0, 0, 0, 1, 0, 0, 0, 2]);

        // Offset 12: "_smb._tcp.local."
        let service_off = pkt.len() as u16;
        pkt.extend_from_slice(&[
            4, b'_', b's', b'm', b'b', 4, b'_', b't', b'c', b'p', 5, b'l', b'o', b'c', b'a', b'l',
            0,
        ]);
        // PTR RR header: type=12, class=1, ttl=120
        pkt.extend_from_slice(&[0, 12, 0, 1, 0, 0, 0, 120]);
        // RDATA: "HomeNAS" + pointer to service_off
        let ptr_rdata_len = (1 + 7 + 2) as u16;
        pkt.extend_from_slice(&ptr_rdata_len.to_be_bytes());
        let instance_off = pkt.len() as u16;
        pkt.push(7);
        pkt.extend_from_slice(b"HomeNAS");
        pkt.extend_from_slice(&(0xC000 | service_off).to_be_bytes());

        // SRV RR: name = pointer to instance_off
        pkt.extend_from_slice(&(0xC000 | instance_off).to_be_bytes());
        pkt.extend_from_slice(&[0, 33, 0, 1, 0, 0, 0, 120]);
        // RDATA: prio(2) weight(2) port=445(2) + "homenas.local."
        let srv_target = [
            7, b'h', b'o', b'm', b'e', b'n', b'a', b's', 5, b'l', b'o', b'c', b'a', b'l', 0,
        ];
        pkt.extend_from_slice(&((6 + srv_target.len()) as u16).to_be_bytes());
        pkt.extend_from_slice(&[0, 0, 0, 0, 0x01, 0xBD]); // port 445
        let target_off = pkt.len() as u16;
        pkt.extend_from_slice(&srv_target);

        // A RR: name = pointer to target_off -> 192.168.1.99
        pkt.extend_from_slice(&(0xC000 | target_off).to_be_bytes());
        pkt.extend_from_slice(&[0, 1, 0, 1, 0, 0, 0, 120, 0, 4, 192, 168, 1, 99]);

        let found = parse_mdns_response(&pkt, IpAddr::V4(Ipv4Addr::new(192, 168, 1, 99)));
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].name, "HomeNAS");
        assert_eq!(found[0].host, "192.168.1.99");
        assert_eq!(found[0].protocol, DiscoveryProtocol::Mdns);
        assert_eq!(found[0].services, vec!["SMB"]);
    }

    #[test]
    fn mdns_proxy_without_a_record_is_left_unresolved() {
        // PTR + SRV only (no A record): the responder is a proxy at .1 while
        // the advertised target is homenas.local. The proxy must not be
        // listed as the SMB endpoint.
        fn build(include_a: bool) -> Vec<u8> {
            let mut pkt = Vec::new();
            let ar = if include_a { 2 } else { 1 };
            pkt.extend_from_slice(&[0, 0, 0x84, 0x00, 0, 0, 0, 1, 0, 0, 0, ar]);
            let service_off = pkt.len() as u16;
            pkt.extend_from_slice(&[
                4, b'_', b's', b'm', b'b', 4, b'_', b't', b'c', b'p', 5, b'l', b'o', b'c', b'a',
                b'l', 0,
            ]);
            pkt.extend_from_slice(&[0, 12, 0, 1, 0, 0, 0, 120]);
            let ptr_rdata_len = (1 + 7 + 2) as u16;
            pkt.extend_from_slice(&ptr_rdata_len.to_be_bytes());
            let instance_off = pkt.len() as u16;
            pkt.push(7);
            pkt.extend_from_slice(b"HomeNAS");
            pkt.extend_from_slice(&(0xC000 | service_off).to_be_bytes());
            pkt.extend_from_slice(&(0xC000 | instance_off).to_be_bytes());
            pkt.extend_from_slice(&[0, 33, 0, 1, 0, 0, 0, 120]);
            let srv_target = [
                7, b'h', b'o', b'm', b'e', b'n', b'a', b's', 5, b'l', b'o', b'c', b'a', b'l', 0,
            ];
            pkt.extend_from_slice(&((6 + srv_target.len()) as u16).to_be_bytes());
            pkt.extend_from_slice(&[0, 0, 0, 0, 0x01, 0xBD]);
            let target_off = pkt.len() as u16;
            pkt.extend_from_slice(&srv_target);
            if include_a {
                pkt.extend_from_slice(&(0xC000 | target_off).to_be_bytes());
                pkt.extend_from_slice(&[0, 1, 0, 1, 0, 0, 0, 120, 0, 4, 192, 168, 1, 99]);
            }
            pkt
        }

        let proxy = IpAddr::V4(Ipv4Addr::new(192, 168, 1, 1));
        assert!(parse_mdns_response(&build(false), proxy).is_empty());

        // With a matching A record for the advertised target, use that
        // address rather than the proxy's.
        let found = parse_mdns_response(&build(true), proxy);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].host, "192.168.1.99");
    }

    #[test]
    fn parses_avahi_output_and_merges_multi_protocol_duplicates() {
        let avahi = "\
+;eth0;IPv4;NAS\\032Box;_smb._tcp;local\n\
=;eth0;IPv4;NAS\\032Box;_smb._tcp;local;nasbox.local;192.168.1.50;445;\"\"\n\
=;eth0;IPv4;LinuxBox;_sftp-ssh._tcp;local;linuxbox.local;192.168.1.60;22;\"\"\n\
=;eth0;IPv4;Printer;_ipp._tcp;local;printer.local;192.168.1.70;631;\"\"\n";

        let avahi_hosts = parse_avahi_browse_output(avahi);
        assert_eq!(avahi_hosts.len(), 2);
        assert_eq!(avahi_hosts[0].name, "NAS Box");
        assert_eq!(avahi_hosts[0].host, "192.168.1.50");

        // Merge with an IP-only WSD reply for the same NAS IP -> keeps "NAS Box" + merges SMB & WSD
        let mut combined = avahi_hosts;
        combined.push(DiscoveredHost {
            name: "192.168.1.50".into(),
            host: "192.168.1.50".into(),
            protocol: DiscoveryProtocol::WsDiscovery,
            services: vec!["WSD".into()],
        });
        let merged = merge_discovered_hosts(combined);
        assert_eq!(merged.len(), 2);
        let nas = merged.iter().find(|h| h.host == "192.168.1.50").unwrap();
        assert_eq!(nas.name, "NAS Box");
        assert_eq!(nas.services, vec!["SMB", "WSD"]);
    }
}
