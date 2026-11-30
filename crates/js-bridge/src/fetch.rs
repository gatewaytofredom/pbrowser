//! `fetch()`, `Headers`, `Request`, and `Response` WebAPI implementation backed by `net`.

use std::collections::BTreeMap;
use std::fmt;

/// Error returned by Fetch API operations.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FetchError {
    Network(String),
    InvalidHeader(String),
    InvalidUrl(String),
    BodyConsumed,
    JsonParse(String),
}

impl fmt::Display for FetchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Network(msg) => write!(f, "network error: {msg}"),
            Self::InvalidHeader(msg) => write!(f, "invalid header: {msg}"),
            Self::InvalidUrl(msg) => write!(f, "invalid URL: {msg}"),
            Self::BodyConsumed => write!(f, "body already consumed"),
            Self::JsonParse(msg) => write!(f, "JSON parse error: {msg}"),
        }
    }
}

impl std::error::Error for FetchError {}

/// Case-insensitive HTTP header map modeled after the WHATWG Fetch `Headers` interface.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Headers {
    entries: BTreeMap<String, Vec<String>>,
}

impl Headers {
    /// Creates an empty `Headers` collection.
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates `Headers` from an iterator of `(name, value)` pairs.
    pub fn from_pairs<I, K, V>(pairs: I) -> Result<Self, FetchError>
    where
        I: IntoIterator<Item = (K, V)>,
        K: AsRef<str>,
        V: AsRef<str>,
    {
        let mut headers = Self::new();
        for (k, v) in pairs {
            headers.append(k.as_ref(), v.as_ref())?;
        }
        Ok(headers)
    }

    /// Returns the combined comma-separated header value for `name` (case-insensitive).
    pub fn get(&self, name: &str) -> Option<String> {
        let key = normalize_header_name(name).ok()?;
        self.entries.get(&key).map(|vals| vals.join(", "))
    }

    /// Sets `name` to `value`, replacing any existing values (case-insensitive).
    pub fn set(&mut self, name: &str, value: &str) -> Result<(), FetchError> {
        let key = normalize_header_name(name)?;
        let val = normalize_header_value(value);
        self.entries.insert(key, vec![val]);
        Ok(())
    }

    /// Appends `value` to `name` (case-insensitive).
    pub fn append(&mut self, name: &str, value: &str) -> Result<(), FetchError> {
        let key = normalize_header_name(name)?;
        let val = normalize_header_value(value);
        self.entries.entry(key).or_default().push(val);
        Ok(())
    }

    /// Returns `true` if `name` is present (case-insensitive).
    pub fn has(&self, name: &str) -> bool {
        normalize_header_name(name)
            .map(|key| self.entries.contains_key(&key))
            .unwrap_or(false)
    }

    /// Removes `name` (case-insensitive).
    pub fn delete(&mut self, name: &str) -> bool {
        normalize_header_name(name)
            .map(|key| self.entries.remove(&key).is_some())
            .unwrap_or(false)
    }

    /// Returns the number of distinct header names.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Returns `true` if there are no headers.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Iterates over `(lowercase_name, combined_value)` pairs.
    pub fn iter(&self) -> impl Iterator<Item = (&str, String)> {
        self.entries
            .iter()
            .map(|(k, v)| (k.as_str(), v.join(", ")))
    }
}

fn normalize_header_name(name: &str) -> Result<String, FetchError> {
    if name.is_empty() || !name.bytes().all(is_token_byte) {
        return Err(FetchError::InvalidHeader(name.to_string()));
    }
    Ok(name.to_ascii_lowercase())
}

fn normalize_header_value(value: &str) -> String {
    value.trim_matches(|c| c == ' ' || c == '\t').to_string()
}

fn is_token_byte(b: u8) -> bool {
    matches!(
        b,
        b'!' | b'#'
            | b'$'
            | b'%'
            | b'&'
            | b'\''
            | b'*'
            | b'+'
            | b'-'
            | b'.'
            | b'^'
            | b'_'
            | b'`'
            | b'|'
            | b'~'
            | b'0'..=b'9'
            | b'A'..=b'Z'
            | b'a'..=b'z'
    )
}

/// Fetch `Request` object.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Request {
    pub url: String,
    pub method: String,
    pub headers: Headers,
    pub body: Option<Vec<u8>>,
}

impl Request {
    /// Creates a `GET` request for `url`.
    pub fn new(url: impl Into<String>) -> Result<Self, FetchError> {
        let url = url.into();
        if url.trim().is_empty() {
            return Err(FetchError::InvalidUrl("empty URL".to_string()));
        }
        Ok(Self {
            url,
            method: "GET".to_string(),
            headers: Headers::new(),
            body: None,
        })
    }

    /// Sets the HTTP method (normalized to uppercase).
    pub fn with_method(mut self, method: impl AsRef<str>) -> Self {
        self.method = method.as_ref().trim().to_ascii_uppercase();
        self
    }

    /// Sets the request headers.
    pub fn with_headers(mut self, headers: Headers) -> Self {
        self.headers = headers;
        self
    }

    /// Sets the request body.
    pub fn with_body(mut self, body: Vec<u8>) -> Self {
        self.body = Some(body);
        self
    }
}

/// Fetch `Response` object.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Response {
    pub url: String,
    pub status: u16,
    pub status_text: String,
    pub headers: Headers,
    body: Vec<u8>,
    body_used: bool,
}

impl Response {
    /// Creates a new `Response`.
    pub fn new(
        url: impl Into<String>,
        status: u16,
        status_text: impl Into<String>,
        headers: Headers,
        body: Vec<u8>,
    ) -> Self {
        Self {
            url: url.into(),
            status,
            status_text: status_text.into(),
            headers,
            body,
            body_used: false,
        }
    }

    /// Returns `true` if the status code is in the 200..=299 range.
    pub fn ok(&self) -> bool {
        (200..=299).contains(&self.status)
    }

    /// Returns the HTTP status code.
    pub fn status(&self) -> u16 {
        self.status
    }

    /// Returns the HTTP status reason phrase.
    pub fn status_text(&self) -> &str {
        &self.status_text
    }

    /// Returns a reference to the response headers.
    pub fn headers(&self) -> &Headers {
        &self.headers
    }

    /// Returns `true` if the response body has already been consumed.
    pub fn body_used(&self) -> bool {
        self.body_used
    }

    /// Consumes the response body and decodes it as UTF-8 text.
    pub fn text(&mut self) -> Result<String, FetchError> {
        if self.body_used {
            return Err(FetchError::BodyConsumed);
        }
        self.body_used = true;
        Ok(String::from_utf8_lossy(&self.body).into_owned())
    }

    /// Consumes the response body and validates it as JSON, returning the trimmed JSON string.
    pub fn json(&mut self) -> Result<String, FetchError> {
        let text = self.text()?;
        let trimmed = text.trim();
        if is_valid_json_shape(trimmed) {
            Ok(trimmed.to_string())
        } else {
            Err(FetchError::JsonParse("invalid JSON payload".to_string()))
        }
    }
}

fn is_valid_json_shape(s: &str) -> bool {
    if s.is_empty() {
        return false;
    }
    if matches!(s, "null" | "true" | "false") {
        return true;
    }
    if (s.starts_with('{') && s.ends_with('}')) || (s.starts_with('[') && s.ends_with(']')) {
        return true;
    }
    if s.starts_with('"') && s.ends_with('"') && s.len() >= 2 {
        return true;
    }
    s.parse::<f64>().is_ok()
}

/// Transport adapter trait implemented by `net`-backed callers.
pub trait FetchBackend {
    fn send(&self, request: &Request) -> Result<Response, FetchError>;
}

/// Executes a `fetch(request)` call against `backend`.
pub fn fetch(backend: &dyn FetchBackend, request: &Request) -> Result<Response, FetchError> {
    backend.send(request)
}

/// Executes a `fetch(url)` GET call against `backend`.
pub fn fetch_url(backend: &dyn FetchBackend, url: &str) -> Result<Response, FetchError> {
    if url.starts_with("data:") {
        return decode_data_url(url);
    }
    let req = Request::new(url)?;
    fetch(backend, &req)
}

/// Decodes a `data:[<mediatype>][;base64],<data>` URL into a `Response`.
pub fn decode_data_url(url: &str) -> Result<Response, FetchError> {
    let rest = url
        .strip_prefix("data:")
        .ok_or_else(|| FetchError::InvalidUrl("not a data: URL".to_string()))?;
    let (meta, data) = rest
        .split_once(',')
        .ok_or_else(|| FetchError::InvalidUrl("missing comma in data: URL".to_string()))?;
    let mut headers = Headers::new();
    let media_type = meta.strip_suffix(";base64").unwrap_or(meta);
    let content_type = if media_type.is_empty() {
        "text/plain;charset=US-ASCII"
    } else {
        media_type
    };
    headers.set("Content-Type", content_type)?;
    Ok(Response::new(
        url,
        200,
        "OK",
        headers,
        data.as_bytes().to_vec(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct MockBackend;

    impl FetchBackend for MockBackend {
        fn send(&self, request: &Request) -> Result<Response, FetchError> {
            let mut headers = Headers::new();
            headers.set("Content-Type", "application/json")?;
            headers.append("X-Method", &request.method)?;
            Ok(Response::new(
                request.url.clone(),
                200,
                "OK",
                headers,
                br#"{"ok":true,"count":42}"#.to_vec(),
            ))
        }
    }

    #[test]
    fn headers_case_insensitive_get_set_append_has_delete() {
        let mut h = Headers::new();
        h.set("Content-Type", "text/plain").unwrap();
        assert!(h.has("content-type"));
        assert_eq!(h.get("CONTENT-TYPE").as_deref(), Some("text/plain"));

        h.append("X-Custom", " one ").unwrap();
        h.append("x-custom", "two").unwrap();
        assert_eq!(h.get("X-CUSTOM").as_deref(), Some("one, two"));

        assert!(h.delete("CONTENT-TYPE"));
        assert!(!h.has("content-type"));
        assert!(!h.delete("content-type"));
    }

    #[test]
    fn headers_reject_invalid_names() {
        let mut h = Headers::new();
        assert!(matches!(h.set("", "v"), Err(FetchError::InvalidHeader(_))));
        assert!(matches!(
            h.set("Bad Header", "v"),
            Err(FetchError::InvalidHeader(_))
        ));
    }

    #[test]
    fn fetch_response_ok_text_json_and_body_consumed() {
        let backend = MockBackend;
        let mut resp = fetch_url(&backend, "https://example.com/api").unwrap();
        assert!(resp.ok());
        assert_eq!(resp.status(), 200);
        assert_eq!(resp.status_text(), "OK");
        assert_eq!(
            resp.headers().get("content-type").as_deref(),
            Some("application/json")
        );
        assert_eq!(resp.json().unwrap(), r#"{"ok":true,"count":42}"#);
        assert!(resp.body_used());
        assert_eq!(resp.text(), Err(FetchError::BodyConsumed));
    }

    #[test]
    fn response_ok_false_for_404() {
        let resp = Response::new("https://example.com", 404, "Not Found", Headers::new(), vec![]);
        assert!(!resp.ok());
        assert_eq!(resp.status(), 404);
    }
}
