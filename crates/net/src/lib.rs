//! HTTP/HTTPS + `file://` fetcher, URL resolution, form encoding, and image decoding.

use std::fmt;
use std::fs;
use std::io::Read;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use url::Url;

const DEFAULT_USER_AGENT: &str =
    "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) pbrowser/0.1";
const DEFAULT_TIMEOUT_SECS: u64 = 15;
const DEFAULT_MAX_REDIRECTS: u32 = 10;
const MAX_BODY_BYTES: usize = 32 * 1024 * 1024; // 32 MiB safety cap

/// Network, URL, or image decoding error.
#[derive(Debug)]
pub enum NetError {
    InvalidUrl(String),
    UnsupportedScheme(String),
    Http(String),
    Io(String),
    ImageDecode(String),
}

impl fmt::Display for NetError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidUrl(e) => write!(f, "invalid URL: {e}"),
            Self::UnsupportedScheme(s) => write!(f, "unsupported URL scheme: {s}"),
            Self::Http(e) => write!(f, "HTTP error: {e}"),
            Self::Io(e) => write!(f, "I/O error: {e}"),
            Self::ImageDecode(e) => write!(f, "image decode error: {e}"),
        }
    }
}

impl std::error::Error for NetError {}

/// Fetched HTTP or `file://` response.
#[derive(Clone, Debug)]
pub struct HttpResponse {
    pub final_url: String,
    pub status: u16,
    pub content_type: String,
    pub body: Vec<u8>,
}

/// Full HTTP response including status reason phrase and response headers (used by XHR / Fetch).
#[derive(Clone, Debug)]
pub struct HttpFullResponse {
    pub final_url: String,
    pub status: u16,
    pub status_text: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl HttpResponse {
    /// Decodes the response body as UTF-8 (lossy for non-UTF-8 legacy pages).
    pub fn body_text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

/// Decoded RGBA8 image.
#[derive(Clone, Debug)]
pub struct DecodedImage {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
    /// Original SVG markup when the image was an SVG, so backgrounds can re-rasterize it at tile size.
    pub svg_source: Option<String>,
}

/// Stored HTTP cookie entry for `NetClient`'s in-memory session cookie jar.
#[derive(Clone, Debug, PartialEq, Eq)]
struct CookieEntry {
    domain: String,
    host_only: bool,
    path: String,
    name: String,
    value: String,
}

impl CookieEntry {
    fn matches(&self, url: &Url) -> bool {
        let Some(host) = url.host_str() else {
            return false;
        };
        let host_low = host.to_ascii_lowercase();
        let domain_ok = if self.host_only {
            host_low == self.domain
        } else {
            host_low == self.domain
                || (host_low.len() > self.domain.len()
                    && host_low.ends_with(&self.domain)
                    && host_low.as_bytes()[host_low.len() - self.domain.len() - 1] == b'.')
        };
        if !domain_ok {
            return false;
        }
        let req_path = url.path();
        if req_path == self.path || self.path == "/" {
            return true;
        }
        if let Some(rest) = req_path.strip_prefix(&self.path) {
            self.path.ends_with('/') || rest.starts_with('/')
        } else {
            false
        }
    }
}

/// Blocking HTTP/HTTPS + `file://` client with a shared in-memory session cookie jar.
#[derive(Clone)]
pub struct NetClient {
    agent: ureq::Agent,
    cookies: Arc<Mutex<Vec<CookieEntry>>>,
}

impl Default for NetClient {
    fn default() -> Self {
        Self::new()
    }
}

impl NetClient {
    pub fn new() -> Self {
        let agent = ureq::AgentBuilder::new()
            .timeout(Duration::from_secs(DEFAULT_TIMEOUT_SECS))
            .redirects(DEFAULT_MAX_REDIRECTS)
            .user_agent(DEFAULT_USER_AGENT)
            .build();
        Self {
            agent,
            cookies: Arc::new(Mutex::new(Vec::new())),
        }
    }

    /// Returns all session cookies matching `url_str` as `(name, value)` pairs (for `document.cookie`).
    pub fn cookies_for_url(&self, url_str: &str) -> Vec<(String, String)> {
        let Ok(parsed) = Url::parse(url_str) else {
            return Vec::new();
        };
        let Ok(jar) = self.cookies.lock() else {
            return Vec::new();
        };
        jar.iter()
            .filter(|c| c.matches(&parsed))
            .map(|c| (c.name.clone(), c.value.clone()))
            .collect()
    }

    /// Stores a cookie set via JS `document.cookie = "..."` for `url_str`.
    pub fn set_cookie_from_js(&self, url_str: &str, raw_cookie: &str) {
        if let Ok(parsed) = Url::parse(url_str) {
            self.store_set_cookie(&parsed, raw_cookie);
        }
    }

    fn cookie_header_for(&self, url: &Url) -> Option<String> {
        let Ok(jar) = self.cookies.lock() else {
            return None;
        };
        let pairs: Vec<String> = jar
            .iter()
            .filter(|c| c.matches(url))
            .map(|c| format!("{}={}", c.name, c.value))
            .collect();
        if pairs.is_empty() {
            None
        } else {
            Some(pairs.join("; "))
        }
    }

    fn store_set_cookie(&self, url: &Url, header_val: &str) {
        let Some(host) = url.host_str() else {
            return;
        };
        let mut parts = header_val.split(';');
        let Some(first) = parts.next() else {
            return;
        };
        let Some((raw_name, raw_val)) = first.trim().split_once('=') else {
            return;
        };
        let name = raw_name.trim().to_string();
        if name.is_empty() {
            return;
        }
        let value = raw_val.trim().to_string();
        let mut domain = host.to_ascii_lowercase();
        let mut host_only = true;
        let mut path = default_cookie_path(url.path());
        let mut expired = false;

        for attr in parts {
            let attr = attr.trim();
            if let Some((ak, av)) = attr.split_once('=') {
                let ak = ak.trim();
                let av = av.trim();
                if ak.eq_ignore_ascii_case("domain") && !av.is_empty() {
                    let d = av.trim_start_matches('.').to_ascii_lowercase();
                    if !d.is_empty()
                        && (domain == d
                            || (domain.len() > d.len()
                                && domain.ends_with(&d)
                                && domain.as_bytes()[domain.len() - d.len() - 1] == b'.'))
                    {
                        domain = d;
                        host_only = false;
                    }
                } else if ak.eq_ignore_ascii_case("path") && av.starts_with('/') {
                    path = av.to_string();
                } else if ak.eq_ignore_ascii_case("max-age")
                    && let Ok(secs) = av.parse::<i64>()
                    && secs <= 0
                {
                    expired = true;
                }
            }
        }

        if let Ok(mut jar) = self.cookies.lock() {
            jar.retain(|c| !(c.domain == domain && c.path == path && c.name == name));
            if !expired {
                jar.push(CookieEntry {
                    domain,
                    host_only,
                    path,
                    name,
                    value,
                });
            }
        }
    }

    /// Fetches a URL via `GET` (`http://`, `https://`, or `file://`).
    pub fn get(&self, url_str: &str) -> Result<HttpResponse, NetError> {
        let parsed = parse_or_file_url(url_str)?;
        match parsed.scheme() {
            "http" | "https" => self.http_get(&parsed),
            "file" => read_file_url(&parsed),
            other => Err(NetError::UnsupportedScheme(other.to_string())),
        }
    }

    /// Submits an `application/x-www-form-urlencoded` `POST` request.
    pub fn post_form(
        &self,
        url_str: &str,
        fields: &[(String, String)],
    ) -> Result<HttpResponse, NetError> {
        let parsed = parse_or_file_url(url_str)?;
        match parsed.scheme() {
            "http" | "https" => {
                let encoded = encode_form_urlencoded(fields);
                let mut req = self
                    .agent
                    .post(parsed.as_str())
                    .set("Content-Type", "application/x-www-form-urlencoded")
                    .set(
                        "Accept",
                        "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
                    )
                    .set("Accept-Language", "en-US,en;q=0.9");
                if let Some(cookie_hdr) = self.cookie_header_for(&parsed) {
                    req = req.set("Cookie", &cookie_hdr);
                }
                let resp = req.send_string(&encoded);
                self.read_ureq_response(resp)
            }
            other => Err(NetError::UnsupportedScheme(other.to_string())),
        }
    }

    /// Sends an arbitrary HTTP request (`GET`, `POST`, `PUT`, `DELETE`, etc.) using the
    /// shared session cookie jar and returns status, status text, headers, and body.
    pub fn send_request(
        &self,
        method: &str,
        url_str: &str,
        headers: &[(String, String)],
        body: Option<&[u8]>,
    ) -> Result<HttpFullResponse, NetError> {
        let parsed = parse_or_file_url(url_str)?;
        match parsed.scheme() {
            "http" | "https" => {
                let verb = if method.trim().is_empty() {
                    "GET".to_string()
                } else {
                    method.trim().to_ascii_uppercase()
                };
                let mut req = self.agent.request(&verb, parsed.as_str());
                let mut has_cookie = false;
                for (k, v) in headers {
                    if k.eq_ignore_ascii_case("cookie") {
                        has_cookie = true;
                    }
                    if !k.trim().is_empty() {
                        req = req.set(k.trim(), v);
                    }
                }
                if !has_cookie
                    && let Some(cookie_hdr) = self.cookie_header_for(&parsed)
                {
                    req = req.set("Cookie", &cookie_hdr);
                }
                let result = if let Some(bytes) = body {
                    req.send_bytes(bytes)
                } else {
                    req.call()
                };
                self.read_ureq_full_response(result)
            }
            "file" => {
                let resp = read_file_url(&parsed)?;
                Ok(HttpFullResponse {
                    final_url: resp.final_url,
                    status: resp.status,
                    status_text: "OK".to_string(),
                    headers: vec![("content-type".to_string(), resp.content_type)],
                    body: resp.body,
                })
            }
            other => Err(NetError::UnsupportedScheme(other.to_string())),
        }
    }

    fn read_ureq_full_response(
        &self,
        result: Result<ureq::Response, ureq::Error>,
    ) -> Result<HttpFullResponse, NetError> {
        let response = match result {
            Ok(r) => r,
            Err(ureq::Error::Status(_code, r)) => r,
            Err(ureq::Error::Transport(t)) => return Err(NetError::Http(t.to_string())),
        };

        let status = response.status();
        let status_text = response.status_text().to_string();
        let final_url = response.get_url().to_string();
        if let Ok(parsed_final) = Url::parse(&final_url) {
            for raw_cookie in response.all("set-cookie") {
                self.store_set_cookie(&parsed_final, raw_cookie);
            }
        }

        let mut headers = Vec::new();
        for name in response.headers_names() {
            let lower = name.to_ascii_lowercase();
            if lower == "set-cookie" || lower == "set-cookie2" {
                continue;
            }
            let joined = response.all(&name).join(", ");
            headers.push((lower, joined));
        }

        let mut body = Vec::new();
        response
            .into_reader()
            .take((MAX_BODY_BYTES + 1) as u64)
            .read_to_end(&mut body)
            .map_err(|e| NetError::Io(e.to_string()))?;

        if body.len() > MAX_BODY_BYTES {
            body.truncate(MAX_BODY_BYTES);
        }

        Ok(HttpFullResponse {
            final_url,
            status,
            status_text,
            headers,
            body,
        })
    }

    /// Fetches a URL and decodes it as PNG, JPEG, GIF, or SVG into RGBA8 pixels.
    pub fn get_image(&self, url_str: &str) -> Result<DecodedImage, NetError> {
        let resp = self.get(url_str)?;
        if resp.status >= 400 {
            return Err(NetError::Http(format!("HTTP {} for {url_str}", resp.status)));
        }
        if is_svg_response(&resp.content_type, &resp.final_url, &resp.body) {
            return decode_svg_image(&resp.body);
        }
        decode_image(&resp.body)
    }

    fn http_get(&self, parsed: &Url) -> Result<HttpResponse, NetError> {
        let mut req = self
            .agent
            .get(parsed.as_str())
            .set(
                "Accept",
                "text/html,application/xhtml+xml,application/xml;q=0.9,image/webp,image/svg+xml,image/png,image/jpeg,image/gif,image/x-icon,*/*;q=0.8",
            )
            .set("Accept-Language", "en-US,en;q=0.9");
        if let Some(cookie_hdr) = self.cookie_header_for(parsed) {
            req = req.set("Cookie", &cookie_hdr);
        }
        let resp = req.call();
        self.read_ureq_response(resp)
    }

    fn read_ureq_response(
        &self,
        result: Result<ureq::Response, ureq::Error>,
    ) -> Result<HttpResponse, NetError> {
        let response = match result {
            Ok(r) => r,
            Err(ureq::Error::Status(_code, r)) => r,
            Err(ureq::Error::Transport(t)) => return Err(NetError::Http(t.to_string())),
        };

        let status = response.status();
        let final_url = response.get_url().to_string();
        if let Ok(parsed_final) = Url::parse(&final_url) {
            for raw_cookie in response.all("set-cookie") {
                self.store_set_cookie(&parsed_final, raw_cookie);
            }
        }
        let content_type = response
            .header("content-type")
            .unwrap_or("application/octet-stream")
            .to_string();

        let mut body = Vec::new();
        response
            .into_reader()
            .take((MAX_BODY_BYTES + 1) as u64)
            .read_to_end(&mut body)
            .map_err(|e| NetError::Io(e.to_string()))?;

        if body.len() > MAX_BODY_BYTES {
            body.truncate(MAX_BODY_BYTES);
        }

        Ok(HttpResponse {
            final_url,
            status,
            content_type,
            body,
        })
    }
}

fn default_cookie_path(req_path: &str) -> String {
    if !req_path.starts_with('/') {
        return "/".to_string();
    }
    match req_path.rfind('/') {
        Some(0) | None => "/".to_string(),
        Some(pos) => req_path[..pos].to_string(),
    }
}

fn parse_or_file_url(raw: &str) -> Result<Url, NetError> {
    let trimmed = raw.trim();
    if let Ok(u) = Url::parse(trimmed) {
        return Ok(u);
    }
    let path = Path::new(trimmed);
    if path.is_absolute() && path.exists() {
        return Url::from_file_path(path)
            .map_err(|()| NetError::InvalidUrl(format!("cannot convert path: {trimmed}")));
    }
    Err(NetError::InvalidUrl(trimmed.to_string()))
}

fn read_file_url(url: &Url) -> Result<HttpResponse, NetError> {
    let path = url
        .to_file_path()
        .map_err(|()| NetError::InvalidUrl(url.to_string()))?;
    let body = fs::read(&path).map_err(|e| NetError::Io(format!("{}: {e}", path.display())))?;
    let content_type = match path.extension().and_then(|e| e.to_str()) {
        Some("html" | "htm") => "text/html; charset=utf-8",
        Some("xht" | "xhtml") => "application/xhtml+xml; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("ico") => "image/x-icon",
        Some("webp") => "image/webp",
        Some("svg") => "image/svg+xml",
        Some("txt") => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
    .to_string();

    Ok(HttpResponse {
        final_url: url.to_string(),
        status: 200,
        content_type,
        body,
    })
}

/// Resolves a possibly-relative URL against `base_url`.
pub fn resolve_url(base_url: &str, relative: &str) -> Result<String, NetError> {
    let rel = relative.trim();
    if rel.is_empty() {
        return Ok(base_url.to_string());
    }
    let base = parse_or_file_url(base_url)?;
    let joined = base
        .join(rel)
        .map_err(|e| NetError::InvalidUrl(format!("{rel}: {e}")))?;
    Ok(joined.into())
}

/// Encodes `(name, value)` pairs as `application/x-www-form-urlencoded`.
pub fn encode_form_urlencoded(fields: &[(String, String)]) -> String {
    let mut ser = url::form_urlencoded::Serializer::new(String::new());
    for (k, v) in fields {
        ser.append_pair(k, v);
    }
    ser.finish()
}

/// Appends form query parameters to a URL for `GET` form submission.
pub fn append_query_params(
    base_url: &str,
    fields: &[(String, String)],
) -> Result<String, NetError> {
    let mut parsed = parse_or_file_url(base_url)?;
    {
        let mut pairs = parsed.query_pairs_mut();
        for (k, v) in fields {
            pairs.append_pair(k, v);
        }
    }
    Ok(parsed.into())
}

/// Decodes PNG, JPEG, GIF, or SVG image bytes into `DecodedImage` (RGBA8).
pub fn decode_image(bytes: &[u8]) -> Result<DecodedImage, NetError> {
    if looks_like_svg(bytes) {
        return decode_svg_image(bytes);
    }
    let dyn_img = image::load_from_memory(bytes).map_err(|e| NetError::ImageDecode(e.to_string()))?;
    let rgba = dyn_img.to_rgba8();
    let (width, height) = rgba.dimensions();
    Ok(DecodedImage {
        svg_source: None,
        width,
        height,
        rgba: rgba.into_raw(),
    })
}

/// Returns `true` if `bytes` appear to be an SVG XML document.
pub fn looks_like_svg(bytes: &[u8]) -> bool {
    let mut s = bytes;
    if let Some(rest) = s.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        s = rest;
    }
    while let Some((&b, rest)) = s.split_first() {
        if b.is_ascii_whitespace() {
            s = rest;
        } else {
            break;
        }
    }
    let prefix_len = s.len().min(512);
    let Ok(prefix) = std::str::from_utf8(&s[..prefix_len]) else {
        return false;
    };
    let lower = prefix.to_ascii_lowercase();
    lower.starts_with("<svg")
        || ((lower.starts_with("<?xml")
            || lower.starts_with("<!doctype")
            || lower.starts_with("<!--"))
            && lower.contains("<svg"))
}

fn is_svg_response(content_type: &str, url: &str, body: &[u8]) -> bool {
    if content_type.to_ascii_lowercase().contains("image/svg") {
        return true;
    }
    let url_path = url
        .split('?')
        .next()
        .unwrap_or(url)
        .split('#')
        .next()
        .unwrap_or(url);
    if url_path.to_ascii_lowercase().ends_with(".svg") {
        return true;
    }
    looks_like_svg(body)
}

fn decode_svg_image(bytes: &[u8]) -> Result<DecodedImage, NetError> {
    let text = std::str::from_utf8(bytes)
        .map_err(|e| NetError::ImageDecode(format!("invalid UTF-8 SVG: {e}")))?;
    let img = paint::svg::rasterize_svg(text, 0, 0, [0, 0, 0, 255])
        .ok_or_else(|| NetError::ImageDecode("failed to rasterize SVG".to_string()))?;
    Ok(DecodedImage {
        width: img.width,
        height: img.height,
        rgba: img.rgba,
        svg_source: Some(text.to_string()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_relative_and_protocol_relative_urls() {
        assert_eq!(
            resolve_url("https://laindex.net/github-projects/", "../style.css").unwrap(),
            "https://laindex.net/style.css"
        );
        assert_eq!(
            resolve_url("https://en.wikipedia.org/wiki/Lain", "//upload.wikimedia.org/a.png")
                .unwrap(),
            "https://upload.wikimedia.org/a.png"
        );
        assert_eq!(
            resolve_url("https://news.ycombinator.com/", "item?id=123").unwrap(),
            "https://news.ycombinator.com/item?id=123"
        );
    }

    #[test]
    fn encodes_form_fields_and_get_queries() {
        let fields = vec![
            ("q".to_string(), "serial experiments lain".to_string()),
            ("kl".to_string(), "us-en".to_string()),
        ];
        assert_eq!(
            encode_form_urlencoded(&fields),
            "q=serial+experiments+lain&kl=us-en"
        );
        assert_eq!(
            append_query_params("https://lite.duckduckgo.com/lite/", &fields).unwrap(),
            "https://lite.duckduckgo.com/lite/?q=serial+experiments+lain&kl=us-en"
        );
    }

    #[test]
    fn decodes_minimal_png() {
        // Generate a 2x2 RGBA PNG in memory using `image` and decode it back
        let mut buf = Vec::new();
        let img = image::RgbaImage::from_pixel(2, 2, image::Rgba([255, 0, 128, 255]));
        let mut cursor = std::io::Cursor::new(&mut buf);
        img.write_to(&mut cursor, image::ImageFormat::Png).unwrap();

        let decoded = decode_image(&buf).unwrap();
        assert_eq!(decoded.width, 2);
        assert_eq!(decoded.height, 2);
        assert_eq!(decoded.rgba.len(), 16);
        assert_eq!(&decoded.rgba[0..4], &[255, 0, 128, 255]);
    }

    #[test]
    fn decodes_svg_via_decode_image() {
        let svg = br##"<?xml version="1.0" encoding="UTF-8"?>
            <svg xmlns="http://www.w3.org/2000/svg" width="18" height="18" viewBox="0 0 18 18">
                <rect width="18" height="18" fill="#ff6600"/>
            </svg>"##;
        assert!(looks_like_svg(svg));
        let decoded = decode_image(svg).expect("decode svg");
        assert_eq!(decoded.width, 18);
        assert_eq!(decoded.height, 18);
        assert_eq!(decoded.rgba.len(), 18 * 18 * 4);
        assert_eq!(&decoded.rgba[0..4], &[255, 102, 0, 255]);
    }

    #[test]
    fn cookie_jar_stores_matches_and_expires_cookies() {
        let client = NetClient::new();
        client.set_cookie_from_js(
            "https://sub.example.com/app/page",
            "sid=abc123; Domain=example.com; Path=/",
        );
        client.set_cookie_from_js("https://sub.example.com/app/page", "local=1; Path=/app");

        let sub_cookies = client.cookies_for_url("https://sub.example.com/app/other");
        assert_eq!(sub_cookies.len(), 2);

        let root_cookies = client.cookies_for_url("https://example.com/");
        assert_eq!(root_cookies, vec![("sid".to_string(), "abc123".to_string())]);

        let other_origin = client.cookies_for_url("https://notexample.com/");
        assert!(other_origin.is_empty());

        client.set_cookie_from_js(
            "https://sub.example.com/app/page",
            "sid=; Domain=example.com; Path=/; Max-Age=0",
        );
        assert!(client.cookies_for_url("https://example.com/").is_empty());
    }
}
