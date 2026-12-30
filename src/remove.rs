//! 重複の片づけ。中身が同じと確かめたものだけを、ごみ箱へ移す。
//!
//! 守っていること:
//! - 完全には消さない。ごみ箱に入らないものは、消さずに残す。空になったフォルダも、ごみ箱へ移す。
//! - 1つ消すごとに、その場で「残すほう」と全体を突き合わせる。調べたときの結果は当てにしない。
//!   どちらも開いたまま押さえておくので、確かめてから移すまでの間に中身が変わることはない。
//! - 突き合わせた相手は必ず残っている。どんな順番で何を消しても、同じ中身のものが最低1つは残る。
//! - 触ってはいけない場所のものと、少しでも様子がおかしいものは残す。

use std::cell::RefCell;
use std::collections::HashMap;
use std::io;
use std::os::windows::fs::MetadataExt;
use std::path::Path;
use std::sync::atomic::Ordering::Relaxed;

use crate::content::{OPEN_COST, Reader, is_large};
use crate::fmt::bytes;
use crate::folder::Folder;
use crate::scan::Progress;
use crate::tree::NONE;
use crate::walk::ATTR_REMOTE;
use crate::win::{self, trash};

const READ_ONLY: u32 = 0x1;
const HIDDEN: u32 = 0x2;
const SYSTEM: u32 = 0x4;
const DIRECTORY: u32 = 0x10;
const REPARSE_POINT: u32 = 0x400;
const ENCRYPTED: u32 = 0x4000;

/// ごみ箱の空きに、1つにつきこれだけ余裕を見る。
const SPARE: u64 = 64 << 10;

/// どのドライブでも、いちばん上にあればWindowsのもの。
const TOP: [&str; 12] = [
    "windows", "windows.old", "program files", "program files (x86)", "programdata", "system volume information", "recovery", "boot",
    "efi", "perflogs", "msocache", "config.msi",
];
/// この名前のフォルダの中は、アプリや開発ツールが管理している。同じものがあるのも、わざとであることが多い。
const MANAGED: [&str; 17] = [
    "node_modules", "site-packages", "venv", "env", "__pycache__", "vendor", "steamapps", "steamlibrary", "windowsapps", "xboxgames",
    "epic games", "gog games", "packages", "portableapps", "mobilesync", "filehistory", "windowsimagebackup",
];
/// 名前の終わりがこうなっているフォルダは、中身をまとめて1つのものとして扱う。
const BUNDLES: [&str; 5] = [".git", ".lrdata", ".photoslibrary", ".vst3", ".app"];
/// 同期サービスのフォルダによくある名前(の始まり)。Windowsに同期中と届け出ないものも多い。
const CLOUDS: [&str; 11] = [
    "onedrive", "google drive", "googledrive", "マイドライブ", "my drive", "dropbox", "iclouddrive", "icloud drive", "nextcloud", "owncloud",
    "megasync",
];
/// 同期しているフォルダに、同期サービスが置く目印。
const CLOUD_MARKS: [&str; 6] = [".stfolder", ".dropbox", ".dropbox.cache", ".sync", ".nextcloudsync.log", ".owncloudsync.log"];
/// プログラムの部品。1つ欠けるだけでアプリが動かなくなる。
const PARTS: [&str; 20] = [
    "dll", "sys", "ocx", "drv", "cpl", "mui", "cat", "inf", "pyd", "so", "dylib", "node", "winmd", "vst3", "aax", "pak", "asar", "lnk", "url",
    "ini",
];
/// これがあるフォルダの中は、丸ごとアプリの一部とみなす。
const NEAR_PARTS: [&str; 7] = ["dll", "so", "dylib", "pyd", "vst3", "pak", "asar"];
/// アプリの中でよく使われるフォルダの名前。
const INSIDE_APPS: [&str; 12] =
    ["bin", "lib", "lib64", "libs", "usr", "include", "plugins", "resources", "locales", "mods", "my games", "saved games"];
/// 控えはわざと2つ持っているものだし、一時的な場所のものは、いつ消えるか分からない。
const SPARE_PLACES: [&str; 8] = ["backup", "backups", "バックアップ", "temp", "tmp", "cache", "caches", "out"];

/// これがあるフォルダは、開発や制作のプロジェクトとみなす。必要な複製があることが多い。
const PROJECT: [&str; 13] = [
    ".git", ".hg", ".svn", "package.json", "cargo.toml", "pyproject.toml", "go.mod", "pom.xml", "build.gradle", "cmakelists.txt", "makefile",
    "project.godot", "projectsettings",
];
/// 音楽、動画、3Dの制作データや、写真などの目録も含む。中から、ほかのファイルを場所で指している。
const PROJECT_FILES: [&str; 22] = [
    ".sln", ".slnx", ".csproj", ".vcxproj", ".uproject", ".xcodeproj", ".code-workspace", ".sfz", ".nki", ".als", ".cpr", ".flp", ".rpp",
    ".prproj", ".aep", ".drp", ".veg", ".blend", ".lrcat", ".itl", ".sqlite", ".gitmodules",
];

const SYNCED: &str = "クラウドと同期中（ほかの端末からも消えてしまう）";

/// 消してはいけない場所の決まり。名前と場所だけで決まり、ディスクは読まない。
pub struct Rules {
    system: Vec<String>,
    personal: Vec<String>,
    /// 自分のユーザーフォルダ。別の場所へ移してあれば、元の場所と本当の場所の両方。
    profiles: Vec<String>,
    /// 全員のユーザーフォルダが並ぶ場所。
    users: Vec<String>,
    public: Vec<String>,
    /// 同期しているフォルダ(OneDrive)。
    synced: Vec<String>,
    /// テストでは、一時フォルダの中を、ドライブのいちばん上に見立てる。
    #[cfg(test)]
    base: Option<String>,
}

impl Rules {
    /// 大事な場所を調べられなければ None。そのときは何も消せないことにする。
    pub fn load() -> Option<Self> {
        let k = trash::known_folders()?;
        // リンクをたどった先の、本当の場所でもくらべる
        let both = |v: Vec<String>| -> Option<Vec<String>> {
            let mut all: Vec<String> = v.iter().map(|p| plain(p)).collect();
            for p in &v {
                match std::fs::canonicalize(p) {
                    Ok(p) => all.push(plain(&p.to_string_lossy())),
                    // ない場所は、守る必要もない
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                    Err(_) => return None,
                }
            }
            Some(all)
        };
        let synced = ["OneDrive", "OneDriveConsumer", "OneDriveCommercial"].iter().filter_map(|n| std::env::var(n).ok());
        let profiles = both(vec![k.profile])?;
        let above = profiles.iter().map(|p| p.rsplit_once('\\').map(|(up, _)| up.to_owned())).collect::<Option<Vec<_>>>()?;
        Some(Self {
            system: both(k.system)?,
            personal: both(k.personal)?,
            synced: both(synced.filter(|p| p.len() > 3).collect())?,
            profiles,
            users: both(vec![k.users])?.into_iter().chain(above).collect(),
            public: both(k.public.into_iter().collect())?,
            #[cfg(test)]
            base: None,
        })
    }

    /// 消してはいけない理由。`real` は実際の場所(\\?\ がついていてもよい)。
    pub fn refusal(&self, real: &str, is_dir: bool) -> Option<&'static str> {
        const MAX_PATH: usize = 260;
        if self.profiles.is_empty() || self.users.is_empty() {
            return Some("大事な場所を確かめられない");
        }
        let path = plain(real);
        if path.encode_utf16().count() >= MAX_PATH - 1 {
            return Some("場所が長すぎて、ごみ箱に入れられない");
        }
        let path = self.staged(path);
        let parts: Vec<&str> = path.split('\\').collect();
        let [drive, inside @ ..] = &parts[..] else { return Some("場所が分からない") };
        let is_drive = drive.len() == 2 && drive.ends_with(':') && drive.as_bytes()[0].is_ascii_alphabetic();
        if !is_drive || inside.is_empty() || inside.iter().any(|p| p.is_empty()) {
            return Some("ふつうのドライブの中ではない");
        }
        // 末尾の点や空白は、Windowsのほとんどの部分で無視され、別のファイルと取り違えられる
        let odd = |p: &&str| p.ends_with(['.', ' ']) || p.starts_with(' ') || p.contains(['\u{fffd}', '?', '*', ':', '/', '"', '<', '>', '|']);
        if inside.iter().any(odd) {
            return Some("名前が特殊で、取り違えるおそれがある");
        }
        if TOP.contains(&inside[0]) || inside[0].starts_with('$') || self.system.iter().any(|s| within(&path, s)) {
            return Some("Windowsやアプリの場所");
        }
        if inside.contains(&"appdata") {
            return Some("アプリのデータ");
        }
        if inside.iter().any(|p| p.starts_with(['.', '$']) || MANAGED.contains(p) || BUNDLES.iter().any(|e| p.ends_with(e))) {
            return Some("アプリやツールが管理している場所");
        }
        let under = |v: &[String]| v.iter().any(|p| within(&path, p));
        if under(&self.users) && !under(&self.profiles) && !under(&self.public) {
            return Some("ほかのユーザーの場所");
        }
        let folders = if is_dir { inside } else { &inside[..inside.len() - 1] };
        if under(&self.synced) || folders.iter().any(|p| CLOUDS.iter().any(|c| p.starts_with(c))) {
            return Some(SYNCED);
        }
        if is_dir {
            let homes = [&self.profiles, &self.public];
            let special = [&self.personal, &self.system, &self.synced, &self.users];
            if homes.into_iter().chain(special).flatten().any(|s| within(s, &path)) {
                return Some("Windowsが使う特別なフォルダ");
            }
            // 「ドキュメント」など、ユーザーのフォルダのすぐ下にあるもの
            if path.rsplit_once('\\').is_some_and(|(up, _)| homes.into_iter().flatten().any(|h| h == up)) {
                return Some("ユーザーのフォルダのすぐ下にあるフォルダ");
            }
        } else if inside.last().is_some_and(|n| has_ext(n, &PARTS)) {
            return Some("プログラムの部品や設定");
        }
        None
    }

    /// 置いてある場所の、今の状態からみた理由。同じフォルダにあるファイルなら、答えは同じ。
    pub fn place_refusal(&self, real: &str) -> Option<&'static str> {
        for up in Path::new(real).ancestors().skip(1) {
            // ドライブのいちばん上は、もともと隠しフォルダの扱いになっている
            if !self.staged(plain(&up.to_string_lossy())).contains('\\') {
                break;
            }
            match std::fs::symlink_metadata(up) {
                Ok(m) if m.file_attributes() & (HIDDEN | SYSTEM) == 0 => {}
                Ok(_) => return Some("隠しフォルダの中"),
                Err(_) => return Some("いまは見られない"),
            }
        }
        trash::is_synced(real).then_some(SYNCED)
    }

    /// 「ダウンロード」やドライブのいちばん上など、いろいろなものを置く場所か。
    /// たまたまそこにあるプログラムと、ほかのものとは関係がない。
    fn is_shelf(&self, real: &str) -> bool {
        let path = self.staged(plain(real));
        #[cfg(test)]
        if self.base.is_some() && !path.starts_with("t:") {
            return true;
        }
        !path.contains('\\') || [&self.personal, &self.profiles, &self.public].into_iter().flatten().any(|p| *p == path)
    }

    fn staged(&self, path: String) -> String {
        #[cfg(test)]
        if let Some(b) = &self.base {
            return path.replacen(b.as_str(), "t:", 1);
        }
        path
    }
}

/// 近くにあるものから分かる、場所の使われ方。
#[derive(Clone, Copy, Default)]
struct Usage {
    /// アプリの部品(DLLなど)がある。
    parts: bool,
    /// 同期サービスの目印がある。
    synced: bool,
    /// 消せるが、必要なものかもしれない理由。
    doubt: Option<&'static str>,
}

impl Usage {
    /// フォルダの中に `name` があった。`shelf` は `Rules::is_shelf`。
    fn see(&mut self, name: &str, shelf: bool) {
        let n = name.to_lowercase();
        self.parts |= !shelf && has_ext(&n, &NEAR_PARTS);
        self.synced |= CLOUD_MARKS.contains(&n.as_str()) || (!shelf && n.starts_with(".tmp.drive"));
        if PROJECT.contains(&n.as_str()) || (!shelf && PROJECT_FILES.iter().any(|e| n.ends_with(e))) {
            self.doubt.get_or_insert("プロジェクトの中");
        } else if n.starts_with(".tmp.drive") {
            // Google Driveは、同期するフォルダの隣に目印を置く。ドライブのいちばん上だと、どれが同期中かまでは分からない
            self.doubt.get_or_insert("同期しているかもしれない場所");
        } else if !shelf && (n.ends_with(".exe") || ["bin", "lib", "lib64"].contains(&n.as_str())) {
            self.doubt.get_or_insert("プログラムのある場所");
        }
    }

    /// `name` というフォルダの中にいる。
    fn enter(&mut self, name: &str, shelf: bool) {
        let n = name.to_lowercase();
        if shelf {
        } else if INSIDE_APPS.contains(&n.as_str()) {
            self.doubt.get_or_insert("アプリが使う場所");
        } else if SPARE_PLACES.contains(&n.as_str()) {
            self.doubt.get_or_insert("控えや一時的な場所");
        }
    }
}

/// 場所の使われ方の見分け。アプリの部品は、名前だけでは分からないことが多い(.pak や .dat など)ので、周りを見る。
pub struct Surroundings {
    /// 調べたフォルダより上。
    above: Usage,
    seen: RefCell<HashMap<u32, Usage>>,
    doubts: RefCell<HashMap<u32, Option<&'static str>>>,
}

impl Surroundings {
    pub fn new(folder: &Folder, rules: &Rules) -> Self {
        let mut above = Usage::default();
        let root = folder.real_path(folder.tree.root);
        for up in Path::new(&root).ancestors().skip(1) {
            let shelf = rules.is_shelf(&up.to_string_lossy());
            above.enter(&up.file_name().unwrap_or_default().to_string_lossy(), shelf);
            for e in std::fs::read_dir(up).into_iter().flatten().flatten() {
                above.see(&e.file_name().to_string_lossy(), shelf);
            }
        }
        Self { above, seen: RefCell::default(), doubts: RefCell::default() }
    }

    /// `node` のある場所。フォルダなら、すぐ下にあるものも見る。
    fn usage(&self, folder: &Folder, rules: &Rules, node: u32) -> Usage {
        let t = &folder.tree;
        if node == NONE {
            return self.above;
        }
        if !t.node(node).is_dir() {
            return self.usage(folder, rules, t.node(node).parent);
        }
        if let Some(&known) = self.seen.borrow().get(&node) {
            return known;
        }
        let mut u = self.usage(folder, rules, t.node(node).parent);
        let real = folder.real_path(node);
        let shelf = rules.is_shelf(&real);
        t.children(node).iter().for_each(|&c| u.see(t.name(c), shelf));
        u.enter(real.rsplit('\\').next().unwrap_or_default(), shelf);
        self.seen.borrow_mut().insert(node, u);
        u
    }

    /// 消してはいけない理由。
    pub fn refusal(&self, folder: &Folder, rules: &Rules, node: u32) -> Option<&'static str> {
        let t = &folder.tree;
        let ends = |n: u32, ext: &str| t.name(n).to_lowercase().ends_with(ext);
        let beside_parts = || ends(node, ".exe") && t.children(t.node(node).parent).iter().any(|&s| ends(s, ".dll"));
        let u = self.usage(folder, rules, node);
        if u.synced {
            return Some(SYNCED);
        }
        (u.parts || (!t.node(node).is_dir() && beside_parts())).then_some("アプリの一部（近くにDLLなどの部品がある）")
    }

    /// 消せるが、必要なものかもしれないので、人が1つずつ選ぶべき理由。フォルダなら、中の様子も全部見る。
    pub fn doubt(&self, folder: &Folder, rules: &Rules, node: u32) -> Option<&'static str> {
        if let Some(&known) = self.doubts.borrow().get(&node) {
            return known;
        }
        let t = &folder.tree;
        let mut stack = vec![node];
        let mut found = None;
        while let (None, Some(i)) = (found, stack.pop()) {
            found = self.usage(folder, rules, i).doubt;
            stack.extend(t.children(i).iter().filter(|&&c| t.node(c).is_dir()));
        }
        self.doubts.borrow_mut().insert(node, found);
        found
    }
}

/// くらべやすい形。頭の \\?\ を外して、小文字にする。
fn plain(path: &str) -> String {
    path.trim_start_matches(r"\\?\").trim_end_matches('\\').to_lowercase()
}

/// 小文字の名前が、どれかの拡張子か。「libx.so.1」のように、番号が続く形も含む。
fn has_ext(name: &str, list: &[&str]) -> bool {
    name.rsplit_once('.').is_some_and(|(_, ext)| list.contains(&ext)) || (name.contains(".so.") && list.contains(&"so"))
}

fn within(path: &str, folder: &str) -> bool {
    path.strip_prefix(folder).is_some_and(|rest| rest.is_empty() || rest.starts_with('\\'))
}

/// ファイルの状態からみた、消してはいけない理由。
fn state_refusal(attributes: u32) -> Option<&'static str> {
    [
        (REPARSE_POINT, "リンクや特殊なファイル"),
        (ATTR_REMOTE, "クラウドだけにあるファイル"),
        (SYSTEM, "システムファイル"),
        (HIDDEN, "隠しファイル"),
        (READ_ONLY, "読み取り専用になっている"),
    ]
    .into_iter()
    .find_map(|(bit, why)| (attributes & bit != 0).then_some(why))
}

/// 片づけるのに要る、ごみ箱の空き。
pub fn need(files: u64, size: u64) -> u64 {
    size + files * SPARE
}

/// ファイルの今の状態からみた、消してはいけない理由。画面に出すための下調べで、消す直前にも改めて確かめる。
pub fn refusal_now(real: &str) -> Option<&'static str> {
    std::fs::symlink_metadata(real).map_or(Some("いまは見られない"), |m| state_refusal(m.file_attributes()))
}

fn state_now(real: &str, rules: &Rules) -> io::Result<Option<&'static str>> {
    let attributes = std::fs::symlink_metadata(real)?.file_attributes();
    Ok(state_refusal(attributes).or_else(|| rules.place_refusal(real)))
}

/// `keep` を残して `remove` を消す。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Pair {
    pub keep: u32,
    pub remove: u32,
}

#[derive(Default, Debug)]
pub struct Outcome {
    /// ごみ箱へ移したファイルと、空になったので片づけたフォルダ。
    pub removed: Vec<u32>,
    pub files: usize,
    pub size: u64,
    /// 残したもの(場所, 理由)。
    pub left: Vec<(String, String)>,
    /// 途中でやめた。
    pub cancelled: bool,
    /// 起きるはずのないことが起きて、そこで止めた。
    pub alarm: Option<String>,
}

/// ごみ箱。テストでは作り物に差し替える。
pub trait Bin {
    /// 古いものを押し出さずに入る量。
    fn room(&self, path: &str) -> Result<u64, String>;
    fn put(&self, path: &str) -> io::Result<()>;
    /// そこがごみ箱の中か。
    fn holds(&self, place: &str) -> bool;
}

/// 本物のごみ箱。
pub struct RealBin(trash::Trash);

impl RealBin {
    pub fn new() -> Self {
        Self(trash::Trash::new())
    }
}

impl Bin for RealBin {
    fn room(&self, path: &str) -> Result<u64, String> {
        if !trash::is_same_user() {
            return Err("ふだんとは別のユーザーとして動いているので、消したものが自分のごみ箱に入りません".into());
        }
        trash::room(path).map(|r| r.1).map_err(Into::into)
    }
    fn put(&self, path: &str) -> io::Result<()> {
        self.0.put(path)
    }
    fn holds(&self, place: &str) -> bool {
        let place = plain(place);
        let mut parts = place.split('\\').skip(1);
        parts.next() == Some("$recycle.bin") && parts.last().is_some_and(|n| n.starts_with("$r"))
    }
}

enum Stop {
    /// これだけ残して、先へ進む。
    Leave(String),
    /// 続けてはいけない。
    Alarm(String),
}

impl From<io::Error> for Stop {
    fn from(e: io::Error) -> Self {
        const SHARING_VIOLATION: i32 = 32;
        Self::Leave(match e.kind() {
            _ if e.raw_os_error() == Some(SHARING_VIOLATION) => "ほかのアプリが使っている".into(),
            io::ErrorKind::NotFound => "もうそこにない".into(),
            io::ErrorKind::PermissionDenied => "権限がない".into(),
            _ => e.to_string(),
        })
    }
}

impl From<&str> for Stop {
    fn from(s: &str) -> Self {
        Self::Leave(s.into())
    }
}

/// 順に確かめながら、ごみ箱へ移す。
pub fn run(folder: &Folder, pairs: &[Pair], rules: &Rules, bin: &dyn Bin, progress: &Progress) -> Outcome {
    let t = &folder.tree;
    let mut out = Outcome::default();
    let mut jobs = Vec::new();
    let around = Surroundings::new(folder, rules);
    for &p in pairs {
        let ready = prepare(folder, p, rules, &around, progress);
        if progress.is_cancelled() {
            out.cancelled = true;
            return out;
        }
        match ready {
            Ok(files) => jobs.push((p, files)),
            Err(Stop::Leave(why) | Stop::Alarm(why)) => out.left.push((t.relative(p.remove), why)),
        }
    }
    // 調べる場所はいつも1つのドライブの中なので、空きも1回見れば足りる(別のドライブへのリンクはたどっていない)
    let need: u64 = jobs.iter().flat_map(|j| &j.1).map(|p| need(1, t.node(p.remove).size)).sum();
    let all = jobs.iter().flat_map(|j| &j.1).map(|p| t.node(p.remove).size + OPEN_COST).sum::<u64>();
    progress.done.store(0, Relaxed);
    progress.total.store(all.max(1) as usize, Relaxed);
    if jobs.is_empty() {
        return out;
    }
    let root = folder.real_path(t.root);
    let full = match bin.room(root.trim_start_matches(r"\\?\")) {
        Err(why) => Some(why),
        Ok(room) if room < need => Some(format!(
            "ごみ箱に入りきらない（必要 {}、空き {}）。無理に入れると、前に捨てたものが完全に消えてしまうため、何もしていません",
            bytes(need),
            bytes(room)
        )),
        Ok(_) => None,
    };
    if let Some(why) = full {
        out.left.extend(jobs.iter().map(|j| (t.relative(j.0.remove), why.clone())));
        return out;
    }

    let mut reader = Reader::new();
    for (pair, files) in jobs {
        let mut whole = true;
        for p in files {
            if progress.is_cancelled() {
                out.cancelled = true;
                return out;
            }
            match remove_one(folder, p, rules, bin, &mut reader, progress) {
                Ok(()) => {
                    out.removed.push(p.remove);
                    out.files += 1;
                    out.size += t.node(p.remove).size;
                }
                Err(Stop::Leave(_)) if progress.is_cancelled() => {
                    out.cancelled = true;
                    return out;
                }
                Err(Stop::Leave(why)) => {
                    whole = false;
                    out.left.push((t.relative(p.remove), why));
                }
                Err(Stop::Alarm(why)) => {
                    out.alarm = Some(why);
                    return out;
                }
            }
        }
        if t.node(pair.remove).is_dir() && whole {
            match remove_empty(&folder.real_path(pair.remove), rules, bin) {
                Ok(()) => out.removed.push(pair.remove),
                Err(Stop::Leave(why)) => out.left.push((t.relative(pair.remove), format!("中のファイルは片づけたが、フォルダは残した（{why}）"))),
                Err(Stop::Alarm(why)) => {
                    out.alarm = Some(why);
                    return out;
                }
            }
        }
    }
    out
}

/// 消す前の下調べ。フォルダなら、中のファイルの組を全部挙げる。1つでも気になることがあれば、丸ごと残す。
fn prepare(folder: &Folder, pair: Pair, rules: &Rules, around: &Surroundings, progress: &Progress) -> Result<Vec<Pair>, Stop> {
    let t = &folder.tree;
    let place = |i: u32| rules.refusal(&folder.real_path(i), t.node(i).is_dir());
    let check = |i: u32| match place(i).or_else(|| around.refusal(folder, rules, i)) {
        Some(why) => Err(Stop::from(why)),
        None => Ok(()),
    };
    check(pair.keep)?;
    check(pair.remove)?;
    if pair.keep == pair.remove || t.node(pair.keep).is_dir() != t.node(pair.remove).is_dir() {
        return Err("組み合わせがおかしい".into());
    }
    if !t.node(pair.remove).is_dir() {
        return Ok(vec![pair]);
    }

    // フォルダ自体が、リンクなどに差し替わっていないか
    for i in [pair.keep, pair.remove] {
        if let Some(why) = state_now(&folder.real_path(i), rules)? {
            return Err(why.into());
        }
    }
    let go_on = || if progress.is_cancelled() { Err(Stop::from("途中でやめた")) } else { Ok(()) };
    // 調べたあとで増えたものを巻き込まないように、今の中身が調べたときと同じかを見る
    let mut known: HashMap<String, (bool, u64)> = HashMap::new();
    let mut files = Vec::new();
    let mut stack = vec![(pair, String::new())];
    while let Some((p, at)) = stack.pop() {
        let mut others: HashMap<String, u32> = t.children(p.keep).iter().map(|&c| (t.name(c).to_lowercase(), c)).collect();
        for &c in t.children(p.remove) {
            check(c)?;
            let name = t.name(c).to_lowercase();
            let keep = others.remove(&name).filter(|&k| t.node(k).is_dir() == t.node(c).is_dir());
            let next = Pair { keep: keep.ok_or(Stop::from("残すほうと中身がそろわない"))?, remove: c };
            let path = format!("{at}\\{name}");
            known.insert(path.clone(), (t.node(c).is_dir(), t.node(c).size));
            if t.node(c).is_dir() {
                stack.push((next, path));
            } else {
                files.push(next);
            }
        }
    }
    let mut stack = vec![(folder.real_path(pair.remove), String::new())];
    while let Some((dir, at)) = stack.pop() {
        go_on()?;
        for e in std::fs::read_dir(&dir)? {
            let e = e?;
            let m = e.metadata()?;
            if let Some(why) = state_refusal(m.file_attributes()) {
                return Err(Stop::Leave(format!("中に、消せないものがある（{why}）")));
            }
            let path = format!("{at}\\{}", e.file_name().to_string_lossy().to_lowercase());
            let is_dir = m.file_attributes() & DIRECTORY != 0;
            match known.remove(&path) {
                Some((dir, size)) if dir == is_dir && (dir || size == m.len()) => {}
                _ => return Err("調べたあとで、中身が変わっている".into()),
            }
            if is_dir {
                stack.push((format!("{dir}\\{}", e.file_name().to_string_lossy()), path));
            }
        }
    }
    if !known.is_empty() {
        return Err("調べたあとで、中身が変わっている".into());
    }
    for p in &files {
        go_on()?;
        let f = win::open_content(&folder.real_path(p.remove), win::Access::Pieces)?;
        if win::file_info(&f)?.links != 1 {
            return Err("中に、ハードリンクがある".into());
        }
    }
    Ok(files)
}

/// ファイルを1つ、残すほうと突き合わせてから、ごみ箱へ移す。
fn remove_one(folder: &Folder, pair: Pair, rules: &Rules, bin: &dyn Bin, reader: &mut Reader, progress: &Progress) -> Result<(), Stop> {
    let size = folder.tree.node(pair.remove).size;
    let (keep, path) = (folder.real_path(pair.keep), folder.real_path(pair.remove));
    if let Some(why) = rules.refusal(&path, false).or_else(|| rules.refusal(&keep, false)) {
        return Err(why.into());
    }
    if let Some(why) = state_now(&path, rules)? {
        return Err(why.into());
    }
    let already = progress.done.load(Relaxed);
    trash::unused(&path)?;
    trash::not_running(&path)?;
    let direct = is_large(size);
    // ここから先、どちらも書き換えられない。残すほうは、消すことも動かすこともできない
    let kept = trash::hold_kept(&keep, direct)?;
    let extra = trash::hold_extra(&path, direct)?;
    for (file, place) in [(&kept, &keep), (&extra, &path)] {
        let info = win::file_info(file)?;
        if info.attributes & (REPARSE_POINT | DIRECTORY | ATTR_REMOTE) != 0 {
            return Err("リンクや特殊なファイルに変わっている".into());
        }
        if info.size != size {
            return Err("調べたあとで、大きさが変わっている".into());
        }
        // 途中のフォルダがリンクに差し替わっていると、名前は同じでも別の場所のファイルになる
        if trash::whereabouts(file)? != *place {
            return Err("実際の場所が、調べたときと違う".into());
        }
    }
    let info = win::file_info(&extra)?;
    // 暗号化されたほうだけが残ると、鍵をなくしたときに読めなくなる
    if (info.attributes ^ win::file_info(&kept)?.attributes) & ENCRYPTED != 0 {
        return Err("片方だけが暗号化されている".into());
    }
    if let Some(why) = state_refusal(info.attributes) {
        return Err(why.into());
    }
    if info.links != 1 {
        return Err("ハードリンクなので、消しても空かない".into());
    }
    if trash::has_attachments(&extra)? {
        return Err("中身とは別の情報（代替データストリーム）がついている".into());
    }
    let id = trash::identity(&extra)?;
    if id == trash::identity(&kept)? {
        return Err("残すほうと同じ、1つのファイル".into());
    }
    let step = |n: u64| {
        progress.done.fetch_add(n as usize, Relaxed);
        !progress.is_cancelled()
    };
    if !reader.same_open(&kept, &extra, size, step)? {
        return Err("残すほうと中身が違う".into());
    }
    // ごみ箱へ移すときに渡す書き方でも、同じファイルを指しているか
    let short = path.trim_start_matches(r"\\?\");
    if trash::identity(&trash::hold_extra(short, false)?)? != id {
        return Err("名前が特殊で、取り違えるおそれがある".into());
    }
    // 途中でほかのものが捨てられていることもあるので、空きは毎回見る
    if bin.room(short).map_err(Stop::Leave)? < size + SPARE {
        return Err("ごみ箱に入りきらない".into());
    }
    let ended = put(bin, &extra, &path).map_err(|e| match e {
        Stop::Alarm(s) => Stop::Alarm(format!("{s}。同じ中身のものは {} に残っています", keep.trim_start_matches(r"\\?\"))),
        e => e,
    });
    let counted = progress.done.load(Relaxed) - already;
    progress.done.fetch_add(((size + OPEN_COST) as usize).saturating_sub(counted), Relaxed);
    ended
}

/// ごみ箱へ移して、本当に入ったかを確かめる。`held` は、移すものを開いたままにしたもの。
fn put(bin: &dyn Bin, held: &std::fs::File, path: &str) -> Result<(), Stop> {
    let short = path.trim_start_matches(r"\\?\");
    let result = bin.put(short);
    // 押さえたままのものが今どこにあるかを見れば、何が起きたかがはっきり分かる
    let place = trash::whereabouts(held).unwrap_or_default();
    if place == path {
        Err(result.err().map_or(Stop::from("ごみ箱へ移せなかった"), Stop::from))
    } else if bin.holds(&place) {
        Ok(())
    } else {
        let at = if place.is_empty() { "不明" } else { &place };
        Err(Stop::Alarm(format!("{short} が、ごみ箱ではない場所へ動きました（{at}）")))
    }
}

/// 空になったフォルダも、ごみ箱へ移す。もともと空だったフォルダも、まとめて元に戻せる。
fn remove_empty(path: &str, rules: &Rules, bin: &dyn Bin) -> Result<(), Stop> {
    if let Some(why) = rules.refusal(path, true) {
        return Err(why.into());
    }
    let held = trash::hold_folder(path)?;
    if let Some(why) = state_refusal(win::file_info(&held)?.attributes) {
        return Err(why.into());
    }
    if trash::whereabouts(&held)? != *path {
        return Err("実際の場所が、調べたときと違う".into());
    }
    let mut stack = vec![path.to_owned()];
    while let Some(dir) = stack.pop() {
        for e in std::fs::read_dir(&dir)? {
            let e = e?;
            let attributes = e.metadata()?.file_attributes();
            if attributes & DIRECTORY == 0 || attributes & REPARSE_POINT != 0 {
                return Err("空ではない".into());
            }
            stack.push(format!("{dir}\\{}", e.file_name().to_string_lossy()));
        }
    }
    let short = path.trim_start_matches(r"\\?\");
    if trash::identity(&trash::hold_folder(short)?)? != trash::identity(&held)? {
        return Err("名前が特殊で、取り違えるおそれがある".into());
    }
    if bin.room(short).map_err(Stop::Leave)? < SPARE {
        return Err("ごみ箱に入りきらない".into());
    }
    put(bin, &held, path)
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::folder::tests::Temp;
    use std::cell::RefCell;

    /// ごみ箱の代わり。同じドライブの、それらしい名前のフォルダへ移す。
    pub struct FakeBin {
        dir: std::path::PathBuf,
        pub room: u64,
        put: RefCell<Vec<String>>,
        /// 移す直前に起こす、いたずら。
        before: Option<Box<dyn Fn(&str)>>,
    }

    impl FakeBin {
        pub fn new(t: &Path) -> Self {
            let dir = t.with_extension("bin");
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self { dir, room: u64::MAX, put: RefCell::default(), before: None }
        }
    }

    impl Drop for FakeBin {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    impl Bin for FakeBin {
        fn room(&self, _: &str) -> Result<u64, String> {
            Ok(self.room)
        }
        fn put(&self, path: &str) -> io::Result<()> {
            if let Some(f) = &self.before {
                f(path);
            }
            let to = self.dir.join(format!("$R{}", self.put.borrow().len()));
            std::fs::rename(path, to)?;
            self.put.borrow_mut().push(path.rsplit('\\').next().unwrap().into());
            Ok(())
        }
        fn holds(&self, place: &str) -> bool {
            place.contains(r".bin\$R")
        }
    }

    pub fn rules(t: &Path) -> Rules {
        Rules {
            system: vec!["t:\\sys".into()],
            personal: vec!["t:\\users\\me\\documents".into()],
            profiles: vec!["t:\\users\\me".into()],
            users: vec!["t:\\users".into()],
            public: vec!["t:\\users\\public".into()],
            synced: vec!["t:\\users\\me\\onedrive".into()],
            base: Some(plain(&std::fs::canonicalize(t).unwrap().to_string_lossy())),
        }
    }

    /// 実物のない見本のための決まり。
    pub fn rules_on_paper() -> Rules {
        Rules {
            system: vec![],
            personal: vec![r"d:\ダウンロード".into()],
            profiles: vec![r"c:\users\me".into()],
            users: vec![r"c:\users".into()],
            public: vec![],
            synced: vec![],
            base: None,
        }
    }

    fn scan(t: &Temp) -> Folder {
        Folder::scan(&t.path(""), true, &Progress::default()).unwrap()
    }

    fn at(f: &Folder, path: &str) -> u32 {
        let names: Vec<String> = path.split('\\').map(Into::into).collect();
        f.tree.find_typed(&names).unwrap()
    }

    fn go(t: &Temp, f: &Folder, bin: &FakeBin, pairs: &[(&str, &str)]) -> Outcome {
        let pairs: Vec<Pair> = pairs.iter().map(|&(keep, remove)| Pair { keep: at(f, keep), remove: at(f, remove) }).collect();
        run(f, &pairs, &rules(&t.0), bin, &Progress::default())
    }

    fn why(o: &Outcome) -> &str {
        assert!(o.removed.is_empty() && o.alarm.is_none() && o.left.len() == 1, "{o:?}");
        &o.left[0].1
    }

    #[test]
    fn moves_only_verified_copies() {
        let t = Temp::new("rm-basic");
        t.put("a.bin", vec![7; 3_000_001]);
        t.put("b.bin", vec![7; 3_000_001]);
        t.put("sub/c.txt", "same");
        t.put("sub/d.txt", "same");
        let (f, bin) = (scan(&t), FakeBin::new(&t.0));
        let p = Progress::default();
        let pairs = [("a.bin", "b.bin"), (r"sub\c.txt", r"sub\d.txt")].map(|(k, r)| Pair { keep: at(&f, k), remove: at(&f, r) });
        let o = run(&f, &pairs, &rules(&t.0), &bin, &p);
        assert_eq!((o.files, o.size, o.left.len(), o.alarm.is_none()), (2, 3_000_005, 0, true), "{o:?}");
        assert_eq!(*bin.put.borrow(), ["b.bin", "d.txt"], "フォルダは、頼まれていないので空でなくても空でも触らない");
        assert!(t.0.join("a.bin").exists() && !t.0.join("b.bin").exists() && t.0.join("sub/c.txt").exists());
        assert_eq!(p.done.load(Relaxed), p.total.load(Relaxed));
        // もう一度同じことを頼んでも、何も起きない
        let o = go(&t, &f, &bin, &[("a.bin", "b.bin")]);
        assert_eq!(why(&o), "もうそこにない");
    }

    #[test]
    fn keeps_files_that_changed_since_the_search() {
        let t = Temp::new("rm-changed");
        for n in ["a", "b", "c", "d"] {
            t.put(n, "same");
        }
        let (f, bin) = (scan(&t), FakeBin::new(&t.0));
        t.put("b", "SAME");
        assert_eq!(why(&go(&t, &f, &bin, &[("a", "b")])), "残すほうと中身が違う");
        t.put("b", "longer than before");
        assert!(why(&go(&t, &f, &bin, &[("a", "b")])).contains("大きさが変わっている"));
        // 残すほうがなくなっていたら、消さない
        std::fs::remove_file(t.0.join("a")).unwrap();
        assert_eq!(why(&go(&t, &f, &bin, &[("a", "c")])), "もうそこにない");
        assert!(bin.put.borrow().is_empty() && t.0.join("b").exists() && t.0.join("c").exists());
    }

    #[test]
    fn whatever_the_order_one_copy_survives() {
        let t = Temp::new("rm-circle");
        for n in ["a", "b", "c"] {
            t.put(n, "same");
        }
        let (f, bin) = (scan(&t), FakeBin::new(&t.0));
        // 画面では起こらない、互いを消し合う頼み方
        let o = go(&t, &f, &bin, &[("a", "b"), ("b", "c"), ("c", "a"), ("a", "c"), ("b", "a")]);
        let left = ["a", "b", "c"].iter().filter(|n| t.0.join(n).exists()).count();
        assert_eq!((left, o.files), (1, 2), "{o:?}");
        assert!(go(&t, &f, &bin, &[("a", "a")]).removed.is_empty());
    }

    #[test]
    fn never_touches_links() {
        let t = Temp::new("rm-links");
        t.put("real/a.txt", "same");
        t.put("copy/a.txt", "same");
        t.put("copy2/a.txt", "same");
        let hard = t.put("hard/a.txt", "same");
        std::fs::hard_link(&hard, t.0.join("other-name.txt")).unwrap();
        let (f, bin) = (scan(&t), FakeBin::new(&t.0));
        let junction = |from: &str, to: &str| {
            let r = std::process::Command::new("cmd").args(["/c", "mklink", "/J"]).arg(t.0.join(from)).arg(t.0.join(to)).output().unwrap();
            assert!(r.status.success());
        };
        // 調べたあとで、フォルダが「残すほう」へのリンクに差し替わった。名前をたどると、残すほう自身に行き着く
        std::fs::remove_dir_all(t.0.join("copy")).unwrap();
        junction("copy", "real");
        assert!(why(&go(&t, &f, &bin, &[(r"real\a.txt", r"copy\a.txt")])).contains("実際の場所が"));
        // 残すほうがリンクに差し替わった場合
        assert!(why(&go(&t, &f, &bin, &[(r"copy\a.txt", r"copy2\a.txt")])).contains("実際の場所が"));
        // ハードリンクは、どちらの名前も消さない
        let name = if f.tree.find_typed(&["hard".into(), "a.txt".into()]).is_some_and(|n| !f.tree.node(n).has(crate::tree::F_ALIAS)) { r"hard\a.txt" } else { "other-name.txt" };
        assert!(why(&go(&t, &f, &bin, &[(r"real\a.txt", name)])).contains("ハードリンク"));
        assert!(bin.put.borrow().is_empty() && t.0.join("real/a.txt").exists() && t.0.join("copy2/a.txt").exists());
        // 同じ実体の2つの名前。消すと両方なくなるわけではないが、「残すほう」は別のファイルでなければならない
        let (a, b) = (r"hard\a.txt", "other-name.txt");
        assert!(go(&t, &f, &bin, &[(a, b)]).removed.is_empty() && go(&t, &f, &bin, &[(b, a)]).removed.is_empty());
        // ファイルのシンボリックリンク(作るには開発者モードか管理者の権限がいる)
        std::fs::remove_file(t.0.join("copy2/a.txt")).unwrap();
        if std::os::windows::fs::symlink_file(t.0.join("real/a.txt"), t.0.join("copy2/a.txt")).is_ok() {
            assert!(!go(&t, &f, &bin, &[(r"real\a.txt", r"copy2\a.txt")]).left.is_empty());
            assert!(t.0.join("copy2/a.txt").exists() && bin.put.borrow().is_empty());
        } else {
            eprintln!("シンボリックリンクを作れないので、そこは試していない");
        }
    }

    #[test]
    fn keeps_what_is_in_use_or_marked() {
        let t = Temp::new("rm-busy");
        for n in ["keep", "open", "hidden", "locked"] {
            t.put(n, "same");
        }
        let (f, bin) = (scan(&t), FakeBin::new(&t.0));
        let reading = std::fs::File::open(t.0.join("open")).unwrap();
        assert!(why(&go(&t, &f, &bin, &[("keep", "open")])).contains("使っている"));
        drop(reading);
        for (name, flag, said) in [("hidden", "+h", "隠しファイル"), ("locked", "+r", "読み取り専用")] {
            assert!(std::process::Command::new("attrib").arg(flag).arg(t.0.join(name)).status().unwrap().success());
            assert!(why(&go(&t, &f, &bin, &[("keep", name)])).contains(said));
            assert!(refusal_now(&t.path(name)).unwrap().contains(said));
        }
        assert!(std::process::Command::new("attrib").arg("-r").arg(t.0.join("locked")).status().unwrap().success());
        // 残すほうが書き換えられている最中なら、消さない
        let writing = std::fs::File::options().append(true).open(t.0.join("keep")).unwrap();
        assert!(why(&go(&t, &f, &bin, &[("keep", "open")])).contains("使っている"));
        drop(writing);
        assert_eq!(go(&t, &f, &bin, &[("keep", "open")]).files, 1);
    }

    #[test]
    fn keeps_running_programs() {
        let t = Temp::new("rm-running");
        let tool = std::fs::read(win::windows_dir().join("System32").join("ping.exe")).unwrap();
        t.put("a.exe", &tool);
        t.put("b.exe", &tool);
        let (f, bin) = (scan(&t), FakeBin::new(&t.0));
        let mut run = std::process::Command::new(t.0.join("b.exe")).args(["-n", "30", "127.0.0.1"]).stdout(std::process::Stdio::null()).spawn().unwrap();
        let o = go(&t, &f, &bin, &[("a.exe", "b.exe")]);
        run.kill().unwrap();
        run.wait().unwrap();
        assert!(why(&o).contains("使っている"), "{o:?}");
        assert_eq!(go(&t, &f, &bin, &[("a.exe", "b.exe")]).files, 1);
    }

    #[test]
    fn fails_closed_when_places_are_unknown() {
        let t = Temp::new("rm-closed");
        for r in [Rules { users: vec![], ..rules(&t.0) }, Rules { profiles: vec![], ..rules(&t.0) }] {
            assert!(r.refusal(r"D:\a.txt", false).is_some());
        }
    }

    #[test]
    fn stops_at_the_limits_of_the_bin() {
        let t = Temp::new("rm-room");
        for n in ["a", "b", "c"] {
            t.put(n, vec![1; 200_000]);
        }
        let f = scan(&t);
        let mut bin = FakeBin::new(&t.0);
        bin.room = 300_000;
        let o = go(&t, &f, &bin, &[("a", "b"), ("a", "c")]);
        assert!(o.removed.is_empty() && o.left.len() == 2 && o.left[0].1.contains("入りきらない"), "{o:?}");
        assert!(bin.put.borrow().is_empty());
    }

    #[test]
    fn raises_the_alarm_when_something_impossible_happens() {
        let t = Temp::new("rm-alarm");
        for n in ["a", "b", "c", "d"] {
            t.put(n, "same");
        }
        let f = scan(&t);
        // 確かめてから移すまでの間に、押さえているファイルがよそへ動かされ、同じ名前で別のファイルが置かれた
        let mut bin = FakeBin::new(&t.0);
        bin.before = Some(Box::new(|p| {
            std::fs::rename(p, format!("{p}.moved")).unwrap();
            std::fs::write(p, "precious").unwrap();
        }));
        let o = go(&t, &f, &bin, &[("a", "b"), ("a", "c")]);
        assert!(o.removed.is_empty() && o.alarm.as_ref().unwrap().contains("ごみ箱ではない場所"), "{o:?}");
        assert_eq!(bin.put.borrow().len(), 1, "そこで止まって、次へ進まない");
        // 移すのに失敗しただけなら、残して次へ
        let mut bin = FakeBin::new(&t.0);
        let dir = bin.dir.clone();
        bin.before = Some(Box::new(move |_| drop(std::fs::remove_dir_all(&dir))));
        assert!(!go(&t, &f, &bin, &[("a", "c")]).left.is_empty() && t.0.join("c").exists());
    }

    #[test]
    fn removes_a_folder_only_when_nothing_was_added() {
        let t = Temp::new("rm-folder");
        for top in ["写真", "写真 - コピー", "別のコピー"] {
            t.put(&format!("{top}/a.jpg"), vec![1; 90_000]);
            t.put(&format!("{top}/sub/B.jpg"), vec![2; 80_000]);
            t.put(&format!("{top}/sub/empty.txt"), "");
            std::fs::create_dir_all(t.0.join(top).join("空")).unwrap();
        }
        let (f, bin) = (scan(&t), FakeBin::new(&t.0));
        // あとから増えたファイルがあれば、フォルダには一切触らない
        let added = t.put("写真 - コピー/sub/new.txt", "あとから入れた");
        assert!(why(&go(&t, &f, &bin, &[("写真", "写真 - コピー")])).contains("中身が変わっている"));
        std::fs::remove_file(&added).unwrap();
        // フォルダ自体に印がついていたり、リンクに差し替わっていたりしても同じ
        let copy = t.0.join("写真 - コピー");
        let attrib = |flag: &str| assert!(std::process::Command::new("attrib").arg(flag).arg(&copy).status().unwrap().success());
        attrib("+s");
        assert!(why(&go(&t, &f, &bin, &[("写真", "写真 - コピー")])).contains("システム"));
        attrib("-s");
        std::fs::rename(&copy, t.0.join("よけた")).unwrap();
        let made = std::process::Command::new("cmd").args(["/c", "mklink", "/J"]).arg(&copy).arg(t.0.join("写真")).output().unwrap();
        assert!(made.status.success());
        assert!(why(&go(&t, &f, &bin, &[("写真", "写真 - コピー")])).contains("リンク"));
        std::fs::remove_dir(&copy).unwrap();
        std::fs::rename(t.0.join("よけた"), &copy).unwrap();
        assert!(t.0.join("写真/a.jpg").exists());
        // 増えたのがリンクでも同じ
        let link = t.0.join("写真 - コピー").join("link");
        let made = std::process::Command::new("cmd").args(["/c", "mklink", "/J"]).arg(&link).arg(t.0.join("写真")).output().unwrap();
        assert!(made.status.success());
        assert!(why(&go(&t, &f, &bin, &[("写真", "写真 - コピー")])).contains("リンク"));
        std::fs::remove_dir(&link).unwrap();
        assert!(bin.put.borrow().is_empty());

        let o = go(&t, &f, &bin, &[("写真", "写真 - コピー")]);
        assert_eq!((o.files, o.size, o.left.len()), (3, 170_000, 0), "{o:?}");
        assert_eq!(bin.put.borrow().last().unwrap(), "写真 - コピー");
        assert!(bin.dir.join("$R3").join("空").is_dir(), "フォルダも、中の空フォルダも、ごみ箱にある");
        assert!(o.removed.contains(&at(&f, "写真 - コピー")) && !t.0.join("写真 - コピー").exists());
        assert!(t.0.join("写真/sub/B.jpg").exists() && t.0.join("写真/空").exists());

        // 1つだけ中身が違っていたら、それとフォルダは残る
        t.put("別のコピー/sub/B.jpg", vec![3; 80_000]);
        let o = go(&t, &f, &bin, &[("写真", "別のコピー")]);
        assert_eq!((o.files, o.left.len()), (2, 1), "{o:?}");
        assert!(t.0.join("別のコピー/sub/B.jpg").exists() && t.0.join("写真/a.jpg").exists());
    }

    #[test]
    fn a_folder_that_gains_something_at_the_end_stays() {
        let t = Temp::new("rm-late");
        for top in ["写真", "写真 - コピー"] {
            t.put(&format!("{top}/sub/a.jpg"), vec![1; 5000]);
            std::fs::create_dir_all(t.0.join(top).join("空")).unwrap();
        }
        let f = scan(&t);
        // 最後のファイルを移すところで、フォルダに新しいファイルが置かれた
        let mut bin = FakeBin::new(&t.0);
        let late = t.0.join("写真 - コピー").join("new.txt");
        bin.before = Some(Box::new(move |_| std::fs::write(&late, "あとから").unwrap()));
        let o = go(&t, &f, &bin, &[("写真", "写真 - コピー")]);
        assert_eq!((o.files, o.left.len(), o.alarm.is_none()), (1, 1, true), "{o:?}");
        assert!(o.left[0].1.contains("空ではない") && t.0.join("写真 - コピー/new.txt").exists());
        // 移すところで、残すほうへのリンクに差し替わった。残すほうのフォルダには何も起きない
        let copy = t.0.join("写真 - コピー");
        std::fs::remove_dir_all(&copy).unwrap();
        let made = std::process::Command::new("cmd").args(["/c", "mklink", "/J"]).arg(&copy).arg(t.0.join("写真")).output().unwrap();
        assert!(made.status.success());
        let bin = FakeBin::new(&t.0);
        for p in [&copy, &copy.join("空")] {
            let real = format!(r"\\?\{}", std::fs::canonicalize(&t.0).unwrap().join(p.strip_prefix(&t.0).unwrap()).display().to_string().trim_start_matches(r"\\?\"));
            assert!(remove_empty(&real, &rules(&t.0), &bin).is_err());
        }
        assert!(bin.put.borrow().is_empty() && t.0.join("写真/空").exists() && t.0.join("写真/sub/a.jpg").exists());
    }

    #[test]
    fn keeps_parts_of_apps_and_extra_information() {
        let t = Temp::new("rm-apps");
        for app in ["道具/A", "道具/B"] {
            t.put(&format!("{app}/{}.exe", &app[7..]), app);
            t.put(&format!("{app}/{}.dll", &app[7..]), app);
            t.put(&format!("{app}/icudtl.dat"), "data");
            t.put(&format!("{app}/locales/ja.dat"), "words");
        }
        // Linux用のライブラリ。部品が隣のフォルダにあって、近くには見えない
        for side in ["甲", "乙"] {
            t.put(&format!("ライブラリ/{side}/usr/lib/x/libx.so.1"), side);
            t.put(&format!("ライブラリ/{side}/usr/lib/pkgconfig/x.pc"), "pc");
        }
        t.put("控え/icudtl.dat", "data");
        t.put("控え/もう1つ.dat", "data");
        let (f, bin) = (scan(&t), FakeBin::new(&t.0));
        for (keep, remove) in [
            (r"道具\A\icudtl.dat", r"道具\B\icudtl.dat"), (r"道具\A\locales\ja.dat", r"道具\B\locales\ja.dat"),
            (r"道具\A\locales", r"道具\B\locales"), (r"道具\A\icudtl.dat", r"控え\icudtl.dat"),
        ] {
            assert!(why(&go(&t, &f, &bin, &[(keep, remove)])).contains("アプリの一部"), "{remove}");
        }
        let r = rules(&t.0);
        let around = Surroundings::new(&f, &r);
        let doubt = |p: &str| around.doubt(&f, &r, at(&f, p));
        assert!(doubt(r"ライブラリ\甲\usr\lib\pkgconfig").is_some() && doubt(r"ライブラリ\甲\usr\lib\pkgconfig\x.pc").is_some());
        assert!(doubt(r"控え\icudtl.dat").is_none());
        // 中身は同じでも、別の情報がついていれば残す
        let (a, b) = (r"控え\icudtl.dat", r"控え\もう1つ.dat");
        std::fs::write(t.path("控え/もう1つ.dat:memo"), "大事なメモ").unwrap();
        assert!(why(&go(&t, &f, &bin, &[(a, b)])).contains("別の情報"));
        assert!(bin.put.borrow().is_empty());
        assert_eq!(go(&t, &f, &bin, &[(b, a)]).files, 1);
    }

    #[test]
    fn doubts_what_other_things_may_depend_on() {
        let t = Temp::new("rm-doubt");
        for p in [
            "音源/kick.sfz", "音源/samples/low1.flac", "客先/web/package.json", "客先/写真/a.jpg", "jdk/bin/java.dat", "jdk/conf/a.txt",
            "倉庫/temp/a.zip", "倉庫/ふつう/a.zip", "同期A/.stfolder/x", "同期A/写真/a.jpg", "棚/.tmp.drivedownload/x", "棚/写真/a.jpg",
        ] {
            t.put(p, p);
        }
        let f = scan(&t);
        let r = rules(&t.0);
        let around = Surroundings::new(&f, &r);
        let doubt = |p: &str| around.doubt(&f, &r, at(&f, p));
        for p in [r"音源\samples\low1.flac", r"客先", r"客先\web", r"jdk\conf\a.txt", r"倉庫", r"倉庫\temp\a.zip"] {
            assert!(doubt(p).is_some(), "{p}");
        }
        assert_eq!((doubt(r"客先\写真\a.jpg"), doubt(r"倉庫\ふつう\a.zip")), (None, None));
        for p in [r"同期A\写真\a.jpg", r"同期A\写真", r"棚\写真\a.jpg"] {
            assert_eq!(around.refusal(&f, &r, at(&f, p)), Some(SYNCED), "{p}");
        }
        assert_eq!(around.refusal(&f, &r, at(&f, r"倉庫\ふつう\a.zip")), None);
        // 調べ始めたフォルダより上にあるものも見る
        for (from, name) in [("音源/samples", "low1.flac"), ("jdk/bin", "java.dat"), ("倉庫/temp", "a.zip")] {
            let f = Folder::scan(&t.path(from), true, &Progress::default()).unwrap();
            assert!(Surroundings::new(&f, &r).doubt(&f, &r, at(&f, name)).is_some(), "{from}");
        }
        // いろいろなものを置く場所にあるときは、消せなくはしないが、自動では選ばない
        let mut u = Usage::default();
        u.see(".tmp.drivedownload", true);
        assert!(!u.synced && u.doubt.is_some());
    }

    #[test]
    fn keeps_what_is_inside_hidden_folders() {
        let t = Temp::new("rm-hidden");
        for p in ["表/a.txt", "隠し/中/a.txt"] {
            t.put(p, "same");
        }
        assert!(std::process::Command::new("attrib").arg("+h").arg(t.0.join("隠し")).status().unwrap().success());
        let (f, bin) = (scan(&t), FakeBin::new(&t.0));
        assert!(why(&go(&t, &f, &bin, &[(r"表\a.txt", r"隠し\中\a.txt")])).contains("隠しフォルダの中"));
        assert!(bin.put.borrow().is_empty());
        assert_eq!(go(&t, &f, &bin, &[(r"隠し\中\a.txt", r"表\a.txt")]).files, 1);
    }

    /// このプログラムのどこにも、ごみ箱を通さずに消す命令がないこと。
    #[test]
    fn nothing_deletes_for_good() {
        let mut stack = vec![Path::new(env!("CARGO_MANIFEST_DIR")).join("src")];
        let mut looked = 0;
        while let Some(dir) = stack.pop() {
            for e in std::fs::read_dir(dir).unwrap().flatten() {
                if e.path().is_dir() {
                    stack.push(e.path());
                    continue;
                }
                let all = std::fs::read_to_string(e.path()).unwrap().replace("pub mod tests", "mod tests");
                let code = all.split("#[cfg(test)]\nmod tests").next().unwrap();
                looked += 1;
                for word in ["remove_file", "remove_dir", "DeleteFile", "RemoveDirectory", "DELETE_ON_CLOSE", "FileDisposition", "SHFileOperation", "SHEmptyRecycleBin", "fs::rename"] {
                    assert!(!code.contains(word), "{} に {word} がある", e.path().display());
                }
            }
        }
        assert!(looked > 15);
    }

    #[test]
    fn cancelling_stops_before_the_next_file() {
        let t = Temp::new("rm-cancel");
        for n in ["a", "b", "c"] {
            t.put(n, "same");
        }
        let (f, bin, p) = (scan(&t), FakeBin::new(&t.0), Progress::default());
        p.cancel();
        let o = run(&f, &[Pair { keep: at(&f, "a"), remove: at(&f, "b") }], &rules(&t.0), &bin, &p);
        assert!(o.cancelled && o.removed.is_empty() && bin.put.borrow().is_empty());
    }

    #[test]
    fn knows_where_not_to_touch() {
        let r = Rules {
            system: vec![r"c:\windows".into(), r"d:\apps".into()],
            personal: vec![r"e:\書類".into(), r"c:\users\me\desktop".into()],
            // 自分のフォルダを別のドライブへ移してある場合。元の場所にいるほかの人も守る
            profiles: vec![r"d:\users\me".into(), r"c:\users\me".into()],
            users: vec![r"c:\users".into(), r"d:\users".into()],
            public: vec![r"c:\users\public".into()],
            synced: vec![r"c:\users\me\onedrive".into()],
            base: None,
        };
        let file = |p: &str| r.refusal(&format!(r"\\?\{p}"), false);
        for p in [
            r"C:\Users\me\Downloads\setup (1).exe", r"C:\Users\Public\Videos\a.mp4", r"D:\写真\2025\IMG_1.JPG", r"E:\書類\a.pdf",
            r"D:\windows の資料\a.pdf", r"D:\写真\dropbox の使い方.pdf", r"C:\作品\書き出し\movie.mp4",
        ] {
            assert_eq!(file(p), None, "{p}");
        }
        for p in [
            r"C:\Windows\System32\a.txt", r"D:\Windows\a.txt", r"C:\WINDOWS.old\a.txt", r"C:\Program Files\x\a.txt", r"D:\Apps\a.txt",
            r"D:\Users\you\a.txt", r"C:\ProgramData\a.txt", r"C:\$Recycle.Bin\S-1\$R1.txt", r"C:\Users\me\AppData\Local\a.txt", r"C:\Users\you\a.txt",
            r"C:\Users\Default\a.txt", r"C:\x\.git\lfs\objects\aa\bb", r"C:\x\node_modules\a\readme.md", r"C:\x\.env", r"C:\Users\me\.ssh\id",
            r"D:\SteamLibrary\steamapps\common\a.pak", r"C:\tool\a.DLL", r"C:\tool\libx.so.1.2", r"C:\tool\a.vst3", r"C:\Users\me\Desktop\ゲーム.lnk", r"C:\Users\me\OneDrive\a.jpg",
            r"D:\倉庫\x.git\HEAD", r"D:\Library\GoogleDrive\a.jpg", r"D:\Dropbox (個人)\a.jpg", r"D:\Apple\MobileSync\Backup\a",
            r"C:\x\name.", r"C:\x\name ", r"C:\x.\name", r"C:\x\a:b", r"C:\", r"C:", r"UNC\server\share\a.txt", r"Volume{1}\a.txt", "",
        ] {
            assert!(file(p).is_some(), "{p}");
        }
        assert!(file(&format!(r"C:\{}\a", "x".repeat(255))).is_some());
        let dir = |p: &str| r.refusal(p, true);
        assert_eq!((dir(r"D:\写真 - コピー"), dir(r"C:\Users\me\Desktop\古い")), (None, None));
        for p in [r"C:\Users\me", r"C:\Users", r"C:\Users\me\Desktop", r"C:\Users\me\Music", r"E:\書類", r"C:\Users\me\OneDrive", r"C:\", r"D:\Users", r"C:\Users\Public", r"C:\Users\Public\Videos"] {
            assert!(dir(p).is_some(), "{p}");
        }
        // このPCの本当の設定でも
        let r = Rules::load().unwrap();
        let exe = std::env::current_exe().unwrap();
        assert!(r.refusal(&win::windows_dir().join("notepad.exe").to_string_lossy(), false).is_some());
        assert!(r.refusal(&std::env::temp_dir().join("x.txt").to_string_lossy(), false).is_some(), "AppDataの中");
        assert!(r.refusal(&exe.with_extension("dll").to_string_lossy(), false).is_some());
        assert!(r.refusal(&std::env::var("USERPROFILE").unwrap(), true).is_some());
    }

    #[test]
    #[ignore = "ごみ箱に一瞬だけ物が入る"]
    fn works_with_the_real_bin() {
        clear_with_the_real_bin();
    }

    pub fn clear_with_the_real_bin() {
        let t = Temp::new("rm-real");
        for top in ["写真", "写真 - コピー"] {
            for k in 0..5 {
                t.put(&format!("{top}/{k}.jpg"), vec![k; 1_200_000 + k as usize]);
            }
        }
        let f = scan(&t);
        let bin = RealBin::new();
        // 行き先を覚えておいて、あとで取り除く
        let marks: Vec<_> = (0..5).map(|k| trash::hold_extra(&t.path(&format!("写真 - コピー/{k}.jpg")), false).unwrap()).collect();
        let pair = Pair { keep: at(&f, "写真"), remove: at(&f, "写真 - コピー") };
        let o = run(&f, &[pair], &rules(&t.0), &bin, &Progress::default());
        assert_eq!(o.left.len(), 5, "開いている間は「使っている」ので残る: {o:?}");
        drop(marks);
        let before = trash::room(&t.path("写真")).unwrap().1;
        let since = std::time::Instant::now();
        let o = run(&f, &[pair], &rules(&t.0), &bin, &Progress::default());
        eprintln!("{:?} {o:?}", since.elapsed());
        assert_eq!((o.files, o.left.len(), o.removed.len()), (5, 0, 6), "{o:?}");
        assert!(!t.0.join("写真 - コピー").exists() && t.0.join("写真/4.jpg").exists());
        let used = before - trash::room(&t.path("写真")).unwrap().1;
        assert!(used >= 6_000_000, "ごみ箱の中が増えている: {used}");
        // 後片づけ: 元の場所が、このテストのフォルダだったものだけ
        let home = std::fs::canonicalize(&t.0).unwrap().display().to_string().trim_start_matches(r"\\?\").to_owned();
        let sid = std::process::Command::new("whoami").args(["/user", "/fo", "csv", "/nh"]).output().unwrap();
        let sid = String::from_utf8_lossy(&sid.stdout).rsplit('"').nth(1).unwrap().to_owned();
        let mut cleaned = 0;
        for e in std::fs::read_dir(format!(r"C:\$Recycle.Bin\{sid}")).unwrap().flatten() {
            // $I... に元の場所が書いてあり、中身は同じ番号の $R... にある
            let name = e.file_name().to_string_lossy().into_owned();
            let Some(note) = name.starts_with("$I").then(|| std::fs::read(e.path()).ok()).flatten() else { continue };
            let from = String::from_utf16_lossy(&note.get(28..).unwrap_or_default().chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect::<Vec<_>>());
            if !from.starts_with(&format!("{home}\\")) {
                continue;
            }
            let body = e.path().with_file_name(name.replacen("$I", "$R", 1));
            if body.is_dir() { std::fs::remove_dir_all(&body).unwrap() } else { std::fs::remove_file(&body).unwrap() }
            std::fs::remove_file(e.path()).unwrap();
            cleaned += 1;
        }
        assert_eq!(cleaned, 6, "ファイル5つと、空になったフォルダ");
    }
}
