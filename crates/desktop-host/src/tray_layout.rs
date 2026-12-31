//! Platform-free layout math for the owner-drawn tray menu: which button of the playback row a
//! click hit, and where the preview picture goes. Kept apart from `tray.rs` so it is tested on
//! every OS.

/// A rectangle in pixels, edges as Win32 `RECT` has them (`right`/`bottom` exclusive).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Rect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl Rect {
    pub(crate) fn width(self) -> i32 {
        self.right - self.left
    }

    pub(crate) fn height(self) -> i32 {
        self.bottom - self.top
    }
}

/// The equal-width slot `i` of `count` across `row`; the last slot takes the leftover pixels.
pub(crate) fn button_slot(row: Rect, count: usize, i: usize) -> Rect {
    let count = i32::try_from(count.max(1)).unwrap_or(1);
    let i = i32::try_from(i).unwrap_or(count - 1).min(count - 1);
    let w = row.width() / count;
    let left = row.left + w * i;
    let right = if i == count - 1 { row.right } else { left + w };
    Rect {
        left,
        top: row.top,
        right,
        bottom: row.bottom,
    }
}

/// The button of a `count`-button row that a click at screen point (`x`, `y`) hit, or `None`
/// when the point lies outside the row (a keyboard Enter leaves the cursor anywhere).
pub(crate) fn button_at(row: Rect, count: usize, x: i32, y: i32) -> Option<usize> {
    if count == 0
        || row.width() <= 0
        || x < row.left
        || x >= row.right
        || y < row.top
        || y >= row.bottom
    {
        return None;
    }
    (0..count).find(|&i| {
        let slot = button_slot(row, count, i);
        x >= slot.left && x < slot.right
    })
}

/// The largest `image_w` x `image_h` rectangle that fits in `area`, centred, aspect kept.
pub(crate) fn fit_centered(area: Rect, image_w: u32, image_h: u32) -> Option<Rect> {
    if image_w == 0 || image_h == 0 || area.width() <= 0 || area.height() <= 0 {
        return None;
    }
    let (aw, ah) = (i64::from(area.width()), i64::from(area.height()));
    let (iw, ih) = (i64::from(image_w), i64::from(image_h));
    // Scale by the tighter side: compare aw/iw with ah/ih without floats.
    let (w, h) = if aw * ih <= ah * iw {
        (aw, (aw * ih / iw).max(1))
    } else {
        ((ah * iw / ih).max(1), ah)
    };
    let left = area.left + i32::try_from((aw - w) / 2).ok()?;
    let top = area.top + i32::try_from((ah - h) / 2).ok()?;
    Some(Rect {
        left,
        top,
        right: left + i32::try_from(w).ok()?,
        bottom: top + i32::try_from(h).ok()?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROW: Rect = Rect {
        left: 100,
        top: 50,
        right: 340,
        bottom: 86,
    };

    #[test]
    fn a_click_maps_to_the_button_under_it() {
        assert_eq!(button_at(ROW, 4, 100, 60), Some(0));
        assert_eq!(button_at(ROW, 4, 159, 60), Some(0));
        assert_eq!(button_at(ROW, 4, 160, 60), Some(1));
        assert_eq!(button_at(ROW, 4, 220, 85), Some(2));
        assert_eq!(button_at(ROW, 4, 339, 50), Some(3));
    }

    #[test]
    fn a_click_outside_the_row_hits_nothing() {
        assert_eq!(button_at(ROW, 4, 99, 60), None);
        assert_eq!(button_at(ROW, 4, 340, 60), None);
        assert_eq!(button_at(ROW, 4, 200, 49), None);
        assert_eq!(button_at(ROW, 4, 200, 86), None);
        assert_eq!(button_at(ROW, 0, 200, 60), None);
    }

    #[test]
    fn odd_widths_at_125_and_150_percent_leave_no_gap() {
        // 240 px at 125 % = 300, at 150 % = 360; minus padding gives widths that do not divide by 4.
        for width in [298, 299, 301, 357] {
            let row = Rect {
                left: -1200,
                top: 0,
                right: -1200 + width,
                bottom: 45,
            };
            let hits: Vec<_> = (row.left..row.right)
                .map(|x| button_at(row, 4, x, 10))
                .collect();
            assert!(hits.iter().all(Option::is_some), "gap at width {width}");
            assert_eq!(hits.first(), Some(&Some(0)));
            assert_eq!(hits.last(), Some(&Some(3)));
            assert_eq!(button_slot(row, 4, 3).right, row.right);
        }
    }

    #[test]
    fn a_picture_fits_its_box_and_keeps_its_shape() {
        let area = Rect {
            left: 10,
            top: 20,
            right: 230,
            bottom: 144,
        };
        // Wider than the box: full width, centred vertically.
        let wide = fit_centered(area, 3840, 1600).unwrap();
        assert_eq!((wide.left, wide.right), (10, 230));
        assert_eq!(wide.height(), 91);
        assert_eq!(wide.top, 20 + (124 - 91) / 2);
        // Taller than the box: full height, centred horizontally.
        let tall = fit_centered(area, 1080, 1920).unwrap();
        assert_eq!((tall.top, tall.bottom), (20, 144));
        assert_eq!(tall.width(), 69);
        assert_eq!(tall.left, 10 + (220 - 69) / 2);
        assert_eq!(fit_centered(area, 0, 10), None);
    }
}
