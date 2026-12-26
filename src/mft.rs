//! NTFSのMFT(全ファイルの台帳)をディスクから直接読むスキャナ。
//!
//! フォルダを1つずつ開かず、台帳を先頭から一気に読むだけなので速い。
//! ボリュームは読み取り専用で開くので、内容を壊すことはない。

use std::io;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

use crate::ntfs::{self, ATTR_BITMAP, ATTR_DATA, Content, Run};
use crate::scan::{MAX_ITEMS, Progress, Scanned};
use crate::tree::{Batch, F_DIR, F_LINK, NONE, Raw};
use crate::win::{NtfsInfo, Volume};

const CHUNK: usize = 1 << 20;
const ALIGN: usize = 4096;
/// 同時に読む本数。遅いSSDほど多いほうが効き、速いSSDでは差が出ない。
const WORKERS: usize = 32;
/// 読み飛ばしを判断する単位(レコード数)。
const GRANULE: usize = 64;
/// この個数以下の空き単位は、分けて読むより続けて読むほうが速い。
const MAX_GAP: usize = 4;

/// キャッシュなし読み取り用に、先頭が4KB境界に揃ったバッファ。
struct AlignedBuf {
    data: Vec<u8>,
    start: usize,
    len: usize,
}

impl AlignedBuf {
    fn new(len: usize) -> Self {
        let data = vec![0u8; len + ALIGN];
        let start = data.as_ptr().align_offset(ALIGN);
        Self { data, start, len }
    }
    fn get(&mut self) -> &mut [u8] {
        &mut self.data[self.start..self.start + self.len]
    }
}

struct Extra {
    base: u32,
    base_seq: u16,
    size: u64,
    /// (親レコード, 親seq, 名前位置, 名前長)
    name: Option<(u32, u16, u32, u16)>,
}

#[derive(Default)]
struct WorkerOut {
    batch: Batch,
    /// raws と同じ並びの (自分のseq, 親のseq)。
    seqs: Vec<(u16, u16)>,
    extras: Vec<Extra>,
}

struct Chunk {
    first_record: u64,
    offset: u64,
    len: usize,
}

pub fn scan(letter: char, progress: &Progress) -> Result<Scanned, String> {
    let volume = Volume::open(letter).map_err(|e| format!("ボリュームを開けません: {e}"))?;
    let info = volume.ntfs_info().map_err(|e| format!("NTFS情報を取得できません: {e}"))?;
    let (cluster, record) = (info.cluster, info.record);
    if !record.is_power_of_two() || !(1024..=4096).contains(&record) || cluster < record as u64 {
        return Err(format!("未対応のNTFS構成です(クラスタ{cluster} / レコード{record})"));
    }

    if info.mft_len / record as u64 > MAX_ITEMS as u64 {
        return Err("ファイル数が多すぎます".into());
    }
    let layout = locate_mft(&volume, &info)?;
    let total_records = (info.mft_len / record as u64) as usize;
    let used = used_ranges(layout.bitmap.as_deref(), total_records);
    let chunks = split(&layout.runs, cluster, record, &used);
    progress.total.store(chunks.iter().map(|c| c.len / record).sum(), Relaxed);

    let next = AtomicUsize::new(0);
    let workers = WORKERS.min(chunks.len()).max(1);
    let outs: Vec<io::Result<WorkerOut>> = std::thread::scope(|s| {
        let handles: Vec<_> = (0..workers)
            .map(|_| {
                s.spawn(|| {
                    let mut buf = AlignedBuf::new(CHUNK);
                    let mut out = WorkerOut::default();
                    while let Some(c) = chunks.get(next.fetch_add(1, Relaxed)) {
                        if progress.is_cancelled() {
                            return Err(io::Error::other("中止しました"));
                        }
                        let b = &mut buf.get()[..c.len];
                        volume.read_exact_at(b, c.offset)?;
                        for (i, rec) in b.chunks_exact_mut(record).enumerate() {
                            collect(rec, (c.first_record + i as u64) as u32, cluster, &mut out);
                        }
                        progress.done.fetch_add(c.len / record, Relaxed);
                    }
                    Ok(out)
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|h| h.join().unwrap_or_else(|_| Err(io::Error::other("解析スレッドが異常終了"))))
            .collect()
    });
    let outs = outs
        .into_iter()
        .collect::<io::Result<Vec<_>>>()
        .map_err(|e| format!("MFTの読み取りに失敗しました: {e}"))?;

    Ok(Scanned {
        batches: merge(outs, total_records),
        root_id: ntfs::ROOT_RECORD as u32,
        id_space: total_records,
        denied: 0,
    })
}

/// 1レコードを解析して結果に積む。
fn collect(rec: &mut [u8], id: u32, cluster: u64, out: &mut WorkerOut) {
    if !ntfs::apply_fixup(rec) {
        return;
    }
    let Some(r) = ntfs::parse_record(rec) else { return };
    let size = r.clusters.saturating_mul(cluster);
    let name = r.name.map(|n| {
        let (off, len) = out
            .batch
            .push_name(n.utf16.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])));
        (u32::try_from(n.parent.record).unwrap_or(NONE), n.parent.seq, off, len)
    });

    if let Some(base) = r.base {
        if size > 0 || name.is_some() {
            let base_id = u32::try_from(base.record).unwrap_or(NONE);
            out.extras.push(Extra { base: base_id, base_seq: base.seq, size, name });
        }
        return;
    }
    let (parent, parent_seq, name_off, name_len) = name.unwrap_or((NONE, 0, 0, 0));
    let flags = if r.is_dir { F_DIR } else { 0 } | if r.is_reparse { F_LINK } else { 0 };
    out.batch.raws.push(Raw {
        id,
        parent,
        size,
        modified: ntfs::filetime_to_unix(r.modified),
        name_off,
        name_len,
        flags,
    });
    out.seqs.push((r.seq, parent_seq));
}

/// 複数レコードに分かれたファイルを本体に合算し、使い回されたレコードへの古い参照を外す。
fn merge(mut outs: Vec<WorkerOut>, total: usize) -> Vec<Batch> {
    // レコード番号 → (ワーカー, 位置)
    let mut at = vec![(u8::MAX, 0u32); total];
    for (w, o) in outs.iter().enumerate() {
        for (i, r) in o.batch.raws.iter().enumerate() {
            at[r.id as usize] = (w as u8, i as u32);
        }
    }
    let locate = |id: u32| at.get(id as usize).copied().filter(|a| a.0 != u8::MAX);

    for w in 0..outs.len() {
        for e in std::mem::take(&mut outs[w].extras) {
            let Some((bw, bi)) = locate(e.base) else { continue };
            let (bw, bi) = (bw as usize, bi as usize);
            if outs[bw].seqs[bi].0 != e.base_seq {
                continue;
            }
            // 本体側に名前が無いときだけ、続きのレコードの名前を使う
            let moved = match e.name {
                Some((parent, seq, off, len)) if outs[bw].batch.raws[bi].name_len == 0 => {
                    let (off, len) = (off as usize, len as usize);
                    let name = outs[w].batch.names[off..off + len].to_vec();
                    Some((parent, seq, name))
                }
                _ => None,
            };
            let b = &mut outs[bw];
            b.batch.raws[bi].size += e.size;
            if let Some((parent, seq, name)) = moved {
                let raw = &mut b.batch.raws[bi];
                raw.parent = parent;
                raw.name_off = b.batch.names.len() as u32;
                raw.name_len = name.len() as u16;
                b.batch.names.extend_from_slice(&name);
                b.seqs[bi].1 = seq;
            }
        }
    }

    for w in 0..outs.len() {
        for i in 0..outs[w].batch.raws.len() {
            let parent = outs[w].batch.raws[i].parent;
            let expected = outs[w].seqs[i].1;
            let alive = locate(parent)
                .is_some_and(|(pw, pi)| outs[pw as usize].seqs[pi as usize].0 == expected);
            if !alive {
                outs[w].batch.raws[i].parent = NONE;
            }
        }
    }
    outs.into_iter()
        .map(|mut o| {
            // 名前も中身もない管理用の予備レコードは表示しても意味がないので落とす
            o.batch.raws.retain(|r| r.name_len > 0 || r.size > 0);
            o.batch
        })
        .collect()
}

pub struct Layout {
    pub runs: Vec<Run>,
    /// 使用中のレコードを示すビットマップ。取れなければ None(全部読む)。
    pub bitmap: Option<Vec<u8>>,
}

/// レコード外に置かれた属性の中身を読む。
fn read_content(volume: &Volume, cluster: u64, c: Content, limit: u64) -> Result<Vec<u8>, String> {
    let (runs, size) = match c {
        Content::Resident(v) => return Ok(v),
        Content::NonResident { runs, size } => (runs, size),
    };
    if size > limit {
        return Err("管理情報が大きすぎます".into());
    }
    let mut out = Vec::with_capacity(size as usize);
    let step = (1u64 << 20).max(cluster) / cluster;
    let mut buf = AlignedBuf::new((step * cluster) as usize);
    for r in runs {
        let lcn = r.lcn.ok_or("管理情報の配置が不正です")?;
        let mut i = 0;
        while i < r.clusters && (out.len() as u64) < size {
            let n = step.min(r.clusters - i);
            let b = &mut buf.get()[..(n * cluster) as usize];
            volume.read_exact_at(b, (lcn + i) * cluster).map_err(|e| e.to_string())?;
            out.extend_from_slice(b);
            i += n;
        }
    }
    if (out.len() as u64) < size {
        return Err("管理情報が途中で切れています".into());
    }
    out.truncate(size as usize);
    Ok(out)
}

/// MFT自身がディスクのどこに置かれているかを調べる(断片化していることがある)。
pub fn locate_mft(volume: &Volume, info: &NtfsInfo) -> Result<Layout, String> {
    let mut buf = AlignedBuf::new((info.cluster as usize).max(ALIGN));
    let mut read_record = |lcn: u64, inner: usize| -> Result<Vec<u8>, String> {
        volume
            .read_exact_at(buf.get(), lcn * info.cluster)
            .map_err(|e| format!("MFTの位置を読めません: {e}"))?;
        let mut rec = buf.get()[inner..inner + info.record].to_vec();
        if !ntfs::apply_fixup(&mut rec) {
            return Err("MFTの管理レコードが読めません".into());
        }
        Ok(rec)
    };
    let first = read_record(info.mft_lcn, 0)?;
    let (_, mut runs) = ntfs::piece(&first, ATTR_DATA).ok_or("MFTの配置情報がありません")?;
    check_runs(&runs, info.total_clusters)?;

    // 断片が多いと、配置情報の続きが別レコードに分かれている
    let list = match ntfs::attribute_list(&first) {
        None => Vec::new(),
        Some(c) => read_content(volume, info.cluster, c, 1 << 20)?,
    };
    // 続きのレコードもMFTの中にあるので、そこまでに判明した配置を使って読む
    let mut follow = |rec_no: u64, known: &[Run], kind: u32| -> Result<Vec<Run>, String> {
        let pos = rec_no * info.record as u64;
        let lcn = lookup(known, pos / info.cluster).ok_or("MFTの続きのレコードが見つかりません")?;
        let rec = read_record(lcn, (pos % info.cluster) as usize)?;
        Ok(ntfs::piece(&rec, kind).ok_or("MFTの続きの配置情報がありません")?.1)
    };
    let sorted_pieces = |kind| {
        let mut p = ntfs::pieces_in_list(&list, kind);
        p.sort_unstable();
        p
    };
    for (vcn, rec_no) in sorted_pieces(ATTR_DATA) {
        let known: u64 = runs.iter().map(|r| r.clusters).sum();
        if vcn == 0 {
            continue;
        }
        if vcn != known {
            return Err("MFTの配置情報が連続していません".into());
        }
        let more = follow(rec_no, &runs, ATTR_DATA)?;
        runs.extend(more);
        check_runs(&runs, info.total_clusters)?;
    }
    let covered: u64 = runs.iter().map(|r| r.clusters).sum::<u64>() * info.cluster;
    if covered < info.mft_len || runs.iter().any(|r| r.lcn.is_none()) {
        return Err("MFTの全体を特定できませんでした".into());
    }

    // ビットマップは読み飛ばし用。少しでもおかしければ使わず、全部読む(読み落とすより安全)
    let mut bitmap_runs = ntfs::piece(&first, ATTR_BITMAP).map(|p| p.1).unwrap_or_default();
    let mut intact = true;
    for (vcn, rec_no) in sorted_pieces(ATTR_BITMAP).into_iter().filter(|p| p.1 != 0) {
        intact &= vcn == bitmap_runs.iter().map(|r| r.clusters).sum::<u64>();
        bitmap_runs.extend(follow(rec_no, &runs, ATTR_BITMAP).unwrap_or_default());
        intact &= check_runs(&bitmap_runs, info.total_clusters).is_ok();
        if !intact {
            break;
        }
    }
    intact &= check_runs(&bitmap_runs, info.total_clusters).is_ok();
    if !intact {
        return Ok(Layout { runs, bitmap: None });
    }
    let size = info.mft_len.div_ceil(info.record as u64 * 8);
    let content = Content::NonResident { runs: bitmap_runs, size };
    let bitmap = read_content(volume, info.cluster, content, 1 << 30)
        .ok()
        // 先頭の数レコードはNTFS自身の管理ファイルなので、必ず使用中になっているはず
        .filter(|b| b.first() == Some(&0xFF));
    Ok(Layout { runs, bitmap })
}

/// 配置情報がドライブの中に収まっているか。以降の計算は、これを通ったことを前提にしている(あふれない)。
fn check_runs(runs: &[Run], total: u64) -> Result<(), String> {
    let mut sum = 0u64;
    for r in runs {
        // 長さ0の断片は本来ない。大量に並べられると、いつまでも終わらなくなる
        let end = r.lcn.unwrap_or(0).checked_add(r.clusters).filter(|&e| e <= total && r.clusters > 0);
        sum = end.and_then(|_| sum.checked_add(r.clusters)).filter(|&s| s <= total).ok_or("MFTの配置情報が不正です")?;
    }
    Ok(())
}

fn lookup(runs: &[Run], mut vcn: u64) -> Option<u64> {
    for r in runs {
        if vcn < r.clusters {
            return Some(r.lcn? + vcn);
        }
        vcn -= r.clusters;
    }
    None
}

/// 読む必要のあるレコード範囲 [開始, 終了)。まとまった未使用領域を除く。
fn used_ranges(bitmap: Option<&[u8]>, total: usize) -> Vec<(u64, u64)> {
    let Some(bitmap) = bitmap else { return vec![(0, total as u64)] };
    let mut out: Vec<(u64, u64)> = Vec::new();
    for g in 0..total.div_ceil(GRANULE) {
        // ビットマップが足りない部分は、使用中とみなして読む
        let bytes = bitmap.get(g * GRANULE / 8..(g + 1) * GRANULE / 8);
        if bytes.is_some_and(|b| b.iter().all(|&x| x == 0)) {
            continue;
        }
        let start = (g * GRANULE) as u64;
        let end = ((g + 1) * GRANULE).min(total) as u64;
        match out.last_mut() {
            Some(last) if start - last.1 <= (MAX_GAP * GRANULE) as u64 => last.1 = end,
            _ => out.push((start, end)),
        }
    }
    out
}

/// 読む範囲をディスク上の位置に直し、並列に読むための塊に切り分ける。
fn split(runs: &[Run], cluster: u64, record: usize, used: &[(u64, u64)]) -> Vec<Chunk> {
    let record = record as u64;
    let mut chunks = Vec::new();
    let mut run_start = 0u64;
    let mut next = 0;
    for r in runs {
        let run_end = run_start + r.clusters * cluster;
        while let (Some(&(a, b)), Some(lcn)) = (used.get(next), r.lcn) {
            let (from, to) = ((a * record).max(run_start), (b * record).min(run_end));
            let mut pos = from;
            while pos < to {
                let n = (to - pos).min(CHUNK as u64);
                chunks.push(Chunk {
                    first_record: pos / record,
                    offset: lcn * cluster + (pos - run_start),
                    len: n as usize,
                });
                pos += n;
            }
            if b * record > run_end {
                break;
            }
            next += 1;
        }
        run_start = run_end;
    }
    chunks
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_layouts_outside_the_drive() {
        let run = |lcn, clusters| Run { lcn: Some(lcn), clusters };
        assert!(check_runs(&[run(10, 20), run(50, 50)], 100).is_ok());
        assert!(check_runs(&[run(90, 20)], 100).is_err(), "はみ出す");
        assert!(check_runs(&[run(0, 60), run(0, 60)], 100).is_err(), "同じ場所の使い回し");
        assert!(check_runs(&[run(10, 20), run(40, 0)], 100).is_err(), "長さ0");
        assert!(check_runs(&[run(5, u64::MAX - 2)], 100).is_err(), "計算があふれる");
        assert!(check_runs(&[Run { lcn: None, clusters: u64::MAX }, run(1, 1)], 100).is_err());
    }

    #[test]
    fn splits_fragmented_mft() {
        let runs = [
            Run { lcn: Some(100), clusters: 2000 },
            Run { lcn: Some(10), clusters: 16 },
        ];
        // 有効長が最後の断片の途中で終わるケース
        let total = (2000 + 8) * 4;
        let c = split(&runs, 4096, 1024, &used_ranges(None, total));
        assert_eq!(c.iter().map(|c| c.len).sum::<usize>(), total * 1024);
        assert_eq!((c[0].first_record, c[0].offset), (0, 100 * 4096));
        assert_eq!((c[1].first_record, c[1].offset), (1024, 100 * 4096 + CHUNK as u64));
        let last = c.last().unwrap();
        assert_eq!((last.first_record, last.offset, last.len), (8000, 10 * 4096, 8 * 4096));
        assert_eq!(lookup(&runs, 2003), Some(13));
        assert_eq!(lookup(&runs, 2016), None);
    }

    #[test]
    fn skips_unused_records_but_never_a_used_one() {
        let total = 64 * 100 + 10;
        let mut bitmap = vec![0u8; 64 * 100 / 8];
        // 単位1と4は近いのでつながり、50は離れているので別になる
        for r in [64usize, 64 * 4 + 3, 64 * 50] {
            bitmap[r / 8] |= 1 << (r % 8);
        }
        let used = used_ranges(Some(&bitmap), total);
        assert_eq!(used, [(64, 320), (3200, 3264), (6400, 6410)], "末尾はビットマップ不足なので読む");

        // 断片の境目をまたいでも、必要なレコードがちょうど1回ずつ正しい位置で読まれること
        let runs: Vec<Run> =
            (0..70).map(|i| Run { lcn: Some(10_000 - i * 50), clusters: 23 }).collect();
        let mut seen = vec![0; total + 8];
        for c in split(&runs, 4096, 1024, &used) {
            for i in 0..c.len / 1024 {
                let rec = c.first_record as usize + i;
                seen[rec] += 1;
                let lcn = lookup(&runs, rec as u64 / 4).unwrap();
                assert_eq!(c.offset + i as u64 * 1024, lcn * 4096 + (rec as u64 % 4) * 1024);
            }
        }
        for (r, &n) in seen.iter().enumerate() {
            let want = used.iter().any(|u| (u.0..u.1).contains(&(r as u64)));
            assert_eq!(n, want as i32, "レコード{r}");
        }
    }

    fn raw(id: u32, parent: u32, size: u64, name: (u32, u16), flags: u8) -> Raw {
        Raw { id, parent, size, modified: 0, name_off: name.0, name_len: name.1, flags }
    }

    #[test]
    fn merges_extension_records_and_drops_stale_parents() {
        let mut a = WorkerOut::default();
        let root = a.batch.push_name(".".encode_utf16());
        let stale = a.batch.push_name("stale".encode_utf16());
        a.batch.raws = vec![raw(5, 5, 0, root, F_DIR), raw(6, 5, 1, (0, 0), 0), raw(7, 5, 2, stale, 0)];
        a.seqs = vec![(5, 5), (1, 0), (1, 4)];
        let mut b = WorkerOut::default();
        let (off, len) = b.batch.push_name("from-ext".encode_utf16());
        b.extras = vec![
            Extra { base: 6, base_seq: 1, size: 100, name: Some((5, 5, off, len)) },
            Extra { base: 6, base_seq: 9, size: 1000, name: None },
        ];
        let out = merge(vec![a, b], 10);
        let r = &out[0].raws;
        assert_eq!((r[1].size, r[1].parent), (101, 5), "seq違いの続きは無視");
        let name = &out[0].names[r[1].name_off as usize..][..r[1].name_len as usize];
        assert_eq!(name, b"from-ext");
        assert_eq!(r[2].parent, NONE, "親のseqが違えば孤立扱い");
    }
}
