//! Pure-Rust anti-aliased annotation primitives and rasterizer for region screenshots.

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum AnnotTool {
    Select,
    Arrow,
    Ellipse,
    Freehand,
    Blur,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum AnnotColor {
    Red,
    Yellow,
    Green,
    White,
}

impl AnnotColor {
    pub fn rgb(self) -> [u8; 3] {
        match self {
            Self::Red => [239, 68, 68],
            Self::Yellow => [250, 204, 21],
            Self::Green => [34, 197, 94],
            Self::White => [240, 240, 240],
        }
    }
}

#[derive(Clone)]
pub enum Annotation {
    Arrow {
        x0: f32,
        y0: f32,
        x1: f32,
        y1: f32,
        color: AnnotColor,
        width: f32,
    },
    Ellipse {
        x0: f32,
        y0: f32,
        x1: f32,
        y1: f32,
        color: AnnotColor,
        width: f32,
    },
    Freehand {
        points: Vec<(f32, f32)>,
        color: AnnotColor,
        width: f32,
    },
    Blur {
        x0: f32,
        y0: f32,
        x1: f32,
        y1: f32,
        block: u32,
    },
}

pub fn rasterize_annotations_into_bgra(
    bgra: &mut [u8],
    buf_w: u32,
    buf_h: u32,
    offset_x: i32,
    offset_y: i32,
    items: &[Annotation],
) {
    if buf_w == 0 || buf_h == 0 || bgra.len() < (buf_w as usize) * (buf_h as usize) * 4 {
        return;
    }
    let ox = offset_x as f32;
    let oy = offset_y as f32;

    for item in items {
        match item {
            Annotation::Arrow {
                x0,
                y0,
                x1,
                y1,
                color,
                width,
            } => {
                draw_arrow_aa(
                    bgra,
                    buf_w,
                    buf_h,
                    x0 - ox,
                    y0 - oy,
                    x1 - ox,
                    y1 - oy,
                    color.rgb(),
                    *width,
                );
            }
            Annotation::Ellipse {
                x0,
                y0,
                x1,
                y1,
                color,
                width,
            } => {
                draw_ellipse_aa(
                    bgra,
                    buf_w,
                    buf_h,
                    x0 - ox,
                    y0 - oy,
                    x1 - ox,
                    y1 - oy,
                    color.rgb(),
                    *width,
                );
            }
            Annotation::Freehand {
                points,
                color,
                width,
            } => {
                if points.len() == 1 {
                    let (px, py) = points[0];
                    draw_segment_aa(
                        bgra,
                        buf_w,
                        buf_h,
                        px - ox,
                        py - oy,
                        px - ox,
                        py - oy,
                        color.rgb(),
                        *width * 0.5,
                    );
                } else {
                    for win in points.windows(2) {
                        let (ax, ay) = win[0];
                        let (bx, by) = win[1];
                        draw_segment_aa(
                            bgra,
                            buf_w,
                            buf_h,
                            ax - ox,
                            ay - oy,
                            bx - ox,
                            by - oy,
                            color.rgb(),
                            *width * 0.5,
                        );
                    }
                }
            }
            Annotation::Blur {
                x0,
                y0,
                x1,
                y1,
                block,
            } => {
                pixelate_rect_bgra(
                    bgra,
                    buf_w,
                    buf_h,
                    x0 - ox,
                    y0 - oy,
                    x1 - ox,
                    y1 - oy,
                    *block,
                );
            }
        }
    }
}

pub fn pixelate_rect_bgra(
    bgra: &mut [u8],
    buf_w: u32,
    buf_h: u32,
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
    block: u32,
) {
    let min_x = x0.min(x1).floor().clamp(0.0, buf_w as f32) as usize;
    let max_x = x0.max(x1).ceil().clamp(0.0, buf_w as f32) as usize;
    let min_y = y0.min(y1).floor().clamp(0.0, buf_h as f32) as usize;
    let max_y = y0.max(y1).ceil().clamp(0.0, buf_h as f32) as usize;
    if min_x >= max_x || min_y >= max_y {
        return;
    }
    let step = block.max(4) as usize;
    let stride = buf_w as usize * 4;

    let mut by = min_y;
    while by < max_y {
        let y_end = (by + step).min(max_y);
        let mut bx = min_x;
        while bx < max_x {
            let x_end = (bx + step).min(max_x);
            let mut sb = 0u64;
            let mut sg = 0u64;
            let mut sr = 0u64;
            let mut cnt = 0u64;
            for y in by..y_end {
                let row = y * stride;
                for x in bx..x_end {
                    let idx = row + x * 4;
                    sb += bgra[idx] as u64;
                    sg += bgra[idx + 1] as u64;
                    sr += bgra[idx + 2] as u64;
                    cnt += 1;
                }
            }
            if cnt > 0 {
                let ab = (sb / cnt) as u8;
                let ag = (sg / cnt) as u8;
                let ar = (sr / cnt) as u8;
                for y in by..y_end {
                    let row = y * stride;
                    for x in bx..x_end {
                        let idx = row + x * 4;
                        bgra[idx] = ab;
                        bgra[idx + 1] = ag;
                        bgra[idx + 2] = ar;
                    }
                }
            }
            bx = x_end;
        }
        by = y_end;
    }
}

#[inline]
fn blend_pixel(bgra: &mut [u8], buf_w: u32, x: i32, y: i32, rgb: [u8; 3], cov: f32) {
    if cov <= 0.002 {
        return;
    }
    let a = cov.min(1.0);
    let inv = 1.0 - a;
    let idx = ((y as usize) * (buf_w as usize) + (x as usize)) * 4;
    bgra[idx] = (bgra[idx] as f32 * inv + rgb[2] as f32 * a + 0.5) as u8;
    bgra[idx + 1] = (bgra[idx + 1] as f32 * inv + rgb[1] as f32 * a + 0.5) as u8;
    bgra[idx + 2] = (bgra[idx + 2] as f32 * inv + rgb[0] as f32 * a + 0.5) as u8;
    bgra[idx + 3] = 255;
}

fn aabb_bounds(
    min_x: f32,
    min_y: f32,
    max_x: f32,
    max_y: f32,
    pad: f32,
    buf_w: u32,
    buf_h: u32,
) -> Option<(i32, i32, i32, i32)> {
    let x0 = ((min_x - pad).floor() as i32).max(0);
    let y0 = ((min_y - pad).floor() as i32).max(0);
    let x1 = ((max_x + pad).ceil() as i32).min(buf_w as i32 - 1);
    let y1 = ((max_y + pad).ceil() as i32).min(buf_h as i32 - 1);
    if x0 <= x1 && y0 <= y1 {
        Some((x0, y0, x1, y1))
    } else {
        None
    }
}

#[allow(clippy::too_many_arguments)]
pub fn draw_segment_aa(
    bgra: &mut [u8],
    buf_w: u32,
    buf_h: u32,
    ax: f32,
    ay: f32,
    bx: f32,
    by: f32,
    rgb: [u8; 3],
    radius: f32,
) {
    let Some((x0, y0, x1, y1)) = aabb_bounds(
        ax.min(bx),
        ay.min(by),
        ax.max(bx),
        ay.max(by),
        radius + 1.5,
        buf_w,
        buf_h,
    ) else {
        return;
    };

    let dx = bx - ax;
    let dy = by - ay;
    let len_sq = dx * dx + dy * dy;

    for y in y0..=y1 {
        let py = y as f32 + 0.5;
        for x in x0..=x1 {
            let px = x as f32 + 0.5;
            let t = if len_sq > 1e-6 {
                (((px - ax) * dx + (py - ay) * dy) / len_sq).clamp(0.0, 1.0)
            } else {
                0.0
            };
            let cx = ax + t * dx;
            let cy = ay + t * dy;
            let dist = ((px - cx) * (px - cx) + (py - cy) * (py - cy)).sqrt();
            let cov = (radius + 0.5 - dist).clamp(0.0, 1.0);
            blend_pixel(bgra, buf_w, x, y, rgb, cov);
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub fn draw_arrow_aa(
    bgra: &mut [u8],
    buf_w: u32,
    buf_h: u32,
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
    rgb: [u8; 3],
    width: f32,
) {
    let dx = x1 - x0;
    let dy = y1 - y0;
    let len = (dx * dx + dy * dy).sqrt();
    if len < 2.0 {
        draw_segment_aa(bgra, buf_w, buf_h, x0, y0, x1, y1, rgb, width * 0.5);
        return;
    }

    let ux = dx / len;
    let uy = dy / len;
    let head_len = (width * 3.8 + 8.0).min(len * 0.55);
    let head_half_w = head_len * 0.48;

    let base_x = x1 - ux * head_len;
    let base_y = y1 - uy * head_len;
    let shaft_end_x = x1 - ux * (head_len * 0.72);
    let shaft_end_y = y1 - uy * (head_len * 0.72);

    draw_segment_aa(
        bgra,
        buf_w,
        buf_h,
        x0,
        y0,
        shaft_end_x,
        shaft_end_y,
        rgb,
        width * 0.5,
    );

    let px = -uy;
    let py = ux;
    let b1x = base_x + px * head_half_w;
    let b1y = base_y + py * head_half_w;
    let b2x = base_x - px * head_half_w;
    let b2y = base_y - py * head_half_w;

    draw_triangle_aa(bgra, buf_w, buf_h, (x1, y1), (b1x, b1y), (b2x, b2y), rgb);
}

fn draw_triangle_aa(
    bgra: &mut [u8],
    buf_w: u32,
    buf_h: u32,
    p0: (f32, f32),
    p1: (f32, f32),
    p2: (f32, f32),
    rgb: [u8; 3],
) {
    let Some((x0, y0, x1, y1)) = aabb_bounds(
        p0.0.min(p1.0).min(p2.0),
        p0.1.min(p1.1).min(p2.1),
        p0.0.max(p1.0).max(p2.0),
        p0.1.max(p1.1).max(p2.1),
        1.5,
        buf_w,
        buf_h,
    ) else {
        return;
    };

    // Ensure CCW winding so positive signed distance means outside.
    let area2 = (p1.0 - p0.0) * (p2.1 - p0.1) - (p2.0 - p0.0) * (p1.1 - p0.1);
    if area2.abs() < 1e-4 {
        return;
    }
    let (a, b, c) = if area2 > 0.0 {
        (p0, p1, p2)
    } else {
        (p0, p2, p1)
    };

    let edge_dist = |px: f32, py: f32, u: (f32, f32), v: (f32, f32)| -> f32 {
        let ex = v.0 - u.0;
        let ey = v.1 - u.1;
        let elen = (ex * ex + ey * ey).sqrt().max(1e-5);
        // Outward normal for CCW edge (u -> v) is (ey, -ex) / elen.
        ((px - u.0) * ey - (py - u.1) * ex) / elen
    };

    for y in y0..=y1 {
        let py = y as f32 + 0.5;
        for x in x0..=x1 {
            let px = x as f32 + 0.5;
            let d = edge_dist(px, py, a, b)
                .max(edge_dist(px, py, b, c))
                .max(edge_dist(px, py, c, a));
            let cov = (0.5 - d).clamp(0.0, 1.0);
            blend_pixel(bgra, buf_w, x, y, rgb, cov);
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub fn draw_ellipse_aa(
    bgra: &mut [u8],
    buf_w: u32,
    buf_h: u32,
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
    rgb: [u8; 3],
    width: f32,
) {
    let min_x = x0.min(x1);
    let max_x = x0.max(x1);
    let min_y = y0.min(y1);
    let max_y = y0.max(y1);
    let rx = (max_x - min_x) * 0.5;
    let ry = (max_y - min_y) * 0.5;
    if rx < 1.0 || ry < 1.0 {
        return;
    }
    let cx = min_x + rx;
    let cy = min_y + ry;
    let half_w = width * 0.5;

    let Some((bx0, by0, bx1, by1)) = aabb_bounds(
        min_x,
        min_y,
        max_x,
        max_y,
        half_w + 1.5,
        buf_w,
        buf_h,
    ) else {
        return;
    };

    for y in by0..=by1 {
        let py = y as f32 + 0.5;
        let dy = py - cy;
        let ny = dy / ry;
        for x in bx0..=bx1 {
            let px = x as f32 + 0.5;
            let dx = px - cx;
            let nx = dx / rx;
            let g = (nx * nx + ny * ny).sqrt();
            let gx = nx / rx;
            let gy = ny / ry;
            let grad = (gx * gx + gy * gy).sqrt();
            let dist = if grad > 1e-5 {
                (g - 1.0).abs() * g / grad
            } else {
                rx.min(ry)
            };
            let cov = (half_w + 0.5 - dist).clamp(0.0, 1.0);
            blend_pixel(bgra, buf_w, x, y, rgb, cov);
        }
    }
}

pub fn draw_filled_circle_aa(
    bgra: &mut [u8],
    buf_w: u32,
    buf_h: u32,
    cx: f32,
    cy: f32,
    radius: f32,
    rgb: [u8; 3],
) {
    let Some((x0, y0, x1, y1)) = aabb_bounds(cx, cy, cx, cy, radius + 1.5, buf_w, buf_h) else {
        return;
    };
    for y in y0..=y1 {
        let py = y as f32 + 0.5;
        let dy = py - cy;
        for x in x0..=x1 {
            let px = x as f32 + 0.5;
            let dx = px - cx;
            let dist = (dx * dx + dy * dy).sqrt();
            let cov = (radius + 0.5 - dist).clamp(0.0, 1.0);
            blend_pixel(bgra, buf_w, x, y, rgb, cov);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blur_pixelates_block_in_bgra() {
        let mut bgra = vec![0u8; 8 * 8 * 4];
        for y in 0..8 {
            for x in 4..8 {
                let idx = (y * 8 + x) * 4;
                bgra[idx..idx + 4].copy_from_slice(&[255, 255, 255, 255]);
            }
        }
        pixelate_rect_bgra(&mut bgra, 8, 8, 0.0, 0.0, 8.0, 8.0, 8);
        assert_eq!(bgra[0], 127);
        assert_eq!(bgra[1], 127);
        assert_eq!(bgra[2], 127);
    }

    #[test]
    fn arrow_rasterizes_with_offset_and_aa() {
        let mut bgra = vec![0u8; 64 * 64 * 4];
        let items = vec![Annotation::Arrow {
            x0: 100.0,
            y0: 120.0,
            x1: 140.0,
            y1: 120.0,
            color: AnnotColor::Red,
            width: 4.0,
        }];
        rasterize_annotations_into_bgra(&mut bgra, 64, 64, 90, 90, &items);

        // Shaft pixel at local (20, 30) -> world (110, 120) should be Red (BGRA: 68, 68, 239).
        let idx = (30 * 64 + 20) * 4;
        assert_eq!(bgra[idx + 2], 239);
        assert_eq!(bgra[idx], 68);
        // Far corner (0, 0) must remain untouched.
        assert_eq!(bgra[2], 0);
    }

    #[test]
    fn ellipse_rasterizes_ring_with_hollow_center() {
        let mut bgra = vec![0u8; 64 * 64 * 4];
        let items = vec![Annotation::Ellipse {
            x0: 12.0,
            y0: 12.0,
            x1: 52.0,
            y1: 52.0,
            color: AnnotColor::Green,
            width: 4.0,
        }];
        rasterize_annotations_into_bgra(&mut bgra, 64, 64, 0, 0, &items);

        // Center (32, 32) is hollow.
        let center = (32 * 64 + 32) * 4;
        assert_eq!(bgra[center + 1], 0);
        // Right perimeter (52, 32) is Green (BGRA: 94, 197, 34).
        let perim = (32 * 64 + 52) * 4;
        assert!(bgra[perim + 1] > 150);
    }
}
