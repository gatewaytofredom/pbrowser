//! CSS property parsing and shorthand expansion (`margin`, `padding`, `border*`,
//! `background`, `font`, `list-style`, and practical CSS 2.1 longhand properties).

use std::sync::Arc;

use crate::color::parse_color;
use crate::math::{MathContext, MathResult, eval_math_length, is_math_function};
use crate::style::{
    AlignItems, BackgroundRepeat, BorderCollapse, BorderStyle, BoxSizing, Clear, Color,
    CompactLength, Display, FlexDirection, FlexWrap, Float, FontFamily, FontStyle, JustifyContent,
    ListStyleType, Overflow, Position, TextAlign, TextDecoration, VerticalAlign, Viewport,
    Visibility, WhiteSpace,
};

/// Unresolved CSS length specification (resolved during cascade using parent/root font size and viewport).
#[derive(Copy, Clone, Debug, PartialEq)]
pub enum LengthSpec {
    Px(f32),
    Em(f32),
    Rem(f32),
    Ex(f32),
    Percent(f32),
    Vw(f32),
    Vh(f32),
    Auto,
    None,
}

impl LengthSpec {
    /// Resolves to a `CompactLength` for box dimensions / margins / paddings.
    pub fn to_compact(self, em_px: f32, rem_px: f32, vp: Viewport) -> CompactLength {
        match self {
            LengthSpec::Auto => CompactLength::AUTO,
            LengthSpec::None => CompactLength::NONE,
            LengthSpec::Percent(p) => CompactLength::percent(p),
            LengthSpec::Px(px) => CompactLength::px(px),
            LengthSpec::Em(e) => CompactLength::px(e * em_px),
            LengthSpec::Rem(r) => CompactLength::px(r * rem_px),
            LengthSpec::Ex(x) => CompactLength::px(x * em_px * 0.5),
            LengthSpec::Vw(v) => CompactLength::px(v * 0.01 * vp.width),
            LengthSpec::Vh(v) => CompactLength::px(v * 0.01 * vp.height),
        }
    }

    /// Resolves to a concrete pixel value (for `border-width`, `border-spacing`, `font-size`, etc.).
    pub fn to_px(self, em_px: f32, rem_px: f32, vp: Viewport, pct_basis: f32) -> Option<f32> {
        match self {
            LengthSpec::Px(px) => Some(px),
            LengthSpec::Em(e) => Some(e * em_px),
            LengthSpec::Rem(r) => Some(r * rem_px),
            LengthSpec::Ex(x) => Some(x * em_px * 0.5),
            LengthSpec::Percent(p) => Some(p * 0.01 * pct_basis),
            LengthSpec::Vw(v) => Some(v * 0.01 * vp.width),
            LengthSpec::Vh(v) => Some(v * 0.01 * vp.height),
            LengthSpec::Auto | LengthSpec::None => None,
        }
    }
}

#[derive(Copy, Clone, Debug, PartialEq)]
pub enum ColorSpec {
    Color(Color),
    CurrentColor,
    Inherit,
}

#[derive(Copy, Clone, Debug, PartialEq)]
pub enum FontSizeSpec {
    Length(LengthSpec),
    Smaller,
    Larger,
    Inherit,
}

#[derive(Copy, Clone, Debug, PartialEq)]
pub enum LineHeightSpec {
    Normal,
    Number(f32),
    Length(LengthSpec),
    Inherit,
}

#[derive(Copy, Clone, Debug, PartialEq)]
pub enum FontWeightSpec {
    Value(u16),
    Bolder,
    Lighter,
    Inherit,
}

#[derive(Copy, Clone, Debug, PartialEq)]
pub enum TransformSpec {
    None,
    Translate(LengthSpec, LengthSpec),
    /// Non-translation transform (e.g. `rotate(...)`, `scale(...)`, `matrix(...)`) that still
    /// establishes a CSS stacking context.
    Other,
}

/// Unresolved bound inside a CSS Grid `minmax(min, max)` track expression.
#[derive(Copy, Clone, Debug, PartialEq)]
pub enum GridMinMaxBound {
    Length(LengthSpec),
    Fr(f32),
    Auto,
    MinContent,
    MaxContent,
}

/// Unresolved CSS Grid track sizing specification (`grid-template-columns` / `grid-template-rows`).
#[derive(Copy, Clone, Debug, PartialEq)]
pub enum GridTrackSpec {
    Length(LengthSpec),
    Fr(f32),
    Auto,
    MinContent,
    MaxContent,
    MinMax(GridMinMaxBound, GridMinMaxBound),
}

/// Unresolved CSS Grid line placement (`grid-column-start` / `grid-column-end` / `grid-row-*`).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum GridLineSpec {
    Auto,
    Line(i16),
    Span(u16),
}

/// Parsed CSS `content` property value for `::before` / `::after` pseudo-elements.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ContentSpec {
    None,
    Normal,
    Text(Arc<str>),
    Attr {
        name: Arc<str>,
        fallback: Option<Arc<str>>,
    },
}

/// Unresolved CSS `background-image` specification.
#[derive(Clone, Debug, PartialEq)]
pub enum BackgroundImageSpec {
    None,
    Url(Arc<str>),
    LinearGradient {
        angle_deg: f32,
        repeating: bool,
        stops: Arc<[(ColorSpec, Option<LengthSpec>)]>,
    },
    RadialGradient {
        cx: LengthSpec,
        cy: LengthSpec,
        is_circle: bool,
        repeating: bool,
        stops: Arc<[(ColorSpec, Option<LengthSpec>)]>,
    },
}

/// Unresolved CSS `background-size` specification.
#[derive(Copy, Clone, Debug, PartialEq)]
pub enum BackgroundSizeSpec {
    Auto,
    Cover,
    Contain,
    Explicit(LengthSpec, LengthSpec),
}

/// Unresolved CSS `background-position` specification.
#[derive(Copy, Clone, Debug, PartialEq)]
pub struct BackgroundPositionSpec {
    pub x: LengthSpec,
    pub y: LengthSpec,
}

impl Default for BackgroundPositionSpec {
    fn default() -> Self {
        Self {
            x: LengthSpec::Px(0.0),
            y: LengthSpec::Px(0.0),
        }
    }
}

/// Typed longhand CSS property value produced by expanding declarations and shorthands.
#[derive(Clone, Debug, PartialEq)]
pub enum PropertyValue {
    Display(Display),
    Width(LengthSpec),
    MinWidth(LengthSpec),
    MaxWidth(LengthSpec),
    Height(LengthSpec),
    MinHeight(LengthSpec),
    MaxHeight(LengthSpec),
    MarginTop(LengthSpec),
    MarginRight(LengthSpec),
    MarginBottom(LengthSpec),
    MarginLeft(LengthSpec),
    PaddingTop(LengthSpec),
    PaddingRight(LengthSpec),
    PaddingBottom(LengthSpec),
    PaddingLeft(LengthSpec),
    BorderTopWidth(LengthSpec),
    BorderRightWidth(LengthSpec),
    BorderBottomWidth(LengthSpec),
    BorderLeftWidth(LengthSpec),
    BorderTopStyle(BorderStyle),
    BorderRightStyle(BorderStyle),
    BorderBottomStyle(BorderStyle),
    BorderLeftStyle(BorderStyle),
    BorderColor(ColorSpec),
    BorderRadius(LengthSpec),
    Color(ColorSpec),
    BackgroundColor(ColorSpec),
    FontSize(FontSizeSpec),
    FontWeight(FontWeightSpec),
    FontStyle(FontStyle),
    FontFamily(FontFamily),
    LineHeight(LineHeightSpec),
    TextAlign(TextAlign),
    TextDecoration(TextDecoration),
    WhiteSpace(WhiteSpace),
    VerticalAlign(VerticalAlign),
    ListStyleType(ListStyleType),
    BorderCollapse(BorderCollapse),
    BorderSpacing(LengthSpec),
    Overflow(Overflow),
    Visibility(Visibility),
    Float(Float),
    BoxSizing(BoxSizing),
    Position(Position),
    Opacity(u8),
    FlexDirection(FlexDirection),
    FlexWrap(FlexWrap),
    JustifyContent(JustifyContent),
    AlignItems(AlignItems),
    FlexGrow(f32),
    FlexShrink(f32),
    FlexBasis(LengthSpec),
    RowGap(LengthSpec),
    ColumnGap(LengthSpec),
    Top(LengthSpec),
    Right(LengthSpec),
    Bottom(LengthSpec),
    Left(LengthSpec),
    ClipSrOnly(bool),
    HasMaskImage(bool),
    Transform(TransformSpec),
    GridTemplateColumns(Arc<[GridTrackSpec]>),
    GridTemplateRows(Arc<[GridTrackSpec]>),
    GridTemplateAreas(Arc<[Vec<String>]>),
    GridArea(Option<Arc<str>>),
    GridColumnStart(GridLineSpec),
    GridColumnEnd(GridLineSpec),
    GridRowStart(GridLineSpec),
    GridRowEnd(GridLineSpec),
    ZIndex(Option<i32>),
    Content(ContentSpec),
    Clear(Clear),
    BackgroundImage(BackgroundImageSpec),
    BackgroundSize(BackgroundSizeSpec),
    BackgroundPosition(BackgroundPositionSpec),
    BackgroundRepeat(BackgroundRepeat),
    OverflowX(Overflow),
    OverflowY(Overflow),
    Quotes(crate::style::Quotes),
    TextUnderlineOffset(crate::style::TextUnderlineOffset),
    Isolation(crate::style::Isolation),
    MixBlendMode(crate::style::MixBlendMode),
    BackdropFilter(crate::style::BackdropFilter),
}

impl PropertyValue {
    /// Returns a dense discriminant index (`0..NUM_PROPERTIES`) for O(1) cascade slot resolution.
    #[inline]
    pub const fn prop_id(&self) -> usize {
        match self {
            PropertyValue::Display(_) => 0,
            PropertyValue::Width(_) => 1,
            PropertyValue::MinWidth(_) => 2,
            PropertyValue::MaxWidth(_) => 3,
            PropertyValue::Height(_) => 4,
            PropertyValue::MinHeight(_) => 5,
            PropertyValue::MaxHeight(_) => 6,
            PropertyValue::MarginTop(_) => 7,
            PropertyValue::MarginRight(_) => 8,
            PropertyValue::MarginBottom(_) => 9,
            PropertyValue::MarginLeft(_) => 10,
            PropertyValue::PaddingTop(_) => 11,
            PropertyValue::PaddingRight(_) => 12,
            PropertyValue::PaddingBottom(_) => 13,
            PropertyValue::PaddingLeft(_) => 14,
            PropertyValue::BorderTopWidth(_) => 15,
            PropertyValue::BorderRightWidth(_) => 16,
            PropertyValue::BorderBottomWidth(_) => 17,
            PropertyValue::BorderLeftWidth(_) => 18,
            PropertyValue::BorderTopStyle(_) => 19,
            PropertyValue::BorderRightStyle(_) => 20,
            PropertyValue::BorderBottomStyle(_) => 21,
            PropertyValue::BorderLeftStyle(_) => 22,
            PropertyValue::BorderColor(_) => 23,
            PropertyValue::BorderRadius(_) => 24,
            PropertyValue::Color(_) => 25,
            PropertyValue::BackgroundColor(_) => 26,
            PropertyValue::FontSize(_) => 27,
            PropertyValue::FontWeight(_) => 28,
            PropertyValue::FontStyle(_) => 29,
            PropertyValue::FontFamily(_) => 30,
            PropertyValue::LineHeight(_) => 31,
            PropertyValue::TextAlign(_) => 32,
            PropertyValue::TextDecoration(_) => 33,
            PropertyValue::WhiteSpace(_) => 34,
            PropertyValue::VerticalAlign(_) => 35,
            PropertyValue::ListStyleType(_) => 36,
            PropertyValue::BorderCollapse(_) => 37,
            PropertyValue::BorderSpacing(_) => 38,
            PropertyValue::Overflow(_) => 39,
            PropertyValue::Visibility(_) => 40,
            PropertyValue::Float(_) => 41,
            PropertyValue::BoxSizing(_) => 42,
            PropertyValue::Position(_) => 43,
            PropertyValue::Opacity(_) => 44,
            PropertyValue::FlexDirection(_) => 45,
            PropertyValue::FlexWrap(_) => 46,
            PropertyValue::JustifyContent(_) => 47,
            PropertyValue::AlignItems(_) => 48,
            PropertyValue::FlexGrow(_) => 49,
            PropertyValue::FlexShrink(_) => 50,
            PropertyValue::FlexBasis(_) => 51,
            PropertyValue::RowGap(_) => 52,
            PropertyValue::ColumnGap(_) => 53,
            PropertyValue::Top(_) => 54,
            PropertyValue::Right(_) => 55,
            PropertyValue::Bottom(_) => 56,
            PropertyValue::Left(_) => 57,
            PropertyValue::ClipSrOnly(_) => 58,
            PropertyValue::HasMaskImage(_) => 59,
            PropertyValue::Transform(_) => 60,
            PropertyValue::GridTemplateColumns(_) => 61,
            PropertyValue::GridTemplateRows(_) => 62,
            PropertyValue::GridTemplateAreas(_) => 63,
            PropertyValue::GridArea(_) => 64,
            PropertyValue::GridColumnStart(_) => 65,
            PropertyValue::GridColumnEnd(_) => 66,
            PropertyValue::GridRowStart(_) => 67,
            PropertyValue::GridRowEnd(_) => 68,
            PropertyValue::ZIndex(_) => 69,
            PropertyValue::Content(_) => 70,
            PropertyValue::Clear(_) => 71,
            PropertyValue::BackgroundImage(_) => 72,
            PropertyValue::BackgroundSize(_) => 73,
            PropertyValue::BackgroundPosition(_) => 74,
            PropertyValue::BackgroundRepeat(_) => 75,
            PropertyValue::OverflowX(_) => 76,
            PropertyValue::OverflowY(_) => 77,
            PropertyValue::Quotes(_) => 78,
            PropertyValue::TextUnderlineOffset(_) => 79,
            PropertyValue::Isolation(_) => 80,
            PropertyValue::MixBlendMode(_) => 81,
            PropertyValue::BackdropFilter(_) => 82,
        }
    }
}

pub const NUM_PROPERTIES: usize = 83;

/// Expands a CSS declaration (`name`, `value`) into one or more typed `PropertyValue`s.
pub fn expand_declaration(name: &str, value: &str, out: &mut Vec<PropertyValue>) {
    let val = value.trim();
    if val.is_empty() {
        return;
    }
    match name {
        "display" => {
            if let Some(d) = parse_display(val) {
                out.push(PropertyValue::Display(d));
            }
        }
        "width" | "inline-size" => {
            if let Some(l) = parse_length(val, true, false) {
                out.push(PropertyValue::Width(l));
            }
        }
        "min-width" | "min-inline-size" => {
            if let Some(l) = parse_length(val, true, false) {
                out.push(PropertyValue::MinWidth(l));
            }
        }
        "max-width" | "max-inline-size" => {
            if let Some(l) = parse_length(val, false, true) {
                out.push(PropertyValue::MaxWidth(l));
            }
        }
        "height" | "block-size" => {
            if let Some(l) = parse_length(val, true, false) {
                out.push(PropertyValue::Height(l));
            }
        }
        "min-height" | "min-block-size" => {
            if let Some(l) = parse_length(val, true, false) {
                out.push(PropertyValue::MinHeight(l));
            }
        }
        "max-height" | "max-block-size" => {
            if let Some(l) = parse_length(val, false, true) {
                out.push(PropertyValue::MaxHeight(l));
            }
        }
        "margin" => {
            if let Some([t, r, b, l]) = parse_four_lengths(val, true) {
                out.push(PropertyValue::MarginTop(t));
                out.push(PropertyValue::MarginRight(r));
                out.push(PropertyValue::MarginBottom(b));
                out.push(PropertyValue::MarginLeft(l));
            }
        }
        "margin-top" | "margin-block-start" => {
            if let Some(l) = parse_length(val, true, false) {
                out.push(PropertyValue::MarginTop(l));
            }
        }
        "margin-right" | "margin-inline-end" => {
            if let Some(l) = parse_length(val, true, false) {
                out.push(PropertyValue::MarginRight(l));
            }
        }
        "margin-bottom" | "margin-block-end" => {
            if let Some(l) = parse_length(val, true, false) {
                out.push(PropertyValue::MarginBottom(l));
            }
        }
        "margin-left" | "margin-inline-start" => {
            if let Some(l) = parse_length(val, true, false) {
                out.push(PropertyValue::MarginLeft(l));
            }
        }
        "margin-inline" => {
            if let Some([start, end]) = parse_two_lengths(val, true) {
                out.push(PropertyValue::MarginLeft(start));
                out.push(PropertyValue::MarginRight(end));
            }
        }
        "margin-block" => {
            if let Some([start, end]) = parse_two_lengths(val, true) {
                out.push(PropertyValue::MarginTop(start));
                out.push(PropertyValue::MarginBottom(end));
            }
        }
        "padding" => {
            if let Some([t, r, b, l]) = parse_four_lengths(val, false) {
                out.push(PropertyValue::PaddingTop(t));
                out.push(PropertyValue::PaddingRight(r));
                out.push(PropertyValue::PaddingBottom(b));
                out.push(PropertyValue::PaddingLeft(l));
            }
        }
        "padding-top" | "padding-block-start" => {
            if let Some(l) = parse_length(val, false, false) {
                out.push(PropertyValue::PaddingTop(l));
            }
        }
        "padding-right" | "padding-inline-end" => {
            if let Some(l) = parse_length(val, false, false) {
                out.push(PropertyValue::PaddingRight(l));
            }
        }
        "padding-bottom" | "padding-block-end" => {
            if let Some(l) = parse_length(val, false, false) {
                out.push(PropertyValue::PaddingBottom(l));
            }
        }
        "padding-left" | "padding-inline-start" => {
            if let Some(l) = parse_length(val, false, false) {
                out.push(PropertyValue::PaddingLeft(l));
            }
        }
        "padding-inline" => {
            if let Some([start, end]) = parse_two_lengths(val, false) {
                out.push(PropertyValue::PaddingLeft(start));
                out.push(PropertyValue::PaddingRight(end));
            }
        }
        "padding-block" => {
            if let Some([start, end]) = parse_two_lengths(val, false) {
                out.push(PropertyValue::PaddingTop(start));
                out.push(PropertyValue::PaddingBottom(end));
            }
        }
        "border" => expand_border_shorthand(val, None, out),
        "border-top" | "border-block-start" => expand_border_shorthand(val, Some(0), out),
        "border-right" | "border-inline-end" => expand_border_shorthand(val, Some(1), out),
        "border-bottom" | "border-block-end" => expand_border_shorthand(val, Some(2), out),
        "border-left" | "border-inline-start" => expand_border_shorthand(val, Some(3), out),
        "border-block" => {
            expand_border_shorthand(val, Some(0), out);
            expand_border_shorthand(val, Some(2), out);
        }
        "border-inline" => {
            expand_border_shorthand(val, Some(3), out);
            expand_border_shorthand(val, Some(1), out);
        }
        "border-width" => {
            if let Some([t, r, b, l]) = parse_four_border_widths(val) {
                out.push(PropertyValue::BorderTopWidth(t));
                out.push(PropertyValue::BorderRightWidth(r));
                out.push(PropertyValue::BorderBottomWidth(b));
                out.push(PropertyValue::BorderLeftWidth(l));
            }
        }
        "border-top-width" | "border-block-start-width" => {
            if let Some(w) = parse_border_width(val) {
                out.push(PropertyValue::BorderTopWidth(w));
            }
        }
        "border-right-width" | "border-inline-end-width" => {
            if let Some(w) = parse_border_width(val) {
                out.push(PropertyValue::BorderRightWidth(w));
            }
        }
        "border-bottom-width" | "border-block-end-width" => {
            if let Some(w) = parse_border_width(val) {
                out.push(PropertyValue::BorderBottomWidth(w));
            }
        }
        "border-left-width" | "border-inline-start-width" => {
            if let Some(w) = parse_border_width(val) {
                out.push(PropertyValue::BorderLeftWidth(w));
            }
        }
        "border-style" => {
            if let Some([t, r, b, l]) = parse_four_border_styles(val) {
                out.push(PropertyValue::BorderTopStyle(t));
                out.push(PropertyValue::BorderRightStyle(r));
                out.push(PropertyValue::BorderBottomStyle(b));
                out.push(PropertyValue::BorderLeftStyle(l));
            }
        }
        "border-top-style" | "border-block-start-style" => {
            if let Some(s) = parse_border_style(val) {
                out.push(PropertyValue::BorderTopStyle(s));
            }
        }
        "border-right-style" | "border-inline-end-style" => {
            if let Some(s) = parse_border_style(val) {
                out.push(PropertyValue::BorderRightStyle(s));
            }
        }
        "border-bottom-style" | "border-block-end-style" => {
            if let Some(s) = parse_border_style(val) {
                out.push(PropertyValue::BorderBottomStyle(s));
            }
        }
        "border-left-style" | "border-inline-start-style" => {
            if let Some(s) = parse_border_style(val) {
                out.push(PropertyValue::BorderLeftStyle(s));
            }
        }
        "border-color"
        | "border-top-color"
        | "border-right-color"
        | "border-bottom-color"
        | "border-left-color"
        | "border-block-color"
        | "border-block-start-color"
        | "border-block-end-color"
        | "border-inline-color"
        | "border-inline-start-color"
        | "border-inline-end-color" => {
            // Take first valid color token in border-color shorthand
            for tok in split_css_tokens(val) {
                if let Some(c) = parse_color_spec(tok) {
                    out.push(PropertyValue::BorderColor(c));
                    break;
                }
            }
        }
        "border-radius" => {
            if let Some(first) = split_css_tokens(val).first()
                && let Some(l) = parse_length(first, false, false)
            {
                out.push(PropertyValue::BorderRadius(l));
            }
        }
        "color" => {
            if let Some(c) = parse_color_spec(val) {
                out.push(PropertyValue::Color(c));
            }
        }
        "background-color" => {
            if let Some(c) = parse_color_spec(val) {
                out.push(PropertyValue::BackgroundColor(c));
            }
        }
        "background-image" => {
            if let Some(img) = parse_background_image(val) {
                out.push(PropertyValue::BackgroundImage(img));
            }
        }
        "background-size" => {
            if let Some(sz) = parse_background_size(val) {
                out.push(PropertyValue::BackgroundSize(sz));
            }
        }
        "background-position" => {
            if let Some(pos) = parse_background_position(val) {
                out.push(PropertyValue::BackgroundPosition(pos));
            }
        }
        "background-repeat" => {
            if let Some(rep) = parse_background_repeat(val) {
                out.push(PropertyValue::BackgroundRepeat(rep));
            }
        }
        "background" => expand_background_shorthand(val, out),
        "font" => expand_font_shorthand(val, out),
        "font-size" => {
            if let Some(fs) = parse_font_size(val) {
                out.push(PropertyValue::FontSize(fs));
            }
        }
        "font-weight" => {
            if let Some(fw) = parse_font_weight(val) {
                out.push(PropertyValue::FontWeight(fw));
            }
        }
        "font-style" => {
            if let Some(fs) = parse_font_style(val) {
                out.push(PropertyValue::FontStyle(fs));
            }
        }
        "font-family" => {
            if let Some(ff) = parse_font_family(val) {
                out.push(PropertyValue::FontFamily(ff));
            }
        }
        "line-height" => {
            if let Some(lh) = parse_line_height(val) {
                out.push(PropertyValue::LineHeight(lh));
            }
        }
        "text-align" => {
            if let Some(ta) = parse_text_align(val) {
                out.push(PropertyValue::TextAlign(ta));
            }
        }
        "text-decoration" | "text-decoration-line" => {
            if let Some(td) = parse_text_decoration(val) {
                out.push(PropertyValue::TextDecoration(td));
            }
        }
        "white-space" => {
            if let Some(ws) = parse_white_space(val) {
                out.push(PropertyValue::WhiteSpace(ws));
            }
        }
        "vertical-align" => {
            if let Some(va) = parse_vertical_align(val) {
                out.push(PropertyValue::VerticalAlign(va));
            }
        }
        "list-style" => expand_list_style_shorthand(val, out),
        "list-style-type" => {
            if let Some(ls) = parse_list_style_type(val) {
                out.push(PropertyValue::ListStyleType(ls));
            }
        }
        "border-collapse" => {
            if val.eq_ignore_ascii_case("collapse") {
                out.push(PropertyValue::BorderCollapse(BorderCollapse::Collapse));
            } else if val.eq_ignore_ascii_case("separate") {
                out.push(PropertyValue::BorderCollapse(BorderCollapse::Separate));
            }
        }
        "border-spacing" => {
            if let Some(first) = split_css_tokens(val).first()
                && let Some(l) = parse_length(first, false, false)
            {
                out.push(PropertyValue::BorderSpacing(l));
            }
        }
        "overflow" => {
            if let Some(ov) = parse_overflow(val) {
                out.push(PropertyValue::Overflow(ov));
            }
        }
        "overflow-x" => {
            if let Some(ov) = parse_overflow(val) {
                out.push(PropertyValue::OverflowX(ov));
            }
        }
        "overflow-y" => {
            if let Some(ov) = parse_overflow(val) {
                out.push(PropertyValue::OverflowY(ov));
            }
        }
        "quotes" => {
            if let Some(q) = parse_quotes(val) {
                out.push(PropertyValue::Quotes(q));
            }
        }
        "text-underline-offset" => {
            if let Some(off) = parse_text_underline_offset(val) {
                out.push(PropertyValue::TextUnderlineOffset(off));
            }
        }
        "isolation" => {
            if let Some(iso) = parse_isolation(val) {
                out.push(PropertyValue::Isolation(iso));
            }
        }
        "mix-blend-mode" => {
            if let Some(mbm) = parse_mix_blend_mode(val) {
                out.push(PropertyValue::MixBlendMode(mbm));
            }
        }
        "backdrop-filter" => {
            if let Some(bf) = parse_backdrop_filter(val) {
                out.push(PropertyValue::BackdropFilter(bf));
            }
        }
        "visibility" => {
            if val.eq_ignore_ascii_case("hidden") || val.eq_ignore_ascii_case("collapse") {
                out.push(PropertyValue::Visibility(Visibility::Hidden));
            } else if val.eq_ignore_ascii_case("visible") {
                out.push(PropertyValue::Visibility(Visibility::Visible));
            }
        }
        "float" => {
            if val.eq_ignore_ascii_case("left") {
                out.push(PropertyValue::Float(Float::Left));
            } else if val.eq_ignore_ascii_case("right") {
                out.push(PropertyValue::Float(Float::Right));
            } else if val.eq_ignore_ascii_case("none") {
                out.push(PropertyValue::Float(Float::None));
            }
        }
        "clear" => {
            if val.eq_ignore_ascii_case("left") || val.eq_ignore_ascii_case("inline-start") {
                out.push(PropertyValue::Clear(Clear::Left));
            } else if val.eq_ignore_ascii_case("right") || val.eq_ignore_ascii_case("inline-end") {
                out.push(PropertyValue::Clear(Clear::Right));
            } else if val.eq_ignore_ascii_case("both") {
                out.push(PropertyValue::Clear(Clear::Both));
            } else if val.eq_ignore_ascii_case("none") {
                out.push(PropertyValue::Clear(Clear::None));
            }
        }
        "box-sizing" => {
            if val.eq_ignore_ascii_case("border-box") {
                out.push(PropertyValue::BoxSizing(BoxSizing::BorderBox));
            } else if val.eq_ignore_ascii_case("content-box") {
                out.push(PropertyValue::BoxSizing(BoxSizing::ContentBox));
            }
        }
        "position" => {
            if let Some(p) = parse_position(val) {
                out.push(PropertyValue::Position(p));
            }
        }
        "opacity" => {
            if let Ok(v) = val.parse::<f32>() {
                out.push(PropertyValue::Opacity((v.clamp(0.0, 1.0) * 255.0).round() as u8));
            }
        }
        "flex-direction" => {
            if let Some(d) = parse_flex_direction(val) {
                out.push(PropertyValue::FlexDirection(d));
            }
        }
        "flex-wrap" => {
            if let Some(w) = parse_flex_wrap(val) {
                out.push(PropertyValue::FlexWrap(w));
            }
        }
        "flex-flow" => {
            for tok in split_css_tokens(val) {
                if let Some(d) = parse_flex_direction(tok) {
                    out.push(PropertyValue::FlexDirection(d));
                } else if let Some(w) = parse_flex_wrap(tok) {
                    out.push(PropertyValue::FlexWrap(w));
                }
            }
        }
        "justify-content" => {
            if let Some(jc) = parse_justify_content(val) {
                out.push(PropertyValue::JustifyContent(jc));
            }
        }
        "align-items" => {
            if let Some(ai) = parse_align_items(val) {
                out.push(PropertyValue::AlignItems(ai));
            }
        }
        "flex-grow" => {
            if let Ok(n) = val.parse::<f32>()
                && n.is_finite()
                && n >= 0.0
            {
                out.push(PropertyValue::FlexGrow(n));
            }
        }
        "flex-shrink" => {
            if let Ok(n) = val.parse::<f32>()
                && n.is_finite()
                && n >= 0.0
            {
                out.push(PropertyValue::FlexShrink(n));
            }
        }
        "flex-basis" => {
            if let Some(l) = parse_length(val, true, false) {
                out.push(PropertyValue::FlexBasis(l));
            }
        }
        "flex" => expand_flex_shorthand(val, out),
        "gap" | "grid-gap" => {
            if let Some([r, c]) = parse_two_lengths(val, false) {
                out.push(PropertyValue::RowGap(r));
                out.push(PropertyValue::ColumnGap(c));
            }
        }
        "row-gap" | "grid-row-gap" => {
            if let Some(l) = parse_length(val, false, false) {
                out.push(PropertyValue::RowGap(l));
            }
        }
        "column-gap" | "grid-column-gap" => {
            if let Some(l) = parse_length(val, false, false) {
                out.push(PropertyValue::ColumnGap(l));
            }
        }
        "top" | "inset-block-start" => {
            if let Some(l) = parse_length(val, true, false) {
                out.push(PropertyValue::Top(l));
            }
        }
        "right" | "inset-inline-end" => {
            if let Some(l) = parse_length(val, true, false) {
                out.push(PropertyValue::Right(l));
            }
        }
        "bottom" | "inset-block-end" => {
            if let Some(l) = parse_length(val, true, false) {
                out.push(PropertyValue::Bottom(l));
            }
        }
        "left" | "inset-inline-start" => {
            if let Some(l) = parse_length(val, true, false) {
                out.push(PropertyValue::Left(l));
            }
        }
        "inset" => {
            if let Some([t, r, b, l]) = parse_four_lengths(val, true) {
                out.push(PropertyValue::Top(t));
                out.push(PropertyValue::Right(r));
                out.push(PropertyValue::Bottom(b));
                out.push(PropertyValue::Left(l));
            }
        }
        "inset-inline" => {
            if let Some([start, end]) = parse_two_lengths(val, true) {
                out.push(PropertyValue::Left(start));
                out.push(PropertyValue::Right(end));
            }
        }
        "inset-block" => {
            if let Some([start, end]) = parse_two_lengths(val, true) {
                out.push(PropertyValue::Top(start));
                out.push(PropertyValue::Bottom(end));
            }
        }
        "clip" => {
            if let Some(clipped) = parse_clip_sr_only(val) {
                out.push(PropertyValue::ClipSrOnly(clipped));
            }
        }
        "clip-path" => {
            if let Some(clipped) = parse_clip_path_sr_only(val) {
                out.push(PropertyValue::ClipSrOnly(clipped));
            }
        }
        "mask-image" | "-webkit-mask-image" => {
            if val.eq_ignore_ascii_case("none") {
                out.push(PropertyValue::HasMaskImage(false));
            } else {
                out.push(PropertyValue::HasMaskImage(true));
            }
        }
        "transform" | "-webkit-transform" => {
            if let Some(t) = parse_transform(val) {
                out.push(PropertyValue::Transform(t));
            }
        }
        "grid-template" => {
            if val.eq_ignore_ascii_case("none") {
                out.push(PropertyValue::GridTemplateRows(Arc::from([])));
                out.push(PropertyValue::GridTemplateColumns(Arc::from([])));
                out.push(PropertyValue::GridTemplateAreas(Arc::from([])));
            } else if let Some((rows_str, cols_str)) = split_top_level_slash(val) {
                if let Some(rows) = parse_grid_template_tracks(rows_str) {
                    out.push(PropertyValue::GridTemplateRows(rows));
                }
                if let Some(cols) = parse_grid_template_tracks(cols_str) {
                    out.push(PropertyValue::GridTemplateColumns(cols));
                }
            }
        }
        "grid-template-columns" => {
            if let Some(tracks) = parse_grid_template_tracks(val) {
                out.push(PropertyValue::GridTemplateColumns(tracks));
            }
        }
        "grid-template-rows" => {
            if let Some(tracks) = parse_grid_template_tracks(val) {
                out.push(PropertyValue::GridTemplateRows(tracks));
            }
        }
        "grid-template-areas" => {
            if let Some(areas) = parse_grid_template_areas(val) {
                out.push(PropertyValue::GridTemplateAreas(areas));
            }
        }
        "grid-area" => {
            if val.eq_ignore_ascii_case("auto") {
                out.push(PropertyValue::GridArea(None));
            } else if !val.contains('/') {
                let name = val.trim();
                if !name.is_empty() && !name.contains(char::is_whitespace) {
                    out.push(PropertyValue::GridArea(Some(Arc::from(name))));
                }
            } else {
                let parts: Vec<&str> = val.split('/').map(str::trim).collect();
                if let Some(rs) = parts.first().and_then(|s| parse_grid_line(s)) {
                    out.push(PropertyValue::GridRowStart(rs));
                }
                if let Some(cs) = parts.get(1).and_then(|s| parse_grid_line(s)) {
                    out.push(PropertyValue::GridColumnStart(cs));
                }
                if let Some(re) = parts.get(2).and_then(|s| parse_grid_line(s)) {
                    out.push(PropertyValue::GridRowEnd(re));
                }
                if let Some(ce) = parts.get(3).and_then(|s| parse_grid_line(s)) {
                    out.push(PropertyValue::GridColumnEnd(ce));
                }
            }
        }
        "grid-column" => {
            if let Some((start, end)) = parse_grid_line_shorthand(val) {
                out.push(PropertyValue::GridColumnStart(start));
                out.push(PropertyValue::GridColumnEnd(end));
            }
        }
        "grid-column-start" => {
            if let Some(l) = parse_grid_line(val) {
                out.push(PropertyValue::GridColumnStart(l));
            }
        }
        "grid-column-end" => {
            if let Some(l) = parse_grid_line(val) {
                out.push(PropertyValue::GridColumnEnd(l));
            }
        }
        "grid-row" => {
            if let Some((start, end)) = parse_grid_line_shorthand(val) {
                out.push(PropertyValue::GridRowStart(start));
                out.push(PropertyValue::GridRowEnd(end));
            }
        }
        "grid-row-start" => {
            if let Some(l) = parse_grid_line(val) {
                out.push(PropertyValue::GridRowStart(l));
            }
        }
        "grid-row-end" => {
            if let Some(l) = parse_grid_line(val) {
                out.push(PropertyValue::GridRowEnd(l));
            }
        }
        "z-index" => {
            if val.eq_ignore_ascii_case("auto") {
                out.push(PropertyValue::ZIndex(None));
            } else if let Ok(z) = val.parse::<i32>() {
                out.push(PropertyValue::ZIndex(Some(z)));
            }
        }
        "content" => {
            if let Some(c) = parse_content_value(val) {
                out.push(PropertyValue::Content(c));
            }
        }
        _ => {}
    }
}

/// Parses CSS `content` values (`none`, `normal`, or one or more quoted strings with CSS escapes).
/// Returns `None` for unsupported dynamic functions (`counter(...)`, `attr(...)`, `url(...)`).
fn parse_content_value(val: &str) -> Option<ContentSpec> {
    let trimmed = val.trim();
    if trimmed.eq_ignore_ascii_case("none") {
        return Some(ContentSpec::None);
    }
    if trimmed.eq_ignore_ascii_case("normal") {
        return Some(ContentSpec::Normal);
    }
    let tokens = split_css_tokens(trimmed);
    if tokens.is_empty() {
        return None;
    }
    if tokens.len() == 1 {
        let tok = tokens[0];
        let low = tok.to_ascii_lowercase();
        if low.starts_with("attr(") && tok.ends_with(')') {
            let inner = tok[5..tok.len() - 1].trim();
            if let Some(comma) = inner.find(',') {
                let name = inner[..comma].split_whitespace().next().unwrap_or("");
                let fb_raw = inner[comma + 1..].trim();
                let fb_bytes = fb_raw.as_bytes();
                let fallback = if fb_bytes.len() >= 2
                    && ((fb_bytes[0] == b'"' && fb_bytes[fb_bytes.len() - 1] == b'"')
                        || (fb_bytes[0] == b'\'' && fb_bytes[fb_bytes.len() - 1] == b'\''))
                {
                    let mut fb = String::new();
                    unescape_css_string(&fb_raw[1..fb_raw.len() - 1], &mut fb);
                    Some(Arc::from(fb))
                } else {
                    None
                };
                if !name.is_empty() {
                    return Some(ContentSpec::Attr {
                        name: Arc::from(name),
                        fallback,
                    });
                }
            } else if let Some(name) = inner.split_whitespace().next()
                && !name.is_empty()
            {
                return Some(ContentSpec::Attr {
                    name: Arc::from(name),
                    fallback: None,
                });
            }
            return None;
        }
    }
    let mut out = String::new();
    for tok in tokens {
        // Ignore alt-text syntax `content: "x" / "alt"` after `/`.
        if tok == "/" {
            break;
        }
        let bytes = tok.as_bytes();
        if bytes.len() >= 2
            && ((bytes[0] == b'"' && bytes[bytes.len() - 1] == b'"')
                || (bytes[0] == b'\'' && bytes[bytes.len() - 1] == b'\''))
        {
            let inner = &tok[1..tok.len() - 1];
            unescape_css_string(inner, &mut out);
        } else {
            // Unsupported function/keyword (e.g. `counter(...)`, `attr(...)`, `url(...)`).
            return None;
        }
    }
    Some(ContentSpec::Text(Arc::from(out)))
}

/// Decodes CSS string escape sequences (e.g. `\a0 `, `\2022`, `\"`, `\\`) into `out`.
fn unescape_css_string(s: &str, out: &mut String) {
    let bytes = s.as_bytes();
    let n = bytes.len();
    let mut i = 0;
    while i < n {
        if bytes[i] == b'\\' && i + 1 < n {
            i += 1;
            if bytes[i] == b'\n' {
                // Escaped newline is a line continuation (ignored).
                i += 1;
                continue;
            }
            if bytes[i].is_ascii_hexdigit() {
                let hex_start = i;
                while i < n && i - hex_start < 6 && bytes[i].is_ascii_hexdigit() {
                    i += 1;
                }
                if let Ok(code) = u32::from_str_radix(&s[hex_start..i], 16)
                    && let Some(ch) = char::from_u32(code)
                    && code != 0
                {
                    out.push(ch);
                }
                // CSS Syntax §4.3.7: a single trailing whitespace after a hex escape is consumed.
                if i < n && matches!(bytes[i], b' ' | b'\t' | b'\n' | b'\r' | b'\x0c') {
                    if bytes[i] == b'\r' && i + 1 < n && bytes[i + 1] == b'\n' {
                        i += 2;
                    } else {
                        i += 1;
                    }
                }
            } else {
                let ch = s[i..].chars().next().unwrap();
                out.push(ch);
                i += ch.len_utf8();
            }
        } else if bytes[i] < 128 {
            out.push(bytes[i] as char);
            i += 1;
        } else {
            let ch = s[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }
}

/// Splits a CSS value into top-level whitespace-separated tokens (keeping `rgb(...)`, `url(...)`,
/// and quoted strings intact as single tokens).
pub fn split_css_tokens(val: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let bytes = val.as_bytes();
    let n = bytes.len();
    let mut i = 0;

    while i < n {
        while i < n && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= n {
            break;
        }
        let start = i;
        let mut paren = 0usize;
        let mut quote: u8 = 0;
        while i < n {
            let b = bytes[i];
            if quote != 0 {
                if b == b'\\' && i + 1 < n {
                    i += 2;
                    continue;
                }
                if b == quote {
                    quote = 0;
                }
                i += 1;
                continue;
            }
            match b {
                b'"' | b'\'' => quote = b,
                b'(' => paren += 1,
                b')' => paren = paren.saturating_sub(1),
                b if b.is_ascii_whitespace() && paren == 0 => break,
                _ => {}
            }
            i += 1;
        }
        out.push(&val[start..i]);
    }
    out
}

pub fn parse_display(val: &str) -> Option<Display> {
    let lower = val.trim().to_ascii_lowercase();
    match lower.as_str() {
        "block" | "flow-root" => Some(Display::Block),
        "flex" => Some(Display::Flex),
        "inline" => Some(Display::Inline),
        "inline-flex" => Some(Display::InlineFlex),
        "grid" => Some(Display::Grid),
        "inline-grid" => Some(Display::InlineGrid),
        "inline-block" | "inline-table" => Some(Display::InlineBlock),
        "none" => Some(Display::None),
        "list-item" => Some(Display::ListItem),
        "table" => Some(Display::Table),
        "table-row" => Some(Display::TableRow),
        "table-cell" => Some(Display::TableCell),
        "table-row-group" => Some(Display::TableRowGroup),
        "table-header-group" => Some(Display::TableHeaderGroup),
        "table-footer-group" => Some(Display::TableFooterGroup),
        "table-caption" => Some(Display::Block),
        _ => None,
    }
}

pub fn parse_length(val: &str, allow_auto: bool, allow_none: bool) -> Option<LengthSpec> {
    let s = val.trim();
    if s.is_empty() {
        return None;
    }
    if allow_auto && s.eq_ignore_ascii_case("auto") {
        return Some(LengthSpec::Auto);
    }
    if allow_none && s.eq_ignore_ascii_case("none") {
        return Some(LengthSpec::None);
    }
    if s == "0" || s == "+0" || s == "-0" || s == "0.0" {
        return Some(LengthSpec::Px(0.0));
    }
    if is_math_function(s) {
        let ctx = MathContext::default();
        return match eval_math_length(s, ctx)? {
            MathResult::Px(px) => Some(LengthSpec::Px(px)),
            MathResult::Percent(p) => Some(LengthSpec::Percent(p)),
            MathResult::Mixed { px, percent } => {
                if px.abs() < 1e-4 {
                    Some(LengthSpec::Percent(percent))
                } else if percent.abs() < 1e-4 {
                    Some(LengthSpec::Px(px))
                } else {
                    Some(LengthSpec::Px(px + percent * 0.01 * ctx.pct_basis))
                }
            }
        };
    }
    // Find split between numeric prefix and unit suffix
    let bytes = s.as_bytes();
    let mut split = 0;
    while split < bytes.len() {
        let b = bytes[split];
        if b.is_ascii_digit() || b == b'.' || ((b == b'-' || b == b'+') && split == 0) {
            split += 1;
        } else {
            break;
        }
    }
    // Optional scientific notation exponent (e.g. `3.40282e+38px`), without consuming `em`/`ex`.
    if split > 0 && split < bytes.len() && (bytes[split] == b'e' || bytes[split] == b'E') {
        let mut exp_end = split + 1;
        if exp_end < bytes.len() && (bytes[exp_end] == b'+' || bytes[exp_end] == b'-') {
            exp_end += 1;
        }
        let digit_start = exp_end;
        while exp_end < bytes.len() && bytes[exp_end].is_ascii_digit() {
            exp_end += 1;
        }
        if exp_end > digit_start {
            split = exp_end;
        }
    }
    if split == 0 {
        return None;
    }
    let num: f32 = s[..split].parse().ok()?;
    if !num.is_finite() {
        return None;
    }
    let unit = s[split..].trim();
    if unit.is_empty() {
        return if num == 0.0 {
            Some(LengthSpec::Px(0.0))
        } else {
            None
        };
    }
    if unit == "%" {
        return Some(LengthSpec::Percent(num));
    }
    if unit.eq_ignore_ascii_case("px") {
        Some(LengthSpec::Px(num))
    } else if unit.eq_ignore_ascii_case("em") {
        Some(LengthSpec::Em(num))
    } else if unit.eq_ignore_ascii_case("rem") {
        Some(LengthSpec::Rem(num))
    } else if unit.eq_ignore_ascii_case("ex") || unit.eq_ignore_ascii_case("ch") {
        Some(LengthSpec::Ex(num))
    } else if unit.eq_ignore_ascii_case("pt") {
        Some(LengthSpec::Px(num * (96.0 / 72.0)))
    } else if unit.eq_ignore_ascii_case("pc") {
        Some(LengthSpec::Px(num * 16.0))
    } else if unit.eq_ignore_ascii_case("in") {
        Some(LengthSpec::Px(num * 96.0))
    } else if unit.eq_ignore_ascii_case("cm") {
        Some(LengthSpec::Px(num * (96.0 / 2.54)))
    } else if unit.eq_ignore_ascii_case("mm") {
        Some(LengthSpec::Px(num * (96.0 / 25.4)))
    } else if unit.eq_ignore_ascii_case("vw") {
        Some(LengthSpec::Vw(num))
    } else if unit.eq_ignore_ascii_case("vh") {
        Some(LengthSpec::Vh(num))
    } else {
        None
    }
}

fn parse_two_lengths(val: &str, allow_auto: bool) -> Option<[LengthSpec; 2]> {
    let toks = split_css_tokens(val);
    match toks.len() {
        1 => {
            let v = parse_length(toks[0], allow_auto, false)?;
            Some([v, v])
        }
        2 => {
            let v0 = parse_length(toks[0], allow_auto, false)?;
            let v1 = parse_length(toks[1], allow_auto, false)?;
            Some([v0, v1])
        }
        _ => None,
    }
}

fn parse_four_lengths(val: &str, allow_auto: bool) -> Option<[LengthSpec; 4]> {
    let toks = split_css_tokens(val);
    let mut parsed = Vec::with_capacity(4);
    for t in toks {
        parsed.push(parse_length(t, allow_auto, false)?);
    }
    expand_box_edges(&parsed)
}

fn expand_box_edges<T: Copy>(vals: &[T]) -> Option<[T; 4]> {
    match vals.len() {
        1 => Some([vals[0], vals[0], vals[0], vals[0]]),
        2 => Some([vals[0], vals[1], vals[0], vals[1]]),
        3 => Some([vals[0], vals[1], vals[2], vals[1]]),
        4 => Some([vals[0], vals[1], vals[2], vals[3]]),
        _ => None,
    }
}

pub fn parse_border_width(val: &str) -> Option<LengthSpec> {
    let s = val.trim();
    if s.eq_ignore_ascii_case("thin") {
        Some(LengthSpec::Px(1.0))
    } else if s.eq_ignore_ascii_case("medium") {
        Some(LengthSpec::Px(3.0))
    } else if s.eq_ignore_ascii_case("thick") {
        Some(LengthSpec::Px(5.0))
    } else {
        parse_length(s, false, false)
    }
}

fn parse_four_border_widths(val: &str) -> Option<[LengthSpec; 4]> {
    let toks = split_css_tokens(val);
    let mut parsed = Vec::with_capacity(4);
    for t in toks {
        parsed.push(parse_border_width(t)?);
    }
    expand_box_edges(&parsed)
}

pub fn parse_border_style(val: &str) -> Option<BorderStyle> {
    let s = val.trim();
    if s.eq_ignore_ascii_case("none") {
        Some(BorderStyle::None)
    } else if s.eq_ignore_ascii_case("solid") {
        Some(BorderStyle::Solid)
    } else if s.eq_ignore_ascii_case("dashed") {
        Some(BorderStyle::Dashed)
    } else if s.eq_ignore_ascii_case("dotted") {
        Some(BorderStyle::Dotted)
    } else if s.eq_ignore_ascii_case("double") {
        Some(BorderStyle::Double)
    } else if s.eq_ignore_ascii_case("groove") {
        Some(BorderStyle::Groove)
    } else if s.eq_ignore_ascii_case("ridge") {
        Some(BorderStyle::Ridge)
    } else if s.eq_ignore_ascii_case("inset") {
        Some(BorderStyle::Inset)
    } else if s.eq_ignore_ascii_case("outset") {
        Some(BorderStyle::Outset)
    } else if s.eq_ignore_ascii_case("hidden") {
        Some(BorderStyle::Hidden)
    } else {
        None
    }
}

fn parse_four_border_styles(val: &str) -> Option<[BorderStyle; 4]> {
    let toks = split_css_tokens(val);
    let mut parsed = Vec::with_capacity(4);
    for t in toks {
        parsed.push(parse_border_style(t)?);
    }
    expand_box_edges(&parsed)
}

fn expand_border_shorthand(val: &str, side: Option<usize>, out: &mut Vec<PropertyValue>) {
    let toks = split_css_tokens(val);
    if toks.is_empty() {
        return;
    }
    let mut width: Option<LengthSpec> = None;
    let mut style: Option<BorderStyle> = None;
    let mut color: Option<ColorSpec> = None;

    for t in toks {
        if style.is_none()
            && let Some(s) = parse_border_style(t)
        {
            style = Some(s);
            continue;
        }
        if width.is_none()
            && let Some(w) = parse_border_width(t)
        {
            width = Some(w);
            continue;
        }
        if color.is_none()
            && let Some(c) = parse_color_spec(t)
        {
            color = Some(c);
        }
    }

    // Per CSS spec, `border: 0` or `border: none` resets style to None & width to 0;
    // `border: solid` implies default width `medium` (3px) unless specified.
    let final_style = style.unwrap_or(BorderStyle::None);
    let final_width = width.unwrap_or_else(|| {
        if final_style.is_visible() {
            LengthSpec::Px(3.0)
        } else {
            LengthSpec::Px(0.0)
        }
    });

    match side {
        None => {
            out.push(PropertyValue::BorderTopWidth(final_width));
            out.push(PropertyValue::BorderRightWidth(final_width));
            out.push(PropertyValue::BorderBottomWidth(final_width));
            out.push(PropertyValue::BorderLeftWidth(final_width));
            out.push(PropertyValue::BorderTopStyle(final_style));
            out.push(PropertyValue::BorderRightStyle(final_style));
            out.push(PropertyValue::BorderBottomStyle(final_style));
            out.push(PropertyValue::BorderLeftStyle(final_style));
        }
        Some(0) => {
            out.push(PropertyValue::BorderTopWidth(final_width));
            out.push(PropertyValue::BorderTopStyle(final_style));
        }
        Some(1) => {
            out.push(PropertyValue::BorderRightWidth(final_width));
            out.push(PropertyValue::BorderRightStyle(final_style));
        }
        Some(2) => {
            out.push(PropertyValue::BorderBottomWidth(final_width));
            out.push(PropertyValue::BorderBottomStyle(final_style));
        }
        Some(3) => {
            out.push(PropertyValue::BorderLeftWidth(final_width));
            out.push(PropertyValue::BorderLeftStyle(final_style));
        }
        _ => {}
    }

    if let Some(c) = color {
        out.push(PropertyValue::BorderColor(c));
    }
}

pub fn parse_color_spec(val: &str) -> Option<ColorSpec> {
    let s = val.trim();
    if s.eq_ignore_ascii_case("inherit") {
        Some(ColorSpec::Inherit)
    } else if s.eq_ignore_ascii_case("currentcolor") {
        Some(ColorSpec::CurrentColor)
    } else {
        parse_color(s).map(ColorSpec::Color)
    }
}

fn expand_background_shorthand(val: &str, out: &mut Vec<PropertyValue>) {
    // Per CSS Backgrounds & Borders, the `background` shorthand always resets `background-color`
    // to `transparent` and image/repeat/position/size to their initial values when omitted.
    if val.eq_ignore_ascii_case("none")
        || val.eq_ignore_ascii_case("initial")
        || val.eq_ignore_ascii_case("unset")
    {
        out.push(PropertyValue::BackgroundColor(ColorSpec::Color(
            Color::TRANSPARENT,
        )));
        out.push(PropertyValue::BackgroundImage(BackgroundImageSpec::None));
        out.push(PropertyValue::BackgroundSize(BackgroundSizeSpec::Auto));
        out.push(PropertyValue::BackgroundPosition(
            BackgroundPositionSpec::default(),
        ));
        out.push(PropertyValue::BackgroundRepeat(BackgroundRepeat::Repeat));
        return;
    }
    if val.eq_ignore_ascii_case("inherit") {
        out.push(PropertyValue::BackgroundColor(ColorSpec::Inherit));
        return;
    }
    let mut found_color = None;
    let mut found_image = None;
    let mut found_repeat = None;
    let mut pos_tokens: Vec<&str> = Vec::new();
    let mut size_tokens: Vec<&str> = Vec::new();
    let mut after_slash = false;

    for tok in split_css_tokens(val) {
        if tok == "/" {
            after_slash = true;
            continue;
        }
        if after_slash {
            size_tokens.push(tok);
            continue;
        }
        if found_image.is_none()
            && let Some(img) = parse_background_image(tok)
        {
            found_image = Some(img);
            continue;
        }
        if found_repeat.is_none()
            && let Some(rep) = parse_background_repeat(tok)
        {
            found_repeat = Some(rep);
            continue;
        }
        if found_color.is_none()
            && let Some(c) = parse_color_spec(tok)
        {
            found_color = Some(c);
            continue;
        }
        if is_bg_pos_token(tok) {
            pos_tokens.push(tok);
        }
    }

    out.push(PropertyValue::BackgroundColor(
        found_color.unwrap_or(ColorSpec::Color(Color::TRANSPARENT)),
    ));
    if let Some(img) = found_image {
        out.push(PropertyValue::BackgroundImage(img));
    }
    if let Some(rep) = found_repeat {
        out.push(PropertyValue::BackgroundRepeat(rep));
    }
    let has_layer_props =
        out.iter().any(|p| matches!(p, PropertyValue::BackgroundImage(_) | PropertyValue::BackgroundRepeat(_)))
            || !size_tokens.is_empty();
    if has_layer_props && !pos_tokens.is_empty() {
        let pos = parse_background_position(&pos_tokens.join(" ")).unwrap_or_default();
        out.push(PropertyValue::BackgroundPosition(pos));
    }
    if !size_tokens.is_empty()
        && let Some(size) = parse_background_size(&size_tokens.join(" "))
    {
        out.push(PropertyValue::BackgroundSize(size));
    }
}

fn is_bg_pos_token(tok: &str) -> bool {
    let low = tok.to_ascii_lowercase();
    matches!(
        low.as_str(),
        "left" | "center" | "right" | "top" | "bottom"
    ) || parse_length(tok, false, false).is_some()
}

pub fn parse_background_repeat(val: &str) -> Option<BackgroundRepeat> {
    match val.trim().to_ascii_lowercase().as_str() {
        "repeat" | "repeat repeat" => Some(BackgroundRepeat::Repeat),
        "repeat-x" | "repeat no-repeat" => Some(BackgroundRepeat::RepeatX),
        "repeat-y" | "no-repeat repeat" => Some(BackgroundRepeat::RepeatY),
        "no-repeat" | "no-repeat no-repeat" => Some(BackgroundRepeat::NoRepeat),
        _ => None,
    }
}

pub fn parse_background_size(val: &str) -> Option<BackgroundSizeSpec> {
    let s = val.trim();
    if s.eq_ignore_ascii_case("auto") {
        return Some(BackgroundSizeSpec::Auto);
    }
    if s.eq_ignore_ascii_case("cover") {
        return Some(BackgroundSizeSpec::Cover);
    }
    if s.eq_ignore_ascii_case("contain") {
        return Some(BackgroundSizeSpec::Contain);
    }
    let toks = split_css_tokens(s);
    if toks.is_empty() || toks.len() > 2 {
        return None;
    }
    let w = parse_length(toks[0], true, false)?;
    let h = if toks.len() == 2 {
        parse_length(toks[1], true, false)?
    } else {
        LengthSpec::Auto
    };
    Some(BackgroundSizeSpec::Explicit(w, h))
}

pub fn parse_background_position(val: &str) -> Option<BackgroundPositionSpec> {
    let toks = split_css_tokens(val.trim());
    if toks.is_empty() || toks.len() > 2 {
        return None;
    }
    let parse_axis = |tok: &str| -> Option<(Option<bool>, LengthSpec)> {
        match tok.to_ascii_lowercase().as_str() {
            "left" => Some((Some(true), LengthSpec::Percent(0.0))),
            "right" => Some((Some(true), LengthSpec::Percent(100.0))),
            "top" => Some((Some(false), LengthSpec::Percent(0.0))),
            "bottom" => Some((Some(false), LengthSpec::Percent(100.0))),
            "center" => Some((None, LengthSpec::Percent(50.0))),
            _ => parse_length(tok, false, false).map(|l| (None, l)),
        }
    };
    if toks.len() == 1 {
        let (axis, len) = parse_axis(toks[0])?;
        return Some(match axis {
            Some(false) => BackgroundPositionSpec {
                x: LengthSpec::Percent(50.0),
                y: len,
            },
            _ => BackgroundPositionSpec {
                x: len,
                y: LengthSpec::Percent(50.0),
            },
        });
    }
    let (a0, l0) = parse_axis(toks[0])?;
    let (a1, l1) = parse_axis(toks[1])?;
    if a0 == Some(false) || a1 == Some(true) {
        Some(BackgroundPositionSpec { x: l1, y: l0 })
    } else {
        Some(BackgroundPositionSpec { x: l0, y: l1 })
    }
}

pub fn parse_background_image(val: &str) -> Option<BackgroundImageSpec> {
    let s = val.trim();
    if s.eq_ignore_ascii_case("none") {
        return Some(BackgroundImageSpec::None);
    }
    let low = s.to_ascii_lowercase();
    if low.starts_with("url(") && s.ends_with(')') {
        let inner = s[4..s.len() - 1].trim();
        let unquoted = inner
            .strip_prefix('"')
            .and_then(|v| v.strip_suffix('"'))
            .or_else(|| inner.strip_prefix('\'').and_then(|v| v.strip_suffix('\'')))
            .unwrap_or(inner);
        return Some(BackgroundImageSpec::Url(Arc::from(unquoted)));
    }
    if low.starts_with("linear-gradient(") && s.ends_with(')') {
        let inner = s["linear-gradient(".len()..s.len() - 1].trim();
        return parse_linear_gradient(inner, false);
    }
    if low.starts_with("repeating-linear-gradient(") && s.ends_with(')') {
        let inner = s["repeating-linear-gradient(".len()..s.len() - 1].trim();
        return parse_linear_gradient(inner, true);
    }
    if low.starts_with("radial-gradient(") && s.ends_with(')') {
        let inner = s["radial-gradient(".len()..s.len() - 1].trim();
        return parse_radial_gradient(inner, false);
    }
    if low.starts_with("repeating-radial-gradient(") && s.ends_with(')') {
        let inner = s["repeating-radial-gradient(".len()..s.len() - 1].trim();
        return parse_radial_gradient(inner, true);
    }
    None
}

fn parse_gradient_angle(tok: &str) -> Option<f32> {
    let low = tok.trim().to_ascii_lowercase();
    if let Some(rest) = low.strip_prefix("to ") {
        let mut dx = 0i32;
        let mut dy = 0i32;
        for part in rest.split_whitespace() {
            match part {
                "top" => dy -= 1,
                "bottom" => dy += 1,
                "left" => dx -= 1,
                "right" => dx += 1,
                _ => return None,
            }
        }
        return match (dx, dy) {
            (0, -1) => Some(0.0),
            (1, -1) => Some(45.0),
            (1, 0) => Some(90.0),
            (1, 1) => Some(135.0),
            (0, 1) => Some(180.0),
            (-1, 1) => Some(225.0),
            (-1, 0) => Some(270.0),
            (-1, -1) => Some(315.0),
            _ => None,
        };
    }
    if let Some(v) = low.strip_suffix("deg") {
        return v.trim().parse::<f32>().ok().filter(|f| f.is_finite());
    }
    if let Some(v) = low.strip_suffix("turn") {
        return v
            .trim()
            .parse::<f32>()
            .ok()
            .filter(|f| f.is_finite())
            .map(|f| f * 360.0);
    }
    if let Some(v) = low.strip_suffix("rad") {
        return v
            .trim()
            .parse::<f32>()
            .ok()
            .filter(|f| f.is_finite())
            .map(|f| f * (180.0 / std::f32::consts::PI));
    }
    if let Some(v) = low.strip_suffix("grad") {
        return v
            .trim()
            .parse::<f32>()
            .ok()
            .filter(|f| f.is_finite())
            .map(|f| f * 0.9);
    }
    None
}

fn parse_gradient_stop(tok: &str) -> Option<(ColorSpec, Option<LengthSpec>)> {
    let parts = split_css_tokens(tok.trim());
    if parts.is_empty() || parts.len() > 2 {
        return None;
    }
    let color = parse_color_spec(parts[0])?;
    let pos = if parts.len() == 2 {
        Some(parse_length(parts[1], false, false)?)
    } else {
        None
    };
    Some((color, pos))
}

fn parse_linear_gradient(inner: &str, repeating: bool) -> Option<BackgroundImageSpec> {
    let args = split_func_args(inner);
    if args.len() < 2 {
        return None;
    }
    let (angle_deg, stop_start) = if let Some(ang) = parse_gradient_angle(args[0]) {
        (ang, 1)
    } else {
        (180.0, 0)
    };
    if args.len() - stop_start < 2 {
        return None;
    }
    let mut stops = Vec::with_capacity(args.len() - stop_start);
    for s in &args[stop_start..] {
        stops.push(parse_gradient_stop(s)?);
    }
    Some(BackgroundImageSpec::LinearGradient {
        angle_deg,
        repeating,
        stops: Arc::from(stops),
    })
}

fn parse_radial_gradient(inner: &str, repeating: bool) -> Option<BackgroundImageSpec> {
    let args = split_func_args(inner);
    if args.len() < 2 {
        return None;
    }
    let mut is_circle = false;
    let mut cx = LengthSpec::Percent(50.0);
    let mut cy = LengthSpec::Percent(50.0);
    let mut stop_start = 0;

    if parse_gradient_stop(args[0]).is_none() {
        stop_start = 1;
        let header = args[0].trim();
        let low = header.to_ascii_lowercase();
        is_circle = low.contains("circle");
        if let Some(at_idx) = low.find("at ") {
            let pos_str = header[at_idx + 3..].trim();
            if let Some(pos) = parse_background_position(pos_str) {
                cx = pos.x;
                cy = pos.y;
            }
        }
    }
    if args.len() - stop_start < 2 {
        return None;
    }
    let mut stops = Vec::with_capacity(args.len() - stop_start);
    for s in &args[stop_start..] {
        stops.push(parse_gradient_stop(s)?);
    }
    Some(BackgroundImageSpec::RadialGradient {
        cx,
        cy,
        is_circle,
        repeating,
        stops: Arc::from(stops),
    })
}

fn expand_font_shorthand(val: &str, out: &mut Vec<PropertyValue>) {
    // CSS `font` shorthand: `[style] [variant] [weight] size[/line-height] family`
    let toks = split_css_tokens(val);
    if toks.is_empty() {
        return;
    }
    let mut idx = 0;
    let mut style = FontStyle::Normal;
    let mut weight = FontWeightSpec::Value(400);

    while idx < toks.len() {
        let t = toks[idx];
        if let Some(s) = parse_font_style(t) {
            style = s;
            idx += 1;
            continue;
        }
        if t.eq_ignore_ascii_case("small-caps") || t.eq_ignore_ascii_case("normal") {
            idx += 1;
            continue;
        }
        if let Some(w) = parse_font_weight(t) {
            weight = w;
            idx += 1;
            continue;
        }
        break;
    }

    if idx >= toks.len() {
        return;
    }
    let size_tok = toks[idx];
    let (size_part, lh_part) = match size_tok.split_once('/') {
        Some((a, b)) => (a, Some(b)),
        None => (size_tok, None),
    };
    let Some(fs) = parse_font_size(size_part) else {
        return;
    };
    out.push(PropertyValue::FontStyle(style));
    out.push(PropertyValue::FontWeight(weight));
    out.push(PropertyValue::FontSize(fs));
    if let Some(lh_str) = lh_part
        && let Some(lh) = parse_line_height(lh_str)
    {
        out.push(PropertyValue::LineHeight(lh));
    }
    if idx + 1 < toks.len() {
        let family_rest = toks[idx + 1..].join(" ");
        if let Some(ff) = parse_font_family(&family_rest) {
            out.push(PropertyValue::FontFamily(ff));
        }
    }
}

pub fn parse_font_size(val: &str) -> Option<FontSizeSpec> {
    let s = val.trim();
    if s.eq_ignore_ascii_case("inherit") {
        return Some(FontSizeSpec::Inherit);
    }
    if s.eq_ignore_ascii_case("smaller") {
        return Some(FontSizeSpec::Smaller);
    }
    if s.eq_ignore_ascii_case("larger") {
        return Some(FontSizeSpec::Larger);
    }
    let kw_px = if s.eq_ignore_ascii_case("xx-small") {
        Some(9.0)
    } else if s.eq_ignore_ascii_case("x-small") {
        Some(10.0)
    } else if s.eq_ignore_ascii_case("small") {
        Some(13.0)
    } else if s.eq_ignore_ascii_case("medium") {
        Some(16.0)
    } else if s.eq_ignore_ascii_case("large") {
        Some(18.0)
    } else if s.eq_ignore_ascii_case("x-large") {
        Some(24.0)
    } else if s.eq_ignore_ascii_case("xx-large") {
        Some(32.0)
    } else {
        None
    };
    if let Some(px) = kw_px {
        return Some(FontSizeSpec::Length(LengthSpec::Px(px)));
    }
    parse_length(s, false, false).map(FontSizeSpec::Length)
}

pub fn parse_font_weight(val: &str) -> Option<FontWeightSpec> {
    let s = val.trim();
    if s.eq_ignore_ascii_case("normal") {
        Some(FontWeightSpec::Value(400))
    } else if s.eq_ignore_ascii_case("bold") {
        Some(FontWeightSpec::Value(700))
    } else if s.eq_ignore_ascii_case("bolder") {
        Some(FontWeightSpec::Bolder)
    } else if s.eq_ignore_ascii_case("lighter") {
        Some(FontWeightSpec::Lighter)
    } else if s.eq_ignore_ascii_case("inherit") {
        Some(FontWeightSpec::Inherit)
    } else if let Ok(n) = s.parse::<u16>()
        && (1..=1000).contains(&n)
    {
        Some(FontWeightSpec::Value(n))
    } else {
        None
    }
}

pub fn parse_font_style(val: &str) -> Option<FontStyle> {
    let s = val.trim();
    if s.eq_ignore_ascii_case("normal") {
        Some(FontStyle::Normal)
    } else if s.eq_ignore_ascii_case("italic") || s.eq_ignore_ascii_case("oblique") {
        Some(FontStyle::Italic)
    } else {
        None
    }
}

pub fn parse_font_family(val: &str) -> Option<FontFamily> {
    for raw in val.split(',') {
        let f = raw.trim().trim_matches(|c| c == '"' || c == '\'').to_ascii_lowercase();
        if f.is_empty() {
            continue;
        }
        if f == "monospace"
            || f.contains("mono")
            || f.contains("courier")
            || f.contains("consolas")
            || f.contains("menlo")
            || f.contains("monaco")
            || f.contains("fixed")
            || f.contains("terminal")
        {
            return Some(FontFamily::Monospace);
        }
        if f == "sans-serif"
            || f.contains("sans")
            || f.contains("arial")
            || f.contains("helvetica")
            || f.contains("verdana")
            || f.contains("geneva")
            || f.contains("tahoma")
            || f.contains("segoe")
            || f.contains("roboto")
            || f.contains("inter")
            || f.contains("system-ui")
            || f.contains("ubuntu")
            || f.contains("cantarell")
        {
            return Some(FontFamily::Sans);
        }
        if f == "serif"
            || f.contains("serif")
            || f.contains("times")
            || f.contains("georgia")
            || f.contains("garamond")
            || f.contains("palatino")
            || f.contains("cambria")
            || f.contains("linux libertine")
        {
            return Some(FontFamily::Serif);
        }
    }
    None
}

pub fn parse_line_height(val: &str) -> Option<LineHeightSpec> {
    let s = val.trim();
    if s.eq_ignore_ascii_case("normal") {
        return Some(LineHeightSpec::Normal);
    }
    if s.eq_ignore_ascii_case("inherit") {
        return Some(LineHeightSpec::Inherit);
    }
    if let Ok(n) = s.parse::<f32>()
        && n.is_finite()
        && n >= 0.0
    {
        return Some(LineHeightSpec::Number(n));
    }
    parse_length(s, false, false).map(LineHeightSpec::Length)
}

pub fn parse_text_align(val: &str) -> Option<TextAlign> {
    let s = val.trim();
    if s.eq_ignore_ascii_case("left") || s.eq_ignore_ascii_case("start") {
        Some(TextAlign::Left)
    } else if s.eq_ignore_ascii_case("right") || s.eq_ignore_ascii_case("end") {
        Some(TextAlign::Right)
    } else if s.eq_ignore_ascii_case("center") || s.eq_ignore_ascii_case("-webkit-center") {
        Some(TextAlign::Center)
    } else if s.eq_ignore_ascii_case("justify") {
        Some(TextAlign::Justify)
    } else {
        None
    }
}

pub fn parse_text_decoration(val: &str) -> Option<TextDecoration> {
    for tok in split_css_tokens(val) {
        if tok.eq_ignore_ascii_case("none") {
            return Some(TextDecoration::None);
        } else if tok.eq_ignore_ascii_case("underline") {
            return Some(TextDecoration::Underline);
        } else if tok.eq_ignore_ascii_case("line-through") {
            return Some(TextDecoration::LineThrough);
        } else if tok.eq_ignore_ascii_case("overline") {
            return Some(TextDecoration::Overline);
        }
    }
    None
}

pub fn parse_white_space(val: &str) -> Option<WhiteSpace> {
    let s = val.trim();
    if s.eq_ignore_ascii_case("normal") {
        Some(WhiteSpace::Normal)
    } else if s.eq_ignore_ascii_case("pre") {
        Some(WhiteSpace::Pre)
    } else if s.eq_ignore_ascii_case("nowrap") {
        Some(WhiteSpace::NoWrap)
    } else if s.eq_ignore_ascii_case("pre-wrap") || s.eq_ignore_ascii_case("pre-line") {
        Some(WhiteSpace::PreWrap)
    } else {
        None
    }
}

pub fn parse_vertical_align(val: &str) -> Option<VerticalAlign> {
    let s = val.trim();
    if s.eq_ignore_ascii_case("baseline") {
        Some(VerticalAlign::Baseline)
    } else if s.eq_ignore_ascii_case("top") || s.eq_ignore_ascii_case("text-top") {
        Some(VerticalAlign::Top)
    } else if s.eq_ignore_ascii_case("middle") {
        Some(VerticalAlign::Middle)
    } else if s.eq_ignore_ascii_case("bottom") || s.eq_ignore_ascii_case("text-bottom") {
        Some(VerticalAlign::Bottom)
    } else if s.eq_ignore_ascii_case("sub") {
        Some(VerticalAlign::Sub)
    } else if s.eq_ignore_ascii_case("super") {
        Some(VerticalAlign::Super)
    } else {
        None
    }
}

pub fn parse_list_style_type(val: &str) -> Option<ListStyleType> {
    let s = val.trim();
    if s.eq_ignore_ascii_case("none") {
        Some(ListStyleType::None)
    } else if s.eq_ignore_ascii_case("disc") {
        Some(ListStyleType::Disc)
    } else if s.eq_ignore_ascii_case("circle") {
        Some(ListStyleType::Circle)
    } else if s.eq_ignore_ascii_case("square") {
        Some(ListStyleType::Square)
    } else if s.eq_ignore_ascii_case("decimal") || s.eq_ignore_ascii_case("decimal-leading-zero")
    {
        Some(ListStyleType::Decimal)
    } else {
        None
    }
}

fn expand_list_style_shorthand(val: &str, out: &mut Vec<PropertyValue>) {
    for tok in split_css_tokens(val) {
        if let Some(ls) = parse_list_style_type(tok) {
            out.push(PropertyValue::ListStyleType(ls));
            return;
        }
    }
}

pub fn parse_overflow(val: &str) -> Option<Overflow> {
    let s = val.trim();
    if s.eq_ignore_ascii_case("visible") {
        Some(Overflow::Visible)
    } else if s.eq_ignore_ascii_case("hidden") || s.eq_ignore_ascii_case("clip") {
        Some(Overflow::Hidden)
    } else if s.eq_ignore_ascii_case("scroll") {
        Some(Overflow::Scroll)
    } else if s.eq_ignore_ascii_case("auto") {
        Some(Overflow::Auto)
    } else {
        None
    }
}

/// Parses CSS `quotes` (`auto`, `none`, or pairs of quoted strings).
pub fn parse_quotes(val: &str) -> Option<crate::style::Quotes> {
    let s = val.trim();
    if s.eq_ignore_ascii_case("auto") {
        return Some(crate::style::Quotes::Auto);
    }
    if s.eq_ignore_ascii_case("none") {
        return Some(crate::style::Quotes::None);
    }
    let mut strings = Vec::new();
    let mut chars = s.chars().peekable();
    while let Some(&ch) = chars.peek() {
        if ch.is_ascii_whitespace() {
            chars.next();
            continue;
        }
        if ch != '"' && ch != '\'' {
            return None;
        }
        let quote = chars.next().unwrap();
        let mut buf = String::new();
        let mut closed = false;
        while let Some(c) = chars.next() {
            if c == '\\' {
                if let Some(esc) = chars.next() {
                    buf.push(esc);
                }
            } else if c == quote {
                closed = true;
                break;
            } else {
                buf.push(c);
            }
        }
        if !closed {
            return None;
        }
        strings.push(buf);
    }
    if strings.is_empty() || strings.len() % 2 != 0 {
        return None;
    }
    let pairs = strings
        .as_chunks::<2>()
        .0
        .iter()
        .map(|[open, close]| (open.clone(), close.clone()))
        .collect();
    Some(crate::style::Quotes::Pairs(pairs))
}

/// Parses CSS `text-underline-offset` (`auto`, `<length>`, or `<percentage>`).
pub fn parse_text_underline_offset(val: &str) -> Option<crate::style::TextUnderlineOffset> {
    let s = val.trim();
    if s.eq_ignore_ascii_case("auto") {
        return Some(crate::style::TextUnderlineOffset::Auto);
    }
    match parse_length(s, true, true)? {
        LengthSpec::Px(px) => Some(crate::style::TextUnderlineOffset::Length(px)),
        LengthSpec::Percent(pct) => Some(crate::style::TextUnderlineOffset::Percent(pct)),
        LengthSpec::Em(em) => Some(crate::style::TextUnderlineOffset::Length(em * 16.0)),
        LengthSpec::Rem(rem) => Some(crate::style::TextUnderlineOffset::Length(rem * 16.0)),
        _ => None,
    }
}

/// Parses CSS `isolation` (`auto` | `isolate`).
pub fn parse_isolation(val: &str) -> Option<crate::style::Isolation> {
    let s = val.trim();
    if s.eq_ignore_ascii_case("auto") {
        Some(crate::style::Isolation::Auto)
    } else if s.eq_ignore_ascii_case("isolate") {
        Some(crate::style::Isolation::Isolate)
    } else {
        None
    }
}

/// Parses CSS `mix-blend-mode`.
pub fn parse_mix_blend_mode(val: &str) -> Option<crate::style::MixBlendMode> {
    use crate::style::MixBlendMode;
    match val.trim().to_ascii_lowercase().as_str() {
        "normal" => Some(MixBlendMode::Normal),
        "multiply" => Some(MixBlendMode::Multiply),
        "screen" => Some(MixBlendMode::Screen),
        "overlay" => Some(MixBlendMode::Overlay),
        "darken" => Some(MixBlendMode::Darken),
        "lighten" => Some(MixBlendMode::Lighten),
        "color-dodge" => Some(MixBlendMode::ColorDodge),
        "color-burn" => Some(MixBlendMode::ColorBurn),
        "hard-light" => Some(MixBlendMode::HardLight),
        "soft-light" => Some(MixBlendMode::SoftLight),
        "difference" => Some(MixBlendMode::Difference),
        "exclusion" => Some(MixBlendMode::Exclusion),
        "hue" => Some(MixBlendMode::Hue),
        "saturation" => Some(MixBlendMode::Saturation),
        "color" => Some(MixBlendMode::Color),
        "luminosity" => Some(MixBlendMode::Luminosity),
        _ => None,
    }
}

/// Parses CSS `backdrop-filter` (`none` or space-separated filter functions).
pub fn parse_backdrop_filter(val: &str) -> Option<crate::style::BackdropFilter> {
    use crate::style::{BackdropFilter, BackdropFilterFunc};
    let s = val.trim();
    if s.eq_ignore_ascii_case("none") {
        return Some(BackdropFilter::None);
    }
    let mut funcs = Vec::new();
    let mut rest = s;
    while !rest.is_empty() {
        rest = rest.trim_start();
        if rest.is_empty() {
            break;
        }
        let open = rest.find('(')?;
        let name = rest[..open].trim().to_ascii_lowercase();
        let after_open = &rest[open + 1..];
        let close = after_open.find(')')?;
        let arg = after_open[..close].trim();
        let func = match name.as_str() {
            "blur" => {
                let px = if arg == "0" {
                    0.0
                } else {
                    match parse_length(arg, false, false)? {
                        LengthSpec::Px(v) => v,
                        _ => return None,
                    }
                };
                BackdropFilterFunc::Blur(px)
            }
            "brightness" | "contrast" | "opacity" | "grayscale" | "invert" | "sepia"
            | "saturate" => {
                let v = if let Some(pct) = arg.strip_suffix('%') {
                    pct.trim().parse::<f32>().ok()? / 100.0
                } else {
                    arg.parse::<f32>().ok()?
                };
                match name.as_str() {
                    "brightness" => BackdropFilterFunc::Brightness(v),
                    "contrast" => BackdropFilterFunc::Contrast(v),
                    "opacity" => BackdropFilterFunc::Opacity(v),
                    "grayscale" => BackdropFilterFunc::Grayscale(v),
                    "invert" => BackdropFilterFunc::Invert(v),
                    "sepia" => BackdropFilterFunc::Sepia(v),
                    "saturate" => BackdropFilterFunc::Saturate(v),
                    _ => unreachable!(),
                }
            }
            _ => return None,
        };
        funcs.push(func);
        rest = &after_open[close + 1..];
    }
    if funcs.is_empty() {
        None
    } else {
        Some(BackdropFilter::List(funcs))
    }
}

/// Parses CSS `empty-cells` (`show` | `hide`).
pub fn parse_empty_cells(val: &str) -> Option<crate::style::EmptyCells> {
    let s = val.trim();
    if s.eq_ignore_ascii_case("show") {
        Some(crate::style::EmptyCells::Show)
    } else if s.eq_ignore_ascii_case("hide") {
        Some(crate::style::EmptyCells::Hide)
    } else {
        None
    }
}

/// Parses a quoted string `list-style-type` value (e.g. `"MMMM"` or `'->'`).
pub fn parse_list_style_type_string(val: &str) -> Option<String> {
    let s = val.trim();
    if s.len() >= 2
        && ((s.starts_with('"') && s.ends_with('"')) || (s.starts_with('\'') && s.ends_with('\'')))
    {
        Some(s[1..s.len() - 1].to_string())
    } else {
        None
    }
}

/// Returns `true` when `display` specifies `inline list-item` (in either order).
pub fn parse_display_inline_list_item(val: &str) -> bool {
    let tokens: Vec<&str> = val.split_whitespace().collect();
    tokens.len() == 2
        && ((tokens[0].eq_ignore_ascii_case("inline")
            && tokens[1].eq_ignore_ascii_case("list-item"))
            || (tokens[0].eq_ignore_ascii_case("list-item")
                && tokens[1].eq_ignore_ascii_case("inline")))
}

pub fn parse_position(val: &str) -> Option<Position> {
    let s = val.trim();
    if s.eq_ignore_ascii_case("static") {
        Some(Position::Static)
    } else if s.eq_ignore_ascii_case("relative") {
        Some(Position::Relative)
    } else if s.eq_ignore_ascii_case("sticky") || s.eq_ignore_ascii_case("-webkit-sticky") {
        Some(Position::Sticky)
    } else if s.eq_ignore_ascii_case("absolute") {
        Some(Position::Absolute)
    } else if s.eq_ignore_ascii_case("fixed") {
        Some(Position::Fixed)
    } else {
        None
    }
}

pub fn parse_flex_direction(val: &str) -> Option<FlexDirection> {
    let s = val.trim();
    if s.eq_ignore_ascii_case("row") {
        Some(FlexDirection::Row)
    } else if s.eq_ignore_ascii_case("row-reverse") {
        Some(FlexDirection::RowReverse)
    } else if s.eq_ignore_ascii_case("column") {
        Some(FlexDirection::Column)
    } else if s.eq_ignore_ascii_case("column-reverse") {
        Some(FlexDirection::ColumnReverse)
    } else {
        None
    }
}

pub fn parse_flex_wrap(val: &str) -> Option<FlexWrap> {
    let s = val.trim();
    if s.eq_ignore_ascii_case("nowrap") {
        Some(FlexWrap::NoWrap)
    } else if s.eq_ignore_ascii_case("wrap") {
        Some(FlexWrap::Wrap)
    } else if s.eq_ignore_ascii_case("wrap-reverse") {
        Some(FlexWrap::WrapReverse)
    } else {
        None
    }
}

pub fn parse_justify_content(val: &str) -> Option<JustifyContent> {
    let s = val.trim();
    if s.eq_ignore_ascii_case("flex-start")
        || s.eq_ignore_ascii_case("start")
        || s.eq_ignore_ascii_case("left")
    {
        Some(JustifyContent::FlexStart)
    } else if s.eq_ignore_ascii_case("flex-end")
        || s.eq_ignore_ascii_case("end")
        || s.eq_ignore_ascii_case("right")
    {
        Some(JustifyContent::FlexEnd)
    } else if s.eq_ignore_ascii_case("center") {
        Some(JustifyContent::Center)
    } else if s.eq_ignore_ascii_case("space-between") {
        Some(JustifyContent::SpaceBetween)
    } else if s.eq_ignore_ascii_case("space-around") {
        Some(JustifyContent::SpaceAround)
    } else if s.eq_ignore_ascii_case("space-evenly") {
        Some(JustifyContent::SpaceEvenly)
    } else {
        None
    }
}

pub fn parse_align_items(val: &str) -> Option<AlignItems> {
    let s = val.trim();
    if s.eq_ignore_ascii_case("stretch") || s.eq_ignore_ascii_case("normal") {
        Some(AlignItems::Stretch)
    } else if s.eq_ignore_ascii_case("flex-start")
        || s.eq_ignore_ascii_case("start")
        || s.eq_ignore_ascii_case("self-start")
    {
        Some(AlignItems::FlexStart)
    } else if s.eq_ignore_ascii_case("flex-end")
        || s.eq_ignore_ascii_case("end")
        || s.eq_ignore_ascii_case("self-end")
    {
        Some(AlignItems::FlexEnd)
    } else if s.eq_ignore_ascii_case("center") {
        Some(AlignItems::Center)
    } else if s.eq_ignore_ascii_case("baseline") {
        Some(AlignItems::Baseline)
    } else {
        None
    }
}

fn expand_flex_shorthand(val: &str, out: &mut Vec<PropertyValue>) {
    let s = val.trim();
    if s.eq_ignore_ascii_case("none") {
        out.push(PropertyValue::FlexGrow(0.0));
        out.push(PropertyValue::FlexShrink(0.0));
        out.push(PropertyValue::FlexBasis(LengthSpec::Auto));
        return;
    }
    if s.eq_ignore_ascii_case("auto") {
        out.push(PropertyValue::FlexGrow(1.0));
        out.push(PropertyValue::FlexShrink(1.0));
        out.push(PropertyValue::FlexBasis(LengthSpec::Auto));
        return;
    }
    if s.eq_ignore_ascii_case("initial") {
        out.push(PropertyValue::FlexGrow(0.0));
        out.push(PropertyValue::FlexShrink(1.0));
        out.push(PropertyValue::FlexBasis(LengthSpec::Auto));
        return;
    }
    let toks = split_css_tokens(s);
    match toks.len() {
        1 => {
            if let Ok(g) = toks[0].parse::<f32>()
                && g.is_finite()
                && g >= 0.0
            {
                out.push(PropertyValue::FlexGrow(g));
                out.push(PropertyValue::FlexShrink(1.0));
                out.push(PropertyValue::FlexBasis(LengthSpec::Px(0.0)));
            } else if let Some(b) = parse_length(toks[0], true, false) {
                out.push(PropertyValue::FlexGrow(1.0));
                out.push(PropertyValue::FlexShrink(1.0));
                out.push(PropertyValue::FlexBasis(b));
            }
        }
        2 => {
            if let Ok(g) = toks[0].parse::<f32>()
                && g.is_finite()
                && g >= 0.0
            {
                if let Ok(sh) = toks[1].parse::<f32>()
                    && sh.is_finite()
                    && sh >= 0.0
                {
                    out.push(PropertyValue::FlexGrow(g));
                    out.push(PropertyValue::FlexShrink(sh));
                    out.push(PropertyValue::FlexBasis(LengthSpec::Px(0.0)));
                } else if let Some(b) = parse_length(toks[1], true, false) {
                    out.push(PropertyValue::FlexGrow(g));
                    out.push(PropertyValue::FlexShrink(1.0));
                    out.push(PropertyValue::FlexBasis(b));
                }
            }
        }
        3 => {
            if let Ok(g) = toks[0].parse::<f32>()
                && let Ok(sh) = toks[1].parse::<f32>()
                && let Some(b) = parse_length(toks[2], true, false)
                && g.is_finite()
                && g >= 0.0
                && sh.is_finite()
                && sh >= 0.0
            {
                out.push(PropertyValue::FlexGrow(g));
                out.push(PropertyValue::FlexShrink(sh));
                out.push(PropertyValue::FlexBasis(b));
            }
        }
        _ => {}
    }
}

/// Parses CSS `clip: rect(top, right, bottom, left)` / `clip: auto`, returning `Some(true)`
/// when the clip rectangle collapses to a screen-reader-only (`<= 1px`) region.
pub fn parse_clip_sr_only(val: &str) -> Option<bool> {
    let s = val.trim();
    if s.eq_ignore_ascii_case("auto") {
        return Some(false);
    }
    let lower = s.to_ascii_lowercase();
    let inner = lower.strip_prefix("rect(")?.strip_suffix(')')?.trim();
    let parts: Vec<&str> = if inner.contains(',') {
        inner.split(',').map(str::trim).filter(|p| !p.is_empty()).collect()
    } else {
        inner.split_ascii_whitespace().collect()
    };
    if parts.len() != 4 {
        return None;
    }
    let parse_px = |tok: &str| -> Option<f32> {
        if tok.eq_ignore_ascii_case("auto") {
            return None;
        }
        let num = tok.trim_end_matches("px").trim();
        num.parse::<f32>().ok().filter(|v| v.is_finite())
    };
    let top = parse_px(parts[0]);
    let right = parse_px(parts[1]);
    let bottom = parse_px(parts[2]);
    let left = parse_px(parts[3]);
    let horiz_collapsed = match (left, right) {
        (Some(l), Some(r)) => (r - l) <= 1.0,
        _ => false,
    };
    let vert_collapsed = match (top, bottom) {
        (Some(t), Some(b)) => (b - t) <= 1.0,
        _ => false,
    };
    Some(horiz_collapsed || vert_collapsed)
}

/// Parses CSS `clip-path: inset(50%)` / `clip-path: rect(0 0 0 0)` / `clip-path: none`,
/// detecting sr-only collapse.
pub fn parse_clip_path_sr_only(val: &str) -> Option<bool> {
    let s = val.trim();
    if s.eq_ignore_ascii_case("none") {
        return Some(false);
    }
    let lower = s.to_ascii_lowercase();
    if lower.starts_with("rect(") {
        return parse_clip_sr_only(s);
    }
    if let Some(inner) = lower.strip_prefix("inset(").and_then(|r| r.strip_suffix(')')) {
        let first = inner.split_ascii_whitespace().next()?.trim();
        if let Some(pct) = first.strip_suffix('%')
            && let Ok(v) = pct.trim().parse::<f32>()
            && v >= 50.0
        {
            return Some(true);
        }
    }
    None
}

/// Splits comma-separated arguments inside a CSS function call while respecting nested parentheses.
fn split_func_args(inner: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let bytes = inner.as_bytes();
    let mut depth = 0usize;
    let mut start = 0usize;
    for (i, &b) in bytes.iter().enumerate() {
        match b {
            b'(' => depth += 1,
            b')' => depth = depth.saturating_sub(1),
            b',' if depth == 0 => {
                parts.push(inner[start..i].trim());
                start = i + 1;
            }
            _ => {}
        }
    }
    let tail = inner[start..].trim();
    if !tail.is_empty() || !parts.is_empty() {
        parts.push(tail);
    }
    parts
}

/// Parses CSS `transform: none | translate(x[, y]) | translateX(x) | translateY(y) | translate3d(x, y, z)`.
pub fn parse_transform(val: &str) -> Option<TransformSpec> {
    let s = val.trim();
    if s.is_empty() {
        return None;
    }
    if s.eq_ignore_ascii_case("none") {
        return Some(TransformSpec::None);
    }

    let mut tx: Option<LengthSpec> = None;
    let mut ty: Option<LengthSpec> = None;
    let mut has_other = false;

    for tok in split_css_tokens(s) {
        let Some(open) = tok.find('(') else {
            continue;
        };
        if !tok.ends_with(')') {
            continue;
        }
        let func = tok[..open].trim().to_ascii_lowercase();
        let inner = tok[open + 1..tok.len() - 1].trim();
        match func.as_str() {
            "translatex" => {
                if let Some(x) = parse_length(inner, false, false) {
                    tx = Some(x);
                }
            }
            "translatey" => {
                if let Some(y) = parse_length(inner, false, false) {
                    ty = Some(y);
                }
            }
            "translate" => {
                let args = split_func_args(inner);
                match args.len() {
                    1 => {
                        if let Some(x) = parse_length(args[0], false, false) {
                            tx = Some(x);
                        }
                    }
                    2 => {
                        if let Some(x) = parse_length(args[0], false, false)
                            && let Some(y) = parse_length(args[1], false, false)
                        {
                            tx = Some(x);
                            ty = Some(y);
                        }
                    }
                    _ => {}
                }
            }
            "translate3d" => {
                let args = split_func_args(inner);
                if args.len() == 3
                    && let Some(x) = parse_length(args[0], false, false)
                    && let Some(y) = parse_length(args[1], false, false)
                    && parse_length(args[2], false, false).is_some()
                {
                    tx = Some(x);
                    ty = Some(y);
                }
            }
            "rotate" | "rotatex" | "rotatey" | "rotatez" | "rotate3d" | "scale" | "scalex"
            | "scaley" | "scalez" | "scale3d" | "skew" | "skewx" | "skewy" | "matrix"
            | "matrix3d" | "perspective"
                if !inner.is_empty() =>
            {
                has_other = true;
            }
            _ => {}
        }
    }

    if tx.is_some() || ty.is_some() {
        Some(TransformSpec::Translate(
            tx.unwrap_or(LengthSpec::Px(0.0)),
            ty.unwrap_or(LengthSpec::Px(0.0)),
        ))
    } else if has_other {
        Some(TransformSpec::Other)
    } else {
        None
    }
}

/// Splits top-level whitespace-separated tokens for CSS Grid track lists, keeping both
/// `(...)` functions and `[...]` named grid lines intact as single tokens.
fn split_grid_tokens(val: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let bytes = val.as_bytes();
    let n = bytes.len();
    let mut i = 0;

    while i < n {
        while i < n && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= n {
            break;
        }
        let start = i;
        let mut paren = 0usize;
        let mut bracket = 0usize;
        while i < n {
            match bytes[i] {
                b'(' => paren += 1,
                b')' => paren = paren.saturating_sub(1),
                b'[' => bracket += 1,
                b']' => bracket = bracket.saturating_sub(1),
                b if b.is_ascii_whitespace() && paren == 0 && bracket == 0 => break,
                _ => {}
            }
            i += 1;
        }
        out.push(&val[start..i]);
    }
    out
}

/// Parses CSS `grid-template-columns` / `grid-template-rows` track lists, supporting
/// `none`, `px`/`em`/`rem`/`%`/`fr`/`auto`/`min-content`/`max-content`, `minmax(min, max)`,
/// `repeat(N, track...)`, and optional `[line-name]` annotations.
pub fn parse_grid_template_tracks(val: &str) -> Option<Arc<[GridTrackSpec]>> {
    let s = val.trim();
    if s.is_empty() {
        return None;
    }
    if s.eq_ignore_ascii_case("none") {
        return Some(Arc::from([]));
    }
    let mut tracks = Vec::new();
    if !parse_grid_track_list(s, &mut tracks, 0) || tracks.is_empty() {
        return None;
    }
    Some(Arc::from(tracks))
}

fn parse_grid_track_list(s: &str, out: &mut Vec<GridTrackSpec>, depth: usize) -> bool {
    const MAX_TRACKS: usize = 128;
    if depth > 4 {
        return false;
    }
    for tok in split_grid_tokens(s) {
        // Ignore optional named grid lines like `[main-start]`
        if tok.starts_with('[') && tok.ends_with(']') {
            continue;
        }
        if tok.len() > 8
            && tok[..6].eq_ignore_ascii_case("repeat")
            && tok.as_bytes()[6] == b'('
            && tok.ends_with(')')
        {
            let inner = &tok[7..tok.len() - 1];
            let args = split_func_args(inner);
            if args.len() != 2 {
                return false;
            }
            let count_str = args[0].trim();
            let count: usize = if count_str.eq_ignore_ascii_case("auto-fill")
                || count_str.eq_ignore_ascii_case("auto-fit")
            {
                1
            } else if let Ok(n) = count_str.parse::<usize>()
                && n > 0
            {
                n.min(64)
            } else {
                return false;
            };
            let mut inner_tracks = Vec::new();
            if !parse_grid_track_list(args[1], &mut inner_tracks, depth + 1)
                || inner_tracks.is_empty()
            {
                return false;
            }
            for _ in 0..count {
                if out.len() + inner_tracks.len() > MAX_TRACKS {
                    break;
                }
                out.extend_from_slice(&inner_tracks);
            }
            continue;
        }
        let Some(track) = parse_grid_track_spec(tok) else {
            return false;
        };
        if out.len() < MAX_TRACKS {
            out.push(track);
        }
    }
    true
}

fn parse_grid_track_spec(tok: &str) -> Option<GridTrackSpec> {
    let s = tok.trim();
    if s.is_empty() {
        return None;
    }
    if s.eq_ignore_ascii_case("auto") {
        return Some(GridTrackSpec::Auto);
    }
    if s.eq_ignore_ascii_case("min-content") {
        return Some(GridTrackSpec::MinContent);
    }
    if s.eq_ignore_ascii_case("max-content") {
        return Some(GridTrackSpec::MaxContent);
    }
    if s.len() > 8
        && s[..6].eq_ignore_ascii_case("minmax")
        && s.as_bytes()[6] == b'('
        && s.ends_with(')')
    {
        let inner = &s[7..s.len() - 1];
        let args = split_func_args(inner);
        if args.len() != 2 {
            return None;
        }
        let min_b = parse_grid_minmax_bound(args[0])?;
        let max_b = parse_grid_minmax_bound(args[1])?;
        return Some(GridTrackSpec::MinMax(min_b, max_b));
    }
    if let Some(fr) = parse_fr(s) {
        return Some(GridTrackSpec::Fr(fr));
    }
    parse_length(s, false, false).map(GridTrackSpec::Length)
}

fn parse_grid_minmax_bound(tok: &str) -> Option<GridMinMaxBound> {
    let s = tok.trim();
    if s.eq_ignore_ascii_case("auto") {
        return Some(GridMinMaxBound::Auto);
    }
    if s.eq_ignore_ascii_case("min-content") {
        return Some(GridMinMaxBound::MinContent);
    }
    if s.eq_ignore_ascii_case("max-content") {
        return Some(GridMinMaxBound::MaxContent);
    }
    if let Some(fr) = parse_fr(s) {
        return Some(GridMinMaxBound::Fr(fr));
    }
    parse_length(s, false, false).map(GridMinMaxBound::Length)
}

fn parse_fr(s: &str) -> Option<f32> {
    let len = s.len();
    if len >= 3 && s[len - 2..].eq_ignore_ascii_case("fr") {
        let v: f32 = s[..len - 2].trim().parse().ok()?;
        if v.is_finite() && v >= 0.0 {
            return Some(v);
        }
    }
    None
}

/// Splits `val` on the first top-level `/` (outside parentheses/quotes).
fn split_top_level_slash(val: &str) -> Option<(&str, &str)> {
    let bytes = val.as_bytes();
    let mut paren = 0usize;
    let mut quote: u8 = 0;
    for (i, &b) in bytes.iter().enumerate() {
        if quote != 0 {
            if b == quote {
                quote = 0;
            }
            continue;
        }
        match b {
            b'"' | b'\'' => quote = b,
            b'(' => paren += 1,
            b')' => paren = paren.saturating_sub(1),
            b'/' if paren == 0 => return Some((val[..i].trim(), val[i + 1..].trim())),
            _ => {}
        }
    }
    None
}

/// Parses CSS `grid-template-areas: 'a b' 'c d'` into rows of area names.
pub fn parse_grid_template_areas(val: &str) -> Option<Arc<[Vec<String>]>> {
    let s = val.trim();
    if s.eq_ignore_ascii_case("none") {
        return Some(Arc::from([]));
    }
    let bytes = s.as_bytes();
    let mut i = 0;
    let mut rows: Vec<Vec<String>> = Vec::new();
    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let q = bytes[i];
        if q != b'"' && q != b'\'' {
            return None;
        }
        i += 1;
        let start = i;
        while i < bytes.len() && bytes[i] != q {
            i += 1;
        }
        if i >= bytes.len() {
            return None;
        }
        let row_str = &s[start..i];
        i += 1;
        let cols: Vec<String> = row_str
            .split_ascii_whitespace()
            .map(str::to_string)
            .collect();
        if !cols.is_empty() {
            rows.push(cols);
        }
    }
    if rows.is_empty() {
        None
    } else {
        Some(Arc::from(rows))
    }
}

/// Parses CSS `grid-column` / `grid-row` shorthand (`1 / 3`, `1 / -1`, `2 / span 3`, `span 2`, `2`, `auto`).
pub fn parse_grid_line_shorthand(val: &str) -> Option<(GridLineSpec, GridLineSpec)> {
    let s = val.trim();
    if s.is_empty() {
        return None;
    }
    if let Some((lhs, rhs)) = s.split_once('/') {
        let start = parse_grid_line(lhs)?;
        let end = parse_grid_line(rhs)?;
        Some((start, end))
    } else {
        let start = parse_grid_line(s)?;
        Some((start, GridLineSpec::Auto))
    }
}

/// Parses a single CSS Grid line placement (`auto`, `<integer>`, `span <positive-integer>`).
pub fn parse_grid_line(val: &str) -> Option<GridLineSpec> {
    let s = val.trim();
    if s.is_empty() {
        return None;
    }
    if s.eq_ignore_ascii_case("auto") {
        return Some(GridLineSpec::Auto);
    }
    let toks: Vec<&str> = s.split_ascii_whitespace().collect();
    if toks.len() == 1 {
        let n: i16 = toks[0].parse().ok()?;
        if n == 0 {
            return None;
        }
        return Some(GridLineSpec::Line(n));
    }
    if toks.len() == 2 && toks[0].eq_ignore_ascii_case("span") {
        let n: u16 = toks[1].parse().ok()?;
        if n == 0 {
            return None;
        }
        return Some(GridLineSpec::Span(n));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn expand(name: &str, value: &str) -> Vec<PropertyValue> {
        let mut out = Vec::new();
        expand_declaration(name, value, &mut out);
        out
    }

    #[test]
    fn logical_box_properties_ltr_aliases() {
        // inline-size / block-size
        assert_eq!(
            expand("inline-size", "320px"),
            vec![PropertyValue::Width(LengthSpec::Px(320.0))]
        );
        assert_eq!(
            expand("block-size", "50%"),
            vec![PropertyValue::Height(LengthSpec::Percent(50.0))]
        );
        assert_eq!(
            expand("min-inline-size", "100px"),
            vec![PropertyValue::MinWidth(LengthSpec::Px(100.0))]
        );
        assert_eq!(
            expand("max-inline-size", "800px"),
            vec![PropertyValue::MaxWidth(LengthSpec::Px(800.0))]
        );
        assert_eq!(
            expand("min-block-size", "40px"),
            vec![PropertyValue::MinHeight(LengthSpec::Px(40.0))]
        );
        assert_eq!(
            expand("max-block-size", "none"),
            vec![PropertyValue::MaxHeight(LengthSpec::None)]
        );

        // margin-inline* / margin-block*
        assert_eq!(
            expand("margin-inline", "auto"),
            vec![
                PropertyValue::MarginLeft(LengthSpec::Auto),
                PropertyValue::MarginRight(LengthSpec::Auto),
            ]
        );
        assert_eq!(
            expand("margin-inline", "10px 20px"),
            vec![
                PropertyValue::MarginLeft(LengthSpec::Px(10.0)),
                PropertyValue::MarginRight(LengthSpec::Px(20.0)),
            ]
        );
        assert_eq!(
            expand("margin-inline-start", "8px"),
            vec![PropertyValue::MarginLeft(LengthSpec::Px(8.0))]
        );
        assert_eq!(
            expand("margin-inline-end", "16px"),
            vec![PropertyValue::MarginRight(LengthSpec::Px(16.0))]
        );
        assert_eq!(
            expand("margin-block", "12px"),
            vec![
                PropertyValue::MarginTop(LengthSpec::Px(12.0)),
                PropertyValue::MarginBottom(LengthSpec::Px(12.0)),
            ]
        );
        assert_eq!(
            expand("margin-block", "4px 8px"),
            vec![
                PropertyValue::MarginTop(LengthSpec::Px(4.0)),
                PropertyValue::MarginBottom(LengthSpec::Px(8.0)),
            ]
        );
        assert_eq!(
            expand("margin-block-start", "1em"),
            vec![PropertyValue::MarginTop(LengthSpec::Em(1.0))]
        );
        assert_eq!(
            expand("margin-block-end", "2em"),
            vec![PropertyValue::MarginBottom(LengthSpec::Em(2.0))]
        );

        // padding-inline* / padding-block*
        assert_eq!(
            expand("padding-inline", "15px"),
            vec![
                PropertyValue::PaddingLeft(LengthSpec::Px(15.0)),
                PropertyValue::PaddingRight(LengthSpec::Px(15.0)),
            ]
        );
        assert_eq!(
            expand("padding-inline", "5px 10px"),
            vec![
                PropertyValue::PaddingLeft(LengthSpec::Px(5.0)),
                PropertyValue::PaddingRight(LengthSpec::Px(10.0)),
            ]
        );
        assert_eq!(
            expand("padding-inline-start", "6px"),
            vec![PropertyValue::PaddingLeft(LengthSpec::Px(6.0))]
        );
        assert_eq!(
            expand("padding-inline-end", "9px"),
            vec![PropertyValue::PaddingRight(LengthSpec::Px(9.0))]
        );
        assert_eq!(
            expand("padding-block", "10px"),
            vec![
                PropertyValue::PaddingTop(LengthSpec::Px(10.0)),
                PropertyValue::PaddingBottom(LengthSpec::Px(10.0)),
            ]
        );
        assert_eq!(
            expand("padding-block", "3px 7px"),
            vec![
                PropertyValue::PaddingTop(LengthSpec::Px(3.0)),
                PropertyValue::PaddingBottom(LengthSpec::Px(7.0)),
            ]
        );
        assert_eq!(
            expand("padding-block-start", "11px"),
            vec![PropertyValue::PaddingTop(LengthSpec::Px(11.0))]
        );
        assert_eq!(
            expand("padding-block-end", "13px"),
            vec![PropertyValue::PaddingBottom(LengthSpec::Px(13.0))]
        );

        // Logical borders (LTR)
        assert_eq!(
            expand("border-block-start", "1px solid #ccc"),
            vec![
                PropertyValue::BorderTopWidth(LengthSpec::Px(1.0)),
                PropertyValue::BorderTopStyle(BorderStyle::Solid),
                PropertyValue::BorderColor(ColorSpec::Color(Color::rgb(0xcc, 0xcc, 0xcc))),
            ]
        );
        assert_eq!(
            expand("border-block-end", "2px dashed #112233"),
            vec![
                PropertyValue::BorderBottomWidth(LengthSpec::Px(2.0)),
                PropertyValue::BorderBottomStyle(BorderStyle::Dashed),
                PropertyValue::BorderColor(ColorSpec::Color(Color::rgb(0x11, 0x22, 0x33))),
            ]
        );
        assert_eq!(
            expand("border-inline-start", "3px solid #ff8e00"),
            vec![
                PropertyValue::BorderLeftWidth(LengthSpec::Px(3.0)),
                PropertyValue::BorderLeftStyle(BorderStyle::Solid),
                PropertyValue::BorderColor(ColorSpec::Color(Color::rgb(0xff, 0x8e, 0x00))),
            ]
        );
        assert_eq!(
            expand("border-inline-end-width", "4px"),
            vec![PropertyValue::BorderRightWidth(LengthSpec::Px(4.0))]
        );
    }

    #[test]
    fn background_shorthand_resets_color_and_clip_path_rect() {
        // `background: 0 0` (GitHub minified button reset) resets background-color to transparent
        assert_eq!(
            expand("background", "0 0"),
            vec![PropertyValue::BackgroundColor(ColorSpec::Color(
                Color::TRANSPARENT
            ))]
        );
        assert_eq!(
            expand("background", "url(icon.svg) no-repeat center"),
            vec![
                PropertyValue::BackgroundColor(ColorSpec::Color(Color::TRANSPARENT)),
                PropertyValue::BackgroundImage(BackgroundImageSpec::Url(Arc::from("icon.svg"))),
                PropertyValue::BackgroundRepeat(BackgroundRepeat::NoRepeat),
                PropertyValue::BackgroundPosition(BackgroundPositionSpec {
                    x: LengthSpec::Percent(50.0),
                    y: LengthSpec::Percent(50.0),
                }),
            ]
        );
        assert_eq!(
            expand("background", "inherit"),
            vec![PropertyValue::BackgroundColor(ColorSpec::Inherit)]
        );
        assert_eq!(
            expand("background", "#ff0000 url(bg.png)"),
            vec![
                PropertyValue::BackgroundColor(ColorSpec::Color(Color::rgb(255, 0, 0))),
                PropertyValue::BackgroundImage(BackgroundImageSpec::Url(Arc::from("bg.png"))),
            ]
        );

        // GitHub Primer `.sr-only` uses `clip-path: rect(0 0 0 0)`
        assert_eq!(
            expand("clip-path", "rect(0 0 0 0)"),
            vec![PropertyValue::ClipSrOnly(true)]
        );
        assert_eq!(
            expand("clip-path", "rect(0, 0, 0, 0)"),
            vec![PropertyValue::ClipSrOnly(true)]
        );
        assert_eq!(
            expand("clip-path", "none"),
            vec![PropertyValue::ClipSrOnly(false)]
        );
    }

    #[test]
    fn wave7_property_parsers_and_box_style_overflow_xy() {
        use crate::style::{
            BackdropFilter, BackdropFilterFunc, BoxStyle, Isolation, MixBlendMode, Overflow,
            Quotes, TextUnderlineOffset,
        };

        let mut bx = BoxStyle::default();
        assert_eq!(bx.overflow_x(), Overflow::Visible);
        assert_eq!(bx.overflow_y(), Overflow::Visible);
        bx.set_overflow_x(Overflow::Hidden);
        bx.set_overflow_y(Overflow::Scroll);
        assert_eq!(bx.overflow_x(), Overflow::Hidden);
        assert_eq!(bx.overflow_y(), Overflow::Scroll);

        assert_eq!(parse_quotes("auto"), Some(Quotes::Auto));
        assert_eq!(parse_quotes("none"), Some(Quotes::None));
        assert_eq!(
            parse_quotes("\"«\" \"»\" '‹' '›'"),
            Some(Quotes::Pairs(vec![
                ("«".into(), "»".into()),
                ("‹".into(), "›".into())
            ]))
        );
        assert_eq!(parse_quotes("\"«\""), None);

        assert_eq!(
            parse_text_underline_offset("auto"),
            Some(TextUnderlineOffset::Auto)
        );
        assert_eq!(
            parse_text_underline_offset("4px"),
            Some(TextUnderlineOffset::Length(4.0))
        );
        assert_eq!(
            parse_text_underline_offset("20%"),
            Some(TextUnderlineOffset::Percent(20.0))
        );

        assert_eq!(parse_isolation("auto"), Some(Isolation::Auto));
        assert_eq!(parse_isolation("isolate"), Some(Isolation::Isolate));
        assert_eq!(
            parse_mix_blend_mode("multiply"),
            Some(MixBlendMode::Multiply)
        );
        assert_eq!(
            parse_mix_blend_mode("color-dodge"),
            Some(MixBlendMode::ColorDodge)
        );
        assert_eq!(parse_backdrop_filter("none"), Some(BackdropFilter::None));
        assert_eq!(
            parse_backdrop_filter("blur(8px) brightness(50%)"),
            Some(BackdropFilter::List(vec![
                BackdropFilterFunc::Blur(8.0),
                BackdropFilterFunc::Brightness(0.5),
            ]))
        );

        assert_eq!(
            parse_empty_cells("show"),
            Some(crate::style::EmptyCells::Show)
        );
        assert_eq!(
            parse_empty_cells("hide"),
            Some(crate::style::EmptyCells::Hide)
        );
        assert_eq!(parse_empty_cells("invalid"), None);
        assert_eq!(
            parse_list_style_type_string("\"MMMM\""),
            Some("MMMM".to_string())
        );
        assert_eq!(parse_list_style_type_string("disc"), None);
        assert!(parse_display_inline_list_item("inline list-item"));
        assert!(parse_display_inline_list_item("list-item inline"));
        assert!(!parse_display_inline_list_item("list-item"));
    }
}
