// Copyright © 2026 LudaLunizz
// SPDX-License-Identifier: GPL-3.0-only

//! Software renderer for file thumbnails: file managers run thumbnailers in a sandbox with no GPU
//! and no display, so the picture is drawn on the CPU, lit as the app lights it.

use crate::load::{Mesh, cross, dot, sub};
use crate::{HOME, M4, PERSPECTIVE, Shown, matrices};

/// Share of the picture left clear on each side.
pub const MARGIN: f32 = 0.04;

/// The model as the app first shows it, fitted into a `size` x `size` picture with a clear background.
pub fn thumbnail(m: &Mesh, size: u32) -> image::RgbaImage {
    // drawn larger, then averaged down, for smooth edges
    let ss = if size <= 512 { 3 } else { 2 };
    let w = (size * ss) as usize;
    let (mv, eye, flat) = start_view(m);
    let nrm: Vec<[f32; 3]> = m
        .nrm
        .iter()
        .map(|n| xform(&mv, [n[0], n[1], n[2]].map(f32::from), 0.0))
        .collect();
    let (span, mid) = bounds(&flat);
    let k = (1.0 - 2.0 * MARGIN) * w as f32 / span;
    let half = w as f32 / 2.0;
    let scr: Vec<[f32; 2]> = flat
        .iter()
        .map(|p| [half + (p[0] - mid[0]) * k, half - (p[1] - mid[1]) * k])
        .collect();
    let mut depth = vec![f32::INFINITY; w * w];
    let mut rgb = vec![[0f32; 3]; w * w];
    for t in m.idx.as_chunks::<3>().0 {
        let [a, b, c] = t.map(|i| i as usize);
        let (pa, pb, pc) = (scr[a], scr[b], scr[c]);
        let area = edge(pa, pb, pc);
        if area.is_nan() || area.abs() <= 1e-12 {
            continue; // edge-on, or NaN points
        }
        // the face turned toward the viewer decides which side of its normals shows
        let mut f = cross(sub(eye[b], eye[a]), sub(eye[c], eye[a]));
        if dot(f, eye[a]) > 0.0 {
            f = f.map(|x| -x);
        }
        let (xs, ys) = ([pa[0], pb[0], pc[0]], [pa[1], pb[1], pc[1]]);
        let span = |v: [f32; 3]| {
            let lo = v.iter().fold(f32::MAX, |a, &b| a.min(b)).floor().max(0.0) as usize;
            let hi = (v.iter().fold(f32::MIN, |a, &b| a.max(b)).ceil().max(0.0) as usize).min(w - 1);
            lo..=hi
        };
        for y in span(ys) {
            for x in span(xs) {
                let p = [x as f32 + 0.5, y as f32 + 0.5];
                let l = [edge(pb, pc, p) / area, edge(pc, pa, p) / area, edge(pa, pb, p) / area];
                if l.iter().any(|&v| v < 0.0) {
                    continue;
                }
                // screen weights to the triangle's own: a nearer corner covers more of the screen
                let q = [l[0] / -eye[a][2], l[1] / -eye[b][2], l[2] / -eye[c][2]];
                let sum = q[0] + q[1] + q[2];
                if !(sum > 0.0 && sum.is_finite()) {
                    continue;
                }
                let l = q.map(|v| v / sum);
                let mix = |v: [[f32; 3]; 3]| -> [f32; 3] {
                    std::array::from_fn(|j| l[0] * v[0][j] + l[1] * v[1][j] + l[2] * v[2][j])
                };
                let e = mix([eye[a], eye[b], eye[c]]);
                let i = y * w + x;
                if -e[2] >= depth[i] {
                    continue;
                }
                depth[i] = -e[2];
                let mut n = unit(mix([nrm[a], nrm[b], nrm[c]]));
                if dot(n, f) < 0.0 {
                    n = n.map(|x| -x);
                }
                let col = [a, b, c].map(|v| m.col[v].map(|x| x as f32 / 255.0));
                let col = [0, 1, 2].map(|j| l[0] * col[0][j] + l[1] * col[1][j] + l[2] * col[2][j]);
                rgb[i] = light(n, unit(e.map(|x| -x)), col);
            }
        }
    }
    // each ss x ss block averaged; the covered share is the alpha
    image::RgbaImage::from_fn(size, size, |x, y| {
        let (mut sum, mut hit) = ([0f32; 3], 0);
        for dy in 0..ss {
            for dx in 0..ss {
                let i = (y * ss + dy) as usize * w + (x * ss + dx) as usize;
                if depth[i].is_finite() {
                    hit += 1;
                    for k in 0..3 {
                        sum[k] += rgb[i][k];
                    }
                }
            }
        }
        if hit == 0 {
            return image::Rgba([0; 4]);
        }
        let [r, g, b] = sum.map(|v| (v / hit as f32 * 255.0).round().clamp(0.0, 255.0) as u8);
        image::Rgba([r, g, b, (hit * 255 / (ss * ss)) as u8])
    })
}

/// How `thumbnail` frames the model, so the app can draw it the same way: the zoom, and the
/// centre on screen (-1 to 1), that fit it into a square picture with the margins.
pub fn frame(m: &Mesh) -> (f32, [f32; 2]) {
    let (span, mid) = bounds(&start_view(m).2);
    ((1.0 - 2.0 * MARGIN) * 2.0 / span, mid)
}

/// The model at the start view in a square picture: the model-view matrix, and its points in eye
/// space and on screen (-1 to 1).
fn start_view(m: &Mesh) -> (M4, Vec<[f32; 3]>, Vec<[f32; 2]>) {
    let s = Shown {
        name: String::new(),
        path: Default::default(),
        tris: 0,
        min: m.min,
        max: m.max,
        unit: "",
        z_up: m.z_up,
        measure: String::new(),
    };
    let (mv, proj) = matrices(&HOME, &s, 1.0, PERSPECTIVE);
    let eye: Vec<[f32; 3]> = m.pos.iter().map(|&p| xform(&mv, p, 1.0)).collect();
    let flat = eye
        .iter()
        .map(|&e| {
            let c: [f32; 4] = std::array::from_fn(|r| {
                proj[r] * e[0] + proj[4 + r] * e[1] + proj[8 + r] * e[2] + proj[12 + r]
            });
            [c[0] / c[3], c[1] / c[3]]
        })
        .collect();
    (mv, eye, flat)
}

/// The larger of the width and height the points span, and their centre: pictures fit what is
/// drawn, not its bounding sphere, so flat and long parts fill them too.
fn bounds(flat: &[[f32; 2]]) -> (f32, [f32; 2]) {
    let (mut lo, mut hi) = ([f32::MAX; 2], [f32::MIN; 2]);
    for p in flat {
        for k in 0..2 {
            (lo[k], hi[k]) = (lo[k].min(p[k]), hi[k].max(p[k]));
        }
    }
    let span = (hi[0] - lo[0]).max(hi[1] - lo[1]).max(1e-9);
    (span, [(lo[0] + hi[0]) / 2.0, (lo[1] + hi[1]) / 2.0])
}

/// The app's light (main.rs FS, keep the two in step): a warm key from the upper left, a cool fill
/// from the right, a rim from behind, sky and ground ambient, a soft highlight. `n` and `v` (toward
/// the viewer) are unit vectors in eye space; `col` and the result are sRGB 0..1.
pub fn light(n: [f32; 3], v: [f32; 3], col: [f32; 3]) -> [f32; 3] {
    let (key, fill, rim) = (
        unit([-0.5, 0.7, 0.55]),
        unit([0.8, 0.1, 0.45]),
        unit([0.2, 0.45, -0.9]),
    );
    let d = |l: [f32; 3]| dot(n, l).max(0.0);
    let sky = 0.5 + 0.5 * n[1];
    let spec = 0.25 * d(unit([key[0] + v[0], key[1] + v[1], key[2] + v[2]])).powf(40.0);
    let edge = 0.08 * (1.0 - dot(n, v).max(0.0)).powf(3.0);
    let (amb_lo, amb_hi) = ([0.10, 0.10, 0.11], [0.24, 0.26, 0.30]);
    let (warm, cool) = ([1.0, 0.96, 0.9], [0.30, 0.34, 0.40]);
    std::array::from_fn(|j| {
        let lit = amb_lo[j] + (amb_hi[j] - amb_lo[j]) * sky + warm[j] * d(key) + cool[j] * d(fill) + 0.25 * d(rim);
        (col[j].powf(2.2) * lit + spec + edge).max(0.0).powf(1.0 / 2.2).min(1.0)
    })
}

fn xform(m: &M4, p: [f32; 3], w: f32) -> [f32; 3] {
    std::array::from_fn(|r| m[r] * p[0] + m[4 + r] * p[1] + m[8 + r] * p[2] + m[12 + r] * w)
}

/// Twice the signed area of a, b, p: which side of a→b the point p is on.
fn edge(a: [f32; 2], b: [f32; 2], p: [f32; 2]) -> f32 {
    (b[0] - a[0]) * (p[1] - a[1]) - (b[1] - a[1]) * (p[0] - a[0])
}

fn unit(a: [f32; 3]) -> [f32; 3] {
    let l = dot(a, a).sqrt();
    if l > 0.0 { a.map(|x| x / l) } else { a }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thumbnail_fills_the_middle_and_leaves_the_corners_clear() {
        // a flat square, facing up (Z up, as STL)
        let m = Mesh {
            pos: vec![[0., 0., 0.], [10., 0., 0.], [10., 10., 0.], [0., 10., 0.]],
            idx: vec![0, 1, 2, 0, 2, 3],
            nrm: vec![[0, 0, 127, 0]; 4],
            col: vec![[200, 30, 30, 255]; 4],
            min: [0.; 3],
            max: [10., 10., 0.],
            z_up: true,
            ..Default::default()
        };
        let img = thumbnail(&m, 64);
        assert_eq!(img.get_pixel(0, 0)[3], 0, "corner is clear");
        let c = img.get_pixel(32, 32);
        assert_eq!(c[3], 255, "middle is covered");
        assert!(c[0] > c[1] + 40 && c[0] > c[2] + 40, "red stays red: {c:?}");
        // fitted: what is drawn spans the picture but for the margins, along its longer side
        let on: Vec<(u32, u32)> = img.enumerate_pixels().filter(|p| p.2[3] > 0).map(|p| (p.0, p.1)).collect();
        let span = |k: fn(&(u32, u32)) -> u32| on.iter().map(k).max().unwrap() - on.iter().map(k).min().unwrap() + 1;
        let long = span(|p| p.0).max(span(|p| p.1));
        assert!((56..=60).contains(&long), "{long}");
    }

    #[test]
    fn light_is_brighter_facing_the_key_than_facing_away() {
        let v = [0., 0., 1.];
        let lit = light(unit([-0.5, 0.7, 0.55]), v, [0.7; 3]);
        let dark = light(unit([0.5, -0.7, 0.3]), v, [0.7; 3]);
        assert!(lit.iter().zip(dark).all(|(a, b)| *a > b + 0.15), "{lit:?} {dark:?}");
        assert!(lit.iter().all(|c| (0.0..=1.0).contains(c)));
    }
}
