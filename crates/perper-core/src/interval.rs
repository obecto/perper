//! Overflow-safe interval, gap and split algebra (spec §2.1, §2.2, §2.5, §3.1, §5.4).
//!
//! Keys only need a total order. Discrete keys (integers) additionally expose an
//! immediate neighbour, which lets the algebra prove that two inclusive ranges
//! are adjacent without ever computing `key + 1` unchecked. Keys without an
//! immediate neighbour keep exact open bounds such as `(b, c]`; no epsilon is
//! ever fabricated for them.

use std::cmp::Ordering;
use std::fmt;

/// The immediate neighbour of a key in its total order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Neighbor<K> {
    /// The key type is discrete and this is the adjacent key.
    Key(K),
    /// The key type is discrete and the key is the first or last of its domain.
    DomainEdge,
    /// The key order does not allow adjacency to be proven (spec §3.1).
    Unprovable,
}

/// A totally ordered stream key with a lossless canonical representation.
///
/// The order is part of the stream contract (spec §3.1). `successor` and
/// `predecessor` must be consistent with `Ord`: when they return
/// [`Neighbor::Key`], no key lies strictly between the two.
pub trait StreamKey: Ord + Clone {
    /// The smallest key strictly greater than `self`, if that can be proven.
    fn successor(&self) -> Neighbor<Self>;
    /// The greatest key strictly smaller than `self`, if that can be proven.
    fn predecessor(&self) -> Neighbor<Self>;
    /// Appends a lossless, self-delimiting encoding used for stable identifiers.
    fn encode_canonical(&self, out: &mut Vec<u8>);
    /// The key `distance` key steps before this one, or the first key of the
    /// domain when fewer keys precede it. `None` for a key type without a
    /// fixed step between keys, which is the default.
    fn key_before(&self, distance: u64) -> Option<Self> {
        let _ = distance;
        None
    }
}

/// A discrete key: every key except the domain edges has both neighbours.
pub trait DiscreteKey: StreamKey + Copy {
    /// The smallest key of the domain.
    const MIN_KEY: Self;
    /// The greatest key of the domain.
    const MAX_KEY: Self;
    /// The next key, or `None` at [`DiscreteKey::MAX_KEY`].
    fn checked_next(self) -> Option<Self>;
    /// The previous key, or `None` at [`DiscreteKey::MIN_KEY`].
    fn checked_prev(self) -> Option<Self>;
    /// The key `delta` steps away, or `None` when it leaves the domain.
    fn checked_offset(self, delta: i128) -> Option<Self>;
}

fn offset_via_i128<T>(key: T, delta: i128) -> Option<T>
where
    T: TryFrom<i128> + Into<i128>,
{
    key.into()
        .checked_add(delta)
        .and_then(|shifted| T::try_from(shifted).ok())
}

fn offset_i128(key: i128, delta: i128) -> Option<i128> {
    key.checked_add(delta)
}

fn offset_u128(key: u128, delta: i128) -> Option<u128> {
    if delta >= 0 {
        key.checked_add(delta.unsigned_abs())
    } else {
        key.checked_sub(delta.unsigned_abs())
    }
}

macro_rules! impl_discrete_key {
    ($($ty:ty, $tag:expr, $offset:path;)+) => {$(
        impl StreamKey for $ty {
            fn successor(&self) -> Neighbor<Self> {
                self.checked_add(1).map_or(Neighbor::DomainEdge, Neighbor::Key)
            }

            fn predecessor(&self) -> Neighbor<Self> {
                self.checked_sub(1).map_or(Neighbor::DomainEdge, Neighbor::Key)
            }

            fn encode_canonical(&self, out: &mut Vec<u8>) {
                out.push($tag);
                out.extend_from_slice(&self.to_be_bytes());
            }

            fn key_before(&self, distance: u64) -> Option<Self> {
                let back = i128::from(distance).saturating_neg();
                Some($offset(*self, back).unwrap_or(<$ty>::MIN))
            }
        }

        impl DiscreteKey for $ty {
            const MIN_KEY: Self = <$ty>::MIN;
            const MAX_KEY: Self = <$ty>::MAX;

            fn checked_next(self) -> Option<Self> {
                self.checked_add(1)
            }

            fn checked_prev(self) -> Option<Self> {
                self.checked_sub(1)
            }

            fn checked_offset(self, delta: i128) -> Option<Self> {
                $offset(self, delta)
            }
        }
    )+};
}

impl_discrete_key! {
    i64, b'i', offset_via_i128;
    u64, b'u', offset_via_i128;
    i128, b'I', offset_i128;
    u128, b'U', offset_u128;
}

/// A `u64` key that has no `i64` representation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KeyOutOfRange {
    /// The key that exceeds `i64::MAX`.
    pub key: u64,
}

impl fmt::Display for KeyOutOfRange {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "key {} does not fit a signed 64-bit key", self.key)
    }
}

impl std::error::Error for KeyOutOfRange {}

/// Converts an unsigned key to the signed integer key type without wrapping.
pub fn u64_key_to_i64(key: u64) -> Result<i64, KeyOutOfRange> {
    i64::try_from(key).map_err(|_| KeyOutOfRange { key })
}

/// Strings are ordered by their UTF-8 bytes and treated as non-discrete:
/// inclusive ranges of strings are never split, because adjacency of two
/// string keys cannot be proven from the order alone.
impl StreamKey for String {
    fn successor(&self) -> Neighbor<Self> {
        Neighbor::Unprovable
    }

    fn predecessor(&self) -> Neighbor<Self> {
        Neighbor::Unprovable
    }

    fn encode_canonical(&self, out: &mut Vec<u8>) {
        out.push(b's');
        out.extend_from_slice(&(self.len() as u64).to_be_bytes());
        out.extend_from_slice(self.as_bytes());
    }
}

/// An interval or split-validation error about the interval itself.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IntervalError<K> {
    /// `from > to`. Reported before any coverage lookup (spec §2.1).
    ReversedRange {
        /// The requested start.
        from: K,
        /// The requested end.
        to: K,
    },
    /// The bounds are ordered but contain no key, e.g. `(k, k]`.
    EmptyInterval,
}

impl<K: fmt::Debug> fmt::Display for IntervalError<K> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ReversedRange { from, to } => {
                write!(f, "reversed range: from {from:?} is greater than to {to:?}")
            }
            Self::EmptyInterval => write!(f, "the interval contains no key"),
        }
    }
}

impl<K: fmt::Debug> std::error::Error for IntervalError<K> {}

/// One end of an [`Interval`].
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Bound<K> {
    /// The key itself belongs to the interval.
    Included(K),
    /// The key itself is outside the interval.
    Excluded(K),
}

impl<K> Bound<K> {
    /// The key this bound is anchored at.
    pub fn key(&self) -> &K {
        match self {
            Self::Included(key) | Self::Excluded(key) => key,
        }
    }

    /// Whether the anchor key belongs to the interval.
    pub fn is_included(&self) -> bool {
        matches!(self, Self::Included(_))
    }

    /// Orders two bounds as the ends of intervals: `k)` ends before `k]`.
    pub fn cmp_as_end(&self, other: &Self) -> Ordering
    where
        K: Ord,
    {
        cmp_upper(self, other)
    }

    /// The bound of the complementary side: `..k]` ends where `(k..` starts.
    fn flipped(&self) -> Self
    where
        K: Clone,
    {
        match self {
            Self::Included(key) => Self::Excluded(key.clone()),
            Self::Excluded(key) => Self::Included(key.clone()),
        }
    }
}

/// Orders two lower bounds: `[k` starts before `(k`.
fn cmp_lower<K: Ord>(a: &Bound<K>, b: &Bound<K>) -> Ordering {
    a.key()
        .cmp(b.key())
        .then_with(|| b.is_included().cmp(&a.is_included()))
}

/// Orders two upper bounds: `k)` ends before `k]`.
fn cmp_upper<K: Ord>(a: &Bound<K>, b: &Bound<K>) -> Ordering {
    a.key()
        .cmp(b.key())
        .then_with(|| a.is_included().cmp(&b.is_included()))
}

/// Whether some key can satisfy both the lower and the upper bound.
fn bounds_overlap<K: Ord>(lower: &Bound<K>, upper: &Bound<K>) -> bool {
    match lower.key().cmp(upper.key()) {
        Ordering::Less => true,
        Ordering::Equal => lower.is_included() && upper.is_included(),
        Ordering::Greater => false,
    }
}

/// Whether an interval ending at `upper` and a later one starting at `lower`
/// form one contiguous interval: they overlap, share a bound that at least one
/// of them includes, or are provably adjacent discrete keys.
fn bounds_touch<K: StreamKey>(upper: &Bound<K>, lower: &Bound<K>) -> bool {
    match upper.key().cmp(lower.key()) {
        Ordering::Greater => true,
        Ordering::Equal => upper.is_included() || lower.is_included(),
        Ordering::Less => match (upper, lower) {
            (Bound::Included(last), Bound::Included(first)) => {
                matches!(last.successor(), Neighbor::Key(next) if next == *first)
            }
            _ => false,
        },
    }
}

/// A non-empty interval with exact, independently open or closed bounds.
///
/// Discrete keys are normalized to closed bounds on construction, so
/// `(3, 7]` over integers is stored as `[4, 7]`. Non-discrete keys keep the
/// bounds exactly as given (spec §3.1).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Interval<K> {
    lower: Bound<K>,
    upper: Bound<K>,
}

impl<K: StreamKey> Interval<K> {
    /// Builds an interval, rejecting reversed and empty bounds.
    pub fn new(lower: Bound<K>, upper: Bound<K>) -> Result<Self, IntervalError<K>> {
        if lower.key() > upper.key() {
            return Err(IntervalError::ReversedRange {
                from: lower.key().clone(),
                to: upper.key().clone(),
            });
        }
        Self::from_bounds(lower, upper).ok_or(IntervalError::EmptyInterval)
    }

    /// `[start, end]`.
    pub fn closed(start: K, end: K) -> Result<Self, IntervalError<K>> {
        Self::new(Bound::Included(start), Bound::Included(end))
    }

    /// `(start, end]`.
    pub fn open_closed(start: K, end: K) -> Result<Self, IntervalError<K>> {
        Self::new(Bound::Excluded(start), Bound::Included(end))
    }

    /// `[start, end)`.
    pub fn closed_open(start: K, end: K) -> Result<Self, IntervalError<K>> {
        Self::new(Bound::Included(start), Bound::Excluded(end))
    }

    /// `(start, end)`.
    pub fn open(start: K, end: K) -> Result<Self, IntervalError<K>> {
        Self::new(Bound::Excluded(start), Bound::Excluded(end))
    }

    /// The single-key interval `[key, key]`.
    pub fn point(key: K) -> Self {
        Self {
            lower: Bound::Included(key.clone()),
            upper: Bound::Included(key),
        }
    }

    /// Normalizes the bounds and returns `None` when no key is left.
    fn from_bounds(lower: Bound<K>, upper: Bound<K>) -> Option<Self> {
        let lower = match lower {
            Bound::Excluded(key) => match key.successor() {
                Neighbor::Key(next) => Bound::Included(next),
                Neighbor::DomainEdge => return None,
                Neighbor::Unprovable => Bound::Excluded(key),
            },
            included => included,
        };
        let upper = match upper {
            Bound::Excluded(key) => match key.predecessor() {
                Neighbor::Key(previous) => Bound::Included(previous),
                Neighbor::DomainEdge => return None,
                Neighbor::Unprovable => Bound::Excluded(key),
            },
            included => included,
        };
        bounds_overlap(&lower, &upper).then_some(Self { lower, upper })
    }

    /// The lower bound.
    pub fn lower(&self) -> &Bound<K> {
        &self.lower
    }

    /// The upper bound.
    pub fn upper(&self) -> &Bound<K> {
        &self.upper
    }

    /// The interval as an inclusive range, when both bounds are inclusive.
    ///
    /// Only such intervals may be handed to `split_range` (spec §3.1).
    pub fn as_closed(&self) -> Option<ClosedRange<K>> {
        match (&self.lower, &self.upper) {
            (Bound::Included(start), Bound::Included(end)) => {
                Some(ClosedRange::new(start.clone(), end.clone()))
            }
            _ => None,
        }
    }

    /// Whether `key` belongs to the interval.
    pub fn contains_key(&self, key: &K) -> bool {
        let above_lower = match &self.lower {
            Bound::Included(lower) => key >= lower,
            Bound::Excluded(lower) => key > lower,
        };
        let below_upper = match &self.upper {
            Bound::Included(upper) => key <= upper,
            Bound::Excluded(upper) => key < upper,
        };
        above_lower && below_upper
    }

    /// Whether every key of `other` belongs to `self`.
    pub fn contains_interval(&self, other: &Self) -> bool {
        cmp_lower(&self.lower, &other.lower) != Ordering::Greater
            && cmp_upper(&self.upper, &other.upper) != Ordering::Less
    }

    /// Whether the two intervals share at least one key.
    pub fn intersects(&self, other: &Self) -> bool {
        bounds_overlap(&self.lower, &other.upper) && bounds_overlap(&other.lower, &self.upper)
    }

    /// The interval widened downwards so that it starts at `start`, which is
    /// then included. An interval that already starts before `start`, or
    /// includes it as its first key, is returned as it is.
    pub fn extended_down_to(&self, start: K) -> Self {
        if start > *self.lower.key() {
            return self.clone();
        }
        Self {
            lower: Bound::Included(start),
            upper: self.upper.clone(),
        }
    }

    /// Whether every key of the interval lies after everything up to `end`.
    pub fn starts_after(&self, end: &Bound<K>) -> bool {
        !bounds_overlap(&self.lower, end)
    }

    /// Whether the interval starts exactly where everything up to `end`
    /// stops: they share no key and it can be proven that none lies between.
    pub fn starts_right_after(&self, end: &Bound<K>) -> bool {
        match (end, &self.lower) {
            (Bound::Included(last), Bound::Excluded(first))
            | (Bound::Excluded(last), Bound::Included(first)) => last == first,
            (Bound::Included(last), Bound::Included(first)) => {
                matches!(last.successor(), Neighbor::Key(next) if next == *first)
            }
            (Bound::Excluded(_), Bound::Excluded(_)) => false,
        }
    }

    /// Orders intervals by where they start.
    pub fn cmp_start(&self, other: &Self) -> Ordering {
        cmp_lower(&self.lower, &other.lower)
    }

    /// Appends a lossless encoding of both bounds, used for stable identifiers.
    pub fn encode_canonical(&self, out: &mut Vec<u8>) {
        for bound in [&self.lower, &self.upper] {
            out.push(u8::from(bound.is_included()));
            bound.key().encode_canonical(out);
        }
    }
}

impl<K: fmt::Debug> fmt::Display for Interval<K> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let open = if self.lower.is_included() { '[' } else { '(' };
        let close = if self.upper.is_included() { ']' } else { ')' };
        write!(
            f,
            "{open}{:?}, {:?}{close}",
            self.lower.key(),
            self.upper.key()
        )
    }
}

/// A client-facing range with both ends included, exactly as supplied.
///
/// The pair is deliberately unvalidated so that a reversed request or a
/// reversed `split_range` part can be represented and rejected explicitly.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ClosedRange<K> {
    /// The first key, included.
    pub start: K,
    /// The last key, included.
    pub end: K,
}

impl<K: StreamKey> ClosedRange<K> {
    /// Builds the pair without validating it.
    pub const fn new(start: K, end: K) -> Self {
        Self { start, end }
    }

    /// Rejects `start > end`.
    pub fn validate(&self) -> Result<(), IntervalError<K>> {
        if self.start > self.end {
            return Err(IntervalError::ReversedRange {
                from: self.start.clone(),
                to: self.end.clone(),
            });
        }
        Ok(())
    }

    /// The validated range as an [`Interval`].
    pub fn to_interval(&self) -> Result<Interval<K>, IntervalError<K>> {
        Interval::closed(self.start.clone(), self.end.clone())
    }

    /// Whether the range holds exactly one key.
    pub fn is_single_key(&self) -> bool {
        self.start == self.end
    }
}

impl<K: fmt::Debug> fmt::Display for ClosedRange<K> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "[{:?}, {:?}]", self.start, self.end)
    }
}

/// A normalized set of covered intervals: sorted, disjoint and merged.
///
/// "Covered" means verified complete. It says nothing about row counts, so a
/// span with data and a span proven empty are both plain coverage (spec §2.6,
/// §5.1). Two intervals are merged when they overlap, share an included bound
/// or are provably adjacent discrete keys.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CoverageSet<K> {
    intervals: Vec<Interval<K>>,
}

impl<K> Default for CoverageSet<K> {
    fn default() -> Self {
        Self {
            intervals: Vec::new(),
        }
    }
}

impl<K: StreamKey> CoverageSet<K> {
    /// An empty set.
    pub fn new() -> Self {
        Self::default()
    }

    /// The covered intervals in ascending order.
    pub fn intervals(&self) -> &[Interval<K>] {
        &self.intervals
    }

    /// Whether nothing is covered.
    pub fn is_empty(&self) -> bool {
        self.intervals.is_empty()
    }

    /// Adds coverage, merging it with every interval it touches.
    pub fn insert_covered(&mut self, interval: Interval<K>) {
        let mut merged = Some(interval);
        let mut result = Vec::with_capacity(self.intervals.len().saturating_add(1));
        for existing in self.intervals.drain(..) {
            let Some(candidate) = merged.take() else {
                result.push(existing);
                continue;
            };
            let existing_first = cmp_lower(&existing.lower, &candidate.lower) != Ordering::Greater;
            let (first, second) = if existing_first {
                (existing, candidate)
            } else {
                (candidate, existing)
            };
            if bounds_touch(&first.upper, &second.lower) {
                let upper = if cmp_upper(&first.upper, &second.upper) == Ordering::Less {
                    second.upper
                } else {
                    first.upper
                };
                merged = Some(Interval {
                    lower: first.lower,
                    upper,
                });
            } else if existing_first {
                result.push(first);
                merged = Some(second);
            } else {
                result.push(first);
                result.push(second);
            }
        }
        result.extend(merged);
        self.intervals = result;
    }

    /// The maximal uncovered intervals of `query`, sorted and disjoint.
    ///
    /// A reversed query is rejected before coverage is consulted (spec §2.1).
    pub fn find_gaps(&self, query: &ClosedRange<K>) -> Result<Vec<Interval<K>>, IntervalError<K>> {
        let target = query.to_interval()?;
        Ok(self.uncovered_within(&target))
    }

    /// The covered intervals from the first one on that does not end before
    /// `target` starts. They are sorted by their ends too, being disjoint.
    fn reaching(&self, target: &Interval<K>) -> impl Iterator<Item = &Interval<K>> {
        let first = self
            .intervals
            .partition_point(|covered| !bounds_overlap(&target.lower, &covered.upper));
        self.intervals.iter().skip(first)
    }

    /// The maximal uncovered intervals of `target`, sorted and disjoint.
    pub fn uncovered_within(&self, target: &Interval<K>) -> Vec<Interval<K>> {
        let mut gaps = Vec::new();
        let mut cursor = target.lower.clone();
        for covered in self.reaching(target) {
            if !bounds_overlap(&cursor, &covered.upper) {
                continue;
            }
            if !bounds_overlap(&covered.lower, &target.upper) {
                break;
            }
            if cmp_lower(&cursor, &covered.lower) == Ordering::Less {
                gaps.extend(Interval::from_bounds(cursor, covered.lower.flipped()));
            }
            cursor = covered.upper.flipped();
        }
        gaps.extend(Interval::from_bounds(cursor, target.upper.clone()));
        gaps
    }

    /// Whether every key of `target` is covered.
    pub fn covers(&self, target: &Interval<K>) -> bool {
        self.uncovered_within(target).is_empty()
    }

    /// Whether at least one key of `target` is covered.
    pub fn intersects(&self, target: &Interval<K>) -> bool {
        self.reaching(target)
            .next()
            .is_some_and(|covered| covered.intersects(target))
    }
}

impl<K: StreamKey> FromIterator<Interval<K>> for CoverageSet<K> {
    fn from_iter<I: IntoIterator<Item = Interval<K>>>(intervals: I) -> Self {
        let mut sorted: Vec<Interval<K>> = intervals.into_iter().collect();
        sorted.sort_by(Interval::cmp_start);
        let mut merged: Vec<Interval<K>> = Vec::new();
        for interval in sorted {
            match merged.last_mut() {
                Some(last) if bounds_touch(&last.upper, &interval.lower) => {
                    if cmp_upper(&last.upper, &interval.upper) == Ordering::Less {
                        last.upper = interval.upper;
                    }
                }
                _ => merged.push(interval),
            }
        }
        Self { intervals: merged }
    }
}

/// The `offset` operation: a request for `[a, b]` reads `[a + start_delta, b + end_delta]`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct OffsetSpec {
    /// Added to the first requested key.
    pub start_delta: i128,
    /// Added to the last requested key.
    pub end_delta: i128,
}

impl OffsetSpec {
    /// Shifts a request once, before coverage lookup and splitting (spec §2.2).
    ///
    /// Returns `Ok(None)` when no key is left: nothing is retrieved and
    /// `split_range` is not called. A bound shifted past the key domain is the
    /// domain edge itself, because no key exists beyond it; that is the exact
    /// set `{k : a + p <= k <= b + q}`, not an approximation.
    pub fn apply_offset_once<K: DiscreteKey>(
        &self,
        query: &ClosedRange<K>,
    ) -> Result<Option<ClosedRange<K>>, IntervalError<K>> {
        query.validate()?;
        let start = match query.start.checked_offset(self.start_delta) {
            Some(start) => start,
            None if self.start_delta > 0 => return Ok(None),
            None => K::MIN_KEY,
        };
        let end = match query.end.checked_offset(self.end_delta) {
            Some(end) => end,
            None if self.end_delta < 0 => return Ok(None),
            None => K::MAX_KEY,
        };
        Ok((start <= end).then_some(ClosedRange::new(start, end)))
    }
}

/// Why a `split_range` answer was rejected (spec §2.5).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SplitError<K> {
    /// The free range handed to `split_range` is itself invalid.
    InvalidFreeRange(IntervalError<K>),
    /// The method returned no parts.
    EmptySplit,
    /// A part has `start > end`.
    ReversedPart {
        /// Position of the part in the answer.
        index: usize,
        /// The offending part.
        part: ClosedRange<K>,
    },
    /// A part reaches outside the free range.
    OutOfRange {
        /// Position of the part in the answer.
        index: usize,
        /// The offending part.
        part: ClosedRange<K>,
    },
    /// The first part does not start at the start of the free range.
    FirstPartStart {
        /// The start of the free range.
        expected: K,
        /// The start of the first part.
        found: K,
    },
    /// The last part does not end at the end of the free range.
    LastPartEnd {
        /// The end of the free range.
        expected: K,
        /// The end of the last part.
        found: K,
    },
    /// A part starts before the part that precedes it in the answer.
    Unordered {
        /// Position of the later part.
        index: usize,
    },
    /// Two consecutive parts share at least one key.
    Overlap {
        /// Position of the later part.
        index: usize,
        /// The end of the earlier part.
        previous_end: K,
        /// The start of the later part.
        start: K,
    },
    /// At least one key between two consecutive parts belongs to neither.
    Gap {
        /// Position of the later part.
        index: usize,
        /// The end of the earlier part.
        previous_end: K,
        /// The start of the later part.
        start: K,
    },
    /// The key order cannot prove that two consecutive parts are adjacent.
    UnprovableAdjacency {
        /// Position of the later part.
        index: usize,
        /// The end of the earlier part.
        previous_end: K,
        /// The start of the later part.
        start: K,
    },
}

impl<K: fmt::Debug> fmt::Display for SplitError<K> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidFreeRange(error) => write!(f, "invalid free range: {error}"),
            Self::EmptySplit => write!(f, "split_range returned no parts"),
            Self::ReversedPart { index, part } => write!(f, "part {index} {part} is reversed"),
            Self::OutOfRange { index, part } => {
                write!(f, "part {index} {part} reaches outside the free range")
            }
            Self::FirstPartStart { expected, found } => {
                write!(f, "the first part starts at {found:?}, expected {expected:?}")
            }
            Self::LastPartEnd { expected, found } => {
                write!(f, "the last part ends at {found:?}, expected {expected:?}")
            }
            Self::Unordered { index } => write!(f, "part {index} starts before its predecessor"),
            Self::Overlap { index, previous_end, start } => write!(
                f,
                "part {index} starts at {start:?} but the previous part already ends at {previous_end:?}"
            ),
            Self::Gap { index, previous_end, start } => write!(
                f,
                "keys between {previous_end:?} and {start:?} before part {index} belong to no part"
            ),
            Self::UnprovableAdjacency { index, previous_end, start } => write!(
                f,
                "cannot prove that {start:?} of part {index} directly follows {previous_end:?}"
            ),
        }
    }
}

impl<K: fmt::Debug> std::error::Error for SplitError<K> {}

/// Checks a whole `split_range` answer before any part is assigned (spec §2.5).
///
/// The parts must be non-empty, ordered, inside the free range, start at its
/// start, end at its end, and be provably adjacent so that every admissible
/// key belongs to exactly one part. For `[k, k]` this leaves `[(k, k)]` as the
/// only valid answer. For non-discrete keys adjacency cannot be proven, so
/// only the unsplit answer is valid.
pub fn validate_split_range<K: StreamKey>(
    free_range: &ClosedRange<K>,
    parts: &[ClosedRange<K>],
) -> Result<(), SplitError<K>> {
    free_range
        .validate()
        .map_err(SplitError::InvalidFreeRange)?;
    let (Some(first), Some(last)) = (parts.first(), parts.last()) else {
        return Err(SplitError::EmptySplit);
    };
    for (index, part) in parts.iter().enumerate() {
        if part.start > part.end {
            return Err(SplitError::ReversedPart {
                index,
                part: part.clone(),
            });
        }
        if part.start < free_range.start || part.end > free_range.end {
            return Err(SplitError::OutOfRange {
                index,
                part: part.clone(),
            });
        }
    }
    if first.start != free_range.start {
        return Err(SplitError::FirstPartStart {
            expected: free_range.start.clone(),
            found: first.start.clone(),
        });
    }
    for (index, (previous, next)) in parts.iter().zip(parts.iter().skip(1)).enumerate() {
        let index = index.saturating_add(1);
        let previous_end = previous.end.clone();
        let start = next.start.clone();
        if next.start < previous.start {
            return Err(SplitError::Unordered { index });
        }
        if next.start <= previous.end {
            return Err(SplitError::Overlap {
                index,
                previous_end,
                start,
            });
        }
        match previous.end.successor() {
            Neighbor::Key(adjacent) if adjacent == next.start => {}
            Neighbor::Key(_) | Neighbor::DomainEdge => {
                return Err(SplitError::Gap {
                    index,
                    previous_end,
                    start,
                });
            }
            Neighbor::Unprovable => {
                return Err(SplitError::UnprovableAdjacency {
                    index,
                    previous_end,
                    start,
                });
            }
        }
    }
    if last.end != free_range.end {
        return Err(SplitError::LastPartEnd {
            expected: free_range.end.clone(),
            found: last.end.clone(),
        });
    }
    Ok(())
}

/// The default `split_range`: one part for the whole free range, at any length.
pub fn default_split_range<K: StreamKey>(free_range: &ClosedRange<K>) -> Vec<ClosedRange<K>> {
    vec![free_range.clone()]
}

/// The optional `split_range` operation of a typed definition (spec §2.5).
///
/// The method is synchronous and pure: equal bounds give equal parts, and it
/// neither opens connections nor reads records.
pub trait SplitRange<K: StreamKey> {
    /// Splits one contiguous free interval into ordered inclusive parts.
    fn split_range(&self, free_range: &ClosedRange<K>) -> Vec<ClosedRange<K>> {
        default_split_range(free_range)
    }
}

#[cfg(test)]
mod tests {
    use std::hint::black_box;
    use std::time::{Duration, Instant};

    use super::*;

    fn closed(start: i64, end: i64) -> Interval<i64> {
        Interval::closed(start, end).unwrap()
    }

    fn range(start: i64, end: i64) -> ClosedRange<i64> {
        ClosedRange::new(start, end)
    }

    fn text(value: &str) -> String {
        value.to_owned()
    }

    #[test]
    fn discrete_neighbours_never_overflow() {
        assert_eq!(i64::MAX.checked_next(), None);
        assert_eq!(i64::MIN.checked_prev(), None);
        assert_eq!(u64::MAX.checked_next(), None);
        assert_eq!(0u64.checked_prev(), None);
        assert_eq!(i128::MAX.checked_next(), None);
        assert_eq!(i128::MIN.checked_prev(), None);
        assert_eq!(u128::MAX.checked_next(), None);
        assert_eq!(0u128.checked_prev(), None);
        assert_eq!(41i64.checked_next(), Some(42));
        assert_eq!(42u128.checked_prev(), Some(41));
        assert_eq!(i64::MAX.successor(), Neighbor::DomainEdge);
        assert_eq!(text("a").successor(), Neighbor::Unprovable);
    }

    #[test]
    fn checked_offset_stays_inside_the_domain() {
        assert_eq!(5u64.checked_offset(-5), Some(0));
        assert_eq!(5u64.checked_offset(-6), None);
        assert_eq!(u64::MAX.checked_offset(1), None);
        assert_eq!(i64::MIN.checked_offset(-1), None);
        assert_eq!(
            i64::MIN.checked_offset(i128::from(u64::MAX)),
            Some(i64::MAX)
        );
        assert_eq!(i128::MAX.checked_offset(1), None);
        assert_eq!(0u128.checked_offset(-1), None);
        assert_eq!(7u128.checked_offset(i128::MIN), None);
        assert_eq!(7u128.checked_offset(3), Some(10));
    }

    #[test]
    fn unsigned_keys_convert_to_signed_without_wrapping() {
        assert_eq!(u64_key_to_i64(0), Ok(0));
        assert_eq!(u64_key_to_i64(i64::MAX as u64), Ok(i64::MAX));
        assert_eq!(
            u64_key_to_i64(i64::MAX as u64 + 1),
            Err(KeyOutOfRange {
                key: i64::MAX as u64 + 1
            })
        );
        assert_eq!(
            u64_key_to_i64(u64::MAX),
            Err(KeyOutOfRange { key: u64::MAX })
        );
    }

    #[test]
    fn reversed_and_empty_intervals_are_rejected() {
        assert_eq!(
            Interval::closed(5i64, 4),
            Err(IntervalError::ReversedRange { from: 5, to: 4 })
        );
        assert_eq!(
            Interval::open_closed(4i64, 4),
            Err(IntervalError::EmptyInterval)
        );
        assert_eq!(Interval::open(3i64, 4), Err(IntervalError::EmptyInterval));
        assert_eq!(
            Interval::open_closed(i64::MAX, i64::MAX),
            Err(IntervalError::EmptyInterval)
        );
        assert_eq!(
            Interval::open(text("a"), text("a")),
            Err(IntervalError::EmptyInterval)
        );
    }

    #[test]
    fn discrete_bounds_normalize_to_closed() {
        assert_eq!(Interval::open_closed(3i64, 7).unwrap(), closed(4, 7));
        assert_eq!(Interval::closed_open(3i64, 7).unwrap(), closed(3, 6));
        assert_eq!(Interval::open(3i64, 7).unwrap(), closed(4, 6));
        assert_eq!(closed(4, 7).as_closed(), Some(range(4, 7)));
    }

    #[test]
    fn non_discrete_bounds_stay_exact() {
        let remainder = Interval::open_closed(text("b"), text("c")).unwrap();
        assert_eq!(remainder.lower(), &Bound::Excluded(text("b")));
        assert_eq!(remainder.as_closed(), None);
        assert!(!remainder.contains_key(&text("b")));
        assert!(remainder.contains_key(&text("bb")));
        assert!(remainder.contains_key(&text("c")));
        assert_eq!(remainder.to_string(), "(\"b\", \"c\"]");
    }

    #[test]
    fn insert_merges_overlapping_and_adjacent_discrete_intervals() {
        let mut coverage = CoverageSet::new();
        coverage.insert_covered(closed(10, 19));
        coverage.insert_covered(closed(0, 4));
        coverage.insert_covered(closed(30, 39));
        assert_eq!(
            coverage.intervals(),
            &[closed(0, 4), closed(10, 19), closed(30, 39)]
        );
        coverage.insert_covered(closed(5, 9));
        assert_eq!(coverage.intervals(), &[closed(0, 19), closed(30, 39)]);
        coverage.insert_covered(closed(15, 35));
        assert_eq!(coverage.intervals(), &[closed(0, 39)]);
        coverage.insert_covered(closed(3, 8));
        assert_eq!(coverage.intervals(), &[closed(0, 39)]);
    }

    #[test]
    fn insert_merges_at_the_domain_edges_without_overflow() {
        let mut coverage = CoverageSet::new();
        coverage.insert_covered(closed(i64::MAX, i64::MAX));
        coverage.insert_covered(closed(i64::MAX - 1, i64::MAX - 1));
        coverage.insert_covered(closed(i64::MIN, i64::MIN));
        assert_eq!(
            coverage.intervals(),
            &[closed(i64::MIN, i64::MIN), closed(i64::MAX - 1, i64::MAX)]
        );
        assert_eq!(
            coverage.find_gaps(&range(i64::MIN, i64::MAX)).unwrap(),
            vec![closed(i64::MIN + 1, i64::MAX - 2)]
        );
    }

    #[test]
    fn find_gaps_returns_maximal_sorted_uncovered_intervals() {
        let coverage: CoverageSet<i64> = [closed(0, 99), closed(200, 299)].into_iter().collect();
        assert_eq!(
            coverage.find_gaps(&range(0, 299)).unwrap(),
            vec![closed(100, 199)]
        );
        assert_eq!(
            coverage.find_gaps(&range(-10, 350)).unwrap(),
            vec![closed(-10, -1), closed(100, 199), closed(300, 350)]
        );
        assert_eq!(coverage.find_gaps(&range(20, 80)).unwrap(), vec![]);
        assert_eq!(
            coverage.find_gaps(&range(150, 150)).unwrap(),
            vec![closed(150, 150)]
        );
        assert_eq!(
            CoverageSet::new().find_gaps(&range(0, 9)).unwrap(),
            vec![closed(0, 9)]
        );
    }

    #[test]
    fn find_gaps_rejects_a_reversed_query_with_empty_and_full_coverage() {
        let reversed = range(9, 0);
        let expected = Err(IntervalError::ReversedRange { from: 9, to: 0 });
        assert_eq!(CoverageSet::new().find_gaps(&reversed), expected);
        let full: CoverageSet<i64> = [closed(i64::MIN, i64::MAX)].into_iter().collect();
        assert_eq!(full.find_gaps(&reversed), expected);
    }

    #[test]
    fn find_gaps_handles_full_domain_coverage() {
        let full: CoverageSet<u64> = [Interval::closed(0u64, u64::MAX).unwrap()]
            .into_iter()
            .collect();
        assert_eq!(
            full.find_gaps(&ClosedRange::new(0, u64::MAX)).unwrap(),
            vec![]
        );
        assert_eq!(
            full.find_gaps(&ClosedRange::new(u64::MAX, u64::MAX))
                .unwrap(),
            vec![]
        );
    }

    #[test]
    fn non_discrete_remainder_keeps_an_open_start() {
        let mut coverage = CoverageSet::new();
        coverage.insert_covered(Interval::closed(text("a"), text("b")).unwrap());
        let gaps = coverage
            .find_gaps(&ClosedRange::new(text("a"), text("c")))
            .unwrap();
        assert_eq!(
            gaps,
            vec![Interval::open_closed(text("b"), text("c")).unwrap()]
        );

        coverage.insert_covered(Interval::open_closed(text("b"), text("c")).unwrap());
        assert_eq!(
            coverage.intervals(),
            &[Interval::closed(text("a"), text("c")).unwrap()]
        );
    }

    #[test]
    fn non_discrete_intervals_merge_only_when_a_shared_bound_is_included() {
        let mut coverage = CoverageSet::new();
        coverage.insert_covered(Interval::closed_open(text("a"), text("b")).unwrap());
        coverage.insert_covered(Interval::open_closed(text("b"), text("c")).unwrap());
        assert_eq!(coverage.intervals().len(), 2);
        let gaps = coverage
            .find_gaps(&ClosedRange::new(text("a"), text("c")))
            .unwrap();
        assert_eq!(gaps, vec![Interval::point(text("b"))]);

        coverage.insert_covered(Interval::closed(text("d"), text("e")).unwrap());
        assert_eq!(coverage.intervals().len(), 3);
        coverage.insert_covered(Interval::point(text("b")));
        assert_eq!(coverage.intervals().len(), 2);
    }

    #[test]
    fn offset_is_applied_once_before_splitting() {
        let offset = OffsetSpec {
            start_delta: 1,
            end_delta: -1,
        };
        let whole = offset.apply_offset_once(&range(0, 9)).unwrap().unwrap();
        assert_eq!(whole, range(1, 8));

        let parts = [range(1, 4), range(5, 8)];
        assert_eq!(validate_split_range(&whole, &parts), Ok(()));
        let read_by_parts: Vec<i64> = parts
            .iter()
            .flat_map(|part| part.start..=part.end)
            .collect();
        assert_eq!(read_by_parts, (1..=8).collect::<Vec<_>>());

        let shifted_separately: Vec<i64> = [range(0, 4), range(5, 9)]
            .iter()
            .filter_map(|part| offset.apply_offset_once(part).unwrap())
            .flat_map(|part| part.start..=part.end)
            .collect();
        assert_eq!(shifted_separately, vec![1, 2, 3, 6, 7, 8]);
    }

    #[test]
    fn offset_that_leaves_no_key_yields_no_range() {
        let offset = OffsetSpec {
            start_delta: 1,
            end_delta: -1,
        };
        assert_eq!(offset.apply_offset_once(&range(4, 5)).unwrap(), None);
        assert_eq!(offset.apply_offset_once(&range(4, 4)).unwrap(), None);
        assert_eq!(
            offset.apply_offset_once(&range(5, 4)),
            Err(IntervalError::ReversedRange { from: 5, to: 4 })
        );
    }

    #[test]
    fn offset_past_the_domain_keeps_the_exact_key_set() {
        let forward = OffsetSpec {
            start_delta: 1,
            end_delta: 1,
        };
        assert_eq!(
            forward
                .apply_offset_once(&ClosedRange::new(5u64, u64::MAX))
                .unwrap(),
            Some(ClosedRange::new(6, u64::MAX))
        );
        assert_eq!(
            forward
                .apply_offset_once(&ClosedRange::new(u64::MAX, u64::MAX))
                .unwrap(),
            None
        );
        let backward = OffsetSpec {
            start_delta: -1,
            end_delta: -1,
        };
        assert_eq!(
            backward
                .apply_offset_once(&ClosedRange::new(0u64, 9))
                .unwrap(),
            Some(ClosedRange::new(0, 8))
        );
        assert_eq!(
            backward
                .apply_offset_once(&ClosedRange::new(0u64, 0))
                .unwrap(),
            None
        );
    }

    #[test]
    fn default_split_returns_the_whole_range_at_any_length() {
        struct Unsplit;
        impl SplitRange<i64> for Unsplit {}

        for free in [range(7, 7), range(0, 999), range(i64::MIN, i64::MAX)] {
            let parts = Unsplit.split_range(&free);
            assert_eq!(parts, vec![free.clone()]);
            assert_eq!(validate_split_range(&free, &parts), Ok(()));
        }
    }

    #[test]
    fn valid_splits_are_accepted() {
        assert_eq!(
            validate_split_range(&range(400, 599), &[range(400, 499), range(500, 599)]),
            Ok(())
        );
        assert_eq!(
            validate_split_range(&range(0, 2), &[range(0, 0), range(1, 1), range(2, 2)]),
            Ok(())
        );
        let top = ClosedRange::new(i64::MAX - 1, i64::MAX);
        assert_eq!(
            validate_split_range(
                &top,
                &[
                    ClosedRange::new(i64::MAX - 1, i64::MAX - 1),
                    ClosedRange::new(i64::MAX, i64::MAX)
                ]
            ),
            Ok(())
        );
        assert_eq!(
            validate_split_range(
                &ClosedRange::new(u64::MAX, u64::MAX),
                &[ClosedRange::new(u64::MAX, u64::MAX)]
            ),
            Ok(())
        );
    }

    #[test]
    fn single_key_range_accepts_only_itself() {
        let free = range(7, 7);
        assert_eq!(validate_split_range(&free, &[range(7, 7)]), Ok(()));
        assert_eq!(
            validate_split_range(&free, &[range(7, 7), range(7, 7)]),
            Err(SplitError::Overlap {
                index: 1,
                previous_end: 7,
                start: 7
            })
        );
        assert_eq!(
            validate_split_range(&free, &[range(7, 8)]),
            Err(SplitError::OutOfRange {
                index: 0,
                part: range(7, 8)
            })
        );
    }

    #[test]
    fn invalid_splits_are_rejected_with_the_exact_reason() {
        let free = range(0, 9);
        assert_eq!(
            validate_split_range(&free, &[]),
            Err(SplitError::EmptySplit)
        );
        assert_eq!(
            validate_split_range(&range(9, 0), &[range(9, 0)]),
            Err(SplitError::InvalidFreeRange(IntervalError::ReversedRange {
                from: 9,
                to: 0
            }))
        );
        assert_eq!(
            validate_split_range(&free, &[range(0, 4), range(9, 5)]),
            Err(SplitError::ReversedPart {
                index: 1,
                part: range(9, 5)
            })
        );
        assert_eq!(
            validate_split_range(&free, &[range(0, 4), range(4, 9)]),
            Err(SplitError::Overlap {
                index: 1,
                previous_end: 4,
                start: 4
            })
        );
        assert_eq!(
            validate_split_range(&free, &[range(0, 4), range(6, 9)]),
            Err(SplitError::Gap {
                index: 1,
                previous_end: 4,
                start: 6
            })
        );
        assert_eq!(
            validate_split_range(&free, &[range(5, 9), range(0, 4)]),
            Err(SplitError::FirstPartStart {
                expected: 0,
                found: 5
            })
        );
        assert_eq!(
            validate_split_range(&free, &[range(0, 4), range(5, 7), range(2, 9)]),
            Err(SplitError::Unordered { index: 2 })
        );
        assert_eq!(
            validate_split_range(&free, &[range(1, 9)]),
            Err(SplitError::FirstPartStart {
                expected: 0,
                found: 1
            })
        );
        assert_eq!(
            validate_split_range(&free, &[range(0, 8)]),
            Err(SplitError::LastPartEnd {
                expected: 9,
                found: 8
            })
        );
        assert_eq!(
            validate_split_range(&free, &[range(0, 4), range(5, 10)]),
            Err(SplitError::OutOfRange {
                index: 1,
                part: range(5, 10)
            })
        );
        assert_eq!(
            validate_split_range(&free, &[range(-1, 4), range(5, 9)]),
            Err(SplitError::OutOfRange {
                index: 0,
                part: range(-1, 4)
            })
        );
    }

    #[test]
    fn non_discrete_split_is_rejected_when_adjacency_is_unprovable() {
        let free = ClosedRange::new(text("a"), text("z"));
        assert_eq!(
            validate_split_range(&free, std::slice::from_ref(&free)),
            Ok(())
        );
        assert_eq!(
            validate_split_range(
                &free,
                &[
                    ClosedRange::new(text("a"), text("m")),
                    ClosedRange::new(text("n"), text("z"))
                ]
            ),
            Err(SplitError::UnprovableAdjacency {
                index: 1,
                previous_end: text("m"),
                start: text("n")
            })
        );
    }

    #[test]
    fn an_interval_knows_what_ends_right_before_it() {
        let part = closed(250, 299);
        assert!(part.starts_right_after(&Bound::Included(249)));
        assert!(part.starts_right_after(&Bound::Excluded(250)));
        assert!(
            part.starts_after(&Bound::Included(249)) && part.starts_after(&Bound::Included(100))
        );
        for apart in [
            Bound::Included(248),
            Bound::Included(250),
            Bound::Excluded(249),
        ] {
            assert!(!part.starts_right_after(&apart), "{apart:?}");
        }
        assert!(
            !part.starts_after(&Bound::Included(250)) && part.starts_after(&Bound::Excluded(250))
        );

        // Without provable neighbours only a shared bound proves adjacency.
        let open_start = Interval::open_closed(text("b"), text("c")).unwrap();
        assert!(open_start.starts_right_after(&Bound::Included(text("b"))));
        assert!(!open_start.starts_right_after(&Bound::Excluded(text("b"))));
        assert!(!open_start.starts_right_after(&Bound::Included(text("a"))));
        let closed_start = Interval::closed(text("b"), text("c")).unwrap();
        assert!(closed_start.starts_right_after(&Bound::Excluded(text("b"))));
        assert!(!closed_start.starts_right_after(&Bound::Included(text("a"))));
        assert!(closed_start.starts_after(&Bound::Included(text("a"))));

        assert_eq!(
            Bound::Excluded(5).cmp_as_end(&Bound::Included(5)),
            Ordering::Less
        );
    }

    #[test]
    fn widening_downwards_keeps_the_end_and_never_shrinks() {
        assert_eq!(closed(40, 50).extended_down_to(20), closed(20, 50));
        assert_eq!(closed(40, 50).extended_down_to(40), closed(40, 50));
        assert_eq!(closed(40, 50).extended_down_to(45), closed(40, 50));
        let open_start = Interval::open_closed(text("b"), text("c")).unwrap();
        assert_eq!(open_start.extended_down_to(text("bz")), open_start);
        assert_eq!(
            open_start.extended_down_to(text("b")),
            Interval::closed(text("b"), text("c")).unwrap()
        );
        assert_eq!(
            open_start.extended_down_to(text("a")),
            Interval::closed(text("a"), text("c")).unwrap()
        );
    }

    #[test]
    fn only_discrete_keys_have_a_distance() {
        assert_eq!(10i64.key_before(3), Some(7));
        assert_eq!(1u64.key_before(5), Some(0));
        assert_eq!(i64::MIN.key_before(u64::MAX), Some(i64::MIN));
        assert_eq!(5u128.key_before(u64::MAX), Some(0));
        assert_eq!(text("b").key_before(1), None);
    }

    /// Reproducible numbers for the comparisons below (xorshift64*).
    struct Numbers(u64);

    impl Numbers {
        fn below(&mut self, limit: usize) -> usize {
            self.0 ^= self.0 >> 12;
            self.0 ^= self.0 << 25;
            self.0 ^= self.0 >> 27;
            let mixed = self.0.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 32;
            usize::try_from(mixed).unwrap() % limit
        }
    }

    /// The set as it grows when the intervals arrive one by one.
    fn inserted_one_by_one<K: StreamKey>(intervals: &[Interval<K>]) -> CoverageSet<K> {
        let mut set = CoverageSet::new();
        for interval in intervals {
            set.insert_covered(interval.clone());
        }
        set
    }

    /// `uncovered_within` as a walk over every covered interval.
    fn gaps_by_walking<K: StreamKey>(
        set: &CoverageSet<K>,
        target: &Interval<K>,
    ) -> Vec<Interval<K>> {
        let mut gaps = Vec::new();
        let mut cursor = target.lower.clone();
        for covered in &set.intervals {
            if !bounds_overlap(&cursor, &covered.upper) {
                continue;
            }
            if !bounds_overlap(&covered.lower, &target.upper) {
                break;
            }
            if cmp_lower(&cursor, &covered.lower) == Ordering::Less {
                gaps.extend(Interval::from_bounds(cursor, covered.lower.flipped()));
            }
            cursor = covered.upper.flipped();
        }
        gaps.extend(Interval::from_bounds(cursor, target.upper.clone()));
        gaps
    }

    /// Every interval between two of the keys, with every kind of bounds.
    fn all_between<K: StreamKey>(keys: &[K]) -> Vec<Interval<K>> {
        let kinds = [Bound::Included as fn(K) -> Bound<K>, Bound::Excluded];
        let mut intervals = Vec::new();
        for start in keys {
            for end in keys {
                for lower in kinds {
                    for upper in kinds {
                        intervals.extend(Interval::new(lower(start.clone()), upper(end.clone())));
                    }
                }
            }
        }
        intervals
    }

    fn assert_same_lookups<K: StreamKey + fmt::Debug>(
        set: &CoverageSet<K>,
        targets: &[Interval<K>],
    ) {
        for target in targets {
            let gaps = gaps_by_walking(set, target);
            assert_eq!(set.covers(target), gaps.is_empty(), "{target} in {set:?}");
            assert_eq!(set.uncovered_within(target), gaps, "{target} in {set:?}");
            let intersects = set
                .intervals
                .iter()
                .any(|covered| covered.intersects(target));
            assert_eq!(set.intersects(target), intersects, "{target} in {set:?}");
        }
    }

    /// Compares random sets of up to twelve intervals, in several orders.
    fn assert_same_algebra<K: StreamKey + fmt::Debug>(keys: &[K], seed: u64) {
        let candidates = all_between(keys);
        let mut numbers = Numbers(seed);
        assert_same_lookups(&CoverageSet::new(), &candidates);
        for round in 0..400 {
            let mut chosen: Vec<Interval<K>> = (0..=round % 12)
                .map(|_| {
                    // Half of them short, so that many sets stay in pieces.
                    let first = numbers.below(candidates.len());
                    let second = numbers.below(candidates.len());
                    let (first, second) = (&candidates[first], &candidates[second]);
                    let is_shorter = second.lower.key() == second.upper.key();
                    if is_shorter { second } else { first }.clone()
                })
                .collect();
            let expected = inserted_one_by_one(&chosen);
            for _ in 0..2 {
                let collected: CoverageSet<K> = chosen.iter().cloned().collect();
                assert_eq!(collected, expected, "{chosen:?}");
                chosen.reverse();
            }
            chosen.sort_by(Interval::cmp_start);
            let collected: CoverageSet<K> = chosen.iter().cloned().collect();
            assert_eq!(collected, expected, "{chosen:?}");
            assert_same_lookups(&collected, &candidates);
        }
    }

    #[test]
    fn collecting_and_searching_equal_insertion_and_walking_for_integers() {
        let edge = [i64::MIN, i64::MIN + 1, i64::MIN + 2];
        let top = [i64::MAX - 2, i64::MAX - 1, i64::MAX];
        let keys: Vec<i64> = edge.into_iter().chain(-1..=8).chain(top).collect();
        assert_same_algebra(&keys, 1);
        assert_same_algebra(&[0, 1, 2, 3, 5, 8, u64::MAX - 1, u64::MAX], 2);
        assert_same_algebra(&[i128::MIN, -1, 0, 1, 3, i128::MAX], 3);
    }

    #[test]
    fn collecting_and_searching_equal_insertion_and_walking_for_text() {
        let keys = ["", "a", "a\0", "ab", "b", "ba", "c", "d", "e"].map(text);
        assert_same_algebra(&keys, 4);
    }

    #[test]
    fn collecting_and_searching_equal_insertion_and_walking_for_many_intervals() {
        let mut numbers = Numbers(5);
        for spread in [3_000, 10_000, 100_000] {
            let intervals: Vec<Interval<i64>> = (0..1_500)
                .map(|_| {
                    let start = i64::try_from(numbers.below(spread)).unwrap();
                    closed(start, start + i64::try_from(numbers.below(9)).unwrap())
                })
                .collect();
            let set: CoverageSet<i64> = intervals.iter().cloned().collect();
            assert_eq!(set, inserted_one_by_one(&intervals));
            assert!(set.intervals().len() > 1);
            let targets: Vec<Interval<i64>> = (0..500)
                .map(|_| {
                    let start = i64::try_from(numbers.below(spread)).unwrap() - 20;
                    closed(start, start + i64::try_from(numbers.below(200)).unwrap())
                })
                .collect();
            assert_same_lookups(&set, &targets);
        }
    }

    /// The shortest of several times, so that other work on the machine counts
    /// as little as possible.
    fn shortest<T>(mut work: impl FnMut() -> T) -> Duration {
        let times = (0..10).map(|_| {
            let began = Instant::now();
            black_box(work());
            began.elapsed()
        });
        times.min().unwrap()
    }

    #[test]
    fn many_intervals_are_collected_and_searched_quickly() {
        const COUNT: i64 = 65_000;
        let mut numbers = Numbers(6);
        // Every tenth key starts one; the overlapping ones reach into the next.
        for (name, length, expected) in [("disjoint", 5, 65_000), ("overlapping", 12, 1)] {
            let mut intervals: Vec<Interval<i64>> = (0..COUNT)
                .map(|index| closed(index * 10, index * 10 + length - 1))
                .collect();
            for last in (1..intervals.len()).rev() {
                intervals.swap(last, numbers.below(last + 1));
            }
            let set: CoverageSet<i64> = intervals.iter().cloned().collect();
            assert_eq!(set.intervals().len(), expected);
            let collecting = shortest(|| intervals.iter().cloned().collect::<CoverageSet<i64>>());
            let searching = shortest(|| {
                (0..10_000)
                    .map(|index| {
                        let start = index * 65 + 3;
                        set.find_gaps(&range(start, start + 20)).unwrap().len()
                    })
                    .sum::<usize>()
            });
            println!("{name}: {collecting:?} to collect, {searching:?} for 10000 searches");
            // One by one, collecting takes many seconds in either profile.
            let limit = Duration::from_millis(if cfg!(debug_assertions) { 1_000 } else { 50 });
            assert!(collecting < limit, "{collecting:?}");
            assert!(searching < limit, "{searching:?}");
        }
    }

    #[test]
    fn interval_relations() {
        assert!(closed(0, 9).contains_interval(&closed(3, 9)));
        assert!(!closed(0, 9).contains_interval(&closed(3, 10)));
        assert!(closed(0, 9).intersects(&closed(9, 20)));
        assert!(!closed(0, 9).intersects(&closed(10, 20)));
        let half_open = Interval::closed_open(text("a"), text("b")).unwrap();
        assert!(!half_open.intersects(&Interval::point(text("b"))));
        assert!(half_open.contains_interval(&Interval::open(text("a"), text("b")).unwrap()));
    }
}
