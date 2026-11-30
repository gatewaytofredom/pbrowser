//! DOM observers (`MutationObserver`, `ResizeObserver`, `IntersectionObserver`).

use std::collections::{HashMap, HashSet};

/// Options for [`MutationObserver::observe`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MutationObserverInit {
    pub child_list: bool,
    pub attributes: bool,
    pub character_data: bool,
    pub subtree: bool,
    pub attribute_old_value: bool,
    pub character_data_old_value: bool,
    pub attribute_filter: Option<Vec<String>>,
}

/// Type of DOM mutation recorded by [`MutationObserver`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MutationType {
    ChildList,
    Attributes,
    CharacterData,
}

/// A single mutation record produced by [`MutationObserver`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MutationRecord {
    pub mutation_type: MutationType,
    pub target_id: u64,
    pub added_nodes: Vec<u64>,
    pub removed_nodes: Vec<u64>,
    pub previous_sibling: Option<u64>,
    pub next_sibling: Option<u64>,
    pub attribute_name: Option<String>,
    pub attribute_namespace: Option<String>,
    pub old_value: Option<String>,
}

impl MutationRecord {
    /// Creates a `childList` mutation record.
    pub fn child_list(
        target_id: u64,
        added_nodes: Vec<u64>,
        removed_nodes: Vec<u64>,
        previous_sibling: Option<u64>,
        next_sibling: Option<u64>,
    ) -> Self {
        Self {
            mutation_type: MutationType::ChildList,
            target_id,
            added_nodes,
            removed_nodes,
            previous_sibling,
            next_sibling,
            attribute_name: None,
            attribute_namespace: None,
            old_value: None,
        }
    }

    /// Creates an `attributes` mutation record.
    pub fn attribute(
        target_id: u64,
        attribute_name: impl Into<String>,
        attribute_namespace: Option<String>,
        old_value: Option<String>,
    ) -> Self {
        Self {
            mutation_type: MutationType::Attributes,
            target_id,
            added_nodes: Vec::new(),
            removed_nodes: Vec::new(),
            previous_sibling: None,
            next_sibling: None,
            attribute_name: Some(attribute_name.into()),
            attribute_namespace,
            old_value,
        }
    }

    /// Creates a `characterData` mutation record.
    pub fn character_data(target_id: u64, old_value: Option<String>) -> Self {
        Self {
            mutation_type: MutationType::CharacterData,
            target_id,
            added_nodes: Vec::new(),
            removed_nodes: Vec::new(),
            previous_sibling: None,
            next_sibling: None,
            attribute_name: None,
            attribute_namespace: None,
            old_value,
        }
    }
}

/// Observes DOM mutations on registered target nodes.
#[derive(Debug, Default)]
pub struct MutationObserver {
    registrations: HashMap<u64, MutationObserverInit>,
    records: Vec<MutationRecord>,
}

impl MutationObserver {
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers `target_id` with the given observation `options`.
    ///
    /// Per the DOM spec, calling `observe()` on an already-observed target
    /// replaces its options.
    pub fn observe(&mut self, target_id: u64, mut options: MutationObserverInit) -> Result<(), &'static str> {
        if options.attribute_old_value || options.attribute_filter.is_some() {
            options.attributes = true;
        }
        if options.character_data_old_value {
            options.character_data = true;
        }
        if !options.child_list && !options.attributes && !options.character_data {
            return Err("MutationObserver.observe: at least one of childList, attributes, or characterData must be true");
        }
        self.registrations.insert(target_id, options);
        Ok(())
    }

    /// Stops observing all targets and clears pending records.
    pub fn disconnect(&mut self) {
        self.registrations.clear();
        self.records.clear();
    }

    /// Returns all queued mutation records and empties the queue.
    pub fn take_records(&mut self) -> Vec<MutationRecord> {
        std::mem::take(&mut self.records)
    }

    /// Returns whether `target_id` is currently directly observed.
    pub fn is_observing(&self, target_id: u64) -> bool {
        self.registrations.contains_key(&target_id)
    }

    /// Evaluates a mutation on `record.target_id` (with `ancestor_ids` ordered from
    /// parent up to root) and queues a matching [`MutationRecord`] if observed.
    pub fn notify_mutation(&mut self, ancestor_ids: &[u64], mut record: MutationRecord) {
        let mut matched_options: Option<&MutationObserverInit> =
            self.registrations.get(&record.target_id);

        if matched_options.is_none() {
            for ancestor_id in ancestor_ids {
                if let Some(opts) = self.registrations.get(ancestor_id)
                    && opts.subtree
                {
                    matched_options = Some(opts);
                    break;
                }
            }
        }

        let Some(opts) = matched_options else {
            return;
        };

        let matches = match record.mutation_type {
            MutationType::ChildList => opts.child_list,
            MutationType::Attributes => {
                if !opts.attributes {
                    false
                } else if let Some(filter) = &opts.attribute_filter {
                    record
                        .attribute_name
                        .as_ref()
                        .is_some_and(|name| filter.iter().any(|f| f == name))
                } else {
                    true
                }
            }
            MutationType::CharacterData => opts.character_data,
        };

        if !matches {
            return;
        }

        if record.mutation_type == MutationType::Attributes && !opts.attribute_old_value {
            record.old_value = None;
        }
        if record.mutation_type == MutationType::CharacterData && !opts.character_data_old_value {
            record.old_value = None;
        }

        self.records.push(record);
    }
}

/// Box model option for [`ResizeObserver::observe`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ResizeObserverBoxOptions {
    #[default]
    ContentBox,
    BorderBox,
    DevicePixelContentBox,
}

/// Options for [`ResizeObserver::observe`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ResizeObserverOptions {
    pub box_option: ResizeObserverBoxOptions,
}

/// Inline/block size pair reported in [`ResizeObserverEntry`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ResizeObserverSize {
    pub inline_size: f64,
    pub block_size: f64,
}

/// Read-only DOMRect representation used by observer entries.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DomRectReadOnly {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
    pub top: f64,
    pub right: f64,
    pub bottom: f64,
    pub left: f64,
}

impl DomRectReadOnly {
    pub fn new(x: f64, y: f64, width: f64, height: f64) -> Self {
        Self {
            x,
            y,
            width,
            height,
            top: y,
            right: x + width,
            bottom: y + height,
            left: x,
        }
    }

    pub fn area(&self) -> f64 {
        self.width.max(0.0) * self.height.max(0.0)
    }

    pub fn intersect(&self, other: &Self) -> Self {
        let left = self.left.max(other.left);
        let top = self.top.max(other.top);
        let right = self.right.min(other.right);
        let bottom = self.bottom.min(other.bottom);
        let width = (right - left).max(0.0);
        let height = (bottom - top).max(0.0);
        Self::new(left, top, width, height)
    }
}

/// Entry produced by [`ResizeObserver`].
#[derive(Debug, Clone, PartialEq)]
pub struct ResizeObserverEntry {
    pub target_id: u64,
    pub content_rect: DomRectReadOnly,
    pub border_box_size: Vec<ResizeObserverSize>,
    pub content_box_size: Vec<ResizeObserverSize>,
    pub device_pixel_content_box_size: Vec<ResizeObserverSize>,
}

/// Observes element size changes.
#[derive(Debug, Default)]
pub struct ResizeObserver {
    observed: HashMap<u64, ResizeObserverOptions>,
    last_sizes: HashMap<u64, (f64, f64)>,
    entries: Vec<ResizeObserverEntry>,
}

impl ResizeObserver {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn observe(&mut self, target_id: u64, options: ResizeObserverOptions) {
        self.observed.insert(target_id, options);
    }

    pub fn unobserve(&mut self, target_id: u64) {
        self.observed.remove(&target_id);
        self.last_sizes.remove(&target_id);
    }

    pub fn disconnect(&mut self) {
        self.observed.clear();
        self.last_sizes.clear();
        self.entries.clear();
    }

    pub fn is_observing(&self, target_id: u64) -> bool {
        self.observed.contains_key(&target_id)
    }

    /// Records a resize entry if `target_id` is observed and its size changed
    /// (or it has not been reported yet).
    pub fn notify_resize(&mut self, target_id: u64, width: f64, height: f64) {
        if !self.observed.contains_key(&target_id) {
            return;
        }
        if self.last_sizes.get(&target_id) == Some(&(width, height)) {
            return;
        }
        self.last_sizes.insert(target_id, (width, height));
        let size = ResizeObserverSize {
            inline_size: width,
            block_size: height,
        };
        self.entries.push(ResizeObserverEntry {
            target_id,
            content_rect: DomRectReadOnly::new(0.0, 0.0, width, height),
            border_box_size: vec![size],
            content_box_size: vec![size],
            device_pixel_content_box_size: vec![size],
        });
    }

    pub fn take_entries(&mut self) -> Vec<ResizeObserverEntry> {
        std::mem::take(&mut self.entries)
    }
}

/// Options for [`IntersectionObserver::new`].
#[derive(Debug, Clone, PartialEq)]
pub struct IntersectionObserverInit {
    pub root_id: Option<u64>,
    pub root_margin: String,
    pub threshold: Vec<f64>,
}

impl Default for IntersectionObserverInit {
    fn default() -> Self {
        Self {
            root_id: None,
            root_margin: "0px".to_string(),
            threshold: vec![0.0],
        }
    }
}

/// Entry produced by [`IntersectionObserver`].
#[derive(Debug, Clone, PartialEq)]
pub struct IntersectionObserverEntry {
    pub target_id: u64,
    pub bounding_client_rect: DomRectReadOnly,
    pub intersection_rect: DomRectReadOnly,
    pub root_bounds: Option<DomRectReadOnly>,
    pub is_intersecting: bool,
    pub intersection_ratio: f64,
    pub time: f64,
}

/// Observes intersection changes between target elements and a root.
#[derive(Debug)]
pub struct IntersectionObserver {
    init: IntersectionObserverInit,
    observed: HashSet<u64>,
    last_ratios: HashMap<u64, f64>,
    entries: Vec<IntersectionObserverEntry>,
}

impl IntersectionObserver {
    pub fn new(mut init: IntersectionObserverInit) -> Result<Self, &'static str> {
        if init.threshold.is_empty() {
            init.threshold = vec![0.0];
        }
        for &t in &init.threshold {
            if !(0.0..=1.0).contains(&t) || t.is_nan() {
                return Err("IntersectionObserver: threshold values must be between 0.0 and 1.0");
            }
        }
        init.threshold.sort_by(f64::total_cmp);
        Ok(Self {
            init,
            observed: HashSet::new(),
            last_ratios: HashMap::new(),
            entries: Vec::new(),
        })
    }

    pub fn observe(&mut self, target_id: u64) {
        self.observed.insert(target_id);
    }

    pub fn unobserve(&mut self, target_id: u64) {
        self.observed.remove(&target_id);
        self.last_ratios.remove(&target_id);
    }

    pub fn disconnect(&mut self) {
        self.observed.clear();
        self.last_ratios.clear();
        self.entries.clear();
    }

    pub fn is_observing(&self, target_id: u64) -> bool {
        self.observed.contains(&target_id)
    }

    /// Evaluates intersection for `target_id` against `root_bounds` and queues
    /// an entry on initial observation or when a threshold is crossed.
    pub fn evaluate(
        &mut self,
        target_id: u64,
        bounding_client_rect: DomRectReadOnly,
        root_bounds: Option<DomRectReadOnly>,
        time: f64,
    ) {
        if !self.observed.contains(&target_id) {
            return;
        }
        let intersection_rect = match root_bounds {
            Some(root) => bounding_client_rect.intersect(&root),
            None => DomRectReadOnly::new(0.0, 0.0, 0.0, 0.0),
        };
        let target_area = bounding_client_rect.area();
        let intersection_area = intersection_rect.area();
        let is_intersecting = intersection_area > 0.0;
        let ratio = if target_area > 0.0 {
            (intersection_area / target_area).clamp(0.0, 1.0)
        } else if is_intersecting {
            1.0
        } else {
            0.0
        };

        let should_emit = match self.last_ratios.get(&target_id).copied() {
            None => true,
            Some(prev) => self.crossed_threshold(prev, ratio),
        };

        if should_emit {
            self.last_ratios.insert(target_id, ratio);
            self.entries.push(IntersectionObserverEntry {
                target_id,
                bounding_client_rect,
                intersection_rect,
                root_bounds,
                is_intersecting,
                intersection_ratio: ratio,
                time,
            });
        }
    }

    fn crossed_threshold(&self, prev: f64, next: f64) -> bool {
        self.init.threshold.iter().any(|&t| {
            let prev_above = if t == 0.0 { prev > 0.0 } else { prev >= t };
            let next_above = if t == 0.0 { next > 0.0 } else { next >= t };
            prev_above != next_above
        })
    }

    pub fn take_entries(&mut self) -> Vec<IntersectionObserverEntry> {
        std::mem::take(&mut self.entries)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mutation_observer_requires_at_least_one_option() {
        let mut observer = MutationObserver::new();
        let res = observer.observe(1, MutationObserverInit::default());
        assert!(res.is_err());
    }

    #[test]
    fn mutation_observer_child_list_and_take_records() {
        let mut observer = MutationObserver::new();
        observer
            .observe(
                10,
                MutationObserverInit {
                    child_list: true,
                    ..Default::default()
                },
            )
            .unwrap();
        observer.notify_mutation(&[], MutationRecord::child_list(10, vec![11], vec![], None, None));
        let records = observer.take_records();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].mutation_type, MutationType::ChildList);
        assert_eq!(records[0].added_nodes, vec![11]);
        assert!(observer.take_records().is_empty());
    }

    #[test]
    fn mutation_observer_subtree_and_attribute_filter() {
        let mut observer = MutationObserver::new();
        observer
            .observe(
                1,
                MutationObserverInit {
                    attributes: true,
                    subtree: true,
                    attribute_old_value: true,
                    attribute_filter: Some(vec!["class".to_string()]),
                    ..Default::default()
                },
            )
            .unwrap();

        observer.notify_mutation(
            &[1],
            MutationRecord::attribute(2, "id", None, Some("old-id".to_string())),
        );
        observer.notify_mutation(
            &[1],
            MutationRecord::attribute(2, "class", None, Some("old-cls".to_string())),
        );
        let records = observer.take_records();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].attribute_name.as_deref(), Some("class"));
        assert_eq!(records[0].old_value.as_deref(), Some("old-cls"));
    }

    #[test]
    fn mutation_observer_character_data_and_disconnect() {
        let mut observer = MutationObserver::new();
        observer
            .observe(
                5,
                MutationObserverInit {
                    character_data: true,
                    character_data_old_value: false,
                    ..Default::default()
                },
            )
            .unwrap();
        observer.notify_mutation(&[], MutationRecord::character_data(5, Some("prev".to_string())));
        let records = observer.take_records();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].old_value, None);

        observer.disconnect();
        assert!(!observer.is_observing(5));
        observer.notify_mutation(&[], MutationRecord::character_data(5, None));
        assert!(observer.take_records().is_empty());
    }

    #[test]
    fn resize_observer_tracks_changes_and_unobserve() {
        let mut observer = ResizeObserver::new();
        observer.observe(42, ResizeObserverOptions::default());
        observer.notify_resize(42, 100.0, 50.0);
        observer.notify_resize(42, 100.0, 50.0); // unchanged
        observer.notify_resize(42, 120.0, 50.0);

        let entries = observer.take_entries();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].content_rect.width, 100.0);
        assert_eq!(entries[1].content_rect.width, 120.0);

        observer.unobserve(42);
        assert!(!observer.is_observing(42));
        observer.notify_resize(42, 200.0, 50.0);
        assert!(observer.take_entries().is_empty());
    }

    #[test]
    fn intersection_observer_thresholds_and_ratio() {
        let mut observer = IntersectionObserver::new(IntersectionObserverInit {
            threshold: vec![0.0, 0.5, 1.0],
            ..Default::default()
        })
        .unwrap();
        observer.observe(7);

        let root = Some(DomRectReadOnly::new(0.0, 0.0, 100.0, 100.0));
        // Initial evaluation: 25% intersecting
        observer.evaluate(7, DomRectReadOnly::new(75.0, 0.0, 100.0, 100.0), root, 10.0);
        // Still 25% -> no threshold crossed
        observer.evaluate(7, DomRectReadOnly::new(75.0, 0.0, 100.0, 100.0), root, 20.0);
        // Crosses 0.5 -> 60% intersecting
        observer.evaluate(7, DomRectReadOnly::new(40.0, 0.0, 100.0, 100.0), root, 30.0);

        let entries = observer.take_entries();
        assert_eq!(entries.len(), 2);
        assert!(entries[0].is_intersecting);
        assert!((entries[0].intersection_ratio - 0.25).abs() < 1e-6);
        assert!((entries[1].intersection_ratio - 0.60).abs() < 1e-6);
    }

    #[test]
    fn intersection_observer_rejects_invalid_threshold() {
        let res = IntersectionObserver::new(IntersectionObserverInit {
            threshold: vec![1.5],
            ..Default::default()
        });
        assert!(res.is_err());
    }
}
