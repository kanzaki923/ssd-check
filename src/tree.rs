//! スキャン結果をフォルダツリーに組み立てて、サイズを集計する。

pub const NONE: u32 = u32::MAX;
pub const F_DIR: u8 = 1;
/// ジャンクションやシンボリックリンクなど。中身は実体側で数えるのでここでは0になる。
pub const F_LINK: u8 = 2;
/// 実体がクラウドにしかないファイル。読むとダウンロードが始まってしまう。
pub const F_CLOUD: u8 = 4;
/// 中身を一覧できなかったフォルダ。
pub const F_DENIED: u8 = 8;
/// ハードリンクの2つ目以降の名前。実体は別の場所で数えている。
pub const F_ALIAS: u8 = 16;

/// スキャナが出す1件分。`id` はスキャナ内で一意な番号(MFTならレコード番号)。
pub struct Raw {
    pub id: u32,
    pub parent: u32,
    pub size: u64,
    pub modified: u32,
    pub name_off: u32,
    pub name_len: u16,
    pub flags: u8,
}

/// ワーカースレッド1本分の出力。
#[derive(Default)]
pub struct Batch {
    pub raws: Vec<Raw>,
    pub names: Vec<u8>,
}

/// 名前に使われると困る文字を � にする。
///
/// ディスクを直接読むので、Windowsでは付けられないはずの名前も来うる(細工されたドライブなど)。
/// 区切り文字は別の場所を指すパスに、制御文字は端末への命令や偽の改行に、
/// 文字の向きを変える記号は拡張子の偽装に使えてしまう。
pub fn clean(c: char) -> char {
    match c {
        '\\' | '/' | ':' | '"' => char::REPLACEMENT_CHARACTER,
        '\u{61c}' | '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}' => {
            char::REPLACEMENT_CHARACTER
        }
        c if c.is_control() => char::REPLACEMENT_CHARACTER,
        c => c,
    }
}

impl Batch {
    /// UTF-16の名前をUTF-8にして溜め、(位置, 長さ) を返す。危ない文字は `clean` で置き換える。
    pub fn push_name(&mut self, utf16: impl Iterator<Item = u16>) -> (u32, u16) {
        let start = self.names.len();
        for c in char::decode_utf16(utf16) {
            let c = clean(c.unwrap_or(char::REPLACEMENT_CHARACTER));
            self.names.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes());
        }
        (start as u32, (self.names.len() - start) as u16)
    }
}

pub struct Node {
    /// フォルダなら配下すべての合計(ディスク上の実占有バイト)。
    pub size: u64,
    pub parent: u32,
    /// 配下のファイル数。
    pub files: u32,
    /// 配下で一番新しい更新日時(UNIX秒)。0は不明。
    pub modified: u32,
    child_start: u32,
    child_len: u32,
    name_off: u32,
    name_len: u16,
    pub flags: u8,
}

impl Node {
    pub fn is_dir(&self) -> bool {
        self.flags & F_DIR != 0
    }
    pub fn is_link(&self) -> bool {
        self.flags & F_LINK != 0
    }
    pub fn has(&self, flags: u8) -> bool {
        self.flags & flags != 0
    }
}

pub struct Tree {
    nodes: Vec<Node>,
    /// 各フォルダの子を、サイズの大きい順に並べたもの。
    children: Vec<u32>,
    names: Vec<u8>,
    pub root: u32,
}

impl Tree {
    /// `root_id` は一番上のフォルダのid、`id_space` はidの上限(未満)。
    pub fn build(batches: Vec<Batch>, root_id: u32, id_space: usize, root_name: &str) -> Tree {
        let total: usize = batches.iter().map(|b| b.raws.len()).sum();
        let mut nodes: Vec<Node> = Vec::with_capacity(total + 2);
        let mut names = Vec::with_capacity(batches.iter().map(|b| b.names.len()).sum::<usize>() + 64);
        let mut index = vec![NONE; id_space];

        for b in batches {
            let base = names.len() as u32;
            names.extend_from_slice(&b.names);
            for r in b.raws {
                index[r.id as usize] = nodes.len() as u32;
                nodes.push(Node {
                    size: r.size,
                    parent: r.parent,
                    files: (r.flags & F_DIR == 0) as u32,
                    // フォルダ自身の更新日時は中身の新しさを表さないので使わない
                    modified: if r.flags & F_DIR == 0 { r.modified } else { 0 },
                    child_start: 0,
                    child_len: 0,
                    name_off: base + r.name_off,
                    name_len: r.name_len,
                    flags: r.flags,
                });
            }
        }

        let mut add_dir = |nodes: &mut Vec<Node>, name: &str, parent: u32| {
            let name_off = names.len() as u32;
            names.extend_from_slice(name.as_bytes());
            nodes.push(Node {
                size: 0,
                parent,
                files: 0,
                modified: 0,
                child_start: 0,
                child_len: 0,
                name_off,
                name_len: name.len() as u16,
                flags: F_DIR,
            });
            nodes.len() as u32 - 1
        };

        // ルートには表示用の名前("C:"など)を付け直す
        let named = add_dir(&mut nodes, root_name, NONE);
        let root = match index.get(root_id as usize) {
            Some(&i) if i != NONE => {
                let n = nodes.pop().unwrap();
                nodes[i as usize].name_off = n.name_off;
                nodes[i as usize].name_len = n.name_len;
                i
            }
            _ => named,
        };
        // フォルダ走査ではルート自身の項目がないので、直下の項目がここを親と認識できるようにする
        if let Some(slot) = index.get_mut(root_id as usize) {
            *slot = root;
        }

        // 親をid→添字に変換。親が見つからないものは1か所にまとめる
        let mut orphans = NONE;
        for i in 0..nodes.len() {
            if i as u32 == root {
                nodes[i].parent = NONE;
                continue;
            }
            let p = index.get(nodes[i].parent as usize).copied().unwrap_or(NONE);
            nodes[i].parent = if p != NONE && nodes[p as usize].is_dir() {
                p
            } else {
                if orphans == NONE {
                    orphans = add_dir(&mut nodes, "(場所を特定できなかったファイル)", root);
                }
                orphans
            };
        }

        // 子リスト(親ごとに連続した区間)を作る
        for i in 0..nodes.len() {
            let p = nodes[i].parent;
            if p != NONE {
                nodes[p as usize].child_len += 1;
            }
        }
        let mut start = 0;
        for n in &mut nodes {
            n.child_start = start;
            start += n.child_len;
        }
        let mut children = vec![0u32; start as usize];
        let mut cursor: Vec<u32> = nodes.iter().map(|n| n.child_start).collect();
        for (i, n) in nodes.iter().enumerate() {
            if n.parent != NONE {
                let c = &mut cursor[n.parent as usize];
                children[*c as usize] = i as u32;
                *c += 1;
            }
        }

        // 上から順に並べ、逆順にたどって下から合計する(再帰なしなので深くても安全)
        let mut order = Vec::with_capacity(nodes.len());
        order.push(root);
        let mut head = 0;
        while head < order.len() {
            let n = &nodes[order[head] as usize];
            let range = n.child_start as usize..(n.child_start + n.child_len) as usize;
            order.extend_from_slice(&children[range]);
            head += 1;
        }
        for &i in order.iter().rev() {
            let (size, files, modified, parent) = {
                let n = &nodes[i as usize];
                (n.size, n.files, n.modified, n.parent)
            };
            if parent != NONE {
                let p = &mut nodes[parent as usize];
                p.size = p.size.saturating_add(size);
                p.files = p.files.saturating_add(files);
                p.modified = p.modified.max(modified);
            }
        }

        sort_children(&nodes, &mut children);
        Tree { nodes, children, names, root }
    }

    pub fn len(&self) -> usize {
        self.nodes.len()
    }
    pub fn node(&self, i: u32) -> &Node {
        &self.nodes[i as usize]
    }
    pub fn name(&self, i: u32) -> &str {
        let n = self.node(i);
        let off = n.name_off as usize;
        std::str::from_utf8(&self.names[off..off + n.name_len as usize]).unwrap_or("?")
    }
    /// 子をサイズの大きい順で返す。
    pub fn children(&self, i: u32) -> &[u32] {
        let n = self.node(i);
        &self.children[n.child_start as usize..(n.child_start + n.child_len) as usize]
    }
    /// ルートから `i` までの並び(両端を含む)。
    pub fn ancestry(&self, i: u32) -> Vec<u32> {
        let mut v = vec![i];
        let mut cur = self.node(i).parent;
        while cur != NONE {
            v.push(cur);
            cur = self.node(cur).parent;
        }
        v.reverse();
        v
    }
    /// "C:\Users\..." 形式のフルパス。
    pub fn path(&self, i: u32) -> String {
        let chain = self.ancestry(i);
        let mut s: String =
            chain.iter().map(|&n| self.name(n)).collect::<Vec<_>>().join("\\");
        if chain.len() == 1 && s.ends_with(':') {
            s.push('\\');
        }
        s
    }
    /// ルートを除いた "Users\me\a.txt" 形式の場所。
    pub fn relative(&self, i: u32) -> String {
        self.ancestry(i)[1..].iter().map(|&n| self.name(n)).collect::<Vec<_>>().join("\\")
    }
    /// 親が必ず子より先に来る並び。
    pub fn order(&self) -> Vec<u32> {
        let mut v = vec![self.root];
        let mut head = 0;
        while head < v.len() {
            v.extend_from_slice(self.children(v[head]));
            head += 1;
        }
        v
    }
    /// 人が入力したフォルダ名の並びで探す。Windowsの流儀に合わせ、大文字と小文字は区別しない。
    pub fn find_typed(&self, names: &[String]) -> Option<u32> {
        names.iter().try_fold(self.root, |cur, name| {
            let kids = self.children(cur);
            let lower = name.to_lowercase();
            kids.iter()
                .find(|&&c| self.name(c) == name)
                .or_else(|| kids.iter().find(|&&c| self.name(c).to_lowercase() == lower))
                .copied()
        })
    }
    /// ルートからの名前の並びでノードを探す(再スキャン後に表示位置を復元するため)。
    pub fn find(&self, names: &[String]) -> Option<u32> {
        names.iter().skip(1).try_fold(self.root, |cur, name| {
            self.children(cur).iter().copied().find(|&c| self.name(c) == name)
        })
    }
}

/// 親ごとの区間は重ならないので、区間の境目で分割して並列にソートする。
fn sort_children(nodes: &[Node], children: &mut [u32]) {
    let threads = std::thread::available_parallelism().map_or(4, |n| n.get()).min(8);
    let per = nodes.len().div_ceil(threads).max(1);
    std::thread::scope(|s| {
        let mut rest = children;
        for group in nodes.chunks(per) {
            let len: usize = group.iter().map(|n| n.child_len as usize).sum();
            let (mut mine, tail) = std::mem::take(&mut rest).split_at_mut(len);
            rest = tail;
            s.spawn(move || {
                for n in group {
                    let (range, tail) = std::mem::take(&mut mine).split_at_mut(n.child_len as usize);
                    mine = tail;
                    range.sort_unstable_by_key(|&c| (std::cmp::Reverse(nodes[c as usize].size), c));
                }
            });
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn batch(items: &[(u32, u32, u64, u8, &str)]) -> Batch {
        let mut b = Batch::default();
        for &(id, parent, size, flags, name) in items {
            let (name_off, name_len) = b.push_name(name.encode_utf16());
            b.raws.push(Raw { id, parent, size, modified: id, name_off, name_len, flags });
        }
        b
    }

    #[test]
    fn dangerous_names_are_defused() {
        let mut b = Batch::default();
        let mut put = |s: &str| {
            let (off, len) = b.push_name(s.encode_utf16());
            String::from_utf8(b.names[off as usize..][..len as usize].to_vec()).unwrap()
        };
        assert_eq!(put(r"DCIM\写真.exe"), "DCIM�写真.exe");
        assert_eq!(put("a\"b:c/d"), "a�b�c�d");
        assert_eq!(put("\u{1b}[2J\r\n\u{7}\u{9b}x"), "�[2J����x");
        assert_eq!(put("photo\u{202e}gpj.exe"), "photo�gpj.exe");
        assert_eq!(put("ふつうの名前 (1) [é] 😀.txt"), "ふつうの名前 (1) [é] 😀.txt");
    }

    #[test]
    fn sums_sorts_and_builds_paths() {
        // 親が子より後ろのバッチにあっても組み立てられること
        let t = Tree::build(
            vec![
                batch(&[(10, 7, 100, 0, "a.bin"), (11, 8, 900, 0, "映画.mp4")]),
                batch(&[(5, 5, 0, F_DIR, "."), (7, 5, 4, F_DIR, "small"), (8, 7, 0, F_DIR, "big")]),
            ],
            5,
            20,
            "C:",
        );
        assert_eq!(t.node(t.root).size, 1004);
        assert_eq!(t.node(t.root).files, 2);
        assert_eq!(t.node(t.root).modified, 11);
        let small = t.children(t.root)[0];
        let names: Vec<_> = t.children(small).iter().map(|&c| t.name(c)).collect();
        assert_eq!(names, ["big", "a.bin"], "大きい順");
        let movie = t.children(t.children(small)[0])[0];
        assert_eq!(t.path(movie), r"C:\small\big\映画.mp4");
        assert_eq!(t.path(t.root), r"C:\");
        let names: Vec<String> = t.ancestry(movie).iter().map(|&n| t.name(n).to_owned()).collect();
        assert_eq!(t.find(&names), Some(movie));
        assert_eq!(t.find(&["C:".into(), "nope".into()]), None);
        assert_eq!(t.find_typed(&["SMALL".into(), "Big".into()]), Some(t.children(small)[0]));
        assert_eq!(t.find_typed(&[]), Some(t.root));
    }

    #[test]
    fn orphans_are_kept_and_cycles_do_not_hang() {
        let t = Tree::build(
            vec![batch(&[
                (5, 5, 0, F_DIR, "."),
                (6, NONE, 50, 0, "lost"),
                (7, 6, 1, 0, "parent-is-file"),
                (8, 9, 1, F_DIR, "loop1"),
                (9, 8, 1, F_DIR, "loop2"),
            ])],
            5,
            10,
            "D:",
        );
        assert_eq!(t.node(t.root).size, 51);
        assert_eq!(t.children(t.root).len(), 1);
    }

    #[test]
    fn missing_root_still_works() {
        let t = Tree::build(vec![batch(&[(1, 5, 9, 0, "x")])], 5, 10, "E:");
        assert_eq!(t.node(t.root).size, 9);
        assert_eq!(t.name(t.root), "E:");
        assert_eq!(t.name(t.children(t.root)[0]), "x", "ルート直下に付く");
    }
}
