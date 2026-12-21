//! Shared outbound SSRF validation and DNS-pinned HTTP client builder.
//!
//! Blocks private, loopback, link-local, CGNAT, documentation, NAT64, 6to4, Teredo,
//! IPv4-mapped/compatible IPv6, and local/metadata hostnames, and pins resolved socket
//! addresses on `reqwest::ClientBuilder::resolve_to_addrs` with `redirect::Policy::none()`
//! to prevent DNS-rebinding TOCTOU and redirect SSRF.

use crate::agent::error::{AgentError, AgentResult};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;
use url::Url;

/// Returns `true` if an IP address is loopback, private, link-local, unspecified,
/// CGNAT, documentation, IETF protocol assignment, multicast, or tunneling/special-use.
pub fn is_private_or_special_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_private_or_special_ipv4(v4),
        IpAddr::V6(v6) => is_private_or_special_ipv6(v6),
    }
}

fn is_private_or_special_ipv4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_broadcast()
        || ip.is_documentation()
        || ip.is_unspecified()
        || ip.is_multicast()
        // Shared address space / CGNAT 100.64.0.0/10 & Alibaba metadata 100.100.100.200
        || (a == 100 && (b & 0b1100_0000) == 64)
        // IETF Protocol Assignments 192.0.0.0/24
        || (a == 192 && b == 0 && c == 0)
        // Benchmarking 198.18.0.0/15
        || (a == 198 && (b == 18 || b == 19))
        // Current network 0.0.0.0/8
        || a == 0
        // Reserved 240.0.0.0/4
        || a >= 240
}

fn is_private_or_special_ipv6(ip: Ipv6Addr) -> bool {
    if let Some(mapped) = ip.to_ipv4_mapped() {
        return is_private_or_special_ipv4(mapped);
    }
    let segs = ip.segments();
    // Deprecated IPv4-compatible IPv6 ::a.b.c.d
    if segs[0..6] == [0, 0, 0, 0, 0, 0] && (segs[6] != 0 || segs[7] > 1) {
        let embedded = Ipv4Addr::new(
            (segs[6] >> 8) as u8,
            (segs[6] & 0xff) as u8,
            (segs[7] >> 8) as u8,
            (segs[7] & 0xff) as u8,
        );
        if is_private_or_special_ipv4(embedded) {
            return true;
        }
    }
    ip.is_loopback()
        || ip.is_unspecified()
        || ip.is_multicast()
        // Unique local fc00::/7
        || (segs[0] & 0xfe00) == 0xfc00
        // Link-local fe80::/10
        || (segs[0] & 0xffc0) == 0xfe80
        // Site-local deprecated fec0::/10
        || (segs[0] & 0xffc0) == 0xfec0
        // Documentation 2001:db8::/32
        || (segs[0] == 0x2001 && segs[1] == 0x0db8)
        // NAT64 well-known prefix 64:ff9b::/96 & local-use 64:ff9b:1::/48
        || (segs[0] == 0x0064
            && segs[1] == 0xff9b
            && (segs[2] == 0x0001 || segs[2..6] == [0, 0, 0, 0]))
        // 6to4 2002::/16 (can tunnel arbitrary private IPv4)
        || segs[0] == 0x2002
        // Teredo 2001::/32 (can tunnel arbitrary private IPv4)
        || (segs[0] == 0x2001 && segs[1] == 0x0000)
}

/// Validates an outbound HTTP(S) URL statically for SSRF protection.
pub fn validate_outbound_url_static(raw_url: &str, allow_private: bool) -> AgentResult<Url> {
    let url = Url::parse(raw_url)
        .map_err(|e| AgentError::invalid_argument(format!("invalid URL '{raw_url}': {e}")))?;
    match url.scheme() {
        "http" | "https" => {}
        other => {
            return Err(AgentError::invalid_argument(format!(
                "unsupported URL scheme '{other}'; only http and https are permitted"
            )));
        }
    }
    let host = url
        .host_str()
        .ok_or_else(|| AgentError::invalid_argument(format!("URL '{raw_url}' is missing a host")))?;
    if allow_private {
        return Ok(url);
    }

    let lower = host.trim_end_matches('.').to_ascii_lowercase();
    if lower == "localhost"
        || lower.ends_with(".localhost")
        || lower.ends_with(".local")
        || lower.ends_with(".internal")
        || lower == "metadata.google.internal"
    {
        return Err(AgentError::permission_denied(format!(
            "refusing private/local URL host '{host}' (SSRF protection)"
        ))
        .with_hint(
            "Pass --allow-private-webhook (or explicit private override) if intentional.",
        ));
    }

    let trimmed_ip = lower.trim_start_matches('[').trim_end_matches(']');
    if let Ok(ip) = trimmed_ip.parse::<IpAddr>()
        && is_private_or_special_ip(ip)
    {
        return Err(AgentError::permission_denied(format!(
            "refusing private or special IP address '{ip}' (SSRF protection)"
        ))
        .with_hint(
            "Pass --allow-private-webhook (or explicit private override) if intentional.",
        ));
    }

    Ok(url)
}

/// Validates an outbound HTTP(S) URL including DNS resolution checks and returns
/// `(validated_url, validated_socket_addrs)` so callers can pin the exact resolved IPs
/// via [`build_safe_http_client_for_url`] and prevent DNS-rebinding TOCTOU SSRF.
pub async fn validate_outbound_url(
    raw_url: &str,
    allow_private: bool,
) -> AgentResult<(Url, Vec<SocketAddr>)> {
    let url = validate_outbound_url_static(raw_url, allow_private)?;
    let host = url.host_str().unwrap_or_default();
    let port = url.port_or_known_default().unwrap_or(80);
    let trimmed_ip = host.trim_start_matches('[').trim_end_matches(']');
    if let Ok(ip) = trimmed_ip.parse::<IpAddr>() {
        if !allow_private && is_private_or_special_ip(ip) {
            return Err(AgentError::permission_denied(format!(
                "refusing private or special IP address '{ip}' (SSRF protection)"
            ))
            .with_hint(
                "Pass --allow-private-webhook (or explicit private override) if intentional.",
            ));
        }
        return Ok((url, vec![SocketAddr::new(ip, port)]));
    }
    if allow_private {
        return Ok((url, Vec::new()));
    }
    let resolved: Vec<SocketAddr> = tokio::net::lookup_host((host, port))
        .await
        .map_err(|e| AgentError::network_error(format!("failed to resolve host '{host}': {e}")))?
        .collect();
    if resolved.is_empty() {
        return Err(AgentError::network_error(format!(
            "host '{host}' resolved to no addresses"
        )));
    }
    for addr in &resolved {
        if is_private_or_special_ip(addr.ip()) {
            return Err(AgentError::permission_denied(format!(
                "host '{host}' resolved to private/special IP '{}' (SSRF protection)",
                addr.ip()
            ))
            .with_hint(
                "Pass --allow-private-webhook (or explicit private override) if intentional.",
            ));
        }
    }
    Ok((url, resolved))
}

/// Builds a `reqwest::Client` pinned to the pre-validated `resolved_addrs` (eliminating
/// DNS-rebinding TOCTOU) with automatic redirects disabled and a bounded timeout.
pub fn build_safe_http_client_for_url(
    url: &Url,
    resolved_addrs: &[SocketAddr],
    timeout: Duration,
) -> AgentResult<reqwest::Client> {
    let mut builder = biliup::http_client_builder()
        .timeout(timeout)
        .redirect(reqwest::redirect::Policy::none())
        .user_agent(format!("biliup/{}", env!("CARGO_PKG_VERSION")));
    if !resolved_addrs.is_empty()
        && let Some(host) = url.host_str()
    {
        let trimmed_ip = host.trim_start_matches('[').trim_end_matches(']');
        if trimmed_ip.parse::<IpAddr>().is_err() {
            builder = builder.resolve_to_addrs(host, resolved_addrs);
        }
    }
    builder.build().map_err(|e| {
        AgentError::internal_error(format!("failed to build HTTP client: {}", e.without_url()))
    })
}
