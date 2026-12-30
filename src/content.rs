//! ファイルの中身を読んで、同じかどうかを確かめる。読むだけで、書き込みはしない。

use std::fs::File;
use std::io;
use std::os::windows::fs::FileExt;

use crate::walk::ATTR_REMOTE;
use crate::win::{self, Access, AlignedBuf, FileInfo, Sha256};

/// これ以下のファイルは、最初から全部読む。
pub const SMALL: u64 = 64 << 10;
/// 進み具合を計算するとき、ファイルを1つ開く手間を、これだけ読むのと同じとみなす。
/// 初めて開くファイルにはウイルス対策ソフトの検査が入るので、見かけよりずっと重い。
pub const OPEN_COST: u64 = 1 << 20;
/// 大きいファイルを見分けるために、先に読む部分(先頭・まん中・末尾)の長さ。
const PIECE: usize = 16 << 10;
const CHUNK: usize = 1 << 20;
/// これ以上の大きさなら、キャッシュを通さずに読む。
const DIRECT: u64 = 1 << 20;

pub type Digest = [u8; 32];

/// 1スレッドにつき1つ使う、読み込み用の場所。
pub struct Reader {
    a: AlignedBuf,
    b: AlignedBuf,
}

impl Reader {
    pub fn new() -> Self {
        Self { a: AlignedBuf::new(CHUNK), b: AlignedBuf::new(CHUNK) }
    }

    /// 小さいファイルなら全体、大きければ3か所の指紋。
    pub fn sample(&mut self, path: &str, size: u64) -> io::Result<(Digest, FileInfo)> {
        let (file, info) = open(path, size, Access::Pieces)?;
        let mut h = Sha256::new()?;
        if size <= SMALL {
            h.update(read_at(&file, self.a.get(), 0, size as usize)?)?;
        } else {
            for at in spots(size) {
                h.update(read_at(&file, self.a.get(), at, PIECE)?)?;
            }
        }
        Ok((h.finish()?, info))
    }

    /// 全体の指紋。`step` は読んだ量を受け取り、続けてよければ true を返す。
    pub fn digest(&mut self, path: &str, size: u64, step: impl Fn(u64) -> bool) -> io::Result<Digest> {
        let (file, _) = open(path, size, whole(size))?;
        let mut h = Sha256::new()?;
        each_chunk(size, step, |at, n| {
            h.update(read_at(&file, self.a.get(), at, n)?)?;
            Ok(true)
        })?;
        h.finish()
    }

    /// 2つを直接くらべる。違うところが見つかった時点で終わる。
    /// `all` でなければ、大きいファイルは3か所だけを見る。
    pub fn same(&mut self, a: &str, b: &str, size: u64, all: bool, step: impl Fn(u64) -> bool) -> io::Result<bool> {
        if size > SMALL {
            let (fa, fb) = (open(a, size, Access::Pieces)?.0, open(b, size, Access::Pieces)?.0);
            for at in spots(size) {
                if !self.same_at(&fa, &fb, at, PIECE)? {
                    return Ok(false);
                }
            }
            if !all {
                return Ok(true);
            }
        }
        let (fa, fb) = (open(a, size, whole(size))?.0, open(b, size, whole(size))?.0);
        each_chunk(size, step, |at, n| self.same_at(&fa, &fb, at, n))
    }

    /// 開いてあるもの同士を、最初から最後までくらべる。`is_large` なら、キャッシュを通さずに開いておくこと。
    pub fn same_open(&mut self, a: &File, b: &File, size: u64, step: impl Fn(u64) -> bool) -> io::Result<bool> {
        each_chunk(size, step, |at, n| self.same_at(a, b, at, n))
    }

    fn same_at(&mut self, fa: &File, fb: &File, at: u64, n: usize) -> io::Result<bool> {
        Ok(read_at(fa, self.a.get(), at, n)? == read_at(fb, self.b.get(), at, n)?)
    }
}

/// キャッシュを通さずに読むほうがよい大きさか。
pub fn is_large(size: u64) -> bool {
    size >= DIRECT
}

fn whole(size: u64) -> Access {
    if is_large(size) { Access::Direct } else { Access::Whole }
}

/// 先頭から順に `f` へ渡す。`f` が false を返したら、そこで終わって false を返す。
fn each_chunk(size: u64, step: impl Fn(u64) -> bool, mut f: impl FnMut(u64, usize) -> io::Result<bool>) -> io::Result<bool> {
    let mut at = 0;
    while at < size {
        let n = (size - at).min(CHUNK as u64);
        if !f(at, n as usize)? {
            return Ok(false);
        }
        at += n;
        if !step(n) {
            return Err(io::ErrorKind::Interrupted.into());
        }
    }
    Ok(true)
}

fn spots(size: u64) -> [u64; 3] {
    let last = size - PIECE as u64;
    [0, last / 2, last]
}

/// 一覧を取ったときから変わったものや、読むとダウンロードが始まるものは断る。
fn open(path: &str, size: u64, access: Access) -> io::Result<(File, FileInfo)> {
    let file = win::open_content(path, access)?;
    let info = win::file_info(&file)?;
    if info.size != size || info.attributes & ATTR_REMOTE != 0 {
        return Err(io::Error::other("一覧を取ったときと状態が違います"));
    }
    Ok((file, info))
}

/// `at` から `n` バイトを読む。キャッシュを通さない場合に備えて、いつも `ALIGN` の倍数で頼み、
/// ファイルの終わりではみ出した分は捨てる。
fn read_at<'a>(file: &File, buf: &'a mut [u8], at: u64, n: usize) -> io::Result<&'a [u8]> {
    let ask = n.next_multiple_of(win::ALIGN);
    let mut have = 0;
    while have < n {
        let got = file.seek_read(&mut buf[have..ask], at + have as u64)?;
        // 中途半端な長さで返ってくるのは、ファイルの終わりだけのはず
        if got == 0 || (have + got < n && got % win::ALIGN != 0) {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        have += got;
    }
    Ok(&buf[..n])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::folder::tests::Temp;

    #[test]
    fn tells_contents_apart() {
        let t = Temp::new("content");
        let mut data: Vec<u8> = (0..3_000_000u32).map(|i| (i % 251) as u8).collect();
        let size = data.len() as u64;
        t.put("a", &data);
        t.put("copy", &data);
        data[700_000] ^= 1; // 3か所のどれにも入らない場所
        t.put("b", &data);
        let (a, b, copy) = (t.path("a"), t.path("b"), t.path("copy"));
        let mut r = Reader::new();
        let go = |_| true;
        assert_eq!(r.sample(&a, size).unwrap().0, r.sample(&b, size).unwrap().0, "3か所だけでは気づけない");
        assert_ne!(r.digest(&a, size, go).unwrap(), r.digest(&b, size, go).unwrap());
        assert_eq!(r.digest(&a, size, go).unwrap(), r.digest(&copy, size, go).unwrap());
        assert!(!r.same(&a, &b, size, true, go).unwrap());
        assert!(r.same(&a, &copy, size, true, go).unwrap());
        assert!(r.same(&a, &b, size, false, go).unwrap());
        assert!(r.digest(&a, size, |_| false).is_err(), "中止できる");
        assert!(r.sample(&a, size + 1).is_err(), "大きさが変わっていたら読まない");
    }

    #[test]
    fn every_size_is_read_to_the_end() {
        let t = Temp::new("sizes");
        let mut r = Reader::new();
        for size in [1, 4095, 4096, 4097, SMALL, SMALL + 1, DIRECT - 1, DIRECT, DIRECT + 1, 2 * DIRECT + 4096, 2 * DIRECT + 5000] {
            let mut data = vec![3u8; size as usize];
            t.put("a", &data);
            *data.last_mut().unwrap() ^= 1;
            t.put("b", &data);
            let (a, b) = (t.path("a"), t.path("b"));
            assert_ne!(r.digest(&a, size, |_| true).unwrap(), r.digest(&b, size, |_| true).unwrap(), "{size}");
            assert!(!r.same(&a, &b, size, true, |_| true).unwrap(), "{size}");
            assert!(r.same(&a, &a, size, true, |_| true).unwrap(), "{size}");
        }
    }

    #[test]
    fn digest_is_sha256() {
        let t = Temp::new("sha");
        t.put("abc", "abc");
        let d = Reader::new().digest(&t.path("abc"), 3, |_| true).unwrap();
        let hex: String = d.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(hex, "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
    }
}
