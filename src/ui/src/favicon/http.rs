use std::sync::OnceLock;

/// Largest page or icon body accepted for a link preview. A page can be
/// arbitrarily large, and any app can put a URL on the clipboard, so the body
/// is capped instead of being read into memory in full.
const MAX_FETCH_BYTES: usize = 2 * 1024 * 1024;

/// Read a response body up to [`MAX_FETCH_BYTES`]. `None` when the response
/// declares or streams more than that.
async fn read_body_capped(resp: reqwest::Response) -> Option<Vec<u8>> {
    if resp
        .content_length()
        .is_some_and(|len| len > MAX_FETCH_BYTES as u64)
    {
        return None;
    }
    let mut out = Vec::new();
    let mut resp = resp;
    loop {
        match resp.chunk().await {
            Ok(Some(chunk)) => {
                if out.len() + chunk.len() > MAX_FETCH_BYTES {
                    return None;
                }
                out.extend_from_slice(&chunk);
            }
            Ok(None) => return Some(out),
            Err(_) => return None,
        }
    }
}

fn is_non_public_v4(ip: std::net::Ipv4Addr) -> bool {
    let [a, b, ..] = ip.octets();
    ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_unspecified()
        // Shared address space (100.64.0.0/10), used by Tailscale and CGNAT.
        || (a == 100 && (64..128).contains(&b))
}

/// Whether a link-preview fetch may target this URL. A copied link can point
/// at the user's own machine or LAN (a pasted URL, or a page that puts one on
/// the clipboard); the preview must not probe those. Callers must apply this
/// to redirect targets too.
///
/// shortcut: only the literal host is checked, so a public name that resolves
/// to a private address still gets fetched; pin the resolved IP if this ever
/// runs somewhere other than the user's own desktop.
pub(super) fn is_fetchable_url(url: &str) -> bool {
    let Ok(parsed) = url::Url::parse(url) else {
        return false;
    };
    if !matches!(parsed.scheme(), "http" | "https") {
        return false;
    }
    match parsed.host() {
        Some(url::Host::Domain(domain)) => {
            let domain = domain.trim_end_matches('.');
            domain != "localhost"
                && !domain.ends_with(".localhost")
                && domain != "local"
                && !domain.ends_with(".local")
                && domain != "home.arpa"
                && !domain.ends_with(".home.arpa")
        }
        Some(url::Host::Ipv4(ip)) => !is_non_public_v4(ip),
        Some(url::Host::Ipv6(ip)) => {
            // `::ffff:127.0.0.1` is loopback on the wire but not per flag, and
            // `::` is "any address", which Linux connects to localhost.
            let mapped = ip.to_ipv4_mapped().is_some_and(is_non_public_v4);
            !(ip.is_loopback()
                || ip.is_unique_local()
                || ip.is_unicast_link_local()
                || ip.is_unspecified()
                || mapped)
        }
        None => false,
    }
}

const FAVICON_FETCH_TIMEOUT_SECS: u64 = 3;

/// One client for every page and icon fetch. Each `Client` owns a connection
/// pool, so building one per request paid a fresh TLS handshake per icon.
/// Redirects are re-checked: a public URL can otherwise bounce the fetch to a
/// private address that `is_fetchable_url` refused on the first hop.
pub(super) fn http_client() -> Option<&'static reqwest::Client> {
    static CLIENT: OnceLock<Option<reqwest::Client>> = OnceLock::new();
    CLIENT
        .get_or_init(|| {
            reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(FAVICON_FETCH_TIMEOUT_SECS))
                .user_agent(crate::external::USER_AGENT)
                .redirect(reqwest::redirect::Policy::custom(|attempt| {
                    if is_fetchable_url(attempt.url().as_str()) {
                        attempt.follow()
                    } else {
                        attempt.stop()
                    }
                }))
                .build()
                .ok()
        })
        .as_ref()
}

pub(super) async fn download_bytes(client: &reqwest::Client, url: &str) -> Option<Vec<u8>> {
    if !is_fetchable_url(url) {
        return None;
    }
    let resp = client.get(url).send().await.ok()?;
    if !resp.status().is_success() {
        return None;
    }
    read_body_capped(resp).await
}

#[cfg(test)]
mod tests {
    use super::is_fetchable_url;

    #[test]
    fn accepts_public_hosts() {
        for url in [
            "https://github.com/foo",
            "http://example.com",
            "https://[2001:db8::1]/x",
        ] {
            assert!(is_fetchable_url(url), "for {url}");
        }
    }

    #[test]
    fn refuses_local_and_private_hosts() {
        for url in [
            "http://localhost:8080/admin",
            "http://app.localhost/",
            "http://127.0.0.1/",
            "http://10.1.2.3/",
            "http://172.16.0.1/",
            "http://192.168.1.1/",
            "http://169.254.169.254/latest/meta-data/",
            "http://100.64.0.1/",
            "http://100.127.255.254/",
            "http://printer.local/",
            "http://nas.home.arpa/",
            "http://[::1]/",
            "http://[fd00::1]/",
            // Addresses that Linux routes to localhost even though the IP
            // predicates do not flag them as loopback.
            "http://0.0.0.0:8080/",
            "http://[::]/",
            "http://[::ffff:127.0.0.1]/",
            "http://[::ffff:100.64.0.1]/",
            "http://localhost.:8080/admin",
            "ftp://example.com/file",
            "not a url",
        ] {
            assert!(!is_fetchable_url(url), "for {url}");
        }
    }
}
