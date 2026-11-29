//! Real TrueType font loading and glyph metrics powered by `fontdue`.
//!
//! `FontSet` loads the system DejaVu font family from `/usr/share/fonts/truetype/dejavu/`
//! and exposes both metric queries (used during layout) and direct `&fontdue::Font`
//! access (used by `crates/paint`) so line wrapping matches rasterization pixel-for-pixel.

use std::path::Path;
use std::sync::OnceLock;

use css::{FontFamily, FontStyle, InheritedStyle};
use fontdue::{Font, FontSettings};

pub use fontdue;

/// Directory containing system DejaVu TrueType fonts on Linux.
pub const DEJAVU_FONT_DIR: &str = "/usr/share/fonts/truetype/dejavu";

/// Compact font face identifier shared between `crates/layout` and `crates/paint`.
#[repr(u8)]
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash)]
pub enum FontId {
    #[default]
    SansRegular = 0,
    SansBold = 1,
    SansItalic = 2,
    SansBoldItalic = 3,
    SerifRegular = 4,
    SerifBold = 5,
    SerifItalic = 6,
    SerifBoldItalic = 7,
    MonoRegular = 8,
    MonoBold = 9,
    MonoItalic = 10,
    MonoBoldItalic = 11,
}

impl FontId {
    pub const COUNT: usize = 12;

    #[inline]
    pub const fn index(self) -> usize {
        self as usize
    }

    /// Maps CSS `(font_family, bold, italic)` to a concrete `FontId`.
    #[inline]
    pub const fn from_style(family: FontFamily, bold: bool, italic: bool) -> Self {
        match (family, bold, italic) {
            (FontFamily::Sans, false, false) => Self::SansRegular,
            (FontFamily::Sans, true, false) => Self::SansBold,
            (FontFamily::Sans, false, true) => Self::SansItalic,
            (FontFamily::Sans, true, true) => Self::SansBoldItalic,
            (FontFamily::Serif, false, false) => Self::SerifRegular,
            (FontFamily::Serif, true, false) => Self::SerifBold,
            (FontFamily::Serif, false, true) => Self::SerifItalic,
            (FontFamily::Serif, true, true) => Self::SerifBoldItalic,
            (FontFamily::Monospace, false, false) => Self::MonoRegular,
            (FontFamily::Monospace, true, false) => Self::MonoBold,
            (FontFamily::Monospace, false, true) => Self::MonoItalic,
            (FontFamily::Monospace, true, true) => Self::MonoBoldItalic,
        }
    }

    /// Maps an `InheritedStyle` directly to a `FontId`.
    #[inline]
    pub const fn from_inherited(style: &InheritedStyle) -> Self {
        Self::from_style(
            style.font_family,
            style.is_bold(),
            matches!(style.font_style, FontStyle::Italic),
        )
    }

    /// Expected filename inside `DEJAVU_FONT_DIR`.
    pub const fn filename(self) -> &'static str {
        match self {
            Self::SansRegular => "DejaVuSans.ttf",
            Self::SansBold => "DejaVuSans-Bold.ttf",
            Self::SansItalic => "DejaVuSans-Oblique.ttf",
            Self::SansBoldItalic => "DejaVuSans-BoldOblique.ttf",
            Self::SerifRegular => "DejaVuSerif.ttf",
            Self::SerifBold => "DejaVuSerif-Bold.ttf",
            Self::SerifItalic => "DejaVuSerif-Italic.ttf",
            Self::SerifBoldItalic => "DejaVuSerif-BoldItalic.ttf",
            Self::MonoRegular => "DejaVuSansMono.ttf",
            Self::MonoBold => "DejaVuSansMono-Bold.ttf",
            Self::MonoItalic => "DejaVuSansMono-Oblique.ttf",
            Self::MonoBoldItalic => "DejaVuSansMono-BoldOblique.ttf",
        }
    }

    /// Fallback `FontId` if a bold/italic face is unavailable.
    pub const fn fallback(self) -> Self {
        match self {
            Self::SansBold | Self::SansItalic | Self::SansBoldItalic => Self::SansRegular,
            Self::SerifBold | Self::SerifItalic | Self::SerifBoldItalic => Self::SerifRegular,
            Self::MonoBold | Self::MonoItalic | Self::MonoBoldItalic => Self::MonoRegular,
            Self::SerifRegular | Self::MonoRegular => Self::SansRegular,
            Self::SansRegular => Self::SansRegular,
        }
    }
}

/// Vertical line metrics for a font at a given pixel size.
#[derive(Copy, Clone, Debug, PartialEq)]
pub struct FontMetrics {
    pub ascent: f32,
    pub descent: f32,
    pub line_gap: f32,
    pub new_line_size: f32,
}

/// Collection of loaded `fontdue::Font` faces shared across layout and paint.
pub struct FontSet {
    fonts: [Option<Font>; FontId::COUNT],
}

static GLOBAL_FONT_SET: OnceLock<FontSet> = OnceLock::new();

impl FontSet {
    /// Returns a process-global `FontSet` loaded once from system DejaVu fonts.
    pub fn global() -> &'static FontSet {
        GLOBAL_FONT_SET.get_or_init(FontSet::load_system)
    }

    /// Loads system DejaVu fonts from `/usr/share/fonts/truetype/dejavu/`.
    pub fn load_system() -> Self {
        Self::load_from_dir(Path::new(DEJAVU_FONT_DIR))
    }

    /// Loads DejaVu fonts from a custom directory.
    pub fn load_from_dir(dir: &Path) -> Self {
        const ALL: [FontId; FontId::COUNT] = [
            FontId::SansRegular,
            FontId::SansBold,
            FontId::SansItalic,
            FontId::SansBoldItalic,
            FontId::SerifRegular,
            FontId::SerifBold,
            FontId::SerifItalic,
            FontId::SerifBoldItalic,
            FontId::MonoRegular,
            FontId::MonoBold,
            FontId::MonoItalic,
            FontId::MonoBoldItalic,
        ];

        let mut fonts: [Option<Font>; FontId::COUNT] = std::array::from_fn(|_| None);
        for id in ALL {
            let path = dir.join(id.filename());
            if let Ok(bytes) = std::fs::read(&path)
                && let Ok(font) = Font::from_bytes(bytes, FontSettings::default())
            {
                fonts[id.index()] = Some(font);
            }
        }
        Self { fonts }
    }

    /// Returns `true` if at least the primary sans font was loaded from disk.
    #[inline]
    pub fn has_loaded_fonts(&self) -> bool {
        self.fonts[FontId::SansRegular.index()].is_some()
    }

    /// Returns the loaded `fontdue::Font` for `id`, falling back to its regular/sans face.
    #[inline]
    pub fn font(&self, id: FontId) -> Option<&Font> {
        if let Some(f) = &self.fonts[id.index()] {
            return Some(f);
        }
        let fb = id.fallback();
        if let Some(f) = &self.fonts[fb.index()] {
            return Some(f);
        }
        self.fonts[FontId::SansRegular.index()].as_ref()
    }

    /// Returns the horizontal advance width of a single character in CSS pixels.
    #[inline]
    pub fn char_advance(&self, id: FontId, ch: char, px: f32) -> f32 {
        let px = px.max(1.0);
        if let Some(font) = self.font(id) {
            font.metrics(ch, px).advance_width
        } else {
            // Deterministic fallback when no system TTF fonts are installed.
            let factor = match id {
                FontId::MonoRegular
                | FontId::MonoBold
                | FontId::MonoItalic
                | FontId::MonoBoldItalic => 0.6,
                _ => {
                    if ch == ' ' {
                        0.32
                    } else if ch.is_ascii_uppercase() {
                        0.68
                    } else {
                        0.55
                    }
                }
            };
            px * factor
        }
    }

    /// Measures the exact horizontal advance width of `text` in CSS pixels.
    pub fn measure_text(&self, id: FontId, text: &str, px: f32) -> f32 {
        if text.is_empty() {
            return 0.0;
        }
        let px = px.max(1.0);
        if let Some(font) = self.font(id) {
            let mut width = 0.0f32;
            for ch in text.chars() {
                width += font.metrics(ch, px).advance_width;
            }
            width
        } else {
            text.chars().map(|ch| self.char_advance(id, ch, px)).sum()
        }
    }

    /// Returns vertical line metrics (`ascent`, `descent`, `line_gap`, `new_line_size`).
    pub fn line_metrics(&self, id: FontId, px: f32) -> FontMetrics {
        let px = px.max(1.0);
        if let Some(font) = self.font(id)
            && let Some(lm) = font.horizontal_line_metrics(px)
        {
            return FontMetrics {
                ascent: lm.ascent,
                descent: lm.descent,
                line_gap: lm.line_gap,
                new_line_size: lm.new_line_size,
            };
        }
        FontMetrics {
            ascent: px * 0.8,
            descent: -px * 0.2,
            line_gap: px * 0.2,
            new_line_size: px * 1.2,
        }
    }

    /// Computes the baseline offset from the top of a line box of height `line_height`.
    #[inline]
    pub fn baseline_offset(&self, id: FontId, px: f32, line_height: f32) -> f32 {
        let lm = self.line_metrics(id, px);
        let glyph_h = (lm.ascent - lm.descent).max(px);
        let leading = (line_height - glyph_h).max(0.0);
        leading * 0.5 + lm.ascent
    }
}
