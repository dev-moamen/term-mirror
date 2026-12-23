//! Frame differencing: bounding box of changed pixels (dirty rectangle) and
//! static-frame detection.

use crate::geometry::{Rect, Size};

/// Compare two packed RGB buffers (`size.w * size.h * 3` bytes each).
///
/// A pixel counts as changed when any of its channels differs by more than
/// `threshold` (0 = exact equality). Returns `None` when nothing changed,
/// otherwise the minimal bounding box containing every changed pixel.
/// If buffer lengths differ, the whole frame is reported dirty.
pub fn dirty_rect(prev: &[u8], cur: &[u8], size: Size, threshold: u8) -> Option<Rect> {
    let full = Rect::full(size);
    if prev.len() != cur.len() || prev.len() != size.area() as usize * 3 {
        return Some(full);
    }
    let w = size.w as usize;
    let h = size.h as usize;
    if w == 0 || h == 0 {
        return None;
    }

    let mut min_x = usize::MAX;
    let mut min_y = usize::MAX;
    let mut max_x = 0usize;
    let mut max_y = 0usize;
    let mut changed = false;

    for y in 0..h {
        let row = y * w * 3;
        for x in 0..w {
            let i = row + x * 3;
            let differs = prev[i].abs_diff(cur[i]) > threshold
                || prev[i + 1].abs_diff(cur[i + 1]) > threshold
                || prev[i + 2].abs_diff(cur[i + 2]) > threshold;
            if differs {
                changed = true;
                if x < min_x {
                    min_x = x;
                }
                if x > max_x {
                    max_x = x;
                }
                if y < min_y {
                    min_y = y;
                }
                if y > max_y {
                    max_y = y;
                }
            }
        }
    }

    if !changed {
        None
    } else {
        Some(Rect::new(
            min_x as u32,
            min_y as u32,
            (max_x - min_x + 1) as u32,
            (max_y - min_y + 1) as u32,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn buf(size: Size, fill: u8) -> Vec<u8> {
        vec![fill; size.area() as usize * 3]
    }

    fn set_px(buf: &mut [u8], size: Size, x: u32, y: u32, rgb: [u8; 3]) {
        let i = (y as usize * size.w as usize + x as usize) * 3;
        buf[i..i + 3].copy_from_slice(&rgb);
    }

    #[test]
    fn identical_frames_are_none() {
        let size = Size::new(64, 48);
        let a = buf(size, 40);
        let b = buf(size, 40);
        assert_eq!(dirty_rect(&a, &b, size, 0), None);
    }

    #[test]
    fn threshold_ignores_small_channel_changes() {
        let size = Size::new(8, 8);
        let a = buf(size, 100);
        let mut b = a.clone();
        set_px(&mut b, size, 2, 3, [102, 98, 105]);
        // max channel delta is 5 > 3, so with threshold 3 this is dirty
        let r = dirty_rect(&a, &b, size, 3).unwrap();
        assert_eq!(r, Rect::new(2, 3, 1, 1));
        // with threshold 5 nothing exceeds it
        assert_eq!(dirty_rect(&a, &b, size, 5), None);
    }

    #[test]
    fn single_pixel_change_gives_minimal_rect() {
        let size = Size::new(32, 24);
        let a = buf(size, 10);
        let mut b = a.clone();
        set_px(&mut b, size, 7, 9, [200, 10, 10]);
        assert_eq!(dirty_rect(&a, &b, size, 0), Some(Rect::new(7, 9, 1, 1)));
    }

    #[test]
    fn partial_changes_give_bounding_box() {
        let size = Size::new(32, 24);
        let a = buf(size, 0);
        let mut b = a.clone();
        set_px(&mut b, size, 5, 4, [255, 0, 0]);
        set_px(&mut b, size, 20, 15, [0, 255, 0]);
        // Fill a block between them too, so bbox spans (5,4)..=(22,17)
        for y in 10..=17 {
            for x in 18..=22 {
                set_px(&mut b, size, x, y, [1, 2, 3]);
            }
        }
        let r = dirty_rect(&a, &b, size, 0).unwrap();
        assert_eq!(r, Rect::new(5, 4, 18, 14));
        assert_eq!(r.x, 5);
        assert_eq!(r.y, 4);
        assert_eq!(r.w, 22 - 5 + 1);
        assert_eq!(r.h, 17 - 4 + 1);
    }

    #[test]
    fn full_change_returns_full_frame() {
        let size = Size::new(16, 9);
        let a = buf(size, 0);
        let b = buf(size, 255);
        assert_eq!(dirty_rect(&a, &b, size, 0), Some(Rect::full(size)));
    }

    #[test]
    fn mismatched_buffer_is_fully_dirty() {
        let size = Size::new(16, 9);
        let a = buf(size, 0);
        let b = buf(Size::new(8, 9), 0);
        assert_eq!(dirty_rect(&a, &b, size, 0), Some(Rect::full(size)));
    }

    #[test]
    fn zero_sized_frame_is_none() {
        let r = dirty_rect(&[], &[], Size::new(0, 0), 0);
        assert_eq!(r, None);
    }
}
