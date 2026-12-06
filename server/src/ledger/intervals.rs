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

/// Spans closer together than this are merged first when a capped
/// [`Acc`] runs over; the distance doubles until the set fits.
const COARSEN_FROM: i64 = 10_000_000;

/// A span set built up piece by piece in bounded memory.
///
/// `exact` keeps every disjoint span (the caller knows how many there
/// can be). `merging` and `thinning` treat spans no further apart than a
/// tolerance as one and never hold more than `cap` of them. Past that,
/// a `merging` set grows: its tolerance doubles until it fits. That is
/// for sets of time that is rejected, where more is the careful side. A
/// `thinning` set shrinks: its shortest spans are dropped. That is for
/// sets of time that counts in the device's favour, such as activity.
/// Either way [`Acc::coarsened`] says that it happened.
#[derive(Debug, Clone)]
pub struct Acc {
    v: Vec<(i64, i64)>,
    /// `v[..sorted]` is sorted, disjoint and merged.
    sorted: usize,
    tol: i64,
    cap: Option<usize>,
    /// Over the cap: drop the shortest spans instead of merging more.
    thin: bool,
    coarsened: bool,
}

impl Acc {
    pub fn exact() -> Self {
        Self {
            v: Vec::new(),
            sorted: 0,
            tol: 0,
            cap: None,
            thin: false,
            coarsened: false,
        }
    }

    pub fn merging(tol: i64, cap: usize) -> Self {
        Self {
            tol: tol.max(0),
            cap: Some(cap.max(1)),
            ..Self::exact()
        }
    }

    pub fn thinning(tol: i64, cap: usize) -> Self {
        Self {
            thin: true,
            ..Self::merging(tol, cap)
        }
    }

    pub fn push(&mut self, a: i64, b: i64) {
        if b <= a {
            return;
        }
        // In order, which is the usual case: extend the last span.
        if self.sorted == self.v.len() {
            if let Some(last) = self.v.last_mut() {
                if a >= last.0 && a <= last.1.saturating_add(self.tol) {
                    last.1 = last.1.max(b);
                    return;
                }
                if a > last.1 {
                    self.v.push((a, b));
                    self.sorted = self.v.len();
                    self.fit();
                    return;
                }
            } else {
                self.v.push((a, b));
                self.sorted = 1;
                return;
            }
        }
        self.v.push((a, b));
        if self.v.len() - self.sorted > 4096.max(self.sorted) {
            self.compact();
        }
    }

    fn merge(&mut self) {
        self.v.sort_unstable();
        let mut out = 0usize;
        for i in 0..self.v.len() {
            let (a, b) = self.v[i];
            if out > 0 && a <= self.v[out - 1].1.saturating_add(self.tol) {
                self.v[out - 1].1 = self.v[out - 1].1.max(b);
            } else {
                self.v[out] = (a, b);
                out += 1;
            }
        }
        self.v.truncate(out);
        self.sorted = out;
    }

    fn fit(&mut self) {
        let Some(cap) = self.cap else { return };
        if self.v.len() <= cap {
            return;
        }
        self.coarsened = true;
        if self.thin {
            // Called with `v` merged. Keep the longer half of what the
            // cap allows, so that this is not done for every span.
            self.v
                .sort_unstable_by_key(|(a, b)| std::cmp::Reverse(b.saturating_sub(*a)));
            self.v.truncate((cap / 2).max(1));
            self.v.sort_unstable();
            self.sorted = self.v.len();
            return;
        }
        while self.v.len() > cap {
            self.tol = self.tol.saturating_mul(2).max(COARSEN_FROM);
            self.merge();
        }
    }

    fn compact(&mut self) {
        self.merge();
        self.fit();
    }

    /// Spans held right now, merged or not.
    pub fn held(&self) -> usize {
        self.v.len()
    }

    /// Whether spans were merged across gaps to stay under the cap.
    pub fn coarsened(&self) -> bool {
        self.coarsened
    }

    pub fn finish(mut self) -> Spans {
        self.compact();
        self.v.shrink_to_fit();
        Spans(self.v)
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

    /// A thinning set over its cap holds a subset of what it was given:
    /// never time that was not there.
    #[test]
    fn a_thinning_accumulator_drops_short_spans_and_adds_nothing() {
        let mut acc = Acc::thinning(0, 100);
        let mut all = Vec::new();
        for i in 0..10_000i64 {
            // Far apart, lengths 1 to 50.
            let span = (i * 1000, i * 1000 + 1 + i % 50);
            all.push(span);
            acc.push(span.0, span.1);
            assert!(acc.held() <= 101, "{}", acc.held());
        }
        assert!(acc.coarsened());
        let kept = acc.finish();
        let given = s(&all);
        assert!(kept.as_slice().len() <= 100);
        assert!(!kept.is_empty());
        assert!(kept.minus(&given).is_empty());
        assert!(kept.total() < given.total());
    }

    #[test]
    fn an_accumulator_gives_the_same_set_in_any_order() {
        let spans = [(50, 60), (0, 10), (5, 12), (30, 31), (12, 20), (58, 70)];
        let mut acc = Acc::exact();
        for (a, b) in spans {
            acc.push(a, b);
        }
        assert_eq!(acc.finish(), s(&spans));
        // A tolerance closes gaps up to its size and no wider ones.
        let mut acc = Acc::merging(10, 100);
        for (a, b) in [(0, 5), (15, 20), (31, 40)] {
            acc.push(a, b);
        }
        assert!(!acc.coarsened());
        assert_eq!(acc.finish().as_slice(), &[(0, 20), (31, 40)]);
    }

    #[test]
    fn a_capped_accumulator_never_holds_more_than_its_cap_allows() {
        let cap = 100;
        let mut acc = Acc::merging(0, cap);
        let mut most = 0;
        // A million spans a minute apart, pushed out of order.
        for i in 0..1_000_000i64 {
            let j = (i * 7919) % 1_000_000;
            acc.push(j * 600_000_000, j * 600_000_000 + 10);
            most = most.max(acc.held());
        }
        assert!(most <= 4096 + 2 * cap + 1, "{most}");
        assert!(acc.coarsened());
        let out = acc.finish();
        assert!(out.as_slice().len() <= cap);
        // Merging only ever adds time: everything pushed is still inside.
        assert_eq!(out.as_slice()[0].0, 0);
        assert_eq!(out.as_slice().last().unwrap().1, 999_999 * 600_000_000 + 10);
    }
}
