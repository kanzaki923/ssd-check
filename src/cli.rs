//! コマンドライン操作。
//!
//! NTFSを速く調べるには管理者権限がいるので、必要なときだけ自分を管理者として起動し、
//! 調査だけを任せる。結果はパイプで受け取り、ファイルに書くのは普段の権限のまま行う。

use std::collections::HashSet;
use std::io::{self, IsTerminal, Read, Write};
use std::path::{Component, Path, PathBuf, Prefix};
use std::process::ExitCode;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::diff::{self, Diff};
use crate::dupes;
use crate::folder::{Folder, locate, tidy};
use crate::report;
use crate::scan::{self, Drive, Progress, ScanResult};
use crate::tree::clean;
use crate::{ui, win};

pub const VERSION: &str = concat!("ssd-check ", env!("CARGO_PKG_VERSION"));

pub const HELP: &str = "\
SSDのどのフォルダが容量を使っているかを調べる(コマンドでは見るだけで、削除や変更はしない)

使い方:
  ssd-check [場所]                      画面を開く
  ssd-check [場所...] <出力>...         調べて書き出す(画面は出ない)
  ssd-check --list [<出力>...]          ドライブの一覧(スキャンしないので一瞬)
  ssd-check --diff <左> <右> [<出力>...]  2つのフォルダをくらべる
  ssd-check --dupes <場所> [<出力>...]    中身が同じファイルを探す
                                        どちらも <出力> がなければ画面を開く

場所:
  C  C:  C:\\Users  .                    ドライブ、またはフォルダ。書き出しで省略すると全SSD

出力(組み合わせ可):
  --text  <保存先>                      読みやすいテキスト
  --json  <保存先>                      スクリプト向けのJSON
  --image <保存先>                      画面と同じ見た目のPNG
                                        保存先が - なら標準出力(--imageを除く)
                                        保存先がフォルダなら、名前は自動でつく

オプション:
  --depth <1-20>                        何階層まで出すか(既定 5。画像は最大 8)
  --size <幅>x<高さ>                    画像の大きさ(既定 1920x1080)
  --verify                              --diffで、サイズと日時が同じものも中身まで確かめる
  --no-elevate                          管理者の確認を出さない(NTFSは遅い方法で調べる)
  -V, --version                         バージョン
  -h, --help                            この説明

終了コード: 0 成功 / 1 調べられない・書けないものがあった / 2 指定の間違い

例:
  ssd-check --list
  ssd-check C --text -
  ssd-check C D --json usage.json --image D:\\logs\\
  ssd-check C:\\Users --text users.txt --depth 3
  ssd-check --diff D:\\photo E:\\backup\\photo --text -
  ssd-check --dupes D:\\photo
";

const EXIT_FAILED: u8 = 1;
const EXIT_USAGE: u8 = 2;

/// 調べる場所。`folders` はドライブ直下からのフォルダ名の並び。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Target {
    pub letter: char,
    pub folders: Vec<String>,
}

impl Target {
    pub fn parse(s: &str) -> Result<Self, String> {
        let b = s.trim_end_matches(['\\', '/']).as_bytes();
        // "C" や "C:" は、カレントフォルダでなくドライブ全体を指すことにする
        if let [c] | [c, b':'] = b {
            if c.is_ascii_alphabetic() {
                return Ok(Self { letter: c.to_ascii_uppercase() as char, folders: vec![] });
            }
        }
        let bad = || format!("場所として読み取れません: {s}");
        let full = std::path::absolute(s).map_err(|_| bad())?;
        let mut parts = full.components();
        let letter = match parts.next() {
            Some(Component::Prefix(p)) => match p.kind() {
                Prefix::Disk(c) | Prefix::VerbatimDisk(c) => c.to_ascii_uppercase() as char,
                _ => return Err(format!("ネットワーク上の場所は調べられません: {s}")),
            },
            _ => return Err(bad()),
        };
        let folders = parts
            .filter_map(|c| match c {
                Component::Normal(n) => Some(n.to_string_lossy().into_owned()),
                _ => None,
            })
            .collect();
        Ok(Self { letter, folders })
    }

    fn path(&self) -> String {
        format!("{}:\\{}", self.letter, self.folders.join("\\"))
    }
}

/// 容量を調べる以外の機能と、その対象。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Tool {
    Diff(String, String),
    Dupes(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Dest {
    Stdout,
    Path(PathBuf),
}

impl Dest {
    /// フォルダを指しているか(名前を自動でつけるか)。
    fn as_folder(&self) -> Option<&Path> {
        match self {
            Dest::Path(p) if p.is_dir() || p.to_string_lossy().ends_with(['\\', '/']) => Some(p),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Job {
    pub list: bool,
    pub tool: Option<Tool>,
    pub verify: bool,
    pub targets: Vec<Target>,
    pub text: Option<Dest>,
    pub json: Option<Dest>,
    pub image: Option<Dest>,
    pub depth: usize,
    pub size: [u32; 2],
    pub elevate: bool,
    /// 管理者側として動くときの、結果の送り先。
    pub pipe: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Command {
    Help,
    Version,
    Open { target: Option<Target>, tool: Option<Tool>, elevate: bool },
    Run(Job),
}

pub fn parse(args: &[String]) -> Result<Command, String> {
    let mut job = Job {
        list: false,
        tool: None,
        verify: false,
        targets: vec![],
        text: None,
        json: None,
        image: None,
        depth: 5,
        size: [1920, 1080],
        elevate: true,
        pipe: None,
    };
    let mut tuned = None;
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        // --text=FILE の書き方も受け付ける
        let (name, inline) = match arg.split_once('=') {
            Some((n, v)) if n.starts_with("--") => (n, Some(v.to_owned())),
            _ => (arg.as_str(), None),
        };
        let mut value = |what: &str| {
            inline.clone().or_else(|| it.next().cloned()).filter(|v| !v.is_empty()).ok_or(format!("{name} には{what}が必要です"))
        };
        let dest = |v: String| if v == "-" { Dest::Stdout } else { Dest::Path(v.into()) };
        const TO: &str = "保存先(画面に出すなら - )";
        match name {
            "-h" | "--help" | "/?" => return Ok(Command::Help),
            "-V" | "--version" => return Ok(Command::Version),
            "--list" => job.list = true,
            "--no-elevate" => job.elevate = false,
            "--verify" => job.verify = true,
            "--diff" | "--dupes" if job.tool.is_some() => return Err("--diff と --dupes は、どちらか1つだけ使えます".into()),
            "--diff" => job.tool = Some(Tool::Diff(folder(value("左のフォルダ")?)?, folder(value("右のフォルダ")?)?)),
            "--dupes" => job.tool = Some(Tool::Dupes(folder(value("フォルダ")?)?)),
            "--text" | "--report" => job.text = Some(dest(value(TO)?)),
            "--json" => job.json = Some(dest(value(TO)?)),
            "--image" => job.image = Some(dest(value("保存先")?)),
            "--pipe" => job.pipe = Some(value("名前")?),
            "--depth" => {
                let v = value("数字")?;
                job.depth = v.parse().ok().filter(|d| (1..=20).contains(d)).ok_or(format!("--depth は1〜20で指定してください: {v}"))?;
                tuned = Some("--depth");
            }
            "--size" => {
                let v = value("大きさ")?;
                let size = v.split_once(['x', 'X']).and_then(|(w, h)| Some([w.parse().ok()?, h.parse().ok()?]));
                job.size = size
                    .filter(|[w, h]| (1000..=7680).contains(w) && (600..=4320).contains(h))
                    .ok_or(format!("--size は1000x600〜7680x4320で指定してください: {v}"))?;
                tuned = Some("--size");
            }
            _ if name.starts_with('-') => return Err(format!("知らないオプションです: {arg}")),
            _ => job.targets.push(Target::parse(arg)?),
        }
    }

    let outputs = [&job.text, &job.json, &job.image].into_iter().flatten().count();
    if job.pipe.is_some() {
        return Ok(Command::Run(job));
    }
    if job.image == Some(Dest::Stdout) {
        return Err("--image の保存先に - は使えません。ファイルかフォルダを指定してください".into());
    }
    if job.text == Some(Dest::Stdout) && job.json == Some(Dest::Stdout) {
        return Err("--text と --json の両方を標準出力には出せません".into());
    }
    if job.verify && !matches!(job.tool, Some(Tool::Diff(..))) {
        return Err("--verify は --diff と一緒に使います".into());
    }
    if job.tool.is_some() {
        if job.list || job.image.is_some() || tuned.is_some() || !job.targets.is_empty() {
            return Err("--diff や --dupes と一緒に使えるのは --text と --json だけです".into());
        }
        if outputs > 0 {
            return Ok(Command::Run(job));
        }
        if job.verify {
            return Err("--verify は --text や --json と一緒に使います(画面では「中身も全部確かめる」で)".into());
        }
        return Ok(Command::Open { target: None, tool: job.tool, elevate: job.elevate });
    }
    if job.list {
        if job.image.is_some() || !job.targets.is_empty() {
            return Err("--list と一緒に使えるのは --text と --json だけです".into());
        }
        if outputs == 0 {
            job.text = Some(Dest::Stdout);
        }
        return Ok(Command::Run(job));
    }
    if outputs > 0 {
        return Ok(Command::Run(job));
    }
    if let Some(t) = tuned {
        return Err(format!("{t} は --text / --json / --image と一緒に使います"));
    }
    if job.targets.len() > 1 {
        return Err("画面で開ける場所は1つだけです。書き出すなら --text などを付けてください".into());
    }
    Ok(Command::Open { target: job.targets.pop(), tool: None, elevate: job.elevate })
}

/// コマンドで指定されたフォルダを、どこから見ても同じ場所を指す形にする。
fn folder(s: String) -> Result<String, String> {
    let s = tidy(&s);
    let full = std::path::absolute(&s).map_err(|_| format!("場所として読み取れません: {s}"))?;
    Ok(tidy(&full.display().to_string()))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Text,
    Json,
    Image,
}

/// 場所1つぶんの、できあがった中身。
#[derive(Debug, PartialEq, Eq)]
struct Output {
    kind: Kind,
    /// 自動で名前をつけるときに使う "C_Users_20261227-0044" のような部分。
    stem: String,
    data: Vec<u8>,
}

/// 作業中の連絡。
enum Note {
    Progress(String),
    Warn(String),
}

struct Outcome {
    outputs: Vec<Output>,
    ok: bool,
}

pub fn run(job: Job) -> ExitCode {
    if let Some(name) = &job.pipe {
        return serve(&job, name);
    }
    if let Err(e) = check_destinations(&job) {
        complain(&format!("{e}\n"));
        return ExitCode::from(EXIT_USAGE);
    }
    if win::is_elevated() {
        win::distrust_junctions();
    }
    let mut console = Console { live: io::stderr().is_terminal(), shown: false };
    let mut note = |n| console.show(n);
    if let Some(tool) = &job.tool {
        let made = use_tool(&job, tool, &mut note);
        console.clear();
        return match made.and_then(|outputs| deliver(&job, &outputs)) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                complain(&format!("{e}\n"));
                ExitCode::from(EXIT_FAILED)
            }
        };
    }
    let drives = scan::list_drives();
    let outcome = if job.list {
        Ok(list(&job, &drives))
    } else if job.elevate && !win::is_elevated() && pick(&job, &drives).iter().any(|d| d.fs == "NTFS") {
        via_admin(&job, &mut note).unwrap_or_else(|| Ok(produce(&job, false, &mut note)))
    } else {
        Ok(produce(&job, win::is_elevated(), &mut note))
    };
    console.clear();
    let failed = match outcome {
        Err(e) => Some(e),
        Ok(o) => deliver(&job, &o.outputs).err().or((!o.ok).then(String::new)),
    };
    match failed {
        None => ExitCode::SUCCESS,
        Some(e) => {
            if !e.is_empty() {
                complain(&format!("{e}\n"));
            }
            ExitCode::from(EXIT_FAILED)
        }
    }
}

/// 比較や重複さがしをして、頼まれた形式の中身を作る。
fn use_tool(job: &Job, tool: &Tool, note: &mut dyn FnMut(Note)) -> Result<Vec<Output>, String> {
    let warn = |note: &mut dyn FnMut(Note), n: usize, what: &str| {
        if n > 0 {
            note(Note::Warn(format!("{what}が {n} あります(結果に含まれません)")));
        }
    };
    let (text, json) = match tool {
        Tool::Diff(left, right) => {
            if locate(left)? == locate(right)? {
                return Err("左と右が同じフォルダです".into());
            }
            let (l, r) = watch(note, "フォルダを調べています", |p| {
                std::thread::scope(|s| {
                    let other = s.spawn(|| Folder::scan(right, false, p));
                    let left = Folder::scan(left, false, p);
                    (left, other.join().unwrap_or_else(|_| Err("予期しないエラーが起きました".into())))
                })
            })?;
            let (mut d, mut checks) = Diff::new(Arc::new(l?), Arc::new(r?));
            if job.verify {
                checks.iter_mut().for_each(|c| c.all = true);
                checks.extend(d.doubts());
            }
            let found = Mutex::new(vec![]);
            watch(note, "中身をくらべています", |p| {
                diff::verify(&d.left, &d.right, checks, p, &|v| found.lock().unwrap().extend(v));
            })?;
            for (check, same) in found.into_inner().unwrap() {
                d.settle(check, same);
            }
            warn(note, d.left.denied + d.right.denied, "開けないフォルダ");
            let now = win::now();
            (diff::text(&d, now), diff::json(&d, now))
        }
        Tool::Dupes(path) => {
            let f = watch(note, "ファイルの一覧を作っています", |p| Folder::scan(path, true, p))??;
            let r = watch(note, "中身をくらべています", |p| dupes::search(&f, p, &|_| {}))?;
            warn(note, f.denied, "開けないフォルダ");
            warn(note, r.unreadable, "読めないファイル");
            warn(note, dupes::cloud_files(&f), "クラウドだけにあるファイル");
            let now = win::now();
            (dupes::text(&f, &r, now), dupes::json(&f, &r, now))
        }
    };
    let stem = format!("{}_{}", if matches!(tool, Tool::Diff(..)) { "diff" } else { "dupes" }, win::local_time(win::now()).replace(['/', ':'], "").replace(' ', "-"));
    let all = [(Kind::Text, &job.text, text), (Kind::Json, &job.json, json)];
    let wanted = all.into_iter().filter(|a| a.1.is_some());
    Ok(wanted.map(|(kind, _, s)| Output { kind, stem: stem.clone(), data: s.into_bytes() }).collect())
}

/// 進み具合を出しながら、別スレッドの仕事が終わるのを待つ。
fn watch<T: Send>(note: &mut dyn FnMut(Note), what: &str, work: impl FnOnce(&Progress) -> T + Send) -> Result<T, String> {
    let progress = Progress::default();
    std::thread::scope(|s| {
        let worker = s.spawn(|| work(&progress));
        while !worker.is_finished() {
            note(Note::Progress(format!("{what}… {}", progress.describe())));
            // 小さなフォルダなら一瞬で終わるので、待ちすぎない
            std::thread::sleep(Duration::from_millis(5));
        }
        worker.join().map_err(|_| "予期しないエラーが起きました".into())
    })
}

/// 時間のかかる調査や管理者の確認より前に、保存できない指定を断る。
fn check_destinations(job: &Job) -> Result<(), String> {
    for dest in [&job.text, &job.json, &job.image].into_iter().flatten() {
        let Dest::Path(p) = dest else { continue };
        let folder = match dest.as_folder() {
            Some(f) => f,
            None => p.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new(".")),
        };
        if !folder.is_dir() {
            return Err(format!("保存先のフォルダがありません: {}", folder.display()));
        }
    }
    if job.image.as_ref().is_some_and(|d| d.as_folder().is_none()) && job.targets.len() != 1 {
        return Err("場所が複数のとき、--image の保存先はフォルダにしてください".into());
    }
    Ok(())
}

/// 対象のドライブ。指定がなければ全SSD。
fn pick<'a>(job: &Job, drives: &'a [Drive]) -> Vec<&'a Drive> {
    drives
        .iter()
        .filter(|d| match job.targets.as_slice() {
            [] => d.ssd == Some(true),
            t => t.iter().any(|t| t.letter == d.letter),
        })
        .collect()
}

fn list(job: &Job, drives: &[Drive]) -> Outcome {
    let mut outputs = Vec::new();
    let mut add = |kind, data: String| outputs.push(Output { kind, stem: "drives".into(), data: data.into_bytes() });
    if job.text.is_some() {
        add(Kind::Text, report::drive_table(drives));
    }
    if job.json.is_some() {
        let all: Vec<String> = drives.iter().map(|d| report::drive_json(d, None)).collect();
        add(Kind::Json, all.join(",\n"));
    }
    Outcome { outputs, ok: true }
}

/// 調べて、頼まれた形式の中身を作る。ファイルには書かない。
fn produce(job: &Job, elevated: bool, note: &mut dyn FnMut(Note)) -> Outcome {
    let drives = scan::list_drives();
    let targets = match job.targets.is_empty() {
        false => job.targets.clone(),
        true => pick(job, &drives).iter().map(|d| Target { letter: d.letter, folders: vec![] }).collect(),
    };
    let mut out = Outcome { outputs: vec![], ok: true };
    if targets.is_empty() {
        note(Note::Warn("調べるSSDが見つかりません".into()));
        out.ok = false;
    }
    // 同じドライブの別フォルダが続くときは、調べ直さずに使い回す
    let mut last: Option<(Drive, ScanResult)> = None;
    for target in targets {
        if last.as_ref().is_none_or(|(d, _)| d.letter != target.letter) {
            last = None;
            match scan_drive(target.letter, &drives, elevated, note) {
                Ok(found) => last = Some(found),
                Err(e) => {
                    note(Note::Warn(format!("{}: {e}", target.letter)));
                    out.ok = false;
                    continue;
                }
            }
        }
        let Some((drive, result)) = last.take() else { continue };
        let Some(folder) = result.tree.find_typed(&target.folders) else {
            note(Note::Warn(format!("見つかりません: {}", target.path())));
            out.ok = false;
            last = Some((drive, result));
            continue;
        };
        let stem = [
            Some(target.letter.to_string()),
            // 入力された綴りでなく、実際のフォルダ名にする
            (!target.folders.is_empty()).then(|| result.tree.name(folder).to_owned()),
            Some(win::local_time(result.finished).replace(['/', ':'], "").replace(' ', "-")),
        ];
        let stem = stem.into_iter().flatten().collect::<Vec<_>>().join("_");
        let mut add = |kind, data| out.outputs.push(Output { kind, stem: stem.clone(), data });
        if job.text.is_some() {
            add(Kind::Text, report::summary(&drive, &result, folder, job.depth).into_bytes());
        }
        if job.json.is_some() {
            add(Kind::Json, report::drive_json(&drive, Some((&result, folder, job.depth))).into_bytes());
        }
        let result = if job.image.is_some() {
            let all = drives.iter().map(|d| if d.letter == drive.letter { drive.clone() } else { d.clone() });
            let (image, result) = ui::snapshot(all.collect(), drive.letter, result, folder, job.depth, job.size);
            match ui::encode_png(&image) {
                Ok(png) => add(Kind::Image, png),
                Err(e) => {
                    note(Note::Warn(e));
                    out.ok = false;
                }
            }
            result
        } else {
            result
        };
        last = Some((drive, result));
    }
    out
}

fn scan_drive(letter: char, drives: &[Drive], elevated: bool, note: &mut dyn FnMut(Note)) -> Result<(Drive, ScanResult), String> {
    let mut drive = drives.iter().find(|d| d.letter == letter).cloned().ok_or("ドライブが見つかりません")?;
    let progress = Progress::default();
    let result = std::thread::scope(|s| {
        let worker = s.spawn(|| scan::scan(&drive, elevated, &progress));
        while !worker.is_finished() {
            note(Note::Progress(format!("{letter}: を調べています… {}", progress.describe())));
            std::thread::sleep(Duration::from_millis(50));
        }
        worker.join().unwrap_or_else(|_| Err("調査中に予期しないエラーが起きました".into()))
    })?;
    if drive.fs == "NTFS" {
        if let Some(why) = &result.fallback {
            note(Note::Warn(format!("{letter}: {why}、時間のかかる方法で調べました(一部のフォルダは見えません)")));
        }
    }
    drive.refresh_space();
    Ok((drive, result))
}

/// できあがった中身を、頼まれた場所へ届ける。
fn deliver(job: &Job, outputs: &[Output]) -> Result<(), String> {
    let mut used = HashSet::new();
    let mut saved = Vec::new();
    let mut printed = false;
    for (kind, dest, ext) in [(Kind::Text, &job.text, "txt"), (Kind::Json, &job.json, "json"), (Kind::Image, &job.image, "png")] {
        let Some(dest) = dest else { continue };
        let mine: Vec<&Output> = outputs.iter().filter(|o| o.kind == kind).collect();
        if mine.is_empty() {
            continue;
        }
        let mut save = |path: PathBuf, data: &[&Output]| {
            // メモ帳などWindowsの作法に合わせた改行にする
            let bytes = match kind {
                Kind::Image => data[0].data.clone(),
                _ => compose(job, kind, data).replace('\n', "\r\n").into_bytes(),
            };
            std::fs::write(&path, bytes).map_err(|e| format!("保存できませんでした: {}: {e}", path.display()))?;
            saved.push(path);
            Ok::<_, String>(())
        };
        match dest {
            Dest::Stdout => {
                print(&compose(job, kind, &mine));
                printed = true;
            }
            Dest::Path(p) => match dest.as_folder() {
                None => save(p.clone(), &mine)?,
                Some(folder) => {
                    for o in mine {
                        // 管理者側から届いた名前でも、別のフォルダを指す文字は通さない
                        let stem: String = o.stem.chars().map(clean).collect();
                        let mut name = format!("SSDチェック_{stem}.{ext}");
                        let mut n = 2;
                        while !used.insert(name.to_lowercase()) {
                            name = format!("SSDチェック_{stem}_{n}.{ext}");
                            n += 1;
                        }
                        save(folder.join(name), &[o])?;
                    }
                }
            },
        }
    }
    // 保存した場所は、スクリプトが受け取れるように標準出力へ。
    // 標準出力を中身に使ったときは、人が見ている場合だけ知らせる
    // (Windows PowerShellは、標準エラー出力に何か出ると失敗したように見せるため)
    for path in saved {
        let line = format!("{}\n", path.display());
        if !printed {
            print(&line);
        } else if io::stderr().is_terminal() {
            complain(&line);
        }
    }
    Ok(())
}

fn compose(job: &Job, kind: Kind, outputs: &[&Output]) -> String {
    let all: Vec<_> = outputs.iter().map(|o| String::from_utf8_lossy(&o.data)).collect();
    match kind {
        Kind::Json if job.tool.is_none() => report::json_document(&all.join(",\n")),
        _ => all.join("\n"),
    }
}

/// 標準出力へ。相手が途中で読むのをやめても(`| select -First 1` など)エラーにしない。
pub fn print(s: &str) {
    emit(io::stdout().lock(), s);
}

/// 標準エラー出力へ。
pub fn complain(s: &str) {
    emit(io::stderr().lock(), s);
}

fn emit(mut out: impl Write + IsTerminal, s: &str) {
    let _ = if out.is_terminal() { out.write_all(s.as_bytes()) } else { out.write_all(&win::encode_for_pipe(s)) };
    let _ = out.flush();
}

/// 進み具合と注意を標準エラー出力へ。進み具合は人が見ているときだけ、1行を書き換えながら出す。
struct Console {
    live: bool,
    shown: bool,
}

impl Console {
    fn show(&mut self, n: Note) {
        match n {
            Note::Progress(s) if self.live => {
                eprint!("\r{s}    ");
                self.shown = true;
            }
            Note::Progress(_) => {}
            Note::Warn(s) => {
                self.clear();
                complain(&format!("{s}\n"));
            }
        }
    }
    fn clear(&mut self) {
        if std::mem::take(&mut self.shown) {
            eprint!("\r{}\r", " ".repeat(60));
        }
    }
}

// ---- 管理者側とのやりとり ----

const TAG_PROGRESS: u8 = 1;
const TAG_WARN: u8 = 2;
const TAG_TEXT: u8 = 3;
const TAG_JSON: u8 = 4;
const TAG_IMAGE: u8 = 5;
const TAG_END: u8 = 6;
const MAX_FRAME: u64 = 1 << 30;

/// 種類(1) + 名前の長さ(4) + 名前 + 中身の長さ(8) + 中身。
fn write_frame(w: &mut impl Write, tag: u8, name: &str, data: &[u8]) -> io::Result<()> {
    let mut head = vec![tag];
    head.extend((name.len() as u32).to_le_bytes());
    head.extend(name.as_bytes());
    head.extend((data.len() as u64).to_le_bytes());
    w.write_all(&head)?;
    w.write_all(data)
}

fn read_frame(r: &mut impl Read) -> io::Result<(u8, String, Vec<u8>)> {
    let mut head = [0; 5];
    r.read_exact(&mut head)?;
    let name_len = u32::from_le_bytes([head[1], head[2], head[3], head[4]]) as u64;
    let mut take = |len: u64| {
        if len > MAX_FRAME {
            return Err(io::Error::from(io::ErrorKind::InvalidData));
        }
        let mut v = Vec::new();
        let n = r.by_ref().take(len).read_to_end(&mut v)? as u64;
        if n == len { Ok(v) } else { Err(io::ErrorKind::UnexpectedEof.into()) }
    };
    let name = take(name_len)?;
    let len = take(8)?;
    let data = take(u64::from_le_bytes(len.try_into().unwrap()))?;
    Ok((head[0], String::from_utf8_lossy(&name).into_owned(), data))
}

/// 管理者側の本体。調べて、結果をパイプに流すだけで、ファイルには触らない。
fn serve(job: &Job, pipe: &str) -> ExitCode {
    let Ok(mut pipe) = win::open_pipe(pipe) else { return ExitCode::from(EXIT_USAGE) };
    let mut note = |n| {
        let r = match n {
            Note::Progress(s) => write_frame(&mut pipe, TAG_PROGRESS, "", s.as_bytes()),
            Note::Warn(s) => write_frame(&mut pipe, TAG_WARN, "", s.as_bytes()),
        };
        // 頼んだ側がいなくなった(Ctrl+Cなど)なら、続けても意味がない
        if r.is_err() {
            std::process::exit(EXIT_FAILED as i32);
        }
    };
    let outcome = produce(job, win::is_elevated(), &mut note);
    let sent = outcome.outputs.iter().try_for_each(|o| {
        let tag = match o.kind {
            Kind::Text => TAG_TEXT,
            Kind::Json => TAG_JSON,
            Kind::Image => TAG_IMAGE,
        };
        write_frame(&mut pipe, tag, &o.stem, &o.data)
    });
    match sent.and_then(|_| write_frame(&mut pipe, TAG_END, "", &[outcome.ok as u8])) {
        Ok(()) => ExitCode::SUCCESS,
        Err(_) => ExitCode::from(EXIT_FAILED),
    }
}

/// 管理者側に渡す引数。保存先は教えず、必要な形式だけを伝える。
fn admin_args(job: &Job, pipe: &str) -> Vec<String> {
    let mut args: Vec<String> = job.targets.iter().map(Target::path).collect();
    for (flag, dest) in [("--text", &job.text), ("--json", &job.json), ("--image", &job.image)] {
        if dest.is_some() {
            args.extend([flag.into(), "-".into()]);
        }
    }
    let [w, h] = job.size;
    args.extend(["--depth".into(), job.depth.to_string(), "--size".into(), format!("{w}x{h}")]);
    args.extend(["--pipe".into(), pipe.into()]);
    args
}

/// 管理者として起動した自分に調べてもらう。確認を断られたら None。
fn via_admin(job: &Job, note: &mut dyn FnMut(Note)) -> Option<Result<Outcome, String>> {
    let server = match win::PipeServer::create() {
        Ok(s) => s,
        Err(e) => return Some(Err(format!("準備に失敗しました: {e}"))),
    };
    let name = server.name.clone();
    let process = win::run_elevated(&admin_args(job, &name), false)?;
    let id = process.id();
    // 相手がつなぐ前に終わってしまうと永遠に待つことになるので、終了を見届けて代わりにつなぐ
    std::thread::spawn(move || {
        process.wait();
        drop(win::open_pipe(&name));
    });
    Some(server.accept(id).and_then(|mut p| collect(&mut p, note)).map_err(|e| {
        format!("管理者側での調査が途中で終わりました: {e}")
    }))
}

fn collect(r: &mut impl Read, note: &mut dyn FnMut(Note)) -> io::Result<Outcome> {
    let mut outputs = Vec::new();
    loop {
        let (tag, stem, data) = read_frame(r)?;
        let kind = match tag {
            TAG_PROGRESS => {
                note(Note::Progress(String::from_utf8_lossy(&data).into_owned()));
                continue;
            }
            TAG_WARN => {
                note(Note::Warn(String::from_utf8_lossy(&data).into_owned()));
                continue;
            }
            TAG_END => return Ok(Outcome { outputs, ok: data == [1] }),
            TAG_TEXT => Kind::Text,
            TAG_JSON => Kind::Json,
            TAG_IMAGE => Kind::Image,
            _ => return Err(io::ErrorKind::InvalidData.into()),
        };
        outputs.push(Output { kind, stem, data });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cmd(s: &[&str]) -> Result<Command, String> {
        parse(&s.iter().map(|s| s.to_string()).collect::<Vec<_>>())
    }
    fn job(s: &[&str]) -> Job {
        match cmd(s) {
            Ok(Command::Run(j)) => j,
            other => panic!("{other:?}"),
        }
    }
    fn target(letter: char, folders: &[&str]) -> Target {
        Target { letter, folders: folders.iter().map(|s| s.to_string()).collect() }
    }

    #[test]
    fn parses_places() {
        for s in ["c", "C:", r"C:\", "C:/"] {
            assert_eq!(Target::parse(s), Ok(target('C', &[])), "{s}");
        }
        assert_eq!(Target::parse(r"d:\a b\..\写真\"), Ok(target('D', &["写真"])));
        assert_eq!(Target::parse(r"\\?\C:\Users"), Ok(target('C', &["Users"])));
        assert!(Target::parse(r"\\server\share").is_err());
        let here = std::env::current_dir().unwrap();
        assert_eq!(Target::parse(".").unwrap().path(), here.display().to_string());
    }

    #[test]
    fn parses_commands() {
        assert_eq!(cmd(&[]), Ok(Command::Open { target: None, tool: None, elevate: true }));
        assert_eq!(cmd(&["C", "--no-elevate"]), Ok(Command::Open { target: Some(target('C', &[])), tool: None, elevate: false }));
        assert_eq!(cmd(&["-V"]), Ok(Command::Version));
        assert_eq!(cmd(&["C", "--text", "-", "--help"]), Ok(Command::Help));
        let j = job(&["C", "D", "--json=a=b.json", "--image", "out", "--depth", "3", "--size", "3840x2160"]);
        assert_eq!(j.targets, [target('C', &[]), target('D', &[])]);
        assert_eq!((j.json, j.image), (Some(Dest::Path("a=b.json".into())), Some(Dest::Path("out".into()))));
        assert_eq!((j.depth, j.size, j.text), (3, [3840, 2160], None));
        assert_eq!(job(&["--list"]).text, Some(Dest::Stdout));
        assert_eq!(job(&["--list", "--json", "-"]).text, None);
    }

    #[test]
    fn parses_tools() {
        let here = std::env::current_dir().unwrap().display().to_string();
        assert_eq!(
            cmd(&["--diff", ".", "\"C:\\a b\\\""]),
            Ok(Command::Open { target: None, tool: Some(Tool::Diff(here, r"C:\a b".into())), elevate: true })
        );
        let j = job(&["--dupes", r"\\server\share\x", "--json", "-"]);
        assert_eq!(j.tool, Some(Tool::Dupes(r"\\server\share\x".into())));
        assert!(job(&["--diff", "a", "b", "--text", "-", "--verify"]).verify);
    }

    #[test]
    fn tools_write_reports() {
        let t = crate::folder::tests::Temp::new("cli-tools");
        t.put("L/a.txt", "one");
        t.put("R/b/a.txt", "two!");
        t.put("R/a copy.txt", "two!");
        let out = t.path("out.json");
        assert_eq!(run(job(&["--diff", &t.path("L"), &t.path("R"), "--json", &out])), ExitCode::SUCCESS);
        let s = std::fs::read_to_string(&out).unwrap();
        assert!(s.starts_with("{\"tool\":\"ssd-check\"") && s.contains("\"identical\":false") && !s.contains("drives"), "{s}");
        assert_eq!(run(job(&["--dupes", &t.path("R"), "--text", &out])), ExitCode::SUCCESS);
        assert!(std::fs::read_to_string(&out).unwrap().contains("4 B × 2個"));
        assert_eq!(run(job(&["--diff", &t.path("L"), &t.path("L"), "--json", &out])), ExitCode::from(EXIT_FAILED));
        assert_eq!(run(job(&["--dupes", &t.path("none"), "--json", &out])), ExitCode::from(EXIT_FAILED));
    }

    #[test]
    fn rejects_mistakes() {
        for bad in [
            &["--txt", "a"][..],
            &["--text"],
            &["--text="],
            &["C", "D"],
            &["C", "--depth", "3"],
            &["C", "--text", "-", "--depth", "0"],
            &["C", "--text", "-", "--json", "-"],
            &["C", "--image", "-"],
            &["C", "--image", "a.png", "--size", "10x10"],
            &["--list", "C"],
            &["--list", "--image", "a.png"],
            &["--diff", "C:\\a"],
            &["--diff", "a", "b", "--dupes", "c"],
            &["--diff", "a", "b", "--image", "x.png"],
            &["--diff", "a", "b", "--verify"],
            &["--dupes", "a", "--text", "-", "--verify"],
            &["--dupes", "a", "C"],
            &["C", "--text", "-", "--verify"],
        ] {
            assert!(cmd(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn checks_destinations_before_scanning() {
        assert!(check_destinations(&job(&["C", "--text", "a.txt", "--image", "a.png"])).is_ok());
        assert!(check_destinations(&job(&["C", "D", "--image", "."])).is_ok());
        assert!(check_destinations(&job(&["C", "D", "--image", "a.png"])).is_err(), "上書きし合う");
        assert!(check_destinations(&job(&["--image", "a.png"])).is_err());
        assert!(check_destinations(&job(&["C", "--text", r"Q:\none\a.txt"])).is_err());
        assert!(check_destinations(&job(&["C", "--text", r"none-such-folder\"])).is_err());
    }

    #[test]
    fn admin_side_gets_equivalent_request_without_paths() {
        let j = job(&[r"C:\my dir\", "--text", r"C:\secret\a.txt", "--image", ".", "--depth", "7"]);
        let args = admin_args(&j, "ssd-check-1-ab");
        assert!(args.iter().all(|a| !a.contains("secret")));
        let Ok(Command::Run(k)) = parse(&args) else { panic!() };
        assert_eq!((&k.targets, k.depth, k.size), (&j.targets, 7, j.size));
        assert_eq!((k.text.is_some(), k.json.is_some(), k.image.is_some()), (true, false, true));
        assert_eq!(k.pipe.as_deref(), Some("ssd-check-1-ab"));
    }

    #[test]
    fn frames_survive_the_pipe() {
        let mut wire = Vec::new();
        write_frame(&mut wire, TAG_PROGRESS, "", "C: 50%".as_bytes()).unwrap();
        write_frame(&mut wire, TAG_IMAGE, "C_写真", &[0, 1, 255]).unwrap();
        write_frame(&mut wire, TAG_WARN, "", b"careful").unwrap();
        write_frame(&mut wire, TAG_END, "", &[1]).unwrap();
        let mut notes = Vec::new();
        let mut note = |n| match n {
            Note::Progress(s) | Note::Warn(s) => notes.push(s),
        };
        let o = collect(&mut wire.as_slice(), &mut note).unwrap();
        assert!(o.ok);
        assert_eq!(o.outputs, [Output { kind: Kind::Image, stem: "C_写真".into(), data: vec![0, 1, 255] }]);
        assert_eq!(notes, ["C: 50%", "careful"]);
        // 途中で切れたら成功扱いにしない
        for cut in 0..wire.len() {
            assert!(collect(&mut &wire[..cut], &mut |_| {}).is_err(), "{cut}");
        }
    }

    #[test]
    fn delivers_to_folder_and_file() {
        let dir = std::env::temp_dir().join(format!("ssd-check-cli-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let out = |kind, s: &str| Output { kind, stem: "C_x".into(), data: s.as_bytes().to_vec() };
        let outputs = [out(Kind::Text, "a\n"), out(Kind::Text, "b\n"), out(Kind::Json, "{}"), out(Kind::Json, "{}")];
        let folder = dir.display().to_string();
        let file = dir.join("all.json").display().to_string();
        deliver(&job(&["C", "--text", &folder, "--json", &file]), &outputs).unwrap();
        let read = |n: &str| std::fs::read_to_string(dir.join(n)).unwrap();
        assert_eq!((read("SSDチェック_C_x.txt"), read("SSDチェック_C_x_2.txt")), ("a\r\n".into(), "b\r\n".into()));
        assert_eq!(read("all.json").matches("{}").count(), 2);
        let sneaky = Output { kind: Kind::Text, stem: r"x\..\..\evil".into(), data: b"a".to_vec() };
        deliver(&job(&["C", "--text", &folder]), &[sneaky]).unwrap();
        assert_eq!(read("SSDチェック_x�..�..�evil.txt"), "a");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
