use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::Duration;

use eyre::{Context as _, Result};

pub struct ValidatedTarget {
    pub url: reqwest::Url,
    pub host: String,
    pub pinned_addrs: Vec<SocketAddr>,
}

pub fn is_private_or_local_ip_v4(v4: Ipv4Addr) -> bool {
    let octets = v4.octets();
    v4.is_loopback()
        || v4.is_private()
        || v4.is_link_local()
        || v4.is_unspecified()
        || v4.is_broadcast()
        || v4.is_documentation()
        || v4.is_multicast()
        || octets[0] == 0
        || (octets[0] == 100 && (octets[1] & 0xc0) == 64)
        || (octets[0] == 192 && octets[1] == 0 && octets[2] == 0)
        || (octets[0] == 198 && (octets[1] & 0xfe) == 18)
        || octets[0] >= 240
}

pub fn is_private_or_local_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_private_or_local_ip_v4(v4),
        IpAddr::V6(v6) => {
            let segs = v6.segments();
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || v6.to_ipv4_mapped().is_some_and(is_private_or_local_ip_v4)
                || v6.to_ipv4().is_some_and(is_private_or_local_ip_v4)
                || (segs[0] & 0xfe00) == 0xfc00
                || (segs[0] & 0xffc0) == 0xfe80
                || (segs[0] & 0xffc0) == 0xfec0
                || (segs[0] == 0x2001 && segs[1] == 0x0db8)
                || (segs[0] == 0x2001 && segs[1] == 0x0000)
                || (segs[0] == 0x2001 && segs[1] == 0x0002 && segs[2] == 0)
                || (segs[0] == 0x2001 && (segs[1] & 0xfff0) == 0x0020)
                || segs[0] == 0x2002
                || (segs[0] == 0x0064
                    && segs[1] == 0xff9b
                    && segs[2] == 0
                    && segs[3] == 0
                    && segs[4] == 0
                    && segs[5] == 0)
                || (segs[0] == 0x0064 && segs[1] == 0xff9b && segs[2] == 0x0001)
                || (segs[0] == 0
                    && segs[1] == 0
                    && segs[2] == 0
                    && segs[3] == 0
                    && segs[4] == 0xffff)
                || (segs[0] == 0x0100 && segs[1] == 0 && segs[2] == 0 && segs[3] == 0)
        }
    }
}

fn parse_and_validate_url_target(url_str: &str) -> Result<(reqwest::Url, String, u16)> {
    let raw = url_str
        .trim()
        .trim_matches(|c| matches!(c, '"' | '\'' | '`' | '<' | '>'))
        .trim();
    let mut parsed = reqwest::Url::parse(raw).context("invalid URL")?;
    let scheme = parsed.scheme();
    if scheme != "http" && scheme != "https" {
        eyre::bail!("URL scheme must be http or https");
    }

    let raw_host = parsed
        .host_str()
        .ok_or_else(|| eyre::eyre!("URL has no host"))?
        .trim_start_matches('[')
        .trim_end_matches(']')
        .trim_end_matches('.')
        .to_owned();
    if raw_host.is_empty() {
        eyre::bail!("URL has empty host");
    }
    if parsed.host_str().is_some_and(|h| h.ends_with('.')) {
        parsed
            .set_host(Some(&raw_host))
            .context("failed to normalize host")?;
    }

    // Re-read the normalized host from `parsed` so shorthand IPv4 forms like `2130706433..`
    // that `set_host` normalizes into `127.0.0.1` are always validated as IPs.
    let host = parsed
        .host_str()
        .ok_or_else(|| eyre::eyre!("URL has no host"))?
        .trim_start_matches('[')
        .trim_end_matches(']')
        .trim_end_matches('.')
        .to_owned();
    if host.is_empty() {
        eyre::bail!("URL has empty host");
    }
    let host_lower = host.to_ascii_lowercase();

    if host_lower == "localhost"
        || host_lower.ends_with(".localhost")
        || host_lower.ends_with(".local")
        || host_lower.ends_with(".internal")
        || host_lower.ends_with(".lan")
        || host_lower.ends_with(".home")
        || host_lower.ends_with(".localdomain")
        || host_lower.ends_with(".corp")
        || host_lower.ends_with(".onion")
    {
        eyre::bail!("Local and internal hostnames are not allowed");
    }

    let port = parsed.port_or_known_default().unwrap_or(80);
    if !matches!(port, 80 | 443) {
        eyre::bail!("Only ports 80 and 443 are permitted (got {port})");
    }

    Ok((parsed, host, port))
}

pub async fn validate_and_resolve_url(url_str: &str) -> Result<ValidatedTarget> {
    let (parsed, host, port) = parse_and_validate_url_target(url_str)?;

    if let Ok(ip) = host.parse::<IpAddr>() {
        if is_private_or_local_ip(ip) {
            eyre::bail!("Private or local IP addresses are not allowed: {ip}");
        }
        return Ok(ValidatedTarget {
            url: parsed,
            host,
            pinned_addrs: vec![SocketAddr::new(ip, port)],
        });
    }

    let addrs = tokio::time::timeout(
        Duration::from_secs(5),
        tokio::net::lookup_host((host.as_str(), port)),
    )
    .await
    .context("DNS lookup timed out")?
    .context("failed to resolve host for security check")?;

    let mut pinned_addrs = Vec::new();
    for addr in addrs {
        if is_private_or_local_ip(addr.ip()) {
            eyre::bail!(
                "Host resolves to a private or local IP address: {}",
                addr.ip()
            );
        }
        pinned_addrs.push(addr);
    }
    if pinned_addrs.is_empty() {
        eyre::bail!("Host did not resolve to any IP address");
    }

    Ok(ValidatedTarget {
        url: parsed,
        host,
        pinned_addrs,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn blocks_private_local_and_disallowed_ports() {
        for blocked in [
            "http://127.0.0.1/",
            "http://2130706433../",
            "http://127.1../",
            "http://10.0.0.1/secret",
            "http://169.254.169.254/latest/meta-data/",
            "http://[::1]/",
            "http://localhost/health",
            "http://sub.localhost/",
            "https://1.1.1.1:8443/",
            "http://1.1.1.1:8080/",
            "file:///etc/passwd",
        ] {
            assert!(
                validate_and_resolve_url(blocked).await.is_err(),
                "expected URL to be blocked: {blocked}"
            );
        }
    }

    #[tokio::test]
    async fn allows_public_ip_on_standard_ports() {
        let target = validate_and_resolve_url("https://1.1.1.1/test")
            .await
            .expect("public IP over https should be allowed");
        assert_eq!(target.host, "1.1.1.1");
        assert_eq!(target.pinned_addrs.len(), 1);
        assert_eq!(target.pinned_addrs[0].port(), 443);
    }
}
