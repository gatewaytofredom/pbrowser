//! Additional DOM/WebAPI helpers (`Range`, `Selection`).

/// A boundary point within a DOM node.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RangeBoundary {
    pub node_id: u64,
    pub offset: usize,
}

/// A DOM `Range` representing a contiguous fragment of a document.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Range {
    pub start: RangeBoundary,
    pub end: RangeBoundary,
}

impl Range {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set_start(&mut self, node_id: u64, offset: usize) {
        self.start = RangeBoundary { node_id, offset };
    }

    pub fn set_end(&mut self, node_id: u64, offset: usize) {
        self.end = RangeBoundary { node_id, offset };
    }

    pub fn collapsed(&self) -> bool {
        self.start == self.end
    }

    /// Collapses the range to one of its boundary points.
    pub fn collapse(&mut self, to_start: bool) {
        if to_start {
            self.end = self.start;
        } else {
            self.start = self.end;
        }
    }

    /// Sets the range to contain the contents of `node_id` with `content_len` units.
    pub fn select_node_contents(&mut self, node_id: u64, content_len: usize) {
        self.start = RangeBoundary { node_id, offset: 0 };
        self.end = RangeBoundary {
            node_id,
            offset: content_len,
        };
    }

    /// Returns the text covered by this range using `text_resolver` to fetch node text.
    pub fn to_string_with(&self, text_resolver: impl Fn(u64) -> Option<String>) -> String {
        if self.collapsed() {
            return String::new();
        }
        if self.start.node_id == self.end.node_id {
            let Some(text) = text_resolver(self.start.node_id) else {
                return String::new();
            };
            let chars: Vec<char> = text.chars().collect();
            let start = self.start.offset.min(chars.len());
            let end = self.end.offset.min(chars.len());
            if start >= end {
                return String::new();
            }
            return chars[start..end].iter().collect();
        }
        let start_text = text_resolver(self.start.node_id).unwrap_or_default();
        let end_text = text_resolver(self.end.node_id).unwrap_or_default();
        let start_part: String = start_text.chars().skip(self.start.offset).collect();
        let end_part: String = end_text.chars().take(self.end.offset).collect();
        format!("{start_part}{end_part}")
    }
}

/// A DOM `Selection` representing the user's selected ranges.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Selection {
    ranges: Vec<Range>,
}

impl Selection {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn range_count(&self) -> usize {
        self.ranges.len()
    }

    pub fn is_collapsed(&self) -> bool {
        self.ranges.first().is_none_or(Range::collapsed)
    }

    pub fn anchor_node(&self) -> Option<u64> {
        self.ranges.first().map(|r| r.start.node_id)
    }

    pub fn anchor_offset(&self) -> usize {
        self.ranges.first().map_or(0, |r| r.start.offset)
    }

    pub fn focus_node(&self) -> Option<u64> {
        self.ranges.first().map(|r| r.end.node_id)
    }

    pub fn focus_offset(&self) -> usize {
        self.ranges.first().map_or(0, |r| r.end.offset)
    }

    pub fn get_range_at(&self, index: usize) -> Option<&Range> {
        self.ranges.get(index)
    }

    pub fn add_range(&mut self, range: Range) {
        if !self.ranges.contains(&range) {
            self.ranges.push(range);
        }
    }

    pub fn remove_range(&mut self, range: &Range) {
        if let Some(pos) = self.ranges.iter().position(|r| r == range) {
            self.ranges.remove(pos);
        }
    }

    pub fn remove_all_ranges(&mut self) {
        self.ranges.clear();
    }

    pub fn collapse(&mut self, node_id: u64, offset: usize) {
        self.ranges.clear();
        let mut range = Range::new();
        range.set_start(node_id, offset);
        range.set_end(node_id, offset);
        self.ranges.push(range);
    }

    pub fn select_all_children(&mut self, node_id: u64, content_len: usize) {
        self.ranges.clear();
        let mut range = Range::new();
        range.select_node_contents(node_id, content_len);
        self.ranges.push(range);
    }

    pub fn to_string_with(&self, text_resolver: impl Fn(u64) -> Option<String>) -> String {
        self.ranges
            .iter()
            .map(|r| r.to_string_with(&text_resolver))
            .collect::<Vec<_>>()
            .join("")
    }
}

/// Returns a new [`Selection`] instance (backing `window.getSelection()`).
pub fn get_selection() -> Selection {
    Selection::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn range_set_start_end_collapse_and_to_string() {
        let mut range = Range::new();
        range.set_start(1, 2);
        range.set_end(1, 5);
        assert!(!range.collapsed());
        assert_eq!(range.to_string_with(|_| Some("hello world".to_string())), "llo");

        range.collapse(true);
        assert!(range.collapsed());
        assert_eq!(range.start.offset, 2);
        assert_eq!(range.to_string_with(|_| Some("hello world".to_string())), "");
    }

    #[test]
    fn range_select_node_contents() {
        let mut range = Range::new();
        range.select_node_contents(42, 11);
        assert_eq!(range.start, RangeBoundary { node_id: 42, offset: 0 });
        assert_eq!(range.end, RangeBoundary { node_id: 42, offset: 11 });
        assert_eq!(
            range.to_string_with(|id| (id == 42).then(|| "hello world".to_string())),
            "hello world"
        );
    }

    #[test]
    fn selection_add_remove_collapse_and_get_selection() {
        let mut sel = get_selection();
        assert_eq!(sel.range_count(), 0);
        assert!(sel.is_collapsed());

        let mut range = Range::new();
        range.set_start(3, 1);
        range.set_end(3, 4);
        sel.add_range(range.clone());
        assert_eq!(sel.range_count(), 1);
        assert!(!sel.is_collapsed());
        assert_eq!(sel.anchor_node(), Some(3));
        assert_eq!(sel.anchor_offset(), 1);
        assert_eq!(sel.focus_node(), Some(3));
        assert_eq!(sel.focus_offset(), 4);
        assert_eq!(sel.get_range_at(0), Some(&range));
        assert_eq!(sel.to_string_with(|_| Some("abcdef".to_string())), "bcd");

        sel.collapse(3, 2);
        assert!(sel.is_collapsed());
        assert_eq!(sel.range_count(), 1);

        sel.remove_all_ranges();
        assert_eq!(sel.range_count(), 0);
    }
}
