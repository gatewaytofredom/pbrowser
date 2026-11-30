//! CSS color parsing: named colors, `#rgb`, `#rgba`, `#rrggbb`, `#rrggbbaa`, `rgb()`, `rgba()`,
//! `hsl()`, `hsla()`, `light-dark()`, and `transparent`.

use crate::style::Color;

/// Parses a CSS color value (case-insensitive, surrounding whitespace trimmed).
/// Returns `None` if unrecognized (or for keywords like `inherit` / `currentcolor` which are
/// handled separately by the cascade).
pub fn parse_color(input: &str) -> Option<Color> {
    let s = input.trim();
    if s.is_empty() {
        return None;
    }
    if let Some(hex) = s.strip_prefix('#') {
        return parse_hex_color(hex);
    }
    if s.len() >= 12 && (s.as_bytes()[0] == b'l' || s.as_bytes()[0] == b'L') {
        let lower = s.to_ascii_lowercase();
        if let Some(inner) = lower
            .strip_prefix("light-dark(")
            .and_then(|v| v.strip_suffix(')'))
        {
            return parse_light_dark(inner);
        }
    }
    if s.len() >= 5 && (s.as_bytes()[0] == b'r' || s.as_bytes()[0] == b'R') {
        let lower = s.to_ascii_lowercase();
        if let Some(inner) = lower.strip_prefix("rgb(").and_then(|v| v.strip_suffix(')')) {
            return parse_rgb_func(inner);
        }
        if let Some(inner) = lower.strip_prefix("rgba(").and_then(|v| v.strip_suffix(')')) {
            return parse_rgb_func(inner);
        }
    }
    if s.len() >= 5 && (s.as_bytes()[0] == b'h' || s.as_bytes()[0] == b'H') {
        let lower = s.to_ascii_lowercase();
        if let Some(inner) = lower.strip_prefix("hsl(").and_then(|v| v.strip_suffix(')')) {
            return parse_hsl_func(inner);
        }
        if let Some(inner) = lower.strip_prefix("hsla(").and_then(|v| v.strip_suffix(')')) {
            return parse_hsl_func(inner);
        }
        if let Some(inner) = lower.strip_prefix("hwb(").and_then(|v| v.strip_suffix(')')) {
            return parse_hwb_func(inner);
        }
    }
    if s.len() >= 7 && (s.as_bytes()[0] == b'o' || s.as_bytes()[0] == b'O') {
        let lower = s.to_ascii_lowercase();
        if let Some(inner) = lower.strip_prefix("oklab(").and_then(|v| v.strip_suffix(')')) {
            return parse_oklab_func(inner);
        }
        if let Some(inner) = lower.strip_prefix("oklch(").and_then(|v| v.strip_suffix(')')) {
            return parse_oklch_func(inner);
        }
    }
    parse_named_color(s)
}

/// Evaluates `light-dark(light_color, dark_color)` by selecting the light-scheme color.
fn parse_light_dark(inner: &str) -> Option<Color> {
    let mut depth = 0usize;
    for (idx, b) in inner.bytes().enumerate() {
        match b {
            b'(' => depth += 1,
            b')' => depth = depth.saturating_sub(1),
            b',' if depth == 0 => {
                return parse_color(inner[..idx].trim());
            }
            _ => {}
        }
    }
    None
}

/// Parses an HTML legacy color attribute (like `bgcolor="ff6600"` without leading `#`).
pub fn parse_legacy_html_color(input: &str) -> Option<Color> {
    let s = input.trim();
    if s.is_empty() {
        return None;
    }
    if let Some(c) = parse_color(s) {
        return Some(c);
    }
    if (s.len() == 3 || s.len() == 6) && s.bytes().all(|b| b.is_ascii_hexdigit()) {
        return parse_hex_color(s);
    }
    None
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn hex_byte(hi: u8, lo: u8) -> Option<u8> {
    Some((hex_nibble(hi)? << 4) | hex_nibble(lo)?)
}

fn parse_hex_color(hex: &str) -> Option<Color> {
    let b = hex.as_bytes();
    match b.len() {
        3 => {
            let r = hex_nibble(b[0])?;
            let g = hex_nibble(b[1])?;
            let bl = hex_nibble(b[2])?;
            Some(Color::rgb(r * 17, g * 17, bl * 17))
        }
        4 => {
            let r = hex_nibble(b[0])?;
            let g = hex_nibble(b[1])?;
            let bl = hex_nibble(b[2])?;
            let a = hex_nibble(b[3])?;
            Some(Color::rgba(r * 17, g * 17, bl * 17, a * 17))
        }
        6 => {
            let r = hex_byte(b[0], b[1])?;
            let g = hex_byte(b[2], b[3])?;
            let bl = hex_byte(b[4], b[5])?;
            Some(Color::rgb(r, g, bl))
        }
        8 => {
            let r = hex_byte(b[0], b[1])?;
            let g = hex_byte(b[2], b[3])?;
            let bl = hex_byte(b[4], b[5])?;
            let a = hex_byte(b[6], b[7])?;
            Some(Color::rgba(r, g, bl, a))
        }
        _ => None,
    }
}

fn parse_channel(tok: &str, allow_none: bool) -> Option<u8> {
    let t = tok.trim();
    if allow_none && t == "none" {
        return Some(0);
    }
    if let Some(pct) = t.strip_suffix('%') {
        let v: f32 = pct.trim().parse().ok()?;
        Some((v.clamp(0.0, 100.0) * 2.55).round() as u8)
    } else {
        let v: f32 = t.parse().ok()?;
        Some(v.clamp(0.0, 255.0).round() as u8)
    }
}

fn parse_alpha(tok: &str, allow_none: bool) -> Option<u8> {
    let t = tok.trim();
    if allow_none && t == "none" {
        return Some(0);
    }
    if let Some(pct) = t.strip_suffix('%') {
        let v: f32 = pct.trim().parse().ok()?;
        Some((v.clamp(0.0, 100.0) * 2.55).round() as u8)
    } else {
        let v: f32 = t.parse().ok()?;
        Some((v.clamp(0.0, 1.0) * 255.0).round() as u8)
    }
}

fn split_color_func_args(inner: &str) -> Option<(Vec<&str>, bool)> {
    let is_comma = inner.contains(',');
    let parts: Vec<&str> = if is_comma {
        inner.split(',').map(str::trim).filter(|s| !s.is_empty()).collect()
    } else {
        inner
            .split(|c: char| c.is_ascii_whitespace() || c == '/')
            .filter(|s| !s.is_empty())
            .collect()
    };
    if parts.len() < 3 || parts.len() > 4 {
        return None;
    }
    if !is_comma && parts.len() == 4 && !inner.contains('/') {
        return None;
    }
    Some((parts, !is_comma))
}

fn parse_rgb_func(inner: &str) -> Option<Color> {
    // Support both `r, g, b[, a]` and CSS4 `r g b [/ a]`
    let (parts, allow_none) = split_color_func_args(inner)?;
    let r = parse_channel(parts[0], allow_none)?;
    let g = parse_channel(parts[1], allow_none)?;
    let b = parse_channel(parts[2], allow_none)?;
    let a = if parts.len() == 4 {
        parse_alpha(parts[3], allow_none)?
    } else {
        255
    };
    Some(Color::rgba(r, g, b, a))
}

fn parse_hue_degrees(tok: &str, allow_none: bool) -> Option<f32> {
    let t = tok.trim();
    if allow_none && t == "none" {
        return Some(0.0);
    }
    let deg = if let Some(v) = t.strip_suffix("deg") {
        v.trim().parse::<f32>().ok()?
    } else if let Some(v) = t.strip_suffix("turn") {
        v.trim().parse::<f32>().ok()? * 360.0
    } else if let Some(v) = t.strip_suffix("grad") {
        v.trim().parse::<f32>().ok()? * 0.9
    } else if let Some(v) = t.strip_suffix("rad") {
        v.trim().parse::<f32>().ok()? * (180.0 / std::f32::consts::PI)
    } else {
        t.parse::<f32>().ok()?
    };
    if !deg.is_finite() {
        return None;
    }
    Some(deg.rem_euclid(360.0))
}

fn parse_percent_unit(tok: &str, allow_none: bool) -> Option<f32> {
    let t = tok.trim();
    if allow_none && t == "none" {
        return Some(0.0);
    }
    let raw = t.strip_suffix('%').unwrap_or(t).trim();
    let v: f32 = raw.parse().ok()?;
    if !v.is_finite() {
        return None;
    }
    Some((v.clamp(0.0, 100.0)) * 0.01)
}

fn hsl_to_srgb_unit(h: f32, s: f32, l: f32) -> (f32, f32, f32) {
    let c = (1.0 - (2.0 * l - 1.0).abs()) * s;
    let h_prime = h / 60.0;
    let x = c * (1.0 - ((h_prime % 2.0) - 1.0).abs());
    let (r1, g1, b1) = if h_prime < 1.0 {
        (c, x, 0.0)
    } else if h_prime < 2.0 {
        (x, c, 0.0)
    } else if h_prime < 3.0 {
        (0.0, c, x)
    } else if h_prime < 4.0 {
        (0.0, x, c)
    } else if h_prime < 5.0 {
        (x, 0.0, c)
    } else {
        (c, 0.0, x)
    };
    let m = l - c * 0.5;
    (r1 + m, g1 + m, b1 + m)
}

fn parse_hsl_func(inner: &str) -> Option<Color> {
    // Support both legacy `h, s%, l%[, a]` and CSS Color 4 `h s% l% [/ a]`
    let (parts, allow_none) = split_color_func_args(inner)?;
    let h = parse_hue_degrees(parts[0], allow_none)?;
    let s = parse_percent_unit(parts[1], allow_none)?;
    let l = parse_percent_unit(parts[2], allow_none)?;
    let a = if parts.len() == 4 {
        parse_alpha(parts[3], allow_none)?
    } else {
        255
    };

    let (r, g, b) = hsl_to_srgb_unit(h, s, l);
    let to_u8 = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
    Some(Color::rgba(to_u8(r), to_u8(g), to_u8(b), a))
}

fn parse_hwb_func(inner: &str) -> Option<Color> {
    if inner.contains(',') {
        return None;
    }
    let (parts, allow_none) = split_color_func_args(inner)?;
    let h = parse_hue_degrees(parts[0], allow_none)?;
    let w = parse_percent_unit(parts[1], allow_none)?;
    let b = parse_percent_unit(parts[2], allow_none)?;
    let a = if parts.len() == 4 {
        parse_alpha(parts[3], allow_none)?
    } else {
        255
    };
    let (r, g, bl) = if w + b >= 1.0 {
        let gray = w / (w + b);
        (gray, gray, gray)
    } else {
        let (r0, g0, b0) = hsl_to_srgb_unit(h, 1.0, 0.5);
        let scale = 1.0 - w - b;
        (r0 * scale + w, g0 * scale + w, b0 * scale + w)
    };
    let to_u8 = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
    Some(Color::rgba(to_u8(r), to_u8(g), to_u8(bl), a))
}

fn parse_ok_lightness(tok: &str) -> Option<f32> {
    let t = tok.trim();
    if t == "none" {
        return Some(0.0);
    }
    let v = if let Some(pct) = t.strip_suffix('%') {
        pct.trim().parse::<f32>().ok()? * 0.01
    } else {
        t.parse::<f32>().ok()?
    };
    if !v.is_finite() {
        return None;
    }
    Some(v.clamp(0.0, 1.0))
}

fn parse_ok_signed_or_pct(tok: &str, pct_scale: f32) -> Option<f32> {
    let t = tok.trim();
    if t == "none" {
        return Some(0.0);
    }
    let v = if let Some(pct) = t.strip_suffix('%') {
        pct.trim().parse::<f32>().ok()? * (pct_scale * 0.01)
    } else {
        t.parse::<f32>().ok()?
    };
    if !v.is_finite() {
        return None;
    }
    Some(v)
}

fn linear_to_srgb_u8(c: f32) -> u8 {
    let clamped = c.clamp(0.0, 1.0);
    let srgb = if clamped <= 0.0031308 {
        12.92 * clamped
    } else {
        1.055 * clamped.powf(1.0 / 2.4) - 0.055
    };
    (srgb.clamp(0.0, 1.0) * 255.0).round() as u8
}

fn oklab_to_rgba(l: f32, a: f32, b: f32, alpha: u8) -> Color {
    let l_ = l + 0.396_337_78 * a + 0.215_803_76 * b;
    let m_ = l - 0.105_561_346 * a - 0.063_854_17 * b;
    let s_ = l - 0.089_484_18 * a - 1.291_485_5 * b;
    let l3 = l_ * l_ * l_;
    let m3 = m_ * m_ * m_;
    let s3 = s_ * s_ * s_;
    let r_lin = 4.076_741_7 * l3 - 3.307_711_6 * m3 + 0.230_969_94 * s3;
    let g_lin = -1.268_438 * l3 + 2.609_757_4 * m3 - 0.341_319_38 * s3;
    let b_lin = -0.004_196_086_3 * l3 - 0.703_418_6 * m3 + 1.707_614_7 * s3;
    Color::rgba(
        linear_to_srgb_u8(r_lin),
        linear_to_srgb_u8(g_lin),
        linear_to_srgb_u8(b_lin),
        alpha,
    )
}

fn parse_oklab_func(inner: &str) -> Option<Color> {
    if inner.contains(',') {
        return None;
    }
    let (parts, allow_none) = split_color_func_args(inner)?;
    let l = parse_ok_lightness(parts[0])?;
    let a = parse_ok_signed_or_pct(parts[1], 0.4)?;
    let b = parse_ok_signed_or_pct(parts[2], 0.4)?;
    let alpha = if parts.len() == 4 {
        parse_alpha(parts[3], allow_none)?
    } else {
        255
    };
    Some(oklab_to_rgba(l, a, b, alpha))
}

fn parse_oklch_func(inner: &str) -> Option<Color> {
    if inner.contains(',') {
        return None;
    }
    let (parts, allow_none) = split_color_func_args(inner)?;
    let l = parse_ok_lightness(parts[0])?;
    let c = parse_ok_signed_or_pct(parts[1], 0.4)?.max(0.0);
    let h = parse_hue_degrees(parts[2], allow_none)?;
    let alpha = if parts.len() == 4 {
        parse_alpha(parts[3], allow_none)?
    } else {
        255
    };
    let rad = h.to_radians();
    Some(oklab_to_rgba(l, c * rad.cos(), c * rad.sin(), alpha))
}

fn parse_named_color(name: &str) -> Option<Color> {
    let mut buf = [0u8; 24];
    if name.len() > buf.len() {
        return None;
    }
    for (dst, &src) in buf.iter_mut().zip(name.as_bytes()) {
        *dst = src.to_ascii_lowercase();
    }
    let lower = std::str::from_utf8(&buf[..name.len()]).ok()?;
    let c = match lower {
        "transparent" => Color::TRANSPARENT,
        // CSS1 / HTML4 16 standard colors
        "black" => Color::rgb(0, 0, 0),
        "silver" => Color::rgb(192, 192, 192),
        "gray" | "grey" => Color::rgb(128, 128, 128),
        "white" => Color::rgb(255, 255, 255),
        "maroon" => Color::rgb(128, 0, 0),
        "red" => Color::rgb(255, 0, 0),
        "purple" => Color::rgb(128, 0, 128),
        "fuchsia" | "magenta" => Color::rgb(255, 0, 255),
        "green" => Color::rgb(0, 128, 0),
        "lime" => Color::rgb(0, 255, 0),
        "olive" => Color::rgb(128, 128, 0),
        "yellow" => Color::rgb(255, 255, 0),
        "navy" => Color::rgb(0, 0, 128),
        "blue" => Color::rgb(0, 0, 255),
        "teal" => Color::rgb(0, 128, 128),
        "aqua" | "cyan" => Color::rgb(0, 255, 255),
        // Extended CSS2.1 / CSS3 named colors commonly used on the web
        "orange" => Color::rgb(255, 165, 0),
        "aliceblue" => Color::rgb(240, 248, 255),
        "antiquewhite" => Color::rgb(250, 235, 215),
        "aquamarine" => Color::rgb(127, 255, 212),
        "azure" => Color::rgb(240, 255, 255),
        "beige" => Color::rgb(245, 245, 220),
        "bisque" => Color::rgb(255, 228, 196),
        "blueviolet" => Color::rgb(138, 43, 226),
        "brown" => Color::rgb(165, 42, 42),
        "burlywood" => Color::rgb(222, 184, 135),
        "cadetblue" => Color::rgb(95, 158, 160),
        "chartreuse" => Color::rgb(127, 255, 0),
        "chocolate" => Color::rgb(210, 105, 30),
        "coral" => Color::rgb(255, 127, 80),
        "cornflowerblue" => Color::rgb(100, 149, 237),
        "cornsilk" => Color::rgb(255, 248, 220),
        "crimson" => Color::rgb(220, 20, 60),
        "darkblue" => Color::rgb(0, 0, 139),
        "darkcyan" => Color::rgb(0, 139, 139),
        "darkgoldenrod" => Color::rgb(184, 134, 11),
        "darkgray" | "darkgrey" => Color::rgb(169, 169, 169),
        "darkgreen" => Color::rgb(0, 100, 0),
        "darkkhaki" => Color::rgb(189, 183, 107),
        "darkmagenta" => Color::rgb(139, 0, 139),
        "darkolivegreen" => Color::rgb(85, 107, 47),
        "darkorange" => Color::rgb(255, 140, 0),
        "darkorchid" => Color::rgb(153, 50, 204),
        "darkred" => Color::rgb(139, 0, 0),
        "darksalmon" => Color::rgb(233, 150, 122),
        "darkseagreen" => Color::rgb(143, 188, 143),
        "darkslateblue" => Color::rgb(72, 61, 139),
        "darkslategray" | "darkslategrey" => Color::rgb(47, 79, 79),
        "darkturquoise" => Color::rgb(0, 206, 209),
        "darkviolet" => Color::rgb(148, 0, 211),
        "deeppink" => Color::rgb(255, 20, 147),
        "deepskyblue" => Color::rgb(0, 191, 255),
        "dimgray" | "dimgrey" => Color::rgb(105, 105, 105),
        "dodgerblue" => Color::rgb(30, 144, 255),
        "firebrick" => Color::rgb(178, 34, 34),
        "floralwhite" => Color::rgb(255, 250, 240),
        "forestgreen" => Color::rgb(34, 139, 34),
        "gainsboro" => Color::rgb(220, 220, 220),
        "ghostwhite" => Color::rgb(248, 248, 255),
        "gold" => Color::rgb(255, 215, 0),
        "goldenrod" => Color::rgb(218, 165, 32),
        "greenyellow" => Color::rgb(173, 255, 47),
        "honeydew" => Color::rgb(240, 255, 240),
        "hotpink" => Color::rgb(255, 105, 180),
        "indianred" => Color::rgb(205, 92, 92),
        "indigo" => Color::rgb(75, 0, 130),
        "ivory" => Color::rgb(255, 255, 240),
        "khaki" => Color::rgb(240, 230, 140),
        "lavender" => Color::rgb(230, 230, 250),
        "lavenderblush" => Color::rgb(255, 240, 245),
        "lawngreen" => Color::rgb(124, 252, 0),
        "lemonchiffon" => Color::rgb(255, 250, 205),
        "lightblue" => Color::rgb(173, 216, 230),
        "lightcoral" => Color::rgb(240, 128, 128),
        "lightcyan" => Color::rgb(224, 255, 255),
        "lightgoldenrodyellow" => Color::rgb(250, 250, 210),
        "lightgray" | "lightgrey" => Color::rgb(211, 211, 211),
        "lightgreen" => Color::rgb(144, 238, 144),
        "lightpink" => Color::rgb(255, 182, 193),
        "lightsalmon" => Color::rgb(255, 160, 122),
        "lightseagreen" => Color::rgb(32, 178, 170),
        "lightskyblue" => Color::rgb(135, 206, 250),
        "lightslategray" | "lightslategrey" => Color::rgb(119, 136, 153),
        "lightsteelblue" => Color::rgb(176, 196, 222),
        "lightyellow" => Color::rgb(255, 255, 224),
        "limegreen" => Color::rgb(50, 205, 50),
        "linen" => Color::rgb(250, 240, 230),
        "mediumaquamarine" => Color::rgb(102, 205, 170),
        "mediumblue" => Color::rgb(0, 0, 205),
        "mediumorchid" => Color::rgb(186, 85, 211),
        "mediumpurple" => Color::rgb(147, 112, 219),
        "mediumseagreen" => Color::rgb(60, 179, 113),
        "mediumslateblue" => Color::rgb(123, 104, 238),
        "mediumspringgreen" => Color::rgb(0, 250, 154),
        "mediumturquoise" => Color::rgb(72, 209, 204),
        "mediumvioletred" => Color::rgb(199, 21, 133),
        "midnightblue" => Color::rgb(25, 25, 112),
        "mintcream" => Color::rgb(245, 255, 250),
        "mistyrose" => Color::rgb(255, 228, 225),
        "moccasin" => Color::rgb(255, 228, 181),
        "navajowhite" => Color::rgb(255, 222, 173),
        "oldlace" => Color::rgb(253, 245, 230),
        "olivedrab" => Color::rgb(107, 142, 35),
        "orangered" => Color::rgb(255, 69, 0),
        "orchid" => Color::rgb(218, 112, 214),
        "palegoldenrod" => Color::rgb(238, 232, 170),
        "palegreen" => Color::rgb(152, 251, 152),
        "paleturquoise" => Color::rgb(175, 238, 238),
        "palevioletred" => Color::rgb(219, 112, 147),
        "papayawhip" => Color::rgb(255, 239, 213),
        "peachpuff" => Color::rgb(255, 218, 185),
        "peru" => Color::rgb(205, 133, 63),
        "pink" => Color::rgb(255, 192, 203),
        "plum" => Color::rgb(221, 160, 221),
        "powderblue" => Color::rgb(176, 224, 230),
        "rebeccapurple" => Color::rgb(102, 51, 153),
        "rosybrown" => Color::rgb(188, 143, 143),
        "royalblue" => Color::rgb(65, 105, 225),
        "saddlebrown" => Color::rgb(139, 69, 19),
        "salmon" => Color::rgb(250, 128, 114),
        "sandybrown" => Color::rgb(244, 164, 96),
        "seagreen" => Color::rgb(46, 139, 87),
        "seashell" => Color::rgb(255, 245, 238),
        "sienna" => Color::rgb(160, 82, 45),
        "skyblue" => Color::rgb(135, 206, 235),
        "slateblue" => Color::rgb(106, 90, 205),
        "slategray" | "slategrey" => Color::rgb(112, 128, 144),
        "snow" => Color::rgb(255, 250, 250),
        "springgreen" => Color::rgb(0, 255, 127),
        "steelblue" => Color::rgb(70, 130, 180),
        "tan" => Color::rgb(210, 180, 140),
        "thistle" => Color::rgb(216, 191, 216),
        "tomato" => Color::rgb(255, 99, 71),
        "turquoise" => Color::rgb(64, 224, 208),
        "violet" => Color::rgb(238, 130, 238),
        "wheat" => Color::rgb(245, 222, 179),
        "whitesmoke" => Color::rgb(245, 245, 245),
        "yellowgreen" => Color::rgb(154, 205, 50),
        _ => return None,
    };
    Some(c)
}
