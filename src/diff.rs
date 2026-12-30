//! 2つのフォルダをくらべて、違うところを見つける。
//!
//! サイズと更新日時が同じなら、同じファイルとみなす(中身を読まないので速い)。
//! サイズは同じで日時だけ違うものは、中身を読んで確かめる。

use std::cmp::Ordering;
use std::collections::HashMap;
use std::fmt::Write;
use std::hash::{BuildHasher, Hash, Hasher, RandomState};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::time::{Duration, Instant};

use crate::content::{OPEN_COST, Reader};
use crate::fmt::{bytes, count};
use crate::folder::Folder;
use crate::report::json_string;
use crate::scan::Progress;
use crate::tree::{F_CLOUD, F_DENIED, F_LINK, NONE, Tree};
use crate::win;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum State {
    Same,
    Left,
    Right,
    Differs,
    /// 反対側の別の場所に同じものがある(移動か、名前の変更)。
    Moved,
    /// サイズは同じで日時が違い、中身を(まだ)確かめられていない。
    Unsure,
}

pub const STATES: [State; 6] = [State::Same, State::Left, State::Right, State::Differs, State::Moved, State::Unsure];

/// 左右を名前で突き合わせた1項目。片側にしかなければ、もう片方は NONE。
pub struct Node {
    pub left: u32,
    pub right: u32,
    pub parent: u32,
    first: u32,
    len: u32,
    state: State,
    /// 中にある項目(ファイルと空のフォルダ)の、状態ごとの数。
    pub counts: [u32; STATES.len()],
}

pub struct Diff {
    pub left: Arc<Folder>,
    pub right: Arc<Folder>,
    /// 親が必ず子より先に来る。先頭がルート。
    nodes: Vec<Node>,
    /// 移動した項目 → 反対側の項目。フォルダごとなら、いちばん上だけ。
    pub partner: HashMap<u32, u32>,
    /// 状態ごとの、ファイルの大きさの合計。
    pub sizes: [u64; STATES.len()],
}

/// 中身を読んで確かめる1組。
#[derive(Clone, Copy, Debug)]
pub struct Check {
    node: u32,
    left: u32,
    right: u32,
    size: u64,
    /// 移動や改名の相手(かもしれない)、右側にしかない項目。
    renamed: u32,
    /// 全体を読む。でなければ、ところどころだけ。
    pub all: bool,
}

/// 「2」が「10」より先に来る、エクスプローラーと同じような名前の順。
pub fn natural(a: &str, b: &str) -> Ordering {
    let (mut x, mut y) = (a.as_bytes(), b.as_bytes());
    let digits = |s: &[u8]| s.iter().take_while(|c| c.is_ascii_digit()).count();
    loop {
        let (p, q) = match (x.first(), y.first()) {
            (Some(p), Some(q)) => (p, q),
            // 数の頭の0だけが違う場合などに、別の名前を同じとみなさないように
            (None, None) => return a.cmp(b),
            (p, _) => return if p.is_none() { Ordering::Less } else { Ordering::Greater },
        };
        if p.is_ascii_digit() && q.is_ascii_digit() {
            let (n, m) = (digits(x), digits(y));
            let trim = |s: &'_ [u8]| s.iter().take_while(|c| **c == b'0').count();
            let (v, w) = (&x[trim(&x[..n])..n], &y[trim(&y[..m])..m]);
            match v.len().cmp(&w.len()).then_with(|| v.cmp(w)) {
                Ordering::Equal => (x, y) = (&x[n..], &y[m..]),
                other => return other,
            }
        } else if p != q {
            return p.cmp(q);
        } else {
            (x, y) = (&x[1..], &y[1..]);
        }
    }
}

/// (ファイルか, 小文字にした名前, 番号)。フォルダを先に、名前の順で並べる。
type Entry = (bool, String, u32);

fn entries(t: &Tree, i: u32) -> Vec<Entry> {
    if i == NONE {
        return vec![];
    }
    let key = |&c: &u32| (!t.node(c).is_dir() || t.node(c).is_link(), t.name(c).to_lowercase(), c);
    let mut v: Vec<Entry> = t.children(i).iter().map(key).collect();
    v.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| natural(&a.1, &b.1)));
    v
}

impl Diff {
    /// 突き合わせて、中身を読まないと分からないものを一緒に返す。
    pub fn new(left: Arc<Folder>, right: Arc<Folder>) -> (Self, Vec<Check>) {
        let top = Node { left: left.tree.root, right: right.tree.root, parent: NONE, first: 0, len: 0, state: State::Same, counts: [0; 6] };
        let mut d = Self { left, right, nodes: vec![top], partner: HashMap::new(), sizes: [0; 6] };
        let mut checks = Vec::new();
        let mut at = 0;
        while at < d.nodes.len() {
            let (l, r) = (d.nodes[at].left, d.nodes[at].right);
            d.nodes[at].state = d.judge(l, r);
            // 片側でも中身を見られないなら、くらべても「ない」ように見えるだけ
            let hidden = [(&d.left, l), (&d.right, r)].iter().any(|(f, i)| *i != NONE && f.tree.node(*i).has(F_DENIED));
            if hidden && l != NONE && r != NONE {
                d.nodes[at].state = State::Unsure;
            } else {
                d.push_children(at as u32, l, r);
            }
            if d.nodes[at].state == State::Unsure && !hidden {
                checks.extend(d.check(at as u32, l, r));
            }
            at += 1;
        }
        checks.extend(d.find_moves());
        d.recount();
        (d, checks)
    }

    fn judge(&self, l: u32, r: u32) -> State {
        if r == NONE {
            return State::Left;
        }
        if l == NONE {
            return State::Right;
        }
        let (a, b) = (self.left.tree.node(l), self.right.tree.node(r));
        if a.is_link() != b.is_link() || a.is_dir() != b.is_dir() {
            State::Differs
        } else if a.is_link() {
            State::Unsure
        } else if a.is_dir() {
            State::Same
        } else if a.size != b.size {
            State::Differs
        // USBメモリなどでは、更新日時が2秒きざみに丸められる
        } else if a.modified.abs_diff(b.modified) <= 2 || a.size == 0 {
            State::Same
        } else {
            State::Unsure
        }
    }

    fn push_children(&mut self, parent: u32, l: u32, r: u32) {
        let (a, b) = (entries(&self.left.tree, l), entries(&self.right.tree, r));
        let (mut i, mut j) = (0, 0);
        let first = self.nodes.len() as u32;
        loop {
            let order = match (a.get(i), b.get(j)) {
                (Some(x), Some(y)) => x.0.cmp(&y.0).then_with(|| natural(&x.1, &y.1)),
                (Some(_), None) => Ordering::Less,
                (None, Some(_)) => Ordering::Greater,
                (None, None) => break,
            };
            let take = |v: &[Entry], k: &mut usize, wanted: bool| {
                if !wanted {
                    return NONE;
                }
                *k += 1;
                v[*k - 1].2
            };
            let left = take(&a, &mut i, order.is_le());
            let right = take(&b, &mut j, order.is_ge());
            self.nodes.push(Node { left, right, parent, first: 0, len: 0, state: State::Same, counts: [0; 6] });
        }
        let len = self.nodes.len() as u32 - first;
        let n = &mut self.nodes[parent as usize];
        (n.first, n.len) = (first, len);
    }

    fn check(&self, node: u32, left: u32, right: u32) -> Option<Check> {
        let (a, b) = (self.left.tree.node(left), self.right.tree.node(right));
        let readable = !a.has(F_CLOUD) && !b.has(F_CLOUD);
        readable.then_some(Check { node, left, right, size: a.size, renamed: NONE, all: true })
    }

    /// 片側にしかないものどうしを突き合わせて、移動や名前の変更を見つける。
    /// 決め手が弱いものは、中身を確かめる組として返す。
    fn find_moves(&mut self) -> Vec<Check> {
        const UNKNOWN: u64 = u64::MAX;
        /// 同じようなものが多すぎると、どれがどれに移ったのか決められない。
        const MANY: usize = 50;
        // 中身の目印を下から順に作る。0 は空、UNKNOWN は中を見られないもの
        let mut mark = vec![0u64; self.nodes.len()];
        let seed = RandomState::new();
        let mut places: HashMap<u64, [Vec<u32>; 2]> = HashMap::new();
        for i in (0..self.nodes.len()).rev() {
            let Some((side, f, at)) = self.only_side(i as u32) else { continue };
            let n = f.tree.node(at);
            mark[i] = if n.has(F_LINK | F_DENIED) {
                UNKNOWN
            } else if !n.is_dir() {
                if n.size == 0 { 0 } else { seed.hash_one((n.size, n.modified)) | 1 }
            } else {
                let kids = self.children(i as u32);
                if kids.clone().any(|c| mark[c as usize] == UNKNOWN) {
                    UNKNOWN
                } else if n.size == 0 {
                    0
                } else {
                    let mut h = seed.build_hasher();
                    for c in kids {
                        (self.name(c).to_lowercase(), mark[c as usize]).hash(&mut h);
                    }
                    h.finish() | 1
                }
            };
            if mark[i] != 0 && mark[i] != UNKNOWN {
                places.entry(mark[i]).or_default()[side].push(i as u32);
            }
        }
        let mut checks = Vec::new();
        // 上から順に見るので、フォルダごと移ったものは中身より先に見つかる
        for i in 0..self.nodes.len() as u32 {
            let n = &self.nodes[i as usize];
            if n.right != NONE || n.state == State::Moved {
                continue;
            }
            let Some([a, b]) = places.get(&mark[i as usize]) else { continue };
            if b.is_empty() || a.len() > MANY || b.len() > MANY {
                continue;
            }
            let is_dir = self.is_dir(i);
            let free = |v: &[u32]| -> Vec<u32> {
                v.iter().copied().filter(|&k| self.nodes[k as usize].state != State::Moved && self.is_dir(k) == is_dir).collect()
            };
            let (a, b) = (free(a), free(b));
            let name = self.name(i).to_lowercase();
            let named = |v: &[u32]| -> Vec<u32> { v.iter().copied().filter(|&k| self.name(k).to_lowercase() == name).collect() };
            let (same_a, same_b) = (named(&a), named(&b));
            if let ([_], &[to]) = (&same_a[..], &same_b[..]) {
                self.pair(i, to);
            } else if let ([_], &[to]) = (&a[..], &b[..]) {
                let from = self.nodes[i as usize].left;
                if is_dir {
                    self.pair(i, to);
                } else if let Some(c) = self.check(i, from, self.nodes[to as usize].right) {
                    checks.push(Check { renamed: to, all: false, ..c });
                }
            }
        }
        checks
    }

    /// 片側にしかない項目なら、(0=左 1=右, フォルダ, 番号)。
    fn only_side(&self, i: u32) -> Option<(usize, &Folder, u32)> {
        match (self.nodes[i as usize].left, self.nodes[i as usize].right) {
            (l, NONE) => Some((0, &self.left, l)),
            (NONE, r) => Some((1, &self.right, r)),
            _ => None,
        }
    }

    fn pair(&mut self, from: u32, to: u32) {
        self.partner.insert(from, to);
        self.partner.insert(to, from);
        let mut stack = vec![from, to];
        while let Some(i) = stack.pop() {
            self.nodes[i as usize].state = State::Moved;
            stack.extend(self.children(i));
        }
    }

    fn recount(&mut self) {
        self.sizes = [0; 6];
        for n in &mut self.nodes {
            n.counts = [0; 6];
        }
        for i in (0..self.nodes.len()).rev() {
            if self.nodes[i].len == 0 {
                let s = self.nodes[i].state as usize;
                self.nodes[i].counts[s] = 1;
                self.sizes[s] += self.size(i as u32);
            }
            let (counts, parent) = (self.nodes[i].counts, self.nodes[i].parent);
            if parent != NONE {
                let p = &mut self.nodes[parent as usize].counts;
                (0..6).for_each(|k| p[k] += counts[k]);
            }
        }
    }

    fn size(&self, i: u32) -> u64 {
        let n = &self.nodes[i as usize];
        if n.left != NONE { self.left.tree.node(n.left).size } else { self.right.tree.node(n.right).size }
    }

    fn set(&mut self, i: u32, new: State) {
        let old = std::mem::replace(&mut self.nodes[i as usize].state, new) as usize;
        let size = self.size(i);
        self.sizes[old] -= size;
        self.sizes[new as usize] += size;
        let mut at = i;
        while at != NONE {
            let n = &mut self.nodes[at as usize];
            n.counts[old] -= 1;
            n.counts[new as usize] += 1;
            at = n.parent;
        }
    }

    /// 確かめた結果を反映する。`same` が None なら、読めなかった。
    pub fn settle(&mut self, c: Check, same: Option<bool>) {
        if c.renamed == NONE {
            self.set(c.node, match same {
                Some(true) => State::Same,
                Some(false) => State::Differs,
                None => State::Unsure,
            });
        } else {
            let moved = self.nodes[c.node as usize].state == State::Moved;
            if same == Some(true) && !moved {
                self.set(c.node, State::Moved);
                self.set(c.renamed, State::Moved);
                self.partner.insert(c.node, c.renamed);
                self.partner.insert(c.renamed, c.node);
            } else if same != Some(true) && moved {
                self.part(c.node, c.renamed);
                self.set(c.node, State::Left);
                self.set(c.renamed, State::Right);
            }
        }
    }

    /// 移動の組だったファイルを別々にする。フォルダごとの移動の中にあったなら、残りの組は1つずつに分ける。
    fn part(&mut self, from: u32, to: u32) {
        while self.partner.remove(&from).is_none() {
            let mut top = self.nodes[from as usize].parent;
            while !self.partner.contains_key(&top) {
                top = self.nodes[top as usize].parent;
            }
            let other = self.partner.remove(&top).unwrap();
            self.partner.remove(&other);
            for (a, b) in self.children(top).zip(self.children(other)) {
                self.partner.insert(a, b);
                self.partner.insert(b, a);
            }
        }
        self.partner.remove(&to);
    }

    /// サイズと日時で「同じ」「移動した」とみなしたものを、中身まで確かめるための組。
    pub fn doubts(&self) -> Vec<Check> {
        let same = (0..self.nodes.len() as u32).filter(|&i| self.node(i).len == 0 && self.node(i).state == State::Same);
        let mut pairs: Vec<_> = same.map(|i| (i, NONE)).collect();
        let mut moved: Vec<_> = self.partner.iter().map(|(&a, &b)| (a, b)).filter(|p| self.node(p.0).right == NONE).collect();
        while let Some((a, b)) = moved.pop() {
            pairs.push((a, b));
            moved.extend(self.children(a).zip(self.children(b)));
        }
        let files = pairs.into_iter().filter(|&(i, _)| !self.is_dir(i) && self.size(i) > 0);
        files
            .filter_map(|(i, to)| {
                let right = self.node(if to == NONE { i } else { to }).right;
                Some(Check { renamed: to, ..self.check(i, self.node(i).left, right)? })
            })
            .collect()
    }

    pub fn node(&self, i: u32) -> &Node {
        &self.nodes[i as usize]
    }
    pub fn children(&self, i: u32) -> std::ops::Range<u32> {
        let n = &self.nodes[i as usize];
        n.first..n.first + n.len
    }
    pub fn len(&self) -> usize {
        self.nodes.len()
    }
    pub fn is_dir(&self, i: u32) -> bool {
        let n = &self.nodes[i as usize];
        if n.left != NONE { self.left.tree.node(n.left).is_dir() } else { self.right.tree.node(n.right).is_dir() }
    }
    pub fn name(&self, i: u32) -> &str {
        let n = &self.nodes[i as usize];
        if n.left != NONE { self.left.tree.name(n.left) } else { self.right.tree.name(n.right) }
    }
    /// くらべたフォルダからの場所。
    pub fn relative(&self, i: u32) -> String {
        let n = &self.nodes[i as usize];
        if n.left != NONE { self.left.tree.relative(n.left) } else { self.right.tree.relative(n.right) }
    }
    /// 状態が1種類しかなければ、それ。
    pub fn state(&self, i: u32) -> Option<State> {
        let mut it = STATES.into_iter().filter(|&s| self.nodes[i as usize].counts[s as usize] > 0);
        it.next().filter(|_| it.next().is_none())
    }
    /// 全体での数。移動は左右で1組なので、1つと数える。
    pub fn total(&self, s: State) -> u32 {
        let n = self.nodes[0].counts[s as usize];
        if s == State::Moved { n / 2 } else { n }
    }
    pub fn identical(&self) -> bool {
        self.state(0) == Some(State::Same)
    }

    /// 違うところを、フォルダごと同じ状態ならまとめて、上から順に並べる。
    fn highlights(&self) -> Vec<(State, u32)> {
        let mut out = Vec::new();
        let mut stack = vec![0];
        while let Some(i) = stack.pop() {
            let n = self.node(i);
            match self.state(i) {
                Some(State::Same) => {}
                Some(s) if n.len == 0 || self.partner.contains_key(&i) => out.push((s, i)),
                Some(s @ (State::Left | State::Right)) if n.left == NONE || n.right == NONE => out.push((s, i)),
                _ => stack.extend(self.children(i).rev()),
            }
        }
        out
    }
}

/// 組を手分けして確かめる。結果は少しずつまとめて `found` に渡す。
pub fn verify(left: &Folder, right: &Folder, mut checks: Vec<Check>, progress: &Progress, found: &(dyn Fn(Vec<(Check, Option<bool>)>) + Sync)) {
    // 数の多い小さなものを先に片づけると、早く結果が落ち着く
    checks.sort_by_key(|c| c.size);
    progress.done.store(0, Relaxed);
    progress.total.store((checks.iter().map(|c| c.size + OPEN_COST).sum::<u64>()).max(1) as usize, Relaxed);
    let next = AtomicUsize::new(0);
    std::thread::scope(|s| {
        for _ in 0..left.readers().min(right.readers()).min(checks.len()) {
            s.spawn(|| {
                let mut reader = Reader::new();
                let (mut batch, mut since) = (Vec::new(), Instant::now());
                while let Some(&c) = checks.get(next.fetch_add(1, Relaxed)) {
                    let (a, b) = (left.real_path(c.left), right.real_path(c.right));
                    let read = std::cell::Cell::new(0);
                    let step = |n: u64| {
                        progress.done.fetch_add(n as usize, Relaxed);
                        read.set(read.get() + n);
                        !progress.is_cancelled()
                    };
                    let same = if left.tree.node(c.left).is_link() {
                        std::fs::read_link(&a).and_then(|x| Ok(x == std::fs::read_link(&b)?))
                    } else {
                        reader.same(&a, &b, c.size, c.all, step)
                    };
                    if progress.is_cancelled() {
                        return;
                    }
                    progress.done.fetch_add((c.size - read.get() + OPEN_COST) as usize, Relaxed);
                    batch.push((c, same.ok()));
                    if since.elapsed() > Duration::from_millis(100) {
                        found(std::mem::take(&mut batch));
                        since = Instant::now();
                    }
                }
                found(batch);
            });
        }
    });
}

/// 右と左の、新しいほう。
pub fn newer(a: u32, b: u32) -> Ordering {
    if a.abs_diff(b) <= 2 { Ordering::Equal } else { a.cmp(&b) }
}

pub fn label(s: State) -> &'static str {
    match s {
        State::Same => "同じ",
        State::Left => "左だけ",
        State::Right => "右だけ",
        State::Differs => "中身が違う",
        State::Moved => "移動・改名",
        State::Unsure => "未確認",
    }
}

/// 人に渡せる形のテキスト。
pub fn text(d: &Diff, when: u32) -> String {
    let (l, r) = (&d.left.tree, &d.right.tree);
    let mut out = String::new();
    let _ = writeln!(out, "左: {}\n右: {}\n（{} 調べ）\n", l.path(l.root), r.path(r.root), win::local_time(when));
    if d.identical() {
        let _ = writeln!(out, "左と右は同じです（{}件・{}）", count(d.total(State::Same) as u64), bytes(d.sizes[0]));
        return out;
    }
    let all = d.highlights();
    for s in [State::Left, State::Right, State::Differs, State::Moved, State::Unsure] {
        if d.total(s) == 0 {
            continue;
        }
        let _ = writeln!(out, "■ {}  {}件", label(s), count(d.total(s) as u64));
        for &(_, i) in all.iter().filter(|x| x.0 == s) {
            let n = d.node(i);
            let mut path = d.relative(i);
            if d.is_dir(i) {
                path.push('\\');
            }
            let info = match s {
                State::Moved if n.left == NONE => continue,
                State::Moved => format!("→ {}", d.partner.get(&i).map_or(String::new(), |&p| d.relative(p))),
                State::Left | State::Right if d.is_dir(i) => {
                    format!("（フォルダごと・{}件・{}）", count(n.counts[s as usize] as u64), bytes(d.size(i)))
                }
                State::Left | State::Right => format!("（{}）", bytes(d.size(i))),
                _ if d.is_dir(i) => "（中を見られないフォルダ）".into(),
                _ => {
                    let (a, b) = (l.node(n.left), r.node(n.right));
                    let mark = match newer(a.modified, b.modified) {
                        Ordering::Greater => "・左が新しい",
                        Ordering::Less => "・右が新しい",
                        Ordering::Equal => "",
                    };
                    let side = |x: &crate::tree::Node| format!("{} {}", bytes(x.size), win::local_time(x.modified));
                    format!("（左 {} / 右 {}{mark}）", side(a), side(b))
                }
            };
            let _ = writeln!(out, "  {path} {info}");
        }
        out.push('\n');
    }
    let _ = writeln!(out, "同じ  {}件", count(d.total(State::Same) as u64));
    out
}

pub fn json(d: &Diff, when: u32) -> String {
    let (l, r) = (&d.left.tree, &d.right.tree);
    let all = d.highlights();
    let list = |s: State| -> String {
        let items = all.iter().filter(|x| x.0 == s && !(s == State::Moved && d.node(x.1).left == NONE)).map(|&(_, i)| {
            let n = d.node(i);
            let kind = if d.is_dir(i) { "folder" } else { "file" };
            let mut o = format!("{{\"path\":{},\"type\":\"{kind}\"", json_string(&d.relative(i)));
            if let Some(&p) = d.partner.get(&i) {
                let _ = write!(o, ",\"moved_to\":{}", json_string(&d.relative(p)));
            }
            for (name, t, at) in [("left", l, n.left), ("right", r, n.right)] {
                if at != NONE {
                    let _ = write!(o, ",\"{name}\":{{\"size_bytes\":{}", t.node(at).size);
                    if t.node(at).modified > 0 {
                        let _ = write!(o, ",\"modified\":\"{}\"", win::utc_iso(t.node(at).modified));
                    }
                    o.push('}');
                }
            }
            o.push('}');
            o
        });
        items.collect::<Vec<_>>().join(",\n")
    };
    format!(
        "{{\"tool\":\"ssd-check\",\"version\":\"{}\",\"left\":{},\"right\":{},\"scanned_at\":\"{}\",\"identical\":{},\"same_count\":{},\
         \"left_only\":[\n{}\n],\"right_only\":[\n{}\n],\"different\":[\n{}\n],\"moved\":[\n{}\n],\"unverified\":[\n{}\n]}}\n",
        env!("CARGO_PKG_VERSION"),
        json_string(&l.path(l.root)),
        json_string(&r.path(r.root)),
        win::utc_iso(when),
        d.identical(),
        d.total(State::Same),
        list(State::Left),
        list(State::Right),
        list(State::Differs),
        list(State::Moved),
        list(State::Unsure),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::folder::tests::Temp;
    use std::sync::Mutex;

    pub fn compare(t: &Temp) -> Diff {
        let scan = |s| Arc::new(Folder::scan(&t.path(s), false, &Progress::default()).unwrap());
        let (mut d, checks) = Diff::new(scan("L"), scan("R"));
        run(&mut d, checks);
        d
    }

    fn run(d: &mut Diff, checks: Vec<Check>) {
        let p = Progress::default();
        let got = Mutex::new(vec![]);
        verify(&d.left, &d.right, checks, &p, &|v| got.lock().unwrap().extend(v));
        assert_eq!(p.done.load(Relaxed).max(1), p.total.load(Relaxed), "進み具合がちょうど100%で終わる");
        for (c, same) in got.into_inner().unwrap() {
            d.settle(c, same);
        }
        // 1つずつの更新と、数え直しが一致すること
        let before = (d.nodes[0].counts, d.sizes);
        d.recount();
        assert_eq!(before, (d.nodes[0].counts, d.sizes));
    }

    fn list(d: &Diff) -> Vec<String> {
        d.highlights().into_iter().map(|(s, i)| format!("{s:?} {}", d.relative(i))).collect()
    }

    #[test]
    fn natural_order() {
        let mut v = ["b", "a10", "a2", "a02", "a", "写真10", "写真9", "a2b"];
        v.sort_by(|a, b| natural(a, b));
        assert_eq!(v, ["a", "a02", "a2", "a2b", "a10", "b", "写真9", "写真10"]);
        assert_ne!(natural("01", "1"), Ordering::Equal);
    }

    #[test]
    fn finds_every_kind_of_difference() {
        let t = Temp::new("diff");
        const T: u64 = 1_700_000_000;
        for side in ["L", "R"] {
            t.put_at(&format!("{side}/同じ/a.txt"), "same", T);
            t.put_at(&format!("{side}/同じ/b.txt"), "same", T + if side == "R" { 2 } else { 0 });
            // 日時だけ違うものは中身を見る
            t.put_at(&format!("{side}/touched.txt"), "touched", T + if side == "R" { 500 } else { 0 });
            t.put_at(&format!("{side}/edited.txt"), format!("{side} edit"), T + if side == "R" { 500 } else { 0 });
        }
        t.put_at("L/grown.log", "1", T);
        t.put_at("R/GROWN.log", "12", T);
        t.put_at("L/old/x/1.txt", "one", T);
        t.put_at("L/old/2.txt", "two!", T);
        t.put_at("R/new only.txt", "new", T);
        std::fs::create_dir_all(t.0.join("L/から")).unwrap();
        let d = compare(&t);
        assert_eq!(
            list(&d),
            ["Left old", "Left から", "Differs edited.txt", "Differs grown.log", "Right new only.txt"],
        );
        assert_eq!((d.total(State::Same), d.total(State::Left), d.sizes[State::Left as usize]), (3, 3, 7));
        assert!(!d.identical());
        let s = text(&d, 0);
        assert!(s.contains("■ 左だけ  3件\n  old\\ （フォルダごと・2件・7 B）"), "{s}");
        assert!(s.contains("右が新しい"), "{s}");
        let j = json(&d, 0);
        assert!(j.contains(r#""identical":false,"same_count":3,"#) && j.contains(r#"{"path":"old","type":"folder","left":{"size_bytes":7"#), "{j}");
    }

    #[test]
    fn notices_moves_and_renames() {
        let t = Temp::new("moves");
        const T: u64 = 1_700_000_000;
        // フォルダごと別の名前に
        for (side, name) in [("L", "旅行"), ("R", "2025 旅行")] {
            t.put_at(&format!("{side}/{name}/a.jpg"), "aaa", T);
            t.put_at(&format!("{side}/{name}/sub/b.jpg"), "bbbb", T + 9);
        }
        // 別のフォルダへ
        t.put_at("L/memo.txt", "memo!", T);
        t.put_at("R/docs/memo.txt", "memo!", T);
        t.put_at("L/docs/keep.txt", "keep", T);
        t.put_at("R/docs/keep.txt", "keep", T);
        // 名前だけ変更
        t.put_at("L/draft.doc", "renamed", T + 5);
        t.put_at("R/final.doc", "renamed", T + 5);
        // サイズと日時がたまたま同じなだけの別物
        t.put_at("L/cat.png", "nyannyan", T + 7);
        t.put_at("R/dog.png", "wanwan!!", T + 7);
        let d = compare(&t);
        let mut got = list(&d);
        got.sort();
        assert_eq!(
            got,
            ["Left cat.png", r"Moved 2025 旅行", r"Moved docs\memo.txt", "Moved draft.doc", "Moved final.doc", "Moved memo.txt", "Moved 旅行", "Right dog.png"],
        );
        assert_eq!(d.total(State::Moved), 4, "旅行の2つ + memo + draft");
        let s = text(&d, 0);
        assert!(s.contains("  旅行\\ → 2025 旅行\n") && s.contains("  memo.txt → docs\\memo.txt\n"), "{s}");
        assert!(json(&d, 0).contains(r#""moved_to":"docs\\memo.txt""#));
    }

    #[test]
    fn identical_until_contents_are_read() {
        let t = Temp::new("doubt");
        const T: u64 = 1_700_000_000;
        t.put_at("L/a", "xxxx", T);
        t.put_at("R/a", "yyyy", T);
        t.put_at("L/b", "same", T);
        t.put_at("R/b", "same", T);
        let mut d = compare(&t);
        assert!(d.identical() && text(&d, 0).contains("左と右は同じです（2件・8 B）"));
        let doubts = d.doubts();
        run(&mut d, doubts);
        assert_eq!(list(&d), ["Differs a"]);
    }

    #[test]
    fn moved_files_are_read_too() {
        let t = Temp::new("doubt-moves");
        const T: u64 = 1_700_000_000;
        for (side, top) in [("L", "旧"), ("R", "新")] {
            for name in ["sub/ok.jpg", "sub/bad.jpg", "z/ok2.jpg"] {
                let broken = side == "R" && name.contains("bad");
                t.put_at(&format!("{side}/{top}/{name}"), if broken { "BROKEN" } else { name.get(..6).unwrap() }, T);
            }
        }
        t.put_at("L/memo", "memo", T);
        t.put_at("R/z/memo", "MEMO", T);
        let mut d = compare(&t);
        let mut got = list(&d);
        got.sort();
        assert_eq!(got, ["Moved memo", r"Moved z\memo", "Moved 新", "Moved 旧"], "日時とサイズだけなら、移動に見える");
        let doubts = d.doubts();
        assert_eq!(doubts.len(), 4);
        run(&mut d, doubts);
        let mut got = list(&d);
        got.sort();
        assert_eq!(
            got,
            [
                "Left memo", r"Left 旧\sub\bad.jpg", r"Moved 新\sub\ok.jpg", r"Moved 新\z", r"Moved 旧\sub\ok.jpg", r"Moved 旧\z", "Right z", r"Right 新\sub\bad.jpg",
            ],
        );
        let s = text(&d, 0);
        assert!(s.contains("  旧\\sub\\ok.jpg → 新\\sub\\ok.jpg\n") && s.contains("  旧\\z\\ → 新\\z\n"), "{s}");
        // もう一度確かめても変わらない
        let doubts = d.doubts();
        assert_eq!(doubts.len(), 2);
        run(&mut d, doubts);
        assert_eq!(d.total(State::Moved), 2);
    }

    #[test]
    fn unreadable_is_not_called_different() {
        use std::os::windows::fs::OpenOptionsExt;
        let t = Temp::new("unsure");
        t.put_at("L/a", "same", 1_700_000_000);
        t.put_at("R/a", "same", 1_600_000_000);
        let busy = std::fs::OpenOptions::new().read(true).share_mode(0).open(t.0.join("L/a")).unwrap();
        assert_eq!(list(&compare(&t)), ["Unsure a"]);
        drop(busy);
        assert!(compare(&t).identical());
    }
}
