//! アイコン・バージョン情報・マニフェストをexeに埋め込む。
//!
//! 外部ツールやクレートを増やさずに済むよう、リソースファイル(.res)は自前で組み立てる。

use std::path::Path;

#[path = "src/icon.rs"]
mod icon;

const RT_ICON: u16 = 3;
const RT_GROUP_ICON: u16 = 14;
const RT_VERSION: u16 = 16;
const JAPANESE: u16 = 0x0411;

fn main() {
    for f in ["app.manifest", "build.rs", "src/icon.rs", "Cargo.toml"] {
        println!("cargo:rerun-if-changed={f}");
    }
    let root = std::env::var("CARGO_MANIFEST_DIR").unwrap();
    // ターミナルからは普通のコマンドとして動き(終了を待つ・パイプで渡せる)、
    // ダブルクリックでは黒い画面を出さない、という指定が入っている(Windows 11 24H2以降)
    println!("cargo:rustc-link-arg-bins=/MANIFEST:EMBED");
    println!("cargo:rustc-link-arg-bins=/MANIFESTINPUT:{root}\\app.manifest");
    // DLLはWindowsのシステムフォルダからだけ読む。管理者で動くので、
    // exeと同じ場所(ダウンロードフォルダなど)に置かれた偽物を読まないようにする
    println!("cargo:rustc-link-arg-bins=/DEPENDENTLOADFLAG:0x800");
    // OpenGLが芋づる式に読むDLL(glu32など)には上の指定が効かない。
    // mainで同じ制限をかけたあと、画面を開くときに初めて読むようにする
    println!("cargo:rustc-link-arg-bins=/DELAYLOAD:opengl32.dll");
    println!("cargo:rustc-link-arg-bins=delayimp.lib");

    let res = Path::new(&std::env::var("OUT_DIR").unwrap()).join("app.res");
    std::fs::write(&res, resources()).unwrap();
    println!("cargo:rustc-link-arg-bins={}", res.display());
}

fn resources() -> Vec<u8> {
    let mut out = Vec::new();
    add(&mut out, 0, 0, 0, &[]); // 32ビット形式の目印として、空のものを先頭に置く決まり
    let sizes = [16u32, 20, 24, 32, 40, 48, 64, 256];
    // ICONDIR: 予約、種類(1=アイコン)、個数
    let mut group = words(&[0, 1, sizes.len() as u16]);
    for (i, n) in sizes.into_iter().enumerate() {
        let id = i as u16 + 1;
        let image = icon_image(n);
        // 幅、高さ(256は0と書く)、色数、予約、面数、色深度、バイト数、番号
        group.extend([n as u8, n as u8, 0, 0]);
        group.extend(words(&[1, 32]));
        group.extend((image.len() as u32).to_le_bytes());
        group.extend(words(&[id]));
        add(&mut out, RT_ICON, id, 0, &image);
    }
    add(&mut out, RT_GROUP_ICON, 1, 0, &group);
    add(&mut out, RT_VERSION, 1, JAPANESE, &version_info());
    out
}

fn words(v: &[u16]) -> Vec<u8> {
    v.iter().flat_map(|w| w.to_le_bytes()).collect()
}

fn align(v: &mut Vec<u8>) {
    v.resize(v.len().next_multiple_of(4), 0);
}

/// リソース1つ。見出し(32バイト)と中身。
fn add(out: &mut Vec<u8>, kind: u16, id: u16, language: u16, data: &[u8]) {
    out.extend((data.len() as u32).to_le_bytes());
    out.extend(32u32.to_le_bytes());
    out.extend(words(&[0xffff, kind, 0xffff, id]));
    out.extend([0; 4]); // データの版
    out.extend(words(&[if kind == 0 { 0 } else { 0x1030 }, language]));
    out.extend([0; 8]); // 版、特性
    out.extend(data);
    align(out);
}

/// アイコン1枚。下の行から順に並ぶBGRAと、使われない1ビットの抜き型。
fn icon_image(n: u32) -> Vec<u8> {
    let mut out = Vec::new();
    for v in [40, n, n * 2] {
        out.extend(v.to_le_bytes());
    }
    out.extend(words(&[1, 32]));
    out.extend([0; 24]);
    let rgba = icon::draw(n);
    for row in rgba.chunks_exact(n as usize * 4).rev() {
        out.extend(row.chunks_exact(4).flat_map(|p| [p[2], p[1], p[0], p[3]]));
    }
    out.extend(vec![0; (n.div_ceil(32) * 4 * n) as usize]);
    out
}

/// エクスプローラーのプロパティや、管理者の確認画面に出る情報。
fn version_info() -> Vec<u8> {
    let var = |k: &str| std::env::var(k).unwrap();
    let version = var("CARGO_PKG_VERSION");
    let part = |k: &str| var(k).parse::<u32>().unwrap();
    let high = part("CARGO_PKG_VERSION_MAJOR") << 16 | part("CARGO_PKG_VERSION_MINOR");
    let low = part("CARGO_PKG_VERSION_PATCH") << 16;
    // 署名、構造の版、ファイルの版、製品の版、フラグの範囲、フラグ、OS(NT)、種類(アプリ)、…
    let fixed: Vec<u8> = [0xfeef_04bd, 0x1_0000, high, low, high, low, 0x3f, 0, 0x4_0004, 1, 0, 0, 0]
        .into_iter()
        .flat_map(|v: u32| v.to_le_bytes())
        .collect();
    let strings = [
        ("FileDescription", "SSDチェック"),
        ("FileVersion", &version),
        ("InternalName", "ssd-check"),
        ("LegalCopyright", "© 2026 kanzaki923 (MIT License)"),
        ("OriginalFilename", "ssd-check.exe"),
        ("ProductName", "SSDチェック"),
        ("ProductVersion", &version),
    ];
    let strings = strings.map(|(k, v)| {
        let value: Vec<u16> = v.encode_utf16().chain([0]).collect();
        entry(k, true, value.len(), &words(&value), &[])
    });
    let table = entry("041104B0", true, 0, &[], &strings);
    let translation = entry("Translation", false, 4, &words(&[JAPANESE, 1200]), &[]);
    let children = [entry("StringFileInfo", true, 0, &[], &[table]), entry("VarFileInfo", true, 0, &[], &[translation])];
    entry("VS_VERSION_INFO", false, fixed.len(), &fixed, &children)
}

/// バージョン情報の入れ子の1段。`length` は文字列なら文字数、それ以外はバイト数。
fn entry(key: &str, text: bool, length: usize, value: &[u8], children: &[Vec<u8>]) -> Vec<u8> {
    let mut out = words(&[0, length as u16, text as u16]);
    out.extend(key.encode_utf16().chain([0]).flat_map(u16::to_le_bytes));
    align(&mut out);
    out.extend(value);
    for c in children {
        align(&mut out);
        out.extend(c);
    }
    let len = out.len() as u16;
    out[..2].copy_from_slice(&len.to_le_bytes());
    out
}
