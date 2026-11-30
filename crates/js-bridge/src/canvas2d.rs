//! Minimal HTML5 `<canvas>` 2D rendering context (`getContext("2d")`).

use std::f64::consts::TAU;

/// RGBA8 color.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rgba {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub a: u8,
}

impl Rgba {
    pub const TRANSPARENT: Self = Self {
        r: 0,
        g: 0,
        b: 0,
        a: 0,
    };
    pub const BLACK: Self = Self {
        r: 0,
        g: 0,
        b: 0,
        a: 255,
    };
}

/// Parses a CSS color string (`#rgb`, `#rrggbb`, `#rrggbbaa`, `rgb(...)`, `rgba(...)`, or basic named colors).
pub fn parse_css_color(input: &str) -> Option<Rgba> {
    let s = input.trim().to_ascii_lowercase();
    if let Some(hex) = s.strip_prefix('#') {
        return parse_hex_color(hex);
    }
    if let Some(inner) = s.strip_prefix("rgb(").and_then(|v| v.strip_suffix(')')) {
        let parts: Vec<&str> = inner.split(',').map(str::trim).collect();
        if parts.len() == 3 {
            let r = parts[0].parse::<u8>().ok()?;
            let g = parts[1].parse::<u8>().ok()?;
            let b = parts[2].parse::<u8>().ok()?;
            return Some(Rgba { r, g, b, a: 255 });
        }
    }
    if let Some(inner) = s.strip_prefix("rgba(").and_then(|v| v.strip_suffix(')')) {
        let parts: Vec<&str> = inner.split(',').map(str::trim).collect();
        if parts.len() == 4 {
            let r = parts[0].parse::<u8>().ok()?;
            let g = parts[1].parse::<u8>().ok()?;
            let b = parts[2].parse::<u8>().ok()?;
            let a_f = parts[3].parse::<f64>().ok()?.clamp(0.0, 1.0);
            let a = (a_f * 255.0).round() as u8;
            return Some(Rgba { r, g, b, a });
        }
    }
    match s.as_str() {
        "black" => Some(Rgba::BLACK),
        "white" => Some(Rgba {
            r: 255,
            g: 255,
            b: 255,
            a: 255,
        }),
        "red" => Some(Rgba {
            r: 255,
            g: 0,
            b: 0,
            a: 255,
        }),
        "green" => Some(Rgba {
            r: 0,
            g: 128,
            b: 0,
            a: 255,
        }),
        "blue" => Some(Rgba {
            r: 0,
            g: 0,
            b: 255,
            a: 255,
        }),
        "yellow" => Some(Rgba {
            r: 255,
            g: 255,
            b: 0,
            a: 255,
        }),
        "cyan" => Some(Rgba {
            r: 0,
            g: 255,
            b: 255,
            a: 255,
        }),
        "magenta" => Some(Rgba {
            r: 255,
            g: 0,
            b: 255,
            a: 255,
        }),
        "gray" | "grey" => Some(Rgba {
            r: 128,
            g: 128,
            b: 128,
            a: 255,
        }),
        "transparent" => Some(Rgba::TRANSPARENT),
        _ => None,
    }
}

fn parse_hex_color(hex: &str) -> Option<Rgba> {
    let bytes = hex.as_bytes();
    match bytes.len() {
        3 => {
            let r = hex_nibble(bytes[0])? * 17;
            let g = hex_nibble(bytes[1])? * 17;
            let b = hex_nibble(bytes[2])? * 17;
            Some(Rgba { r, g, b, a: 255 })
        }
        6 => {
            let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
            let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
            let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
            Some(Rgba { r, g, b, a: 255 })
        }
        8 => {
            let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
            let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
            let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
            let a = u8::from_str_radix(&hex[6..8], 16).ok()?;
            Some(Rgba { r, g, b, a })
        }
        _ => None,
    }
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[derive(Clone, Copy, Debug)]
enum PathSegment {
    MoveTo(f64, f64),
    LineTo(f64, f64),
}

/// Minimal HTML5 `CanvasRenderingContext2D` backed by an RGBA8 pixel buffer.
#[derive(Clone, Debug)]
pub struct CanvasRenderingContext2D {
    width: u32,
    height: u32,
    pixels: Vec<u8>,
    fill_style: String,
    fill_rgba: Rgba,
    stroke_style: String,
    stroke_rgba: Rgba,
    path: Vec<PathSegment>,
    current_point: Option<(f64, f64)>,
}

impl CanvasRenderingContext2D {
    /// Creates a new `width x height` transparent RGBA8 canvas.
    pub fn new(width: u32, height: u32) -> Self {
        let len = (width as usize).saturating_mul(height as usize).saturating_mul(4);
        Self {
            width,
            height,
            pixels: vec![0; len],
            fill_style: "#000000".to_string(),
            fill_rgba: Rgba::BLACK,
            stroke_style: "#000000".to_string(),
            stroke_rgba: Rgba::BLACK,
            path: Vec::new(),
            current_point: None,
        }
    }

    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }

    pub fn pixels(&self) -> &[u8] {
        &self.pixels
    }

    /// Returns the RGBA8 pixel at `(x, y)` if in bounds.
    pub fn pixel_at(&self, x: u32, y: u32) -> Option<Rgba> {
        if x >= self.width || y >= self.height {
            return None;
        }
        let idx = ((y as usize) * (self.width as usize) + (x as usize)) * 4;
        Some(Rgba {
            r: self.pixels[idx],
            g: self.pixels[idx + 1],
            b: self.pixels[idx + 2],
            a: self.pixels[idx + 3],
        })
    }

    pub fn fill_style(&self) -> &str {
        &self.fill_style
    }

    pub fn set_fill_style(&mut self, style: &str) {
        if let Some(rgba) = parse_css_color(style) {
            self.fill_style = style.to_string();
            self.fill_rgba = rgba;
        }
    }

    pub fn stroke_style(&self) -> &str {
        &self.stroke_style
    }

    pub fn set_stroke_style(&mut self, style: &str) {
        if let Some(rgba) = parse_css_color(style) {
            self.stroke_style = style.to_string();
            self.stroke_rgba = rgba;
        }
    }

    /// Fills a rectangle `(x, y, w, h)` with `fillStyle`.
    pub fn fill_rect(&mut self, x: f64, y: f64, w: f64, h: f64) {
        self.paint_rect(x, y, w, h, self.fill_rgba);
    }

    /// Clears a rectangle `(x, y, w, h)` to transparent black.
    pub fn clear_rect(&mut self, x: f64, y: f64, w: f64, h: f64) {
        self.paint_rect(x, y, w, h, Rgba::TRANSPARENT);
    }

    /// Strokes the outline of rectangle `(x, y, w, h)` with `strokeStyle`.
    pub fn stroke_rect(&mut self, x: f64, y: f64, w: f64, h: f64) {
        if w == 0.0 || h == 0.0 {
            return;
        }
        let x0 = x.round() as i64;
        let y0 = y.round() as i64;
        let x1 = (x + w).round() as i64 - 1;
        let y1 = (y + h).round() as i64 - 1;
        let color = self.stroke_rgba;
        self.draw_line(x0, y0, x1, y0, color);
        self.draw_line(x1, y0, x1, y1, color);
        self.draw_line(x1, y1, x0, y1, color);
        self.draw_line(x0, y1, x0, y0, color);
    }

    /// Resets the current path.
    pub fn begin_path(&mut self) {
        self.path.clear();
        self.current_point = None;
    }

    /// Starts a new subpath at `(x, y)`.
    pub fn move_to(&mut self, x: f64, y: f64) {
        self.path.push(PathSegment::MoveTo(x, y));
        self.current_point = Some((x, y));
    }

    /// Adds a straight line segment from the current point to `(x, y)`.
    pub fn line_to(&mut self, x: f64, y: f64) {
        if self.current_point.is_none() {
            self.move_to(x, y);
        } else {
            self.path.push(PathSegment::LineTo(x, y));
            self.current_point = Some((x, y));
        }
    }

    /// Adds a circular arc centered at `(x, y)` with `radius`.
    pub fn arc(
        &mut self,
        x: f64,
        y: f64,
        radius: f64,
        start_angle: f64,
        end_angle: f64,
        anticlockwise: bool,
    ) {
        if radius < 0.0 {
            return;
        }
        let mut sweep = end_angle - start_angle;
        if anticlockwise && sweep > 0.0 {
            sweep -= TAU;
        } else if !anticlockwise && sweep < 0.0 {
            sweep += TAU;
        }
        let steps = ((radius * sweep.abs()).ceil() as usize).clamp(8, 128);
        for i in 0..=steps {
            let t = i as f64 / steps as f64;
            let angle = start_angle + sweep * t;
            let px = x + radius * angle.cos();
            let py = y + radius * angle.sin();
            if i == 0 {
                if self.current_point.is_none() {
                    self.move_to(px, py);
                } else {
                    self.line_to(px, py);
                }
            } else {
                self.line_to(px, py);
            }
        }
    }

    /// Strokes the current path with `strokeStyle`.
    pub fn stroke(&mut self) {
        let color = self.stroke_rgba;
        let mut cur: Option<(f64, f64)> = None;
        let segments = self.path.clone();
        for seg in segments {
            match seg {
                PathSegment::MoveTo(x, y) => cur = Some((x, y)),
                PathSegment::LineTo(x, y) => {
                    if let Some((cx, cy)) = cur {
                        self.draw_line(
                            cx.round() as i64,
                            cy.round() as i64,
                            x.round() as i64,
                            y.round() as i64,
                            color,
                        );
                    }
                    cur = Some((x, y));
                }
            }
        }
    }

    /// Fills the current path using a scanline polygon fill with `fillStyle`.
    pub fn fill(&mut self) {
        let mut poly: Vec<(f64, f64)> = Vec::new();
        for &seg in &self.path {
            match seg {
                PathSegment::MoveTo(x, y) | PathSegment::LineTo(x, y) => poly.push((x, y)),
            }
        }
        if poly.len() < 3 {
            return;
        }
        let min_y = poly
            .iter()
            .map(|p| p.1.floor() as i64)
            .min()
            .unwrap_or(0)
            .max(0);
        let max_y = poly
            .iter()
            .map(|p| p.1.ceil() as i64)
            .max()
            .unwrap_or(0)
            .min(self.height as i64 - 1);

        let color = self.fill_rgba;
        for y in min_y..=max_y {
            let fy = y as f64 + 0.5;
            let mut xs = Vec::new();
            for i in 0..poly.len() {
                let (x0, y0) = poly[i];
                let (x1, y1) = poly[(i + 1) % poly.len()];
                if (y0 <= fy && y1 > fy) || (y1 <= fy && y0 > fy) {
                    let t = (fy - y0) / (y1 - y0);
                    xs.push(x0 + t * (x1 - x0));
                }
            }
            xs.sort_by(|a, b| a.total_cmp(b));
            for &[x0, x1] in xs.as_chunks::<2>().0 {
                let x_start = (x0.ceil() as i64).max(0);
                let x_end = (x1.floor() as i64).min(self.width as i64 - 1);
                for x in x_start..=x_end {
                    self.put_pixel(x, y, color);
                }
            }
        }
    }

    fn paint_rect(&mut self, x: f64, y: f64, w: f64, h: f64, color: Rgba) {
        let x0 = x.min(x + w).round() as i64;
        let y0 = y.min(y + h).round() as i64;
        let x1 = x.max(x + w).round() as i64;
        let y1 = y.max(y + h).round() as i64;

        let cx0 = x0.max(0);
        let cy0 = y0.max(0);
        let cx1 = x1.min(self.width as i64);
        let cy1 = y1.min(self.height as i64);

        for py in cy0..cy1 {
            for px in cx0..cx1 {
                self.put_pixel(px, py, color);
            }
        }
    }

    fn put_pixel(&mut self, x: i64, y: i64, color: Rgba) {
        if x < 0 || y < 0 || x >= self.width as i64 || y >= self.height as i64 {
            return;
        }
        let idx = ((y as usize) * (self.width as usize) + (x as usize)) * 4;
        self.pixels[idx] = color.r;
        self.pixels[idx + 1] = color.g;
        self.pixels[idx + 2] = color.b;
        self.pixels[idx + 3] = color.a;
    }

    fn draw_line(&mut self, mut x0: i64, mut y0: i64, x1: i64, y1: i64, color: Rgba) {
        let dx = (x1 - x0).abs();
        let sx = if x0 < x1 { 1 } else { -1 };
        let dy = -(y1 - y0).abs();
        let sy = if y0 < y1 { 1 } else { -1 };
        let mut err = dx + dy;
        loop {
            self.put_pixel(x0, y0, color);
            if x0 == x1 && y0 == y1 {
                break;
            }
            let e2 = 2 * err;
            if e2 >= dy {
                err += dy;
                x0 += sx;
            }
            if e2 <= dx {
                err += dx;
                y0 += sy;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fill_and_clear_rect() {
        let mut ctx = CanvasRenderingContext2D::new(10, 10);
        ctx.set_fill_style("#ff0000");
        ctx.fill_rect(2.0, 2.0, 4.0, 4.0);
        assert_eq!(
            ctx.pixel_at(3, 3),
            Some(Rgba {
                r: 255,
                g: 0,
                b: 0,
                a: 255
            })
        );
        assert_eq!(ctx.pixel_at(0, 0), Some(Rgba::TRANSPARENT));

        ctx.clear_rect(3.0, 3.0, 2.0, 2.0);
        assert_eq!(ctx.pixel_at(3, 3), Some(Rgba::TRANSPARENT));
    }

    #[test]
    fn stroke_rect_draws_outline() {
        let mut ctx = CanvasRenderingContext2D::new(8, 8);
        ctx.set_stroke_style("blue");
        ctx.stroke_rect(1.0, 1.0, 4.0, 4.0);
        assert_eq!(
            ctx.pixel_at(1, 1),
            Some(Rgba {
                r: 0,
                g: 0,
                b: 255,
                a: 255
            })
        );
        assert_eq!(ctx.pixel_at(2, 2), Some(Rgba::TRANSPARENT));
    }

    #[test]
    fn path_move_line_stroke_and_fill() {
        let mut ctx = CanvasRenderingContext2D::new(10, 10);
        ctx.set_stroke_style("#00ff00");
        ctx.begin_path();
        ctx.move_to(1.0, 1.0);
        ctx.line_to(5.0, 1.0);
        ctx.stroke();
        assert_eq!(
            ctx.pixel_at(3, 1),
            Some(Rgba {
                r: 0,
                g: 255,
                b: 0,
                a: 255
            })
        );

        ctx.set_fill_style("rgba(255, 255, 0, 1.0)");
        ctx.begin_path();
        ctx.move_to(2.0, 2.0);
        ctx.line_to(7.0, 2.0);
        ctx.line_to(7.0, 7.0);
        ctx.line_to(2.0, 7.0);
        ctx.fill();
        assert_eq!(
            ctx.pixel_at(4, 4),
            Some(Rgba {
                r: 255,
                g: 255,
                b: 0,
                a: 255
            })
        );
    }

    #[test]
    fn arc_strokes_circle_points() {
        let mut ctx = CanvasRenderingContext2D::new(20, 20);
        ctx.set_stroke_style("white");
        ctx.begin_path();
        ctx.arc(10.0, 10.0, 5.0, 0.0, TAU, false);
        ctx.stroke();
        assert_eq!(
            ctx.pixel_at(15, 10),
            Some(Rgba {
                r: 255,
                g: 255,
                b: 255,
                a: 255
            })
        );
    }
}
