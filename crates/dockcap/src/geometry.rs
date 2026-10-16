//! Rectangles and dirty regions in the coordinate space reported by the capture API.
//! No scaling is applied here: callers decide how `Rect` values map to pixels.

/// An axis-aligned rectangle. `width` and `height` are non-negative for valid values.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl Rect {
    pub const fn new(x: f64, y: f64, width: f64, height: f64) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    pub fn right(&self) -> f64 {
        self.x + self.width
    }

    pub fn bottom(&self) -> f64 {
        self.y + self.height
    }

    pub fn area(&self) -> f64 {
        self.width * self.height
    }

    /// Empty, inverted, or non-finite rectangles are not usable as damage.
    pub fn is_valid(&self) -> bool {
        [self.x, self.y, self.width, self.height]
            .iter()
            .all(|v| v.is_finite())
            && self.width > 0.0
            && self.height > 0.0
    }

    /// The overlap of two rectangles, or `None` when they only touch or are apart.
    pub fn intersection(&self, other: &Rect) -> Option<Rect> {
        let x = self.x.max(other.x);
        let y = self.y.max(other.y);
        let right = self.right().min(other.right());
        let bottom = self.bottom().min(other.bottom());
        let r = Rect::new(x, y, right - x, bottom - y);
        r.is_valid().then_some(r)
    }

    pub fn union(&self, other: &Rect) -> Rect {
        let x = self.x.min(other.x);
        let y = self.y.min(other.y);
        Rect::new(
            x,
            y,
            self.right().max(other.right()) - x,
            self.bottom().max(other.bottom()) - y,
        )
    }
}

/// The set of changed rectangles for one frame, clamped to the frame and bounded in count.
///
/// An empty region means "no damage was reported", which is different from a full-frame
/// update. Callers that need the distinction should check [`DirtyRegion::is_empty`].
#[derive(Debug, Clone, PartialEq, Default)]
pub struct DirtyRegion {
    rects: Vec<Rect>,
}

impl DirtyRegion {
    /// Clamps every rectangle to `bounds`, drops invalid or empty ones, merges rectangles
    /// that overlap, then merges the cheapest pairs until at most `max_rects` remain.
    ///
    /// `max_rects == 0` is treated as 1: a bounded region always keeps its damage.
    pub fn from_rects(
        rects: impl IntoIterator<Item = Rect>,
        bounds: Rect,
        max_rects: usize,
    ) -> Self {
        let max_rects = max_rects.max(1);
        let mut out: Vec<Rect> = rects
            .into_iter()
            .filter(Rect::is_valid)
            .filter_map(|r| r.intersection(&bounds))
            .collect();
        merge_overlapping(&mut out);
        while out.len() > max_rects {
            merge_cheapest_pair(&mut out);
        }
        Self { rects: out }
    }

    pub fn full(bounds: Rect) -> Self {
        Self {
            rects: if bounds.is_valid() {
                vec![bounds]
            } else {
                Vec::new()
            },
        }
    }

    pub fn rects(&self) -> &[Rect] {
        &self.rects
    }

    pub fn is_empty(&self) -> bool {
        self.rects.is_empty()
    }

    pub fn bounding(&self) -> Option<Rect> {
        self.rects.iter().copied().reduce(|a, b| a.union(&b))
    }

    /// Fraction of `bounds` covered by the region, in `0.0..=1.0`.
    /// Rectangles are disjoint after construction, so their areas can be summed.
    pub fn coverage(&self, bounds: &Rect) -> f64 {
        let total = bounds.area();
        if !bounds.is_valid() || total <= 0.0 {
            return 0.0;
        }
        let covered: f64 = self.rects.iter().map(Rect::area).sum();
        (covered / total).clamp(0.0, 1.0)
    }
}

fn merge_overlapping(rects: &mut Vec<Rect>) {
    loop {
        let mut merged = false;
        'scan: for i in 0..rects.len() {
            for j in (i + 1)..rects.len() {
                if rects[i].intersection(&rects[j]).is_some() {
                    let u = rects[i].union(&rects[j]);
                    rects.swap_remove(j);
                    rects[i] = u;
                    merged = true;
                    break 'scan;
                }
            }
        }
        if !merged {
            break;
        }
    }
}

fn merge_cheapest_pair(rects: &mut Vec<Rect>) {
    let mut best: Option<(usize, usize, f64)> = None;
    for i in 0..rects.len() {
        for j in (i + 1)..rects.len() {
            let cost = rects[i].union(&rects[j]).area() - rects[i].area() - rects[j].area();
            if best.is_none_or(|(_, _, c)| cost < c) {
                best = Some((i, j, cost));
            }
        }
    }
    if let Some((i, j, _)) = best {
        let u = rects[i].union(&rects[j]);
        rects.swap_remove(j);
        rects[i] = u;
        // The union of two disjoint rectangles may now overlap a third.
        merge_overlapping(rects);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SCREEN: Rect = Rect::new(0.0, 0.0, 100.0, 100.0);

    #[test]
    fn touching_rects_do_not_intersect() {
        let a = Rect::new(0.0, 0.0, 10.0, 10.0);
        let b = Rect::new(10.0, 0.0, 10.0, 10.0);
        assert_eq!(a.intersection(&b), None);
    }

    #[test]
    fn clamps_to_bounds_and_drops_outside() {
        let r = DirtyRegion::from_rects(
            [
                Rect::new(90.0, 90.0, 50.0, 50.0),
                Rect::new(200.0, 200.0, 5.0, 5.0),
            ],
            SCREEN,
            8,
        );
        assert_eq!(r.rects(), &[Rect::new(90.0, 90.0, 10.0, 10.0)]);
    }

    #[test]
    fn rejects_non_finite_and_empty() {
        let r = DirtyRegion::from_rects(
            [
                Rect::new(f64::NAN, 0.0, 5.0, 5.0),
                Rect::new(0.0, 0.0, 0.0, 5.0),
                Rect::new(0.0, 0.0, -3.0, 5.0),
                Rect::new(0.0, 0.0, f64::INFINITY, 5.0),
            ],
            SCREEN,
            8,
        );
        assert!(r.is_empty());
    }

    #[test]
    fn overlapping_rects_merge_transitively() {
        let r = DirtyRegion::from_rects(
            [
                Rect::new(0.0, 0.0, 10.0, 10.0),
                Rect::new(8.0, 0.0, 10.0, 10.0),
                Rect::new(16.0, 0.0, 10.0, 10.0),
            ],
            SCREEN,
            8,
        );
        assert_eq!(r.rects(), &[Rect::new(0.0, 0.0, 26.0, 10.0)]);
    }

    #[test]
    fn caps_rect_count_and_keeps_all_damage() {
        let input: Vec<Rect> = (0..20)
            .map(|i| Rect::new(f64::from(i) * 5.0, 0.0, 2.0, 2.0))
            .collect();
        let r = DirtyRegion::from_rects(input.clone(), SCREEN, 4);
        assert!(r.rects().len() <= 4);
        for original in &input {
            assert!(
                r.rects()
                    .iter()
                    .any(|m| m.intersection(original) == Some(*original)),
                "damage {original:?} lost after merging into {:?}",
                r.rects()
            );
        }
    }

    #[test]
    fn zero_cap_still_keeps_damage() {
        let r = DirtyRegion::from_rects(
            [
                Rect::new(0.0, 0.0, 1.0, 1.0),
                Rect::new(50.0, 50.0, 1.0, 1.0),
            ],
            SCREEN,
            0,
        );
        assert_eq!(r.rects().len(), 1);
        assert_eq!(r.bounding(), Some(Rect::new(0.0, 0.0, 51.0, 51.0)));
    }

    #[test]
    fn coverage_of_full_and_empty() {
        assert_eq!(DirtyRegion::full(SCREEN).coverage(&SCREEN), 1.0);
        assert_eq!(DirtyRegion::default().coverage(&SCREEN), 0.0);
        let half = DirtyRegion::from_rects([Rect::new(0.0, 0.0, 100.0, 50.0)], SCREEN, 8);
        assert!((half.coverage(&SCREEN) - 0.5).abs() < 1e-12);
    }
}
