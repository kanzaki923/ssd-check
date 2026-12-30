//! テキストとJSONの出力。画面の「書き出し」とコマンドラインで使う。

use std::fmt::Write;

use crate::fmt::{bytes, count, percent};
use crate::scan::{Drive, ScanResult};
use crate::tree::Tree;
use crate::win;

/// 画面で見ているフォルダの内訳を、人に渡せる形のテキストにする。
pub fn summary(d: &Drive, r: &ScanResult, folder: u32, depth: usize) -> String {
    let t = &r.tree;
    let mut out = String::new();
    let name = if d.label.is_empty() { format!("{}:", d.letter) } else { format!("{}: {}", d.letter, d.label) };
    let _ = writeln!(
        out,
        "{name}  全 {} / 使用 {} / 空き {}（{} 調べ）",
        bytes(d.total),
        bytes(d.used()),
        bytes(d.free),
        win::local_time(r.finished),
    );
    let _ = writeln!(out, "{}階層まで・全体の1%未満は省略\n", depth);
    if folder != t.root {
        // 途中のフォルダを書き出すときは、何に対する1%かを取り違えないように書き直す
        out = out.replace("全体の1%未満は省略", "このフォルダの1%未満は省略（割合はドライブ全体に対するもの）");
    }
    out + &outline(t, folder, depth)
}

/// `folder` 以下の大きいものを `depth` 階層まで、字下げつきで並べる。
fn outline(t: &Tree, folder: u32, depth: usize) -> String {
    enum Line {
        Item(u32, usize),
        Rest { count: usize, size: u64, level: usize },
    }
    let whole = t.node(t.root).size;
    let min = (t.node(folder).size / 100).max(1);
    let mut out = String::from("   サイズ    割合  名前\n");
    let mut stack = vec![Line::Item(folder, 0)];
    while let Some(line) = stack.pop() {
        let (size, level, name) = match line {
            Line::Rest { count: n, size, level } => (size, level, format!("（他 {}件）", count(n as u64))),
            Line::Item(i, level) => {
                let kids = t.children(i);
                let big = kids.iter().take_while(|&&c| t.node(c).size >= min).count();
                if level < depth && big > 0 {
                    let rest: u64 = kids[big..].iter().map(|&c| t.node(c).size).sum();
                    if rest > 0 {
                        stack.push(Line::Rest { count: kids.len() - big, size: rest, level: level + 1 });
                    }
                    stack.extend(kids[..big].iter().rev().map(|&c| Line::Item(c, level + 1)));
                }
                let mut name = if level == 0 { t.path(i) } else { t.name(i).to_owned() };
                if t.node(i).is_dir() && !name.ends_with('\\') {
                    name.push('\\');
                }
                (t.node(i).size, level, name)
            }
        };
        let _ = writeln!(out, "{:>9}  {:>6}  {}{name}", bytes(size), percent(size, whole), "  ".repeat(level));
    }
    out
}

/// `--list` の表。
pub fn drive_table(drives: &[Drive]) -> String {
    let mut out = String::from("      種類  形式       全体       使用       空き  名前\n");
    for d in drives {
        let _ = writeln!(
            out,
            "{}:    {:<4}  {:<5}  {:>8}   {:>8}   {:>8}  {}",
            d.letter,
            d.kind().unwrap_or("?"),
            d.fs,
            bytes(d.total),
            bytes(d.used()),
            bytes(d.free),
            d.label,
        );
    }
    out
}

/// JSON全体。`drives` は `drive_json` をカンマでつないだもの。
pub fn json_document(drives: &str) -> String {
    format!("{{\"tool\":\"ssd-check\",\"version\":\"{}\",\"drives\":[\n{drives}\n]}}\n", env!("CARGO_PKG_VERSION"))
}

/// ドライブ1つ分のJSON。調べた結果があれば、`folder` 以下の内訳もつける。
pub fn drive_json(d: &Drive, scan: Option<(&ScanResult, u32, usize)>) -> String {
    let mut out = format!(
        "{{\"drive\":\"{}\",\"label\":{},\"file_system\":{},\"kind\":{},\"total_bytes\":{},\"used_bytes\":{},\"free_bytes\":{}",
        d.letter,
        json_string(&d.label),
        json_string(&d.fs),
        d.kind().map_or("null".into(), json_string),
        d.total,
        d.used(),
        d.free,
    );
    if let Some((r, folder, depth)) = scan {
        let _ = write!(
            out,
            ",\"scanned_at\":\"{}\",\"seconds\":{:.2},\"method\":\"{}\",\"entries\":{},\"unreadable_folders\":{},\"tree\":",
            win::utc_iso(r.finished),
            r.elapsed.as_secs_f64(),
            if r.via_mft { "mft" } else { "walk" },
            r.tree.len(),
            r.denied,
        );
        let min = (r.tree.node(folder).size / 100).max(1);
        json_node(&mut out, &r.tree, folder, depth, min, true);
    }
    out.push('}');
    out
}

fn json_node(out: &mut String, t: &Tree, i: u32, depth: usize, min: u64, top: bool) {
    let n = t.node(i);
    let _ = write!(out, "{{\"name\":{}", json_string(t.name(i)));
    if top {
        let _ = write!(out, ",\"path\":{}", json_string(&t.path(i)));
    }
    let kind = if n.is_dir() { "folder" } else { "file" };
    let _ = write!(out, ",\"type\":\"{kind}\",\"size_bytes\":{}", n.size);
    if n.modified > 0 {
        let _ = write!(out, ",\"modified\":\"{}\"", win::utc_iso(n.modified));
    }
    if n.is_dir() {
        // 載せないものは件数と合計だけ残す。フォルダ自体の管理領域もここに含め、
        // childrenとothersを足せば必ず親の大きさになるようにする
        let kids = t.children(i);
        let big = if depth == 0 { 0 } else { kids.iter().take_while(|&&c| t.node(c).size >= min).count() };
        let _ = write!(out, ",\"files\":{},\"children\":[", n.files);
        for (k, &c) in kids[..big].iter().enumerate() {
            if k > 0 {
                out.push(',');
            }
            json_node(out, t, c, depth - 1, min, false);
        }
        let rest = n.size - kids[..big].iter().map(|&c| t.node(c).size).sum::<u64>();
        let _ = write!(out, "],\"others\":{{\"count\":{},\"size_bytes\":{rest}}}", kids.len() - big);
    }
    out.push('}');
}

/// JSONの文字列。日本語なども \\uXXXX にして、受け取る側の文字コードによらず読めるようにする。
pub fn json_string(s: &str) -> String {
    let mut out = String::from("\"");
    for c in s.encode_utf16() {
        match u8::try_from(c) {
            Ok(b'"') => out.push_str("\\\""),
            Ok(b'\\') => out.push_str("\\\\"),
            Ok(b @ 0x20..=0x7e) => out.push(b as char),
            _ => {
                let _ = write!(out, "\\u{c:04x}");
            }
        }
    }
    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tree::{Batch, F_DIR, Raw};

    #[test]
    fn json_sizes_add_up() {
        // フォルダ自体も管理領域を使うので、中身の合計は親より少し小さい
        let items = [
            (0, 0, 4096, F_DIR, ""),
            (1, 0, 4096, F_DIR, "sub"),
            (2, 1, 900_000, 0, "big"),
            (3, 1, 10, 0, "tiny"),
            (4, 0, 50_000, 0, "top"),
        ];
        let mut b = Batch::default();
        for (id, parent, size, flags, name) in items {
            let (name_off, name_len) = b.push_name(name.encode_utf16());
            b.raws.push(Raw { id, parent, size, modified: 0, name_off, name_len, flags });
        }
        let t = Tree::build(vec![b], 0, 5, "X:");
        let json = |depth| {
            let mut out = String::new();
            json_node(&mut out, &t, t.root, depth, t.node(t.root).size / 100, false);
            out
        };
        assert_eq!(t.node(t.root).size, 958_202);
        assert_eq!(
            json(2),
            concat!(
                r#"{"name":"X:","type":"folder","size_bytes":958202,"files":3,"children":["#,
                r#"{"name":"sub","type":"folder","size_bytes":904106,"files":2,"children":["#,
                r#"{"name":"big","type":"file","size_bytes":900000}"#,
                r#"],"others":{"count":1,"size_bytes":4106}},"#,
                r#"{"name":"top","type":"file","size_bytes":50000}"#,
                r#"],"others":{"count":0,"size_bytes":4096}}"#,
            )
        );
        assert!(json(0).ends_with(r#""children":[],"others":{"count":2,"size_bytes":958202}}"#));
    }

    #[test]
    fn escapes_json() {
        assert_eq!(json_string("C:\\a\"b"), r#""C:\\a\"b""#);
        assert_eq!(json_string("写\n😀"), r#""\u5199\u000a\ud83d\ude00""#);
    }
}
