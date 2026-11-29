//! Compact 16-bit HTML tag identifier covering HTML 4.01 and real-world HTML5 tags.

/// Well-known HTML tag identifier (`size_of::<TagId>() == 2`).
#[repr(u16)]
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum TagId {
    #[default]
    Unknown = 0,
    // Document structure
    Html,
    Head,
    Body,
    Title,
    Meta,
    Link,
    Style,
    Script,
    Base,
    Noscript,
    // Grouping & sections
    Div,
    Span,
    P,
    Br,
    Hr,
    Wbr,
    H1,
    H2,
    H3,
    H4,
    H5,
    H6,
    Header,
    Footer,
    Main,
    Nav,
    Section,
    Article,
    Aside,
    Address,
    Figure,
    Figcaption,
    Details,
    Summary,
    // Links & media
    A,
    Img,
    Picture,
    Source,
    Svg,
    Canvas,
    Iframe,
    Object,
    Embed,
    Param,
    Area,
    Map,
    Audio,
    Video,
    Track,
    // Lists
    Ul,
    Ol,
    Li,
    Dl,
    Dt,
    Dd,
    Menu,
    // Tables
    Table,
    Caption,
    Thead,
    Tbody,
    Tfoot,
    Tr,
    Th,
    Td,
    Colgroup,
    Col,
    // Forms
    Form,
    Input,
    Button,
    Textarea,
    Select,
    Option,
    Optgroup,
    Label,
    Fieldset,
    Legend,
    // Preformatted & inline semantics
    Pre,
    Code,
    Kbd,
    Samp,
    Var,
    Tt,
    Blockquote,
    Q,
    Cite,
    Abbr,
    Acronym,
    Dfn,
    Time,
    Mark,
    B,
    Strong,
    I,
    Em,
    U,
    S,
    Strike,
    Del,
    Ins,
    Small,
    Big,
    Sub,
    Sup,
    Font,
    Center,
    Nobr,
    Bdi,
    Bdo,
    Ruby,
    Rt,
    Rp,
    Data,
    Output,
    Progress,
    Meter,
    Template,
    Slot,
    Dialog,
}

impl TagId {
    #[inline]
    pub const fn as_u16(self) -> u16 {
        self as u16
    }

    /// Maps an already-lowercase ASCII tag name to `TagId`.
    pub fn from_ascii_lowercase(s: &str) -> Self {
        match s {
            "html" => Self::Html,
            "head" => Self::Head,
            "body" => Self::Body,
            "title" => Self::Title,
            "meta" => Self::Meta,
            "link" => Self::Link,
            "style" => Self::Style,
            "script" => Self::Script,
            "base" => Self::Base,
            "noscript" => Self::Noscript,
            "div" => Self::Div,
            "span" => Self::Span,
            "p" => Self::P,
            "br" => Self::Br,
            "hr" => Self::Hr,
            "wbr" => Self::Wbr,
            "h1" => Self::H1,
            "h2" => Self::H2,
            "h3" => Self::H3,
            "h4" => Self::H4,
            "h5" => Self::H5,
            "h6" => Self::H6,
            "header" => Self::Header,
            "footer" => Self::Footer,
            "main" => Self::Main,
            "nav" => Self::Nav,
            "section" => Self::Section,
            "article" => Self::Article,
            "aside" => Self::Aside,
            "address" => Self::Address,
            "figure" => Self::Figure,
            "figcaption" => Self::Figcaption,
            "details" => Self::Details,
            "summary" => Self::Summary,
            "a" => Self::A,
            "img" => Self::Img,
            "picture" => Self::Picture,
            "source" => Self::Source,
            "svg" => Self::Svg,
            "canvas" => Self::Canvas,
            "iframe" => Self::Iframe,
            "object" => Self::Object,
            "embed" => Self::Embed,
            "param" => Self::Param,
            "area" => Self::Area,
            "map" => Self::Map,
            "audio" => Self::Audio,
            "video" => Self::Video,
            "track" => Self::Track,
            "ul" => Self::Ul,
            "ol" => Self::Ol,
            "li" => Self::Li,
            "dl" => Self::Dl,
            "dt" => Self::Dt,
            "dd" => Self::Dd,
            "menu" => Self::Menu,
            "table" => Self::Table,
            "caption" => Self::Caption,
            "thead" => Self::Thead,
            "tbody" => Self::Tbody,
            "tfoot" => Self::Tfoot,
            "tr" => Self::Tr,
            "th" => Self::Th,
            "td" => Self::Td,
            "colgroup" => Self::Colgroup,
            "col" => Self::Col,
            "form" => Self::Form,
            "input" => Self::Input,
            "button" => Self::Button,
            "textarea" => Self::Textarea,
            "select" => Self::Select,
            "option" => Self::Option,
            "optgroup" => Self::Optgroup,
            "label" => Self::Label,
            "fieldset" => Self::Fieldset,
            "legend" => Self::Legend,
            "pre" => Self::Pre,
            "code" => Self::Code,
            "kbd" => Self::Kbd,
            "samp" => Self::Samp,
            "var" => Self::Var,
            "tt" => Self::Tt,
            "blockquote" => Self::Blockquote,
            "q" => Self::Q,
            "cite" => Self::Cite,
            "abbr" => Self::Abbr,
            "acronym" => Self::Acronym,
            "dfn" => Self::Dfn,
            "time" => Self::Time,
            "mark" => Self::Mark,
            "b" => Self::B,
            "strong" => Self::Strong,
            "i" => Self::I,
            "em" => Self::Em,
            "u" => Self::U,
            "s" => Self::S,
            "strike" => Self::Strike,
            "del" => Self::Del,
            "ins" => Self::Ins,
            "small" => Self::Small,
            "big" => Self::Big,
            "sub" => Self::Sub,
            "sup" => Self::Sup,
            "font" => Self::Font,
            "center" => Self::Center,
            "nobr" => Self::Nobr,
            "bdi" => Self::Bdi,
            "bdo" => Self::Bdo,
            "ruby" => Self::Ruby,
            "rt" => Self::Rt,
            "rp" => Self::Rp,
            "data" => Self::Data,
            "output" => Self::Output,
            "progress" => Self::Progress,
            "meter" => Self::Meter,
            "template" => Self::Template,
            "slot" => Self::Slot,
            "dialog" => Self::Dialog,
            _ => Self::Unknown,
        }
    }

    /// Maps an ASCII tag name case-insensitively without heap allocation for short names.
    pub fn from_str_ignore_ascii_case(s: &str) -> Self {
        if !s.bytes().any(|b| b.is_ascii_uppercase()) {
            return Self::from_ascii_lowercase(s);
        }
        let mut buf = [0u8; 16];
        if s.len() > buf.len() {
            return Self::Unknown;
        }
        for (dst, &src) in buf.iter_mut().zip(s.as_bytes()) {
            *dst = src.to_ascii_lowercase();
        }
        // SAFETY: lowercasing ASCII bytes preserves valid UTF-8.
        let lower = unsafe { std::str::from_utf8_unchecked(&buf[..s.len()]) };
        Self::from_ascii_lowercase(lower)
    }

    /// Canonical lowercase HTML tag name (or `""` for `TagId::Unknown`).
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Unknown => "",
            Self::Html => "html",
            Self::Head => "head",
            Self::Body => "body",
            Self::Title => "title",
            Self::Meta => "meta",
            Self::Link => "link",
            Self::Style => "style",
            Self::Script => "script",
            Self::Base => "base",
            Self::Noscript => "noscript",
            Self::Div => "div",
            Self::Span => "span",
            Self::P => "p",
            Self::Br => "br",
            Self::Hr => "hr",
            Self::Wbr => "wbr",
            Self::H1 => "h1",
            Self::H2 => "h2",
            Self::H3 => "h3",
            Self::H4 => "h4",
            Self::H5 => "h5",
            Self::H6 => "h6",
            Self::Header => "header",
            Self::Footer => "footer",
            Self::Main => "main",
            Self::Nav => "nav",
            Self::Section => "section",
            Self::Article => "article",
            Self::Aside => "aside",
            Self::Address => "address",
            Self::Figure => "figure",
            Self::Figcaption => "figcaption",
            Self::Details => "details",
            Self::Summary => "summary",
            Self::A => "a",
            Self::Img => "img",
            Self::Picture => "picture",
            Self::Source => "source",
            Self::Svg => "svg",
            Self::Canvas => "canvas",
            Self::Iframe => "iframe",
            Self::Object => "object",
            Self::Embed => "embed",
            Self::Param => "param",
            Self::Area => "area",
            Self::Map => "map",
            Self::Audio => "audio",
            Self::Video => "video",
            Self::Track => "track",
            Self::Ul => "ul",
            Self::Ol => "ol",
            Self::Li => "li",
            Self::Dl => "dl",
            Self::Dt => "dt",
            Self::Dd => "dd",
            Self::Menu => "menu",
            Self::Table => "table",
            Self::Caption => "caption",
            Self::Thead => "thead",
            Self::Tbody => "tbody",
            Self::Tfoot => "tfoot",
            Self::Tr => "tr",
            Self::Th => "th",
            Self::Td => "td",
            Self::Colgroup => "colgroup",
            Self::Col => "col",
            Self::Form => "form",
            Self::Input => "input",
            Self::Button => "button",
            Self::Textarea => "textarea",
            Self::Select => "select",
            Self::Option => "option",
            Self::Optgroup => "optgroup",
            Self::Label => "label",
            Self::Fieldset => "fieldset",
            Self::Legend => "legend",
            Self::Pre => "pre",
            Self::Code => "code",
            Self::Kbd => "kbd",
            Self::Samp => "samp",
            Self::Var => "var",
            Self::Tt => "tt",
            Self::Blockquote => "blockquote",
            Self::Q => "q",
            Self::Cite => "cite",
            Self::Abbr => "abbr",
            Self::Acronym => "acronym",
            Self::Dfn => "dfn",
            Self::Time => "time",
            Self::Mark => "mark",
            Self::B => "b",
            Self::Strong => "strong",
            Self::I => "i",
            Self::Em => "em",
            Self::U => "u",
            Self::S => "s",
            Self::Strike => "strike",
            Self::Del => "del",
            Self::Ins => "ins",
            Self::Small => "small",
            Self::Big => "big",
            Self::Sub => "sub",
            Self::Sup => "sup",
            Self::Font => "font",
            Self::Center => "center",
            Self::Nobr => "nobr",
            Self::Bdi => "bdi",
            Self::Bdo => "bdo",
            Self::Ruby => "ruby",
            Self::Rt => "rt",
            Self::Rp => "rp",
            Self::Data => "data",
            Self::Output => "output",
            Self::Progress => "progress",
            Self::Meter => "meter",
            Self::Template => "template",
            Self::Slot => "slot",
            Self::Dialog => "dialog",
        }
    }

    /// Returns `true` for HTML void elements that cannot have children.
    #[inline]
    pub const fn is_void(self) -> bool {
        matches!(
            self,
            Self::Area
                | Self::Base
                | Self::Br
                | Self::Col
                | Self::Embed
                | Self::Hr
                | Self::Img
                | Self::Input
                | Self::Link
                | Self::Meta
                | Self::Param
                | Self::Source
                | Self::Track
                | Self::Wbr
        )
    }

    /// Returns `true` for raw text / RCDATA elements whose content is not parsed as child tags.
    #[inline]
    pub const fn is_raw_text(self) -> bool {
        matches!(self, Self::Style | Self::Script | Self::Title | Self::Textarea)
    }

    /// Returns `true` for heading tags `h1`..`h6`.
    #[inline]
    pub const fn is_heading(self) -> bool {
        matches!(self, Self::H1 | Self::H2 | Self::H3 | Self::H4 | Self::H5 | Self::H6)
    }

    /// Returns `true` for table-structural tags.
    #[inline]
    pub const fn is_table_part(self) -> bool {
        matches!(
            self,
            Self::Table
                | Self::Caption
                | Self::Thead
                | Self::Tbody
                | Self::Tfoot
                | Self::Tr
                | Self::Th
                | Self::Td
                | Self::Colgroup
                | Self::Col
        )
    }

    /// Returns `true` for elements that are `display: none` by default in UA styles.
    #[inline]
    pub const fn is_non_rendered_metadata(self) -> bool {
        matches!(
            self,
            Self::Head
                | Self::Title
                | Self::Meta
                | Self::Link
                | Self::Style
                | Self::Script
                | Self::Base
                | Self::Template
                | Self::Param
                | Self::Source
                | Self::Track
                | Self::Col
                | Self::Colgroup
        )
    }
}
