//! HTML character entity decoding (named + decimal + hex numeric references).

/// Decodes HTML character references in `input`.
///
/// When `in_attribute` is `true`, legacy unterminated named references followed by `=`
/// or ASCII alphanumeric characters are left intact so URLs like `?a=1&copy=2` are not corrupted.
pub fn decode_entities(input: &str, in_attribute: bool) -> String {
    if !input.contains('&') {
        return input.to_string();
    }
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;

    while i < bytes.len() {
        if bytes[i] != b'&' {
            let start = i;
            i += 1;
            while i < bytes.len() && bytes[i] != b'&' {
                i += 1;
            }
            out.push_str(&input[start..i]);
            continue;
        }

        // Try numeric entity: &#...; or &#x...;
        if i + 2 < bytes.len() && bytes[i + 1] == b'#' {
            if let Some((ch, consumed)) = parse_numeric_entity(&input[i..]) {
                out.push(ch);
                i += consumed;
                continue;
            }
        } else if let Some((decoded, consumed)) = parse_named_entity(&input[i..], in_attribute) {
            out.push_str(decoded);
            i += consumed;
            continue;
        }

        out.push('&');
        i += 1;
    }

    out
}

fn parse_numeric_entity(s: &str) -> Option<(char, usize)> {
    let bytes = s.as_bytes();
    if bytes.len() < 3 || bytes[0] != b'&' || bytes[1] != b'#' {
        return None;
    }
    let (is_hex, start) = if bytes[2] == b'x' || bytes[2] == b'X' {
        (true, 3)
    } else {
        (false, 2)
    };
    let mut j = start;
    while j < bytes.len() && j - start < 8 {
        let b = bytes[j];
        if is_hex {
            if !b.is_ascii_hexdigit() {
                break;
            }
        } else if !b.is_ascii_digit() {
            break;
        }
        j += 1;
    }
    if j == start {
        return None;
    }
    let digits = &s[start..j];
    let code = u32::from_str_radix(digits, if is_hex { 16 } else { 10 }).ok()?;
    let consumed = if j < bytes.len() && bytes[j] == b';' {
        j + 1
    } else {
        j
    };
    let ch = map_numeric_codepoint(code);
    Some((ch, consumed))
}

fn map_numeric_codepoint(code: u32) -> char {
    match code {
        0x00 => '\u{FFFD}',
        // HTML5 Windows-1252 C1 control mappings
        0x80 => '\u{20AC}',
        0x82 => '\u{201A}',
        0x83 => '\u{0192}',
        0x84 => '\u{201E}',
        0x85 => '\u{2026}',
        0x86 => '\u{2020}',
        0x87 => '\u{2021}',
        0x88 => '\u{02C6}',
        0x89 => '\u{2030}',
        0x8A => '\u{0160}',
        0x8B => '\u{2039}',
        0x8C => '\u{0152}',
        0x8E => '\u{017D}',
        0x91 => '\u{2018}',
        0x92 => '\u{2019}',
        0x93 => '\u{201C}',
        0x94 => '\u{201D}',
        0x95 => '\u{2022}',
        0x96 => '\u{2013}',
        0x97 => '\u{2014}',
        0x98 => '\u{02DC}',
        0x99 => '\u{2122}',
        0x9A => '\u{0161}',
        0x9B => '\u{203A}',
        0x9C => '\u{0153}',
        0x9E => '\u{017E}',
        0x9F => '\u{0178}',
        _ => char::from_u32(code).unwrap_or('\u{FFFD}'),
    }
}

fn parse_named_entity(s: &str, in_attribute: bool) -> Option<(&'static str, usize)> {
    let bytes = s.as_bytes();
    if bytes.len() < 3 || bytes[0] != b'&' || !bytes[1].is_ascii_alphabetic() {
        return None;
    }
    let mut j = 1;
    while j < bytes.len() && j <= 16 && bytes[j].is_ascii_alphanumeric() {
        j += 1;
    }
    let has_semi = j < bytes.len() && bytes[j] == b';';
    let name = &s[1..j];

    if has_semi {
        lookup_named_entity(name).map(|v| (v, j + 1))
    } else {
        // Only allow legacy semicolon-less decoding for the most common HTML4 entities,
        // and never in attributes when followed by `=`.
        if in_attribute && j < bytes.len() && bytes[j] == b'=' {
            return None;
        }
        match name {
            "amp" | "AMP" => Some(("&", j)),
            "lt" | "LT" => Some(("<", j)),
            "gt" | "GT" => Some((">", j)),
            "quot" | "QUOT" => Some(("\"", j)),
            "nbsp" => Some(("\u{00A0}", j)),
            "copy" => Some(("\u{00A9}", j)),
            "reg" => Some(("\u{00AE}", j)),
            _ => None,
        }
    }
}

fn lookup_named_entity(name: &str) -> Option<&'static str> {
    Some(match name {
        // Core XML/HTML
        "amp" | "AMP" => "&",
        "lt" | "LT" => "<",
        "gt" | "GT" => ">",
        "quot" | "QUOT" => "\"",
        "apos" => "'",
        "nbsp" => "\u{00A0}",
        // Punctuation & typography
        "ndash" => "\u{2013}",
        "mdash" => "\u{2014}",
        "lsquo" => "\u{2018}",
        "rsquo" => "\u{2019}",
        "sbquo" => "\u{201A}",
        "ldquo" => "\u{201C}",
        "rdquo" => "\u{201D}",
        "bdquo" => "\u{201E}",
        "laquo" => "\u{00AB}",
        "raquo" => "\u{00BB}",
        "lsaquo" => "\u{2039}",
        "rsaquo" => "\u{203A}",
        "hellip" => "\u{2026}",
        "bull" => "\u{2022}",
        "middot" => "\u{00B7}",
        "sdot" => "\u{22C5}",
        "dagger" => "\u{2020}",
        "Dagger" => "\u{2021}",
        "permil" => "\u{2030}",
        "prime" => "\u{2032}",
        "Prime" => "\u{2033}",
        "oline" => "\u{203E}",
        "frasl" => "\u{2044}",
        "iexcl" => "\u{00A1}",
        "iquest" => "\u{00BF}",
        "brvbar" => "\u{00A6}",
        "sect" => "\u{00A7}",
        "uml" => "\u{00A8}",
        "macr" => "\u{00AF}",
        "acute" => "\u{00B4}",
        "cedil" => "\u{00B8}",
        "para" => "\u{00B6}",
        "shy" => "\u{00AD}",
        // Whitespace & bidi
        "ensp" => "\u{2002}",
        "emsp" => "\u{2003}",
        "thinsp" => "\u{2009}",
        "zwnj" => "\u{200C}",
        "zwj" => "\u{200D}",
        "lrm" => "\u{200E}",
        "rlm" => "\u{200F}",
        // Symbols & currency
        "copy" | "COPY" => "\u{00A9}",
        "reg" | "REG" => "\u{00AE}",
        "trade" => "\u{2122}",
        "cent" => "\u{00A2}",
        "pound" => "\u{00A3}",
        "curren" => "\u{00A4}",
        "yen" => "\u{00A5}",
        "euro" => "\u{20AC}",
        "deg" => "\u{00B0}",
        "plusmn" => "\u{00B1}",
        "sup2" => "\u{00B2}",
        "sup3" => "\u{00B3}",
        "sup1" => "\u{00B9}",
        "micro" => "\u{00B5}",
        "ordf" => "\u{00AA}",
        "ordm" => "\u{00BA}",
        "not" => "\u{00AC}",
        "frac14" => "\u{00BC}",
        "frac12" => "\u{00BD}",
        "frac34" => "\u{00BE}",
        "times" => "\u{00D7}",
        "divide" => "\u{00F7}",
        "minus" => "\u{2212}",
        "lowast" => "\u{2217}",
        "radic" => "\u{221A}",
        "infin" => "\u{221E}",
        "ne" => "\u{2260}",
        "equiv" => "\u{2261}",
        "le" => "\u{2264}",
        "ge" => "\u{2265}",
        "approx" => "\u{2248}",
        "sum" => "\u{2211}",
        "prod" => "\u{220F}",
        "int" => "\u{222B}",
        // Arrows & suits
        "larr" => "\u{2190}",
        "uarr" => "\u{2191}",
        "rarr" => "\u{2192}",
        "darr" => "\u{2193}",
        "harr" => "\u{2194}",
        "lArr" => "\u{21D0}",
        "uArr" => "\u{21D1}",
        "rArr" => "\u{21D2}",
        "dArr" => "\u{21D3}",
        "hArr" => "\u{21D4}",
        "spades" => "\u{2660}",
        "clubs" => "\u{2663}",
        "hearts" => "\u{2665}",
        "diams" => "\u{2666}",
        "check" => "\u{2713}",
        "cross" => "\u{2717}",
        "star" => "\u{2606}",
        // Latin-1 accented letters
        "Agrave" => "\u{00C0}",
        "Aacute" => "\u{00C1}",
        "Acirc" => "\u{00C2}",
        "Atilde" => "\u{00C3}",
        "Auml" => "\u{00C4}",
        "Aring" => "\u{00C5}",
        "AElig" => "\u{00C6}",
        "Ccedil" => "\u{00C7}",
        "Egrave" => "\u{00C8}",
        "Eacute" => "\u{00C9}",
        "Ecirc" => "\u{00CA}",
        "Euml" => "\u{00CB}",
        "Igrave" => "\u{00CC}",
        "Iacute" => "\u{00CD}",
        "Icirc" => "\u{00CE}",
        "Iuml" => "\u{00CF}",
        "ETH" => "\u{00D0}",
        "Ntilde" => "\u{00D1}",
        "Ograve" => "\u{00D2}",
        "Oacute" => "\u{00D3}",
        "Ocirc" => "\u{00D4}",
        "Otilde" => "\u{00D5}",
        "Ouml" => "\u{00D6}",
        "Oslash" => "\u{00D8}",
        "Ugrave" => "\u{00D9}",
        "Uacute" => "\u{00DA}",
        "Ucirc" => "\u{00DB}",
        "Uuml" => "\u{00DC}",
        "Yacute" => "\u{00DD}",
        "THORN" => "\u{00DE}",
        "szlig" => "\u{00DF}",
        "agrave" => "\u{00E0}",
        "aacute" => "\u{00E1}",
        "acirc" => "\u{00E2}",
        "atilde" => "\u{00E3}",
        "auml" => "\u{00E4}",
        "aring" => "\u{00E5}",
        "aelig" => "\u{00E6}",
        "ccedil" => "\u{00E7}",
        "egrave" => "\u{00E8}",
        "eacute" => "\u{00E9}",
        "ecirc" => "\u{00EA}",
        "euml" => "\u{00EB}",
        "igrave" => "\u{00EC}",
        "iacute" => "\u{00ED}",
        "icirc" => "\u{00EE}",
        "iuml" => "\u{00EF}",
        "eth" => "\u{00F0}",
        "ntilde" => "\u{00F1}",
        "ograve" => "\u{00F2}",
        "oacute" => "\u{00F3}",
        "ocirc" => "\u{00F4}",
        "otilde" => "\u{00F5}",
        "ouml" => "\u{00F6}",
        "oslash" => "\u{00F8}",
        "ugrave" => "\u{00F9}",
        "uacute" => "\u{00FA}",
        "ucirc" => "\u{00FB}",
        "uuml" => "\u{00FC}",
        "yacute" => "\u{00FD}",
        "thorn" => "\u{00FE}",
        "yuml" => "\u{00FF}",
        "OElig" => "\u{0152}",
        "oelig" => "\u{0153}",
        "Scaron" => "\u{0160}",
        "scaron" => "\u{0161}",
        "Yuml" => "\u{0178}",
        "fnof" => "\u{0192}",
        "circ" => "\u{02C6}",
        "tilde" => "\u{02DC}",
        // Greek
        "Alpha" => "\u{0391}",
        "Beta" => "\u{0392}",
        "Gamma" => "\u{0393}",
        "Delta" => "\u{0394}",
        "Epsilon" => "\u{0395}",
        "Zeta" => "\u{0396}",
        "Eta" => "\u{0397}",
        "Theta" => "\u{0398}",
        "Iota" => "\u{0399}",
        "Kappa" => "\u{039A}",
        "Lambda" => "\u{039B}",
        "Mu" => "\u{039C}",
        "Nu" => "\u{039D}",
        "Xi" => "\u{039E}",
        "Omicron" => "\u{039F}",
        "Pi" => "\u{03A0}",
        "Rho" => "\u{03A1}",
        "Sigma" => "\u{03A3}",
        "Tau" => "\u{03A4}",
        "Upsilon" => "\u{03A5}",
        "Phi" => "\u{03A6}",
        "Chi" => "\u{03A7}",
        "Psi" => "\u{03A8}",
        "Omega" => "\u{03A9}",
        "alpha" => "\u{03B1}",
        "beta" => "\u{03B2}",
        "gamma" => "\u{03B3}",
        "delta" => "\u{03B4}",
        "epsilon" => "\u{03B5}",
        "zeta" => "\u{03B6}",
        "eta" => "\u{03B7}",
        "theta" => "\u{03B8}",
        "iota" => "\u{03B9}",
        "kappa" => "\u{03BA}",
        "lambda" => "\u{03BB}",
        "mu" => "\u{03BC}",
        "nu" => "\u{03BD}",
        "xi" => "\u{03BE}",
        "omicron" => "\u{03BF}",
        "pi" => "\u{03C0}",
        "rho" => "\u{03C1}",
        "sigmaf" => "\u{03C2}",
        "sigma" => "\u{03C3}",
        "tau" => "\u{03C4}",
        "upsilon" => "\u{03C5}",
        "phi" => "\u{03C6}",
        "chi" => "\u{03C7}",
        "psi" => "\u{03C8}",
        "omega" => "\u{03C9}",
        _ => return None,
    })
}
