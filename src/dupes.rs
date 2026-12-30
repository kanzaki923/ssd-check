//! 1つのフォルダの中から、中身が同じファイルを探す。
//!
//! 読む量をできるだけ減らすのが速さの決め手なので、
//! 大きさが同じもの → 3か所の指紋が同じもの → 全体の指紋が同じもの、と絞り込む。
//! 大きいものから順に調べるので、効果の大きい重複ほど先に見つかる。

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::fmt::Write;
use std::hash::{BuildHasher, RandomState};
use std::os::windows::fs::MetadataExt;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Condvar, Mutex};

use crate::content::{Digest, OPEN_COST, Reader, SMALL};
use crate::diff::natural;
use crate::fmt::{bytes, count};
use crate::folder::Folder;
use crate::ntfs::filetime_to_unix;
use crate::report::json_string;
use crate::scan::Progress;
use crate::tree::{F_ALIAS, F_CLOUD, F_DENIED, F_LINK, NONE};
use crate::win;

#[derive(Clone, Debug)]
pub struct Copy {
    pub node: u32,
    /// 作られた日時(UNIX秒)。フォルダでは0。
    pub created: u32,
    /// 同じ実体についている名前の数。
    pub links: u32,
}

/// 中身が同じもののまとまり。ファイルどうしか、フォルダどうし。
#[derive(Clone, Debug)]
pub struct Group {
    pub size: u64,
    pub is_dir: bool,
    pub copies: Vec<Copy>,
}

impl Group {
    /// 1つだけ残したときに空く量。
    pub fn extra(&self) -> u64 {
        self.size * (self.copies.len() as u64 - 1)
    }
}

/// 集計。フォルダごとにまとめて見せる場合も、数えるのは必ずファイル単位。
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct Totals {
    /// よけいにあるファイルの数と、その大きさの合計。
    pub files: usize,
    pub size: u64,
}

impl Totals {
    pub fn add(&mut self, g: &Group) {
        self.files += g.copies.len() - 1;
        self.size += g.extra();
    }
}

pub struct Report {
    /// 余分の大きい順。
    pub groups: Vec<Group>,
    pub totals: Totals,
    /// ほかのアプリが使用中などで、中身を確かめられなかったファイルの数。
    pub unreadable: usize,
}

/// 大きさが同じファイルのまとまり。全員の指紋がそろったら分類する。
struct Class {
    size: u64,
    nodes: Vec<u32>,
    marks: Mutex<Marks>,
}

struct Marks {
    left: usize,
    done: Vec<(Digest, Copy)>,
}

impl Class {
    fn new(size: u64, nodes: Vec<u32>) -> Self {
        let left = nodes.len();
        Self { size, nodes, marks: Mutex::new(Marks { left, done: Vec::with_capacity(left) }) }
    }
    /// 1つ分の結果を入れる。これで全員そろったら、同じものどうしに分けて返す。
    fn settle(&self, mark: Option<(Digest, Copy)>) -> Option<Vec<Vec<Copy>>> {
        let mut m = self.marks.lock().unwrap();
        m.done.extend(mark);
        m.left -= 1;
        if m.left > 0 {
            return None;
        }
        let mut done = std::mem::take(&mut m.done);
        done.sort_by(|a, b| a.0.cmp(&b.0));
        Some(done.chunk_by(|a, b| a.0 == b.0).map(|c| c.iter().map(|x| x.1.clone()).collect()).collect())
    }
}

enum Task {
    /// 3か所(小さければ全体)を読む。
    Sample(Arc<Class>, usize),
    /// 全体を読む。
    Whole(Arc<Class>, Copy),
}

struct Queue {
    state: Mutex<State>,
    wake: Condvar,
}

struct State {
    /// 次に調べる (まとまり, 何番目)。
    next: (usize, usize),
    whole: Vec<Task>,
    active: usize,
}

impl Queue {
    /// 次の仕事を取る。全体を読む仕事は、いま調べている大きさ以上のものなので先に片づける。
    fn pop(&self, classes: &[Arc<Class>]) -> Option<Task> {
        let mut s = self.state.lock().unwrap();
        loop {
            if let Some(t) = s.whole.pop() {
                s.active += 1;
                return Some(t);
            }
            let (c, i) = s.next;
            if let Some(class) = classes.get(c) {
                s.next = if i + 1 < class.nodes.len() { (c, i + 1) } else { (c + 1, 0) };
                s.active += 1;
                return Some(Task::Sample(class.clone(), i));
            }
            if s.active == 0 {
                return None;
            }
            s = self.wake.wait(s).unwrap();
        }
    }
    fn finish(&self, more: Vec<Task>) {
        let mut s = self.state.lock().unwrap();
        s.whole.extend(more);
        s.active -= 1;
        drop(s);
        self.wake.notify_all();
    }
}

/// 重複を探す。見つかるたびに `found` を呼び、最後にフォルダ単位でまとめた結果を返す。
/// 途中で中止されたら、それまでに見つかった分だけを返す。
pub fn search(folder: &Folder, progress: &Progress, found: &(dyn Fn(&Group) + Sync)) -> Report {
    let t = &folder.tree;
    let mut files: Vec<(u64, u32)> = t
        .order()
        .into_iter()
        .map(|i| (t.node(i).size, i))
        .filter(|&(size, i)| size > 0 && !t.node(i).is_dir() && !t.node(i).has(F_LINK | F_CLOUD | F_ALIAS))
        .collect();
    files.sort_by_key(|f| std::cmp::Reverse(f.0));
    let classes: Vec<Arc<Class>> = files
        .chunk_by(|a, b| a.0 == b.0)
        .filter(|c| c.len() > 1)
        .map(|c| Arc::new(Class::new(c[0].0, c.iter().map(|f| f.1).collect())))
        .collect();

    let cost = |size: u64| (size + OPEN_COST) as usize;
    progress.done.store(0, Relaxed);
    progress.total.store(classes.iter().map(|c| c.nodes.len() * cost(c.size)).sum::<usize>().max(1), Relaxed);
    // まとまりの全員が同じだった場合の、いちばん大きな見積もり。結果が出るたびに減らしていく
    let worst = |size: u64, n: usize| size.saturating_mul(n as u64 - 1);
    progress.rest.store(classes.iter().map(|c| worst(c.size, c.nodes.len())).sum(), Relaxed);
    let queue = Queue { state: Mutex::new(State { next: (0, 0), whole: vec![], active: 0 }), wake: Condvar::new() };
    let groups = Mutex::new(Vec::new());
    let unreadable = AtomicUsize::new(0);
    let advance = |n: usize| progress.done.fetch_add(n, Relaxed);

    let report = |size: u64, copies: Vec<Copy>| {
        // コピーすると作成日時は新しくなるので、いちばん古いものが元の可能性が高い
        let mut named: Vec<_> = copies.into_iter().map(|c| (t.relative(c.node), c)).collect();
        named.sort_by(|a, b| a.1.created.cmp(&b.1.created).then_with(|| natural(&a.0, &b.0)));
        let copies = named.into_iter().map(|n| n.1).collect();
        let g = Group { size, is_dir: false, copies };
        found(&g);
        groups.lock().unwrap().push(g);
    };
    let run = |reader: &mut Reader, task: Task| -> Vec<Task> {
        let mut more = Vec::new();
        match task {
            Task::Sample(class, i) => {
                let (node, size) = (class.nodes[i], class.size);
                let r = reader.sample(&folder.real_path(node), size);
                if r.is_err() {
                    unreadable.fetch_add(1, Relaxed);
                    advance(cost(size));
                }
                let mark = r.ok().map(|(d, info)| {
                    (d, Copy { node, created: filetime_to_unix(info.created), links: info.links })
                });
                let Some(sorted) = class.settle(mark) else { return more };
                let mut known = worst(size, class.nodes.len());
                for copies in sorted {
                    if copies.len() == 1 || size <= SMALL {
                        advance(copies.len() * cost(size));
                    }
                    if copies.len() == 1 {
                        continue;
                    }
                    if size <= SMALL {
                        report(size, copies);
                    } else {
                        advance(copies.len() * OPEN_COST as usize);
                        let next = Arc::new(Class::new(size, copies.iter().map(|c| c.node).collect()));
                        known -= worst(size, next.nodes.len());
                        more.extend(copies.into_iter().map(|c| Task::Whole(next.clone(), c)));
                    }
                }
                progress.rest.fetch_sub(known, Relaxed);
            }
            Task::Whole(class, copy) => {
                let read = Cell::new(0);
                let step = |n| {
                    advance(n as usize);
                    read.set(read.get() + n);
                    !progress.is_cancelled()
                };
                let r = reader.digest(&folder.real_path(copy.node), class.size, step);
                if r.is_err() && !progress.is_cancelled() {
                    unreadable.fetch_add(1, Relaxed);
                }
                advance((class.size - read.get()) as usize);
                let Some(sorted) = class.settle(r.ok().map(|d| (d, copy))) else { return more };
                for copies in sorted.into_iter().filter(|c| c.len() > 1) {
                    report(class.size, copies);
                }
                progress.rest.fetch_sub(worst(class.size, class.nodes.len()), Relaxed);
            }
        }
        more
    };
    std::thread::scope(|s| {
        for _ in 0..folder.readers() {
            s.spawn(|| {
                let mut reader = Reader::new();
                while let Some(task) = queue.pop(&classes) {
                    // 中止されたら、残りを空回しして終わらせる
                    let more = if progress.is_cancelled() { vec![] } else { run(&mut reader, task) };
                    queue.finish(more);
                }
            });
        }
    });

    let mut groups = groups.into_inner().unwrap();
    let mut totals = Totals::default();
    groups.iter().for_each(|g| totals.add(g));
    if !progress.is_cancelled() {
        groups = fold_folders(folder, groups);
    }
    sort(folder, &mut groups);
    Report { groups, totals, unreadable: unreadable.into_inner() }
}

fn sort(folder: &Folder, groups: &mut [Group]) {
    groups.sort_by_cached_key(|g| (std::cmp::Reverse(g.extra()), folder.tree.relative(g.copies[0].node)));
}

/// 中身が丸ごと同じフォルダを見つけて、1つのまとまりにする。
/// その中のファイルやフォルダは、改めて並べても同じことの繰り返しなので外す。
fn fold_folders(folder: &Folder, files: Vec<Group>) -> Vec<Group> {
    const EMPTY: u64 = 1;
    let t = &folder.tree;
    // 0 は「同じものが他にない」。それ以外は、値が同じなら中身も同じ
    let mut mark = vec![0u64; t.len()];
    for (k, g) in files.iter().enumerate() {
        g.copies.iter().for_each(|c| mark[c.node as usize] = k as u64 + 2);
    }
    let seed = RandomState::new();
    let order = t.order();
    let mut same: HashMap<u64, Vec<u32>> = HashMap::new();
    for &i in order.iter().rev() {
        let n = t.node(i);
        if n.has(F_LINK | F_CLOUD | F_ALIAS | F_DENIED) {
            continue;
        }
        if !n.is_dir() {
            if n.size == 0 {
                mark[i as usize] = EMPTY;
            }
            continue;
        }
        let mut kids: Vec<(String, bool, u64)> =
            t.children(i).iter().map(|&c| (t.name(c).to_lowercase(), t.node(c).is_dir(), mark[c as usize])).collect();
        if kids.iter().any(|k| k.2 == 0) {
            continue;
        }
        kids.sort_unstable();
        // ファイルの番号と重ならないように、いちばん上のビットを立てる
        let m = seed.hash_one(&kids) | 1 << 63;
        mark[i as usize] = m;
        // ファイル1つだけのフォルダは、そのファイルの行を見れば足りる
        if n.size > 0 && n.files > 1 {
            same.entry(m).or_default().push(i);
        }
    }
    same.retain(|_, v| v.len() > 1);
    // 全員の親が、それぞれ別の「丸ごと同じフォルダ」なら、親のほうだけ見せれば足りる
    let covered = |nodes: &mut dyn Iterator<Item = u32>| {
        let mut parents: Vec<u32> = nodes.map(|n| t.node(n).parent).collect();
        let total = parents.len();
        parents.sort_unstable();
        parents.dedup();
        let m = parents.first().and_then(|&p| mark.get(p as usize)).copied().unwrap_or(0);
        parents.len() == total && same.contains_key(&m) && parents.iter().all(|&p| mark.get(p as usize) == Some(&m))
    };
    let created = |n: u32| std::fs::metadata(folder.real_path(n)).map_or(0, |m| filetime_to_unix(m.creation_time()));
    let folders = same.values().filter(|v| !covered(&mut v.iter().copied())).map(|v| {
        let mut copies: Vec<Copy> = v.iter().map(|&node| Copy { node, created: created(node), links: 1 }).collect();
        // 分からないものが混ざっていたら、くらべようがない
        if copies.iter().any(|c| c.created == 0) {
            copies.iter_mut().for_each(|c| c.created = 0);
        }
        copies.sort_by_cached_key(|c| (c.created, t.relative(c.node)));
        Group { size: t.node(copies[0].node).size, is_dir: true, copies }
    });
    let folders: Vec<Group> = folders.collect();
    let rest = files.into_iter().filter(|g| !covered(&mut g.copies.iter().map(|c| c.node)));
    folders.into_iter().chain(rest).collect()
}

impl Report {
    /// 片づけたものを、結果から外す。
    pub fn forget(&mut self, folder: &Folder, removed: &[u32]) {
        let t = &folder.tree;
        let gone: HashSet<u32> = removed.iter().copied().collect();
        // 中のものが1つでも減ったフォルダは、もう「丸ごと同じ」ではない
        let mut touched = HashSet::new();
        for &n in removed {
            if !t.node(n).is_dir() && t.node(n).size > 0 {
                self.totals.files = self.totals.files.saturating_sub(1);
                self.totals.size = self.totals.size.saturating_sub(t.node(n).size);
            }
            let mut i = n;
            while i != NONE && touched.insert(i) {
                i = t.node(i).parent;
            }
        }
        let inside = |mut i: u32| {
            while i != NONE && !gone.contains(&i) {
                i = t.node(i).parent;
            }
            i != NONE
        };
        for g in &mut self.groups {
            g.copies.retain(|c| !inside(c.node) && !(g.is_dir && touched.contains(&c.node)));
        }
        self.groups.retain(|g| g.copies.len() > 1);
        sort(folder, &mut self.groups);
    }
}

/// クラウドにしかないので調べなかったファイルの数。
pub fn cloud_files(folder: &Folder) -> usize {
    folder.tree.order().into_iter().filter(|&i| folder.tree.node(i).has(F_CLOUD)).count()
}

/// 人に渡せる形のテキスト。
pub fn text(folder: &Folder, r: &Report, when: u32) -> String {
    let t = &folder.tree;
    let mut out = String::new();
    let _ = writeln!(out, "{} の重複（{} 調べ）", t.path(t.root), win::local_time(when));
    if r.groups.is_empty() {
        out += "重複はありません\n";
    } else {
        let _ = writeln!(out, "余分 {}・{}ファイル（1つずつ残した場合に空く量）", bytes(r.totals.size), count(r.totals.files as u64));
    }
    for g in &r.groups {
        let what = if g.is_dir { "フォルダごと同じ・" } else { "" };
        let _ = writeln!(out, "\n余分 {}（{what}{} × {}個）", bytes(g.extra()), bytes(g.size), g.copies.len());
        for c in &g.copies {
            let _ = writeln!(out, "  {}{}", t.path(c.node), if g.is_dir { "\\" } else { "" });
        }
    }
    out
}

pub fn json(folder: &Folder, r: &Report, when: u32) -> String {
    let t = &folder.tree;
    let groups: Vec<String> = r
        .groups
        .iter()
        .map(|g| {
            let paths: Vec<String> = g.copies.iter().map(|c| json_string(&t.path(c.node))).collect();
            format!(
                "{{\"type\":\"{}\",\"size_bytes\":{},\"extra_bytes\":{},\"paths\":[{}]}}",
                if g.is_dir { "folder" } else { "file" },
                g.size,
                g.extra(),
                paths.join(",")
            )
        })
        .collect();
    format!(
        "{{\"tool\":\"ssd-check\",\"version\":\"{}\",\"folder\":{},\"scanned_at\":\"{}\",\"extra_files\":{},\"extra_bytes\":{},\
         \"unreadable_files\":{},\"unreadable_folders\":{},\"cloud_only_files\":{},\"duplicates\":[\n{}\n]}}\n",
        env!("CARGO_PKG_VERSION"),
        json_string(&t.path(t.root)),
        win::utc_iso(when),
        r.totals.files,
        r.totals.size,
        r.unreadable,
        folder.denied,
        cloud_files(folder),
        groups.join(",\n")
    )
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::folder::tests::Temp;

    /// 見本の画像用。大きさが同じなら中身も同じ、ということにする。
    pub fn by_size(folder: &Folder) -> Report {
        let mut same: HashMap<u64, Vec<Copy>> = HashMap::new();
        let mut stack = vec![folder.tree.root];
        while let Some(i) = stack.pop() {
            let n = folder.tree.node(i);
            if n.is_dir() {
                stack.extend(folder.tree.children(i));
            } else {
                same.entry(n.size).or_default().push(Copy { node: i, created: n.modified, links: 1 });
            }
        }
        let mut groups: Vec<_> = same.into_iter().map(|(size, copies)| Group { size, is_dir: false, copies }).collect();
        groups.retain(|g| g.copies.len() > 1);
        groups.iter_mut().for_each(|g| g.copies.sort_by_key(|c| c.created));
        let mut totals = Totals::default();
        groups.iter().for_each(|g| totals.add(g));
        groups = fold_folders(folder, groups);
        groups.sort_by_key(|g| std::cmp::Reverse(g.extra()));
        Report { groups, totals, unreadable: 0 }
    }

    fn find(t: &Temp) -> (Vec<String>, Report, usize) {
        let f = Folder::scan(&t.path(""), true, &Progress::default()).unwrap();
        let streamed = AtomicUsize::new(0);
        let p = Progress::default();
        let r = search(&f, &p, &|_| {
            streamed.fetch_add(1, Relaxed);
        });
        assert_eq!(p.done.load(Relaxed).max(1), p.total.load(Relaxed), "進み具合がちょうど100%で終わる");
        assert_eq!(p.rest.load(Relaxed), 0);
        let show = |g: &Group| {
            let mut v: Vec<String> = g.copies.iter().map(|c| f.tree.relative(c.node)).collect();
            v.sort();
            v.join(" = ")
        };
        (r.groups.iter().map(show).collect(), r, streamed.into_inner())
    }

    #[test]
    fn finds_same_contents_and_nothing_else() {
        let t = Temp::new("dupes");
        let big: Vec<u8> = (0..400_000u32).map(|i| (i % 253) as u8).collect();
        let mut near = big.clone();
        near[100_000] ^= 1; // 3か所の指紋では見分けられない違い
        t.put("a/big.bin", &big);
        t.put("b/copy of big.bin", &big);
        t.put("b/near.bin", &near);
        t.put("a/note.txt", "hello");
        t.put("b/c/memo.txt", "hello");
        t.put("b/c/other.txt", "world");
        t.put("x/third.txt", "hello");
        t.put("empty1", "");
        t.put("empty2", "");
        std::fs::hard_link(t.0.join("a/big.bin"), t.0.join("a/link.bin")).unwrap();
        let (names, r, streamed) = find(&t);
        assert_eq!(names.len(), 2, "{names:?}");
        assert!(names[0].ends_with(r"= b\copy of big.bin") && names[0].starts_with(r"a\"), "ハードリンクは数えない: {names:?}");
        assert_eq!(names[1], r"a\note.txt = b\c\memo.txt = x\third.txt");
        assert_eq!(r.totals, Totals { files: 3, size: 400_010 });
        assert_eq!((streamed, r.unreadable), (2, 0));
        assert!(r.groups[0].copies.iter().any(|c| c.links == 2));
    }

    #[test]
    fn folds_identical_folders() {
        let t = Temp::new("fold");
        for top in ["写真", "写真 - コピー"] {
            t.put(&format!("{top}/2025/a.jpg"), "aaaa");
            t.put(&format!("{top}/2025/b.jpg"), "bbbbbb");
            t.put(&format!("{top}/readme.txt"), "");
        }
        t.put("別の場所/a.jpg", "aaaa");
        t.put("半分/2025/a.jpg", "aaaa");
        let (names, r, _) = find(&t);
        // フォルダは1行にまとまり、外にもコピーがあるものだけが別に残る
        assert_eq!(
            names,
            [r"写真 - コピー\2025\a.jpg = 写真\2025\a.jpg = 別の場所\a.jpg = 半分\2025\a.jpg", "写真 = 写真 - コピー"]
        );
        assert!(r.groups[1].is_dir && r.groups[1].size == 10);
        assert_eq!(r.totals, Totals { files: 4, size: 18 }, "二重に数えない");
    }

    #[test]
    fn unreadable_and_cancelled() {
        use std::os::windows::fs::OpenOptionsExt;
        let t = Temp::new("busy");
        t.put("a", "same");
        t.put("b", "same");
        let busy = std::fs::OpenOptions::new().read(true).share_mode(0).open(t.0.join("b")).unwrap();
        let (names, r, _) = find(&t);
        assert_eq!((names.len(), r.unreadable), (0, 1));
        drop(busy);
        let f = Folder::scan(&t.path(""), true, &Progress::default()).unwrap();
        let p = Progress::default();
        p.cancel();
        assert!(search(&f, &p, &|_| {}).groups.is_empty());
    }

    #[test]
    fn reports() {
        let t = Temp::new("dupes-report");
        t.put("a/x.txt", "same");
        t.put("x.txt", "same");
        let f = Folder::scan(&t.path(""), true, &Progress::default()).unwrap();
        let r = search(&f, &Progress::default(), &|_| {});
        let s = text(&f, &r, 0);
        assert!(s.contains("余分 4 B・1ファイル") && s.contains("余分 4 B（4 B × 2個）\n") && s.contains("\\a\\x.txt\n"), "{s}");
        let j = json(&f, &r, 0);
        assert!(j.contains(r#""duplicates":[
{"type":"file","size_bytes":4,"extra_bytes":4,"paths":["#), "{j}");
    }
}
