//! フォルダ比較と重複さがしで調べる、1つのフォルダ。

use std::path::Path;

use crate::scan::Progress;
use crate::tree::{NONE, Tree, clean};
use crate::walk::{self, Measure};
use crate::win;

pub struct Folder {
    /// サイズは、ディスク上で使っている量ではなく、ファイルの中身の長さ。
    pub tree: Tree,
    /// Windowsに渡すときの場所。長いパスも開ける \\?\ 形式。
    real: String,
    /// 中身を見られなかったフォルダの数。
    pub denied: usize,
}

/// 入力された場所を整える。エクスプローラーの「パスのコピー」は引用符つきなので外す。
pub fn tidy(s: &str) -> String {
    let s = s.trim().trim_matches('"').trim().replace('/', "\\");
    let cut = s.trim_end_matches('\\');
    // "C:" だけでは「C:の今いるフォルダ」という意味になってしまう
    if cut.len() == 2 && cut.ends_with(':') { format!("{}\\", cut.to_uppercase()) } else { cut.to_owned() }
}

/// 実際の場所。リンクをたどった先になるので、同じフォルダかどうかも見分けられる。
pub fn locate(path: &str) -> Result<String, String> {
    if !Path::new(path).is_absolute() {
        return Err(format!("C:\\ などから始まる場所を入れてください: {path}"));
    }
    match std::fs::metadata(path) {
        Ok(m) if m.is_dir() => {}
        Ok(_) => return Err(format!("フォルダではありません: {path}")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(format!("見つかりません: {path}")),
        Err(e) => return Err(format!("開けません: {path}（{e}）")),
    }
    // 一部の仮想ドライブでは求められないので、そのときは入力のまま使う
    let real = std::fs::canonicalize(path).map_or(path.to_owned(), |p| p.to_string_lossy().into_owned());
    Ok(real.trim_end_matches('\\').to_owned())
}

impl Folder {
    /// `once` なら、ハードリンクで名前が複数あるファイルは1つだけ数える。
    pub fn scan(path: &str, once: bool, progress: &Progress) -> Result<Self, String> {
        let real = locate(path)?;
        // ハードリンクを見分ける番号は、NTFS以外では当てにならない
        let once = once && letter(&real).and_then(win::volume_info).is_some_and(|v| v.1 == "NTFS");
        let start = if real.ends_with(':') { format!("{real}\\") } else { real.clone() };
        let s = walk::scan_path(&start, once, Measure::Length, progress).map_err(|e| format!("{path}: {e}"))?;
        // 見せる名前は、中のものと同じように、危ない文字を置き換える。開くときは real を使う
        let shown: String = path.trim_end_matches('\\').chars().map(|c| if matches!(c, '\\' | ':') { c } else { clean(c) }).collect();
        let tree = Tree::build(s.batches, s.root_id, s.id_space, &shown);
        Ok(Self { tree, real, denied: s.denied })
    }

    pub fn real_path(&self, node: u32) -> String {
        if self.tree.node(node).parent == NONE {
            return self.real.clone();
        }
        format!("{}\\{}", self.real, self.tree.relative(node))
    }

    /// 中身を同時に読んでよい本数。
    pub fn readers(&self) -> usize {
        let cores = std::thread::available_parallelism().map_or(4, |n| n.get()).min(16);
        match letter(&self.real).map(win::is_ssd) {
            // HDDで同時に読むと、ヘッドが行き来してかえって遅くなる
            Some(Some(false)) => 1,
            Some(_) => cores,
            None => cores.min(4),
        }
    }
}

fn letter(real: &str) -> Option<char> {
    let s = real.strip_prefix(r"\\?\").unwrap_or(real);
    let mut c = s.chars();
    c.next().filter(|l| l.is_ascii_alphabetic() && c.next() == Some(':'))
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use std::path::PathBuf;

    /// 実物のない、架空のフォルダ。(場所, バイト数, 更新日時) から作る。
    pub fn made_up(root: &str, files: &[(String, u64, u32)]) -> Folder {
        use crate::tree::{Batch, F_DIR, Raw};
        let mut ids = std::collections::HashMap::from([("", 0u32)]);
        let mut b = Batch::default();
        let mut push = |id, parent, size, modified, flags, name: &str| {
            let (name_off, name_len) = b.push_name(name.encode_utf16());
            b.raws.push(Raw { id, parent, size, modified, name_off, name_len, flags });
        };
        push(0, 0, 0, 0, F_DIR, "");
        for (path, size, modified) in files {
            let ends = path.match_indices('\\').map(|m| (m.0, F_DIR)).chain([(path.len(), 0)]);
            let (mut parent, mut from) = (0, 0);
            for (end, flags) in ends {
                let next = ids.len() as u32;
                let id = *ids.entry(&path[..end]).or_insert(next);
                if id == next {
                    push(id, parent, if flags == 0 { *size } else { 0 }, *modified, flags, &path[from..end]);
                }
                (parent, from) = (id, end + 1);
            }
        }
        let n = ids.len();
        Folder { tree: Tree::build(vec![b], 0, n, root), real: root.trim_end_matches('\\').into(), denied: 0 }
    }

    /// テスト用の実物のフォルダ。使い終わったら消える。
    pub struct Temp(pub PathBuf);

    impl Temp {
        pub fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("ssd-check-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
        pub fn put(&self, path: &str, data: impl AsRef<[u8]>) -> PathBuf {
            let p = self.0.join(path);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, data).unwrap();
            p
        }
        /// 更新日時を決まった値にする。
        pub fn put_at(&self, path: &str, data: impl AsRef<[u8]>, unix: u64) {
            let p = self.put(path, data);
            let t = std::time::UNIX_EPOCH + std::time::Duration::from_secs(unix);
            std::fs::File::options().write(true).open(p).unwrap().set_modified(t).unwrap();
        }
        pub fn path(&self, sub: &str) -> String {
            self.0.join(sub).display().to_string()
        }
    }

    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn tidies_typed_places() {
        assert_eq!(tidy(" \"C:\\a b\\\" "), r"C:\a b");
        assert_eq!(tidy("d:"), r"D:\");
        assert_eq!(tidy("c:/"), r"C:\");
        assert_eq!(tidy(r"\\server\share\"), r"\\server\share");
        assert!(locate("folder").is_err() && locate("").is_err());
        assert!(locate(r"Q:\none").unwrap_err().contains("見つかりません"));
    }

    #[test]
    fn reads_lengths_and_opens_long_paths() {
        let t = Temp::new("folder");
        let deep = format!("{}\\", "とても長い名前のフォルダ".repeat(4)).repeat(6);
        let real = format!(r"\\?\{}\{deep}", t.0.display());
        std::fs::create_dir_all(&real).unwrap();
        std::fs::write(format!("{real}a.txt"), "hello").unwrap();
        let f = Folder::scan(&t.path(""), true, &Progress::default()).unwrap();
        let root = f.tree.node(f.tree.root);
        assert_eq!((root.size, root.files), (5, 1), "占有量でなく長さ");
        let last = *f.tree.order().last().unwrap();
        assert!(f.real_path(last).len() > 260);
        assert_eq!(std::fs::read(f.real_path(last)).unwrap(), b"hello");
        std::fs::remove_dir_all(format!(r"\\?\{}", t.0.display())).unwrap();
    }
}
