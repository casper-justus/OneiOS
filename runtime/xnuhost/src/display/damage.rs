// SPDX-License-Identifier: MIT
//! Damage for the DRM copy path: what of the panel's next buffer is older than the frame.
//!
//! The guest's blob flush names a rectangle, but SurfaceFlinger flushes the whole scanout for a moving clock, so the
//! rectangle is only a hint. The copy thread hashes the guest's frame in tiles from one copy to the next and copies
//! what actually changed (`DamageTrack` in display.rs); the KMS buffer chain keeps, per buffer, the union of the
//! damage since that buffer was last written (`DamageSet`, here), because with four rotating buffers a frame must
//! also copy what its buffer missed while the others were on the panel.
//!
//! This module is pure (no syscalls, no guest memory) so its tests run anywhere: `rustc --test damage.rs`.

/// A rectangle (x, y, w, h); w or h 0: none.
pub(crate) type Rect = (u32, u32, u32, u32);

/// Bound per-buffer bookkeeping and copy dispatches. On overflow, combine only the least expensive pair.
pub(crate) const MAX_DAMAGE_RECTS: usize = 8;

pub(crate) fn rect_empty(r: Rect) -> bool {
    r.2 == 0 || r.3 == 0
}

/// The smallest rectangle holding both.
pub(crate) fn rect_union(a: Rect, b: Rect) -> Rect {
    if rect_empty(a) {
        return b;
    }
    if rect_empty(b) {
        return a;
    }
    let (x, y) = (a.0.min(b.0), a.1.min(b.1));
    let (x2, y2) = (right(a).max(right(b)), bottom(a).max(bottom(b)));
    (x, y, x2 - x, y2 - y)
}

fn right(r: Rect) -> u32 {
    r.0.saturating_add(r.2)
}

fn bottom(r: Rect) -> u32 {
    r.1.saturating_add(r.3)
}

fn contains(a: Rect, b: Rect) -> bool {
    a.0 <= b.0 && a.1 <= b.1 && right(a) >= right(b) && bottom(a) >= bottom(b)
}

// A corner touch or an L shape can cover a lot of previously clean pixels.
fn joins_exactly(a: Rect, b: Rect) -> bool {
    contains(a, b)
        || contains(b, a)
        || (a.0 == b.0 && a.2 == b.2 && a.1 <= bottom(b) && b.1 <= bottom(a))
        || (a.1 == b.1 && a.3 == b.3 && a.0 <= right(b) && b.0 <= right(a))
}

fn rect_area(r: Rect) -> u64 {
    u64::from(r.2) * u64::from(r.3)
}

fn added_area(a: Rect, b: Rect) -> u64 {
    let overlap = u64::from(right(a).min(right(b)).saturating_sub(a.0.max(b.0)))
        * u64::from(bottom(a).min(bottom(b)).saturating_sub(a.1.max(b.1)));
    rect_area(rect_union(a, b)).saturating_sub(rect_area(a).saturating_add(rect_area(b) - overlap))
}

/// The capped set of rectangles that must be copied into one buffer.
#[derive(Clone, Copy, Debug)]
pub(crate) struct DamageSet {
    rects: [Rect; MAX_DAMAGE_RECTS],
    n: usize,
}

impl DamageSet {
    pub(crate) const EMPTY: DamageSet = DamageSet { rects: [(0, 0, 0, 0); MAX_DAMAGE_RECTS], n: 0 };

    /// The whole frame, as a rectangle.
    pub(crate) fn full(w: u32, h: u32) -> DamageSet {
        DamageSet::from_rect((0, 0, w, h))
    }

    pub(crate) fn from_rect(r: Rect) -> DamageSet {
        let mut d = DamageSet::EMPTY;
        d.add(r);
        d
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.n == 0
    }

    pub(crate) fn rects(&self) -> &[Rect] {
        &self.rects[..self.n]
    }

    /// The smallest rectangle holding all of it; (0, 0, 0, 0) when empty.
    pub(crate) fn bbox(&self) -> Rect {
        let mut b = (0, 0, 0, 0);
        for &r in self.rects() {
            b = rect_union(b, r);
        }
        b
    }

    /// Join neighbours without adding clean pixels. Only when full, choose the least-inflating pair
    /// from the eight saved rectangles and the incoming one.
    pub(crate) fn add(&mut self, mut r: Rect) {
        if rect_empty(r) {
            return;
        }
        while let Some(i) = self.rects().iter().position(|&existing| joins_exactly(existing, r)) {
            // Avoid moving or growing an already-dirty full frame.
            if contains(self.rects[i], r) {
                return;
            }
            r = rect_union(self.rects[i], r);
            self.remove(i);
        }
        if self.n < MAX_DAMAGE_RECTS {
            self.rects[self.n] = r;
            self.n += 1;
            return;
        }
        // This is at most 36 pair scores, and only runs on cap overflow.
        let mut best = (u64::MAX, 0, self.n);
        for (i, &a) in self.rects().iter().enumerate() {
            best = best.min((added_area(a, r), i, self.n));
            for (j, &b) in self.rects().iter().enumerate().skip(i + 1) {
                best = best.min((added_area(a, b), i, j));
            }
        }
        let (_, i, j) = best;
        if j == self.n {
            let merged = rect_union(self.rects[i], r);
            self.remove(i);
            self.add(merged); // there is room for the one merged rectangle
        } else {
            let merged = rect_union(self.rects[i], self.rects[j]);
            self.remove(j);
            self.remove(i);
            self.add(merged);
            self.add(r); // there is room for both rectangles
        }
    }

    pub(crate) fn add_all(&mut self, rects: &[Rect]) {
        for &r in rects {
            self.add(r);
        }
    }

    fn remove(&mut self, i: usize) {
        debug_assert!(i < self.n);
        self.rects[i..self.n].rotate_left(1);
        self.n -= 1;
        self.rects[self.n] = (0, 0, 0, 0);
    }
}

impl Default for DamageSet {
    fn default() -> Self {
        DamageSet::EMPTY
    }
}

/// The tests compare a taken set with the rectangle it is expected to cover (one rectangle in every existing case).
impl PartialEq<Rect> for DamageSet {
    fn eq(&self, other: &Rect) -> bool {
        self.bbox() == *other
    }
}

/// The tiles of `tiles_x` x `tiles_y` that differ between two frames' hashes, as rectangles of `tile` pixels
/// clipped to the frame. Emit horizontal runs instead of inserting every tile separately. Also returns the area of
/// changed tiles before merging, so the caller can distinguish broad motion from sparse, scattered damage.
pub(crate) fn changed_tiles(
    old: &[u64],
    new: &[u64],
    tiles_x: u32,
    tiles_y: u32,
    tile: u32,
    w: u32,
    h: u32,
) -> (DamageSet, u64) {
    let mut d = DamageSet::EMPTY;
    let mut changed_area = 0;
    for ty in 0..tiles_y {
        let y = ty.saturating_mul(tile);
        let th = tile.min(h.saturating_sub(y));
        let mut run = None;
        let mut add_run = |start: u32, end: u32| {
            let x = start.saturating_mul(tile).min(w);
            let tw = end.saturating_mul(tile).min(w) - x;
            changed_area += u64::from(tw) * u64::from(th);
            d.add((x, y, tw, th));
        };
        for tx in 0..tiles_x {
            let i = (ty as usize) * (tiles_x as usize) + tx as usize;
            if old.get(i).zip(new.get(i)).is_some_and(|(a, b)| a != b) {
                run.get_or_insert(tx);
            } else if let Some(start) = run.take() {
                add_run(start, tx);
            }
        }
        if let Some(start) = run {
            add_run(start, tiles_x);
        }
    }
    (d, changed_area)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn union_and_empty() {
        assert_eq!(rect_union((0, 0, 0, 0), (1, 2, 3, 4)), (1, 2, 3, 4));
        assert_eq!(rect_union((0, 10, 5, 5), (2, 0, 5, 5)), (0, 0, 7, 15));
        assert!(rect_empty((5, 5, 0, 9)));
    }

    #[test]
    fn adjacent_rects_merge_into_one() {
        let mut d = DamageSet::EMPTY;
        d.add((0, 0, 64, 64));
        d.add((64, 0, 64, 64));
        d.add((128, 0, 32, 64));
        assert_eq!(d.rects(), &[(0, 0, 160, 64)]);
        // and a tile under that strip makes one taller rectangle
        d.add((0, 64, 160, 64));
        assert_eq!(d.rects(), &[(0, 0, 160, 128)]);
    }

    #[test]
    fn separate_regions_stay_separate_until_eight() {
        let mut d = DamageSet::EMPTY;
        for i in 0..MAX_DAMAGE_RECTS {
            d.add((i as u32 * 100, 0, 10, 10));
        }
        assert_eq!(d.rects().len(), MAX_DAMAGE_RECTS);
        d.add((900, 900, 10, 10));
        assert_eq!(d.rects().len(), MAX_DAMAGE_RECTS);
        assert!(d.rects().contains(&(900, 900, 10, 10)));
        assert!(d.rects().contains(&(0, 0, 110, 10)));
    }

    #[test]
    fn native_sparse_damage_debt_does_not_copy_the_screen() {
        const W: u32 = 1440;
        const H: u32 = 3120;
        const TILE: u32 = 64;
        let (tx, ty) = (W.div_ceil(TILE), H.div_ceil(TILE));
        let mut prior = vec![0; (tx * ty) as usize];
        let mut stale = DamageSet::EMPTY;
        let mut expected = Vec::new();
        // Four frames' changes accumulated in a rotating KMS buffer.
        // Opposite edge tiles used to make the ninth rectangle copy the
        // entire 17,971,200-byte panel after the per-buffer union.
        for row in [
            [(0, 0), (3, 6), (22, 48)],
            [(0, 48), (22, 0), (10, 20)],
            [(7, 9), (12, 13), (15, 35)],
            [(2, 30), (6, 38), (19, 28)],
        ] {
            let mut next = prior.clone();
            for (x, y) in row {
                next[(y * tx + x) as usize] = 1;
                let (x, y) = (x * TILE, y * TILE);
                expected.push((x, y, TILE.min(W - x), TILE.min(H - y)));
            }
            let (d, _) = changed_tiles(&prior, &next, tx, ty, TILE, W, H);
            stale.add_all(d.rects());
            prior = next;
        }
        assert!(stale.rects().len() <= MAX_DAMAGE_RECTS);
        for (x, y, w, h) in expected {
            for py in y..y + h {
                for px in x..x + w {
                    assert!(stale
                        .rects()
                        .iter()
                        .any(|&(sx, sy, sw, sh)| px >= sx && px < sx + sw && py >= sy && py < sy + sh));
                }
            }
        }
        let bytes: u64 = stale.rects().iter().map(|&(_, _, w, h)| u64::from(w) * u64::from(h) * 4).sum();
        assert!(bytes < 2 * 1024 * 1024, "native sparse damage copied {bytes} bytes");
        eprintln!("native sparse damage copied {bytes} bytes");
    }

    #[test]
    fn corner_and_l_shape_do_not_dirty_the_clean_quadrant() {
        let mut d = DamageSet::EMPTY;
        d.add((0, 0, 128, 64));
        d.add((0, 64, 64, 64));
        d.add((128, 64, 64, 64));
        assert_eq!(d.rects().iter().copied().map(rect_area).sum::<u64>(), 4 * 64 * 64);
        assert_eq!(d.rects().len(), 3);
    }

    #[test]
    fn dense_clipped_damage_is_one_exact_full_frame() {
        let (w, h, tile) = (1440u32, 3120u32, 64u32);
        let (tx, ty) = (w.div_ceil(tile), h.div_ceil(tile));
        let old = vec![0; (tx * ty) as usize];
        let new = vec![1; old.len()];
        let (mut d, changed) = changed_tiles(&old, &new, tx, ty, tile, w, h);
        assert_eq!(changed, u64::from(w) * u64::from(h));
        d.add((64, 64, 64, 64)); // already covered, no extra region or copy
        assert_eq!(d.rects(), &[(0, 0, w, h)]);
    }

    #[test]
    fn changed_tiles_marks_and_merges() {
        // 4 x 3 tiles of 64: a changed row of two tiles, and one far tile
        let (tx, ty) = (4, 3);
        let old = vec![7u64; (tx * ty) as usize];
        let mut new = old.clone();
        let row = |ty: usize| ty * tx as usize;
        new[row(1)] = 8; // (0, 64)
        new[row(1) + 1] = 8; // (64, 64)
        new[row(2) + 3] = 8; // (192, 128)
        let (d, area) = changed_tiles(&old, &new, tx, ty, 64, 256, 192);
        assert_eq!(area, 3 * 64 * 64);
        assert_eq!(d.rects(), &[(0, 64, 128, 64), (192, 128, 64, 64)]);
    }

    #[test]
    fn changed_tiles_clips_the_right_and_bottom_edge() {
        let (tx, ty) = (3, 2);
        let old = vec![1u64; 6];
        let mut new = old.clone();
        new[5] = 2; // last tile: 128..192 x 64..100 (the bottom row is 36 px, the rightmost tile is not clipped)
        let (d, area) = changed_tiles(&old, &new, tx, ty, 64, 200, 100);
        assert_eq!(area, 64 * 36);
        assert_eq!(d.bbox(), (128, 64, 64, 36));
    }

    #[test]
    fn no_change_is_empty() {
        let old = vec![3u64; 12];
        let (d, area) = changed_tiles(&old, &old, 4, 3, 64, 256, 192);
        assert!(d.is_empty());
        assert_eq!(area, 0);
    }
}
