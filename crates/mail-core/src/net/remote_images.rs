//! SSRF- and pixel-bomb-hardened opt-in remote image fetcher (`reqwest 0.13.5` + `image 0.25.10`).
//!
//! Enforces:
//! - TLS 1.2+ via `rustls` (`ring` + `rustls-platform-verifier`), zero OpenSSL / `aws-lc-sys`,
//!   zero cookies, zero proxies, zero automatic decompression.
//! - Custom `reqwest::dns::Resolve` + URL host pre-check canonicalizing every IP
//!   (`IpAddr::to_canonical()`) and rejecting loopback, RFC 1918 private, CGNAT (`100.64.0.0/10`),
//!   link-local, ULA, unspecified (`0.0.0.0/8`, `::`), multicast, and broadcast addresses.
//! - Custom `redirect::Policy` (`<= 5` hops, `http`/`https` only, zero embedded credentials,
//!   zero `Referer`/`Authorization` headers).
//! - Streaming caps: `<= 10 MB`/image, `<= 50` URLs & `<= 50 MB` total/message, concurrency `<= 6`,
//!   `<= 10s` timeout.
//! - Raster magic-byte validation (`PNG`/`JPEG`/`GIF`/`WebP` only, rejecting `svg+xml`) and
//!   `image` dimension cap (`<= 8192×8192 px`, `<= 16,777,216` px / `<= 64 MB` RGBA) checked
//!   before full RGBA decode.

use std::collections::{HashMap, HashSet};
use std::io::Cursor;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use image::ImageReader;
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use reqwest::redirect;
use tokio::sync::Semaphore;
use url::{Host, Url};

use crate::error::CoreError;
use crate::net::build_tls_client_config;

/// Maximum bytes accepted for a single remote image (`10 MB`).
pub const MAX_REMOTE_IMAGE_BYTES: usize = 10 * 1024 * 1024;

/// Maximum remote image URLs fetched per message.
pub const MAX_REMOTE_IMAGE_URLS: usize = 50;

/// Maximum cumulative bytes accepted across all remote images in a single message (`50 MB`).
pub const MAX_REMOTE_IMAGES_TOTAL_BYTES: usize = 50 * 1024 * 1024;

/// Maximum concurrent in-flight remote image requests per message.
pub const MAX_CONCURRENT_REMOTE_FETCHES: usize = 6;

/// Maximum HTTP redirect hops followed per remote image request.
pub const MAX_REDIRECT_HOPS: usize = 5;

/// Per-image fetch timeout (`10s`).
pub const REMOTE_IMAGE_TIMEOUT: Duration = Duration::from_secs(10);

/// Maximum image width or height in pixels (`8192 px`).
pub const MAX_IMAGE_DIMENSION_PX: u32 = 8192;

/// Maximum total pixel count (`16,777,216` px = `64 MB` RGBA).
pub const MAX_IMAGE_PIXELS: u64 = 16_777_216;

/// Returns `true` if `ip` (after `IpAddr::to_canonical()`) falls in any SSRF-blocked range:
/// loopback, RFC 1918 private, CGNAT (`100.64.0.0/10`), link-local, ULA (`fc00::/7`),
/// unspecified (`0.0.0.0/8`, `::`), multicast, broadcast, or reserved (`240.0.0.0/4`).
pub fn is_blocked_ip(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(v4) => {
            let octets = v4.octets();
            let is_cgnat = octets[0] == 100 && (octets[1] & 0xC0) == 64;
            let is_unspecified_net = octets[0] == 0;
            let is_reserved = octets[0] >= 240;
            v4.is_loopback()
                || v4.is_private()
                || is_cgnat
                || v4.is_link_local()
                || is_unspecified_net
                || v4.is_multicast()
                || v4.is_broadcast()
                || is_reserved
        }
        IpAddr::V6(v6) => {
            let seg0 = v6.segments()[0];
            let is_ula = (seg0 & 0xfe00) == 0xfc00;
            let is_link_local = (seg0 & 0xffc0) == 0xfe80;
            let is_site_local = (seg0 & 0xffc0) == 0xfec0;
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || is_ula
                || is_link_local
                || is_site_local
        }
    }
}

fn is_ip_allowed(ip: IpAddr, allow_loopback_for_tests: bool) -> bool {
    let canonical = ip.to_canonical();
    if allow_loopback_for_tests && canonical.is_loopback() {
        return true;
    }
    !is_blocked_ip(canonical)
}

/// Validates a remote image URL before initial fetch or redirect follow.
///
/// Requires `http`/`https`, non-empty host, zero embedded credentials, and non-blocked IP literal.
fn validate_remote_image_url(
    url: &Url,
    allow_loopback_for_tests: bool,
) -> Result<(), &'static str> {
    if !matches!(url.scheme(), "http" | "https") {
        return Err("unsupported_scheme");
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("embedded_credentials_rejected");
    }
    match url.host() {
        Some(Host::Ipv4(v4)) => {
            if !is_ip_allowed(IpAddr::V4(v4), allow_loopback_for_tests) {
                return Err("blocked_ip");
            }
        }
        Some(Host::Ipv6(v6)) => {
            if !is_ip_allowed(IpAddr::V6(v6), allow_loopback_for_tests) {
                return Err("blocked_ip");
            }
        }
        Some(Host::Domain(domain)) => {
            if domain.is_empty() {
                return Err("empty_host");
            }
            if !allow_loopback_for_tests {
                let lower = domain.trim_end_matches('.').to_ascii_lowercase();
                if lower == "localhost" || lower.ends_with(".localhost") {
                    return Err("blocked_localhost");
                }
            }
        }
        None => return Err("missing_host"),
    }
    Ok(())
}

/// Custom `reqwest::dns::Resolve` canonicalizing every resolved IP and rejecting any blocked IP
/// before a TCP socket is opened.
#[derive(Debug, Clone)]
struct SsrfSafeResolver {
    allow_loopback_for_tests: bool,
}

impl Resolve for SsrfSafeResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let host = name.as_str().to_owned();
        let allow_loopback = self.allow_loopback_for_tests;
        Box::pin(async move {
            let resolved = tokio::net::lookup_host((host.as_str(), 0)).await.map_err(
                |_| -> Box<dyn std::error::Error + Send + Sync> {
                    Box::new(std::io::Error::new(
                        std::io::ErrorKind::AddrNotAvailable,
                        "dns_resolution_failed",
                    ))
                },
            )?;

            let mut safe_addrs: Vec<SocketAddr> = Vec::new();
            for addr in resolved {
                let canonical = addr.ip().to_canonical();
                if !is_ip_allowed(canonical, allow_loopback) {
                    tracing::debug!(
                        target: "mail_core::remote_images",
                        "remote_image_dns_blocked_ip"
                    );
                    return Err(Box::new(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        "ssrf_blocked_ip",
                    ))
                        as Box<dyn std::error::Error + Send + Sync>);
                }
                safe_addrs.push(SocketAddr::new(canonical, addr.port()));
            }

            if safe_addrs.is_empty() {
                return Err(Box::new(std::io::Error::new(
                    std::io::ErrorKind::AddrNotAvailable,
                    "dns_no_addresses",
                ))
                    as Box<dyn std::error::Error + Send + Sync>);
            }

            let addrs: Addrs = Box::new(safe_addrs.into_iter());
            Ok(addrs)
        })
    }
}

/// SSRF- and pixel-bomb-hardened fetcher for opt-in remote images.
#[derive(Clone)]
pub struct RemoteImageFetcher {
    client: reqwest::Client,
    allow_loopback_for_tests: bool,
    max_image_bytes: usize,
    max_total_bytes: usize,
    max_urls: usize,
    timeout: Duration,
}

impl RemoteImageFetcher {
    /// Creates the production fetcher enforcing full SSRF IP blocking and all Story 3.3 limits.
    pub fn new() -> Result<Self, CoreError> {
        Self::build(false, MAX_REMOTE_IMAGE_BYTES, MAX_REMOTE_IMAGES_TOTAL_BYTES)
    }

    #[cfg(test)]
    pub(crate) fn new_for_loopback_tests(
        max_image_bytes: usize,
        max_total_bytes: usize,
    ) -> Result<Self, CoreError> {
        Self::build(true, max_image_bytes, max_total_bytes)
    }

    fn build(
        allow_loopback_for_tests: bool,
        max_image_bytes: usize,
        max_total_bytes: usize,
    ) -> Result<Self, CoreError> {
        let tls_config = build_tls_client_config()?;
        let resolver = Arc::new(SsrfSafeResolver {
            allow_loopback_for_tests,
        });

        let redirect_policy = redirect::Policy::custom(move |attempt| {
            if attempt.previous().len() > MAX_REDIRECT_HOPS {
                return attempt.error("too_many_redirects");
            }
            if let Err(reason) = validate_remote_image_url(attempt.url(), allow_loopback_for_tests)
            {
                return attempt.error(reason);
            }
            attempt.follow()
        });

        let client = reqwest::Client::builder()
            .tls_backend_preconfigured((*tls_config).clone())
            .dns_resolver(resolver)
            .redirect(redirect_policy)
            .referer(false)
            .no_proxy()
            .timeout(REMOTE_IMAGE_TIMEOUT)
            .connect_timeout(REMOTE_IMAGE_TIMEOUT)
            .build()
            .map_err(|_| CoreError::Runtime {
                op: "build_remote_image_fetcher",
                reason: "http_client_init_failed",
            })?;

        Ok(Self {
            client,
            allow_loopback_for_tests,
            max_image_bytes,
            max_total_bytes,
            max_urls: MAX_REMOTE_IMAGE_URLS,
            timeout: REMOTE_IMAGE_TIMEOUT,
        })
    }

    /// Fetches up to 50 unique remote image URLs concurrently (`<= 6` in flight) and returns
    /// validated raster image bytes keyed by exact pre-redirect URL.
    ///
    /// Blocked, failed, oversized, non-raster, or pixel-bomb URLs are omitted cleanly without
    /// failing the remaining valid images in the same message.
    pub async fn fetch_many(&self, urls: Vec<String>) -> HashMap<String, Vec<u8>> {
        let mut seen = HashSet::new();
        let mut deduped = Vec::new();
        for url in urls {
            if deduped.len() >= self.max_urls {
                break;
            }
            if seen.insert(url.clone()) {
                deduped.push(url);
            }
        }

        if deduped.is_empty() {
            return HashMap::new();
        }

        let semaphore = Arc::new(Semaphore::new(MAX_CONCURRENT_REMOTE_FETCHES));
        let total_bytes = Arc::new(AtomicUsize::new(0));
        let mut handles = Vec::with_capacity(deduped.len());

        for original_url in deduped {
            let fetcher = self.clone();
            let sem = Arc::clone(&semaphore);
            let budget = Arc::clone(&total_bytes);
            handles.push(tokio::spawn(async move {
                let Ok(_permit) = sem.acquire_owned().await else {
                    return None;
                };
                let bytes = fetcher.fetch_single(&original_url, &budget).await?;
                Some((original_url, bytes))
            }));
        }

        let mut out = HashMap::new();
        for handle in handles {
            if let Ok(Some((url, bytes))) = handle.await {
                out.insert(url, bytes);
            }
        }
        out
    }

    async fn fetch_single(&self, raw_url: &str, total_bytes: &AtomicUsize) -> Option<Vec<u8>> {
        let parsed = Url::parse(raw_url.trim()).ok()?;
        if let Err(reason) = validate_remote_image_url(&parsed, self.allow_loopback_for_tests) {
            tracing::debug!(
                target: "mail_core::remote_images",
                reason,
                "remote_image_url_rejected"
            );
            return None;
        }

        let fut = async {
            let mut resp = self.client.get(parsed).send().await.ok()?;
            if !resp.status().is_success() {
                tracing::debug!(
                    target: "mail_core::remote_images",
                    status = resp.status().as_u16(),
                    "remote_image_http_non_success"
                );
                return None;
            }

            if let Some(content_len) = resp.content_length()
                && content_len > self.max_image_bytes as u64
            {
                tracing::debug!(
                    target: "mail_core::remote_images",
                    "remote_image_content_length_exceeded"
                );
                return None;
            }

            let mut buf = Vec::new();
            while let Some(chunk) = resp.chunk().await.ok()? {
                if buf.len().saturating_add(chunk.len()) > self.max_image_bytes {
                    tracing::debug!(
                        target: "mail_core::remote_images",
                        "remote_image_per_image_cap_exceeded"
                    );
                    return None;
                }
                if !try_reserve_budget(total_bytes, chunk.len(), self.max_total_bytes) {
                    tracing::debug!(
                        target: "mail_core::remote_images",
                        "remote_image_message_total_cap_exceeded"
                    );
                    return None;
                }
                buf.extend_from_slice(&chunk);
            }

            if !validate_raster_image_bytes(&buf) {
                tracing::debug!(
                    target: "mail_core::remote_images",
                    "remote_image_validation_rejected"
                );
                return None;
            }

            Some(buf)
        };

        tokio::time::timeout(self.timeout, fut).await.ok().flatten()
    }
}

fn try_reserve_budget(counter: &AtomicUsize, delta: usize, max_total: usize) -> bool {
    let mut current = counter.load(Ordering::SeqCst);
    loop {
        let Some(next) = current.checked_add(delta).filter(|&n| n <= max_total) else {
            return false;
        };
        match counter.compare_exchange_weak(current, next, Ordering::SeqCst, Ordering::SeqCst) {
            Ok(_) => return true,
            Err(observed) => current = observed,
        }
    }
}

fn has_safe_raster_dimensions(bytes: &[u8]) -> bool {
    let Ok(reader) = ImageReader::new(Cursor::new(bytes)).with_guessed_format() else {
        return false;
    };
    let Ok((width, height)) = reader.into_dimensions() else {
        return false;
    };
    if width == 0
        || height == 0
        || width > MAX_IMAGE_DIMENSION_PX
        || height > MAX_IMAGE_DIMENSION_PX
    {
        return false;
    }
    let pixels = u64::from(width).saturating_mul(u64::from(height));
    pixels <= MAX_IMAGE_PIXELS
}

/// Validates raster magic bytes (`PNG`/`JPEG`/`GIF`/`WebP` only, rejecting `svg+xml` and `BMP`)
/// and checks decoded image dimensions (`<= 8192×8192 px`, `<= 16,777,216` px) BEFORE full RGBA decode.
pub fn validate_raster_image_bytes(bytes: &[u8]) -> bool {
    let is_remote_raster = matches!(
        mail_render::sanitize::raster_image_mime(bytes),
        Some("image/png" | "image/jpeg" | "image/gif" | "image/webp")
    );
    is_remote_raster && has_safe_raster_dimensions(bytes)
}

/// Validates local inline `cid:` raster magic bytes (`PNG`/`JPEG`/`GIF`/`WebP`/`BMP`, rejecting
/// `svg+xml`) and checks decoded image dimensions (`<= 8192×8192 px`, `<= 16,777,216` px) BEFORE
/// full RGBA decode.
pub(crate) fn validate_cid_raster_image_bytes(bytes: &[u8]) -> Option<&'static str> {
    let mime = mail_render::sanitize::raster_image_mime(bytes)?;
    has_safe_raster_dimensions(bytes).then_some(mime)
}

#[cfg(test)]
mod tests {
    use std::net::{Ipv4Addr, Ipv6Addr};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;

    fn minimal_1x1_png() -> Vec<u8> {
        let img = image::RgbaImage::from_pixel(1, 1, image::Rgba([0, 128, 255, 255]));
        let mut buf = Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(img)
            .write_to(&mut buf, image::ImageFormat::Png)
            .expect("encode 1x1 png");
        buf.into_inner()
    }

    /// Crafts a structurally valid PNG (signature + IHDR + minimal IDAT + IEND) claiming arbitrary
    /// width × height so `image::ImageReader::into_dimensions()` reads the header dimensions
    /// without allocating a giant pixel buffer.
    fn crafted_png_header(width: u32, height: u32) -> Vec<u8> {
        let mut out = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
        // IHDR chunk (length = 13)
        let mut ihdr = Vec::with_capacity(17);
        ihdr.extend_from_slice(b"IHDR");
        ihdr.extend_from_slice(&width.to_be_bytes());
        ihdr.extend_from_slice(&height.to_be_bytes());
        ihdr.push(8); // bit depth
        ihdr.push(6); // RGBA
        ihdr.push(0); // compression
        ihdr.push(0); // filter
        ihdr.push(0); // interlace
        push_png_chunk(&mut out, &ihdr);
        // Empty IDAT + IEND chunks so `png` reader finishes header parsing cleanly.
        push_png_chunk(&mut out, b"IDAT");
        push_png_chunk(&mut out, b"IEND");
        out
    }

    fn push_png_chunk(out: &mut Vec<u8>, type_and_data: &[u8]) {
        let data_len = (type_and_data.len() - 4) as u32;
        out.extend_from_slice(&data_len.to_be_bytes());
        out.extend_from_slice(type_and_data);
        out.extend_from_slice(&crc32_ieee(type_and_data).to_be_bytes());
    }

    fn crc32_ieee(data: &[u8]) -> u32 {
        let mut crc: u32 = 0xFFFF_FFFF;
        for &b in data {
            crc ^= u32::from(b);
            for _ in 0..8 {
                if (crc & 1) != 0 {
                    crc = (crc >> 1) ^ 0xEDB8_8320;
                } else {
                    crc >>= 1;
                }
            }
        }
        !crc
    }

    #[test]
    fn is_blocked_ip_rejects_all_ssrf_ranges_and_allows_public_ips() {
        let blocked: Vec<IpAddr> = vec![
            IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)),
            IpAddr::V6(Ipv6Addr::LOCALHOST),
            IpAddr::V6("::ffff:127.0.0.1".parse().unwrap()),
            IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)),
            IpAddr::V4(Ipv4Addr::new(172, 16, 0, 1)),
            IpAddr::V4(Ipv4Addr::new(192, 168, 1, 1)),
            IpAddr::V4(Ipv4Addr::new(100, 64, 0, 1)),
            IpAddr::V4(Ipv4Addr::new(169, 254, 169, 254)),
            IpAddr::V6("fc00::1".parse().unwrap()),
            IpAddr::V6("fe80::1".parse().unwrap()),
            IpAddr::V4(Ipv4Addr::new(0, 0, 0, 0)),
            IpAddr::V4(Ipv4Addr::new(0, 1, 2, 3)),
            IpAddr::V6(Ipv6Addr::UNSPECIFIED),
            IpAddr::V4(Ipv4Addr::new(224, 0, 0, 1)),
            IpAddr::V4(Ipv4Addr::new(255, 255, 255, 255)),
        ];
        for ip in blocked {
            assert!(is_blocked_ip(ip), "expected SSRF IP {ip} to be blocked");
        }

        let allowed: Vec<IpAddr> = vec![
            IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34)),
            IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1)),
            IpAddr::V6("2606:2800:220:1:248:1893:25c8:1946".parse().unwrap()),
        ];
        for ip in allowed {
            assert!(!is_blocked_ip(ip), "expected public IP {ip} to be allowed");
        }
    }

    #[test]
    fn validate_raster_image_rejects_svg_and_pixel_bombs_before_decode() {
        let valid_png = minimal_1x1_png();
        assert!(validate_raster_image_bytes(&valid_png));

        let svg =
            b"<svg xmlns=\"http://www.w3.org/2000/svg\"><rect width=\"10\" height=\"10\"/></svg>";
        assert!(!validate_raster_image_bytes(svg));

        // 9000x9000 exceeds MAX_IMAGE_DIMENSION_PX (8192) and MAX_IMAGE_PIXELS (16,777,216).
        let huge_dim = crafted_png_header(9000, 9000);
        assert!(!validate_raster_image_bytes(&huge_dim));

        // 5000x5000 = 25,000,000 pixels > 16,777,216 even though each side <= 8192.
        let huge_pixels = crafted_png_header(5000, 5000);
        assert!(!validate_raster_image_bytes(&huge_pixels));

        // 4096x4096 = 16,777,216 pixels (exact cap boundary -> allowed).
        let exact_cap = crafted_png_header(4096, 4096);
        assert!(validate_raster_image_bytes(&exact_cap));

        // Local cid: validator shares dimension caps and also accepts BMP, while remote validator
        // remains strictly PNG/JPEG/GIF/WebP.
        let mut bmp_buf = Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
            1,
            1,
            image::Rgba([10, 20, 30, 255]),
        ))
        .write_to(&mut bmp_buf, image::ImageFormat::Bmp)
        .expect("encode 1x1 bmp");
        let valid_bmp = bmp_buf.into_inner();
        assert!(!validate_raster_image_bytes(&valid_bmp));
        assert_eq!(
            validate_cid_raster_image_bytes(&valid_bmp),
            Some("image/bmp")
        );
        assert_eq!(
            validate_cid_raster_image_bytes(&valid_png),
            Some("image/png")
        );
        assert_eq!(validate_cid_raster_image_bytes(svg), None);
        assert_eq!(validate_cid_raster_image_bytes(&huge_dim), None);
        assert_eq!(validate_cid_raster_image_bytes(&huge_pixels), None);
    }

    #[tokio::test]
    async fn production_fetcher_blocks_loopback_without_connecting() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_srv = Arc::clone(&hits);

        let srv = tokio::spawn(async move {
            if let Ok((mut sock, _)) = listener.accept().await {
                hits_srv.fetch_add(1, Ordering::SeqCst);
                let _ = sock.shutdown().await;
            }
        });

        let fetcher = RemoteImageFetcher::new().expect("prod fetcher");
        let res = fetcher
            .fetch_many(vec![
                format!("http://127.0.0.1:{}/a.png", addr.port()),
                format!("http://localhost:{}/b.png", addr.port()),
                format!("http://[::ffff:127.0.0.1]:{}/c.png", addr.port()),
            ])
            .await;

        assert!(
            res.is_empty(),
            "production fetcher must block loopback URLs"
        );
        assert_eq!(
            hits.load(Ordering::SeqCst),
            0,
            "production fetcher must never open a TCP connection to loopback"
        );
        srv.abort();
    }

    #[tokio::test]
    async fn loopback_integration_redirects_pre_redirect_keying_headers_caps_svg_and_bomb() {
        let png = Arc::new(minimal_1x1_png());
        let bomb = Arc::new(crafted_png_header(9000, 9000));
        let saw_forbidden_header = Arc::new(AtomicUsize::new(0));

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().expect("addr").port();

        let png_srv = Arc::clone(&png);
        let bomb_srv = Arc::clone(&bomb);
        let hdr_srv = Arc::clone(&saw_forbidden_header);

        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let png_c = Arc::clone(&png_srv);
                let bomb_c = Arc::clone(&bomb_srv);
                let hdr_c = Arc::clone(&hdr_srv);
                tokio::spawn(async move {
                    let mut req_buf = [0u8; 4096];
                    let n = sock.read(&mut req_buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&req_buf[..n]);
                    let lower = req.to_ascii_lowercase();
                    if lower.contains("\nreferer:") || lower.contains("\nauthorization:") {
                        hdr_c.fetch_add(1, Ordering::SeqCst);
                    }
                    let path = req
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("/");
                    let path_only = path.split('?').next().unwrap_or(path);

                    let response: Vec<u8> = match path_only {
                        "/ok.png" => build_http_response("200 OK", "image/png", &png_c),
                        "/padded-12k.png" => {
                            let mut padded = png_c.as_ref().clone();
                            padded.resize(12 * 1024, 0u8);
                            build_http_response("200 OK", "image/png", &padded)
                        }
                        "/stream-too-big" => {
                            // Response omitting `Content-Length` to exercise streaming chunk cap.
                            let mut big = png_c.as_ref().clone();
                            big.resize(24 * 1024, 0u8);
                            build_http_response_no_content_length("200 OK", "image/png", &big)
                        }
                        "/redir-1" => {
                            build_http_redirect(&format!("http://127.0.0.1:{port}/ok.png"))
                        }
                        "/loop-0" => {
                            build_http_redirect(&format!("http://127.0.0.1:{port}/loop-1"))
                        }
                        "/loop-1" => {
                            build_http_redirect(&format!("http://127.0.0.1:{port}/loop-2"))
                        }
                        "/loop-2" => {
                            build_http_redirect(&format!("http://127.0.0.1:{port}/loop-3"))
                        }
                        "/loop-3" => {
                            build_http_redirect(&format!("http://127.0.0.1:{port}/loop-4"))
                        }
                        "/loop-4" => {
                            build_http_redirect(&format!("http://127.0.0.1:{port}/loop-5"))
                        }
                        "/loop-5" => {
                            build_http_redirect(&format!("http://127.0.0.1:{port}/ok.png"))
                        }
                        "/redir-file" => build_http_redirect("file:///C:/Windows/win.ini"),
                        "/redir-cred" => build_http_redirect(&format!(
                            "http://user:pass@127.0.0.1:{port}/ok.png"
                        )),
                        "/redir-private" => build_http_redirect("http://10.0.0.1/secret.png"),
                        "/svg" => build_http_response(
                            "200 OK",
                            "image/svg+xml",
                            b"<svg xmlns='http://www.w3.org/2000/svg'></svg>",
                        ),
                        "/bomb" => build_http_response("200 OK", "image/png", &bomb_c),
                        "/too-big" => {
                            let mut big = png_c.as_ref().clone();
                            big.resize(64 * 1024, 0u8);
                            build_http_response("200 OK", "image/png", &big)
                        }
                        _ => build_http_response("404 Not Found", "text/plain", b"not found"),
                    };
                    let _ = sock.write_all(&response).await;
                    let _ = sock.shutdown().await;
                });
            }
        });

        // Use a 16 KB per-image cap and 32 KB total cap to test streaming abort deterministically.
        let fetcher = RemoteImageFetcher::new_for_loopback_tests(16 * 1024, 32 * 1024)
            .expect("loopback fetcher");

        let pre_redir_url = format!("http://127.0.0.1:{port}/redir-1");
        let exact_five_hops = format!("http://127.0.0.1:{port}/loop-1");
        let six_hops = format!("http://127.0.0.1:{port}/loop-0");
        let direct_url = format!("http://127.0.0.1:{port}/ok.png");
        let bad_scheme = format!("http://127.0.0.1:{port}/redir-file");
        let bad_cred = format!("http://127.0.0.1:{port}/redir-cred");
        let bad_private = format!("http://127.0.0.1:{port}/redir-private");
        let svg_url = format!("http://127.0.0.1:{port}/svg");
        let bomb_url = format!("http://127.0.0.1:{port}/bomb");
        let too_big_url = format!("http://127.0.0.1:{port}/too-big");
        let stream_too_big_url = format!("http://127.0.0.1:{port}/stream-too-big");

        let results = fetcher
            .fetch_many(vec![
                pre_redir_url.clone(),
                exact_five_hops.clone(),
                six_hops.clone(),
                direct_url.clone(),
                bad_scheme.clone(),
                bad_cred.clone(),
                bad_private.clone(),
                svg_url.clone(),
                bomb_url.clone(),
                too_big_url.clone(),
                stream_too_big_url.clone(),
            ])
            .await;

        assert_eq!(results.get(&pre_redir_url), Some(png.as_ref()));
        assert_eq!(
            results.get(&exact_five_hops),
            Some(png.as_ref()),
            "exact 5 redirect hops must succeed and key by pre-redirect URL"
        );
        assert!(
            !results.contains_key(&six_hops),
            "6th redirect hop must be rejected"
        );
        assert_eq!(results.get(&direct_url), Some(png.as_ref()));
        assert!(
            !results.contains_key(&bad_scheme),
            "file:// redirect must be rejected"
        );
        assert!(
            !results.contains_key(&bad_cred),
            "credential redirect must be rejected"
        );
        assert!(
            !results.contains_key(&bad_private),
            "private IP redirect must be rejected"
        );
        assert!(!results.contains_key(&svg_url), "SVG must be rejected");
        assert!(
            !results.contains_key(&bomb_url),
            "9000x9000 pixel bomb must be rejected"
        );
        assert!(
            !results.contains_key(&too_big_url),
            "oversized Content-Length image must be aborted"
        );
        assert!(
            !results.contains_key(&stream_too_big_url),
            "oversized streamed image without Content-Length must be aborted"
        );
        assert_eq!(
            saw_forbidden_header.load(Ordering::SeqCst),
            0,
            "zero Referer or Authorization headers may be sent"
        );

        // Verify cumulative `max_total_bytes` budget cap across multiple valid images
        // (three 12 KB images = 36 KB > 28 KB total budget -> at most 2 fit).
        let budget_fetcher = RemoteImageFetcher::new_for_loopback_tests(16 * 1024, 28 * 1024)
            .expect("budget fetcher");
        let budget_res = budget_fetcher
            .fetch_many(vec![
                format!("http://127.0.0.1:{port}/padded-12k.png?a=1"),
                format!("http://127.0.0.1:{port}/padded-12k.png?a=2"),
                format!("http://127.0.0.1:{port}/padded-12k.png?a=3"),
            ])
            .await;
        assert!(
            !budget_res.is_empty() && budget_res.len() <= 2,
            "expected cumulative budget cap to accept 1..=2 of three 12 KB images, got {}",
            budget_res.len()
        );
        let total_returned: usize = budget_res.values().map(Vec::len).sum();
        assert!(total_returned <= 28 * 1024);

        // Verify 50-URL message cap ignores URLs beyond 50.
        let many_urls: Vec<String> = (0..55)
            .map(|i| format!("http://127.0.0.1:{port}/ok.png?n={i}"))
            .collect();
        let capped = RemoteImageFetcher::new_for_loopback_tests(16 * 1024, 1024 * 1024)
            .expect("fetcher")
            .fetch_many(many_urls)
            .await;
        assert_eq!(capped.len(), MAX_REMOTE_IMAGE_URLS);

        srv.abort();
    }

    #[tokio::test]
    async fn ssrf_safe_resolver_blocks_localhost_in_prod_and_allows_in_test_mode() {
        use std::str::FromStr;

        let blocked_resolver = SsrfSafeResolver {
            allow_loopback_for_tests: false,
        };
        let err = blocked_resolver
            .resolve(Name::from_str("localhost").expect("valid host"))
            .await
            .err()
            .expect("production resolver must reject localhost");
        let io_err = err
            .downcast_ref::<std::io::Error>()
            .expect("resolver error should be io::Error");
        assert_eq!(io_err.kind(), std::io::ErrorKind::PermissionDenied);
        assert!(io_err.to_string().contains("ssrf_blocked_ip"));

        let test_resolver = SsrfSafeResolver {
            allow_loopback_for_tests: true,
        };
        let addrs: Vec<SocketAddr> = test_resolver
            .resolve(Name::from_str("localhost").expect("valid host"))
            .await
            .expect("test resolver must allow localhost")
            .collect();
        assert!(!addrs.is_empty());
        assert!(addrs.iter().all(|a| a.ip().is_loopback()));
    }

    fn build_http_response(status: &str, content_type: &str, body: &[u8]) -> Vec<u8> {
        let mut resp = format!(
            "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        )
        .into_bytes();
        resp.extend_from_slice(body);
        resp
    }

    fn build_http_response_no_content_length(
        status: &str,
        content_type: &str,
        body: &[u8],
    ) -> Vec<u8> {
        let mut resp = format!(
            "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nConnection: close\r\n\r\n"
        )
        .into_bytes();
        resp.extend_from_slice(body);
        resp
    }

    fn build_http_redirect(location: &str) -> Vec<u8> {
        format!(
            "HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        )
        .into_bytes()
    }
}
