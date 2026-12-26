//! NTFSのファイルレコード(MFTエントリ)の解析。
//!
//! ここはバイト列を読むだけの純粋なコードで、OSにもディスクにも触らない。
//! 稼働中のボリュームを読む以上、書きかけのレコードに当たることはあり得るので、
//! すべて境界チェック付きで読み、おかしなものは「読めなかった」として捨てる。

pub const ROOT_RECORD: u64 = 5;
const SECTOR: usize = 512;

const ATTR_STANDARD_INFORMATION: u32 = 0x10;
const ATTR_ATTRIBUTE_LIST: u32 = 0x20;
const ATTR_FILE_NAME: u32 = 0x30;
pub const ATTR_DATA: u32 = 0x80;
pub const ATTR_BITMAP: u32 = 0xB0;
const ATTR_END: u32 = 0xFFFF_FFFF;

const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
const NAMESPACE_DOS: u8 = 2;

fn u16_at(b: &[u8], o: usize) -> Option<u16> {
    Some(u16::from_le_bytes(b.get(o..o.checked_add(2)?)?.try_into().ok()?))
}
fn u32_at(b: &[u8], o: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(o..o.checked_add(4)?)?.try_into().ok()?))
}
fn u64_at(b: &[u8], o: usize) -> Option<u64> {
    Some(u64::from_le_bytes(b.get(o..o.checked_add(8)?)?.try_into().ok()?))
}

/// レコード番号(48bit)と、使い回しを見分けるシーケンス番号(16bit)の組。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileRef {
    pub record: u64,
    pub seq: u16,
}

impl FileRef {
    fn from_raw(raw: u64) -> Self {
        Self { record: raw & 0x0000_FFFF_FFFF_FFFF, seq: (raw >> 48) as u16 }
    }
}

/// ディスク上の連続領域。`lcn` が None ならスパース(実体なし)。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Run {
    pub lcn: Option<u64>,
    pub clusters: u64,
}

/// マッピングペア(データラン)を展開する。壊れていたら None。
pub fn decode_runs(mut p: &[u8], mut f: impl FnMut(Run)) -> Option<()> {
    let mut lcn: i64 = 0;
    loop {
        let head = *p.first()?;
        if head == 0 {
            return Some(());
        }
        let (len_size, off_size) = ((head & 0x0F) as usize, (head >> 4) as usize);
        if len_size == 0 || len_size > 8 || off_size > 8 {
            return None;
        }
        let len_bytes = p.get(1..1 + len_size)?;
        let off_bytes = p.get(1 + len_size..1 + len_size + off_size)?;
        let clusters = len_bytes.iter().rev().fold(0u64, |a, &b| (a << 8) | b as u64);
        if off_size == 0 {
            f(Run { lcn: None, clusters });
        } else {
            let sign = if off_bytes[off_size - 1] & 0x80 != 0 { -1i64 } else { 0 };
            let delta = off_bytes.iter().rev().fold(sign, |a, &b| (a << 8) | b as i64);
            lcn = lcn.checked_add(delta)?;
            f(Run { lcn: Some(u64::try_from(lcn).ok()?), clusters });
        }
        p = &p[1 + len_size + off_size..];
    }
}

/// セクタ末尾の整合性チェック値を検証し、元のデータに戻す。
/// false なら未使用か書きかけのレコードなので使わない。
pub fn apply_fixup(rec: &mut [u8]) -> bool {
    fn inner(rec: &mut [u8]) -> Option<()> {
        if rec.get(..4)? != b"FILE" {
            return None;
        }
        let usa = u16_at(rec, 4)? as usize;
        let count = u16_at(rec, 6)? as usize;
        if count != rec.len() / SECTOR + 1 {
            return None;
        }
        let usn = u16_at(rec, usa)?;
        for i in 1..count {
            let tail = i * SECTOR - 2;
            if u16_at(rec, tail)? != usn {
                return None;
            }
            let original = u16_at(rec, usa + i * 2)?;
            rec[tail..tail + 2].copy_from_slice(&original.to_le_bytes());
        }
        Some(())
    }
    inner(rec).is_some()
}

struct Attr<'a> {
    kind: u32,
    non_resident: bool,
    named: bool,
    body: &'a [u8],
}

impl<'a> Attr<'a> {
    fn value(&self) -> Option<&'a [u8]> {
        if self.non_resident {
            return None;
        }
        let len = u32_at(self.body, 0x10)? as usize;
        let off = u16_at(self.body, 0x14)? as usize;
        self.body.get(off..off.checked_add(len)?)
    }
    fn lowest_vcn(&self) -> Option<u64> {
        u64_at(self.body, 0x10)
    }
    fn mapping_pairs(&self) -> Option<&'a [u8]> {
        if !self.non_resident {
            return None;
        }
        self.body.get(u16_at(self.body, 0x20)? as usize..)
    }
}

fn attributes(rec: &[u8]) -> impl Iterator<Item = Attr<'_>> {
    let used = (u32_at(rec, 0x18).unwrap_or(0) as usize).min(rec.len());
    let mut pos = u16_at(rec, 0x14).unwrap_or(u16::MAX) as usize;
    std::iter::from_fn(move || {
        let kind = u32_at(rec, pos)?;
        if kind == ATTR_END {
            return None;
        }
        let len = u32_at(rec, pos + 4)? as usize;
        let end = pos.checked_add(len)?;
        if len < 0x18 || end > used {
            return None;
        }
        let body = &rec[pos..end];
        pos = end;
        Some(Attr { kind, non_resident: body[8] != 0, named: body[9] != 0, body })
    })
}

/// ファイル名属性から取り出した、名前(UTF-16LEの生バイト)と親フォルダ。
#[derive(Clone, Copy, Debug)]
pub struct NameRef<'a> {
    pub parent: FileRef,
    pub utf16: &'a [u8],
}

#[derive(Debug)]
pub struct Record<'a> {
    pub seq: u16,
    /// Some なら、属性が入りきらなかったファイルの「続き」。指す先が本体。
    pub base: Option<FileRef>,
    pub is_dir: bool,
    pub is_reparse: bool,
    /// 更新日時(FILETIME)。
    pub modified: u64,
    pub name: Option<NameRef<'a>>,
    /// このレコードの全属性が実際に占有しているクラスタ数。
    ///
    /// ヘッダの「割り当てサイズ」でなくランの合計を使う。圧縮・スパース・代替ストリーム・
    /// CompactOSでも実占有と一致し、`$BadClus` のような見かけだけ巨大なものは0になる。
    pub clusters: u64,
}

/// `apply_fixup` 済みのレコードを解析する。使われていないレコードは None。
pub fn parse_record(rec: &[u8]) -> Option<Record<'_>> {
    let flags = u16_at(rec, 0x16)?;
    if flags & 1 == 0 {
        return None;
    }
    let base_raw = u64_at(rec, 0x20)?;
    let mut out = Record {
        seq: u16_at(rec, 0x10)?,
        base: (base_raw != 0).then(|| FileRef::from_raw(base_raw)),
        is_dir: flags & 2 != 0,
        is_reparse: false,
        modified: 0,
        name: None,
        clusters: 0,
    };
    for a in attributes(rec) {
        if let Some(pairs) = a.mapping_pairs() {
            let mut sum = 0u64;
            decode_runs(pairs, |r| {
                if r.lcn.is_some() {
                    sum = sum.saturating_add(r.clusters);
                }
            });
            out.clusters = out.clusters.saturating_add(sum);
            continue;
        }
        let Some(v) = a.value() else { continue };
        match a.kind {
            ATTR_STANDARD_INFORMATION => {
                out.modified = u64_at(v, 8).unwrap_or(0);
                out.is_reparse =
                    u32_at(v, 0x20).unwrap_or(0) & FILE_ATTRIBUTE_REPARSE_POINT != 0;
            }
            // ハードリンクは名前が複数ある。二重計上しないよう最初の1つだけ採用する。
            ATTR_FILE_NAME if out.name.is_none() => out.name = parse_name(v),
            _ => {}
        }
    }
    Some(out)
}

fn parse_name(v: &[u8]) -> Option<NameRef<'_>> {
    let chars = *v.get(0x40)? as usize;
    if *v.get(0x41)? == NAMESPACE_DOS {
        return None;
    }
    Some(NameRef {
        parent: FileRef::from_raw(u64_at(v, 0)?),
        utf16: v.get(0x42..0x42 + chars * 2)?,
    })
}

/// 指定した種類の無名属性の断片(開始VCNと配置)。MFT自身の配置を知るために使う。
pub fn piece(rec: &[u8], kind: u32) -> Option<(u64, Vec<Run>)> {
    let a = attributes(rec).find(|a| a.kind == kind && !a.named && a.non_resident)?;
    let mut runs = Vec::new();
    decode_runs(a.mapping_pairs()?, |r| runs.push(r))?;
    Some((a.lowest_vcn()?, runs))
}

/// 属性の中身。小さければレコード内に、大きければディスクの別の場所にある。
pub enum Content {
    Resident(Vec<u8>),
    NonResident { runs: Vec<Run>, size: u64 },
}

pub fn attribute_list(rec: &[u8]) -> Option<Content> {
    let a = attributes(rec).find(|a| a.kind == ATTR_ATTRIBUTE_LIST)?;
    if let Some(v) = a.value() {
        return Some(Content::Resident(v.to_vec()));
    }
    let mut runs = Vec::new();
    decode_runs(a.mapping_pairs()?, |r| runs.push(r))?;
    Some(Content::NonResident { runs, size: u64_at(a.body, 0x30)? })
}

/// 属性リストから、指定した無名属性の断片が入っているレコードを (開始VCN, レコード番号) で返す。
pub fn pieces_in_list(list: &[u8], wanted: u32) -> Vec<(u64, u64)> {
    let mut out = Vec::new();
    let mut pos = 0;
    while let (Some(kind), Some(len)) = (u32_at(list, pos), u16_at(list, pos + 4)) {
        if len < 0x18 {
            break;
        }
        if kind == wanted && list.get(pos + 6) == Some(&0) {
            if let (Some(vcn), Some(r)) = (u64_at(list, pos + 8), u64_at(list, pos + 0x10)) {
                out.push((vcn, FileRef::from_raw(r).record));
            }
        }
        pos += len as usize;
    }
    out
}

/// FILETIME(1601年起点・100ns) → UNIX秒。範囲外は0(不明)。
pub fn filetime_to_unix(ft: u64) -> u32 {
    (ft / 10_000_000).checked_sub(11_644_473_600).and_then(|s| u32::try_from(s).ok()).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn put(b: &mut [u8], o: usize, v: &[u8]) {
        b[o..o + v.len()].copy_from_slice(v);
    }

    fn resident(kind: u32, value: &[u8]) -> Vec<u8> {
        let len = (0x18 + value.len()).next_multiple_of(8);
        let mut a = vec![0u8; len];
        put(&mut a, 0, &kind.to_le_bytes());
        put(&mut a, 4, &(len as u32).to_le_bytes());
        put(&mut a, 0x10, &(value.len() as u32).to_le_bytes());
        put(&mut a, 0x14, &0x18u16.to_le_bytes());
        put(&mut a, 0x18, value);
        a
    }

    fn non_resident(kind: u32, named: bool, vcn: u64, pairs: &[u8]) -> Vec<u8> {
        let len = (0x40 + pairs.len()).next_multiple_of(8);
        let mut a = vec![0u8; len];
        put(&mut a, 0, &kind.to_le_bytes());
        put(&mut a, 4, &(len as u32).to_le_bytes());
        a[8] = 1;
        a[9] = named as u8;
        put(&mut a, 0x10, &vcn.to_le_bytes());
        put(&mut a, 0x20, &0x40u16.to_le_bytes());
        put(&mut a, 0x40, pairs);
        a
    }

    fn file_name(parent: u64, namespace: u8, name: &str) -> Vec<u8> {
        let utf16: Vec<u8> = name.encode_utf16().flat_map(|c| c.to_le_bytes()).collect();
        let mut v = vec![0u8; 0x42 + utf16.len()];
        put(&mut v, 0, &parent.to_le_bytes());
        v[0x40] = (utf16.len() / 2) as u8;
        v[0x41] = namespace;
        put(&mut v, 0x42, &utf16);
        resident(ATTR_FILE_NAME, &v)
    }

    /// ディスク上の姿(フィックスアップ適用前)のレコードを作る。
    fn record(flags: u16, base: u64, attrs: &[Vec<u8>]) -> Vec<u8> {
        let mut r = vec![0u8; 1024];
        put(&mut r, 0, b"FILE");
        put(&mut r, 4, &0x30u16.to_le_bytes());
        put(&mut r, 6, &3u16.to_le_bytes());
        put(&mut r, 0x10, &7u16.to_le_bytes());
        put(&mut r, 0x14, &0x38u16.to_le_bytes());
        put(&mut r, 0x16, &flags.to_le_bytes());
        put(&mut r, 0x20, &base.to_le_bytes());
        let mut pos = 0x38;
        for a in attrs {
            put(&mut r, pos, a);
            pos += a.len();
        }
        put(&mut r, pos, &ATTR_END.to_le_bytes());
        put(&mut r, 0x18, &((pos + 8) as u32).to_le_bytes());
        // 各セクタ末尾を退避してUSNで上書き
        put(&mut r, 0x30, &0xABCDu16.to_le_bytes());
        for i in 1..=2 {
            let tail = i * SECTOR - 2;
            let orig = [r[tail], r[tail + 1]];
            put(&mut r, 0x30 + i * 2, &orig);
            put(&mut r, tail, &0xABCDu16.to_le_bytes());
        }
        r
    }

    #[test]
    fn runs_with_negative_offset_and_sparse() {
        let mut v = Vec::new();
        // 長さ0x18@0x5634 → スパース0x10 → 長さ0x20@(0x5634-0x10)
        let pairs = [0x21, 0x18, 0x34, 0x56, 0x01, 0x10, 0x11, 0x20, 0xF0, 0x00];
        decode_runs(&pairs, |r| v.push(r)).unwrap();
        assert_eq!(
            v,
            [
                Run { lcn: Some(0x5634), clusters: 0x18 },
                Run { lcn: None, clusters: 0x10 },
                Run { lcn: Some(0x5624), clusters: 0x20 },
            ]
        );
    }

    #[test]
    fn broken_runs_are_rejected() {
        assert!(decode_runs(&[0x21, 0x18], |_| {}).is_none());
        assert!(decode_runs(&[0x11, 0x01, 0xF0, 0x00], |_| {}).is_none(), "負のLCN");
        assert!(decode_runs(&[], |_| {}).is_none());
    }

    #[test]
    fn parses_name_time_and_real_clusters() {
        let mut si = vec![0u8; 0x30];
        put(&mut si, 8, &133_000_000_000_000_000u64.to_le_bytes());
        let mut r = record(
            1,
            0,
            &[
                resident(ATTR_STANDARD_INFORMATION, &si),
                file_name(5 | (5 << 48), 2, "SHORT~1.TXT"),
                file_name(5 | (5 << 48), 1, "長い名前.txt"),
                file_name(99, 1, "hardlink.txt"),
                non_resident(ATTR_DATA, false, 0, &[0x11, 0x08, 0x40, 0x01, 0x80, 0x00]),
                non_resident(ATTR_DATA, true, 0, &[0x11, 0x02, 0x60, 0x00]),
            ],
        );
        assert!(apply_fixup(&mut r));
        let p = parse_record(&r).unwrap();
        let n = p.name.unwrap();
        let name: Vec<u16> =
            n.utf16.chunks(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
        assert_eq!(String::from_utf16_lossy(&name), "長い名前.txt");
        assert_eq!(n.parent, FileRef { record: 5, seq: 5 });
        assert_eq!(p.clusters, 10, "スパース分は数えず、代替ストリームは数える");
        assert_eq!((p.seq, p.is_dir, p.base), (7, false, None));
        assert_eq!(filetime_to_unix(p.modified), 1_655_526_400);
    }

    #[test]
    fn torn_or_unused_records_are_skipped() {
        let mut torn = record(1, 0, &[]);
        torn[1022] ^= 0xFF;
        assert!(!apply_fixup(&mut torn));
        assert!(!apply_fixup(&mut vec![0u8; 1024]));

        let mut unused = record(0, 0, &[]);
        assert!(apply_fixup(&mut unused));
        assert!(parse_record(&unused).is_none());
    }

    #[test]
    fn garbage_never_panics() {
        // 簡易ファジング: 正常なレコードをランダムに壊しても落ちないこと
        let good = record(
            3,
            0,
            &[
                file_name(5, 1, "dir"),
                non_resident(ATTR_DATA, false, 0, &[0x21, 0x18, 0x34, 0x56, 0x00]),
                resident(ATTR_ATTRIBUTE_LIST, &[0x80; 64]),
            ],
        );
        let mut x = 0x2545_F491_4F6C_DD1Du64;
        let mut rnd = || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        for _ in 0..200_000 {
            let mut r = good.clone();
            for _ in 0..1 + rnd() % 6 {
                let i = (rnd() % 220) as usize;
                r[i] = rnd() as u8;
            }
            apply_fixup(&mut r);
            parse_record(&r);
            piece(&r, ATTR_DATA);
            if let Some(Content::Resident(l)) = attribute_list(&r) {
                pieces_in_list(&l, ATTR_DATA);
            }
        }
    }

    #[test]
    fn attribute_list_finds_data_pieces() {
        let entry = |kind: u32, vcn: u64, rec: u64| {
            let mut e = vec![0u8; 0x20];
            put(&mut e, 0, &kind.to_le_bytes());
            put(&mut e, 4, &0x20u16.to_le_bytes());
            put(&mut e, 8, &vcn.to_le_bytes());
            put(&mut e, 0x10, &(rec | (3 << 48)).to_le_bytes());
            e
        };
        let list = [entry(0x10, 0, 0), entry(0x80, 0, 0), entry(0x80, 500, 42)].concat();
        assert_eq!(pieces_in_list(&list, ATTR_DATA), [(0, 0), (500, 42)]);
    }
}
