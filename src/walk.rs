//! 普通のフォルダ走査によるスキャナ。
//!
//! MFTのないexFATや、管理者権限なしで起動したときの代替手段。
//! 1項目ずつ問い合わせず一覧をまとめて受け取り、フォルダ単位で並列化している。

use std::collections::HashSet;
use std::sync::atomic::{AtomicU32, Ordering::Relaxed};
use std::sync::{Condvar, Mutex};

use crate::ntfs::filetime_to_unix;
use crate::scan::{MAX_ITEMS, Progress, Scanned};
use crate::tree::{Batch, F_ALIAS, F_CLOUD, F_DENIED, F_DIR, F_LINK, Raw};
use crate::win;

const ATTR_DIRECTORY: u32 = 0x10;
const ATTR_REPARSE: u32 = 0x400;
/// 読むとダウンロードなどが起きる印(OFFLINE、RECALL_ON_OPEN、RECALL_ON_DATA_ACCESS)。
pub const ATTR_REMOTE: u32 = 0x1000 | 0x4_0000 | 0x40_0000;
/// 別の場所を指すリンク(ジャンクション等)を示すビット。OneDriveのフォルダなどには立たない。
const TAG_NAME_SURROGATE: u32 = 0x2000_0000;

/// たどる深さの上限。自分自身を中に含むように細工されたフォルダで、終わらなくなるのを防ぐ。
const MAX_DEPTH: usize = 1000;

struct Queue {
    state: Mutex<(Vec<(u32, String)>, usize)>,
    wake: Condvar,
}

impl Queue {
    /// 次のフォルダを取る。全スレッドが仕事を終えて空なら None。
    fn pop(&self) -> Option<(u32, String)> {
        let mut g = self.state.lock().unwrap();
        loop {
            if let Some(d) = g.0.pop() {
                g.1 += 1;
                return Some(d);
            }
            if g.1 == 0 {
                return None;
            }
            g = self.wake.wait(g).unwrap();
        }
    }
    fn finish(&self, found: Vec<(u32, String)>) {
        let mut g = self.state.lock().unwrap();
        g.0.extend(found);
        g.1 -= 1;
        drop(g);
        self.wake.notify_all();
    }
}

#[derive(Default)]
struct WorkerOut {
    batch: Batch,
    file_ids: Vec<u64>,
    denied: Vec<u32>,
}

/// サイズとして何を数えるか。
#[derive(Clone, Copy)]
pub enum Measure {
    /// ディスク上で使っている量。`folder` はフォルダ1つが使う量。
    OnDisk { folder: u64 },
    /// ファイルの中身の長さ。
    Length,
}

pub fn scan(letter: char, ntfs: bool, progress: &Progress) -> Result<Scanned, String> {
    // NTFS以外ではフォルダも最低1クラスタ使う。exFATはクラスタが128KBなどと大きく、無視できない
    let dir_size = if ntfs { 0 } else { win::cluster_size(letter).unwrap_or(0) };
    scan_path(&format!(r"\\?\{letter}:\"), ntfs, Measure::OnDisk { folder: dir_size }, progress)
}

/// `root` 以下を全部たどる。`dedupe_links` なら、ハードリンクの2つ目以降の名前は大きさ0にする。
pub fn scan_path(
    root: &str,
    dedupe_links: bool,
    measure: Measure,
    progress: &Progress,
) -> Result<Scanned, String> {
    win::open_dir(root).map_err(|e| format!("開けません: {e}"))?;
    let queue =
        Queue { state: Mutex::new((vec![(0, root.to_owned())], 0)), wake: Condvar::new() };
    let next_id = AtomicU32::new(1);
    let threads = std::thread::available_parallelism().map_or(4, |n| n.get()).min(16);

    let mut outs: Vec<WorkerOut> = std::thread::scope(|s| {
        let handles: Vec<_> = (0..threads)
            .map(|_| {
                s.spawn(|| {
                    let mut out = WorkerOut::default();
                    let mut buf = vec![0u64; 32 << 10];
                    while let Some((id, path)) = queue.pop() {
                        if progress.is_cancelled() {
                            // 残りを空回しして、待っている他のスレッドも終わらせる
                            queue.finish(vec![]);
                            continue;
                        }
                        let before = out.batch.raws.len();
                        let mut found = Vec::new();
                        if !list(id, &path, measure, &mut buf, &next_id, &mut out, &mut found) {
                            out.denied.push(id);
                        }
                        progress.done.fetch_add(out.batch.raws.len() - before, Relaxed);
                        queue.finish(found);
                    }
                    out
                })
            })
            .collect();
        handles.into_iter().map(|h| h.join().unwrap_or_default()).collect()
    });

    if progress.is_cancelled() {
        return Err("中止しました".into());
    }
    if dedupe_links {
        // ハードリンクは同じ実体に複数の名前があるだけなので、1回だけ数える
        let mut seen = HashSet::new();
        for o in &mut outs {
            for (r, &file_id) in o.batch.raws.iter_mut().zip(&o.file_ids) {
                if r.size > 0 && !seen.insert(file_id) {
                    r.size = 0;
                    r.flags |= F_ALIAS;
                }
            }
        }
    }
    let denied: HashSet<u32> = outs.iter().flat_map(|o| o.denied.iter().copied()).collect();
    if !denied.is_empty() {
        for r in outs.iter_mut().flat_map(|o| &mut o.batch.raws).filter(|r| denied.contains(&r.id)) {
            r.flags |= F_DENIED;
        }
    }
    Ok(Scanned {
        batches: outs.into_iter().map(|o| o.batch).collect(),
        root_id: 0,
        id_space: next_id.into_inner() as usize,
        denied: denied.len(),
    })
}

/// 1フォルダの中身を `out` に積み、見つけたサブフォルダを `found` に返す。
fn list(
    parent: u32,
    path: &str,
    measure: Measure,
    buf: &mut [u64],
    next_id: &AtomicU32,
    out: &mut WorkerOut,
    found: &mut Vec<(u32, String)>,
) -> bool {
    if path.matches('\\').count() > MAX_DEPTH {
        return false;
    }
    let Ok(dir) = win::open_dir(path) else { return false };
    loop {
        match win::read_dir_chunk(&dir, buf) {
            Ok(true) => {}
            Ok(false) => return true,
            Err(_) => return false,
        }
        let bytes = win::as_bytes(buf);
        let mut pos = 0;
        while let Some(e) = Entry::parse(&bytes[pos..]) {
            if !e.is_dots() && !e.name.is_empty() {
                let is_dir = e.attributes & ATTR_DIRECTORY != 0;
                let is_link = e.attributes & ATTR_REPARSE != 0
                    && e.reparse_tag & TAG_NAME_SURROGATE != 0;
                let id = next_id.fetch_add(1, Relaxed);
                if id >= MAX_ITEMS {
                    return false;
                }
                let (name_off, name_len) = out.batch.push_name(e.name());
                if is_dir && !is_link {
                    let sep = if path.ends_with('\\') { "" } else { "\\" };
                    let name = String::from_utf16_lossy(&e.name().collect::<Vec<_>>());
                    found.push((id, format!("{path}{sep}{name}")));
                }
                let size = match measure {
                    Measure::OnDisk { folder } if is_dir => folder,
                    Measure::OnDisk { .. } => e.allocated,
                    Measure::Length if is_dir || is_link => 0,
                    Measure::Length => e.length,
                };
                let cloud = !is_dir && e.attributes & ATTR_REMOTE != 0;
                out.batch.raws.push(Raw {
                    id,
                    parent,
                    size,
                    modified: filetime_to_unix(e.modified),
                    name_off,
                    name_len,
                    flags: if is_dir { F_DIR } else { 0 }
                        | if is_link { F_LINK } else { 0 }
                        | if cloud { F_CLOUD } else { 0 },
                });
                out.file_ids.push(e.file_id);
            }
            if e.next == 0 {
                break;
            }
            pos += e.next;
        }
    }
}

/// FILE_ID_BOTH_DIR_INFO の必要な部分。
struct Entry<'a> {
    next: usize,
    modified: u64,
    length: u64,
    allocated: u64,
    attributes: u32,
    reparse_tag: u32,
    file_id: u64,
    name: &'a [u8],
}

impl<'a> Entry<'a> {
    fn parse(b: &'a [u8]) -> Option<Self> {
        let u32_at = |o: usize| Some(u32::from_le_bytes(b.get(o..o + 4)?.try_into().ok()?));
        let u64_at = |o: usize| Some(u64::from_le_bytes(b.get(o..o + 8)?.try_into().ok()?));
        let name_len = u32_at(60)? as usize;
        Some(Entry {
            next: u32_at(0)? as usize,
            modified: u64_at(24)?,
            length: u64_at(40)?,
            allocated: u64_at(48)?,
            attributes: u32_at(56)?,
            // リパースポイントでは、拡張属性サイズの欄にタグが入る
            reparse_tag: u32_at(64)?,
            file_id: u64_at(96)?,
            name: b.get(104..104 + name_len)?,
        })
    }
    fn name(&self) -> impl Iterator<Item = u16> + 'a {
        self.name.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]]))
    }
    fn is_dots(&self) -> bool {
        matches!(self.name, [b'.', 0] | [b'.', 0, b'.', 0])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tree::Tree;
    use std::fs;

    #[test]
    fn stops_at_absurd_depth() {
        let list_at = |depth: usize| {
            // 実在するフォルダを、"\.\" を重ねて見かけだけ深くする
            let path = format!("{}{}", std::env::temp_dir().display(), r"\.".repeat(depth));
            let (mut out, mut found) = (WorkerOut::default(), vec![]);
            list(0, &path, Measure::Length, &mut vec![0u64; 32 << 10], &AtomicU32::new(1), &mut out, &mut found)
        };
        assert!(list_at(10));
        assert!(!list_at(MAX_DEPTH + 1));
    }

    #[test]
    fn walks_real_folder_and_counts_hardlinks_once() {
        let dir = std::env::temp_dir().join(format!("ssd-check-test-{}", std::process::id()));
        fs::create_dir_all(dir.join("サブ/deep")).unwrap();
        fs::write(dir.join("サブ/deep/a.bin"), vec![1u8; 100_000]).unwrap();
        fs::write(dir.join("b.bin"), vec![1u8; 50_000]).unwrap();
        fs::hard_link(dir.join("b.bin"), dir.join("サブ/b-link.bin")).unwrap();

        let root = format!(r"\\?\{}", dir.display());
        let cancelled = Progress::default();
        cancelled.cancel();
        assert!(scan_path(&root, true, Measure::OnDisk { folder: 0 }, &cancelled).is_err());
        assert!(cancelled.is_preparing(), "中止後は何も読まない");

        let s = scan_path(&root, true, Measure::OnDisk { folder: 0 }, &Progress::default()).unwrap();
        let t = Tree::build(s.batches, s.root_id, s.id_space, "T:");
        fs::remove_dir_all(&dir).unwrap();

        let r = t.node(t.root);
        assert_eq!((r.files, s.denied), (3, 0));
        // クラスタ単位に切り上がるので幅を持たせる。二重計上なら20万を超える
        assert!((150_000..190_000).contains(&r.size), "{}", r.size);
        let deep = t.find(&["T:", "サブ", "deep", "a.bin"].map(String::from)).unwrap();
        assert_eq!(t.path(deep), r"T:\サブ\deep\a.bin");
    }
}
