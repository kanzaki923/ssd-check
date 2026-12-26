//! アプリのアイコン。画像ファイルは持たず、必要な大きさで描く。
//!
//! exeへの埋め込み(build.rs)と、ウィンドウのアイコンの両方で使う。

/// 角の丸い四角形。
struct Block {
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
    radius: f32,
    /// 上端と下端の色。
    colors: [[f32; 3]; 2],
}

impl Block {
    fn contains(&self, x: f32, y: f32) -> bool {
        let dx = (self.x0 + self.radius - x).max(x - (self.x1 - self.radius)).max(0.0);
        let dy = (self.y0 + self.radius - y).max(y - (self.y1 - self.radius)).max(0.0);
        dx * dx + dy * dy <= self.radius * self.radius
    }
}

/// `n`×`n` のRGBA(乗算していないアルファ)。
pub fn draw(n: u32) -> Vec<u8> {
    let s = n as f32;
    // 小さくてもぼやけないよう、境目は必ずピクセルの切れ目に合わせる
    let px = |ratio: f32| (s * ratio).round();
    let pad = px(0.14).max(2.0);
    let gap = px(0.045).max(1.0);
    let (a, b) = (pad, s - pad);
    let split_x = a + ((b - a) * 0.54).round();
    let split_y = a + ((b - a) * 0.40).round();
    let r = s * 0.035;
    let block = |x0, y0, x1, y1, radius, colors| Block { x0, y0, x1, y1, radius, colors };
    let blocks = [
        block(0.0, 0.0, s, s, s * 0.2, [[38.0, 44.0, 54.0], [20.0, 23.0, 29.0]]),
        // いちばん容量を使っているもの
        block(a, a, split_x, b, r, [[255.0, 190.0, 64.0], [247.0, 150.0, 30.0]]),
        block(split_x + gap, a, b, split_y, r, [[158.0, 203.0, 250.0], [134.0, 188.0, 246.0]]),
        block(split_x + gap, split_y + gap, b, b, r, [[62.0, 150.0, 244.0], [36.0, 112.0, 214.0]]),
    ];
    const SUB: u32 = 8;
    let mut out = Vec::with_capacity((n * n * 4) as usize);
    for y in 0..n {
        for x in 0..n {
            let (mut sum, mut hits) = ([0.0f32; 3], 0.0f32);
            for i in 0..SUB * SUB {
                let at = |v: u32, k: u32| v as f32 + (k as f32 + 0.5) / SUB as f32;
                let (sx, sy) = (at(x, i % SUB), at(y, i / SUB));
                if let Some(b) = blocks.iter().rev().find(|b| b.contains(sx, sy)) {
                    let t = (sy - b.y0) / (b.y1 - b.y0);
                    for c in 0..3 {
                        sum[c] += b.colors[0][c] * (1.0 - t) + b.colors[1][c] * t;
                    }
                    hits += 1.0;
                }
            }
            out.extend(sum.map(|v| (v / hits.max(1.0)).round() as u8));
            out.push((hits * 255.0 / (SUB * SUB) as f32).round() as u8);
        }
    }
    out
}
