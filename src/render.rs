//! ウィンドウもGPUも使わずに、画面を画像にする。
//!
//! eguiが出す三角形を自前で塗るだけなので、定期実行のような画面のない環境でも動く。

use std::collections::HashMap;

use eframe::egui::{self, Color32, ColorImage, Pos2, RawInput, Rect, TextureId, vec2};
use eframe::epaint::{ImageData, ImageDelta, Primitive, Vertex};

/// `draw` が描く画面を `size` ピクセルの画像にする。`scale` は文字などの拡大率。
pub fn render(ctx: &egui::Context, size: [u32; 2], scale: f32, mut draw: impl FnMut(&egui::Context)) -> ColorImage {
    let [w, h] = size.map(|v| v as usize);
    let screen = Rect::from_min_size(Pos2::ZERO, vec2(w as f32 / scale, h as f32 / scale));
    let mut textures = HashMap::new();
    let mut image = ColorImage::filled([w, h], Color32::BLACK);
    // 最初の数フレームは部品の大きさが決まる途中なので、落ち着いてから塗る
    const FRAMES: usize = 4;
    for i in 1..=FRAMES {
        let mut input = RawInput { screen_rect: Some(screen), time: Some(i as f64), ..Default::default() };
        input.viewports.entry(input.viewport_id).or_default().native_pixels_per_point = Some(scale);
        let out = ctx.run(input, &mut draw);
        for (id, delta) in out.textures_delta.set {
            update_texture(&mut textures, id, delta);
        }
        if i < FRAMES {
            continue;
        }
        for p in ctx.tessellate(out.shapes, out.pixels_per_point) {
            let Primitive::Mesh(mesh) = p.primitive else { continue };
            let Some(texture) = textures.get(&mesh.texture_id) else { continue };
            let c = p.clip_rect * out.pixels_per_point;
            let clip = [
                (c.min.x.round().max(0.0) as usize).min(w),
                (c.min.y.round().max(0.0) as usize).min(h),
                (c.max.x.round().max(0.0) as usize).min(w),
                (c.max.y.round().max(0.0) as usize).min(h),
            ];
            for t in mesh.indices.chunks_exact(3) {
                let v = [0, 1, 2].map(|k| {
                    let mut v = mesh.vertices[t[k] as usize];
                    v.pos = v.pos * out.pixels_per_point;
                    v
                });
                triangle(&mut image, clip, v, texture);
            }
        }
    }
    image
}

fn update_texture(textures: &mut HashMap<TextureId, ColorImage>, id: TextureId, delta: ImageDelta) {
    let ImageData::Color(new) = delta.image;
    match (delta.pos, textures.get_mut(&id)) {
        (Some([x, y]), Some(old)) => {
            for row in 0..new.height() {
                let to = (y + row) * old.width() + x;
                let from = row * new.width();
                old.pixels[to..to + new.width()].copy_from_slice(&new.pixels[from..from + new.width()]);
            }
        }
        _ => {
            textures.insert(id, (*new).clone());
        }
    }
}

type P = (f64, f64);

/// 辺abに対する点pの側。隣り合う三角形で共有する辺が必ず正負逆の同じ値になるよう、
/// 端点の順序を揃えて計算する(半透明の継ぎ目が二重に塗られたり抜けたりしない)。
fn side(a: P, b: P, p: P) -> f64 {
    let raw = |a: P, b: P| (b.0 - a.0) * (p.1 - a.1) - (b.1 - a.1) * (p.0 - a.0);
    if a <= b { raw(a, b) } else { -raw(b, a) }
}

fn triangle(image: &mut ColorImage, clip: [usize; 4], mut v: [Vertex; 3], texture: &ColorImage) {
    let at = |v: &Vertex| (v.pos.x as f64, v.pos.y as f64);
    let area = side(at(&v[0]), at(&v[1]), at(&v[2]));
    if area == 0.0 {
        return;
    }
    if area < 0.0 {
        v.swap(1, 2);
    }
    let area = area.abs();
    let p = [at(&v[0]), at(&v[1]), at(&v[2])];
    let bound = |f: fn(f64, f64) -> f64, k: fn(&P) -> f64| p.iter().map(k).reduce(f).unwrap();
    let x0 = (bound(f64::min, |p| p.0).floor().max(0.0) as usize).max(clip[0]);
    let y0 = (bound(f64::min, |p| p.1).floor().max(0.0) as usize).max(clip[1]);
    let x1 = (bound(f64::max, |p| p.0).ceil().max(0.0) as usize).min(clip[2]);
    let y1 = (bound(f64::max, |p| p.1).ceil().max(0.0) as usize).min(clip[3]);

    // 辺の真上の点は、上辺か左辺のときだけ自分のものとする
    let own = [(1, 2), (2, 0), (0, 1)].map(|(a, b): (usize, usize)| {
        let (dx, dy) = (p[b].0 - p[a].0, p[b].1 - p[a].1);
        dy < 0.0 || (dy == 0.0 && dx > 0.0)
    });
    let flat = v[0].color == v[1].color && v[1].color == v[2].color && v[0].uv == v[1].uv && v[1].uv == v[2].uv;
    let flat_color = flat.then(|| multiply(v[0].color.to_array().map(f32::from), sample(texture, v[0].uv)));
    let width = image.width();
    for y in y0..y1 {
        for x in x0..x1 {
            let q = (x as f64 + 0.5, y as f64 + 0.5);
            let e = [side(p[1], p[2], q), side(p[2], p[0], q), side(p[0], p[1], q)];
            if (0..3).any(|i| e[i] < 0.0 || (e[i] == 0.0 && !own[i])) {
                continue;
            }
            let src = flat_color.unwrap_or_else(|| {
                let k = e.map(|e| (e / area) as f32);
                let mix = |f: &dyn Fn(&Vertex) -> f32| f(&v[0]) * k[0] + f(&v[1]) * k[1] + f(&v[2]) * k[2];
                let color = [0, 1, 2, 3].map(|c| mix(&|v| v.color.to_array()[c] as f32));
                multiply(color, sample(texture, Pos2::new(mix(&|v| v.uv.x), mix(&|v| v.uv.y))))
            });
            // 色は乗算済みアルファなので、足し合わせるだけでよい
            let dst = &mut image.pixels[y * width + x];
            let keep = 1.0 - src[3] / 255.0;
            let d = dst.to_array();
            let c = [0, 1, 2].map(|i| (src[i] + d[i] as f32 * keep).round().clamp(0.0, 255.0) as u8);
            *dst = Color32::from_rgb(c[0], c[1], c[2]);
        }
    }
}

fn multiply(a: [f32; 4], b: [f32; 4]) -> [f32; 4] {
    [0, 1, 2, 3].map(|i| a[i] * b[i] / 255.0)
}

/// テクスチャの色を、周囲4点からなめらかに求める。
fn sample(t: &ColorImage, uv: Pos2) -> [f32; 4] {
    let (w, h) = (t.width(), t.height());
    let x = (uv.x * w as f32 - 0.5).clamp(0.0, (w - 1) as f32);
    let y = (uv.y * h as f32 - 0.5).clamp(0.0, (h - 1) as f32);
    let (x0, y0) = (x as usize, y as usize);
    let (fx, fy) = (x - x0 as f32, y - y0 as f32);
    let get = |x: usize, y: usize| t.pixels[y.min(h - 1) * w + x.min(w - 1)].to_array().map(f32::from);
    let (a, b, c, d) = (get(x0, y0), get(x0 + 1, y0), get(x0, y0 + 1), get(x0 + 1, y0 + 1));
    [0, 1, 2, 3].map(|i| (a[i] * (1.0 - fx) + b[i] * fx) * (1.0 - fy) + (c[i] * (1.0 - fx) + d[i] * fx) * fy)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adjoining_triangles_leave_no_seam() {
        let white = ColorImage::filled([1, 1], Color32::WHITE);
        let half = Color32::from_rgba_premultiplied(100, 0, 0, 128);
        let v = |x: f32, y: f32| Vertex { pos: Pos2::new(x, y), uv: Pos2::ZERO, color: half };
        let mut image = ColorImage::filled([40, 30], Color32::BLACK);
        // 斜めの線がちょうどピクセルの中心を通る正方形と、中途半端な位置の点で割った四角形
        for (o, m) in [((2.0, 2.0), (7.0, 7.0)), ((20.0, 3.0), (26.3, 9.7))] {
            let c = [v(o.0, o.1), v(o.0 + 10.0, o.1), v(o.0 + 10.0, o.1 + 10.0), v(o.0, o.1 + 10.0)];
            for i in 0..4 {
                triangle(&mut image, [0, 0, 40, 30], [c[i], c[(i + 1) % 4], v(m.0, m.1)], &white);
            }
        }
        let painted: Vec<_> = image.pixels.iter().filter(|p| **p != Color32::BLACK).collect();
        assert_eq!(painted.len(), 200, "抜けもはみ出しもない");
        assert!(painted.iter().all(|p| **p == Color32::from_rgb(100, 0, 0)), "二重に塗られない");
    }

    #[test]
    fn clips_and_samples_texture() {
        let mut texture = ColorImage::filled([2, 1], Color32::BLACK);
        texture.pixels[1] = Color32::WHITE;
        let v = |x: f32, y: f32, u: f32| Vertex { pos: Pos2::new(x, y), uv: Pos2::new(u, 0.5), color: Color32::WHITE };
        let mut image = ColorImage::filled([8, 2], Color32::RED);
        let c = [v(0.0, 0.0, 0.0), v(8.0, 0.0, 1.0), v(8.0, 2.0, 1.0), v(0.0, 2.0, 0.0)];
        triangle(&mut image, [0, 0, 8, 1], [c[0], c[1], c[2]], &texture);
        triangle(&mut image, [0, 0, 8, 1], [c[0], c[2], c[3]], &texture);
        assert_eq!(image.pixels[0], Color32::BLACK);
        assert_eq!(image.pixels[7], Color32::WHITE);
        assert!(image.pixels[8..].iter().all(|p| *p == Color32::RED), "範囲外は塗らない");
    }
}
