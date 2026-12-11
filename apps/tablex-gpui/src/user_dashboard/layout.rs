//! The grid of a user dashboard: 12 columns, rows of a fixed height, no window. A widget is a [`Rect`] in grid cells.
//!
//! Moving or resizing one widget pins it where the user put it; every other widget then falls upwards as far as it can
//! without overlapping a widget already placed (the pinned one first, the rest in reading order), so a drop onto another
//! widget pushes that one down and a gap left by a removed widget closes. Both are pure and run on at most
//! [`engine_connect::dashboard::MAX_WIDGETS`] rectangles.

use engine_connect::dashboard::GRID_COLUMNS;

pub const COLUMNS: u32 = GRID_COLUMNS;
pub const MIN_W: u32 = 2;
pub const MIN_H: u32 = 2;
pub const MAX_H: u32 = 24;

/// A widget's place: `x` and `w` in columns, `y` and `h` in rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

impl Rect {
    pub const fn new(x: u32, y: u32, w: u32, h: u32) -> Self {
        Self { x, y, w, h }
    }

    pub fn bottom(self) -> u32 {
        self.y + self.h
    }

    pub fn overlaps(self, other: Self) -> bool {
        self.x < other.x + other.w && other.x < self.x + self.w && self.y < other.y + other.h && other.y < self.y + self.h
    }
}

/// `rect` inside the grid: at least [`MIN_W`] x [`MIN_H`], at most the grid's width and [`MAX_H`] rows tall, not past the
/// right edge.
pub fn clamp(rect: Rect) -> Rect {
    let w = rect.w.clamp(MIN_W, COLUMNS);
    let h = rect.h.clamp(MIN_H, MAX_H);
    Rect { x: rect.x.min(COLUMNS - w), y: rect.y, w, h }
}

/// Makes `rects` fit the grid and not overlap. `pinned` (a widget the user is moving) stays exactly where it is; the others fall
/// upwards around it.
pub fn settle(rects: &mut [Rect], pinned: Option<usize>) {
    for rect in rects.iter_mut() {
        *rect = clamp(*rect);
    }
    let mut order: Vec<usize> = (0..rects.len()).filter(|index| Some(*index) != pinned).collect();
    order.sort_by_key(|&index| (rects[index].y, rects[index].x, index));
    let mut placed: Vec<Rect> = pinned.and_then(|index| rects.get(index).copied()).into_iter().collect();
    for index in order {
        let mut rect = Rect { y: 0, ..rects[index] };
        // The lowest row where nothing placed is in the way: a blocker is skipped by its whole height, and no row in between can
        // be free (the rect overlaps the blocker at every one of them).
        while let Some(blocker) = placed.iter().find(|placed| placed.overlaps(rect)) {
            rect.y = blocker.bottom();
        }
        rects[index] = rect;
        placed.push(rect);
    }
}

/// Moves widget `index` so its top left cell is `(x, y)` (inside the grid), and settles the others around it.
pub fn move_to(rects: &mut [Rect], index: usize, x: u32, y: u32) {
    let Some(rect) = rects.get_mut(index) else { return };
    *rect = Rect { x, y, ..*rect };
    settle(rects, Some(index));
}

/// Gives widget `index` the size `w` x `h` (its top left cell stays), and settles the others around it.
pub fn resize_to(rects: &mut [Rect], index: usize, w: u32, h: u32) {
    let Some(rect) = rects.get_mut(index) else { return };
    *rect = Rect { w, h, ..*rect };
    settle(rects, Some(index));
}

/// The top left cell of the first free place (row by row) for a new widget of `w` x `h`.
pub fn first_free(rects: &[Rect], w: u32, h: u32) -> (u32, u32) {
    let size = clamp(Rect::new(0, 0, w, h));
    let mut y = 0;
    loop {
        for x in 0..=COLUMNS - size.w {
            let candidate = Rect { x, y, ..size };
            if !rects.iter().any(|rect| rect.overlaps(candidate)) {
                return (x, y);
            }
        }
        y += 1;
    }
}

/// How many rows the grid is tall.
pub fn rows(rects: &[Rect]) -> u32 {
    rects.iter().map(|rect| rect.bottom()).max().unwrap_or(0)
}

/// The whole cells a pointer moved over `delta` pixels, where one cell and its gap are `pitch` pixels wide (rounded to the nearest).
pub fn cells_moved(delta: f32, pitch: f32) -> i32 {
    if pitch <= 0.0 {
        return 0;
    }
    (delta / pitch).round() as i32
}

/// `base` moved by `delta` cells, never below zero.
pub fn shifted(base: u32, delta: i32) -> u32 {
    (i64::from(base) + i64::from(delta)).clamp(0, i64::from(u32::MAX)) as u32
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(x: u32, y: u32, w: u32, h: u32) -> Rect {
        Rect::new(x, y, w, h)
    }

    fn no_overlaps(rects: &[Rect]) -> bool {
        rects.iter().enumerate().all(|(i, a)| rects.iter().skip(i + 1).all(|b| !a.overlaps(*b)))
    }

    #[test]
    fn a_rect_is_kept_inside_the_grid_and_above_the_minimum() {
        assert_eq!(clamp(r(10, 3, 6, 4)), r(6, 3, 6, 4));
        assert_eq!(clamp(r(0, 0, 0, 0)), r(0, 0, MIN_W, MIN_H));
        assert_eq!(clamp(r(5, 0, 40, 99)), r(0, 0, COLUMNS, MAX_H));
    }

    #[test]
    fn a_move_onto_another_widget_pushes_it_down_and_the_gap_closes() {
        let mut rects = [r(0, 0, 6, 4), r(6, 0, 6, 4), r(0, 4, 6, 4)];
        // The right widget is dropped on the left one: the left falls below it, and the third below that.
        move_to(&mut rects, 1, 0, 0);
        assert_eq!(rects[1], r(0, 0, 6, 4), "the moved widget stays where it was dropped");
        assert_eq!(rects[0], r(0, 4, 6, 4));
        assert_eq!(rects[2], r(0, 8, 6, 4));
        assert!(no_overlaps(&rects));
        // Dropped far below: the others close up, the moved one stays where it is put.
        let mut rects = [r(0, 0, 6, 4), r(6, 0, 6, 4), r(0, 4, 6, 4)];
        move_to(&mut rects, 0, 6, 10);
        assert_eq!(rects[0], r(6, 10, 6, 4));
        assert_eq!(rects[1], r(6, 0, 6, 4));
        assert_eq!(rects[2], r(0, 0, 6, 4));
    }

    #[test]
    fn a_move_past_the_right_edge_is_clamped() {
        let mut rects = [r(0, 0, 4, 2)];
        move_to(&mut rects, 0, 11, 0);
        assert_eq!(rects[0], r(8, 0, 4, 2));
    }

    #[test]
    fn a_resize_pushes_the_widgets_below_and_beside_it() {
        let mut rects = [r(0, 0, 6, 4), r(6, 0, 6, 4), r(0, 4, 12, 3)];
        resize_to(&mut rects, 0, 8, 6);
        assert_eq!(rects[0], r(0, 0, 8, 6));
        assert_eq!(rects[1], r(6, 6, 6, 4));
        assert_eq!(rects[2], r(0, 10, 12, 3));
        assert!(no_overlaps(&rects));
        // Never smaller than the minimum, never wider than the grid.
        resize_to(&mut rects, 0, 0, 0);
        assert_eq!((rects[0].w, rects[0].h), (MIN_W, MIN_H));
        resize_to(&mut rects, 0, 99, 3);
        assert_eq!(rects[0].w, COLUMNS);
        assert!(no_overlaps(&rects));
    }

    #[test]
    fn a_removed_widget_leaves_no_gap() {
        let mut rects = [r(0, 0, 6, 4), r(0, 4, 6, 4), r(0, 8, 6, 4)];
        let mut rest = vec![rects[0], rects[2]];
        settle(&mut rest, None);
        assert_eq!(rest, [r(0, 0, 6, 4), r(0, 4, 6, 4)]);
        settle(&mut rects, None);
        assert_eq!(rects, [r(0, 0, 6, 4), r(0, 4, 6, 4), r(0, 8, 6, 4)], "a settled grid does not change");
    }

    #[test]
    fn overlapping_input_from_a_file_is_settled_without_overlaps() {
        let mut rects = [r(0, 0, 12, 4), r(3, 1, 6, 6), r(5, 2, 9, 3), r(0, 0, 1, 1)];
        settle(&mut rects, None);
        assert!(no_overlaps(&rects), "{rects:?}");
        assert!(rects.iter().all(|rect| rect.x + rect.w <= COLUMNS && rect.w >= MIN_W && rect.h >= MIN_H));
    }

    #[test]
    fn a_new_widget_takes_the_first_free_place() {
        assert_eq!(first_free(&[], 6, 4), (0, 0));
        assert_eq!(first_free(&[r(0, 0, 6, 4)], 6, 4), (6, 0));
        assert_eq!(first_free(&[r(0, 0, 6, 4), r(6, 0, 6, 4)], 6, 4), (0, 4));
        assert_eq!(first_free(&[r(0, 0, 12, 2)], 12, 2), (0, 2));
        assert_eq!(rows(&[r(0, 0, 6, 4), r(0, 4, 6, 3)]), 7);
        assert_eq!(rows(&[]), 0);
    }

    #[test]
    fn a_drag_moves_by_whole_cells() {
        assert_eq!(cells_moved(0.0, 100.0), 0);
        assert_eq!(cells_moved(49.0, 100.0), 0);
        assert_eq!(cells_moved(51.0, 100.0), 1);
        assert_eq!(cells_moved(-160.0, 100.0), -2);
        assert_eq!(cells_moved(10.0, 0.0), 0);
        assert_eq!(shifted(2, -5), 0);
        assert_eq!(shifted(2, 3), 5);
    }
}
