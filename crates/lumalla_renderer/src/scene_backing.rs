//! Damage tracking and composite-mode selection.

use lumalla_shared::BufferTransform;

use crate::CursorFrame;
use crate::default_cursor::default_cursor_frame;


#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DamageRect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UploadRect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompositeMode {
    Full,
    Partial(Vec<UploadRect>),
}

pub fn cursor_damage_rects(
    cursor: &CursorFrame,
    old_pointer: (i32, i32),
    new_pointer: (i32, i32),
) -> Vec<DamageRect> {
    let old = cursor_bounds(cursor, old_pointer.0, old_pointer.1);
    let new = cursor_bounds(cursor, new_pointer.0, new_pointer.1);
    match (old, new) {
        (Some(a), Some(b)) => rect_union(a, b).into_iter().collect(),
        (Some(a), None) => vec![a],
        (None, Some(b)) => vec![b],
        (None, None) => Vec::new(),
    }
}

pub fn cursor_damage_rects_default(
    old_pointer: (i32, i32),
    new_pointer: (i32, i32),
) -> Vec<DamageRect> {
    cursor_damage_rects(&default_cursor_frame(), old_pointer, new_pointer)
}

/// Decides whether the GPU scanout path can composite incrementally.
pub fn prepare_gpu_composite(
    output_width: u32,
    output_height: u32,
    pending_damage: &[DamageRect],
    force_full: bool,
    fresh_scanout: bool,
) -> CompositeMode {
    if output_width == 0 || output_height == 0 {
        return CompositeMode::Full;
    }

    // A never-filled back buffer has no undamaged pixels to preserve.
    if force_full || fresh_scanout || pending_damage.is_empty() {
        return CompositeMode::Full;
    }

    let clipped = clip_damage_list(pending_damage, output_width, output_height);
    if clipped.is_empty() {
        return CompositeMode::Full;
    }

    // Coalesce into one bounding rect so multi-move pointer damage cannot leave
    // stale pixels between separately scissored clear regions.
    let Some(bounds) = clipped
        .into_iter()
        .reduce(|a, b| rect_union(a, b).unwrap_or(a))
    else {
        return CompositeMode::Full;
    };
    let upload = UploadRect {
        x: bounds.x.max(0) as u32,
        y: bounds.y.max(0) as u32,
        width: bounds.width.max(0) as u32,
        height: bounds.height.max(0) as u32,
    };
    if upload.width == 0 || upload.height == 0 {
        return CompositeMode::Full;
    }

    // Partial repair is pointless when damage already covers most of the FB.
    if upload_rect_covers_most(upload, output_width, output_height) {
        return CompositeMode::Full;
    }

    CompositeMode::Partial(vec![upload])
}

/// Maximum scanout buffer age (in presents) that can be repaired from damage history
/// without a full redraw. Matches the scanout pool depth.
pub const MAX_SCANOUT_BUFFER_AGE: u64 = 3;

/// True when `upload` covers more than half of the output (Partial is not worth it).
pub fn upload_rect_covers_most(
    upload: UploadRect,
    output_width: u32,
    output_height: u32,
) -> bool {
    let damage_pixels = u64::from(upload.width).saturating_mul(u64::from(upload.height));
    let output_pixels = u64::from(output_width).saturating_mul(u64::from(output_height));
    damage_pixels.saturating_mul(2) > output_pixels
}

/// Expand `current` damage by the `age - 1` most recent history entries.
///
/// `history` is newest-last; each `None` means that present was a full redraw.
/// Returns `None` when age is out of range, history is too short, or a prior
/// present was full (caller should fully redraw).
pub fn expand_damage_for_buffer_age(
    current: UploadRect,
    history: &[Option<UploadRect>],
    age: u64,
) -> Option<UploadRect> {
    if age == 0 || age > MAX_SCANOUT_BUFFER_AGE {
        return None;
    }
    let need = (age - 1) as usize;
    if history.len() < need {
        return None;
    }
    let mut bounds = current;
    for entry in history.iter().rev().take(need) {
        match entry {
            None => return None,
            Some(rect) => bounds = union_upload_rects(bounds, *rect),
        }
    }
    Some(bounds)
}

pub fn union_upload_rects(a: UploadRect, b: UploadRect) -> UploadRect {
    let x0 = a.x.min(b.x);
    let y0 = a.y.min(b.y);
    let x1 = a.x.saturating_add(a.width).max(b.x.saturating_add(b.width));
    let y1 =
        a.y.saturating_add(a.height)
            .max(b.y.saturating_add(b.height));
    UploadRect {
        x: x0,
        y: y0,
        width: x1.saturating_sub(x0),
        height: y1.saturating_sub(y0),
    }
}

pub fn clip_damage_list(
    damage: &[DamageRect],
    output_width: u32,
    output_height: u32,
) -> Vec<DamageRect> {
    damage
        .iter()
        .filter_map(|rect| clip_damage(*rect, output_width, output_height))
        .collect()
}

/// Clips buffer-space damage to a surface buffer extent.
pub fn clip_buffer_damage_list(
    damage: &[DamageRect],
    buffer_width: u32,
    buffer_height: u32,
) -> Vec<DamageRect> {
    damage
        .iter()
        .filter_map(|rect| clip_buffer_damage(*rect, buffer_width, buffer_height))
        .collect()
}

pub fn buffer_damage_to_upload_rect(
    damage: DamageRect,
    buffer_width: u32,
    buffer_height: u32,
) -> Option<UploadRect> {
    let clipped = clip_buffer_damage(damage, buffer_width, buffer_height)?;
    Some(UploadRect {
        x: clipped.x.max(0) as u32,
        y: clipped.y.max(0) as u32,
        width: clipped.width.max(0) as u32,
        height: clipped.height.max(0) as u32,
    })
    .filter(|rect| rect.width > 0 && rect.height > 0)
}

fn clip_buffer_damage(
    rect: DamageRect,
    buffer_width: u32,
    buffer_height: u32,
) -> Option<DamageRect> {
    if rect.width <= 0 || rect.height <= 0 {
        return None;
    }
    let x0 = rect.x.max(0);
    let y0 = rect.y.max(0);
    let x1 = rect.x.saturating_add(rect.width).min(buffer_width as i32);
    let y1 = rect.y.saturating_add(rect.height).min(buffer_height as i32);
    let width = x1 - x0;
    let height = y1 - y0;
    if width <= 0 || height <= 0 {
        return None;
    }
    Some(DamageRect {
        x: x0,
        y: y0,
        width,
        height,
    })
}

fn clip_damage(rect: DamageRect, output_width: u32, output_height: u32) -> Option<DamageRect> {
    if rect.width <= 0 || rect.height <= 0 {
        return None;
    }
    let x0 = rect.x.max(0);
    let y0 = rect.y.max(0);
    let x1 = rect.x.saturating_add(rect.width).min(output_width as i32);
    let y1 = rect.y.saturating_add(rect.height).min(output_height as i32);
    let width = x1 - x0;
    let height = y1 - y0;
    if width <= 0 || height <= 0 {
        return None;
    }
    Some(DamageRect {
        x: x0,
        y: y0,
        width,
        height,
    })
}

fn cursor_bounds(cursor: &CursorFrame, pointer_x: i32, pointer_y: i32) -> Option<DamageRect> {
    let scale = cursor.buffer_scale.max(1);
    let transform = BufferTransform::from_raw(cursor.buffer_transform)?;
    let (width, height) = transform.transformed_size(cursor.width, cursor.height);
    let dest_w = div_ceil_i32(width as i32, scale);
    let dest_h = div_ceil_i32(height as i32, scale);
    if dest_w <= 0 || dest_h <= 0 {
        return None;
    }
    // Inflate by 1px: GPU rasterization of the cursor quad can cover one extra
    // pixel on the max edges, which otherwise leaves a trail when moving up/left.
    Some(DamageRect {
        x: pointer_x - cursor.hotspot_x - 1,
        y: pointer_y - cursor.hotspot_y - 1,
        width: dest_w + 2,
        height: dest_h + 2,
    })
}

pub fn rect_union(a: DamageRect, b: DamageRect) -> Option<DamageRect> {
    let x0 = a.x.min(b.x);
    let y0 = a.y.min(b.y);
    let x1 = a.x.saturating_add(a.width).max(b.x.saturating_add(b.width));
    let y1 =
        a.y.saturating_add(a.height)
            .max(b.y.saturating_add(b.height));
    let width = x1 - x0;
    let height = y1 - y0;
    if width <= 0 || height <= 0 {
        return None;
    }
    Some(DamageRect {
        x: x0,
        y: y0,
        width,
        height,
    })
}

/// Unions an iterator of damage rects into a single bounding rect.
pub fn union_damage_rects(rects: impl IntoIterator<Item = DamageRect>) -> Option<DamageRect> {
    rects
        .into_iter()
        .filter(|rect| rect.width > 0 && rect.height > 0)
        .reduce(|a, b| rect_union(a, b).unwrap_or(a))
}

fn div_ceil_i32(value: i32, divisor: i32) -> i32 {
    let divisor = divisor.max(1);
    (value + divisor - 1) / divisor
}

#[cfg(test)]
mod tests {
    use std::rc::Rc;

    use super::*;

    const WL_SHM_FORMAT_ARGB8888: u32 = 0;

    #[test]
    fn cursor_damage_covers_motion() {
        let cursor = CursorFrame {
            owner_id: 1,
            surface_id: 3,
            buffer_id: 4,
            pixels: Rc::new(vec![10; 4]),
            width: 1,
            height: 1,
            stride: 4,
            format: WL_SHM_FORMAT_ARGB8888,
            hotspot_x: 0,
            hotspot_y: 0,
            buffer_scale: 1,
            buffer_transform: 0,
            dmabuf: None,
        };
        let rects = cursor_damage_rects(&cursor, (0, 0), (3, 0));
        assert_eq!(rects.len(), 1);
        // 1x1 cursor at 0 and 3, plus 1px inflation on each side → width 6.
        assert_eq!(rects[0].width, 6);
    }

    #[test]
    fn sequential_pointer_moves_cover_intermediate_positions() {
        let cursor = CursorFrame {
            owner_id: 1,
            surface_id: 3,
            buffer_id: 4,
            pixels: Rc::new(vec![10; 4]),
            width: 1,
            height: 1,
            stride: 4,
            format: WL_SHM_FORMAT_ARGB8888,
            hotspot_x: 0,
            hotspot_y: 0,
            buffer_scale: 1,
            buffer_transform: 0,
            dmabuf: None,
        };
        let first = cursor_damage_rects(&cursor, (0, 0), (10, 0));
        let second = cursor_damage_rects(&cursor, (10, 0), (20, 0));
        assert_eq!(first.len(), 1);
        assert_eq!(second.len(), 1);
        // Second move must include the intermediate position (10, 0), not just (0,0) and (20,0).
        let mid = DamageRect {
            x: 10,
            y: 0,
            width: 1,
            height: 1,
        };
        let covers_mid = |rect: DamageRect| {
            rect.x <= mid.x
                && rect.y <= mid.y
                && rect.x + rect.width >= mid.x + mid.width
                && rect.y + rect.height >= mid.y + mid.height
        };
        assert!(covers_mid(second[0]));
    }

    #[test]
    fn union_damage_rects_coalesces_disjoint_regions() {
        let union = union_damage_rects([
            DamageRect {
                x: 0,
                y: 0,
                width: 4,
                height: 4,
            },
            DamageRect {
                x: 8,
                y: 0,
                width: 4,
                height: 4,
            },
        ])
        .unwrap();
        assert_eq!(union.x, 0);
        assert_eq!(union.width, 12);
    }

    #[test]
    fn buffer_damage_to_upload_rect_clips_to_buffer() {
        let upload = buffer_damage_to_upload_rect(
            DamageRect {
                x: -2,
                y: 0,
                width: 6,
                height: 4,
            },
            4,
            4,
        )
        .unwrap();
        assert_eq!(upload.x, 0);
        assert_eq!(upload.width, 4);
    }

    #[test]
    fn prepare_gpu_composite_uses_partial_for_pointer_damage() {
        let mode = prepare_gpu_composite(
            1920,
            1080,
            &[DamageRect {
                x: 10,
                y: 20,
                width: 32,
                height: 32,
            }],
            false,
            false,
        );
        assert!(matches!(mode, CompositeMode::Partial(_)));
    }

    #[test]
    fn prepare_gpu_composite_falls_back_for_fresh_scanout() {
        let mode = prepare_gpu_composite(
            1920,
            1080,
            &[DamageRect {
                x: 0,
                y: 0,
                width: 16,
                height: 16,
            }],
            false,
            true,
        );
        assert!(matches!(mode, CompositeMode::Full));
    }

    #[test]
    fn prepare_gpu_composite_falls_back_for_large_damage() {
        let mode = prepare_gpu_composite(
            100,
            100,
            &[DamageRect {
                x: 0,
                y: 0,
                width: 80,
                height: 80,
            }],
            false,
            false,
        );
        assert!(matches!(mode, CompositeMode::Full));
    }

    #[test]
    fn upload_rect_covers_most_matches_half_threshold() {
        let small = UploadRect {
            x: 0,
            y: 0,
            width: 50,
            height: 50,
        };
        let large = UploadRect {
            x: 0,
            y: 0,
            width: 80,
            height: 80,
        };
        assert!(!upload_rect_covers_most(small, 100, 100));
        assert!(upload_rect_covers_most(large, 100, 100));
    }

    #[test]
    fn expand_damage_for_buffer_age_unions_history() {
        let current = UploadRect {
            x: 10,
            y: 10,
            width: 5,
            height: 5,
        };
        let history = [
            Some(UploadRect {
                x: 0,
                y: 0,
                width: 4,
                height: 4,
            }),
            Some(UploadRect {
                x: 20,
                y: 20,
                width: 2,
                height: 2,
            }),
        ];
        // age 1: current only
        assert_eq!(
            expand_damage_for_buffer_age(current, &history, 1),
            Some(current)
        );
        // age 2: union with newest history entry
        assert_eq!(
            expand_damage_for_buffer_age(current, &history, 2),
            Some(UploadRect {
                x: 10,
                y: 10,
                width: 12,
                height: 12,
            })
        );
        // age 3: union with both
        assert_eq!(
            expand_damage_for_buffer_age(current, &history, 3),
            Some(UploadRect {
                x: 0,
                y: 0,
                width: 22,
                height: 22,
            })
        );
        // prior full present forces fallback
        let with_full = [
            Some(UploadRect {
                x: 0,
                y: 0,
                width: 4,
                height: 4,
            }),
            None,
        ];
        assert_eq!(expand_damage_for_buffer_age(current, &with_full, 2), None);
    }

}
