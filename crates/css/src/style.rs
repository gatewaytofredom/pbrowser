//! Cache-line-aligned computed style structs (`InheritedStyle`, `BoxStyle`), `StyleTable`,
//! and styling telemetry (`StyleStats`).

use std::collections::HashMap;
use std::sync::Arc;

use core_arena::NodeId;

use crate::properties::{GridLineSpec, PropertyValue};

/// RGBA color stored in 4 bytes (`#[repr(C)]`).
#[repr(C)]
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct Color {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub a: u8,
}

impl Color {
    pub const TRANSPARENT: Color = Color { r: 0, g: 0, b: 0, a: 0 };
    pub const BLACK: Color = Color { r: 0, g: 0, b: 0, a: 255 };
    pub const WHITE: Color = Color { r: 255, g: 255, b: 255, a: 255 };
    pub const LINK_BLUE: Color = Color { r: 0, g: 0, b: 238, a: 255 };
    pub const VISITED_PURPLE: Color = Color { r: 85, g: 26, b: 139, a: 255 };
    pub const GRAY: Color = Color { r: 128, g: 128, b: 128, a: 255 };
    pub const LIGHT_GRAY: Color = Color { r: 211, g: 211, b: 211, a: 255 };
    pub const DARK_GRAY: Color = Color { r: 64, g: 64, b: 64, a: 255 };

    #[inline]
    pub const fn rgba(r: u8, g: u8, b: u8, a: u8) -> Self {
        Self { r, g, b, a }
    }

    #[inline]
    pub const fn rgb(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b, a: 255 }
    }

    #[inline]
    pub const fn is_transparent(self) -> bool {
        self.a == 0
    }

    /// Packs color as `0xAARRGGBB` (useful for `0x00RRGGBB` / ARGB framebuffers).
    #[inline]
    pub const fn to_argb_u32(self) -> u32 {
        ((self.a as u32) << 24) | ((self.r as u32) << 16) | ((self.g as u32) << 8) | (self.b as u32)
    }

    /// Packs color as `[r, g, b, a]`.
    #[inline]
    pub const fn to_rgba_bytes(self) -> [u8; 4] {
        [self.r, self.g, self.b, self.a]
    }
}

/// Compact 2-byte CSS length encoding for `BoxStyle` (`<= 64` bytes).
///
/// Encoding in `u16`:
/// - `0x7FFF`: `auto`
/// - `0x7FFE`: `none` (e.g. `max-width: none`)
/// - Bit 15 == `0` (and not `AUTO`/`NONE`): signed 15-bit fixed-point pixels in half-pixel steps
///   (`-8192.0 px` .. `+8190.5 px`, 0.5 px resolution).
/// - Bit 15 == `1`: signed 15-bit fixed-point percentage in tenths of a percent
///   (`-1638.4%` .. `+1638.3%`, 0.1% resolution).
#[repr(transparent)]
#[derive(Copy, Clone, Default, PartialEq, Eq, Hash)]
pub struct CompactLength(u16);

impl CompactLength {
    const PERCENT_BIT: u16 = 0x8000;
    const PAYLOAD_MASK: u16 = 0x7FFF;
    const SIGN_BIT: u16 = 0x4000;

    pub const ZERO: CompactLength = CompactLength(0);
    pub const AUTO: CompactLength = CompactLength(0x7FFF);
    pub const NONE: CompactLength = CompactLength(0x7FFE);

    /// Encodes a pixel value (clamped to `[-8192.0, 8190.5]` in 0.5 px increments).
    #[inline]
    pub fn px(val: f32) -> Self {
        if !val.is_finite() {
            return Self::ZERO;
        }
        let scaled = (val * 2.0).round().clamp(-16384.0, 16381.0) as i32;
        let raw = (scaled as u16) & Self::PAYLOAD_MASK;
        CompactLength(raw)
    }

    /// Encodes a percentage value (e.g. `50.0` for `50%`, clamped to `[-1638.4, 1638.3]` in 0.1% increments).
    #[inline]
    pub fn percent(val: f32) -> Self {
        if !val.is_finite() {
            return Self::ZERO;
        }
        let scaled = (val * 10.0).round().clamp(-16384.0, 16383.0) as i32;
        let raw = ((scaled as u16) & Self::PAYLOAD_MASK) | Self::PERCENT_BIT;
        CompactLength(raw)
    }

    #[inline]
    pub const fn is_auto(self) -> bool {
        self.0 == Self::AUTO.0
    }

    #[inline]
    pub const fn is_none(self) -> bool {
        self.0 == Self::NONE.0
    }

    #[inline]
    pub const fn is_percent(self) -> bool {
        (self.0 & Self::PERCENT_BIT) != 0
    }

    #[inline]
    pub const fn is_px(self) -> bool {
        !self.is_percent() && !self.is_auto() && !self.is_none()
    }

    #[inline]
    pub const fn is_zero(self) -> bool {
        self.0 == 0 || self.0 == Self::PERCENT_BIT
    }

    #[inline]
    const fn decode_i15(bits: u16) -> i16 {
        let masked = bits & Self::PAYLOAD_MASK;
        if (masked & Self::SIGN_BIT) != 0 {
            (masked | 0x8000) as i16
        } else {
            masked as i16
        }
    }

    /// Returns the raw pixel value if this is a pixel length.
    #[inline]
    pub fn to_px_raw(self) -> Option<f32> {
        if self.is_px() {
            Some(Self::decode_i15(self.0) as f32 * 0.5)
        } else {
            None
        }
    }

    /// Returns the raw percentage value (e.g. `50.0` for `50%`) if this is a percentage.
    #[inline]
    pub fn to_percent_raw(self) -> Option<f32> {
        if self.is_percent() {
            Some(Self::decode_i15(self.0) as f32 * 0.1)
        } else {
            None
        }
    }

    /// Resolves this length against `basis` (containing block size in px).
    /// Returns `None` for `auto` or `none`.
    #[inline]
    pub fn resolve(self, basis: f32) -> Option<f32> {
        if self.is_auto() || self.is_none() {
            None
        } else if self.is_percent() {
            Some(Self::decode_i15(self.0) as f32 * 0.001 * basis)
        } else {
            Some(Self::decode_i15(self.0) as f32 * 0.5)
        }
    }

    /// Resolves this length against `basis`, returning `0.0` for `auto` or `none`.
    #[inline]
    pub fn resolve_or_zero(self, basis: f32) -> f32 {
        self.resolve(basis).unwrap_or(0.0)
    }
}

impl std::fmt::Debug for CompactLength {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.is_auto() {
            write!(f, "Auto")
        } else if self.is_none() {
            write!(f, "None")
        } else if let Some(p) = self.to_percent_raw() {
            write!(f, "{p}%")
        } else if let Some(px) = self.to_px_raw() {
            write!(f, "{px}px")
        } else {
            write!(f, "CompactLength({})", self.0)
        }
    }
}

#[repr(u8)]
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash)]
pub enum Display {
    #[default]
    Inline = 0,
    Block = 1,
    InlineBlock = 2,
    None = 3,
    ListItem = 4,
    Table = 5,
    TableRow = 6,
    TableCell = 7,
    TableRowGroup = 8,
    TableHeaderGroup = 9,
    TableFooterGroup = 10,
    Flex = 11,
    InlineFlex = 12,
    Grid = 13,
    InlineGrid = 14,
    Contents = 15,
}

#[repr(u8)]
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash)]
pub enum FontFamily {
    #[default]
    Sans = 0,
    Serif = 1,
    Monospace = 2,
    /// The Ahem test font (bundled), used by the W3C CSS test suites for exact glyph boxes.
    Ahem = 3,
}

#[repr(u8)]
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash)]
pub enum FontStyle {
    #[default]
    Normal = 0,
    Italic = 1,
}

#[repr(u8)]
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash)]
pub enum TextAlign {
    #[default]
    Left = 0,
    Right = 1,
    Center = 2,
    Justify = 3,
}

#[repr(u8)]
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash)]
pub enum TextDecoration {
    #[default]
    None = 0,
    Underline = 1,
    LineThrough = 2,
    Overline = 3,
}

/// CSS `text-transform` (inherited).
#[repr(u8)]
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash)]
pub enum TextTransform {
    #[default]
    None = 0,
    Uppercase = 1,
    Lowercase = 2,
    Capitalize = 3,
}

#[repr(u8)]
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash)]
pub enum WhiteSpace {
    #[default]
    Normal = 0,
    Pre = 1,
    NoWrap = 2,
    PreWrap = 3,
}

#[repr(u8)]
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash)]
pub enum VerticalAlign {
    #[default]
    Baseline = 0,
    Top = 1,
    Middle = 2,
    Bottom = 3,
    Sub = 4,
    Super = 5,
}

#[repr(u8)]
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash)]
pub enum ListStyleType {
    #[default]
    Disc = 0,
    None = 1,
    Circle = 2,
    Square = 3,
    Decimal = 4,
}

#[repr(u8)]
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash)]
pub enum BorderStyle {
    #[default]
    None = 0,
    Solid = 1,
    Dashed = 2,
    Dotted = 3,
    Double = 4,
    Groove = 5,
    Ridge = 6,
    Inset = 7,
    Outset = 8,
    Hidden = 9,
}

impl BorderStyle {
    #[inline]
    pub const fn is_visible(self) -> bool {
        !matches!(self, BorderStyle::None | BorderStyle::Hidden)
    }
}

#[repr(u8)]
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash)]
pub enum BorderCollapse {
    #[default]
    Separate = 0,
    Collapse = 1,
}

#[repr(u8)]
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash)]
pub enum Overflow {
    #[default]
    Visible = 0,
    Hidden = 1,
    Scroll = 2,
    Auto = 3,
}

#[repr(u8)]
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash)]
pub enum Visibility {
    #[default]
    Visible = 0,
    Hidden = 1,
}

#[repr(u8)]
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash)]
pub enum Float {
    #[default]
    None = 0,
    Left = 1,
    Right = 2,
}

#[repr(u8)]
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash)]
pub enum Clear {
    #[default]
    None = 0,
    Left = 1,
    Right = 2,
    Both = 3,
}

#[repr(u8)]
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash)]
pub enum BoxSizing {
    #[default]
    ContentBox = 0,
    BorderBox = 1,
}

#[repr(u8)]
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash)]
pub enum Position {
    #[default]
    Static = 0,
    Relative = 1,
    Absolute = 2,
    Fixed = 3,
    Sticky = 4,
}

#[repr(u8)]
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash)]
pub enum FlexDirection {
    #[default]
    Row = 0,
    RowReverse = 1,
    Column = 2,
    ColumnReverse = 3,
}

impl FlexDirection {
    #[inline]
    pub const fn is_row(self) -> bool {
        matches!(self, FlexDirection::Row | FlexDirection::RowReverse)
    }

    #[inline]
    pub const fn is_reverse(self) -> bool {
        matches!(self, FlexDirection::RowReverse | FlexDirection::ColumnReverse)
    }
}

#[repr(u8)]
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash)]
pub enum FlexWrap {
    #[default]
    NoWrap = 0,
    Wrap = 1,
    WrapReverse = 2,
}

#[repr(u8)]
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash)]
pub enum JustifyContent {
    #[default]
    FlexStart = 0,
    FlexEnd = 1,
    Center = 2,
    SpaceBetween = 3,
    SpaceAround = 4,
    SpaceEvenly = 5,
}

#[repr(u8)]
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash)]
pub enum AlignItems {
    #[default]
    Stretch = 0,
    FlexStart = 1,
    FlexEnd = 2,
    Center = 3,
    Baseline = 4,
}

/// Computed CSS `align-content` property for flex and grid containers.
#[repr(u8)]
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash)]
pub enum AlignContent {
    #[default]
    Normal = 0,
    Stretch = 1,
    FlexStart = 2,
    FlexEnd = 3,
    Center = 4,
    SpaceBetween = 5,
    SpaceAround = 6,
    SpaceEvenly = 7,
}

/// Computed CSS `align-self` (and `justify-self`) item alignment override.
#[repr(u8)]
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash)]
pub enum AlignSelf {
    #[default]
    Auto = 0,
    Normal = 1,
    Stretch = 2,
    FlexStart = 3,
    FlexEnd = 4,
    Center = 5,
    Baseline = 6,
}

impl AlignSelf {
    /// Resolves `auto` against the parent container's `align-items` / `justify-items`.
    #[inline]
    pub const fn resolve(self, container: AlignItems) -> AlignItems {
        match self {
            AlignSelf::Auto => container,
            AlignSelf::Normal | AlignSelf::Stretch => AlignItems::Stretch,
            AlignSelf::FlexStart => AlignItems::FlexStart,
            AlignSelf::FlexEnd => AlignItems::FlexEnd,
            AlignSelf::Center => AlignItems::Center,
            AlignSelf::Baseline => AlignItems::Baseline,
        }
    }
}

/// Computed CSS `justify-self` item alignment override.
pub type JustifySelf = AlignSelf;

/// Computed CSS `justify-items` alignment for grid/block containers.
#[repr(u8)]
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash)]
pub enum JustifyItems {
    #[default]
    Normal = 0,
    Stretch = 1,
    FlexStart = 2,
    FlexEnd = 3,
    Center = 4,
    Baseline = 5,
}

impl JustifyItems {
    /// Converts `JustifyItems` to the equivalent `AlignItems` value (`Normal` maps to `Stretch`).
    #[inline]
    pub const fn to_align_items(self) -> AlignItems {
        match self {
            JustifyItems::Normal | JustifyItems::Stretch => AlignItems::Stretch,
            JustifyItems::FlexStart => AlignItems::FlexStart,
            JustifyItems::FlexEnd => AlignItems::FlexEnd,
            JustifyItems::Center => AlignItems::Center,
            JustifyItems::Baseline => AlignItems::Baseline,
        }
    }
}

/// Sparse side-table entry for CSS Box Alignment Level 3 properties
/// (`align-self`, `justify-self`, `justify-items`, `align-content`),
/// keeping `BoxStyle <= 64` bytes.
#[repr(C)]
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct BoxAlignmentStyle {
    pub align_self: AlignSelf,
    pub justify_self: JustifySelf,
    pub justify_items: JustifyItems,
    pub align_content: AlignContent,
}

/// Flex container and flex item properties stored in a compact side-table on `StyleTable`
/// so `BoxStyle` stays `<= 64` bytes.
#[repr(C)]
#[derive(Copy, Clone, Debug, PartialEq)]
pub struct FlexStyle {
    pub direction: FlexDirection,
    pub wrap: FlexWrap,
    pub justify_content: JustifyContent,
    pub align_items: AlignItems,
    pub flex_basis: CompactLength,
    pub row_gap: CompactLength,
    pub column_gap: CompactLength,
    pub flex_grow: f32,
    pub flex_shrink: f32,
}

impl Default for FlexStyle {
    fn default() -> Self {
        Self {
            direction: FlexDirection::Row,
            wrap: FlexWrap::NoWrap,
            justify_content: JustifyContent::FlexStart,
            align_items: AlignItems::Stretch,
            flex_basis: CompactLength::AUTO,
            row_gap: CompactLength::ZERO,
            column_gap: CompactLength::ZERO,
            flex_grow: 0.0,
            flex_shrink: 1.0,
        }
    }
}

/// Positioned box offsets (`top`, `right`, `bottom`, `left`) stored in a compact side-table
/// on `StyleTable` so `BoxStyle` stays `<= 64` bytes.
#[repr(C)]
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct InsetStyle {
    /// `[top, right, bottom, left]` offsets (`CompactLength::AUTO` by default).
    pub offsets: [CompactLength; 4],
}

impl Default for InsetStyle {
    fn default() -> Self {
        Self {
            offsets: [CompactLength::AUTO; 4],
        }
    }
}

impl InsetStyle {
    #[inline]
    pub const fn top(&self) -> CompactLength {
        self.offsets[BoxStyle::TOP]
    }

    #[inline]
    pub const fn right(&self) -> CompactLength {
        self.offsets[BoxStyle::RIGHT]
    }

    #[inline]
    pub const fn bottom(&self) -> CompactLength {
        self.offsets[BoxStyle::BOTTOM]
    }

    #[inline]
    pub const fn left(&self) -> CompactLength {
        self.offsets[BoxStyle::LEFT]
    }

    #[inline]
    pub const fn is_all_auto(&self) -> bool {
        self.offsets[0].is_auto()
            && self.offsets[1].is_auto()
            && self.offsets[2].is_auto()
            && self.offsets[3].is_auto()
    }
}

/// 2D translation transform stored in a sparse side-table on `StyleTable`
/// so `InheritedStyle` (`<= 32` bytes) and `BoxStyle` (`<= 64` bytes) stay untouched.
#[repr(C)]
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct Transform2D {
    pub translate_x: CompactLength,
    pub translate_y: CompactLength,
}

impl Transform2D {
    #[inline]
    pub const fn is_identity(&self) -> bool {
        self.translate_x.is_zero() && self.translate_y.is_zero()
    }
}

/// Resolved CSS Grid track sizing definition (`grid-template-columns` / `grid-template-rows`).
#[derive(Copy, Clone, Debug, PartialEq)]
pub enum GridTrack {
    Px(f32),
    Percent(f32),
    Fr(f32),
    Auto,
    MinMax(f32, f32),
    MinContent,
    MaxContent,
}

/// CSS Grid container and grid item properties stored in a sparse side-table on `StyleTable`
/// so `BoxStyle` stays `<= 64` bytes.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct GridStyle {
    pub template_columns: Vec<GridTrack>,
    pub template_rows: Vec<GridTrack>,
    /// Named grid lines on container columns: `(line_name, 1-based line index)`.
    pub col_line_names: Vec<(Arc<str>, u16)>,
    /// Named grid lines on container rows: `(line_name, 1-based line index)`.
    pub row_line_names: Vec<(Arc<str>, u16)>,
    /// Named grid template rows (`grid-template-areas`), where `"."` denotes an empty cell.
    pub template_areas: Vec<Vec<String>>,
    /// Named grid area (`grid-area: pageContent`) for a grid item.
    pub area: Option<String>,
    pub column_start: Option<i16>,
    pub column_end: Option<i16>,
    pub row_start: Option<i16>,
    pub row_end: Option<i16>,
    /// Unresolved grid line placement specs (supports `Named` / `SpanNamed` alongside numeric).
    pub column_start_spec: GridLineSpec,
    pub column_end_spec: GridLineSpec,
    pub row_start_spec: GridLineSpec,
    pub row_end_spec: GridLineSpec,
    pub column_gap: f32,
    pub row_gap: f32,
}

impl GridStyle {
    #[inline]
    pub fn is_default(&self) -> bool {
        self.template_columns.is_empty()
            && self.template_rows.is_empty()
            && self.col_line_names.is_empty()
            && self.row_line_names.is_empty()
            && self.template_areas.is_empty()
            && self.area.is_none()
            && self.column_start.is_none()
            && self.column_end.is_none()
            && self.row_start.is_none()
            && self.row_end.is_none()
            && self.column_start_spec == GridLineSpec::Auto
            && self.column_end_spec == GridLineSpec::Auto
            && self.row_start_spec == GridLineSpec::Auto
            && self.row_end_spec == GridLineSpec::Auto
            && self.column_gap == 0.0
            && self.row_gap == 0.0
    }
}

/// Inherited CSS properties per DOM node (`<= 32` bytes; actual size: 32 bytes).
#[repr(C)]
#[derive(Copy, Clone, Debug, PartialEq)]
pub struct InheritedStyle {
    /// Computed font size in CSS pixels (default `16.0`).
    pub font_size: f32,
    /// Computed line height in CSS pixels (default `19.2`, i.e., `1.2 * font_size`).
    pub line_height: f32,
    /// Foreground text color (default black).
    pub color: Color,
    /// Font weight (`100`..=`900`, `400` normal, `700` bold).
    pub font_weight: u16,
    /// Table `border-spacing` in quarter-pixels (initial `0`; UA sheet gives `<table>` `8` = `2.0px`).
    pub border_spacing_qpx: u16,
    /// Computed `letter-spacing` in CSS pixels (`0.0` = `normal`; em already resolved).
    pub letter_spacing: f32,
    /// Computed `text-indent` (px with em resolved, or a percentage of the containing block width).
    pub text_indent: CompactLength,
    pub font_family: FontFamily,
    pub font_style: FontStyle,
    pub text_align: TextAlign,
    pub text_decoration: TextDecoration,
    pub white_space: WhiteSpace,
    pub list_style_type: ListStyleType,
    pub visibility: Visibility,
    pub border_collapse: BorderCollapse,
    pub text_transform: TextTransform,
}

impl Default for InheritedStyle {
    fn default() -> Self {
        Self {
            font_size: 16.0,
            line_height: 19.2,
            color: Color::BLACK,
            font_weight: 400,
            border_spacing_qpx: 0, // initial value; the UA `table` rule sets 2px
            font_family: FontFamily::Serif,
            font_style: FontStyle::Normal,
            text_align: TextAlign::Left,
            text_decoration: TextDecoration::None,
            white_space: WhiteSpace::Normal,
            list_style_type: ListStyleType::Disc,
            visibility: Visibility::Visible,
            border_collapse: BorderCollapse::Separate,
            letter_spacing: 0.0,
            text_indent: CompactLength::ZERO,
            text_transform: TextTransform::None,
        }
    }
}

impl InheritedStyle {
    /// Returns `true` when `font_weight >= 600`.
    #[inline]
    pub const fn is_bold(&self) -> bool {
        self.font_weight >= 600
    }

    /// Returns `border-spacing` in CSS pixels.
    #[inline]
    pub fn border_spacing_px(&self) -> f32 {
        self.border_spacing_qpx as f32 * 0.25
    }
}

/// Non-inherited box/layout/paint properties per DOM node (`<= 64` bytes; actual size: 56 bytes).
///
/// Edge arrays follow CSS clockwise order: `[TOP, RIGHT, BOTTOM, LEFT]`.
#[repr(C)]
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct BoxStyle {
    pub width: CompactLength,
    pub min_width: CompactLength,
    pub max_width: CompactLength,
    pub height: CompactLength,
    pub min_height: CompactLength,
    pub max_height: CompactLength,
    /// `[top, right, bottom, left]` margins.
    pub margin: [CompactLength; 4],
    /// `[top, right, bottom, left]` paddings.
    pub padding: [CompactLength; 4],
    /// `[top, right, bottom, left]` border widths in quarter-pixels (`4` == `1.0px`).
    pub border_width_qpx: [u16; 4],
    pub background_color: Color,
    pub border_color: Color,
    /// `[top, right, bottom, left]` border styles.
    pub border_style: [BorderStyle; 4],
    pub display: Display,
    pub box_sizing: BoxSizing,
    pub overflow: Overflow,
    pub float: Float,
    pub vertical_align: VerticalAlign,
    pub position: Position,
    /// Per-corner border radii in whole CSS pixels (clamped `0..=255`), order: top-left,
    /// top-right, bottom-right, bottom-left.
    pub border_radius: [u8; 4],
    /// Opacity in `0..=255` (`255` == `1.0`).
    pub opacity: u8,
    /// Compact bitflags (`FLAG_CLIPPED_SR_ONLY`, etc.).
    pub extra_flags: u8,
    /// Extra stacking-context trigger bits (`STACK_*`): perspective, contain, clip-path, blend.
    pub stack_flags: u16,
    /// Table-related bits (`TABLE_*`): `display: table-caption`, `caption-side: bottom`.
    pub table_flags: u8,
}

impl Default for BoxStyle {
    fn default() -> Self {
        Self {
            width: CompactLength::AUTO,
            min_width: CompactLength::AUTO,
            max_width: CompactLength::NONE,
            height: CompactLength::AUTO,
            min_height: CompactLength::AUTO,
            max_height: CompactLength::NONE,
            margin: [CompactLength::ZERO; 4],
            padding: [CompactLength::ZERO; 4],
            // CSS 2.1 §8.5.2: the initial `border-width` is `medium` (3px); the computed width is
            // forced to 0 by `border_width_px` while the border style is `none`/`hidden`.
            border_width_qpx: [12; 4],
            background_color: Color::TRANSPARENT,
            border_color: Color::BLACK,
            border_style: [BorderStyle::None; 4],
            display: Display::Inline,
            box_sizing: BoxSizing::ContentBox,
            overflow: Overflow::Visible,
            float: Float::None,
            vertical_align: VerticalAlign::Baseline,
            position: Position::Static,
            border_radius: [0; 4],
            opacity: 255,
            extra_flags: 0,
            stack_flags: 0,
            table_flags: 0,
        }
    }
}

impl BoxStyle {
    pub const TOP: usize = 0;
    pub const RIGHT: usize = 1;
    pub const BOTTOM: usize = 2;
    pub const LEFT: usize = 3;

    /// Set when `clip: rect(...)` or `clip-path: inset(...)` collapses the painted area to <= 1px
    /// (screen-reader-only / visually-hidden controls).
    pub const FLAG_CLIPPED_SR_ONLY: u8 = 1 << 0;
    const CLEAR_SHIFT: u8 = 1;
    const CLEAR_MASK: u8 = 0b11 << Self::CLEAR_SHIFT;
    /// Set when a non-`none` CSS `transform` is specified (creates a stacking context).
    pub const FLAG_HAS_TRANSFORM: u8 = 1 << 3;
    /// `perspective != none`.
    pub const STACK_PERSPECTIVE: u16 = 1 << 0;
    /// `contain` includes `layout` or `paint`.
    pub const STACK_CONTAIN: u16 = 1 << 1;
    /// `clip-path != none`.
    pub const STACK_CLIP_PATH: u16 = 1 << 2;
    /// `isolation: isolate` or `mix-blend-mode != normal`.
    pub const STACK_BLEND: u16 = 1 << 3;
    pub const STACK_FILTER: u16 = 1 << 4;
    pub const STACK_WILL_CHANGE: u16 = 1 << 5;
    pub const STACK_MASK: u16 = 1 << 6;
    pub const STACK_ANIMATION: u16 = 1 << 7;
    pub const STACK_PRESERVE_3D: u16 = 1 << 8;
    /// Multicol container (`column-count`/`column-width` not `auto`); not a stacking trigger.
    pub const MULTICOL: u16 = 1 << 9;
    const OVERFLOW_X_SHIFT: u8 = 4;
    const OVERFLOW_X_MASK: u8 = 0b11 << Self::OVERFLOW_X_SHIFT;
    const OVERFLOW_Y_SHIFT: u8 = 6;
    const OVERFLOW_Y_MASK: u8 = 0b11 << Self::OVERFLOW_Y_SHIFT;

    #[inline]
    pub const fn is_clipped_sr_only(&self) -> bool {
        (self.extra_flags & Self::FLAG_CLIPPED_SR_ONLY) != 0
    }

    #[inline]
    pub fn set_clipped_sr_only(&mut self, clipped: bool) {
        if clipped {
            self.extra_flags |= Self::FLAG_CLIPPED_SR_ONLY;
        } else {
            self.extra_flags &= !Self::FLAG_CLIPPED_SR_ONLY;
        }
    }

    pub const TABLE_CAPTION: u8 = 1 << 0;
    pub const TABLE_CAPTION_BOTTOM: u8 = 1 << 1;
    pub const DISPLAY_FLOW_ROOT: u8 = 1 << 2;
    pub const TABLE_LAYOUT_FIXED: u8 = 1 << 3;

    #[inline]
    pub fn set_table_flag(&mut self, flag: u8, on: bool) {
        if on {
            self.table_flags |= flag;
        } else {
            self.table_flags &= !flag;
        }
    }

    /// `display: table-caption` (the `<caption>` element is detected by tag instead).
    #[inline]
    pub const fn is_table_caption(&self) -> bool {
        (self.table_flags & Self::TABLE_CAPTION) != 0
    }

    /// `display: flow-root` (a block box that establishes an independent block formatting context).
    #[inline]
    pub const fn is_flow_root(&self) -> bool {
        (self.table_flags & Self::DISPLAY_FLOW_ROOT) != 0
    }

    /// `table-layout: fixed`.
    #[inline]
    pub const fn is_table_layout_fixed(&self) -> bool {
        (self.table_flags & Self::TABLE_LAYOUT_FIXED) != 0
    }

    /// `caption-side: bottom`.
    #[inline]
    pub const fn caption_side_bottom(&self) -> bool {
        (self.table_flags & Self::TABLE_CAPTION_BOTTOM) != 0
    }

    #[inline]
    pub fn set_stack_flag(&mut self, flag: u16, on: bool) {
        if on {
            self.stack_flags |= flag;
        } else {
            self.stack_flags &= !flag;
        }
    }

    /// Properties other than `transform`/`opacity`/positioning that force a stacking context:
    /// `perspective`, `contain: layout|paint`, `clip-path`, `isolation: isolate`, `mix-blend-mode`.
    #[inline]
    pub const fn has_extra_stacking_trigger(&self) -> bool {
        let mut f = self.stack_flags & !Self::MULTICOL;
        // CSS Containment: `contain` does not apply to non-atomic inline boxes or
        // internal table boxes, so it creates no stacking context there.
        if matches!(
            self.display,
            Display::Inline
                | Display::TableRow
                | Display::TableRowGroup
                | Display::TableHeaderGroup
                | Display::TableFooterGroup
        ) {
            f &= !Self::STACK_CONTAIN;
        }
        f != 0
    }

    /// `true` for a multicol container (establishes an independent formatting context).
    #[inline]
    pub const fn is_multicol(&self) -> bool {
        (self.stack_flags & Self::MULTICOL) != 0
    }

    #[inline]
    pub const fn has_transform(&self) -> bool {
        (self.extra_flags & Self::FLAG_HAS_TRANSFORM) != 0
    }

    #[inline]
    pub fn set_has_transform(&mut self, has: bool) {
        if has {
            self.extra_flags |= Self::FLAG_HAS_TRANSFORM;
        } else {
            self.extra_flags &= !Self::FLAG_HAS_TRANSFORM;
        }
    }

    /// Returns the computed CSS `clear` value (bitpacked in `extra_flags` bits 1..=2).
    #[inline]
    pub const fn clear(&self) -> Clear {
        match (self.extra_flags & Self::CLEAR_MASK) >> Self::CLEAR_SHIFT {
            1 => Clear::Left,
            2 => Clear::Right,
            3 => Clear::Both,
            _ => Clear::None,
        }
    }

    /// Stores the computed CSS `clear` value in `extra_flags` without growing `BoxStyle`.
    #[inline]
    pub fn set_clear(&mut self, clear: Clear) {
        self.extra_flags =
            (self.extra_flags & !Self::CLEAR_MASK) | ((clear as u8) << Self::CLEAR_SHIFT);
    }

    #[inline]
    const fn decode_overflow(bits: u8) -> Overflow {
        match bits {
            1 => Overflow::Hidden,
            2 => Overflow::Scroll,
            3 => Overflow::Auto,
            _ => Overflow::Visible,
        }
    }

    /// Returns the computed CSS `overflow-x` value (bitpacked in `extra_flags` bits 4..=5).
    #[inline]
    pub const fn overflow_x(&self) -> Overflow {
        Self::decode_overflow((self.extra_flags & Self::OVERFLOW_X_MASK) >> Self::OVERFLOW_X_SHIFT)
    }

    /// Stores the computed CSS `overflow-x` value in `extra_flags` without growing `BoxStyle`.
    #[inline]
    pub fn set_overflow_x(&mut self, ov: Overflow) {
        self.extra_flags = (self.extra_flags & !Self::OVERFLOW_X_MASK)
            | ((ov as u8) << Self::OVERFLOW_X_SHIFT);
    }

    /// Returns the computed CSS `overflow-y` value (bitpacked in `extra_flags` bits 6..=7).
    #[inline]
    pub const fn overflow_y(&self) -> Overflow {
        Self::decode_overflow((self.extra_flags & Self::OVERFLOW_Y_MASK) >> Self::OVERFLOW_Y_SHIFT)
    }

    /// Stores the computed CSS `overflow-y` value in `extra_flags` without growing `BoxStyle`.
    #[inline]
    pub fn set_overflow_y(&mut self, ov: Overflow) {
        self.extra_flags = (self.extra_flags & !Self::OVERFLOW_Y_MASK)
            | ((ov as u8) << Self::OVERFLOW_Y_SHIFT);
    }

    #[inline]
    pub const fn is_flex_container(&self) -> bool {
        matches!(self.display, Display::Flex | Display::InlineFlex)
    }

    #[inline]
    pub const fn is_grid_container(&self) -> bool {
        matches!(self.display, Display::Grid | Display::InlineGrid)
    }

    #[inline]
    pub const fn is_out_of_flow_positioned(&self) -> bool {
        matches!(self.position, Position::Absolute | Position::Fixed)
    }

    #[inline]
    pub const fn establishes_containing_block(&self) -> bool {
        matches!(
            self.position,
            Position::Relative | Position::Absolute | Position::Fixed | Position::Sticky
        )
    }

    /// Computed border width in CSS pixels for `side` (`0.0` if border style is `None`/`Hidden`).
    #[inline]
    pub fn border_width_px(&self, side: usize) -> f32 {
        if self.border_style[side].is_visible() {
            self.border_width_qpx[side] as f32 * 0.25
        } else {
            0.0
        }
    }

    #[inline]
    pub fn border_top_px(&self) -> f32 {
        self.border_width_px(Self::TOP)
    }

    #[inline]
    pub fn border_right_px(&self) -> f32 {
        self.border_width_px(Self::RIGHT)
    }

    #[inline]
    pub fn border_bottom_px(&self) -> f32 {
        self.border_width_px(Self::BOTTOM)
    }

    #[inline]
    pub fn border_left_px(&self) -> f32 {
        self.border_width_px(Self::LEFT)
    }

    #[inline]
    pub fn has_visible_border(&self) -> bool {
        (0..4).any(|i| self.border_style[i].is_visible() && self.border_width_qpx[i] > 0)
    }

    #[inline]
    pub const fn margin_top(&self) -> CompactLength {
        self.margin[Self::TOP]
    }

    #[inline]
    pub const fn margin_right(&self) -> CompactLength {
        self.margin[Self::RIGHT]
    }

    #[inline]
    pub const fn margin_bottom(&self) -> CompactLength {
        self.margin[Self::BOTTOM]
    }

    #[inline]
    pub const fn margin_left(&self) -> CompactLength {
        self.margin[Self::LEFT]
    }

    #[inline]
    pub const fn padding_top(&self) -> CompactLength {
        self.padding[Self::TOP]
    }

    #[inline]
    pub const fn padding_right(&self) -> CompactLength {
        self.padding[Self::RIGHT]
    }

    #[inline]
    pub const fn padding_bottom(&self) -> CompactLength {
        self.padding[Self::BOTTOM]
    }

    #[inline]
    pub const fn padding_left(&self) -> CompactLength {
        self.padding[Self::LEFT]
    }

    #[inline]
    pub const fn is_none(&self) -> bool {
        matches!(self.display, Display::None)
    }

    #[inline]
    pub const fn is_contents(&self) -> bool {
        matches!(self.display, Display::Contents)
    }
}

/// Viewport dimensions used for `@media` queries and `vw`/`vh` length resolution.
#[derive(Copy, Clone, Debug, PartialEq)]
pub struct Viewport {
    pub width: f32,
    pub height: f32,
}

impl Default for Viewport {
    fn default() -> Self {
        Self {
            width: 1280.0,
            height: 800.0,
        }
    }
}

/// Telemetry returned alongside `StyleTable` for `--bench` reporting.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct StyleStats {
    pub bloom_checks: u64,
    pub bloom_rejects: u64,
    pub rules_compiled: usize,
    pub elements_styled: usize,
}

impl StyleStats {
    /// Fraction of bloom filter checks that rejected a candidate (`0.0..=1.0`).
    #[inline]
    pub fn bloom_reject_rate(&self) -> f64 {
        if self.bloom_checks == 0 {
            0.0
        } else {
            self.bloom_rejects as f64 / self.bloom_checks as f64
        }
    }
}

/// Winning `::first-letter` declarations for one block container. Layout re-applies them over the
/// inherited style of the element that actually holds the first letter (CSS pseudo-4: the letter
/// inherits from its innermost containing element, not necessarily the block).
#[derive(Clone, Debug)]
pub struct FirstLetterDecls {
    pub values: Vec<PropertyValue>,
    pub root_font_size: f32,
    pub viewport: Viewport,
}

/// Computed style and generated text for a `::before`, `::after` or `::first-letter` pseudo-element.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PseudoElementStyle {
    pub content: String,
    pub inherited: InheritedStyle,
    pub box_style: BoxStyle,
    /// `overflow-wrap` / `word-break` / `text-overflow` of the pseudo-element's own box.
    pub text_wrap: TextWrapStyle,
    pub insets: Option<InsetStyle>,
    pub background: Option<BackgroundStyle>,
    pub z_index: Option<i32>,
    pub flex: Option<FlexStyle>,
    pub box_alignment: Option<BoxAlignmentStyle>,
    pub transform: Option<Transform2D>,
}

/// CSS `background-repeat` mode.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub enum BackgroundRepeat {
    #[default]
    Repeat,
    RepeatX,
    RepeatY,
    NoRepeat,
    /// `space`: whole tiles spread evenly across the positioning area with gaps.
    Space,
    /// `round`: tiles stretched to fit a whole number of copies across the positioning area.
    Round,
}

/// Resolved CSS `background-size`.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub enum BackgroundSize {
    #[default]
    Auto,
    Cover,
    Contain,
    Explicit(CompactLength, CompactLength),
}

/// Resolved CSS `background-position` (`x`, `y`).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct BackgroundPosition {
    pub x: CompactLength,
    pub y: CompactLength,
}

impl Default for BackgroundPosition {
    fn default() -> Self {
        Self {
            x: CompactLength::ZERO,
            y: CompactLength::ZERO,
        }
    }
}

/// A single color stop in a CSS gradient.
#[derive(Copy, Clone, Debug, PartialEq)]
pub struct GradientStop {
    pub color: Color,
    pub position: Option<CompactLength>,
}

/// Resolved CSS `linear-gradient(...)` / `repeating-linear-gradient(...)`.
#[derive(Clone, Debug, PartialEq)]
pub struct LinearGradient {
    pub angle_deg: f32,
    pub repeating: bool,
    pub stops: Vec<GradientStop>,
}

/// Resolved CSS `radial-gradient(...)` / `repeating-radial-gradient(...)`.
#[derive(Clone, Debug, PartialEq)]
pub struct RadialGradient {
    pub cx: CompactLength,
    pub cy: CompactLength,
    pub is_circle: bool,
    pub repeating: bool,
    pub stops: Vec<GradientStop>,
}

/// Resolved CSS `background-image` layer.
#[derive(Clone, Debug, Default, PartialEq)]
pub enum BackgroundImage {
    #[default]
    None,
    Url(std::sync::Arc<str>),
    LinearGradient(LinearGradient),
    RadialGradient(RadialGradient),
}

/// Sparse side-table entry for `background-image`, `background-size`, `background-position`,
/// and `background-repeat` (keeps `BoxStyle <= 64` bytes).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct BackgroundStyle {
    pub image: BackgroundImage,
    pub size: BackgroundSize,
    pub position: BackgroundPosition,
    pub repeat: BackgroundRepeat,
    /// `background-clip: text` (glyph-masked backgrounds are not rasterized yet; painters
    /// must not fill the whole box with the image layer when this is set).
    pub clip_text: bool,
    /// `background-origin` box (the positioning area for `background-position` / `-size`).
    pub origin: BackgroundOrigin,
    /// Inset `[top, right, bottom, left]` from the border box to the positioning area, derived by
    /// the cascade from `origin` and the box's border and absolute padding widths.
    pub origin_inset: [f32; 4],
}

/// Computed `background-origin` keyword.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub enum BackgroundOrigin {
    BorderBox,
    #[default]
    PaddingBox,
    ContentBox,
}

/// Computed CSS `quotes` property (sparse side-table, keeps `InheritedStyle <= 32` bytes).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Quotes {
    #[default]
    Auto,
    None,
    Pairs(Vec<(String, String)>),
}

/// Computed CSS `text-underline-offset` property.
#[derive(Copy, Clone, Debug, Default, PartialEq)]
pub enum TextUnderlineOffset {
    #[default]
    Auto,
    Length(f32),
    Percent(f32),
}

/// Sparse side-table entry for `text-underline-offset` and `text-decoration` propagation.
#[derive(Copy, Clone, Debug, Default, PartialEq)]
pub struct TextDecorationStyle {
    pub underline_offset: TextUnderlineOffset,
    pub line: TextDecoration,
    pub color: Option<Color>,
}

/// Computed CSS `isolation` property.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub enum Isolation {
    #[default]
    Auto,
    Isolate,
}

/// Computed CSS `mix-blend-mode` property.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub enum MixBlendMode {
    #[default]
    Normal,
    Multiply,
    Screen,
    Overlay,
    Darken,
    Lighten,
    ColorDodge,
    ColorBurn,
    HardLight,
    SoftLight,
    Difference,
    Exclusion,
    Hue,
    Saturation,
    Color,
    Luminosity,
}

/// A single CSS `backdrop-filter` function.
#[derive(Copy, Clone, Debug, PartialEq)]
pub enum BackdropFilterFunc {
    Blur(f32),
    Brightness(f32),
    Contrast(f32),
    Opacity(f32),
    Grayscale(f32),
    Invert(f32),
    Sepia(f32),
    Saturate(f32),
}

/// Computed CSS `backdrop-filter` property.
#[derive(Clone, Debug, Default, PartialEq)]
pub enum BackdropFilter {
    #[default]
    None,
    List(Vec<BackdropFilterFunc>),
}

/// Computed CSS `empty-cells` property (`show` | `hide`).
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub enum EmptyCells {
    #[default]
    Show,
    Hide,
}

/// Sparse side-table entry for `isolation`, `mix-blend-mode`, and `backdrop-filter`
/// (keeps `BoxStyle <= 64` bytes).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CompositingStyle {
    pub isolation: Isolation,
    pub mix_blend_mode: MixBlendMode,
    pub backdrop_filter: BackdropFilter,
}

/// Computed CSS `overflow-wrap` / `word-wrap` property.
#[repr(u8)]
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash)]
pub enum OverflowWrap {
    #[default]
    Normal = 0,
    BreakWord = 1,
    Anywhere = 2,
}

/// Computed CSS `word-break` property.
#[repr(u8)]
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash)]
pub enum WordBreak {
    #[default]
    Normal = 0,
    BreakAll = 1,
    KeepAll = 2,
    BreakWord = 3,
}

/// Computed CSS `text-overflow` property.
#[repr(u8)]
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash)]
pub enum TextOverflow {
    #[default]
    Clip = 0,
    Ellipsis = 1,
}

/// Sparse side-table entry for `overflow-wrap`/`word-wrap`, `word-break`, and `text-overflow`
/// (keeps `InheritedStyle <= 32` bytes and `BoxStyle <= 64` bytes).
#[repr(C)]
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct TextWrapStyle {
    pub overflow_wrap: OverflowWrap,
    pub word_break: WordBreak,
    pub text_overflow: TextOverflow,
}

/// Sparse side-table entry for CSS `outline` (`outline-width`, `outline-style`,
/// `outline-color`, `outline-offset`), keeping `BoxStyle <= 64` bytes.
#[repr(C)]
#[derive(Copy, Clone, Debug, PartialEq)]
pub struct OutlineStyleData {
    pub width: f32,
    pub style: BorderStyle,
    pub color: Color,
    pub offset: f32,
}

impl Default for OutlineStyleData {
    fn default() -> Self {
        Self {
            width: 3.0,
            style: BorderStyle::None,
            color: Color::BLACK,
            offset: 0.0,
        }
    }
}

impl OutlineStyleData {
    /// Returns `true` when the outline has a visible style and positive width.
    #[inline]
    pub fn is_visible(&self) -> bool {
        self.style.is_visible() && self.width > 0.0
    }
}

/// Computed styles for every node in `DomArena`, indexed directly by `NodeId(u32)`.
#[derive(Clone, Debug, Default)]
pub struct StyleTable {
    pub inherited: Vec<InheritedStyle>,
    pub box_style: Vec<BoxStyle>,
    /// Sparse side-table for flex container/item properties (keeps `BoxStyle <= 64` bytes).
    pub flex_styles: HashMap<NodeId, FlexStyle>,
    /// Sparse side-table for CSS Grid container/item properties (keeps `BoxStyle <= 64` bytes).
    pub grid_styles: HashMap<NodeId, GridStyle>,
    /// Sparse side-table for positioned box `top`/`right`/`bottom`/`left` insets.
    pub insets: HashMap<NodeId, InsetStyle>,
    /// Sparse side-table for 2D transforms (`transform: translate*`).
    pub transforms: HashMap<NodeId, Transform2D>,
    /// Sparse side-table for CSS `z-index` (non-`auto` integer values only).
    pub z_indices: HashMap<NodeId, i32>,
    /// Sparse side-table for generated `::before` pseudo-elements.
    pub before_styles: HashMap<NodeId, PseudoElementStyle>,
    /// Sparse side-table for generated `::after` pseudo-elements.
    pub after_styles: HashMap<NodeId, PseudoElementStyle>,
    /// Sparse side-table for `::first-letter` styles, keyed by the originating block container.
    /// Only the style is carried (`content` is empty); layout splits the first letter out of the
    /// text it applies to.
    pub first_letter_styles: HashMap<NodeId, PseudoElementStyle>,
    /// Declarations behind `first_letter_styles`, for re-resolving the letter's inheritance.
    pub first_letter_decls: HashMap<NodeId, FirstLetterDecls>,
    /// Sparse side-table for `background-image` / `size` / `position` / `repeat`.
    pub backgrounds: HashMap<NodeId, BackgroundStyle>,
    /// Sparse side-table for CSS `quotes`.
    pub quotes: HashMap<NodeId, Quotes>,
    /// Sparse side-table for `text-underline-offset` and `text-decoration` propagation.
    pub text_decorations: HashMap<NodeId, TextDecorationStyle>,
    /// Sparse side-table for `isolation`, `mix-blend-mode`, and `backdrop-filter`.
    pub compositing: HashMap<NodeId, CompositingStyle>,
    /// Sparse side-table for `empty-cells: show | hide`.
    pub empty_cells: HashMap<NodeId, EmptyCells>,
    /// Sparse side-table for string `list-style-type` values (e.g. `"MMMM"`).
    pub list_style_strings: HashMap<NodeId, String>,
    /// Sparse side-table for CSS Box Alignment Level 3 properties
    /// (`align-self`, `justify-self`, `justify-items`, `align-content`).
    pub box_alignments: HashMap<NodeId, BoxAlignmentStyle>,
    /// Sparse side-table for text wrapping/overflow properties
    /// (`overflow-wrap`, `word-break`, `text-overflow`).
    pub text_wraps: HashMap<NodeId, TextWrapStyle>,
    /// Sparse side-table for CSS `outline` (`width`, `style`, `color`, `offset`).
    pub outlines: HashMap<NodeId, OutlineStyleData>,
    pub stats: StyleStats,
    pub(crate) cursors: HashMap<NodeId, &'static str>,
    pub(crate) color_schemes: HashMap<NodeId, &'static str>,
}

impl StyleTable {
    #[inline]
    pub fn new(
        inherited: Vec<InheritedStyle>,
        box_style: Vec<BoxStyle>,
        stats: StyleStats,
    ) -> Self {
        Self {
            inherited,
            box_style,
            flex_styles: HashMap::new(),
            grid_styles: HashMap::new(),
            insets: HashMap::new(),
            transforms: HashMap::new(),
            z_indices: HashMap::new(),
            before_styles: HashMap::new(),
            after_styles: HashMap::new(),
            first_letter_styles: HashMap::new(),
            first_letter_decls: HashMap::new(),
            backgrounds: HashMap::new(),
            quotes: HashMap::new(),
            text_decorations: HashMap::new(),
            compositing: HashMap::new(),
            empty_cells: HashMap::new(),
            list_style_strings: HashMap::new(),
            box_alignments: HashMap::new(),
            text_wraps: HashMap::new(),
            outlines: HashMap::new(),
            stats,
            cursors: HashMap::new(),
            color_schemes: HashMap::new(),
        }
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.inherited.len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.inherited.is_empty()
    }

    #[inline]
    pub fn inherited(&self, id: NodeId) -> &InheritedStyle {
        &self.inherited[id.index()]
    }

    #[inline]
    pub fn box_style(&self, id: NodeId) -> &BoxStyle {
        &self.box_style[id.index()]
    }

    #[inline]
    pub fn box_style_mut(&mut self, id: NodeId) -> &mut BoxStyle {
        &mut self.box_style[id.index()]
    }

    /// Returns the flex container/item properties for `id`, or defaults if none were set.
    #[inline]
    pub fn flex_style(&self, id: NodeId) -> FlexStyle {
        self.flex_styles.get(&id).copied().unwrap_or_default()
    }

    /// Stores non-default flex container/item properties for `id` in the sparse side-table.
    #[inline]
    pub fn set_flex_style(&mut self, id: NodeId, flex: FlexStyle) {
        if flex == FlexStyle::default() {
            self.flex_styles.remove(&id);
        } else {
            self.flex_styles.insert(id, flex);
        }
    }

    /// Returns the `quotes` value for `id`, or `Quotes::Auto` if unset.
    #[inline]
    pub fn quotes(&self, id: NodeId) -> &Quotes {
        self.quotes.get(&id).unwrap_or(&Quotes::Auto)
    }

    /// Stores non-default `quotes` for `id` in the sparse side-table.
    #[inline]
    pub fn set_quotes(&mut self, id: NodeId, quotes: Quotes) {
        if quotes == Quotes::Auto {
            self.quotes.remove(&id);
        } else {
            self.quotes.insert(id, quotes);
        }
    }

    /// Returns the `text-underline-offset` / `text-decoration` propagation style for `id`.
    #[inline]
    pub fn text_decoration_style(&self, id: NodeId) -> TextDecorationStyle {
        self.text_decorations.get(&id).copied().unwrap_or_default()
    }

    /// Stores non-default `text-underline-offset` / `text-decoration` propagation style for `id`.
    #[inline]
    pub fn set_text_decoration_style(&mut self, id: NodeId, td: TextDecorationStyle) {
        if td == TextDecorationStyle::default() {
            self.text_decorations.remove(&id);
        } else {
            self.text_decorations.insert(id, td);
        }
    }

    /// Returns the `isolation`, `mix-blend-mode`, and `backdrop-filter` style for `id`.
    #[inline]
    pub fn compositing_style(&self, id: NodeId) -> CompositingStyle {
        self.compositing.get(&id).cloned().unwrap_or_default()
    }

    /// Stores non-default compositing/blending properties for `id` in the sparse side-table.
    #[inline]
    pub fn set_compositing_style(&mut self, id: NodeId, c: CompositingStyle) {
        if c == CompositingStyle::default() {
            self.compositing.remove(&id);
        } else {
            self.compositing.insert(id, c);
        }
    }

    /// Returns the `empty-cells` value for `id` (`Show` by default).
    #[inline]
    pub fn empty_cells(&self, id: NodeId) -> EmptyCells {
        self.empty_cells.get(&id).copied().unwrap_or_default()
    }

    /// Stores non-default `empty-cells` for `id` in the sparse side-table.
    #[inline]
    pub fn set_empty_cells(&mut self, id: NodeId, ec: EmptyCells) {
        if ec == EmptyCells::default() {
            self.empty_cells.remove(&id);
        } else {
            self.empty_cells.insert(id, ec);
        }
    }

    /// Returns the string `list-style-type` for `id`, if any.
    #[inline]
    pub fn list_style_string(&self, id: NodeId) -> Option<&str> {
        self.list_style_strings.get(&id).map(String::as_str)
    }

    /// Stores or clears a string `list-style-type` for `id` in the sparse side-table.
    #[inline]
    pub fn set_list_style_string(&mut self, id: NodeId, s: Option<String>) {
        match s {
            Some(val) => {
                self.list_style_strings.insert(id, val);
            }
            None => {
                self.list_style_strings.remove(&id);
            }
        }
    }

    /// Returns the positioned box offsets (`top`/`right`/`bottom`/`left`) for `id`.
    #[inline]
    pub fn inset_style(&self, id: NodeId) -> InsetStyle {
        self.insets.get(&id).copied().unwrap_or_default()
    }

    /// Stores positioned box offsets for `id` in the sparse side-table.
    #[inline]
    pub fn set_inset_style(&mut self, id: NodeId, inset: InsetStyle) {
        if inset.is_all_auto() {
            self.insets.remove(&id);
        } else {
            self.insets.insert(id, inset);
        }
    }

    /// Returns the 2D transform for `id`, if a non-identity transform was set.
    #[inline]
    pub fn transform(&self, id: NodeId) -> Option<Transform2D> {
        self.transforms.get(&id).copied()
    }

    /// Stores a 2D transform for `id` in the sparse side-table.
    #[inline]
    pub fn set_transform(&mut self, id: NodeId, transform: Transform2D) {
        if transform.is_identity() {
            self.transforms.remove(&id);
        } else {
            self.transforms.insert(id, transform);
        }
    }

    /// Returns the CSS Grid container/item properties for `id`, if any were set.
    #[inline]
    pub fn grid_style(&self, id: NodeId) -> Option<&GridStyle> {
        self.grid_styles.get(&id)
    }

    /// Stores non-default CSS Grid container/item properties for `id` in the sparse side-table.
    #[inline]
    pub fn set_grid_style(&mut self, id: NodeId, grid: GridStyle) {
        if grid.is_default() {
            self.grid_styles.remove(&id);
        } else {
            self.grid_styles.insert(id, grid);
        }
    }

    /// Returns the computed `z-index` for `id`, or `None` if `auto`.
    #[inline]
    pub fn z_index(&self, id: NodeId) -> Option<i32> {
        self.z_indices.get(&id).copied()
    }

    /// Stores a `z-index` for `id` in the sparse side-table (`None` resets to `auto`).
    #[inline]
    pub fn set_z_index(&mut self, id: NodeId, z: Option<i32>) {
        match z {
            Some(v) => {
                self.z_indices.insert(id, v);
            }
            None => {
                self.z_indices.remove(&id);
            }
        }
    }

    /// Returns the generated `::before` pseudo-element style for `id`, if active.
    #[inline]
    pub fn before(&self, id: NodeId) -> Option<&PseudoElementStyle> {
        self.before_styles.get(&id)
    }

    /// Returns the generated `::after` pseudo-element style for `id`, if active.
    #[inline]
    pub fn after(&self, id: NodeId) -> Option<&PseudoElementStyle> {
        self.after_styles.get(&id)
    }

    /// Returns the `::first-letter` style originating at block container `id`, if any.
    #[inline]
    pub fn first_letter(&self, id: NodeId) -> Option<&PseudoElementStyle> {
        self.first_letter_styles.get(&id)
    }

    /// Inherited style of a `::first-letter` box whose letter sits in an element styled by
    /// `containing`: the block's `::first-letter` declarations applied over that element.
    pub fn first_letter_inherited(
        &self,
        owner: NodeId,
        containing: &InheritedStyle,
    ) -> Option<InheritedStyle> {
        let decls = self.first_letter_decls.get(&owner)?;
        Some(crate::cascade::resolve_first_letter_inherited(decls, *containing))
    }

    /// `true` when at least one `::first-letter` style exists in the document.
    #[inline]
    pub fn has_first_letters(&self) -> bool {
        !self.first_letter_styles.is_empty()
    }

    /// Returns the background-image/size/position/repeat style for `id`, if any.
    #[inline]
    pub fn background(&self, id: NodeId) -> Option<&BackgroundStyle> {
        self.backgrounds.get(&id)
    }

    /// Returns the CSS Box Alignment properties for `id`, or defaults if unset.
    #[inline]
    pub fn box_alignment(&self, id: NodeId) -> BoxAlignmentStyle {
        self.box_alignments.get(&id).copied().unwrap_or_default()
    }

    /// Stores non-default CSS Box Alignment properties for `id` in the sparse side-table.
    #[inline]
    pub fn set_box_alignment(&mut self, id: NodeId, align: BoxAlignmentStyle) {
        if align == BoxAlignmentStyle::default() {
            self.box_alignments.remove(&id);
        } else {
            self.box_alignments.insert(id, align);
        }
    }

    /// Returns the `overflow-wrap`/`word-break`/`text-overflow` properties for `id`, or defaults if unset.
    #[inline]
    pub fn text_wrap(&self, id: NodeId) -> TextWrapStyle {
        self.text_wraps.get(&id).copied().unwrap_or_default()
    }

    /// Stores non-default `overflow-wrap`/`word-break`/`text-overflow` properties for `id` in the sparse side-table.
    #[inline]
    pub fn set_text_wrap(&mut self, id: NodeId, tw: TextWrapStyle) {
        if tw == TextWrapStyle::default() {
            self.text_wraps.remove(&id);
        } else {
            self.text_wraps.insert(id, tw);
        }
    }

    /// Returns the `outline` properties for `id`, or defaults if unset.
    #[inline]
    pub fn outline(&self, id: NodeId) -> OutlineStyleData {
        self.outlines.get(&id).copied().unwrap_or_default()
    }

    /// Stores non-default `outline` properties for `id` in the sparse side-table.
    #[inline]
    pub fn set_outline(&mut self, id: NodeId, outline: OutlineStyleData) {
        if outline == OutlineStyleData::default() {
            self.outlines.remove(&id);
        } else {
            self.outlines.insert(id, outline);
        }
    }

    /// Returns a CSSOM-serialized computed style value for `prop` (kebab-case or camelCase)
    /// on node `id`, or an empty string if `id` is out of bounds or `prop` is unsupported.
    pub fn get_computed_prop(&self, id: NodeId, prop: &str) -> String {
        let idx = id.index();
        if idx >= self.inherited.len() || idx >= self.box_style.len() {
            return String::new();
        }
        let inh = &self.inherited[idx];
        let bx = &self.box_style[idx];
        let key = normalize_css_prop_name(prop);
        match key.as_str() {
            "display" => format_display(bx.display).to_string(),
            "position" => format_position(bx.position).to_string(),
            "visibility" => match inh.visibility {
                Visibility::Visible => "visible",
                Visibility::Hidden => "hidden",
            }
            .to_string(),
            "color" => format_css_color(inh.color),
            "background-color" => format_css_color(bx.background_color),
            "border-color" => format_css_color(bx.border_color),
            "opacity" => format_css_f32(bx.opacity as f32 / 255.0),
            "z-index" => self
                .z_index(id)
                .map(|z| z.to_string())
                .unwrap_or_else(|| "auto".to_string()),
            "font-size" => format!("{}px", format_css_f32(inh.font_size)),
            "line-height" => format!("{}px", format_css_f32(inh.line_height)),
            "font-weight" => inh.font_weight.to_string(),
            "font-family" => match inh.font_family {
                FontFamily::Sans => "sans-serif",
                FontFamily::Serif => "serif",
                FontFamily::Monospace => "monospace",
                FontFamily::Ahem => "Ahem",
            }
            .to_string(),
            "font-style" => match inh.font_style {
                FontStyle::Normal => "normal",
                FontStyle::Italic => "italic",
            }
            .to_string(),
            "text-align" => match inh.text_align {
                TextAlign::Left => "left",
                TextAlign::Right => "right",
                TextAlign::Center => "center",
                TextAlign::Justify => "justify",
            }
            .to_string(),
            "text-decoration" | "text-decoration-line" => match inh.text_decoration {
                TextDecoration::None => "none",
                TextDecoration::Underline => "underline",
                TextDecoration::LineThrough => "line-through",
                TextDecoration::Overline => "overline",
            }
            .to_string(),
            "white-space" => match inh.white_space {
                WhiteSpace::Normal => "normal",
                WhiteSpace::Pre => "pre",
                WhiteSpace::NoWrap => "nowrap",
                WhiteSpace::PreWrap => "pre-wrap",
            }
            .to_string(),
            "text-transform" => match inh.text_transform {
                TextTransform::None => "none",
                TextTransform::Uppercase => "uppercase",
                TextTransform::Lowercase => "lowercase",
                TextTransform::Capitalize => "capitalize",
            }
            .to_string(),
            "letter-spacing" => {
                if inh.letter_spacing == 0.0 {
                    "normal".to_string()
                } else {
                    format!("{}px", format_css_f32(inh.letter_spacing))
                }
            }
            "text-indent" => match (inh.text_indent.to_px_raw(), inh.text_indent.to_percent_raw()) {
                (Some(px), _) => format!("{}px", format_css_f32(px)),
                (None, Some(pct)) => format!("{}%", format_css_f32(pct)),
                _ => "0px".to_string(),
            },
            "box-sizing" => match bx.box_sizing {
                BoxSizing::ContentBox => "content-box",
                BoxSizing::BorderBox => "border-box",
            }
            .to_string(),
            "float" => match bx.float {
                Float::None => "none",
                Float::Left => "left",
                Float::Right => "right",
            }
            .to_string(),
            "clear" => match bx.clear() {
                Clear::None => "none",
                Clear::Left => "left",
                Clear::Right => "right",
                Clear::Both => "both",
            }
            .to_string(),
            "overflow" => format_overflow(bx.overflow).to_string(),
            "overflow-x" => format_overflow(bx.overflow_x()).to_string(),
            "overflow-y" => format_overflow(bx.overflow_y()).to_string(),
            "width" => format_compact_length(bx.width),
            "min-width" => format_compact_length(bx.min_width),
            "max-width" => format_compact_length(bx.max_width),
            "height" => format_compact_length(bx.height),
            "min-height" => format_compact_length(bx.min_height),
            "max-height" => format_compact_length(bx.max_height),
            "margin-top" => format_compact_length(bx.margin_top()),
            "margin-right" => format_compact_length(bx.margin_right()),
            "margin-bottom" => format_compact_length(bx.margin_bottom()),
            "margin-left" => format_compact_length(bx.margin_left()),
            "padding-top" => format_compact_length(bx.padding_top()),
            "padding-right" => format_compact_length(bx.padding_right()),
            "padding-bottom" => format_compact_length(bx.padding_bottom()),
            "padding-left" => format_compact_length(bx.padding_left()),
            "border-top-width" => format!("{}px", format_css_f32(bx.border_top_px())),
            "border-right-width" => format!("{}px", format_css_f32(bx.border_right_px())),
            "border-bottom-width" => format!("{}px", format_css_f32(bx.border_bottom_px())),
            "border-left-width" => format!("{}px", format_css_f32(bx.border_left_px())),
            "border-top-style" => format_border_style(bx.border_style[BoxStyle::TOP]).to_string(),
            "border-right-style" => {
                format_border_style(bx.border_style[BoxStyle::RIGHT]).to_string()
            }
            "border-bottom-style" => {
                format_border_style(bx.border_style[BoxStyle::BOTTOM]).to_string()
            }
            "border-left-style" => format_border_style(bx.border_style[BoxStyle::LEFT]).to_string(),
            "border-radius" => format!("{}px", bx.border_radius[0]),
            "top" => format_compact_length(self.inset_style(id).top()),
            "right" => format_compact_length(self.inset_style(id).right()),
            "bottom" => format_compact_length(self.inset_style(id).bottom()),
            "left" => format_compact_length(self.inset_style(id).left()),
            "flex-direction" => match self.flex_style(id).direction {
                FlexDirection::Row => "row",
                FlexDirection::RowReverse => "row-reverse",
                FlexDirection::Column => "column",
                FlexDirection::ColumnReverse => "column-reverse",
            }
            .to_string(),
            "flex-wrap" => match self.flex_style(id).wrap {
                FlexWrap::NoWrap => "nowrap",
                FlexWrap::Wrap => "wrap",
                FlexWrap::WrapReverse => "wrap-reverse",
            }
            .to_string(),
            "justify-content" => match self.flex_style(id).justify_content {
                JustifyContent::FlexStart => "flex-start",
                JustifyContent::FlexEnd => "flex-end",
                JustifyContent::Center => "center",
                JustifyContent::SpaceBetween => "space-between",
                JustifyContent::SpaceAround => "space-around",
                JustifyContent::SpaceEvenly => "space-evenly",
            }
            .to_string(),
            "align-items" => format_align_items(self.flex_style(id).align_items).to_string(),
            "flex-grow" => format_css_f32(self.flex_style(id).flex_grow),
            "flex-shrink" => format_css_f32(self.flex_style(id).flex_shrink),
            "flex-basis" => format_compact_length(self.flex_style(id).flex_basis),
            "row-gap" => format_compact_length(self.flex_style(id).row_gap),
            "column-gap" => format_compact_length(self.flex_style(id).column_gap),
            "align-self" => format_align_self(self.box_alignment(id).align_self).to_string(),
            "justify-self" => format_align_self(self.box_alignment(id).justify_self).to_string(),
            "justify-items" => match self.box_alignment(id).justify_items {
                JustifyItems::Normal => "normal",
                JustifyItems::Stretch => "stretch",
                JustifyItems::FlexStart => "flex-start",
                JustifyItems::FlexEnd => "flex-end",
                JustifyItems::Center => "center",
                JustifyItems::Baseline => "baseline",
            }
            .to_string(),
            "align-content" => match self.box_alignment(id).align_content {
                AlignContent::Normal => "normal",
                AlignContent::Stretch => "stretch",
                AlignContent::FlexStart => "flex-start",
                AlignContent::FlexEnd => "flex-end",
                AlignContent::Center => "center",
                AlignContent::SpaceBetween => "space-between",
                AlignContent::SpaceAround => "space-around",
                AlignContent::SpaceEvenly => "space-evenly",
            }
            .to_string(),
            "overflow-wrap" | "word-wrap" => match self.text_wrap(id).overflow_wrap {
                OverflowWrap::Normal => "normal",
                OverflowWrap::BreakWord => "break-word",
                OverflowWrap::Anywhere => "anywhere",
            }
            .to_string(),
            "word-break" => match self.text_wrap(id).word_break {
                WordBreak::Normal => "normal",
                WordBreak::BreakAll => "break-all",
                WordBreak::KeepAll => "keep-all",
                WordBreak::BreakWord => "break-word",
            }
            .to_string(),
            "text-overflow" => match self.text_wrap(id).text_overflow {
                TextOverflow::Clip => "clip",
                TextOverflow::Ellipsis => "ellipsis",
            }
            .to_string(),
            "outline-width" => {
                let o = self.outline(id);
                if o.style.is_visible() {
                    format!("{}px", format_css_f32(o.width))
                } else {
                    "0px".to_string()
                }
            }
            "outline-style" => format_border_style(self.outline(id).style).to_string(),
            "outline-color" => {
                let color = self.outlines.get(&id).map_or(inh.color, |o| o.color);
                format_css_color(color)
            }
            "outline-offset" => format!("{}px", format_css_f32(self.outline(id).offset)),
            "border-collapse" => match inh.border_collapse {
                BorderCollapse::Separate => "separate",
                BorderCollapse::Collapse => "collapse",
            }
            .to_string(),
            "border-spacing" => {
                let px = format!("{}px", format_css_f32(inh.border_spacing_px()));
                format!("{px} {px}")
            }
            "empty-cells" => match self.empty_cells(id) {
                EmptyCells::Show => "show",
                EmptyCells::Hide => "hide",
            }
            .to_string(),
            "isolation" => match self.compositing_style(id).isolation {
                Isolation::Auto => "auto",
                Isolation::Isolate => "isolate",
            }
            .to_string(),
            "cursor" => self
                .cursors
                .get(&id)
                .copied()
                .unwrap_or("auto")
                .to_string(),
            "color-scheme" => self
                .color_schemes
                .get(&id)
                .copied()
                .unwrap_or("normal")
                .to_string(),
            _ => String::new(),
        }
    }

    #[inline]
    pub fn memory_bytes(&self) -> usize {
        self.inherited.capacity() * std::mem::size_of::<InheritedStyle>()
            + self.box_style.capacity() * std::mem::size_of::<BoxStyle>()
            + self.flex_styles.capacity()
                * (std::mem::size_of::<NodeId>() + std::mem::size_of::<FlexStyle>())
            + self.grid_styles.capacity()
                * (std::mem::size_of::<NodeId>() + std::mem::size_of::<GridStyle>())
            + self.insets.capacity()
                * (std::mem::size_of::<NodeId>() + std::mem::size_of::<InsetStyle>())
            + self.transforms.capacity()
                * (std::mem::size_of::<NodeId>() + std::mem::size_of::<Transform2D>())
            + self.z_indices.capacity()
                * (std::mem::size_of::<NodeId>() + std::mem::size_of::<i32>())
            + (self.before_styles.capacity()
                + self.after_styles.capacity()
                + self.first_letter_styles.capacity())
                * (std::mem::size_of::<NodeId>() + std::mem::size_of::<PseudoElementStyle>())
            + self.box_alignments.capacity()
                * (std::mem::size_of::<NodeId>() + std::mem::size_of::<BoxAlignmentStyle>())
            + self.text_wraps.capacity()
                * (std::mem::size_of::<NodeId>() + std::mem::size_of::<TextWrapStyle>())
            + self.outlines.capacity()
                * (std::mem::size_of::<NodeId>() + std::mem::size_of::<OutlineStyleData>())
    }
}

fn normalize_css_prop_name(prop: &str) -> String {
    let mut out = String::with_capacity(prop.len() + 4);
    for ch in prop.trim().chars() {
        if ch.is_ascii_uppercase() {
            if !out.is_empty() && !out.ends_with('-') {
                out.push('-');
            }
            out.push(ch.to_ascii_lowercase());
        } else {
            out.push(ch.to_ascii_lowercase());
        }
    }
    if out == "css-float" {
        "float".to_string()
    } else {
        out
    }
}

fn format_css_f32(v: f32) -> String {
    let rounded = (v * 1000.0).round() / 1000.0;
    let clean = if rounded == 0.0 { 0.0 } else { rounded };
    if (clean - clean.round()).abs() < 1e-4 {
        format!("{}", clean.round() as i64)
    } else {
        format!("{clean}")
    }
}

fn format_css_color(c: Color) -> String {
    if c.a == 255 {
        format!("rgb({}, {}, {})", c.r, c.g, c.b)
    } else if c.a == 0 {
        format!("rgba({}, {}, {}, 0)", c.r, c.g, c.b)
    } else {
        let a = format_css_f32(c.a as f32 / 255.0);
        format!("rgba({}, {}, {}, {})", c.r, c.g, c.b, a)
    }
}

fn format_compact_length(len: CompactLength) -> String {
    if len.is_auto() {
        "auto".to_string()
    } else if len.is_none() {
        "none".to_string()
    } else if let Some(p) = len.to_percent_raw() {
        format!("{}%", format_css_f32(p))
    } else if let Some(px) = len.to_px_raw() {
        format!("{}px", format_css_f32(px))
    } else {
        "0px".to_string()
    }
}

const fn format_display(d: Display) -> &'static str {
    match d {
        Display::Inline => "inline",
        Display::Block => "block",
        Display::InlineBlock => "inline-block",
        Display::None => "none",
        Display::ListItem => "list-item",
        Display::Table => "table",
        Display::TableRow => "table-row",
        Display::TableCell => "table-cell",
        Display::TableRowGroup => "table-row-group",
        Display::TableHeaderGroup => "table-header-group",
        Display::TableFooterGroup => "table-footer-group",
        Display::Flex => "flex",
        Display::InlineFlex => "inline-flex",
        Display::Grid => "grid",
        Display::InlineGrid => "inline-grid",
        Display::Contents => "contents",
    }
}

const fn format_position(p: Position) -> &'static str {
    match p {
        Position::Static => "static",
        Position::Relative => "relative",
        Position::Absolute => "absolute",
        Position::Fixed => "fixed",
        Position::Sticky => "sticky",
    }
}

const fn format_overflow(ov: Overflow) -> &'static str {
    match ov {
        Overflow::Visible => "visible",
        Overflow::Hidden => "hidden",
        Overflow::Scroll => "scroll",
        Overflow::Auto => "auto",
    }
}

const fn format_border_style(bs: BorderStyle) -> &'static str {
    match bs {
        BorderStyle::None => "none",
        BorderStyle::Solid => "solid",
        BorderStyle::Dashed => "dashed",
        BorderStyle::Dotted => "dotted",
        BorderStyle::Double => "double",
        BorderStyle::Groove => "groove",
        BorderStyle::Ridge => "ridge",
        BorderStyle::Inset => "inset",
        BorderStyle::Outset => "outset",
        BorderStyle::Hidden => "hidden",
    }
}

const fn format_align_items(ai: AlignItems) -> &'static str {
    match ai {
        AlignItems::Stretch => "stretch",
        AlignItems::FlexStart => "flex-start",
        AlignItems::FlexEnd => "flex-end",
        AlignItems::Center => "center",
        AlignItems::Baseline => "baseline",
    }
}

const fn format_align_self(as_: AlignSelf) -> &'static str {
    match as_ {
        AlignSelf::Auto => "auto",
        AlignSelf::Normal => "normal",
        AlignSelf::Stretch => "stretch",
        AlignSelf::FlexStart => "flex-start",
        AlignSelf::FlexEnd => "flex-end",
        AlignSelf::Center => "center",
        AlignSelf::Baseline => "baseline",
    }
}

// Compile-time size assertions for cache-line alignment guarantees.
const _: () = assert!(std::mem::size_of::<InheritedStyle>() <= 32);
const _: () = assert!(std::mem::size_of::<BoxStyle>() <= 64);
