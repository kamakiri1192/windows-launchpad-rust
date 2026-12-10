//! Disjoint scissors for the existing full-scene SDF shader. No shape or
//! sampling coordinate changes; only pixels guaranteed to be empty are skipped.
use super::{rounded_rect_sdf, GlassShape};

/// Preserve the sequential smooth union exactly over an entire scissor.
/// Bounds enclose every sample (and its derivative helper) in the rectangle.
/// We can skip b only when h=1 everywhere, or discard an outside-only prefix
/// when h=0 everywhere. Never reorder a union or drop a frame/clip mask.
pub(super) fn contributing_shapes_into(
    shapes: &[GlassShape],
    scroll_x: f32,
    blend: f32,
    region: (u32, u32, u32, u32),
    result: &mut Vec<GlassShape>,
) {
    result.clear();
    if !blend.is_finite()
        || shapes
            .iter()
            .any(|s| !matches!(s.shape_type, 0 | 1 | 3 | 5))
    {
        result.extend_from_slice(shapes);
        return;
    }
    let k = blend.max(0.0);
    let rect = [
        region.0 as f32 - 2.0,
        region.1 as f32 - 2.0,
        (region.0 + region.2) as f32 + 2.0,
        (region.1 + region.3) as f32 + 2.0,
    ];
    let corners = [
        [rect[0], rect[1]],
        [rect[2], rect[1]],
        [rect[0], rect[3]],
        [rect[2], rect[3]],
    ];
    let (mut lower, mut upper) = (1.0e6_f32, 1.0e6_f32);
    // Skipping a shape that may cover pixels in `region` (shape_lower <= 0)
    // is only safe for `inside_tint` when neither the accumulated scene nor
    // the skipped shape uses a custom per-shape tint override.
    let mut has_custom_tint = false;
    for &shape in shapes {
        if shape.is_clip_only() {
            result.push(shape);
            continue;
        }
        let bounds = shape.screen_bounds(scroll_x);
        // Signed AABB distance is a lower bound on the rounded/rotated SDF,
        // and the SDF of a rounded rect can never be less than -min(half_w, half_h).
        let aabb_lower = (bounds[0] - rect[2])
            .max(rect[0] - bounds[2])
            .max(bounds[1] - rect[3])
            .max(rect[1] - bounds[3]);
        let min_half = (shape.size[0] * 0.5).min(shape.size[1] * 0.5);
        let shape_lower = aabb_lower.max(-min_half);

        // `sdf_rrect` is convex for a static rounded rectangle, so its exact
        // maximum over `rect` is achieved at one of the four corners. Animated
        // shapes fall back to the conservative center-distance bound.
        let shape_upper = if matches!(shape.shape_type, 0 | 1) {
            let mut resolved = shape;
            if resolved.is_scrolling() {
                resolved.center[0] += scroll_x;
            }
            corners
                .into_iter()
                .map(|corner| rounded_rect_sdf(corner, resolved))
                .fold(f32::NEG_INFINITY, f32::max)
        } else {
            let center = [
                shape.center[0] + if shape.is_scrolling() { scroll_x } else { 0.0 },
                shape.center[1],
            ];
            let dx = (rect[0] - center[0]).abs().max((rect[2] - center[0]).abs());
            let dy = (rect[1] - center[1]).abs().max((rect[3] - center[1]).abs());
            let shift = if matches!(shape.shape_type, 4..=6) {
                let x = shape.center[0] - shape.motion[0];
                let y = shape.center[1] - shape.motion[1];
                2.0 * (x * x + y * y).sqrt() + 2.0
            } else {
                0.0
            };
            (dx * dx + dy * dy).sqrt() + shift
        };
        if !shape_lower.is_finite() || !shape_upper.is_finite() {
            result.clear();
            result.extend_from_slice(shapes);
            return;
        }
        let shape_has_tint = shape.has_tint_override();
        let tint_safe_to_skip = shape_lower > 0.0 || (!has_custom_tint && !shape_has_tint);
        if shape_lower > upper + k + 2.0 && !shape.is_frame() && tint_safe_to_skip {
            continue;
        }
        // Clipped shapes may be absent at some samples. Keep the old upper
        // bound and prefix unless the shape is unconditionally present.
        let unclipped = shape.clip_rect[2] <= 0.0;
        if unclipped && lower > shape_upper + k + 2.0 && !result.iter().any(|s| s.is_frame()) {
            // lower > 0 also proves no discarded shape could set inside_tint.
            result.retain(|s| s.is_clip_only());
            has_custom_tint = shape_has_tint;
            lower = shape_lower - 1.0;
            upper = shape_upper + 1.0;
        } else {
            lower = lower.min(shape_lower) - k * 0.25 - 1.0;
            if unclipped {
                upper = upper.min(shape_upper) + 1.0;
            }
            has_custom_tint |= shape_has_tint;
        }
        result.push(shape);
    }
}

#[cfg(test)]
pub(super) fn contributing_shapes(
    shapes: &[GlassShape],
    scroll_x: f32,
    blend: f32,
    region: (u32, u32, u32, u32),
) -> Vec<GlassShape> {
    let mut out = Vec::new();
    contributing_shapes_into(shapes, scroll_x, blend, region, &mut out);
    out
}

/// Disjoint scissors for `base_liquid_glass`. When a single unclipped
/// `FixedFrame` clips all scrolling shapes and no frame-independent controls
/// exist in the base lane, pixels outside the frame (+2px for AA and
/// derivative helper quads) are guaranteed empty. Subdividing into 256×256
/// cells lets `contributing_shapes_into` drop edge-crossing halos across the
/// frame interior during scrolling.
pub(super) fn base_regions(
    shapes: &[GlassShape],
    size: (u32, u32),
    subdivide: bool,
) -> Vec<(u32, u32, u32, u32)> {
    let full = || vec![(0, 0, size.0, size.1)];
    if shapes.iter().any(|s| matches!(s.shape_type, 2 | 6)) {
        return full();
    }
    let Some(frame) = shapes.iter().find(|s| s.is_frame()) else {
        return full();
    };
    let bounds = frame.screen_bounds(0.0);
    if !bounds.iter().all(|v| v.is_finite()) {
        return full();
    }
    let pad = 2.0_f32;
    let x = ((bounds[0] - pad).clamp(0.0, size.0 as f32).floor() as u32) / 2 * 2;
    let y = ((bounds[1] - pad).clamp(0.0, size.1 as f32).floor() as u32) / 2 * 2;
    let right =
        (((bounds[2] + pad).clamp(0.0, size.0 as f32).ceil() as u32).div_ceil(2) * 2).min(size.0);
    let bottom =
        (((bounds[3] + pad).clamp(0.0, size.1 as f32).ceil() as u32).div_ceil(2) * 2).min(size.1);
    if x >= right || y >= bottom {
        return Vec::new();
    }
    let width = right - x;
    let height = bottom - y;
    if !subdivide || cfg!(target_os = "windows") {
        return vec![(x, y, width, height)];
    }
    let mut bounded = Vec::new();
    for top in (y..y + height).step_by(256) {
        for left in (x..x + width).step_by(256) {
            bounded.push((
                left,
                top,
                (x + width - left).min(256),
                (y + height - top).min(256),
            ));
        }
    }
    bounded
}

pub(super) fn regions(
    shapes: &[GlassShape],
    scroll_x: f32,
    blend: f32,
    size: (u32, u32),
) -> Vec<(u32, u32, u32, u32)> {
    let full = || vec![(0, 0, size.0, size.1)];
    if !blend.is_finite() {
        return full();
    }
    // Repeated polynomial smooth-min stays >= min(input distances) - blend,
    // regardless of shape count. Add two pixels for derivative helper quads.
    let padding = blend.max(0.0) + 2.0;
    let mut rectangles = Vec::new();
    let mut edges = Vec::new();
    for shape in shapes {
        if shape.is_clip_only() {
            continue;
        }
        let mut half = [shape.size[0] * 0.5, shape.size[1] * 0.5];
        let mut center = shape.center;
        if shape.is_scrolling() {
            center[0] += scroll_x;
        }
        if matches!(shape.shape_type, 4..=6) {
            let rel = [
                (shape.center[0] - shape.motion[0]).abs(),
                (shape.center[1] - shape.motion[1]).abs(),
            ];
            let shift = [
                rel[0] * 0.002 + rel[1] * 0.061,
                rel[0] * 0.061 + rel[1] * 0.002 + 2.0,
            ];
            // |sin(angle)| < .061 and 1-cos(angle) < .002 for the shader's
            // +/- .06 rad wiggle. Bound the entire motion, not a sampled time.
            if matches!(shape.shape_type, 5 | 6) {
                half = [half[0] + half[1] * 0.061, half[1] + half[0] * 0.061];
            }
            half[0] += shift[0];
            half[1] += shift[1];
        }
        let bounds = [
            center[0] - half[0] - padding,
            center[1] - half[1] - padding,
            center[0] + half[0] + padding,
            center[1] + half[1] + padding,
        ];
        if !bounds.iter().all(|v| v.is_finite()) {
            return full();
        }
        let x = bounds[0].clamp(0.0, size.0 as f32).floor() as u32 / 2 * 2;
        let y = bounds[1].clamp(0.0, size.1 as f32).floor() as u32 / 2 * 2;
        let right =
            ((bounds[2].clamp(0.0, size.0 as f32).ceil() as u32).div_ceil(2) * 2).min(size.0);
        let bottom =
            ((bounds[3].clamp(0.0, size.1 as f32).ceil() as u32).div_ceil(2) * 2).min(size.1);
        if x < right && y < bottom {
            rectangles.push((x, y, right, bottom));
            edges.extend([y, bottom]);
        }
    }
    edges.sort_unstable();
    edges.dedup();
    let mut result = Vec::new();
    let mut intervals = Vec::new();
    for band in edges.windows(2) {
        intervals.clear();
        intervals.extend(
            rectangles
                .iter()
                .filter(|r| r.1 <= band[0] && r.3 >= band[1])
                .map(|r| (r.0, r.2)),
        );
        intervals.sort_unstable();
        let mut merged: Option<(u32, u32)> = None;
        for &(x, right) in &intervals {
            match merged {
                Some((left, end)) if x <= end => merged = Some((left, end.max(right))),
                Some((left, end)) => {
                    result.push((left, band[0], end - left, band[1] - band[0]));
                    merged = Some((x, right));
                }
                None => merged = Some((x, right)),
            }
        }
        if let Some((left, end)) = merged {
            result.push((left, band[0], end - left, band[1] - band[0]));
        }
    }
    // A dense panel can cover the viewport instead of preserving small holes.
    // The SDF still clears empty samples. Subdivide wide unions as well: a
    // whole row gives contributing_shapes such loose bounds that distant
    // folders survive in every fragment's loop during scrolling and wiggle.
    let area: u64 = result.iter().map(|r| u64::from(r.2) * u64::from(r.3)).sum();
    if area * 4 >= u64::from(size.0) * u64::from(size.1) * 3 {
        result = full();
    }
    // Windows retains the complete union for GPU rounding fidelity. Smaller
    // cells cannot reduce its shader loop, so keep the merged coverage and
    // avoid extra draws/shape uploads there. Empty pixels are still skipped.
    if cfg!(target_os = "windows") {
        return result;
    }
    let mut bounded = Vec::new();
    for (x, y, width, height) in result {
        // Even boundaries keep derivative helper quads inside one draw.
        // This changes neither pixel density nor the set of covered pixels.
        for top in (y..y + height).step_by(256) {
            for left in (x..x + width).step_by(256) {
                bounded.push((
                    left,
                    top,
                    (x + width - left).min(256),
                    (y + height - top).min(256),
                ));
            }
        }
    }
    bounded
}

/// Single conservative even-aligned bounding scissor covering every visible
/// shape in `shapes`, including smooth-union growth, edit-mode wiggle reach,
/// derivative helper quads, and `extra_pad`. Returns `None` when no visible
/// shape intersects the viewport.
pub(super) fn bounding_scissor(
    shapes: &[GlassShape],
    scroll_x: f32,
    blend: f32,
    extra_pad: f32,
    size: (u32, u32),
) -> Option<(u32, u32, u32, u32)> {
    let full = Some((0, 0, size.0.max(1), size.1.max(1)));
    if size.0 == 0 || size.1 == 0 {
        return None;
    }
    if !blend.is_finite() || !extra_pad.is_finite() || !scroll_x.is_finite() {
        return full;
    }
    let visible_count = shapes.iter().filter(|s| !s.is_clip_only()).count();
    if visible_count == 0 {
        return None;
    }
    let blend_growth = blend.max(0.0) * (visible_count as f32 * 0.25).max(1.0);
    let padding = blend_growth + 2.0 + extra_pad.max(0.0);
    let mut bounds = [
        f32::INFINITY,
        f32::INFINITY,
        f32::NEG_INFINITY,
        f32::NEG_INFINITY,
    ];
    for shape in shapes {
        if shape.is_clip_only() {
            continue;
        }
        let mut half = [shape.size[0] * 0.5, shape.size[1] * 0.5];
        let mut center = shape.center;
        if shape.is_scrolling() {
            center[0] += scroll_x;
        }
        if matches!(shape.shape_type, 4..=6) {
            let rel = [
                (shape.center[0] - shape.motion[0]).abs(),
                (shape.center[1] - shape.motion[1]).abs(),
            ];
            let shift = [
                rel[0] * 0.002 + rel[1] * 0.061,
                rel[0] * 0.061 + rel[1] * 0.002 + 2.0,
            ];
            if matches!(shape.shape_type, 5 | 6) {
                half = [half[0] + half[1] * 0.061, half[1] + half[0] * 0.061];
            }
            half[0] += shift[0];
            half[1] += shift[1];
        }
        let b = [
            center[0] - half[0] - padding,
            center[1] - half[1] - padding,
            center[0] + half[0] + padding,
            center[1] + half[1] + padding,
        ];
        if !b.iter().all(|v| v.is_finite()) {
            return full;
        }
        bounds[0] = bounds[0].min(b[0]);
        bounds[1] = bounds[1].min(b[1]);
        bounds[2] = bounds[2].max(b[2]);
        bounds[3] = bounds[3].max(b[3]);
    }
    let x = ((bounds[0].clamp(0.0, size.0 as f32).floor() as u32) / 2) * 2;
    let y = ((bounds[1].clamp(0.0, size.1 as f32).floor() as u32) / 2) * 2;
    let right = (((bounds[2].clamp(0.0, size.0 as f32).ceil() as u32).div_ceil(2)) * 2).min(size.0);
    let bottom =
        (((bounds[3].clamp(0.0, size.1 as f32).ceil() as u32).div_ceil(2)) * 2).min(size.1);
    if x >= right || y >= bottom {
        return None;
    }
    Some((x, y, right - x, bottom - y))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn regional_union_keeps_mask_and_nearby_shapes_in_original_order() {
        let mut shapes = vec![GlassShape::clip_rounded_rect(
            [400.0, 60.0],
            [800.0, 120.0],
            8.0,
        )];
        shapes.extend((0..20).map(|i| {
            GlassShape::rounded_rect([50.0 + i as f32 * 200.0, 60.0], [60.0, 60.0], 20.0)
        }));
        let subset = contributing_shapes(&shapes, 0.0, 16.0, (428, 38, 44, 44));
        assert!(subset.len() < shapes.len() / 2);
        assert_eq!(subset[0], shapes[0]);
        assert!(subset.contains(&shapes[3]));
        let indices: Vec<_> = subset
            .iter()
            .map(|s| shapes.iter().position(|x| x == s).unwrap())
            .collect();
        assert!(indices.windows(2).all(|p| p[0] < p[1]));
    }
    #[test]
    fn regions_are_disjoint_and_keep_smooth_union_bridges() {
        let shapes = [
            GlassShape::rounded_rect([30.0, 30.0], [20.0, 20.0], 5.0),
            GlassShape::rounded_rect([58.0, 30.0], [20.0, 20.0], 5.0),
        ];
        let result = regions(&shapes, 0.0, 16.0, (160, 96));
        let mut covered = vec![false; 160 * 96];
        for (x, y, w, h) in result {
            for yy in y..y + h {
                for xx in x..x + w {
                    let cell = &mut covered[(yy * 160 + xx) as usize];
                    assert!(!*cell, "overlapping draws");
                    *cell = true;
                }
            }
        }
        assert!(covered[30 * 160 + 44], "smooth-union gap omitted");
        assert!(!covered[90 * 160 + 150]);
    }
    #[test]
    fn bounding_scissor_is_even_aligned_and_ignores_clip_only_shapes() {
        let clip_only = [GlassShape::clip_rounded_rect(
            [80.0, 50.0],
            [160.0, 100.0],
            8.0,
        )];
        assert_eq!(
            bounding_scissor(&clip_only, 0.0, 12.0, 0.0, (160, 100)),
            None
        );

        let offscreen = [GlassShape::control_rounded_rect(
            [400.0, 50.0],
            [20.0, 20.0],
            4.0,
        )];
        assert_eq!(
            bounding_scissor(&offscreen, 0.0, 4.0, 0.0, (160, 100)),
            None
        );

        let shape = [GlassShape::control_rounded_rect(
            [80.0, 50.0],
            [20.0, 20.0],
            4.0,
        )];
        let (x, y, w, h) = bounding_scissor(&shape, 0.0, 8.0, 0.0, (160, 100)).unwrap();
        assert_eq!(x % 2, 0);
        assert_eq!(y % 2, 0);
        assert_eq!(w % 2, 0);
        assert_eq!(h % 2, 0);
        assert!(x <= 60 && x + w >= 100);
        assert!(y <= 30 && y + h >= 70);
        assert!(w < 160 && h < 100);
    }
}
