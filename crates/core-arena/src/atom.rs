//! Interned string table (`AtomTable`), `AtomId`, `TextSlice`, and 64-bit class bloom helpers.

/// Interned string identifier. `AtomId::EMPTY` (0) always resolves to `""`.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct AtomId(pub u32);

impl AtomId {
    /// The empty string `""`.
    pub const EMPTY: AtomId = AtomId(0);

    #[inline]
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    #[inline]
    pub const fn raw(self) -> u32 {
        self.0
    }
}

/// Byte slice `(offset, len)` into a contiguous UTF-8 byte arena.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct TextSlice {
    pub offset: u32,
    pub len: u32,
}

impl TextSlice {
    pub const EMPTY: TextSlice = TextSlice { offset: 0, len: 0 };

    #[inline]
    pub const fn is_empty(self) -> bool {
        self.len == 0
    }

    #[inline]
    pub const fn start(self) -> usize {
        self.offset as usize
    }

    #[inline]
    pub const fn end(self) -> usize {
        (self.offset as usize) + (self.len as usize)
    }
}

/// Computes the 64-bit bloom filter bitmask (2 bits set) for an interned `AtomId`.
///
/// Guarantees zero false negatives: if `class_bloom[node]` is the bitwise OR of
/// `bloom_mask(c)` for all class atoms `c` on `node`, then
/// `(class_bloom[node] & bloom_mask(c)) == bloom_mask(c)` is always true.
#[inline]
pub const fn bloom_mask(atom: AtomId) -> u64 {
    if atom.0 == 0 {
        return 0;
    }
    let mut h = (atom.0 as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    h ^= h >> 30;
    h = h.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    h ^= h >> 27;
    h = h.wrapping_mul(0x94d0_49bb_1331_11eb);
    h ^= h >> 31;
    let b1 = (h & 63) as u32;
    let b2 = ((h >> 6) & 63) as u32;
    (1u64 << b1) | (1u64 << b2)
}

/// Returns `true` if `node_bloom` may contain all bits in `required_mask`.
#[inline]
pub const fn bloom_matches(node_bloom: u64, required_mask: u64) -> bool {
    (node_bloom & required_mask) == required_mask
}

const EMPTY_SLOT: u32 = u32::MAX;

#[inline]
fn fnv1a_bytes(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

#[inline]
fn fnv1a_ascii_lower(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        h ^= b.to_ascii_lowercase() as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// Fast open-addressing string interner backed by a single contiguous UTF-8 buffer.
#[derive(Clone, Debug)]
pub struct AtomTable {
    data: Vec<u8>,
    slices: Vec<TextSlice>,
    hashes: Vec<u64>,
    /// Open-addressing hash table storing atom indices (`EMPTY_SLOT` for empty).
    buckets: Vec<u32>,
}

impl Default for AtomTable {
    fn default() -> Self {
        Self::new()
    }
}

impl AtomTable {
    /// Creates a new `AtomTable` pre-seeded with `AtomId::EMPTY` (`""`).
    pub fn new() -> Self {
        let mut table = Self {
            data: Vec::with_capacity(1024),
            slices: Vec::with_capacity(128),
            hashes: Vec::with_capacity(128),
            buckets: vec![EMPTY_SLOT; 256],
        };
        // AtomId(0) == ""
        let h = fnv1a_bytes(b"");
        table.slices.push(TextSlice::EMPTY);
        table.hashes.push(h);
        table.insert_bucket(0, h);
        table
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.slices.len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.slices.len() <= 1
    }

    /// Interns `s` verbatim (case-sensitive).
    pub fn intern(&mut self, s: &str) -> AtomId {
        if s.is_empty() {
            return AtomId::EMPTY;
        }
        let bytes = s.as_bytes();
        let hash = fnv1a_bytes(bytes);
        let mask = self.buckets.len() - 1;
        let mut idx = (hash as usize) & mask;
        loop {
            let slot = self.buckets[idx];
            if slot == EMPTY_SLOT {
                break;
            }
            if self.hashes[slot as usize] == hash && self.resolve_bytes(slot) == bytes {
                return AtomId(slot);
            }
            idx = (idx + 1) & mask;
        }
        self.push_new(bytes, hash)
    }

    /// Interns `s` after ASCII lowercasing (zero allocation when already lowercase or already interned).
    pub fn intern_ascii_lowercase(&mut self, s: &str) -> AtomId {
        if s.is_empty() {
            return AtomId::EMPTY;
        }
        let bytes = s.as_bytes();
        if !bytes.iter().any(|b| b.is_ascii_uppercase()) {
            return self.intern(s);
        }
        let hash = fnv1a_ascii_lower(bytes);
        let mask = self.buckets.len() - 1;
        let mut idx = (hash as usize) & mask;
        loop {
            let slot = self.buckets[idx];
            if slot == EMPTY_SLOT {
                break;
            }
            if self.hashes[slot as usize] == hash {
                let existing = self.resolve_bytes(slot);
                if existing.len() == bytes.len()
                    && existing
                        .iter()
                        .zip(bytes.iter())
                        .all(|(&a, &b)| a == b.to_ascii_lowercase())
                {
                    return AtomId(slot);
                }
            }
            idx = (idx + 1) & mask;
        }
        let lower = s.to_ascii_lowercase();
        self.push_new(lower.as_bytes(), hash)
    }

    /// Looks up `s` verbatim without inserting.
    pub fn lookup(&self, s: &str) -> Option<AtomId> {
        if s.is_empty() {
            return Some(AtomId::EMPTY);
        }
        let bytes = s.as_bytes();
        let hash = fnv1a_bytes(bytes);
        let mask = self.buckets.len() - 1;
        let mut idx = (hash as usize) & mask;
        loop {
            let slot = self.buckets[idx];
            if slot == EMPTY_SLOT {
                return None;
            }
            if self.hashes[slot as usize] == hash && self.resolve_bytes(slot) == bytes {
                return Some(AtomId(slot));
            }
            idx = (idx + 1) & mask;
        }
    }

    /// Looks up `s` case-insensitively (ASCII) without allocating or inserting.
    pub fn lookup_ascii_lowercase(&self, s: &str) -> Option<AtomId> {
        if s.is_empty() {
            return Some(AtomId::EMPTY);
        }
        let bytes = s.as_bytes();
        let hash = fnv1a_ascii_lower(bytes);
        let mask = self.buckets.len() - 1;
        let mut idx = (hash as usize) & mask;
        loop {
            let slot = self.buckets[idx];
            if slot == EMPTY_SLOT {
                return None;
            }
            if self.hashes[slot as usize] == hash {
                let existing = self.resolve_bytes(slot);
                if existing.len() == bytes.len()
                    && existing
                        .iter()
                        .zip(bytes.iter())
                        .all(|(&a, &b)| a == b.to_ascii_lowercase())
                {
                    return Some(AtomId(slot));
                }
            }
            idx = (idx + 1) & mask;
        }
    }

    /// Resolves an `AtomId` back to its `&str`.
    #[inline]
    pub fn resolve(&self, id: AtomId) -> &str {
        let slice = self.slices[id.0 as usize];
        let bytes = &self.data[slice.start()..slice.end()];
        // SAFETY: `AtomTable` only ever inserts valid UTF-8 `&str` bytes.
        unsafe { std::str::from_utf8_unchecked(bytes) }
    }

    #[inline]
    fn resolve_bytes(&self, id: u32) -> &[u8] {
        let slice = self.slices[id as usize];
        &self.data[slice.start()..slice.end()]
    }

    fn push_new(&mut self, bytes: &[u8], hash: u64) -> AtomId {
        if (self.slices.len() + 1) * 10 >= self.buckets.len() * 7 {
            self.grow_buckets();
        }
        let offset = self.data.len() as u32;
        let len = bytes.len() as u32;
        self.data.extend_from_slice(bytes);
        let id = self.slices.len() as u32;
        self.slices.push(TextSlice { offset, len });
        self.hashes.push(hash);
        self.insert_bucket(id, hash);
        AtomId(id)
    }

    fn insert_bucket(&mut self, id: u32, hash: u64) {
        let mask = self.buckets.len() - 1;
        let mut idx = (hash as usize) & mask;
        while self.buckets[idx] != EMPTY_SLOT {
            idx = (idx + 1) & mask;
        }
        self.buckets[idx] = id;
    }

    fn grow_buckets(&mut self) {
        let new_cap = (self.buckets.len() * 2).max(256);
        self.buckets.clear();
        self.buckets.resize(new_cap, EMPTY_SLOT);
        let mask = new_cap - 1;
        for (id, &hash) in self.hashes.iter().enumerate() {
            let mut idx = (hash as usize) & mask;
            while self.buckets[idx] != EMPTY_SLOT {
                idx = (idx + 1) & mask;
            }
            self.buckets[idx] = id as u32;
        }
    }

    /// Total heap memory used by this `AtomTable` in bytes.
    pub fn memory_bytes(&self) -> usize {
        self.data.capacity()
            + self.slices.capacity() * std::mem::size_of::<TextSlice>()
            + self.hashes.capacity() * std::mem::size_of::<u64>()
            + self.buckets.capacity() * std::mem::size_of::<u32>()
    }
}

/// Pre-interned common HTML attribute name atoms for O(1) attribute lookup.
#[derive(Copy, Clone, Debug)]
pub struct CommonAtoms {
    pub id: AtomId,
    pub class: AtomId,
    pub href: AtomId,
    pub src: AtomId,
    pub style: AtomId,
    pub r#type: AtomId,
    pub name: AtomId,
    pub value: AtomId,
    pub action: AtomId,
    pub method: AtomId,
    pub colspan: AtomId,
    pub rowspan: AtomId,
    pub width: AtomId,
    pub height: AtomId,
    pub alt: AtomId,
    pub placeholder: AtomId,
    pub rel: AtomId,
    pub title: AtomId,
    pub target: AtomId,
    pub bgcolor: AtomId,
    pub color: AtomId,
    pub align: AtomId,
    pub valign: AtomId,
    pub border: AtomId,
    pub cellpadding: AtomId,
    pub cellspacing: AtomId,
    pub checked: AtomId,
    pub disabled: AtomId,
    pub selected: AtomId,
    pub size: AtomId,
    pub rows: AtomId,
    pub cols: AtomId,
    pub hidden: AtomId,
}

impl CommonAtoms {
    pub fn new(atoms: &mut AtomTable) -> Self {
        Self {
            id: atoms.intern("id"),
            class: atoms.intern("class"),
            href: atoms.intern("href"),
            src: atoms.intern("src"),
            style: atoms.intern("style"),
            r#type: atoms.intern("type"),
            name: atoms.intern("name"),
            value: atoms.intern("value"),
            action: atoms.intern("action"),
            method: atoms.intern("method"),
            colspan: atoms.intern("colspan"),
            rowspan: atoms.intern("rowspan"),
            width: atoms.intern("width"),
            height: atoms.intern("height"),
            alt: atoms.intern("alt"),
            placeholder: atoms.intern("placeholder"),
            rel: atoms.intern("rel"),
            title: atoms.intern("title"),
            target: atoms.intern("target"),
            bgcolor: atoms.intern("bgcolor"),
            color: atoms.intern("color"),
            align: atoms.intern("align"),
            valign: atoms.intern("valign"),
            border: atoms.intern("border"),
            cellpadding: atoms.intern("cellpadding"),
            cellspacing: atoms.intern("cellspacing"),
            checked: atoms.intern("checked"),
            disabled: atoms.intern("disabled"),
            selected: atoms.intern("selected"),
            size: atoms.intern("size"),
            rows: atoms.intern("rows"),
            cols: atoms.intern("cols"),
            hidden: atoms.intern("hidden"),
        }
    }
}
