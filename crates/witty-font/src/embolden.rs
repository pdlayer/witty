//! Local synthetic-bold outline emboldening.
//!
//! Works around a bug in `swash::scale::outline::compute_winding` (0.2.x),
//! which sums signed area across the flat `points` slice without splitting
//! contours on `Verb::MoveTo` / `Verb::Close`. The spurious jump edges
//! between contours can flip the computed winding sign on multi-contour
//! glyphs, causing outlines to shrink or invert instead of emboldening.

use swash::GlyphId;
use swash::scale::image::{Content, Image};
use swash::scale::outline::Outline;
use swash::scale::{Scaler, Source};
use swash::zeno::{Format, Mask, Origin, Point, Scratch, Verb};

#[derive(Default)]
pub(crate) struct Emboldener {
    outline: Outline,
    scratch: Scratch,
    contours: Vec<(usize, usize)>,
}

impl Emboldener {
    /// Scale `glyph_id`'s outline, apply synthetic bold with fixed per-contour
    /// winding calculation, and rasterize it into an alpha mask image.
    pub(crate) fn render(
        &mut self,
        scaler: &mut Scaler<'_>,
        glyph_id: GlyphId,
        strength: f32,
    ) -> Option<Image> {
        if !scaler.has_outlines() {
            return None;
        }
        if !scaler.scale_outline_into(glyph_id, &mut self.outline) {
            return None;
        }

        if strength != 0.0 {
            self.embolden_outline(strength, strength);
        }

        let mut image = Image::new();
        let placement = Mask::with_scratch(self.outline.path(), &mut self.scratch)
            .format(Format::Alpha)
            .origin(Origin::BottomLeft)
            .inspect(|fmt, w, h| {
                image.data.resize(fmt.buffer_size(w, h), 0);
            })
            .render_into(&mut image.data[..], None);
        image.placement = placement;
        image.content = Content::Mask;
        image.source = Source::Outline;
        Some(image)
    }

    fn embolden_outline(&mut self, x_strength: f32, y_strength: f32) {
        contour_ranges(
            self.outline.verbs(),
            self.outline.points().len(),
            &mut self.contours,
        );
        if self.contours.is_empty() {
            return;
        }
        let points = self.outline.points_mut();
        let winding = compute_winding(points, &self.contours);
        for &(start, end) in &self.contours {
            embolden_contour(&mut points[start..end], winding, x_strength, y_strength);
        }
    }
}

/// Split a flat `(points, verbs)` outline into point index ranges per contour,
/// matching `swash::scale::outline::LayerMut::embolden`.
fn contour_ranges(verbs: &[Verb], point_count: usize, out: &mut Vec<(usize, usize)>) {
    out.clear();
    let mut point_start = 0;
    let mut pos = 0;
    for verb in verbs {
        match verb {
            Verb::MoveTo | Verb::Close => {
                if pos > point_count {
                    return;
                }
                if pos > point_start {
                    out.push((point_start, pos));
                }
                point_start = pos;
                if *verb == Verb::MoveTo {
                    pos += 1;
                }
            }
            Verb::LineTo => pos += 1,
            Verb::QuadTo => pos += 2,
            Verb::CurveTo => pos += 3,
        }
    }
    if pos > point_start && pos <= point_count {
        out.push((point_start, pos));
    }
}

/// Compute overall glyph orientation by summing the signed shoelace area of
/// each closed contour independently (without spurious edges between contours).
fn compute_winding(points: &[Point], contours: &[(usize, usize)]) -> u8 {
    let mut area = 0.0f64;
    for &(start, end) in contours {
        let contour = &points[start..end];
        if contour.len() < 2 {
            continue;
        }
        let mut prev = contour[contour.len() - 1];
        for &cur in contour {
            area += (cur.y as f64 - prev.y as f64) * (cur.x as f64 + prev.x as f64);
            prev = cur;
        }
    }
    if area > 0.0 { 1 } else { 0 }
}

/// Embolden a single closed contour using FreeType's `FT_Outline_EmboldenXY`
/// algorithm (adapted from `swash::scale::outline::embolden`).
fn embolden_contour(points: &mut [Point], winding: u8, x_strength: f32, y_strength: f32) {
    if points.is_empty() {
        return;
    }
    let last = points.len() - 1;
    let mut i = last;
    let mut j = 0;
    let mut k = !0;
    let mut out_len;
    let mut in_len = 0.;
    let mut anchor_len = 0.;
    let mut anchor = Point::ZERO;
    let mut out;
    let mut in_ = Point::ZERO;
    while j != i && i != k {
        if j != k {
            out = points[j] - points[i];
            out_len = out.length();
            if out_len == 0. {
                j = if j < last { j + 1 } else { 0 };
                continue;
            } else {
                let s = 1. / out_len;
                out.x *= s;
                out.y *= s;
            }
        } else {
            out = anchor;
            out_len = anchor_len;
        }
        if in_len != 0. {
            if k == !0 {
                k = i;
                anchor = in_;
                anchor_len = in_len;
            }
            let mut d = (in_.x * out.x) + (in_.y * out.y);
            let shift = if d > -0.9396 {
                d += 1.;
                let mut sx = in_.y + out.y;
                let mut sy = in_.x + out.x;
                if winding == 0 {
                    sx = -sx;
                } else {
                    sy = -sy;
                }
                let mut q = (out.x * in_.y) - (out.y * in_.x);
                if winding == 0 {
                    q = -q;
                }
                let l = in_len.min(out_len);
                if x_strength * q <= l * d {
                    sx = sx * x_strength / d;
                } else {
                    sx = sx * l / q;
                }
                if y_strength * q <= l * d {
                    sy = sy * y_strength / d;
                } else {
                    sy = sy * l / q;
                }
                Point::new(sx, sy)
            } else {
                Point::ZERO
            };

            while i != j {
                points[i].x += x_strength + shift.x;
                points[i].y += y_strength + shift.y;
                i = if i < last { i + 1 } else { 0 };
            }
        } else {
            i = j;
        }
        in_ = out;
        in_len = out_len;
        j = if j < last { j + 1 } else { 0 };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flat_winding_buggy(points: &[Point]) -> u8 {
        if points.is_empty() {
            return 0;
        }
        let mut area = 0.0f32;
        let last = points.len() - 1;
        let mut prev = points[last];
        for cur in &points[0..=last] {
            area += (cur.y - prev.y) * (cur.x + prev.x);
            prev = *cur;
        }
        if area > 0.0 { 1 } else { 0 }
    }

    #[test]
    fn compute_winding_ignores_inter_contour_jumps() {
        // Two thin horizontal CCW bars (like `=`), shifted vertically so the
        // spurious jump edges between contour 1 and contour 2 have a large
        // negative signed area that overwhelms the positive area of the bars.
        let points = [
            // Bottom bar (CCW, area = +20): starts at (10, 0), ends at (0, 0).
            Point::new(10.0, 0.0),
            Point::new(10.0, 1.0),
            Point::new(0.0, 1.0),
            Point::new(0.0, 0.0),
            // Top bar (CCW, area = +20): starts at (0, 21), ends at (10, 21).
            // Jump (0, 0) -> (0, 21) adds 0; jump (10, 21) -> (10, 0) adds -420.
            Point::new(0.0, 21.0),
            Point::new(0.0, 20.0),
            Point::new(10.0, 20.0),
            Point::new(10.0, 21.0),
        ];
        let verbs = [
            Verb::MoveTo,
            Verb::LineTo,
            Verb::LineTo,
            Verb::LineTo,
            Verb::Close,
            Verb::MoveTo,
            Verb::LineTo,
            Verb::LineTo,
            Verb::LineTo,
            Verb::Close,
        ];

        // Confirm the flat swash calculation gets fooled into winding = 0.
        assert_eq!(flat_winding_buggy(&points), 0);

        let mut contours = Vec::new();
        contour_ranges(&verbs, points.len(), &mut contours);
        assert_eq!(contours, vec![(0, 4), (4, 8)]);
        assert_eq!(compute_winding(&points, &contours), 1);
    }

    #[test]
    fn embolden_expands_outer_and_shrinks_hole() {
        // CCW outer square [0, 20]x[0, 20] + CW inner hole [5, 15]x[5, 15].
        let mut points = [
            // Outer (CCW)
            Point::new(0.0, 0.0),
            Point::new(20.0, 0.0),
            Point::new(20.0, 20.0),
            Point::new(0.0, 20.0),
            // Hole (CW)
            Point::new(5.0, 5.0),
            Point::new(5.0, 15.0),
            Point::new(15.0, 15.0),
            Point::new(15.0, 5.0),
        ];
        let verbs = [
            Verb::MoveTo,
            Verb::LineTo,
            Verb::LineTo,
            Verb::LineTo,
            Verb::Close,
            Verb::MoveTo,
            Verb::LineTo,
            Verb::LineTo,
            Verb::LineTo,
            Verb::Close,
        ];

        let mut contours = Vec::new();
        contour_ranges(&verbs, points.len(), &mut contours);
        let winding = compute_winding(&points, &contours);
        assert_eq!(winding, 1);

        let s = 1.0;
        for &(start, end) in &contours {
            embolden_contour(&mut points[start..end], winding, s, s);
        }

        // Outer width/height should grow from 20 to 22.
        let outer_w = points[1].x - points[0].x;
        let outer_h = points[2].y - points[1].y;
        assert!((outer_w - 22.0).abs() < 1e-4, "outer_w={outer_w}");
        assert!((outer_h - 22.0).abs() < 1e-4, "outer_h={outer_h}");

        // Inner hole width/height should shrink from 10 to 8 (thicker stroke).
        let hole_w = points[6].x - points[5].x;
        let hole_h = points[5].y - points[4].y;
        assert!((hole_w - 8.0).abs() < 1e-4, "hole_w={hole_w}");
        assert!((hole_h - 8.0).abs() < 1e-4, "hole_h={hole_h}");
    }
}
