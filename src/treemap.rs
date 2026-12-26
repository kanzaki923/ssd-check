//! ツリーマップの配置計算(squarified treemap)。描画はしない。

use eframe::egui::{Rect, pos2, vec2};

use crate::tree::Tree;

pub const HEADER: f32 = 19.0;
const GAP: f32 = 2.0;
/// これより小さい面積(px²)になるものは描かない。
const MIN_AREA: f64 = 24.0;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    /// 見出しつきで中身を並べるフォルダ。
    Group,
    /// 中身を省略したフォルダ。
    Folder,
    File,
}

pub struct Cell {
    pub rect: Rect,
    pub node: u32,
    /// 1から始まる深さ。
    pub depth: u8,
    pub kind: Kind,
}

/// `root` の中身を `area` に敷き詰める。親は必ず子より前に並ぶ。
pub fn layout(t: &Tree, root: u32, area: Rect, max_depth: u8) -> Vec<Cell> {
    let mut out = Vec::new();
    fill(t, root, area, 1, max_depth, &mut out);
    out
}

fn fill(t: &Tree, dir: u32, area: Rect, depth: u8, max_depth: u8, out: &mut Vec<Cell>) {
    let items: Vec<(u32, u64)> = t.children(dir).iter().map(|&c| (c, t.node(c).size)).collect();
    squarify(&items, area, &mut |node, rect| {
        let rect = rect.shrink(GAP / 2.0);
        if rect.width() < 2.0 || rect.height() < 2.0 {
            return;
        }
        let nestable = depth < max_depth && rect.width() >= 56.0 && rect.height() >= HEADER + 18.0;
        let kind = match t.node(node).is_dir() {
            false => Kind::File,
            true if nestable && !t.children(node).is_empty() => Kind::Group,
            true => Kind::Folder,
        };
        out.push(Cell { rect, node, depth, kind });
        if kind == Kind::Group {
            fill(t, node, group_inner(rect), depth + 1, max_depth, out);
        }
    });
}

/// 見出しと枠を除いた、中身を並べる範囲。
pub fn group_inner(r: Rect) -> Rect {
    Rect::from_min_max(pos2(r.min.x + 2.0, r.min.y + HEADER), r.max - vec2(2.0, 2.0))
}

/// 大きい順に並んだ `items` を、なるべく正方形に近い形で敷き詰める。
fn squarify(items: &[(u32, u64)], area: Rect, place: &mut impl FnMut(u32, Rect)) {
    let total: f64 = items.iter().map(|i| i.1 as f64).sum();
    if total <= 0.0 || area.width() <= 0.0 || area.height() <= 0.0 {
        return;
    }
    let scale = area.width() as f64 * area.height() as f64 / total;
    let (mut x, mut y) = (area.min.x as f64, area.min.y as f64);
    let (mut w, mut h) = (area.width() as f64, area.height() as f64);
    let mut i = 0;
    while i < items.len() && items[i].1 as f64 * scale >= MIN_AREA {
        let side = w.min(h);
        let worst = |sum: f64, biggest: f64, smallest: f64| {
            let (s2, side2) = (sum * sum, side * side);
            (side2 * biggest / s2).max(s2 / (side2 * smallest))
        };
        let biggest = items[i].1 as f64 * scale;
        let (mut sum, mut end) = (biggest, i + 1);
        while end < items.len() {
            let a = items[end].1 as f64 * scale;
            if a <= 0.0 || worst(sum + a, biggest, a) > worst(sum, biggest, items[end - 1].1 as f64 * scale) {
                break;
            }
            sum += a;
            end += 1;
        }
        // 短い辺に沿って1列ぶん並べる
        let thick = sum / side;
        let mut along = 0.0;
        for &(node, size) in &items[i..end] {
            let len = size as f64 * scale / thick;
            let (px, py, pw, ph) =
                if w >= h { (x, y + along, thick, len) } else { (x + along, y, len, thick) };
            place(
                node,
                Rect::from_min_size(pos2(px as f32, py as f32), vec2(pw as f32, ph as f32)),
            );
            along += len;
        }
        if w >= h {
            x += thick;
            w -= thick;
        } else {
            y += thick;
            h -= thick;
        }
        i = end;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn area_is_proportional_and_inside() {
        let items = [(0, 600u64), (1, 300), (2, 60), (3, 40), (4, 0)];
        let area = Rect::from_min_size(pos2(10.0, 20.0), vec2(400.0, 250.0));
        let mut got = Vec::new();
        squarify(&items, area, &mut |n, r| got.push((n, r)));
        assert_eq!(got.len(), 4, "0バイトは描かない");
        for &(n, r) in &got {
            let want = items[n as usize].1 as f32 * 100.0;
            assert!((r.area() - want).abs() < want * 0.01, "{n}: {} != {want}", r.area());
            assert!(area.expand(0.1).contains_rect(r));
        }
        for (i, a) in got.iter().enumerate() {
            for b in &got[i + 1..] {
                let o = a.1.intersect(b.1);
                assert!(o.width() < 0.1 || o.height() < 0.1, "重ならない");
            }
        }
    }
}
