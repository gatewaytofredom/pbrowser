//! CSS Math Functions (`calc()`, `min()`, `max()`, `clamp()`) parser and evaluator.
//!
//! Supports `px`, `em`, `rem`, `ex`/`ch`, `pt`/`pc`/`in`/`cm`/`mm`, `%`, `vw`, `vh`,
//! `vmin`, `vmax`, nested math functions, parenthesized sub-expressions, unary `+/-`,
//! and binary `+`, `-`, `*`, `/` with CSS dimensional type checking.

use std::borrow::Cow;

use crate::style::{CompactLength, Viewport};

/// Maximum AST nesting depth for math expressions to guard against pathological CSS.
pub const MAX_MATH_DEPTH: usize = 64;

/// Resolution context for evaluating CSS math functions.
#[derive(Copy, Clone, Debug, PartialEq)]
pub struct MathContext {
    /// Element's computed `font-size` in px (used for `em`, `ex`, `ch`).
    pub em_px: f32,
    /// Root element's computed `font-size` in px (used for `rem`).
    pub rem_px: f32,
    /// Viewport dimensions in px (used for `vw`, `vh`, `vmin`, `vmax`).
    pub viewport: Viewport,
    /// Percentage basis in px (used when comparing mixed px/% in `min`/`max`/`clamp` or resolving to px).
    pub pct_basis: f32,
}

impl Default for MathContext {
    fn default() -> Self {
        let vp = Viewport::default();
        Self {
            em_px: 16.0,
            rem_px: 16.0,
            viewport: vp,
            pct_basis: vp.width,
        }
    }
}

impl MathContext {
    #[inline]
    pub const fn new(em_px: f32, rem_px: f32, viewport: Viewport, pct_basis: f32) -> Self {
        Self {
            em_px,
            rem_px,
            viewport,
            pct_basis,
        }
    }
}

/// Result of evaluating a CSS math length expression.
#[derive(Copy, Clone, Debug, PartialEq)]
pub enum MathResult {
    /// Resolved pixel length (e.g. `calc(1rem + 8px)`).
    Px(f32),
    /// Pure percentage length (e.g. `calc(100% / 3)`).
    Percent(f32),
    /// Linear combination `px + percent%` (e.g. `calc(100% - 20px)`).
    Mixed { px: f32, percent: f32 },
}

impl MathResult {
    /// Resolves this result to a concrete pixel value using `pct_basis`.
    #[inline]
    pub fn to_px(self, pct_basis: f32) -> f32 {
        match self {
            MathResult::Px(px) => px,
            MathResult::Percent(p) => p * 0.01 * pct_basis,
            MathResult::Mixed { px, percent } => px + percent * 0.01 * pct_basis,
        }
    }

    /// Converts this result into a 2-byte `CompactLength`.
    /// Pure pixel and pure percentage results are preserved directly; mixed `px + %`
    /// expressions are resolved against `fallback_pct_basis`.
    #[inline]
    pub fn to_compact(self, fallback_pct_basis: f32) -> CompactLength {
        match self {
            MathResult::Px(px) => CompactLength::px(px),
            MathResult::Percent(p) => CompactLength::percent(p),
            MathResult::Mixed { px, percent } => {
                if px.abs() < 1e-4 {
                    CompactLength::percent(percent)
                } else if percent.abs() < 1e-4 {
                    CompactLength::px(px)
                } else {
                    CompactLength::px(px + percent * 0.01 * fallback_pct_basis)
                }
            }
        }
    }
}

/// Supported CSS length/percentage units inside math expressions.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum MathUnit {
    Px,
    Em,
    Rem,
    Ex,
    Pt,
    Pc,
    In,
    Cm,
    Mm,
    Vw,
    Vh,
    Vmin,
    Vmax,
    Percent,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum BinaryOp {
    Add,
    Sub,
    Mul,
    Div,
}

/// Parsed AST for a CSS math expression.
#[derive(Clone, Debug, PartialEq)]
pub enum MathExpr {
    Number(f32),
    Dimension(f32, MathUnit),
    Neg(Box<MathExpr>),
    Binary {
        op: BinaryOp,
        left: Box<MathExpr>,
        right: Box<MathExpr>,
    },
    Min(Vec<MathExpr>),
    Max(Vec<MathExpr>),
    Clamp {
        min: Box<MathExpr>,
        preferred: Box<MathExpr>,
        max: Box<MathExpr>,
    },
}

/// Returns `true` if `val` is a single CSS math function call (`calc(...)`, `min(...)`,
/// `max(...)`, `clamp(...)`, or `-webkit-calc(...)`).
pub fn is_math_function(val: &str) -> bool {
    let s = val.trim();
    if !s.ends_with(')') {
        return false;
    }
    let Some(open) = s.find('(') else {
        return false;
    };
    let name = &s[..open];
    name.eq_ignore_ascii_case("calc")
        || name.eq_ignore_ascii_case("min")
        || name.eq_ignore_ascii_case("max")
        || name.eq_ignore_ascii_case("clamp")
        || name.eq_ignore_ascii_case("-webkit-calc")
}

/// Fast ASCII check for whether `val` contains any CSS math function call.
pub fn contains_math_function(val: &str) -> bool {
    let lower = val.to_ascii_lowercase();
    lower.contains("calc(")
        || lower.contains("min(")
        || lower.contains("max(")
        || lower.contains("clamp(")
}

/// Parses a CSS math function expression (`calc(...)`, `min(...)`, `max(...)`, `clamp(...)`)
/// into a `MathExpr` AST.
pub fn parse_math_expr(input: &str) -> Option<MathExpr> {
    let s = input.trim();
    if !is_math_function(s) {
        return None;
    }
    let mut parser = Parser::new(s);
    let expr = parser.parse_func(0)?;
    parser.skip_ws();
    if !parser.is_eof() {
        return None;
    }
    Some(expr)
}

/// Evaluates a parsed `MathExpr` as a CSS length/percentage in `ctx`.
pub fn eval_math_expr(expr: &MathExpr, ctx: MathContext) -> Option<MathResult> {
    let val = eval_val(expr, ctx)?;
    match val {
        Val::Px(px) if px.is_finite() => Some(MathResult::Px(px)),
        Val::Percent(p) if p.is_finite() => Some(MathResult::Percent(p)),
        Val::Mixed { px, percent } if px.is_finite() && percent.is_finite() => {
            Some(MathResult::Mixed { px, percent })
        }
        Val::Number(0.0) => Some(MathResult::Px(0.0)),
        _ => None,
    }
}

/// Parses and evaluates a CSS math function string as a length/percentage in `ctx`.
pub fn eval_math_length(input: &str, ctx: MathContext) -> Option<MathResult> {
    let expr = parse_math_expr(input)?;
    eval_math_expr(&expr, ctx)
}

/// Parses and evaluates a CSS math function string directly to pixels in `ctx`.
pub fn eval_math_px(input: &str, ctx: MathContext) -> Option<f32> {
    eval_math_length(input, ctx).map(|r| r.to_px(ctx.pct_basis))
}

/// Parses and evaluates a unitless CSS math expression (e.g. `calc(1.2 * 1.5)`).
pub fn eval_math_number(input: &str) -> Option<f32> {
    let expr = parse_math_expr(input)?;
    match eval_val(&expr, MathContext::default())? {
        Val::Number(n) if n.is_finite() => Some(n),
        _ => None,
    }
}

/// Replaces any `calc(...)`, `min(...)`, `max(...)`, `clamp(...)`, or `-webkit-calc(...)`
/// function calls in `value` with their resolved CSS length or number strings in `ctx`.
///
/// Returns `Cow::Borrowed(value)` with zero allocations when no math function is present.
pub fn resolve_math_tokens<'a>(value: &'a str, ctx: MathContext) -> Cow<'a, str> {
    if !contains_math_function(value) {
        return Cow::Borrowed(value);
    }

    let bytes = value.as_bytes();
    let n = bytes.len();
    let mut out = String::with_capacity(value.len());
    let mut i = 0;
    let mut quote: u8 = 0;
    let mut changed = false;

    while i < n {
        let b = bytes[i];
        if quote != 0 {
            if b == b'\\' && i + 1 < n {
                out.push_str(&value[i..i + 2]);
                i += 2;
                continue;
            }
            if b == quote {
                quote = 0;
            }
            let ch = value[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
            continue;
        }
        if b == b'"' || b == b'\'' {
            quote = b;
            out.push(b as char);
            i += 1;
            continue;
        }

        if let Some(open_paren) = match_math_func_at(value, i)
            && let Some(close_paren) = find_matching_paren(bytes, open_paren)
        {
            let slice = &value[i..=close_paren];
            if let Some(res) = eval_math_length(slice, ctx) {
                match res {
                    MathResult::Px(px) => {
                        out.push_str(&format!("{px}px"));
                    }
                    MathResult::Percent(p) => {
                        out.push_str(&format!("{p}%"));
                    }
                    MathResult::Mixed { px, percent } => {
                        if px.abs() < 1e-4 {
                            out.push_str(&format!("{percent}%"));
                        } else if percent.abs() < 1e-4 {
                            out.push_str(&format!("{px}px"));
                        } else {
                            let resolved = px + percent * 0.01 * ctx.pct_basis;
                            out.push_str(&format!("{resolved}px"));
                        }
                    }
                }
                changed = true;
                i = close_paren + 1;
                continue;
            } else if let Some(num) = eval_math_number(slice) {
                out.push_str(&format!("{num}"));
                changed = true;
                i = close_paren + 1;
                continue;
            }
        }

        let ch = value[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }

    if changed {
        Cow::Owned(out)
    } else {
        Cow::Borrowed(value)
    }
}

fn match_math_func_at(s: &str, pos: usize) -> Option<usize> {
    let bytes = s.as_bytes();
    if pos > 0 {
        let prev = bytes[pos - 1];
        if prev.is_ascii_alphanumeric() || prev == b'-' || prev == b'_' {
            return None;
        }
    }
    let rest = &s[pos..];
    for prefix in ["calc(", "min(", "max(", "clamp(", "-webkit-calc("] {
        if rest
            .get(..prefix.len())
            .is_some_and(|p| p.eq_ignore_ascii_case(prefix))
        {
            return Some(pos + prefix.len() - 1);
        }
    }
    None
}

fn find_matching_paren(bytes: &[u8], open_paren: usize) -> Option<usize> {
    let mut depth = 0usize;
    let mut quote: u8 = 0;
    let mut i = open_paren;
    while i < bytes.len() {
        let b = bytes[i];
        if quote != 0 {
            if b == b'\\' && i + 1 < bytes.len() {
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
            b'(' => depth += 1,
            b')' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

#[derive(Copy, Clone, Debug, PartialEq)]
enum Val {
    Number(f32),
    Px(f32),
    Percent(f32),
    Mixed { px: f32, percent: f32 },
}

impl Val {
    #[inline]
    fn neg(self) -> Self {
        match self {
            Val::Number(n) => Val::Number(-n),
            Val::Px(p) => Val::Px(-p),
            Val::Percent(p) => Val::Percent(-p),
            Val::Mixed { px, percent } => Val::Mixed {
                px: -px,
                percent: -percent,
            },
        }
    }

    #[inline]
    fn to_px_with(self, pct_basis: f32) -> Option<f32> {
        match self {
            Val::Px(px) => Some(px),
            Val::Percent(p) => Some(p * 0.01 * pct_basis),
            Val::Mixed { px, percent } => Some(px + percent * 0.01 * pct_basis),
            Val::Number(_) => None,
        }
    }
}

fn eval_val(expr: &MathExpr, ctx: MathContext) -> Option<Val> {
    match expr {
        MathExpr::Number(n) => Some(Val::Number(*n)),
        MathExpr::Dimension(v, unit) => Some(match unit {
            MathUnit::Px => Val::Px(*v),
            MathUnit::Em => Val::Px(*v * ctx.em_px),
            MathUnit::Rem => Val::Px(*v * ctx.rem_px),
            MathUnit::Ex => Val::Px(*v * ctx.em_px * 0.5),
            MathUnit::Pt => Val::Px(*v * (96.0 / 72.0)),
            MathUnit::Pc => Val::Px(*v * 16.0),
            MathUnit::In => Val::Px(*v * 96.0),
            MathUnit::Cm => Val::Px(*v * (96.0 / 2.54)),
            MathUnit::Mm => Val::Px(*v * (96.0 / 25.4)),
            MathUnit::Vw => Val::Px(*v * ctx.viewport.width / 100.0),
            MathUnit::Vh => Val::Px(*v * ctx.viewport.height / 100.0),
            MathUnit::Vmin => Val::Px(*v * ctx.viewport.width.min(ctx.viewport.height) / 100.0),
            MathUnit::Vmax => Val::Px(*v * ctx.viewport.width.max(ctx.viewport.height) / 100.0),
            MathUnit::Percent => Val::Percent(*v),
        }),
        MathExpr::Neg(inner) => Some(eval_val(inner, ctx)?.neg()),
        MathExpr::Binary { op, left, right } => {
            let l = eval_val(left, ctx)?;
            let r = eval_val(right, ctx)?;
            eval_binary(*op, l, r)
        }
        MathExpr::Min(args) => eval_min_max(args, ctx, true),
        MathExpr::Max(args) => eval_min_max(args, ctx, false),
        MathExpr::Clamp {
            min,
            preferred,
            max,
        } => {
            let v_min = eval_val(min, ctx)?;
            let v_pref = eval_val(preferred, ctx)?;
            let v_max = eval_val(max, ctx)?;
            // Per CSS Values 4: clamp(MIN, VAL, MAX) == max(MIN, min(VAL, MAX))
            let upper = combine_pair(v_pref, v_max, ctx.pct_basis, true)?;
            combine_pair(v_min, upper, ctx.pct_basis, false)
        }
    }
}

fn eval_binary(op: BinaryOp, l: Val, r: Val) -> Option<Val> {
    match op {
        BinaryOp::Add => add_vals(l, r),
        BinaryOp::Sub => add_vals(l, r.neg()),
        BinaryOp::Mul => mul_vals(l, r),
        BinaryOp::Div => div_vals(l, r),
    }
}

fn add_vals(l: Val, r: Val) -> Option<Val> {
    let out = match (l, r) {
        (Val::Number(a), Val::Number(b)) => Val::Number(a + b),
        (Val::Px(a), Val::Px(b)) => Val::Px(a + b),
        (Val::Percent(a), Val::Percent(b)) => Val::Percent(a + b),
        (Val::Px(px), Val::Percent(percent)) | (Val::Percent(percent), Val::Px(px)) => {
            Val::Mixed { px, percent }
        }
        (Val::Mixed { px, percent }, Val::Px(a)) | (Val::Px(a), Val::Mixed { px, percent }) => {
            Val::Mixed {
                px: px + a,
                percent,
            }
        }
        (Val::Mixed { px, percent }, Val::Percent(b))
        | (Val::Percent(b), Val::Mixed { px, percent }) => Val::Mixed {
            px,
            percent: percent + b,
        },
        (
            Val::Mixed {
                px: p1,
                percent: c1,
            },
            Val::Mixed {
                px: p2,
                percent: c2,
            },
        ) => Val::Mixed {
            px: p1 + p2,
            percent: c1 + c2,
        },
        _ => return None,
    };
    Some(out)
}

fn mul_vals(l: Val, r: Val) -> Option<Val> {
    let out = match (l, r) {
        (Val::Number(a), Val::Number(b)) => Val::Number(a * b),
        (Val::Number(k), Val::Px(x)) | (Val::Px(x), Val::Number(k)) => Val::Px(x * k),
        (Val::Number(k), Val::Percent(p)) | (Val::Percent(p), Val::Number(k)) => {
            Val::Percent(p * k)
        }
        (Val::Number(k), Val::Mixed { px, percent })
        | (Val::Mixed { px, percent }, Val::Number(k)) => Val::Mixed {
            px: px * k,
            percent: percent * k,
        },
        _ => return None,
    };
    Some(out)
}

fn div_vals(l: Val, r: Val) -> Option<Val> {
    let Val::Number(d) = r else {
        return None;
    };
    if d == 0.0 || !d.is_finite() {
        return None;
    }
    let out = match l {
        Val::Number(a) => Val::Number(a / d),
        Val::Px(x) => Val::Px(x / d),
        Val::Percent(p) => Val::Percent(p / d),
        Val::Mixed { px, percent } => Val::Mixed {
            px: px / d,
            percent: percent / d,
        },
    };
    Some(out)
}

fn eval_min_max(args: &[MathExpr], ctx: MathContext, is_min: bool) -> Option<Val> {
    let first = args.first()?;
    let mut acc = eval_val(first, ctx)?;
    for arg in &args[1..] {
        let next = eval_val(arg, ctx)?;
        acc = combine_pair(acc, next, ctx.pct_basis, is_min)?;
    }
    Some(acc)
}

fn combine_pair(a: Val, b: Val, pct_basis: f32, is_min: bool) -> Option<Val> {
    let pick = |x: f32, y: f32| if is_min { x.min(y) } else { x.max(y) };
    match (a, b) {
        (Val::Number(x), Val::Number(y)) => Some(Val::Number(pick(x, y))),
        (Val::Px(x), Val::Px(y)) => Some(Val::Px(pick(x, y))),
        (Val::Percent(x), Val::Percent(y)) => Some(Val::Percent(pick(x, y))),
        (Val::Number(_), _) | (_, Val::Number(_)) => None,
        (lhs, rhs) => {
            let x = lhs.to_px_with(pct_basis)?;
            let y = rhs.to_px_with(pct_basis)?;
            Some(Val::Px(pick(x, y)))
        }
    }
}

struct Parser<'a> {
    src: &'a str,
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Parser<'a> {
    fn new(src: &'a str) -> Self {
        Self {
            src,
            bytes: src.as_bytes(),
            pos: 0,
        }
    }

    #[inline]
    fn is_eof(&self) -> bool {
        self.pos >= self.bytes.len()
    }

    #[inline]
    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    #[inline]
    fn skip_ws(&mut self) {
        while self.pos < self.bytes.len() && self.bytes[self.pos].is_ascii_whitespace() {
            self.pos += 1;
        }
    }

    fn parse_sum(&mut self, depth: usize) -> Option<MathExpr> {
        if depth > MAX_MATH_DEPTH {
            return None;
        }
        let mut lhs = self.parse_product(depth)?;
        loop {
            self.skip_ws();
            let op = match self.peek() {
                Some(b'+') => BinaryOp::Add,
                Some(b'-') => BinaryOp::Sub,
                _ => break,
            };
            self.pos += 1;
            let rhs = self.parse_product(depth)?;
            lhs = MathExpr::Binary {
                op,
                left: Box::new(lhs),
                right: Box::new(rhs),
            };
        }
        Some(lhs)
    }

    fn parse_product(&mut self, depth: usize) -> Option<MathExpr> {
        if depth > MAX_MATH_DEPTH {
            return None;
        }
        let mut lhs = self.parse_unary(depth)?;
        loop {
            self.skip_ws();
            let op = match self.peek() {
                Some(b'*') => BinaryOp::Mul,
                Some(b'/') => BinaryOp::Div,
                _ => break,
            };
            self.pos += 1;
            let rhs = self.parse_unary(depth)?;
            lhs = MathExpr::Binary {
                op,
                left: Box::new(lhs),
                right: Box::new(rhs),
            };
        }
        Some(lhs)
    }

    fn parse_unary(&mut self, depth: usize) -> Option<MathExpr> {
        if depth > MAX_MATH_DEPTH {
            return None;
        }
        self.skip_ws();
        match self.peek()? {
            b'+' => {
                self.pos += 1;
                self.parse_unary(depth + 1)
            }
            b'-' => {
                // Check if this is `-webkit-calc(` rather than unary minus
                if self.src[self.pos..]
                    .get(..13)
                    .is_some_and(|p| p.eq_ignore_ascii_case("-webkit-calc("))
                {
                    return self.parse_func(depth);
                }
                self.pos += 1;
                let inner = self.parse_unary(depth + 1)?;
                Some(MathExpr::Neg(Box::new(inner)))
            }
            _ => self.parse_primary(depth),
        }
    }

    fn parse_primary(&mut self, depth: usize) -> Option<MathExpr> {
        if depth > MAX_MATH_DEPTH {
            return None;
        }
        self.skip_ws();
        let b = self.peek()?;
        if b == b'(' {
            self.pos += 1;
            let expr = self.parse_sum(depth + 1)?;
            self.skip_ws();
            if self.peek() != Some(b')') {
                return None;
            }
            self.pos += 1;
            return Some(expr);
        }
        if b.is_ascii_digit() || b == b'.' {
            return self.parse_number_or_dimension();
        }
        if b.is_ascii_alphabetic() || b == b'-' {
            return self.parse_func(depth);
        }
        None
    }

    fn parse_func(&mut self, depth: usize) -> Option<MathExpr> {
        if depth > MAX_MATH_DEPTH {
            return None;
        }
        self.skip_ws();
        let start = self.pos;
        while self.pos < self.bytes.len()
            && (self.bytes[self.pos].is_ascii_alphanumeric() || self.bytes[self.pos] == b'-')
        {
            self.pos += 1;
        }
        let name = &self.src[start..self.pos];
        if self.peek() != Some(b'(') {
            return None;
        }
        self.pos += 1; // consume '('

        let expr = if name.eq_ignore_ascii_case("calc")
            || name.eq_ignore_ascii_case("-webkit-calc")
        {
            let inner = self.parse_sum(depth + 1)?;
            self.skip_ws();
            if self.peek() != Some(b')') {
                return None;
            }
            self.pos += 1;
            inner
        } else if name.eq_ignore_ascii_case("min") {
            let args = self.parse_arg_list(depth + 1)?;
            if args.is_empty() {
                return None;
            }
            MathExpr::Min(args)
        } else if name.eq_ignore_ascii_case("max") {
            let args = self.parse_arg_list(depth + 1)?;
            if args.is_empty() {
                return None;
            }
            MathExpr::Max(args)
        } else if name.eq_ignore_ascii_case("clamp") {
            let mut args = self.parse_arg_list(depth + 1)?;
            if args.len() != 3 {
                return None;
            }
            let max = args.pop().unwrap();
            let preferred = args.pop().unwrap();
            let min = args.pop().unwrap();
            MathExpr::Clamp {
                min: Box::new(min),
                preferred: Box::new(preferred),
                max: Box::new(max),
            }
        } else {
            return None;
        };

        Some(expr)
    }

    fn parse_arg_list(&mut self, depth: usize) -> Option<Vec<MathExpr>> {
        let mut args = Vec::with_capacity(3);
        loop {
            let arg = self.parse_sum(depth)?;
            args.push(arg);
            self.skip_ws();
            match self.peek() {
                Some(b',') => {
                    self.pos += 1;
                }
                Some(b')') => {
                    self.pos += 1;
                    break;
                }
                _ => return None,
            }
        }
        Some(args)
    }

    fn parse_number_or_dimension(&mut self) -> Option<MathExpr> {
        let start = self.pos;
        let mut seen_dot = false;
        let mut seen_digit = false;
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            if b.is_ascii_digit() {
                seen_digit = true;
                self.pos += 1;
            } else if b == b'.' && !seen_dot {
                seen_dot = true;
                self.pos += 1;
            } else {
                break;
            }
        }
        if !seen_digit {
            return None;
        }
        // Optional scientific notation (e.g. `1e2`, `2.5e-1`)
        if self.pos < self.bytes.len()
            && (self.bytes[self.pos] == b'e' || self.bytes[self.pos] == b'E')
        {
            let save = self.pos;
            self.pos += 1;
            if self.pos < self.bytes.len()
                && (self.bytes[self.pos] == b'+' || self.bytes[self.pos] == b'-')
            {
                self.pos += 1;
            }
            let exp_digits_start = self.pos;
            while self.pos < self.bytes.len() && self.bytes[self.pos].is_ascii_digit() {
                self.pos += 1;
            }
            if self.pos == exp_digits_start {
                // Not an exponent (e.g. `2em` or `2ex`) — rewind so unit parser sees `em`/`ex`!
                self.pos = save;
            }
        }

        let num: f32 = self.src[start..self.pos].parse().ok()?;
        if !num.is_finite() {
            return None;
        }

        // Check for `%` or alphabetic unit immediately following the number
        if self.peek() == Some(b'%') {
            self.pos += 1;
            return Some(MathExpr::Dimension(num, MathUnit::Percent));
        }

        let unit_start = self.pos;
        while self.pos < self.bytes.len() && self.bytes[self.pos].is_ascii_alphabetic() {
            self.pos += 1;
        }
        if self.pos == unit_start {
            return Some(MathExpr::Number(num));
        }

        let unit_str = &self.src[unit_start..self.pos];
        let unit = if unit_str.eq_ignore_ascii_case("px") {
            MathUnit::Px
        } else if unit_str.eq_ignore_ascii_case("em") {
            MathUnit::Em
        } else if unit_str.eq_ignore_ascii_case("rem") {
            MathUnit::Rem
        } else if unit_str.eq_ignore_ascii_case("ex") || unit_str.eq_ignore_ascii_case("ch") {
            MathUnit::Ex
        } else if unit_str.eq_ignore_ascii_case("pt") {
            MathUnit::Pt
        } else if unit_str.eq_ignore_ascii_case("pc") {
            MathUnit::Pc
        } else if unit_str.eq_ignore_ascii_case("in") {
            MathUnit::In
        } else if unit_str.eq_ignore_ascii_case("cm") {
            MathUnit::Cm
        } else if unit_str.eq_ignore_ascii_case("mm") {
            MathUnit::Mm
        } else if unit_str.eq_ignore_ascii_case("vw") {
            MathUnit::Vw
        } else if unit_str.eq_ignore_ascii_case("vh") {
            MathUnit::Vh
        } else if unit_str.eq_ignore_ascii_case("vmin") {
            MathUnit::Vmin
        } else if unit_str.eq_ignore_ascii_case("vmax") {
            MathUnit::Vmax
        } else {
            return None;
        };

        Some(MathExpr::Dimension(num, unit))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_ctx() -> MathContext {
        MathContext {
            em_px: 20.0,
            rem_px: 16.0,
            viewport: Viewport {
                width: 1000.0,
                height: 800.0,
            },
            pct_basis: 500.0,
        }
    }

    #[test]
    fn basic_calc_arithmetic_and_precedence() {
        let ctx = test_ctx();
        assert_eq!(eval_math_px("calc(10px + 20px)", ctx), Some(30.0));
        assert_eq!(eval_math_px("calc(100px - 35px)", ctx), Some(65.0));
        assert_eq!(eval_math_px("calc(10px + 5px * 4)", ctx), Some(30.0));
        assert_eq!(eval_math_px("calc((10px + 5px) * 4)", ctx), Some(60.0));
        assert_eq!(eval_math_px("calc(100px / 4)", ctx), Some(25.0));
        assert_eq!(eval_math_px("calc(-10px + 25px)", ctx), Some(15.0));
        assert_eq!(eval_math_px("CALC(2 * 15px)", ctx), Some(30.0));
        assert_eq!(eval_math_px("-webkit-calc(10px + 5px)", ctx), Some(15.0));
    }

    #[test]
    fn units_em_rem_vw_vh_percent() {
        let ctx = test_ctx();
        // 2em = 40px, 1.5rem = 24px -> 64px
        assert_eq!(eval_math_px("calc(2em + 1.5rem)", ctx), Some(64.0));
        // 10vw = 100px, 5vh = 40px -> 140px
        assert_eq!(eval_math_px("calc(10vw + 5vh)", ctx), Some(140.0));
        // Pure percent preserved
        assert_eq!(
            eval_math_length("calc(100% / 4)", ctx),
            Some(MathResult::Percent(25.0))
        );
        // Mixed percent + px preserved as Mixed
        assert_eq!(
            eval_math_length("calc(100% - 20px)", ctx),
            Some(MathResult::Mixed {
                px: -20.0,
                percent: 100.0
            })
        );
        // Mixed resolved against pct_basis=500 -> 480px
        assert_eq!(eval_math_px("calc(100% - 20px)", ctx), Some(480.0));
    }

    #[test]
    fn min_max_clamp_and_nesting() {
        let ctx = test_ctx();
        assert_eq!(eval_math_px("min(100px, 50px, 200px)", ctx), Some(50.0));
        assert_eq!(eval_math_px("max(10px, 2em, 1rem)", ctx), Some(40.0));
        // 50% of 500 = 250px vs 300px -> 250px
        assert_eq!(eval_math_px("min(50%, 300px)", ctx), Some(250.0));
        // clamp(MIN, VAL, MAX)
        assert_eq!(eval_math_px("clamp(14px, 2vw, 24px)", ctx), Some(20.0)); // 2vw = 20px
        assert_eq!(eval_math_px("clamp(14px, 1vw, 24px)", ctx), Some(14.0)); // 1vw = 10px -> 14px
        assert_eq!(eval_math_px("clamp(14px, 5vw, 24px)", ctx), Some(24.0)); // 5vw = 50px -> 24px
        // Spec: if MIN > MAX, MIN wins: max(100px, min(50px, 20px)) = 100px
        assert_eq!(eval_math_px("clamp(100px, 50px, 20px)", ctx), Some(100.0));
        // Nested expressions
        assert_eq!(
            eval_math_px("calc(min(100px, 20vw) + max(1rem, 20px))", ctx),
            Some(120.0)
        );
        assert_eq!(
            eval_math_px("min(calc(50% - 10px), clamp(100px, 20vw, 220px))", ctx),
            Some(200.0)
        );
    }

    #[test]
    fn unitless_numbers_and_compact_length() {
        assert_eq!(eval_math_number("calc(1 + 2 * 3)"), Some(7.0));
        assert_eq!(eval_math_number("clamp(0, 1.5, 1)"), Some(1.0));

        let ctx = test_ctx();
        let pct = eval_math_length("calc(50% + 25%)", ctx)
            .unwrap()
            .to_compact(ctx.pct_basis);
        assert_eq!(pct.to_percent_raw(), Some(75.0));

        let px = eval_math_length("calc(1rem + 4px)", ctx)
            .unwrap()
            .to_compact(ctx.pct_basis);
        assert_eq!(px.to_px_raw(), Some(20.0));
    }

    #[test]
    fn invalid_expressions_return_none() {
        let ctx = test_ctx();
        assert_eq!(eval_math_px("calc(10px / 0)", ctx), None);
        assert_eq!(eval_math_px("calc(10px * 20px)", ctx), None);
        assert_eq!(eval_math_px("calc(10px / 2px)", ctx), None);
        assert_eq!(eval_math_px("calc(10px + 5)", ctx), None);
        assert_eq!(eval_math_px("clamp(10px, 20px)", ctx), None);
        assert_eq!(eval_math_px("min()", ctx), None);
        assert_eq!(eval_math_px("calc(10px + )", ctx), None);
        assert_eq!(eval_math_px("notmath(10px)", ctx), None);
        assert_eq!(eval_math_length("calc(2 + 3)", ctx), None);
    }
}
