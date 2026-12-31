//! Shape recognition from PDF paths.
//!
//! Attempts to recognize common geometric shapes (rectangles, ellipses, lines)
//! from arbitrary PDF paths to produce cleaner PowerPoint output.

use zpdf_core::{Point, Rect};
use zpdf_display_list::{Path, PathElement};

/// Returns `Some(rect)` iff `path` is a single simple non-degenerate
/// axis-aligned rectangle (alternating horizontal and vertical edges across 4
/// corners, no curves or multiple subpaths). Because such a polygon has no
/// self-intersections, its interior is identical under NonZero and EvenOdd.
pub fn recognize_rectangle(path: &Path) -> Option<Rect> {
    // Four corners plus an optional explicit line back to the first corner.
    let mut pts = [Point::zero(); 5];
    let mut len = 0;
    let mut saw_move = false;
    let mut saw_close = false;
    for elem in path.iter() {
        match elem {
            PathElement::MoveTo(p) => {
                if saw_move || !(p.x.is_finite() && p.y.is_finite()) {
                    return None;
                }
                saw_move = true;
                pts[0] = p;
                len = 1;
            }
            PathElement::LineTo(p) => {
                if !saw_move
                    || saw_close
                    || len == pts.len()
                    || !(p.x.is_finite() && p.y.is_finite())
                {
                    return None;
                }
                pts[len] = p;
                len += 1;
            }
            PathElement::Close => {
                if !saw_move || saw_close {
                    return None;
                }
                saw_close = true;
            }
            PathElement::CurveTo(..) => return None,
        }
    }
    if len == 5 && (pts[4].x - pts[0].x).abs() <= 1e-6 && (pts[4].y - pts[0].y).abs() <= 1e-6 {
        len -= 1;
    }
    if len != 4 {
        return None;
    }
    let mut prev_horiz: Option<bool> = None;
    let mut x0 = f64::INFINITY;
    let mut y0 = f64::INFINITY;
    let mut x1 = f64::NEG_INFINITY;
    let mut y1 = f64::NEG_INFINITY;
    for i in 0..4 {
        let a = pts[i];
        let b = pts[(i + 1) % 4];
        let dx = (b.x - a.x).abs();
        let dy = (b.y - a.y).abs();
        let is_horiz = if dy <= 1e-6 && dx > 1e-6 {
            true
        } else if dx <= 1e-6 && dy > 1e-6 {
            false
        } else {
            return None;
        };
        if let Some(prev) = prev_horiz {
            if prev == is_horiz {
                return None;
            }
        }
        prev_horiz = Some(is_horiz);
        x0 = x0.min(a.x);
        y0 = y0.min(a.y);
        x1 = x1.max(a.x);
        y1 = y1.max(a.y);
    }
    (x1 > x0 && y1 > y0).then(|| Rect::new(x0, y0, x1, y1))
}

/// Recognize if a path is an ellipse (approximate check using bounding box).
pub fn recognize_ellipse(path: &Path) -> Option<Rect> {
    // An ellipse in PDF is typically drawn with 4 cubic Béziers
    // This is a simplified check - count curves and estimate bounds
    let mut curve_count = 0;
    let mut min_x = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_y = f64::NEG_INFINITY;

    let mut has_move = false;
    let mut has_close = false;

    for elem in path {
        match elem {
            PathElement::MoveTo(p) => {
                has_move = true;
                min_x = min_x.min(p.x);
                max_x = max_x.max(p.x);
                min_y = min_y.min(p.y);
                max_y = max_y.max(p.y);
            }
            PathElement::CurveTo(c1, c2, end) => {
                curve_count += 1;
                for p in [c1, c2, end] {
                    min_x = min_x.min(p.x);
                    max_x = max_x.max(p.x);
                    min_y = min_y.min(p.y);
                    max_y = max_y.max(p.y);
                }
            }
            PathElement::Close => {
                has_close = true;
            }
            _ => return None, // Lines disqualify it as an ellipse
        }
    }

    // Typical ellipse has 4 cubic Bézier curves
    if curve_count == 4 && has_move && has_close {
        Some(Rect::new(min_x, min_y, max_x, max_y))
    } else {
        None
    }
}

/// Recognize if a path is a simple line.
pub fn recognize_line(path: &Path) -> Option<(Point, Point)> {
    if path.len() != 2 {
        return None;
    }

    let mut elements = path.iter();
    match (elements.next(), elements.next()) {
        (Some(PathElement::MoveTo(p1)), Some(PathElement::LineTo(p2))) => Some((p1, p2)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_simple_rectangle() {
        let mut path = Path::new();
        path.move_to(Point::new(0.0, 0.0));
        path.line_to(Point::new(100.0, 0.0));
        path.line_to(Point::new(100.0, 50.0));
        path.line_to(Point::new(0.0, 50.0));
        path.close();

        let rect = recognize_rectangle(&path);
        assert!(rect.is_some());
        let r = rect.unwrap();
        assert_eq!(r.x0, 0.0);
        assert_eq!(r.y0, 0.0);
        assert_eq!(r.x1, 100.0);
        assert_eq!(r.y1, 50.0);
    }

    #[test]
    fn recognizes_simple_line() {
        let mut path = Path::new();
        path.move_to(Point::new(10.0, 20.0));
        path.line_to(Point::new(30.0, 40.0));

        let line = recognize_line(&path);
        assert!(line.is_some());
    }

    #[test]
    fn rejects_non_rectangle() {
        let mut path = Path::new();
        path.move_to(Point::new(0.0, 0.0));
        path.line_to(Point::new(100.0, 0.0));
        path.line_to(Point::new(50.0, 50.0)); // Triangle
        path.close();

        let rect = recognize_rectangle(&path);
        assert!(rect.is_none());
    }
}
