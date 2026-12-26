//! ドライブの一覧と、スキャン方式の選択。

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::fmt::count;
use crate::tree::{Batch, Tree};
use crate::{mft, walk, win};

/// 扱う項目数の上限。細工されたドライブに、大量のメモリを使わされないように。
pub const MAX_ITEMS: u32 = 1 << 26;

#[derive(Default)]
pub struct Progress {
    pub done: AtomicUsize,
    /// 0なら総数不明(フォルダ走査)。
    pub total: AtomicUsize,
    cancelled: AtomicBool,
}

impl Progress {
    /// 中止を頼む。読み始めている分だけ終えて、すぐに止まる。
    pub fn cancel(&self) {
        self.cancelled.store(true, Relaxed);
    }
    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Relaxed)
    }
    /// ドライブの応答待ちで、まだ何も読めていない。HDDでは数十秒続くことがある。
    pub fn is_preparing(&self) -> bool {
        self.done.load(Relaxed) == 0 && self.total.load(Relaxed) == 0
    }
    /// 進み具合。総数が分かれば%、分からなければ件数。
    pub fn describe(&self) -> String {
        let (done, total) = (self.done.load(Relaxed), self.total.load(Relaxed));
        if self.is_preparing() {
            "準備中".into()
        } else if total > 0 { format!("{}%", done * 100 / total) } else { format!("{}件", count(done as u64)) }
    }
}

/// スキャナの生の出力。
pub struct Scanned {
    pub batches: Vec<Batch>,
    pub root_id: u32,
    pub id_space: usize,
    /// 権限不足などで開けなかったフォルダ数。
    pub denied: usize,
}

#[derive(Clone)]
pub struct Drive {
    pub letter: char,
    pub label: String,
    pub fs: String,
    pub ssd: Option<bool>,
    pub total: u64,
    pub free: u64,
}

impl Drive {
    pub fn kind(&self) -> Option<&'static str> {
        self.ssd.map(|ssd| if ssd { "SSD" } else { "HDD" })
    }
    pub fn used(&self) -> u64 {
        self.total - self.free
    }
    pub fn refresh_space(&mut self) {
        if let Some((total, free)) = win::disk_space(self.letter) {
            (self.total, self.free) = (total, free);
        }
    }
}

pub fn list_drives() -> Vec<Drive> {
    let mut v: Vec<Drive> = win::fixed_drive_letters()
        .into_iter()
        .filter_map(|letter| {
            let (label, fs) = win::volume_info(letter)?;
            let (total, free) = win::disk_space(letter)?;
            Some(Drive { letter, label, fs, ssd: win::is_ssd(letter), total, free })
        })
        .collect();
    v.sort_by_key(|d| (d.ssd != Some(true), d.letter));
    v
}

pub struct ScanResult {
    pub tree: Tree,
    pub via_mft: bool,
    /// MFTを使えなかった理由。
    pub fallback: Option<String>,
    pub denied: usize,
    /// 調べ終わった日時(UNIX秒)。
    pub finished: u32,
    pub elapsed: Duration,
}

pub fn scan(drive: &Drive, elevated: bool, progress: &Progress) -> Result<ScanResult, String> {
    let start = Instant::now();
    let ntfs = drive.fs == "NTFS";
    let mut fallback = None;
    let mut scanned = None;
    if !ntfs {
        fallback = Some(format!("{}にはMFTがないため", drive.fs));
    } else if !elevated {
        fallback = Some("管理者権限がないため".into());
    } else {
        match mft::scan(drive.letter, progress) {
            Ok(s) => scanned = Some(s),
            // 中止したのに、遅い方法でやり直してしまわないように
            Err(e) if progress.is_cancelled() => return Err(e),
            Err(e) => fallback = Some(e),
        }
    }
    let via_mft = scanned.is_some();
    let s = match scanned {
        Some(s) => s,
        None => {
            progress.done.store(0, Relaxed);
            progress.total.store(0, Relaxed);
            walk::scan(drive.letter, ntfs, progress)?
        }
    };
    let tree = Tree::build(s.batches, s.root_id, s.id_space, &format!("{}:", drive.letter));
    Ok(ScanResult {
        tree,
        via_mft,
        fallback,
        denied: s.denied,
        finished: SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs() as u32),
        elapsed: start.elapsed(),
    })
}
