//! Sets of half-open time spans `[start, end)` in session-clock units.

/// A sorted set of disjoint, non-empty spans.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Spans(Vec<(i64, i64)>);

impl Spans {
    pub fn new() -> Self {
        Self::default()
    }

    /// Any spans, in any order, overlapping or not.
    pub fn from_iter_unsorted(spans: impl IntoIterator<Item = (i64, i64)>) -> Self {
        let mut v: Vec<(i64, i64)> = spans.into_iter().filter(|(a, b)| b > a).collect();
        v.sort_unstable();
        let mut out: Vec<(i64, i64)> = Vec::with_capacity(v.len());
        for (a, b) in v {
            match out.last_mut() {
                Some(last) if a <= last.1 => last.1 = last.1.max(b),
                _ => out.push((a, b)),
            }
        }
        Self(out)
    }

    pub fn one(start: i64, end: i64) -> Self {
        Self::from_iter_unsorted([(start, end)])
    }

    pub fn as_slice(&self) -> &[(i64, i64)] {
        &self.0
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// The summed length.
    pub fn total(&self) -> i64 {
        self.0.iter().map(|(a, b)| b - a).sum()
    }

    pub fn union(&self, other: &Spans) -> Spans {
        Self::from_iter_unsorted(self.0.iter().chain(other.0.iter()).copied())
    }

    pub fn intersect(&self, other: &Spans) -> Spans {
        let (mut i, mut j) = (0, 0);
        let mut out = Vec::new();
        while i < self.0.len() && j < other.0.len() {
            let (a, b) = self.0[i];
            let (c, d) = other.0[j];
            let (lo, hi) = (a.max(c), b.min(d));
            if hi > lo {
                out.push((lo, hi));
            }
            if b <= d {
                i += 1;
            } else {
                j += 1;
            }
        }
        Spans(out)
    }

    /// What of `self` is not in `other`.
    pub fn minus(&self, other: &Spans) -> Spans {
        let mut out = Vec::new();
        let mut j = 0;
        for &(a, b) in &self.0 {
            let mut at = a;
            while j < other.0.len() && other.0[j].1 <= at {
                j += 1;
            }
            let mut k = j;
            while k < other.0.len() && other.0[k].0 < b {
                let (c, d) = other.0[k];
                if c > at {
                    out.push((at, c));
                }
                at = at.max(d);
                if at >= b {
                    break;
                }
                k += 1;
            }
            if at < b {
                out.push((at, b));
            }
        }
        Spans(out)
    }

    /// At most `max` spans for display: the longest ones, in time order.
    /// The second value says whether any were left out.
    pub fn longest(&self, max: usize) -> (Vec<[i64; 2]>, bool) {
        if self.0.len() <= max {
            return (self.0.iter().map(|&(a, b)| [a, b]).collect(), false);
        }
        let mut v = self.0.clone();
        v.sort_unstable_by_key(|(a, b)| std::cmp::Reverse(b - a));
        v.truncate(max);
        v.sort_unstable();
        (v.into_iter().map(|(a, b)| [a, b]).collect(), true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &[(i64, i64)]) -> Spans {
        Spans::from_iter_unsorted(v.iter().copied())
    }

    #[test]
    fn building_merges_and_drops_empty_spans() {
        let a = s(&[(5, 7), (0, 2), (2, 3), (6, 9), (4, 4)]);
        assert_eq!(a.as_slice(), &[(0, 3), (5, 9)]);
        assert_eq!(a.total(), 7);
    }

    #[test]
    fn set_operations() {
        let a = s(&[(0, 10), (20, 30)]);
        let b = s(&[(5, 22), (25, 26), (40, 50)]);
        assert_eq!(a.intersect(&b).as_slice(), &[(5, 10), (20, 22), (25, 26)]);
        assert_eq!(a.minus(&b).as_slice(), &[(0, 5), (22, 25), (26, 30)]);
        assert_eq!(b.minus(&a).as_slice(), &[(10, 20), (40, 50)]);
        assert_eq!(a.union(&b).as_slice(), &[(0, 30), (40, 50)]);
        assert_eq!(a.minus(&Spans::new()), a);
        assert!(a.minus(&a).is_empty());
        // The parts always add up.
        assert_eq!(a.intersect(&b).total() + a.minus(&b).total(), a.total());
    }

    #[test]
    fn the_longest_spans_are_kept_in_time_order() {
        let a = s(&[(0, 1), (10, 15), (20, 22), (30, 40)]);
        assert_eq!(a.longest(2), (vec![[10, 15], [30, 40]], true));
        assert!(!a.longest(9).1);
    }
}
