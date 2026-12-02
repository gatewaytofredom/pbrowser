//! Resilient HTML tokenizer supporting raw-text elements, comments, DOCTYPE, and entities.

use crate::entities::decode_entities;
use core_arena::TagId;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Token {
    Doctype,
    StartTag {
        name: String,
        attrs: Vec<(String, String)>,
        self_closing: bool,
    },
    EndTag {
        name: String,
    },
    Text(String),
    Comment(String),
}

pub fn tokenize(input: &str) -> Vec<Token> {
    tokenize_mode(input, false)
}

/// Removes XML CDATA section markers (`<![CDATA[`, `]]>`) from raw element text, as an XML
/// parser would before handing `<style>`/`<script>` content to CSS/JS. Borrow-free fast path
/// when the text has no CDATA section.
fn strip_cdata_markers(raw: &str) -> String {
    if !raw.contains("<![CDATA[") {
        return raw.to_string();
    }
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(start) = rest.find("<![CDATA[") {
        out.push_str(&rest[..start]);
        let body = &rest[start + 9..];
        match body.find("]]>") {
            Some(end) => {
                out.push_str(&body[..end]);
                rest = &body[end + 3..];
            }
            None => {
                out.push_str(body);
                rest = "";
            }
        }
    }
    out.push_str(rest);
    out
}

/// Tokenizes `input`; `xml` enables the XHTML (`application/xhtml+xml`) differences the
/// tree builder cannot see: CDATA sections inside raw-text elements are unwrapped.
pub fn tokenize_mode(input: &str, xml: bool) -> Vec<Token> {
    let bytes = input.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut tokens = Vec::with_capacity(len / 16 + 16);

    while i < len {
        if bytes[i] != b'<' {
            let start = i;
            i += 1;
            while i < len && bytes[i] != b'<' {
                i += 1;
            }
            let raw = &input[start..i];
            if !raw.is_empty() {
                tokens.push(Token::Text(decode_entities(raw, false)));
            }
            continue;
        }

        // Starts with '<'
        if i + 1 >= len {
            tokens.push(Token::Text("<".to_string()));
            break;
        }

        let next = bytes[i + 1];

        // Comment, DOCTYPE, or CDATA
        if next == b'!' {
            if input[i..].starts_with("<!--") {
                let comment_start = i + 4;
                if let Some(end_rel) = input[comment_start..].find("-->") {
                    let text = &input[comment_start..comment_start + end_rel];
                    tokens.push(Token::Comment(text.to_string()));
                    i = comment_start + end_rel + 3;
                } else {
                    tokens.push(Token::Comment(input[comment_start..].to_string()));
                    i = len;
                }
                continue;
            }
            if input[i..].starts_with("<![CDATA[") {
                let cdata_start = i + 9;
                if let Some(end_rel) = input[cdata_start..].find("]]>") {
                    tokens.push(Token::Text(input[cdata_start..cdata_start + end_rel].to_string()));
                    i = cdata_start + end_rel + 3;
                } else {
                    tokens.push(Token::Text(input[cdata_start..].to_string()));
                    i = len;
                }
                continue;
            }
            // DOCTYPE or bogus declaration
            let decl_start = i + 2;
            let is_doctype = input[decl_start..]
                .get(..7)
                .is_some_and(|s| s.eq_ignore_ascii_case("doctype"));
            if let Some(gt_rel) = input[decl_start..].find('>') {
                if is_doctype {
                    tokens.push(Token::Doctype);
                }
                i = decl_start + gt_rel + 1;
            } else {
                if is_doctype {
                    tokens.push(Token::Doctype);
                }
                i = len;
            }
            continue;
        }

        // Processing instruction <?...?>
        if next == b'?' {
            if let Some(gt_rel) = input[i + 2..].find('>') {
                i = i + 2 + gt_rel + 1;
            } else {
                i = len;
            }
            continue;
        }

        // End tag </name ...>
        if next == b'/' {
            let name_start = i + 2;
            let mut j = name_start;
            while j < len && is_tag_name_char(bytes[j]) {
                j += 1;
            }
            if j == name_start {
                // Bogus comment/text
                if let Some(gt_rel) = input[i + 2..].find('>') {
                    i = i + 2 + gt_rel + 1;
                } else {
                    tokens.push(Token::Text(input[i..].to_string()));
                    i = len;
                }
                continue;
            }
            let name = input[name_start..j].to_ascii_lowercase();
            while j < len && bytes[j] != b'>' {
                j += 1;
            }
            if j < len {
                j += 1; // skip '>'
            }
            tokens.push(Token::EndTag { name });
            i = j;
            continue;
        }

        // Start tag <name ...>
        if next.is_ascii_alphabetic() {
            let name_start = i + 1;
            let mut j = name_start;
            while j < len && is_tag_name_char(bytes[j]) {
                j += 1;
            }
            let name = input[name_start..j].to_ascii_lowercase();
            let (attrs, self_closing, next_i) = parse_attributes(input, j);
            i = next_i;

            let tag_id = TagId::from_ascii_lowercase(&name);
            let is_raw = !self_closing && tag_id.is_raw_text();
            tokens.push(Token::StartTag {
                name: name.clone(),
                attrs,
                self_closing,
            });

            if is_raw {
                let (raw_text, after_end) = consume_raw_text(input, i, &name);
                if !raw_text.is_empty() {
                    let text = match tag_id {
                        TagId::Title | TagId::Textarea => decode_entities(raw_text, false),
                        _ if xml => strip_cdata_markers(raw_text),
                        _ => raw_text.to_string(),
                    };
                    tokens.push(Token::Text(text));
                }
                if after_end > i && after_end <= len {
                    // Check if we actually consumed a matching end tag
                    if raw_text.len() < after_end - i {
                        tokens.push(Token::EndTag { name });
                    }
                }
                i = after_end;
            }
            continue;
        }

        // Bare '<' not starting a tag (e.g., "a < b")
        tokens.push(Token::Text("<".to_string()));
        i += 1;
    }

    tokens
}

#[inline]
fn is_tag_name_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b':'
}

#[inline]
fn is_attr_name_char(b: u8) -> bool {
    !b.is_ascii_whitespace() && b != b'=' && b != b'>' && b != b'/' && b != b'<'
}

fn parse_attributes(input: &str, mut i: usize) -> (Vec<(String, String)>, bool, usize) {
    let bytes = input.as_bytes();
    let len = bytes.len();
    let mut attrs = Vec::new();
    let mut self_closing = false;

    while i < len {
        // Skip whitespace
        while i < len && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= len {
            break;
        }
        if bytes[i] == b'>' {
            i += 1;
            break;
        }
        if bytes[i] == b'/' {
            i += 1;
            if i < len && bytes[i] == b'>' {
                self_closing = true;
                i += 1;
                break;
            }
            continue;
        }

        // Parse attribute name
        let name_start = i;
        while i < len && is_attr_name_char(bytes[i]) {
            i += 1;
        }
        if i == name_start {
            // Unexpected char (e.g. stray '=' or '<')
            if bytes[i] == b'<' {
                break;
            }
            i += 1;
            continue;
        }
        let attr_name = input[name_start..i].to_ascii_lowercase();

        // Skip whitespace before '='
        let mut k = i;
        while k < len && bytes[k].is_ascii_whitespace() {
            k += 1;
        }

        let attr_val = if k < len && bytes[k] == b'=' {
            i = k + 1;
            while i < len && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if i < len && (bytes[i] == b'"' || bytes[i] == b'\'') {
                let quote = bytes[i];
                i += 1;
                let val_start = i;
                while i < len && bytes[i] != quote {
                    i += 1;
                }
                let raw = &input[val_start..i];
                if i < len && bytes[i] == quote {
                    i += 1;
                }
                decode_entities(raw, true)
            } else {
                let val_start = i;
                while i < len && !bytes[i].is_ascii_whitespace() && bytes[i] != b'>' {
                    i += 1;
                }
                let mut raw = &input[val_start..i];
                // Handle unquoted trailing `/>`
                if i < len && bytes[i] == b'>' && raw.ends_with('/') && !raw.ends_with("://") {
                    raw = &raw[..raw.len() - 1];
                    self_closing = true;
                }
                decode_entities(raw, true)
            }
        } else {
            String::new()
        };

        attrs.push((attr_name, attr_val));
    }

    (attrs, self_closing, i)
}

/// Consumes raw text until `</tag_name>` (case-insensitive).
/// Returns `(raw_text_slice, index_after_closing_tag)`.
fn consume_raw_text<'a>(input: &'a str, start: usize, tag_name: &str) -> (&'a str, usize) {
    let bytes = input.as_bytes();
    let len = bytes.len();
    let tag_len = tag_name.len();
    let mut i = start;

    while i + 2 + tag_len <= len {
        if bytes[i] == b'<' && bytes[i + 1] == b'/' {
            let candidate = &input[i + 2..i + 2 + tag_len];
            if candidate.eq_ignore_ascii_case(tag_name) {
                let after = i + 2 + tag_len;
                if after < len
                    && (bytes[after] == b'>'
                        || bytes[after].is_ascii_whitespace()
                        || bytes[after] == b'/')
                {
                    let mut end_gt = after;
                    while end_gt < len && bytes[end_gt] != b'>' {
                        end_gt += 1;
                    }
                    let next_i = if end_gt < len { end_gt + 1 } else { len };
                    return (&input[start..i], next_i);
                }
            }
        }
        i += 1;
    }

    (&input[start..], len)
}
