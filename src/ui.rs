//! 画面。上の切り替えで、容量・フォルダ比較・重複さがしの3つを行き来する。
//!
//! 容量の画面はここにある。上にドライブ一覧、左に大きい順のツリー、右にツリーマップ。

mod diff;
mod dupes;
mod sweep;

use std::collections::{HashMap, HashSet};
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant};

use eframe::egui::{
    self, Align, Align2, Color32, FontData, FontDefinitions, FontFamily, FontId, Key, Painter, Pos2,
    Rect, Response, RichText, ScrollArea, Sense, Stroke, StrokeKind, Ui, pos2, text::LayoutJob,
    text::TextFormat, text::TextWrapping, vec2,
};

use crate::fmt::{bytes, count, percent};
use crate::hints::hint;
use crate::cli::{Target, Tool};
use crate::folder::tidy;
use crate::render;
use crate::report;
use crate::scan::{self, Drive, Progress, ScanResult};
use crate::tree::{NONE, Tree};
use crate::treemap::{self, Cell, HEADER, Kind};
use crate::win;

const PLANE: Color32 = Color32::from_rgb(0x0b, 0x0b, 0x0b);
const SURFACE: Color32 = Color32::from_rgb(0x19, 0x19, 0x19);
const HOVER: Color32 = Color32::from_rgb(0x24, 0x24, 0x24);
const SELECTED: Color32 = Color32::from_rgb(0x2b, 0x3a, 0x4d);
const HAIRLINE: Color32 = Color32::from_rgb(0x30, 0x30, 0x30);
const TRACK: Color32 = Color32::from_rgb(0x38, 0x38, 0x38);
const INK: Color32 = Color32::from_rgb(0xef, 0xef, 0xef);
const INK_DIM: Color32 = Color32::from_rgb(0x9c, 0x9c, 0x9c);
const INK_DARK: Color32 = Color32::from_rgb(0x0b, 0x0b, 0x0b);
const ACCENT: Color32 = Color32::from_rgb(0x33, 0x8c, 0xed);
const FILE: Color32 = Color32::from_rgb(0x5a, 0x5a, 0x5a);
const GOOD: Color32 = Color32::from_rgb(0x0a, 0xac, 0x23);
const WARNING: Color32 = Color32::from_rgb(0xfb, 0xb3, 0x15);
const CRITICAL: Color32 = Color32::from_rgb(0xdc, 0x3c, 0x3d);
/// フォルダの深さごとの(塗り, 文字色)。外側ほど明るい、青1色の濃淡。
const DEPTH: [(Color32, Color32); 5] = [
    (Color32::from_rgb(0x9d, 0xc8, 0xf7), INK_DARK),
    (Color32::from_rgb(0x6a, 0xab, 0xf1), INK_DARK),
    (Color32::from_rgb(0x33, 0x8c, 0xed), INK_DARK),
    (Color32::from_rgb(0x23, 0x70, 0xcd), Color32::WHITE),
    (Color32::from_rgb(0x17, 0x57, 0xac), Color32::WHITE),
];

const ROW: f32 = 24.0;
const MAX_DEPTH: u8 = 8;
/// 1フォルダで一度に並べる件数の上限。
const PAGE: usize = 200;
/// 子がこの件数以下のフォルダは、小さいものも省略せずに並べる。
const FEW: usize = 8;

/// 裏で動くスレッドから画面への連絡。
enum Message {
    Scanned(usize, Arc<Progress>, Result<ScanResult, String>),
    Diff(Arc<Progress>, diff::Event),
    Dupes(Arc<Progress>, dupes::Event),
    /// フォルダを選ぶ画面で選ばれた場所。
    Picked(Slot, String),
    Notice(Notice),
}

/// どの機能の画面か。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Mode {
    Space,
    Diff,
    Dupes,
}

/// フォルダの入力欄。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Slot {
    Left,
    Right,
    Dupes,
}

/// 裏で動いている作業。中止を頼む相手と、始めた時刻。
type Job = (Arc<Progress>, Instant);

/// 画面下に出す説明。(左, 右, 右にマウスを載せたとき)
type Status = (String, String, Option<String>);

/// 画面下に数秒だけ出すお知らせ。
struct Notice {
    ok: bool,
    text: String,
    since: Instant,
}

impl Notice {
    fn new(ok: bool, text: String) -> Self {
        Self { ok, text, since: Instant::now() }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum To {
    Clipboard,
    File,
}

/// 画面を画像にする手順の途中経過。
struct Shot {
    to: To,
    /// メニューが消えた画面を撮るために待つフレーム数。撮影を頼んだら None。
    wait: Option<u8>,
}

struct Tab {
    drive: Drive,
    result: Option<ScanResult>,
    scanning: Option<(Arc<Progress>, Instant)>,
    error: Option<String>,
    view: View,
}

#[derive(Default)]
struct View {
    selected: u32,
    /// ツリーマップに表示しているフォルダ。
    focus: u32,
    open: HashSet<u32>,
    limits: HashMap<u32, usize>,
    rows: Vec<Row>,
    rows_stale: bool,
    reveal: bool,
    map: Vec<Cell>,
    map_key: Option<(u32, u8, Rect)>,
}

#[derive(Clone, Copy)]
struct Row {
    node: u32,
    level: u16,
    /// Some なら「他 n 件」の行。node は親フォルダ。
    more: Option<(usize, u64)>,
}

enum Action {
    Select(u32),
    Focus(u32),
    Toggle(u32),
    More(u32),
    Explorer(u32),
    CopyPath(u32),
    Compare(u32),
    FindDupes(u32),
}

enum Export {
    Image(To),
    Text(To),
}

pub struct App {
    mode: Mode,
    diff: diff::Panel,
    dupes: dupes::Panel,
    /// SSDを自動で調べ始めたか。容量の画面を開くまでは調べない。
    begun: bool,
    drops: Option<Receiver<win::Dropped>>,
    tabs: Vec<Tab>,
    current: usize,
    depth: u8,
    elevated: bool,
    tx: Sender<Message>,
    rx: Receiver<Message>,
    notice: Option<Notice>,
    shot: Option<Shot>,
    /// コピーを頼んだもの。(名前, 頼んだ時点のクリップボードの番号)
    copying: Option<(&'static str, u32)>,
    /// 調べ終わったら最初に見せる場所(起動時の引数)。
    start: Option<Target>,
    /// 画像にするだけの、操作できない画面。ボタンや操作の説明を出さない。
    still: bool,
}

impl App {
    pub fn new(
        cc: &eframe::CreationContext<'_>,
        elevated: bool,
        start: Option<Target>,
        tool: Option<Tool>,
        drops: Receiver<win::Dropped>,
    ) -> Self {
        setup_style(&cc.egui_ctx);
        let mut app = Self::with_drives(scan::list_drives(), elevated);
        app.drops = Some(drops);
        app.start = start;
        app.begun = false;
        match tool {
            Some(Tool::Diff(left, right)) => app.open_diff(left, right, &cc.egui_ctx),
            Some(Tool::Dupes(path)) => app.open_dupes(path, &cc.egui_ctx),
            None => app.begin(&cc.egui_ctx),
        }
        app
    }

    /// 容量の画面を初めて開いたときに、SSDを自動で調べ始める。
    fn begin(&mut self, ctx: &egui::Context) {
        if std::mem::replace(&mut self.begun, true) {
            return;
        }
        let asked = self.start.as_ref().map(|t| t.letter);
        if let Some(letter) = asked {
            match self.tabs.iter().position(|tab| tab.drive.letter == letter) {
                Some(i) => self.current = i,
                None => self.notice = Some(Notice::new(false, format!("{letter}: が見つかりません"))),
            }
        }
        for i in 0..self.tabs.len() {
            let drive = &self.tabs[i].drive;
            if drive.ssd == Some(true) || asked == Some(drive.letter) {
                self.start_scan(i, ctx);
            }
        }
    }

    fn with_drives(drives: Vec<Drive>, elevated: bool) -> Self {
        let (tx, rx) = channel();
        let tabs = drives
            .into_iter()
            .map(|drive| Tab {
                drive,
                result: None,
                scanning: None,
                error: None,
                view: View::default(),
            })
            .collect();
        Self {
            mode: Mode::Space,
            diff: Default::default(),
            dupes: Default::default(),
            begun: true,
            drops: None,
            tabs,
            current: 0,
            depth: 5,
            elevated,
            tx,
            rx,
            notice: None,
            shot: None,
            copying: None,
            start: None,
            still: false,
        }
    }

    fn start_scan(&mut self, i: usize, ctx: &egui::Context) {
        let tab = &mut self.tabs[i];
        if tab.scanning.is_some() {
            return;
        }
        tab.error = None;
        tab.drive.refresh_space();
        let progress = Arc::new(Progress::default());
        tab.scanning = Some((progress.clone(), Instant::now()));
        let (drive, elevated, tx, ctx) =
            (tab.drive.clone(), self.elevated, self.tx.clone(), ctx.clone());
        std::thread::spawn(move || {
            let r = std::panic::catch_unwind(|| scan::scan(&drive, elevated, &progress))
                .unwrap_or_else(|_| Err("スキャン中に予期しないエラーが起きました".into()));
            let _ = tx.send(Message::Scanned(i, progress, r));
            ctx.request_repaint();
        });
    }

    /// 調べるのをやめる。裏の読み取りが止まるのは待たず、前の結果があればそのまま残す。
    fn cancel_scan(&mut self) {
        if let Some((progress, _)) = self.tabs[self.current].scanning.take() {
            progress.cancel();
        }
    }

    /// Escや「キャンセル」で、いま見ている画面の作業をやめる。
    fn cancel(&mut self) {
        match self.mode {
            Mode::Space => self.cancel_scan(),
            Mode::Diff => self.diff.cancel(),
            Mode::Dupes => self.dupes.cancel(),
        }
    }

    fn open_diff(&mut self, left: String, right: String, ctx: &egui::Context) {
        self.mode = Mode::Diff;
        self.diff.set(&left, &right);
        self.diff.start(&self.tx, ctx);
    }

    fn open_dupes(&mut self, path: String, ctx: &egui::Context) {
        if self.dupes.asking() {
            return;
        }
        self.mode = Mode::Dupes;
        self.dupes.path = tidy(&path);
        self.dupes.start(&self.tx, ctx);
    }

    /// フォルダを入力欄に入れる。必要なものがそろったら、すぐに始める。
    fn fill(&mut self, slot: Slot, path: &str, ctx: &egui::Context) {
        if self.dupes.asking() {
            return;
        }
        let path = tidy(path);
        match slot {
            Slot::Left => self.diff.left = path,
            Slot::Right => self.diff.right = path,
            Slot::Dupes => return self.open_dupes(path, ctx),
        }
        self.mode = Mode::Diff;
        if !self.diff.left.is_empty() && !self.diff.right.is_empty() {
            self.diff.start(&self.tx, ctx);
        }
    }

    /// フォルダを選ぶ画面を出す。待っている間も画面が固まらないよう、別スレッドで行う。
    fn browse(&self, slot: Slot, ctx: &egui::Context) {
        let (owner, tx, ctx) = (win::active_window(), self.tx.clone(), ctx.clone());
        let title = match slot {
            Slot::Left => "左のフォルダを選ぶ",
            Slot::Right => "右のフォルダを選ぶ",
            Slot::Dupes => "重複をさがすフォルダを選ぶ",
        };
        std::thread::spawn(move || {
            if let Some(path) = win::pick_folder(owner, title) {
                let _ = tx.send(Message::Picked(slot, path));
                ctx.request_repaint();
            }
        });
    }

    /// 落とされたフォルダを、いまの画面と落とした位置に合わせて使う。
    fn take_drops(&mut self, ctx: &egui::Context) {
        let Some(d) = self.drops.as_ref().and_then(|r| r.try_iter().last()) else { return };
        if self.dupes.asking() {
            return;
        }
        // ファイルを落とされたら、それが入っているフォルダのこととみなす
        let folder = |p: &Path| if p.is_dir() { p } else { p.parent().unwrap_or(p) }.display().to_string();
        let mut folders: Vec<String> = d.paths.iter().map(|p| folder(p)).collect();
        folders.dedup();
        match (&folders[..], self.mode) {
            ([], _) => {}
            ([one, rest @ ..], Mode::Dupes) => {
                if !rest.is_empty() {
                    self.notice = Some(Notice::new(false, "重複をさがせるのは1つずつなので、最初のフォルダを調べます".into()));
                }
                self.open_dupes(one.clone(), ctx);
            }
            ([a, b, ..], _) => self.open_diff(a.clone(), b.clone(), ctx),
            ([one], Mode::Diff) => {
                let middle = ctx.content_rect().center().x * ctx.pixels_per_point();
                let slot = if (d.at[0] as f32) < middle { Slot::Left } else { Slot::Right };
                self.fill(slot, one, ctx);
            }
            ([one], Mode::Space) => match Target::parse(one) {
                Ok(t) => self.go_to(t, ctx),
                Err(e) => self.notice = Some(Notice::new(false, e)),
            },
        }
    }

    /// 容量の画面で、その場所を開く。まだ調べていないドライブなら調べる。
    fn go_to(&mut self, t: Target, ctx: &egui::Context) {
        let Some(i) = self.tabs.iter().position(|tab| tab.drive.letter == t.letter) else {
            self.notice = Some(Notice::new(false, format!("{}: は調べられません", t.letter)));
            return;
        };
        self.current = i;
        self.start = Some(t);
        if self.tabs[i].result.is_some() {
            self.show_start(i);
        } else {
            self.start_scan(i, ctx);
        }
    }

    /// 起動時の引数などで頼まれた場所を、調べ終わったドライブの中で開く。
    fn show_start(&mut self, i: usize) {
        let tab = &mut self.tabs[i];
        let Some(res) = &tab.result else { return };
        let Some(t) = self.start.take_if(|t| t.letter == tab.drive.letter) else { return };
        match res.tree.find_typed(&t.folders) {
            Some(n) => tab.view.show(&res.tree, n, self.depth),
            None => {
                let s = format!("{} が見つかりません", t.folders.join("\\"));
                self.notice = Some(Notice::new(false, s));
            }
        }
    }

    fn receive(&mut self, ctx: &egui::Context) {
        while let Ok(message) = self.rx.try_recv() {
            let (i, r) = match message {
                // 中止したあとに届いた結果は捨てる(同じドライブを調べ直していることもある)
                Message::Scanned(_, p, _) if p.is_cancelled() => continue,
                Message::Scanned(i, _, r) => (i, r),
                Message::Diff(p, e) => {
                    self.diff.receive(&p, e);
                    continue;
                }
                Message::Dupes(p, e) => {
                    self.dupes.receive(&p, e);
                    continue;
                }
                Message::Picked(slot, path) => {
                    self.fill(slot, &path, ctx);
                    continue;
                }
                Message::Notice(n) => {
                    self.notice = Some(n);
                    continue;
                }
            };
            let tab = &mut self.tabs[i];
            tab.scanning = None;
            match r {
                Ok(new) => {
                    tab.view = match &tab.result {
                        Some(old) => tab.view.carry_over(&old.tree, &new.tree),
                        None => View::fresh(&new.tree, self.depth),
                    };
                    tab.result = Some(new);
                    self.show_start(i);
                }
                Err(e) => tab.error = Some(e),
            }
        }
    }

    fn apply(&mut self, action: Action, ctx: &egui::Context) {
        let tab = &mut self.tabs[self.current];
        let Some(res) = &tab.result else { return };
        let (t, v) = (&res.tree, &mut tab.view);
        match action {
            Action::Select(n) => v.select(t, n),
            Action::Focus(n) => {
                v.focus = if t.node(n).is_dir() { n } else { t.node(n).parent };
                v.select(t, n);
            }
            Action::Toggle(n) => {
                if !v.open.remove(&n) {
                    v.open.insert(n);
                }
                v.rows_stale = true;
            }
            Action::More(n) => {
                let now = v.limit(t, n);
                v.limits.insert(n, (now + 2000).next_multiple_of(1000));
                v.rows_stale = true;
            }
            Action::CopyPath(n) => {
                let path = t.path(n);
                self.copy_text("パス", path, ctx);
            }
            Action::Explorer(n) => {
                let (path, is_dir) = (t.path(n), t.node(n).is_dir());
                self.explore(&path, is_dir);
            }
            Action::FindDupes(n) => {
                let path = t.path(n);
                self.open_dupes(path, ctx);
            }
            Action::Compare(n) => {
                let path = t.path(n);
                // 1つ目は左に入れて、もう1つ選んでもらう。そろっていたら、新しい比較を始める
                if self.diff.left.is_empty() || !self.diff.right.is_empty() {
                    self.diff.set(&path, "");
                    self.notice = Some(Notice::new(true, format!("比較の左に入れました: {path}　続けて、右に入れるフォルダを選んでください")));
                } else {
                    self.fill(Slot::Right, &path, ctx);
                }
            }
        }
    }

    fn explore(&mut self, path: &str, is_dir: bool) {
        if let Err(e) = open_explorer(path, is_dir) {
            self.notice = Some(Notice::new(false, e));
        }
    }

    fn export(&mut self, e: Export, ctx: &egui::Context) {
        let to = match e {
            Export::Image(to) => {
                self.notice = None;
                self.shot = Some(Shot { to, wait: Some(2) });
                return;
            }
            Export::Text(to) => to,
        };
        let s = match self.mode {
            Mode::Space => {
                let tab = &self.tabs[self.current];
                tab.result.as_ref().map(|r| report::summary(&tab.drive, r, tab.view.focus, self.depth as usize))
            }
            Mode::Diff => self.diff.text(),
            Mode::Dupes => self.dupes.text(),
        };
        // メモ帳などWindowsの作法に合わせた改行にする
        let Some(s) = s.map(|s| s.replace('\n', "\r\n")) else { return };
        match to {
            To::Clipboard => self.copy_text("テキスト", s, ctx),
            To::File => self.save(ctx, "テキスト", "txt", move || Ok(s.into_bytes())),
        }
    }

    fn copy_text(&mut self, what: &'static str, s: String, ctx: &egui::Context) {
        self.copying = Some((what, win::clipboard_sequence()));
        ctx.copy_text(s);
    }

    /// 前のフレームで頼んだコピーが、本当にクリップボードに入ったかを確かめて知らせる。
    fn check_copied(&mut self) {
        if let Some((what, before)) = self.copying.take() {
            let ok = win::clipboard_sequence() != before;
            let result = if ok { "しました" } else { "できませんでした。もう一度試してください" };
            self.notice = Some(Notice::new(ok, format!("{what}をコピー{result}")));
        }
    }

    /// 保存先を聞いて書き込む。待っている間も画面が固まらないよう、別スレッドで行う。
    fn save(
        &self,
        ctx: &egui::Context,
        what: &'static str,
        ext: &'static str,
        content: impl FnOnce() -> Result<Vec<u8>, String> + Send + 'static,
    ) {
        let (what_for, when) = match self.mode {
            Mode::Space => {
                let tab = &self.tabs[self.current];
                (format!("SSDチェック_{}", tab.drive.letter), tab.result.as_ref().map_or(0, |r| r.finished))
            }
            Mode::Diff => ("フォルダ比較".into(), self.diff.finished()),
            Mode::Dupes => ("重複さがし".into(), self.dupes.finished()),
        };
        let stamp = win::local_time(when).replace(['/', ':'], "").replace(' ', "-");
        let name = format!("{what_for}_{stamp}.{ext}");
        let (owner, tx, ctx) = (win::active_window(), self.tx.clone(), ctx.clone());
        std::thread::spawn(move || {
            let title = format!("{what}を保存");
            let kind = if ext == "png" { "PNG画像" } else { "テキスト" };
            let Some(path) = win::save_dialog(owner, &title, &name, kind, ext) else { return };
            // 保存先が途中でリンクにすり替えられても、普段の自分に書ける場所にしか書かない
            let write = |b| win::limited::without_admin(|| std::fs::write(&path, b)).flatten().map_err(|e| e.to_string());
            let saved = content().and_then(write);
            let _ = tx.send(Message::Notice(match saved {
                Ok(()) => Notice::new(true, format!("保存しました: {}", path.display())),
                Err(e) => Notice::new(false, format!("保存できませんでした: {e}")),
            }));
            ctx.request_repaint();
        });
    }

    /// 画面の撮影を進める。メニューが消えるのを待って撮り、届いた画像を渡す。
    fn advance_shot(&mut self, ctx: &egui::Context) {
        let Some(shot) = &mut self.shot else { return };
        match shot.wait {
            Some(0) => {
                shot.wait = None;
                ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(Default::default()));
                ctx.request_repaint();
            }
            Some(n) => {
                shot.wait = Some(n - 1);
                ctx.request_repaint();
            }
            None => {
                let image = ctx.input(|i| {
                    i.events.iter().find_map(|e| match e {
                        egui::Event::Screenshot { image, .. } => Some(image.clone()),
                        _ => None,
                    })
                });
                let Some(image) = image else { return };
                let to = shot.to;
                self.shot = None;
                match to {
                    To::Clipboard => {
                        self.copying = Some(("画像", win::clipboard_sequence()));
                        ctx.copy_image(opaque(&image));
                        ctx.request_repaint();
                    }
                    To::File => self.save(ctx, "画像", "png", move || encode_png(&image)),
                }
            }
        }
    }

    fn keyboard(&mut self, ctx: &egui::Context) {
        // 片づけの確認や結果を出している間は、閉じることだけができる
        if self.dupes.asking() {
            if ctx.input(|i| i.key_pressed(Key::Escape)) {
                self.dupes.dismiss();
            }
            return;
        }
        if ctx.input(|i| i.key_pressed(Key::F5)) {
            match self.mode {
                Mode::Space if self.tabs.is_empty() => {}
                Mode::Space => self.start_scan(self.current, ctx),
                Mode::Diff => self.diff.start(&self.tx, ctx),
                Mode::Dupes => self.dupes.start(&self.tx, ctx),
            }
        }
        if ctx.input(|i| i.key_pressed(Key::Escape)) && !egui::Popup::is_any_open(ctx) && !ctx.wants_keyboard_input() {
            self.cancel();
        }
        // Tabキーでボタンなどを選んでいる間は、そちらの操作を優先する
        if ctx.wants_keyboard_input() {
            return;
        }
        match self.mode {
            Mode::Space if self.tabs.is_empty() => return,
            Mode::Space => {}
            Mode::Diff => return self.diff.keyboard(ctx),
            Mode::Dupes => return self.dupes.keyboard(ctx),
        }
        let tab = &mut self.tabs[self.current];
        let Some(res) = &tab.result else { return };
        let (t, v) = (&res.tree, &mut tab.view);
        let pressed = |k| ctx.input(|i| i.key_pressed(k));
        let step = pressed(Key::ArrowDown) as isize - pressed(Key::ArrowUp) as isize;
        let sel = v.selected;
        let mut action = None;
        if step != 0 {
            v.refresh_rows(t);
            let at = v.rows.iter().position(|r| r.node == sel && r.more.is_none()).unwrap_or(0);
            let mut to = at as isize + step;
            while let Some(r) = usize::try_from(to).ok().and_then(|i| v.rows.get(i)) {
                if r.more.is_none() {
                    action = Some(Action::Select(r.node));
                    break;
                }
                to += step;
            }
        } else if pressed(Key::ArrowRight) && t.node(sel).is_dir() && !v.open.contains(&sel) {
            action = Some(Action::Toggle(sel));
        } else if pressed(Key::ArrowLeft) {
            action = if v.open.contains(&sel) {
                Some(Action::Toggle(sel))
            } else {
                Some(t.node(sel).parent).filter(|&p| p != NONE).map(Action::Select)
            };
        } else if pressed(Key::Enter) {
            action = Some(Action::Focus(sel));
        } else if pressed(Key::Backspace) {
            action = Some(t.node(v.focus).parent).filter(|&p| p != NONE).map(Action::Focus);
        }
        if let Some(a) = action {
            self.apply(a, ctx);
        }
    }

    fn drive_cards(&mut self, ui: &mut Ui) {
        let mut clicked = None;
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = vec2(8.0, 8.0);
            for (i, tab) in self.tabs.iter().enumerate() {
                if drive_card(ui, tab, i == self.current).clicked() {
                    clicked = Some(i);
                }
            }
        });
        if let Some(i) = clicked {
            self.current = i;
        }
    }

    /// いちばん上の、機能の切り替え。
    fn mode_bar(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            for (mode, name, about) in [
                (Mode::Space, "容量", "どのフォルダが容量を使っているかを見る"),
                (Mode::Diff, "フォルダ比較", "2つのフォルダの違うところを見つける"),
                (Mode::Dupes, "重複さがし", "中身が同じファイルを見つける"),
            ] {
                let on = self.mode == mode;
                let text = RichText::new(name).font(bold(14.0)).color(if on { INK } else { INK_DIM });
                let fill = if on { SELECTED } else { Color32::TRANSPARENT };
                let b = egui::Button::new(text).fill(fill).corner_radius(6.0).min_size(vec2(112.0, 28.0));
                if ui.add(b).on_hover_text(about).clicked() {
                    self.mode = mode;
                }
            }
        });
    }

    fn toolbar(&mut self, ui: &mut Ui) -> Option<Action> {
        let mut action = None;
        let mut export = None;
        let mut rescan = false;
        let mut cancel = false;
        let mut depth = self.depth;
        let tab = &self.tabs[self.current];
        ui.horizontal(|ui| {
            if let Some(res) = &tab.result {
                let (t, v) = (&res.tree, &tab.view);
                let up = t.node(v.focus).parent;
                if ui
                    .add_enabled(up != NONE, egui::Button::new("↑ 上へ"))
                    .on_hover_text("ひとつ上のフォルダへ (Backspace)")
                    .clicked()
                {
                    action = Some(Action::Focus(up));
                }
                for (k, n) in t.ancestry(v.focus).into_iter().enumerate() {
                    if k > 0 {
                        ui.label(RichText::new("›").color(INK_DIM));
                    }
                    let text = RichText::new(t.name(n)).color(if n == v.focus { INK } else { INK_DIM });
                    if ui.add(egui::Button::new(text).frame(false).truncate()).clicked() {
                        action = Some(Action::Focus(n));
                    }
                }
                ui.label(RichText::new(bytes(t.node(v.focus).size)).font(bold(14.0)).color(INK));
            }
            ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                if self.still {
                    let when = tab.result.as_ref().map_or(0, |r| r.finished);
                    ui.label(RichText::new(format!("{} 調べ", win::local_time(when))).color(INK_DIM));
                    return;
                }
                if tab.result.is_some() && tab.scanning.is_some() {
                    cancel = ui.button("キャンセル").on_hover_text("読み直すのをやめる (Esc)").clicked();
                } else {
                    rescan = ui
                        .add_enabled(tab.scanning.is_none(), egui::Button::new("↻ 再スキャン"))
                        .on_hover_text("このドライブを読み直す (F5)")
                        .clicked();
                }
                export = export_menu(ui, tab.result.is_some());
                ui.add_space(8.0);
                ui.add_enabled_ui(depth < MAX_DEPTH, |ui| {
                    depth += ui.button(" + ").on_hover_text("もっと深くまで表示").clicked() as u8;
                });
                ui.label(RichText::new(format!("{depth}階層")).color(INK));
                ui.add_enabled_ui(depth > 1, |ui| {
                    depth -= ui.button(" − ").on_hover_text("浅くする").clicked() as u8;
                });
                ui.label(RichText::new("表示の深さ").color(INK_DIM));
            });
        });
        if rescan {
            self.start_scan(self.current, ui.ctx());
        }
        if cancel {
            self.cancel_scan();
        }
        if let Some(e) = export {
            self.export(e, ui.ctx());
        }
        if depth != self.depth {
            self.depth = depth;
            for tab in &mut self.tabs {
                if let Some(r) = &tab.result {
                    tab.view.open = big_folders(&r.tree, r.tree.root, depth);
                    tab.view.rows_stale = true;
                }
            }
        }
        action
    }

    fn status_bar(&mut self, ui: &mut Ui) {
        if self.notice.as_ref().is_some_and(|n| n.since.elapsed() > Duration::from_secs(6)) {
            self.notice = None;
        }
        let (left, right, detail) = match self.mode {
            Mode::Space => self.tabs.get(self.current).map(tab_status).unwrap_or_default(),
            Mode::Diff => self.diff.status(),
            Mode::Dupes => self.dupes.status(),
        };
        ui.horizontal(|ui| {
            if let Some(n) = &self.notice {
                let (mark, color) = if n.ok { ("✓", GOOD) } else { ("⚠", WARNING) };
                ui.label(RichText::new(mark).font(bold(15.0)).color(color));
                ui.add(egui::Label::new(RichText::new(&n.text).font(bold(13.5)).color(INK)).truncate());
                ui.ctx().request_repaint_after(Duration::from_millis(500));
            } else {
                ui.add(egui::Label::new(RichText::new(left).color(INK)).truncate());
            }
            ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                let l = ui.label(RichText::new(right).color(INK_DIM));
                if let Some(why) = detail {
                    l.on_hover_text(why);
                }
            });
        });
    }
}

fn tab_status(tab: &Tab) -> Status {
    let Some(r) = &tab.result else { return Default::default() };
    let how = if r.via_mft { "MFT直読み" } else { "フォルダ走査" };
    let mut s = format!("{how}・{}件・{:.1}秒", count(r.tree.len() as u64), r.elapsed.as_secs_f32());
    if r.denied > 0 {
        s += &format!("・開けないフォルダ {}", count(r.denied as u64));
    }
    let why = r.fallback.as_ref().map(|why| format!("{why}、フォルダを順に調べました"));
    (r.tree.path(tab.view.selected), s, why)
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _: &mut eframe::Frame) {
        self.draw(ctx);
    }
}

fn panel(fill: Color32) -> egui::Frame {
    egui::Frame::new().fill(fill).inner_margin(egui::Margin::symmetric(12, 8))
}

impl App {
    fn draw(&mut self, ctx: &egui::Context) {
        self.receive(ctx);
        self.take_drops(ctx);
        self.check_copied();
        self.advance_shot(ctx);
        if self.tabs.iter().any(|t| t.scanning.is_some()) || self.diff.busy() || self.dupes.busy() {
            ctx.request_repaint_after(Duration::from_millis(50));
        }
        // 片づけの途中で閉じられそうになったら、いま移しているものが済むまで待ってもらう
        if self.dupes.sweeping() && ctx.input(|i| i.viewport().close_requested()) {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.dupes.dismiss();
        }
        if self.dupes.asking() {
            self.mode = Mode::Dupes;
        }
        self.keyboard(ctx);
        if !self.still {
            let frame = egui::Frame::new().fill(PLANE).inner_margin(egui::Margin { left: 12, right: 12, top: 8, bottom: 0 });
            egui::TopBottomPanel::top("mode").frame(frame).show_separator_line(false).show(ctx, |ui| self.mode_bar(ui));
        }
        match self.mode {
            Mode::Space => {
                self.begin(ctx);
                self.draw_space(ctx);
            }
            Mode::Diff | Mode::Dupes => {
                egui::TopBottomPanel::bottom("status").frame(panel(PLANE)).show(ctx, |ui| self.status_bar(ui));
                let command = match self.mode {
                    Mode::Diff => self.diff.draw(ctx, self.still),
                    _ => self.dupes.draw(ctx, self.still),
                };
                if let Some(c) = command {
                    self.obey(c, ctx);
                    ctx.request_repaint();
                }
            }
        }
    }

    /// 比較や重複さがしの画面からの頼みごと。
    fn obey(&mut self, c: PanelCommand, ctx: &egui::Context) {
        match c {
            PanelCommand::Start if self.mode == Mode::Diff => self.diff.start(&self.tx, ctx),
            PanelCommand::Start => self.dupes.start(&self.tx, ctx),
            PanelCommand::Verify => self.diff.verify(&self.tx, ctx),
            PanelCommand::Cancel => self.cancel(),
            PanelCommand::Browse(slot) => self.browse(slot, ctx),
            PanelCommand::Explorer(path, is_dir) => self.explore(&path, is_dir),
            PanelCommand::CopyPath(path) => self.copy_text("パス", path, ctx),
            PanelCommand::Export(e) => self.export(e, ctx),
            PanelCommand::Sweep(pairs) => self.dupes.sweep(pairs, &self.tx, ctx),
            PanelCommand::OpenBin => {
                if let Err(e) = Command::new(win::windows_dir().join("explorer.exe")).arg("shell:RecycleBinFolder").spawn() {
                    self.notice = Some(Notice::new(false, format!("ごみ箱を開けませんでした: {e}")));
                }
            }
            PanelCommand::Tell(good, s) => self.notice = Some(Notice::new(good, s)),
        }
    }

    fn draw_space(&mut self, ctx: &egui::Context) {
        if self.tabs.is_empty() {
            egui::CentralPanel::default().frame(panel(PLANE)).show(ctx, |ui| {
                ui.centered_and_justified(|ui| ui.label("ドライブが見つかりませんでした"));
            });
            return;
        }

        let mut action = None;
        egui::TopBottomPanel::top("top").frame(panel(PLANE)).show(ctx, |ui| {
            self.drive_cards(ui);
            let slow = self.tabs.iter().any(|t| t.drive.fs == "NTFS" && t.drive.ssd == Some(true));
            if !self.elevated && slow {
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    ui.label(RichText::new("⚠").color(WARNING));
                    ui.label("管理者権限がないので、時間のかかる方法で調べています（一部のフォルダは見えません）");
                    if ui.button("管理者で開き直す").clicked() && win::relaunch_elevated() {
                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    }
                });
            }
            ui.add_space(2.0);
            action = self.toolbar(ui);
        });
        egui::TopBottomPanel::bottom("status").frame(panel(PLANE)).show(ctx, |ui| self.status_bar(ui));

        let mut start = false;
        let mut cancel = false;
        let tab = &mut self.tabs[self.current];
        if let Some(res) = &tab.result {
            let (t, v) = (&res.tree, &mut tab.view);
            v.refresh_rows(t);
            egui::SidePanel::left("tree")
                .frame(egui::Frame::new().fill(SURFACE).inner_margin(egui::Margin::symmetric(6, 6)))
                .default_width((ctx.content_rect().width() * 0.46).clamp(420.0, 760.0))
                .width_range(360.0..=1200.0)
                .show(ctx, |ui| action = tree_panel(ui, t, v).or(action.take()));
            egui::CentralPanel::default().frame(panel(PLANE)).show(ctx, |ui| {
                let capturing = self.shot.is_some();
                action = map_panel(ui, t, v, self.depth, capturing, self.still).or(action.take());
            });
        } else {
            egui::CentralPanel::default().frame(panel(SURFACE)).show(ctx, |ui| {
                ui.vertical_centered(|ui| {
                    ui.add_space(ui.available_height() * 0.4);
                    if let Some((p, since)) = &tab.scanning {
                        ui.spinner();
                        let sec = since.elapsed().as_secs_f32();
                        ui.label(format!("{}: を調べています… {}・{sec:.1}秒", tab.drive.letter, p.describe()));
                        ui.add_space(8.0);
                        cancel = ui.button("キャンセル").on_hover_text("調べるのをやめる (Esc)").clicked();
                        let waiting = p.is_preparing();
                        if sec > if waiting { 3.0 } else { 10.0 } {
                            let s = if waiting {
                                "ドライブの応答を待っています。HDDでは数十秒かかることがあります"
                            } else {
                                "このドライブは読み取りに時間がかかっています。先に他のドライブを見ていて大丈夫です"
                            };
                            ui.add_space(8.0);
                            ui.label(RichText::new(s).color(INK_DIM));
                        }
                    } else {
                        if let Some(e) = &tab.error {
                            ui.label(RichText::new(format!("⚠ {e}")).color(INK));
                        } else if tab.drive.ssd == Some(true) {
                            ui.label("まだ調べていません");
                        } else {
                            ui.label("SSD以外のドライブは自動では調べません");
                        }
                        ui.add_space(8.0);
                        start = ui.button("このドライブを調べる").clicked();
                    }
                });
            });
        }
        if start {
            self.start_scan(self.current, ctx);
        }
        if cancel {
            self.cancel_scan();
        }
        if let Some(a) = action {
            self.apply(a, ctx);
            ctx.request_repaint();
        }
    }
}

impl View {
    fn fresh(t: &Tree, depth: u8) -> Self {
        Self {
            selected: t.root,
            focus: t.root,
            open: big_folders(t, t.root, depth),
            rows_stale: true,
            ..Default::default()
        }
    }

    /// 再スキャンしても見ていた場所と開閉状態を保つ。
    fn carry_over(&self, old: &Tree, new: &Tree) -> Self {
        let moved = |n: u32| {
            let names: Vec<String> =
                old.ancestry(n).into_iter().map(|i| old.name(i).to_owned()).collect();
            new.find(&names)
        };
        // 消えたフォルダを見ていた場合は、残っている一番近い親へ
        let nearest = |n: u32| {
            old.ancestry(n).into_iter().rev().find_map(moved).unwrap_or(new.root)
        };
        Self {
            selected: nearest(self.selected),
            focus: nearest(self.focus),
            open: self.open.iter().filter_map(|&n| moved(n)).collect(),
            rows_stale: true,
            ..Default::default()
        }
    }

    /// `n` を開いて、中の大きいフォルダまで見える状態にする。
    fn show(&mut self, t: &Tree, n: u32, depth: u8) {
        if t.node(n).is_dir() {
            self.focus = n;
            self.open.extend(big_folders(t, n, depth));
        } else {
            self.focus = t.node(n).parent;
        }
        self.rows_stale = true;
        self.select(t, n);
    }

    fn select(&mut self, t: &Tree, n: u32) {
        self.selected = n;
        let chain = t.ancestry(n);
        for pair in chain.windows(2) {
            let (parent, child) = (pair[0], pair[1]);
            self.rows_stale |= self.open.insert(parent);
            // 「他 n 件」に隠れている場合は、そこまで表示を伸ばす
            let at = t.children(parent).iter().position(|&c| c == child).unwrap_or(0);
            if at >= self.limit(t, parent) {
                self.limits.insert(parent, at + 20);
                self.rows_stale = true;
            }
        }
        self.reveal = true;
    }

    /// このフォルダの子を何件まで並べるか。大物が埋もれないよう、最初は親の1%以上のものだけ。
    fn limit(&self, t: &Tree, n: u32) -> usize {
        self.limits.get(&n).copied().unwrap_or_else(|| {
            let kids = t.children(n);
            if kids.len() <= FEW {
                return FEW;
            }
            let min = (t.node(n).size / 100).max(1);
            let big = kids.iter().take(PAGE).take_while(|&&c| t.node(c).size >= min).count();
            big.max(3)
        })
    }

    fn refresh_rows(&mut self, t: &Tree) {
        if !std::mem::take(&mut self.rows_stale) {
            return;
        }
        self.rows.clear();
        let mut stack = vec![Row { node: t.root, level: 0, more: None }];
        while let Some(r) = stack.pop() {
            self.rows.push(r);
            if r.more.is_some() || !self.open.contains(&r.node) {
                continue;
            }
            let kids = t.children(r.node);
            let limit = self.limit(t, r.node);
            let shown = if kids.len() > limit { &kids[..limit] } else { kids };
            if shown.len() < kids.len() {
                let hidden = &kids[shown.len()..];
                let size = hidden.iter().map(|&c| t.node(c).size).sum();
                stack.push(Row { node: r.node, level: r.level + 1, more: Some((hidden.len(), size)) });
            }
            stack.extend(shown.iter().rev().map(|&c| Row { node: c, level: r.level + 1, more: None }));
        }
    }
}

/// 最初から開いておくフォルダ: `from` の5%以上を占めるものを `depth` 階層まで。
fn big_folders(t: &Tree, from: u32, depth: u8) -> HashSet<u32> {
    let min = (t.node(from).size / 20).max(1);
    let mut open = HashSet::from([from]);
    let mut level = vec![from];
    for _ in 1..depth {
        level = level
            .iter()
            .flat_map(|&n| t.children(n).iter().take_while(|&&c| t.node(c).size >= min))
            .copied()
            .filter(|&c| t.node(c).is_dir())
            .collect();
        open.extend(&level);
    }
    open
}

fn open_explorer(path: &str, is_dir: bool) -> Result<(), String> {
    // 台帳の上ではフォルダでも、実物がプログラムなら「開く」と実行になってしまうので、必ず確かめる
    let p = Path::new(path);
    if !p.exists() || p.is_dir() != is_dir {
        return Err("開けませんでした（消えたか、Windowsが管理している場所です）".into());
    }
    let arg = match is_dir {
        // "C:\" と囲むと末尾の \" が引用符のエスケープと解釈されうるので、ルートは囲まない
        true if path.ends_with('\\') => path.to_owned(),
        true => format!("\"{path}\""),
        false => format!("/select,\"{path}\""),
    };
    Command::new(win::windows_dir().join("explorer.exe"))
        .raw_arg(arg)
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("エクスプローラーを開けませんでした: {e}"))
}

/// ウィンドウを出さずに、調べた結果を画面と同じ見た目の画像にする。
pub fn snapshot(
    drives: Vec<Drive>,
    letter: char,
    result: ScanResult,
    folder: u32,
    depth: usize,
    size: [u32; 2],
) -> (egui::ColorImage, ScanResult) {
    const SCALE: f32 = 1.25;
    let ctx = egui::Context::default();
    setup_style(&ctx);
    let mut app = App::with_drives(drives, true);
    app.still = true;
    app.depth = depth.clamp(1, MAX_DEPTH as usize) as u8;
    app.current = app.tabs.iter().position(|t| t.drive.letter == letter).unwrap_or(0);
    let mut view = View::fresh(&result.tree, app.depth);
    // スクロールできない画像なので、頼まれた場所だけを開いて見せる
    view.open.clear();
    view.show(&result.tree, folder, app.depth);
    let i = app.current;
    app.tabs[i].view = view;
    app.tabs[i].result = Some(result);
    let image = render::render(&ctx, size, SCALE, |ctx| app.draw(ctx));
    (image, app.tabs[i].result.take().expect("直前に入れた結果"))
}

/// 撮影結果には半透明の値が残っていることがあるので、見たままの不透明な画像にする。
fn opaque(image: &egui::ColorImage) -> egui::ColorImage {
    let mut image = image.clone();
    for p in &mut image.pixels {
        *p = Color32::from_rgb(p.r(), p.g(), p.b());
    }
    image
}

pub fn encode_png(image: &egui::ColorImage) -> Result<Vec<u8>, String> {
    let [w, h] = image.size;
    let rgb: Vec<u8> = image.pixels.iter().flat_map(|p| [p.r(), p.g(), p.b()]).collect();
    let mut out = Vec::new();
    let mut e = png::Encoder::new(&mut out, w as u32, h as u32);
    e.set_color(png::ColorType::Rgb);
    e.set_depth(png::BitDepth::Eight);
    e.write_header()
        .and_then(|mut w| w.write_image_data(&rgb))
        .map_err(|e| format!("画像を作れませんでした: {e}"))?;
    Ok(out)
}

// ---- 部品 ----

/// 比較や重複さがしの画面から、アプリ全体への頼みごと。
enum PanelCommand {
    Start,
    /// 同じとみなしたものを、中身まで確かめる。
    Verify,
    Cancel,
    Browse(Slot),
    Explorer(String, bool),
    CopyPath(String),
    Export(Export),
    /// 確認が済んだので、重複をごみ箱へ移す。
    Sweep(Vec<crate::remove::Pair>),
    OpenBin,
    /// 画面下に一言出す。よい知らせなら true。
    Tell(bool, String),
}

fn export_menu(ui: &mut Ui, enabled: bool) -> Option<Export> {
    let mut chosen = None;
    ui.add_enabled_ui(enabled, |ui| {
        ui.menu_button("書き出し", |ui| {
            let mut item = |ui: &mut Ui, label: &str, e: Export| {
                if ui.button(label).clicked() {
                    chosen = Some(e);
                    ui.close();
                }
            };
            item(ui, "画像をコピー", Export::Image(To::Clipboard));
            item(ui, "画像を保存…", Export::Image(To::File));
            ui.separator();
            item(ui, "テキストをコピー", Export::Text(To::Clipboard));
            item(ui, "テキストを保存…", Export::Text(To::File));
        });
    });
    chosen
}

/// フォルダの入力欄と「参照」。Enterで決定したか、参照を押したときに Some。
fn path_field(ui: &mut Ui, slot: Slot, hint: &str, path: &mut String, width: f32) -> Option<PanelCommand> {
    let mut command = None;
    ui.allocate_ui_with_layout(vec2(width, 30.0), egui::Layout::right_to_left(Align::Center), |ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        if ui.add(egui::Button::new("参照…").min_size(vec2(0.0, 28.0))).on_hover_text("フォルダを選ぶ").clicked() {
            command = Some(PanelCommand::Browse(slot));
        }
        let area = egui::Rect::from_min_size(ui.max_rect().min, vec2(ui.available_width(), 28.0));
        let area = Align2::LEFT_CENTER.align_size_within_rect(area.size(), area.with_max_y(ui.max_rect().bottom()));
        ui.painter().rect_filled(area, 4.0, SURFACE);
        let edit = egui::TextEdit::singleline(path)
            .hint_text(hint)
            .frame(false)
            .margin(egui::Margin::symmetric(8, 5))
            .vertical_align(Align::Center)
            .desired_width(area.width() - 16.0);
        let r = ui.put(area, edit);
        let edge = if r.has_focus() { ACCENT } else { TRACK };
        ui.painter().rect_stroke(area, 4.0, Stroke::new(1.0_f32, edge), StrokeKind::Inside);
        if r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
            command = Some(PanelCommand::Start);
        }
    });
    command
}

/// 画面のまん中に、調べている最中の様子を出す。「キャンセル」が押されたら true。
fn working(ui: &mut Ui, what: &str, job: &Job) -> bool {
    let mut cancel = false;
    ui.vertical_centered(|ui| {
        ui.add_space(ui.available_height() * 0.35);
        ui.spinner();
        ui.label(format!("{what}… {}・{:.1}秒", job.0.describe(), job.1.elapsed().as_secs_f32()));
        ui.add_space(8.0);
        cancel = ui.button("キャンセル").on_hover_text("やめる (Esc)").clicked();
    });
    cancel
}

/// 画面のまん中に、大きな一言と小さな説明を出す。
fn message(ui: &mut Ui, mark: Option<(&str, Color32)>, title: &str, about: &str) {
    ui.vertical_centered(|ui| {
        ui.add_space(ui.available_height() * 0.33);
        if let Some((mark, color)) = mark {
            ui.label(RichText::new(mark).font(bold(34.0)).color(color));
        }
        ui.label(RichText::new(title).font(bold(18.0)).color(INK));
        ui.add_space(4.0);
        ui.label(RichText::new(about).color(INK_DIM));
        ui.add_space(8.0);
    });
}

/// 開閉の三角。
fn arrow(p: &Painter, m: Pos2, open: bool) {
    let tri = if open {
        vec![m + vec2(-4.0, -2.5), m + vec2(4.0, -2.5), m + vec2(0.0, 3.0)]
    } else {
        vec![m + vec2(-2.5, -4.0), m + vec2(3.0, 0.0), m + vec2(-2.5, 4.0)]
    };
    p.add(egui::Shape::convex_polygon(tri, INK_DIM, Stroke::NONE));
}

/// `ratio` だけ `to` に寄せた色。
fn mix(from: Color32, to: Color32, ratio: f32) -> Color32 {
    let c = |a: u8, b: u8| (a as f32 + (b as f32 - a as f32) * ratio).round() as u8;
    Color32::from_rgb(c(from.r(), to.r()), c(from.g(), to.g()), c(from.b(), to.b()))
}

/// 選んだ行が見えるところまでスクロールする位置。すでに見えていれば None。
fn scroll_to(ui: &Ui, id: egui::Id, row: usize) -> Option<f32> {
    let now: f32 = ui.data(|d| d.get_temp(id)).unwrap_or(0.0);
    let (y, h) = (row as f32 * ROW, ui.available_height());
    (y < now || y + ROW > now + h).then(|| (y - h * 0.4).max(0.0))
}

fn body(size: f32) -> FontId {
    FontId::proportional(size)
}
fn bold(size: f32) -> FontId {
    FontId::new(size, FontFamily::Name("bold".into()))
}

/// 幅に収まらなければ「…」で省略して描く。描いた幅を返す。
fn text(p: &Painter, pos: Pos2, align: Align2, s: &str, font: FontId, color: Color32, max: f32) -> f32 {
    if max < 8.0 {
        return 0.0;
    }
    let mut job = LayoutJob::single_section(
        s.to_owned(),
        TextFormat { font_id: font, color, ..Default::default() },
    );
    job.wrap = TextWrapping::truncate_at_width(max);
    let g = p.layout_job(job);
    let r = align.anchor_size(pos, g.size());
    p.galley(r.min, g, color);
    r.width()
}

/// 場所と名前。狭いときは場所のほうを縮めて、名前を見せる。
fn path_text(p: &Painter, pos: Pos2, folder: &str, name: &str, size: f32, max: f32) {
    let width = p.layout_no_wrap(name.to_owned(), body(size), INK).size().x;
    let w = text(p, pos, Align2::LEFT_CENTER, folder, body(size), INK_DIM, (max - width - 2.0).max(0.0));
    text(p, pos + vec2(w, 0.0), Align2::LEFT_CENTER, name, body(size), INK, max - w);
}

fn drive_card(ui: &mut Ui, tab: &Tab, current: bool) -> Response {
    let (rect, resp) = ui.allocate_exact_size(vec2(258.0, 74.0), Sense::click());
    let p = ui.painter();
    let d = &tab.drive;
    let ssd = d.ssd == Some(true);
    let fill = if current { SELECTED } else if resp.hovered() { HOVER } else { SURFACE };
    p.rect_filled(rect, 6.0, fill);
    let edge = if current { ACCENT } else { HAIRLINE };
    p.rect_stroke(rect, 6.0, Stroke::new(1.0_f32, edge), StrokeKind::Inside);

    let r = rect.shrink2(vec2(12.0, 9.0));
    let ink = if ssd || current { INK } else { INK_DIM };
    let free_ratio = d.free as f64 / d.total.max(1) as f64;
    let level = match free_ratio {
        x if x < 0.05 => Some((CRITICAL, "残りわずか")),
        x if x < 0.10 => Some((WARNING, "少なめ")),
        _ => None,
    };
    let free = format!("空き {}", bytes(d.free));
    let w = text(p, r.right_top(), Align2::RIGHT_TOP, &free, bold(14.0), ink, r.width());
    let title = if d.label.is_empty() { format!("{}:", d.letter) } else { format!("{}: {}", d.letter, d.label) };
    text(p, r.left_top(), Align2::LEFT_TOP, &title, bold(14.0), ink, r.width() - w - 8.0);

    let bar = Rect::from_min_size(pos2(r.min.x, r.min.y + 25.0), vec2(r.width(), 6.0));
    p.rect_filled(bar, 3.0, TRACK);
    let mut used = bar;
    used.set_width(bar.width() * (1.0 - free_ratio) as f32);
    p.rect_filled(used, 3.0, level.map_or(if ssd { ACCENT } else { INK_DIM }, |l| l.0));

    let mut left = r.left_bottom();
    if let Some((color, label)) = level {
        left.x += text(p, left, Align2::LEFT_BOTTOM, "⚠", body(12.0), color, 20.0) + 4.0;
        left.x += text(p, left, Align2::LEFT_BOTTOM, label, body(12.0), ink, 90.0) + 8.0;
    }
    let state = if let Some((pr, _)) = &tab.scanning {
        if pr.is_preparing() { pr.describe() } else { format!("調査中 {}", pr.describe()) }
    } else if tab.error.is_some() {
        "調査できませんでした".into()
    } else {
        format!("{}・全{}", d.kind().unwrap_or("種類不明"), bytes(d.total))
    };
    text(p, r.right_bottom(), Align2::RIGHT_BOTTOM, &state, body(12.0), INK_DIM, r.right() - left.x);
    resp
}

struct Columns {
    name: Rect,
    bar: Rect,
    size: f32,
    files: f32,
    date: f32,
}

fn columns(r: Rect) -> Columns {
    let date = r.right() - 8.0;
    let files = date - 84.0;
    let size = files - 74.0;
    let bar_right = size - 74.0;
    let bar = Rect::from_min_max(pos2(bar_right - 96.0, r.top()), pos2(bar_right, r.bottom()));
    let name = Rect::from_min_max(r.min, pos2(bar.left() - 10.0, r.bottom()));
    Columns { name, bar, size, files, date }
}

fn tree_panel(ui: &mut Ui, t: &Tree, v: &mut View) -> Option<Action> {
    let mut action = None;
    ui.spacing_mut().item_spacing.y = 0.0;
    let (head, _) = ui.allocate_exact_size(vec2(ui.available_width(), ROW), Sense::hover());
    // スクロールバーのぶん、見出しも本文と同じだけ右を空ける
    let bar_width = ui.spacing().scroll.bar_width + ui.spacing().scroll.bar_inner_margin;
    let c = columns(head.with_max_x(head.right() - bar_width));
    let p = ui.painter();
    let cy = head.center().y;
    let label = |x, a, s| text(p, pos2(x, cy), a, s, body(12.0), INK_DIM, 110.0);
    label(c.name.left() + 22.0, Align2::LEFT_CENTER, "名前（大きい順）");
    label(c.bar.left(), Align2::LEFT_CENTER, "全体に占める割合");
    label(c.size, Align2::RIGHT_CENTER, "サイズ");
    label(c.files, Align2::RIGHT_CENTER, "ファイル数");
    label(c.date, Align2::RIGHT_CENTER, "最終更新");
    p.hline(head.x_range(), head.bottom(), Stroke::new(1.0_f32, HAIRLINE));

    let mut area = ScrollArea::vertical().auto_shrink(false).animated(false);
    if std::mem::take(&mut v.reveal) {
        let at = v.rows.iter().position(|r| r.node == v.selected && r.more.is_none());
        if let Some(at) = at {
            if let Some(y) = scroll_to(ui, ui.make_persistent_id("tree-offset"), at) {
                area = area.vertical_scroll_offset(y);
            }
        }
    }
    let total = t.node(t.root).size;
    let out = area.show_rows(ui, ROW, v.rows.len(), |ui, range| {
        for i in range {
            let row = v.rows[i];
            let (rect, resp) =
                ui.allocate_exact_size(vec2(ui.available_width(), ROW), Sense::click());
            if let Some(a) = tree_row(ui, t, v, row, rect, &resp, total) {
                action = Some(a);
            }
        }
    });
    let id = ui.make_persistent_id("tree-offset");
    ui.data_mut(|d| d.insert_temp(id, out.state.offset.y));
    action
}

fn tree_row(
    ui: &Ui,
    t: &Tree,
    v: &View,
    row: Row,
    rect: Rect,
    resp: &Response,
    total: u64,
) -> Option<Action> {
    let p = ui.painter();
    let c = columns(rect);
    let cy = rect.center().y;
    let n = t.node(row.node);
    let selected = row.more.is_none() && row.node == v.selected;
    if selected || resp.hovered() || resp.context_menu_opened() {
        p.rect_filled(rect, 3.0, if selected { SELECTED } else { HOVER });
    }
    let x = c.name.left() + 4.0 + row.level as f32 * 16.0;

    if let Some((hidden, size)) = row.more {
        let s = format!("他 {}件を表示…", count(hidden as u64));
        text(p, pos2(x + 18.0, cy), Align2::LEFT_CENTER, &s, body(13.0), ACCENT, c.name.right() - x);
        text(p, pos2(c.size, cy), Align2::RIGHT_CENTER, &bytes(size), body(13.0), INK_DIM, 72.0);
        return resp.clicked().then_some(Action::More(row.node));
    }

    let expandable = n.is_dir() && !t.children(row.node).is_empty();
    let open = v.open.contains(&row.node);
    if expandable {
        arrow(p, pos2(x + 6.0, cy), open);
    }
    icon(p, pos2(x + 22.0, cy), n.is_dir());

    let name = if row.level == 0 { t.path(row.node) } else { t.name(row.node).to_owned() };
    let name_x = x + 34.0;
    let room = c.name.right() - name_x;
    let font = if n.is_dir() { bold(13.5) } else { body(13.5) };
    let w = text(p, pos2(name_x, cy), Align2::LEFT_CENTER, &name, font, INK, room);
    let note = if n.is_link() { Some("リンク（中身は別の場所）") } else { hint(&name, row.level == 1) };
    if let Some(h) = note {
        if room - w > 60.0 {
            text(p, pos2(name_x + w + 10.0, cy), Align2::LEFT_CENTER, h, body(12.0), INK_DIM, room - w - 10.0);
        }
    }

    let track = Rect::from_min_size(pos2(c.bar.left(), cy - 3.0), vec2(56.0, 6.0));
    p.rect_filled(track, 3.0, TRACK);
    let ratio = n.size as f32 / total.max(1) as f32;
    if ratio > 0.002 {
        let mut b = track;
        b.set_width((track.width() * ratio).max(2.0));
        p.rect_filled(b, 3.0, if n.is_dir() { ACCENT } else { INK_DIM });
    }
    let right = |x: f32, s: &str, color| text(p, pos2(x, cy), Align2::RIGHT_CENTER, s, body(13.0), color, 80.0);
    right(c.bar.right(), &percent(n.size, total), INK_DIM);
    text(p, pos2(c.size, cy), Align2::RIGHT_CENTER, &bytes(n.size), bold(13.5), INK, 72.0);
    if n.is_dir() {
        right(c.files, &count(n.files as u64), INK_DIM);
    }
    if n.modified > 0 {
        right(c.date, &win::local_date(n.modified), INK_DIM);
    }

    context_menu(resp, row.node, n.is_dir()).or_else(|| {
        let on_arrow = expandable
            && resp.interact_pointer_pos().is_some_and(|q| (x - 6.0..x + 16.0).contains(&q.x));
        if resp.double_clicked() && !on_arrow {
            Some(Action::Focus(row.node))
        } else if resp.clicked() && on_arrow {
            Some(Action::Toggle(row.node))
        } else if resp.clicked() || resp.secondary_clicked() {
            Some(Action::Select(row.node))
        } else {
            None
        }
    })
}

/// フォルダ/ファイルの小さなアイコン。
fn icon(p: &Painter, c: Pos2, dir: bool) {
    if dir {
        let r = Rect::from_center_size(c + vec2(0.0, 1.0), vec2(13.0, 9.0));
        p.rect_filled(Rect::from_min_size(r.min - vec2(0.0, 2.0), vec2(6.0, 4.0)), 1.0, ACCENT);
        p.rect_filled(r, 1.5, ACCENT);
    } else {
        p.rect_filled(Rect::from_center_size(c, vec2(9.0, 12.0)), 1.5, FILE);
    }
}

fn context_menu(resp: &Response, node: u32, is_dir: bool) -> Option<Action> {
    let mut action = None;
    resp.context_menu(|ui| {
        if ui.button("エクスプローラーで開く").clicked() {
            action = Some(Action::Explorer(node));
            ui.close();
        }
        if is_dir && ui.button("このフォルダの中を大きく見る").clicked() {
            action = Some(Action::Focus(node));
            ui.close();
        }
        if ui.button("パスをコピー").clicked() {
            action = Some(Action::CopyPath(node));
            ui.close();
        }
        if is_dir {
            ui.separator();
            if ui.button("この中の重複をさがす").clicked() {
                action = Some(Action::FindDupes(node));
                ui.close();
            }
            if ui.button("フォルダ比較に入れる").clicked() {
                action = Some(Action::Compare(node));
                ui.close();
            }
        }
    });
    action
}

/// `capturing` なら、マウスの下の強調や説明を出さない(撮影中に写り込まないように)。
fn map_panel(ui: &mut Ui, t: &Tree, v: &mut View, depth: u8, capturing: bool, still: bool) -> Option<Action> {
    ui.horizontal(|ui| {
        let key = |ui: &mut Ui, colors: &[Color32], s: &str| {
            for &c in colors {
                let (r, _) = ui.allocate_exact_size(vec2(10.0, 10.0), Sense::hover());
                ui.painter().rect_filled(r, 2.0, c);
            }
            ui.label(RichText::new(s).size(12.0).color(INK_DIM));
        };
        ui.spacing_mut().item_spacing.x = 3.0;
        let used = DEPTH.len().min(depth as usize);
        key(ui, &DEPTH.map(|d| d.0)[..used], " フォルダ（濃いほど深い）");
        ui.add_space(10.0);
        key(ui, &[FILE], " ファイル");
        ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
            let s = if still { "面積＝容量" } else { "面積＝容量　ダブルクリックで中へ・右クリックでメニュー" };
            ui.add(egui::Label::new(RichText::new(s).size(12.0).color(INK_DIM)).truncate());
        });
    });

    let (area, resp) = ui.allocate_exact_size(ui.available_size(), Sense::click());
    let key = Some((v.focus, depth, area));
    if v.map_key != key {
        v.map = treemap::layout(t, v.focus, area, depth);
        v.map_key = key;
    }
    let p = ui.painter().with_clip_rect(area);
    p.rect_filled(area, 0.0, SURFACE);
    if v.map.is_empty() {
        text(&p, area.center(), Align2::CENTER_CENTER, "中身はありません", body(14.0), INK_DIM, area.width());
    }
    for c in &v.map {
        draw_cell(&p, t, c, v.focus == t.root);
    }

    // 親→子の順に並んでいるので、後ろから探すと一番内側が見つかる
    let hit = |q: Pos2| v.map.iter().rev().find(|c| c.rect.contains(q));
    let hovered = resp.hover_pos().filter(|_| !capturing).and_then(hit);
    if let Some(c) = hovered {
        p.rect_stroke(c.rect, 2.0, Stroke::new(1.0_f32, INK), StrokeKind::Inside);
    }
    if let Some(c) = v.map.iter().find(|c| c.node == v.selected) {
        p.rect_stroke(c.rect, 2.0, Stroke::new(2.0_f32, Color32::WHITE), StrokeKind::Outside);
    }

    let menu = context_menu(&resp, v.selected, t.node(v.selected).is_dir());
    let target = resp.interact_pointer_pos().and_then(hit).map(|c| c.node);
    let action = menu.or(match target {
        Some(n) if resp.double_clicked() => Some(Action::Focus(n)),
        Some(n) if resp.clicked() || resp.secondary_clicked() => Some(Action::Select(n)),
        _ => None,
    });
    if let Some(node) = hovered.map(|c| c.node) {
        if !resp.context_menu_opened() {
            resp.on_hover_ui_at_pointer(|ui| tooltip(ui, t, node));
        }
    }
    action
}

fn draw_cell(p: &Painter, t: &Tree, c: &Cell, at_drive_root: bool) {
    let (fill, ink) = match c.kind {
        Kind::File => (FILE, Color32::WHITE),
        _ => DEPTH[(c.depth as usize - 1).min(DEPTH.len() - 1)],
    };
    p.rect_filled(c.rect, 2.0, fill);
    let n = t.node(c.node);
    let (r, name) = (c.rect, t.name(c.node));
    if c.kind == Kind::Group {
        p.rect_filled(treemap::group_inner(r), 0.0, SURFACE);
        let y = r.top() + HEADER / 2.0;
        let size = bytes(n.size);
        let room = r.width() - 10.0;
        let used = if room > 130.0 {
            text(p, pos2(r.right() - 5.0, y), Align2::RIGHT_CENTER, &size, body(12.0), ink, 70.0) + 6.0
        } else {
            0.0
        };
        text(p, pos2(r.left() + 5.0, y), Align2::LEFT_CENTER, name, bold(12.0), ink, room - used);
        return;
    }
    if r.width() < 34.0 || r.height() < 17.0 {
        return;
    }
    let q = r.shrink2(vec2(5.0, 2.0));
    text(p, q.min, Align2::LEFT_TOP, name, body(12.0), ink, q.width());
    if r.height() >= 34.0 && r.width() >= 58.0 {
        text(p, q.min + vec2(0.0, 15.0), Align2::LEFT_TOP, &bytes(n.size), bold(12.0), ink, q.width());
    }
    if r.height() >= 52.0 && r.width() > 120.0 {
        if let Some(h) = hint(name, at_drive_root && c.depth == 1) {
            text(p, q.min + vec2(0.0, 30.0), Align2::LEFT_TOP, h, body(11.0), ink, q.width());
        }
    }
}

fn tooltip(ui: &mut Ui, t: &Tree, node: u32) {
    let n = t.node(node);
    ui.set_max_width(520.0);
    ui.horizontal(|ui| {
        ui.label(RichText::new(bytes(n.size)).font(bold(17.0)).color(INK));
        let share = percent(n.size, t.node(t.root).size);
        ui.label(RichText::new(format!("全体の{share}")).color(INK_DIM));
    });
    ui.label(RichText::new(t.path(node)).color(INK));
    let mut s = String::new();
    if n.is_dir() {
        s = format!("{}ファイル", count(n.files as u64));
    }
    if n.modified > 0 {
        if !s.is_empty() {
            s.push('・');
        }
        s += &format!("最終更新 {}", win::local_date(n.modified));
    }
    ui.label(RichText::new(s).color(INK_DIM));
    if let Some(h) = hint(t.name(node), n.parent == t.root) {
        ui.label(RichText::new(h).color(INK));
    }
}

// ---- 見た目の初期設定 ----

fn setup_style(ctx: &egui::Context) {
    let mut fonts = FontDefinitions::empty();
    let dir = win::windows_dir().join("Fonts");
    let mut names = Vec::new();
    // (ファイル, 書体番号)。Yu Gothic UIが無い環境ではメイリオを使う
    let candidates = [
        ("ui", "YuGothM.ttc", 1),
        ("semibold", "YuGothB.ttc", 2),
        ("meiryo", "meiryo.ttc", 2),
        ("symbol", "seguisym.ttf", 0),
        ("latin", "segoeui.ttf", 0),
    ];
    for (name, file, index) in candidates {
        if name == "meiryo" && names.contains(&"ui") {
            continue;
        }
        if let Ok(data) = std::fs::read(dir.join(file)) {
            let mut f = FontData::from_owned(data);
            f.index = index;
            fonts.font_data.insert(name.into(), Arc::new(f));
            names.push(name);
        }
    }
    let list = |skip: &str| -> Vec<String> {
        names.iter().filter(|n| **n != skip).map(|n| n.to_string()).collect()
    };
    let mut heavy = list("ui");
    heavy.sort_by_key(|n| n != "semibold");
    fonts.families.insert(FontFamily::Proportional, list("semibold"));
    fonts.families.insert(FontFamily::Monospace, list("semibold"));
    fonts.families.insert(FontFamily::Name("bold".into()), heavy);
    ctx.set_fonts(fonts);

    ctx.set_theme(egui::Theme::Dark);
    ctx.all_styles_mut(|s| {
        for (_, f) in s.text_styles.iter_mut() {
            f.size = 13.5;
        }
        s.interaction.tooltip_delay = 0.0;
        s.interaction.show_tooltips_only_when_still = false;
        s.interaction.selectable_labels = false;
        s.spacing.button_padding = vec2(8.0, 4.0);
        s.spacing.scroll = egui::style::ScrollStyle::solid();
        s.visuals.panel_fill = PLANE;
        s.visuals.window_fill = Color32::from_rgb(0x22, 0x22, 0x22);
        s.visuals.override_text_color = None;
        s.visuals.widgets.noninteractive.fg_stroke.color = INK;
        s.visuals.widgets.noninteractive.bg_stroke.color = HAIRLINE;
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::folder::tests::Temp;
    use crate::tree::{Batch, F_DIR, Raw};
    use eframe::egui::{Event, Modifiers, PointerButton, RawInput};

    const GB: u64 = 1 << 30;

    /// 画面を出さずに操作を再現する。
    struct Bench {
        ctx: egui::Context,
        app: App,
        time: f64,
        texts: Vec<(String, Rect)>,
        copied: Option<String>,
        copied_image: Option<egui::ColorImage>,
        shot_requested: bool,
    }

    fn tree(extra: &[(u32, u32, u64, u8, &str)]) -> Tree {
        let mut items = vec![
            (0, 0, 0, F_DIR, ""),
            (1, 0, 0, F_DIR, "Users"),
            (2, 1, 0, F_DIR, "me"),
            (3, 2, 50 * GB, 0, "movie.mp4"),
            (4, 2, 20 * GB, 0, "backup.zip"),
            (5, 0, 0, F_DIR, "Windows"),
            (6, 5, 25 * GB, 0, "system.bin"),
            (7, 0, 5 * GB, 0, "pagefile.sys"),
            (8, 0, 0, F_DIR, "many"),
            (9, 8, GB, 0, "large.bin"),
        ];
        items.extend_from_slice(extra);
        let names: Vec<String> = (0..50).map(|i| format!("tiny{i:02}")).collect();
        items.extend(names.iter().enumerate().map(|(i, n)| (100 + i as u32, 8, 1000, 0, n.as_str())));
        let mut b = Batch::default();
        for (id, parent, size, flags, name) in items {
            let (name_off, name_len) = b.push_name(name.encode_utf16());
            b.raws.push(Raw { id, parent, size, modified: 1_700_000_000, name_off, name_len, flags });
        }
        Tree::build(vec![b], 0, 200, "X:")
    }

    fn result(tree: Tree) -> ScanResult {
        ScanResult {
            tree,
            via_mft: true,
            fallback: None,
            denied: 0,
            finished: 1_700_000_000,
            elapsed: Duration::from_secs(1),
        }
    }

    impl Bench {
        fn new() -> Self {
            let ctx = egui::Context::default();
            setup_style(&ctx);
            let drive = |letter, ssd| Drive {
                letter,
                label: "test".into(),
                fs: "NTFS".into(),
                ssd: Some(ssd),
                total: 200 * GB,
                free: 100 * GB,
            };
            let app = App::with_drives(vec![drive('X', true), drive('Y', false)], true);
            app.tx.send(Message::Scanned(0, Arc::default(), Ok(result(tree(&[]))))).unwrap();
            let mut b = Self { ctx, app, time: 0.0, texts: vec![], copied: None, copied_image: None, shot_requested: false };
            b.frame(vec![]);
            b.frame(vec![]);
            b
        }
        fn frame(&mut self, events: Vec<Event>) {
            self.time += 0.05;
            let input = RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(1400.0, 850.0))),
                time: Some(self.time),
                events,
                ..Default::default()
            };
            let out = self.ctx.run(input, |ctx| self.app.draw(ctx));
            self.texts.clear();
            for s in &out.shapes {
                collect(&s.shape, &mut self.texts);
            }
            for c in out.platform_output.commands {
                match c {
                    egui::OutputCommand::CopyText(t) => self.copied = Some(t),
                    egui::OutputCommand::CopyImage(i) => self.copied_image = Some(i),
                    _ => {}
                }
            }
            self.shot_requested = out
                .viewport_output
                .values()
                .flat_map(|v| &v.commands)
                .any(|c| matches!(c, egui::ViewportCommand::Screenshot(_)));
        }
        fn click(&mut self, pos: Pos2, button: PointerButton, times: usize) {
            self.time += 1.0; // 前のクリックとダブルクリック扱いにならないように
            self.frame(vec![Event::PointerMoved(pos)]);
            // ヒントが出る瞬間の1フレームだけは押せないので、人と同じようにひと呼吸おく
            self.frame(vec![]);
            for _ in 0..times {
                for pressed in [true, false] {
                    self.frame(vec![Event::PointerButton { pos, button, pressed, modifiers: Modifiers::NONE }]);
                }
            }
            self.frame(vec![]);
        }
        fn key(&mut self, key: Key) {
            for pressed in [true, false] {
                self.frame(vec![Event::Key { key, physical_key: None, pressed, repeat: false, modifiers: Modifiers::NONE }]);
            }
            self.frame(vec![]);
        }
        /// 左のツリー(左半分)にある文字の位置。
        fn in_tree(&self, s: &str) -> Pos2 {
            self.find(s, |r| r.left() < 600.0 && r.top() > 130.0)
        }
        /// 裏の作業が終わるまで画面を進める。
        fn settle(&mut self) {
            let since = Instant::now();
            while self.app.diff.busy() || self.app.dupes.busy() {
                assert!(since.elapsed() < Duration::from_secs(20), "終わらない: {:?}", self.texts);
                std::thread::sleep(Duration::from_millis(5));
                self.frame(vec![]);
            }
            self.frame(vec![]);
            self.frame(vec![]);
        }
        fn in_map(&self, s: &str) -> Pos2 {
            self.find(s, |r| r.left() > 660.0 && r.top() > 150.0)
        }
        fn find(&self, s: &str, ok: impl Fn(&Rect) -> bool) -> Pos2 {
            let hit = self.texts.iter().find(|(t, r)| t == s && ok(r));
            hit.unwrap_or_else(|| panic!("「{s}」が見つからない: {:?}", self.texts)).1.center()
        }
        fn shows(&self, s: &str) -> bool {
            self.texts.iter().any(|(t, _)| t.contains(s))
        }
        fn paths(&self) -> (String, String) {
            let tab = &self.app.tabs[0];
            let t = &tab.result.as_ref().unwrap().tree;
            (t.path(tab.view.selected), t.path(tab.view.focus))
        }
    }

    fn collect(s: &egui::Shape, out: &mut Vec<(String, Rect)>) {
        match s {
            egui::Shape::Text(t) => {
                out.push((t.galley.text().to_owned(), t.galley.rect.translate(t.pos.to_vec2())));
            }
            egui::Shape::Vec(v) => v.iter().for_each(|s| collect(s, out)),
            _ => {}
        }
    }

    #[test]
    fn opens_with_big_folders_visible_and_small_ones_folded() {
        let mut b = Bench::new();
        b.in_tree("movie.mp4");
        b.in_map("movie.mp4");
        assert!(!b.shows("tiny00"));
        // 開くと小さいものは畳まれていて、「他」を押すと全部出る
        let row = b.in_tree("many");
        b.click(row, PointerButton::Primary, 1);
        b.key(Key::ArrowRight);
        let more = b.in_tree("他 48件を表示…");
        b.click(more, PointerButton::Primary, 1);
        assert_eq!(b.app.tabs[0].view.rows.iter().filter(|r| r.more.is_none()).count(), 10 + 50);
    }

    #[test]
    fn mouse_and_keyboard_navigation() {
        let mut b = Bench::new();
        let pos = b.in_map("movie.mp4");
        b.click(pos, PointerButton::Primary, 1);
        assert_eq!(b.paths(), (r"X:\Users\me\movie.mp4".into(), r"X:\".into()));

        let pos = b.in_tree("Users");
        b.click(pos, PointerButton::Primary, 2);
        assert_eq!(b.paths(), (r"X:\Users".into(), r"X:\Users".into()), "ダブルクリックで中へ");
        b.key(Key::Backspace);
        assert_eq!(b.paths().1, r"X:\");
        b.key(Key::ArrowDown);
        b.key(Key::ArrowDown);
        assert_eq!(b.paths().0, r"X:\Users\me");
        b.key(Key::ArrowLeft);
        assert!(!b.texts.iter().any(|(t, r)| t == "movie.mp4" && r.left() < 600.0), "閉じた");
        b.key(Key::Enter);
        assert_eq!(b.paths().1, r"X:\Users\me");
    }

    #[test]
    fn tooltip_and_context_menu_work() {
        let mut b = Bench::new();
        let pos = b.in_map("pagefile.sys");
        b.frame(vec![Event::PointerMoved(pos)]);
        b.frame(vec![]);
        b.frame(vec![]);
        assert!(b.shows(r"X:\pagefile.sys") && b.shows("全体の5.0%"), "{:?}", b.texts);

        b.click(pos, PointerButton::Secondary, 1);
        b.frame(vec![]);
        let item = b.find("パスをコピー", |_| true);
        b.click(item, PointerButton::Primary, 1);
        assert_eq!(b.copied.as_deref(), Some(r"X:\pagefile.sys"));
        assert!(!b.shows("エクスプローラーで開く"), "メニューは閉じる");
    }

    /// 実際にエクスプローラーが開くので、普段は実行しない。
    #[test]
    #[ignore]
    fn explorer_opens_awkward_paths() {
        let dir = std::env::temp_dir().join("ssd-check, テスト & (1)");
        std::fs::create_dir_all(dir.join("中 身")).unwrap();
        std::fs::write(dir.join("a, b.txt"), "x").unwrap();
        open_explorer(&dir.join("中 身").display().to_string(), true).unwrap();
        open_explorer(&dir.join("a, b.txt").display().to_string(), false).unwrap();
        assert!(open_explorer(r"Q:\nothing", true).is_err());
    }

    #[test]
    fn exports_text_of_the_focused_folder() {
        let mut b = Bench::new();
        let pos = b.in_tree("Users");
        b.click(pos, PointerButton::Primary, 2);
        let menu = b.find("書き出し", |_| true);
        b.click(menu, PointerButton::Primary, 1);
        let item = b.find("テキストをコピー", |_| true);
        b.click(item, PointerButton::Primary, 1);
        let s = b.copied.clone().unwrap();
        assert!(s.contains("X: test  全 200 GB / 使用 100 GB / 空き 100 GB（2023/11/1"), "{s}");
        let (_, body) = s.split_once("名前\r\n").unwrap();
        assert_eq!(
            body,
            [
                "  70.0 GB     69%  X:\\Users\\\r\n",
                "  70.0 GB     69%    me\\\r\n",
                "  50.0 GB     50%      movie.mp4\r\n",
                "  20.0 GB     20%      backup.zip\r\n",
            ]
            .concat()
        );
    }

    #[test]
    fn exports_image_without_menu_or_tooltip() {
        let mut b = Bench::new();
        let menu = b.find("書き出し", |_| true);
        b.click(menu, PointerButton::Primary, 1);
        let item = b.find("画像をコピー", |_| true);
        // 項目はマップの上に出るので、クリック後のマウスはマップの上にある
        b.frame(vec![Event::PointerMoved(item)]);
        for pressed in [true, false] {
            let button = PointerButton::Primary;
            b.frame(vec![Event::PointerButton { pos: item, button, pressed, modifiers: Modifiers::NONE }]);
        }
        let mut frames = 0;
        while !b.shot_requested {
            b.frame(vec![]);
            frames += 1;
            assert!(frames < 10, "撮影が始まらない");
        }
        assert!(!b.shows("画像を保存…"), "メニューが写り込む");
        assert!(!b.shows("全体の"), "説明が写り込む");

        let image = egui::ColorImage::new([2, 1], vec![Color32::from_rgba_premultiplied(9, 8, 7, 100); 2]);
        b.frame(vec![Event::Screenshot {
            viewport_id: egui::ViewportId::ROOT,
            user_data: Default::default(),
            image: Arc::new(image),
        }]);
        assert_eq!(b.copied_image.unwrap().pixels, [Color32::from_rgb(9, 8, 7); 2]);
        assert!(b.app.shot.is_none());
    }

    #[test]
    fn cancels_a_scan() {
        let mut b = Bench::new();
        let begin = |b: &mut Bench, i: usize| {
            let p = Arc::new(Progress::default());
            b.app.current = i;
            b.app.tabs[i].scanning = Some((p.clone(), Instant::now()));
            b.frame(vec![]);
            b.frame(vec![]);
            p
        };
        // 初めて調べるドライブ: まん中のボタンで中止し、また調べ直せる状態に戻る
        let p = begin(&mut b, 1);
        assert!(b.shows("準備中") && !b.shows("0件"));
        let at = b.find("キャンセル", |_| true);
        b.click(at, PointerButton::Primary, 1);
        assert!(p.is_cancelled() && b.app.tabs[1].scanning.is_none());
        assert!(b.shows("このドライブを調べる"));

        // 行き違いで届いた結果は、調べ直しているほうに影響しない
        let again = begin(&mut b, 1);
        b.app.tx.send(Message::Scanned(1, p, Ok(result(tree(&[]))))).unwrap();
        b.frame(vec![]);
        assert!(b.app.tabs[1].scanning.is_some() && b.app.tabs[1].result.is_none());
        b.key(Key::Escape);
        assert!(again.is_cancelled());

        // 再スキャンの中止では、前の結果が残る
        let p = begin(&mut b, 0);
        let at = b.find("キャンセル", |_| true);
        b.click(at, PointerButton::Primary, 1);
        assert!(p.is_cancelled());
        b.in_tree("movie.mp4");
    }

    #[test]
    fn starts_at_the_requested_folder() {
        let mut b = Bench::new();
        b.app.start = Some(Target { letter: 'X', folders: vec!["users".into(), "ME".into()] });
        b.app.tabs[0].result = None;
        b.app.tx.send(Message::Scanned(0, Arc::default(), Ok(result(tree(&[]))))).unwrap();
        b.frame(vec![]);
        assert_eq!(b.paths(), (r"X:\Users\me".into(), r"X:\Users\me".into()));
        assert!(b.app.start.is_none());
    }

    #[test]
    fn snapshot_draws_without_a_window() {
        let b = Bench::new();
        let drives = b.app.tabs.iter().map(|t| t.drive.clone()).collect();
        let r = result(tree(&[]));
        let users = r.tree.children(r.tree.root)[0];
        let (image, back) = snapshot(drives, 'X', r, users, 5, [1500, 900]);
        assert_eq!((image.size, back.tree.name(users)), ([1500, 900], "Users"));
        // マップの中央にはファイルの灰色、左のツリーには選択行の色があるはず
        let count = |c: Color32| image.pixels.iter().filter(|p| **p == c).count();
        assert!(count(FILE) > 100_000, "ファイルの面積 {}", count(FILE));
        assert!(count(SELECTED) > 5_000);
        assert!(image.pixels.iter().any(|p| *p == INK), "文字が描かれている");
    }

    /// README用の画像を、架空のデータから作り直す:
    /// `cargo test --release --locked -- --ignored readme_screenshot`
    #[test]
    #[ignore = "docs/screenshot.png を書き換える"]
    fn readme_screenshot() {
        const MB: u64 = 1 << 20;
        let files: &[(&str, u64)] = &[
            (r"Users\taro\Videos\2026-08 旅行.mp4", 41_300),
            (r"Users\taro\Videos\運動会.mp4", 27_800),
            (r"Users\taro\Videos\猫.mp4", 9_400),
            (r"Users\taro\Videos\編集中\素材A.mov", 22_600),
            (r"Users\taro\Videos\編集中\素材B.mov", 13_900),
            (r"Users\taro\Pictures\2024", 14_200),
            (r"Users\taro\Pictures\2025", 19_700),
            (r"Users\taro\Pictures\2026", 24_100),
            (r"Users\taro\Downloads\linux.iso", 5_900),
            (r"Users\taro\Downloads\backup.zip", 17_300),
            (r"Users\taro\Downloads\setup.exe", 2_100),
            (r"Users\taro\dev\my-app\node_modules\.pnpm", 6_800),
            (r"Users\taro\dev\my-app\src", 310),
            (r"Users\taro\dev\game\target\debug", 12_900),
            (r"Users\taro\dev\game\assets", 3_300),
            (r"Users\taro\AppData\Local\Temp", 7_700),
            (r"Users\taro\AppData\Local\Packages", 11_200),
            (r"Users\taro\AppData\Roaming\Editor", 4_100),
            (r"Program Files\Steam\steamapps\common\Space Farm", 58_400),
            (r"Program Files\Steam\steamapps\common\Kart Party", 33_700),
            (r"Program Files\Steam\steamapps\common\Puzzle", 6_200),
            (r"Program Files\Photo Studio", 8_900),
            (r"Program Files\Office", 5_300),
            (r"Windows\WinSxS", 12_400),
            (r"Windows\System32", 9_800),
            (r"Windows\Installer", 4_600),
            (r"Windows\SoftwareDistribution", 3_100),
            ("hiberfil.sys", 13_000),
            ("pagefile.sys", 19_500),
        ];
        let mut ids = std::collections::HashMap::from([(String::new(), 0u32)]);
        let mut b = Batch::default();
        let mut push = |id, parent, size, flags, name: &str| {
            let (name_off, name_len) = b.push_name(name.encode_utf16());
            // 日付は1日ずつずらす
            let modified = 1_798_000_000 - id * 86_400 * 3;
            b.raws.push(Raw { id, parent, size, modified, name_off, name_len, flags });
        };
        push(0, 0, 0, F_DIR, "");
        for (path, size) in files {
            let (mut key, mut parent) = (String::new(), 0);
            let parts: Vec<&str> = path.split('\\').collect();
            for (i, name) in parts.iter().enumerate() {
                key = format!("{key}\\{name}");
                let next = ids.len() as u32;
                let id = *ids.entry(key.clone()).or_insert(next);
                if id == next {
                    // 拡張子のない末端はフォルダとし、中に大小のファイルがあることにする
                    let file = i + 1 == parts.len() && name.rfind('.').is_some_and(|p| p > 0);
                    push(id, parent, if file { size * MB } else { 0 }, if file { 0 } else { F_DIR }, name);
                    if i + 1 == parts.len() && !file {
                        let mut left = size * MB;
                        for k in 0..12 {
                            let part = if k == 11 { left } else { left * 3 / 10 };
                            left -= part;
                            let name = format!("data{k:02}.bin");
                            let next = ids.len() as u32;
                            ids.insert(format!("{key}\\{name}"), next);
                            push(next, id, part, 0, &name);
                        }
                    }
                }
                parent = id;
            }
        }
        let tree = Tree::build(vec![b], 0, ids.len(), "C:");
        let used = tree.node(tree.root).size;
        let drive = |letter, label: &str, ssd, total, used| Drive {
            letter,
            label: label.into(),
            fs: "NTFS".into(),
            ssd: Some(ssd),
            total: total * GB,
            free: total * GB - used,
        };
        let drives = vec![
            drive('C', "Windows", true, 476, used),
            drive('D', "Games", true, 931, 868 * GB),
            drive('E', "Backup", false, 3726, 1490 * GB),
        ];
        let mut r = result(tree);
        r.finished = 1_798_300_000;
        r.elapsed = Duration::from_millis(1840);
        let root = r.tree.root;
        let (image, _) = snapshot(drives, 'C', r, root, 5, [1600, 900]);
        std::fs::create_dir_all("docs").unwrap();
        std::fs::write("docs/screenshot.png", encode_png(&image).unwrap()).unwrap();
    }

    fn sample_folders(name: &str) -> Temp {
        let t = Temp::new(name);
        const T: u64 = 1_790_000_000;
        for side in ["左", "右"] {
            for k in 1..=12 {
                t.put_at(&format!("{side}/旅行/2025/IMG_{k}.jpg"), vec![k as u8; 3000 + k * 10], T + k as u64 * 60);
            }
        }
        t.put_at("左/旅行/2026/夏/a.jpg", vec![1; 5000], T);
        t.put_at("左/旅行/2026/夏/b.jpg", vec![2; 6000], T);
        t.put_at("右/メモ.txt", "あたらしいメモ", T);
        t.put_at("左/予定.txt", "9時", T);
        t.put_at("右/予定.txt", "10時", T + 90_000);
        t.put_at("左/資料.pdf", vec![9; 4000], T + 7);
        t.put_at("右/仕事/資料.pdf", vec![9; 4000], T + 7);
        t
    }

    #[test]
    fn compares_two_folders() {
        let t = sample_folders("ui-diff");
        let mut b = Bench::new();
        let tab = b.find("フォルダ比較", |_| true);
        b.click(tab, PointerButton::Primary, 1);
        assert!(b.shows("2つのフォルダを選ぶと"));
        // 引用符つきで貼り付けて、片方ずつ入れる。そろったら自動で始まる
        let ctx = b.ctx.clone();
        b.app.fill(Slot::Left, &format!("\"{}\"", t.path("左")), &ctx);
        assert!(!b.app.diff.busy());
        b.app.fill(Slot::Right, &t.path("右"), &ctx);
        b.settle();
        for s in ["左だけ 2（", "右だけ 1（", "中身が違う 1", "移動・改名 1", "同じ 12", r"仕事\資料.pdf にあります", "移動先", "新しい"] {
            assert!(b.shows(s), "{s}: {:?}", b.texts);
        }
        assert!(b.shows("2026") && !b.shows("a.jpg"), "片側だけのフォルダは閉じておく");
        assert!(!b.shows("IMG_1.jpg"), "同じものは出さない");

        // 開く、種類で絞る、同じものも出す
        let row = b.find("2026", |r| r.left() < 600.0);
        b.click(row, PointerButton::Primary, 1);
        b.key(Key::ArrowRight);
        b.key(Key::ArrowDown);
        b.key(Key::ArrowRight);
        assert!(b.shows("a.jpg"));
        let at = b.texts.iter().find(|x| x.0.starts_with("左だけ 2")).unwrap().1.center();
        b.click(at, PointerButton::Primary, 1);
        assert!(!b.texts.iter().any(|t| t.0 == "2026") && b.shows("予定.txt"));
        let at = b.find("同じ 12", |_| true);
        b.click(at, PointerButton::Primary, 1);
        let row = b.find("2025", |r| r.left() < 600.0);
        b.click(row, PointerButton::Primary, 2);
        let y = |b: &Bench, s: &str| b.find(s, |r| r.left() < 600.0).y;
        assert!(y(&b, "IMG_2.jpg") < y(&b, "IMG_10.jpg"), "数の順に並ぶ");

        // 右クリックから、移動した先へ飛ぶ
        let row = b.find("資料.pdf", |r| r.left() < 600.0);
        b.click(row, PointerButton::Secondary, 1);
        b.frame(vec![]);
        let item = b.find("移動の相手を見る", |_| true);
        b.click(item, PointerButton::Primary, 1);
        assert_eq!(b.app.diff.status().0, r"仕事\資料.pdf");
        assert!(b.app.diff.text().unwrap().contains("■ 中身が違う  1件\n  予定.txt"));
    }

    #[test]
    fn says_when_folders_are_identical() {
        let t = Temp::new("ui-same");
        for side in ["a", "b"] {
            t.put_at(&format!("{side}/x.txt"), if side == "a" { "1234" } else { "5678" }, 1_790_000_000);
        }
        let mut b = Bench::new();
        let ctx = b.ctx.clone();
        b.app.open_diff(t.path("a"), t.path("b"), &ctx);
        b.settle();
        assert!(b.shows("左と右は同じです"), "{:?}", b.texts);
        // 中身まで確かめると、違いが分かる
        let at = b.find("中身も全部確かめる", |r| r.top() > 200.0);
        b.click(at, PointerButton::Primary, 1);
        b.settle();
        assert!(b.shows("中身が違う 1") && b.shows("x.txt"), "{:?}", b.texts);

        b.app.open_diff(t.path("a"), t.path("a"), &ctx);
        b.settle();
        assert!(b.shows("左と右が同じフォルダです"));
        b.app.open_diff(t.path("a"), t.path("none"), &ctx);
        b.settle();
        assert!(b.shows("見つかりません"));
    }

    #[test]
    fn finds_duplicates_on_screen() {
        let t = Temp::new("ui-dupes");
        for k in 0..12 {
            t.put(&format!("many/{k}.txt"), "たくさんある");
        }
        for top in ["写真", "写真 - コピー"] {
            t.put(&format!("{top}/a.jpg"), vec![1; 90_000]);
            t.put(&format!("{top}/b.jpg"), vec![2; 80_000]);
        }
        let mut b = Bench::new();
        let ctx = b.ctx.clone();
        b.app.open_dupes(t.path(""), &ctx);
        b.settle();
        for s in ["フォルダごと同じ・2ファイル", "よけいに", "余分 166 KB", "12個", "他 7個を表示…"] {
            assert!(b.shows(s), "{s}: {:?}", b.texts);
        }
        let more = b.find("他 7個を表示…", |_| true);
        b.click(more, PointerButton::Primary, 1);
        assert!(!b.shows("他 7個") && b.shows("11.txt"));
        b.key(Key::ArrowDown);
        assert!(b.app.dupes.status().0.ends_with("写真"), "見出しは飛ばす");
        let row = b.find("写真 - コピー", |_| true);
        b.click(row, PointerButton::Secondary, 1);
        b.frame(vec![]);
        let item = b.find("パスをコピー", |_| true);
        b.click(item, PointerButton::Primary, 1);
        assert_eq!(b.copied, Some(t.path("写真 - コピー")));

        b.app.open_dupes(t.path("写真"), &ctx);
        b.settle();
        assert!(b.shows("重複はありません"));
    }

    #[test]
    fn dropped_and_chosen_folders_go_to_the_right_place() {
        let t = sample_folders("ui-drop");
        let mut b = Bench::new();
        let (tx, rx) = channel();
        b.app.drops = Some(rx);
        let drop = |b: &mut Bench, x: i32, paths: &[&str]| {
            tx.send(win::Dropped { paths: paths.iter().map(|p| t.path(p).into()).collect(), at: [x, 400] }).unwrap();
            b.frame(vec![]);
        };
        drop(&mut b, 10, &["左", "右"]);
        assert!(b.app.mode == Mode::Diff && b.app.diff.busy(), "2つ同時なら、そのまま比較");
        b.settle();
        // 1つなら落とした側だけ入れ替わる。ファイルなら、それが入っているフォルダ
        drop(&mut b, 1300, &["右/仕事/資料.pdf"]);
        assert_eq!((b.app.diff.left.clone(), b.app.diff.right.clone()), (t.path("左"), t.path(r"右\仕事")));
        b.settle();
        b.app.mode = Mode::Dupes;
        drop(&mut b, 10, &["左"]);
        assert_eq!(b.app.dupes.path, t.path("左"));
        b.settle();

        // 容量の画面の右クリックからは、1つ目が左、2つ目で比較が始まる
        b.app.mode = Mode::Space;
        b.app.diff.set("", "");
        b.frame(vec![]);
        let node = b.app.tabs[0].result.as_ref().unwrap().tree.find_typed(&["Users".into()]).unwrap();
        let ctx = b.ctx.clone();
        b.app.apply(Action::Compare(node), &ctx);
        assert!(b.app.mode == Mode::Space && b.app.diff.left == r"X:\Users");
        b.app.apply(Action::Compare(node), &ctx);
        assert!(b.app.mode == Mode::Diff && b.app.diff.right == r"X:\Users");
        b.settle();
        b.app.mode = Mode::Space;
        b.app.apply(Action::FindDupes(node), &ctx);
        assert!(b.app.mode == Mode::Dupes && b.app.dupes.path == r"X:\Users");
        b.settle();
        assert!(b.shows("見つかりません"));
    }

    #[test]
    fn cancelling_keeps_what_was_found() {
        let t = Temp::new("ui-cancel");
        t.put("a", "same");
        t.put("b", "same");
        let mut b = Bench::new();
        let ctx = b.ctx.clone();
        b.app.open_dupes(t.path(""), &ctx);
        b.key(Key::Escape);
        assert!(!b.app.dupes.busy());
        std::thread::sleep(Duration::from_millis(100));
        b.frame(vec![]);
        assert!(!b.app.dupes.busy(), "行き違いの結果で動き出さない");
    }

    /// 一時フォルダの中を消せる場所とみなし、本物のごみ箱は使わない。
    fn play_safe(b: &mut Bench, t: &Temp) {
        use crate::remove::tests::{FakeBin, rules};
        let (r, d) = (t.0.clone(), t.0.clone());
        b.app.dupes.gear.rules = Arc::new(move || Some(rules(&r)));
        b.app.dupes.gear.bin = Arc::new(move || Box::new(FakeBin::new(&d)));
    }

    impl Bench {
        /// `name` を含む行の、消す印の位置。
        fn check(&self, name: &str) -> Pos2 {
            pos2(6.0 + 34.0, self.find(name, |r| (45.0..700.0).contains(&r.left())).y)
        }
        fn press(&mut self, s: &str) {
            let at = self.find(s, |_| true);
            self.click(at, PointerButton::Primary, 1);
        }
    }

    #[test]
    fn clears_duplicates_after_asking() {
        let t = Temp::new("ui-sweep");
        t.put("ビデオ/沖縄.mp4", vec![1; 500_000]);
        std::thread::sleep(Duration::from_millis(1100));
        t.put("ダウンロード/沖縄.mp4", vec![1; 500_000]);
        t.put("デスクトップ/沖縄 (1).mp4", vec![1; 500_000]);
        for top in ["写真", "写真 - コピー"] {
            t.put(&format!("{top}/a.jpg"), vec![1; 90_000]);
            t.put(&format!("{top}/b.jpg"), vec![2; 80_000]);
        }
        let there = |p: &str| t.0.join(p).exists();
        let mut b = Bench::new();
        play_safe(&mut b, &t);
        let ctx = b.ctx.clone();
        b.app.open_dupes(t.path(""), &ctx);
        b.settle();
        assert!(!b.shows("ごみ箱へ…") && !b.shows("残す"), "何もしていないうちは、印は1つもない");

        // いちばん古いものを残して印がつく。まだ何も消えない
        b.press("1つ残して選ぶ");
        assert!(b.shows("2ファイル・977 KB") && b.shows("まだ消えていません"), "{:?}", b.texts);
        b.press("ごみ箱へ…");
        assert!(b.shows("2ファイル（977 KB）をごみ箱へ移します"), "{:?}", b.texts);
        // 出てすぐのクリックは効かない
        b.press("ごみ箱へ移す");
        assert!(!b.app.dupes.busy() && b.app.dupes.asking());
        // 確認中は、ほかの操作を受けつけない
        b.key(Key::F5);
        b.app.open_dupes(t.path("写真"), &ctx);
        b.app.fill(Slot::Left, &t.path("写真"), &ctx);
        assert!(b.app.mode == Mode::Dupes && b.app.dupes.path == t.path("").trim_end_matches('\\') && !b.app.dupes.busy());
        b.key(Key::Enter);
        b.key(Key::Space);
        assert!(b.app.dupes.asking() && !b.app.dupes.busy(), "キーを押しただけでは始まらない");
        b.press("やめる");
        assert!(!b.app.dupes.asking() && there("ダウンロード/沖縄.mp4"));
        b.press("ごみ箱へ…");
        b.key(Key::Escape);
        assert!(!b.app.dupes.asking());

        b.press("ごみ箱へ…");
        std::thread::sleep(Duration::from_millis(650));
        b.press("ごみ箱へ移す");
        b.settle();
        assert!(b.shows("2ファイル（977 KB）をごみ箱へ移しました"), "{:?}", b.texts);
        assert!(there("ビデオ/沖縄.mp4") && !there("ダウンロード/沖縄.mp4") && !there("デスクトップ/沖縄 (1).mp4"));
        b.press("閉じる");
        assert!(!b.shows("沖縄.mp4") && b.shows("余分 166 KB") && !b.shows("ごみ箱へ…"), "{:?}", b.texts);

        // フォルダごと。名前の短いほうが残る
        b.press("1つ残して選ぶ");
        b.press("ごみ箱へ…");
        std::thread::sleep(Duration::from_millis(650));
        b.press("ごみ箱へ移す");
        b.settle();
        b.press("閉じる");
        assert!(there("写真/a.jpg") && !there("写真 - コピー"));
        assert!(b.shows("重複はありません"), "{:?}", b.texts);
    }

    #[test]
    fn one_copy_can_never_be_marked() {
        let t = Temp::new("ui-marks");
        for p in ["1/a.txt", "2/bb.txt", "3/ccc.txt", ".git/0123456789", "アプリ/data.dll"] {
            t.put(p, "same");
        }
        let mut b = Bench::new();
        play_safe(&mut b, &t);
        let ctx = b.ctx.clone();
        b.app.open_dupes(t.path(""), &ctx);
        b.settle();
        // いちばん上に .git があるので、全体がプロジェクトの中。まとめて印はつけない
        assert!(b.shows("プロジェクトの中"));
        b.press("1つ残して選ぶ");
        assert!(b.shows("1つずつ選んでください") && !b.shows("ごみ箱へ…"), "{:?}", b.texts);
        for (name, said) in [("0123456789", "ツールが管理"), ("data.dll", "プログラムの部品")] {
            b.click(b.check(name), PointerButton::Primary, 1);
            assert!(!b.shows("ごみ箱へ…") && b.app.notice.as_ref().unwrap().text.contains(said), "{:?}", b.texts);
        }
        b.click(b.check("a.txt"), PointerButton::Primary, 1);
        b.key(Key::ArrowDown);
        b.key(Key::Space);
        assert!(b.shows("2ファイル・8 B"), "{:?}", b.texts);
        // 残り1つには、印をつけられない。消せない場所のものは、残す1つとして数えない
        b.click(b.check("ccc.txt"), PointerButton::Primary, 1);
        assert!(b.shows("2ファイル・8 B") && b.shows("1つは必ず残します"), "{:?}", b.texts);
        b.press("ごみ箱へ…");
        assert!(b.shows("場所のものが 2件"));
        b.press("やめる");
        b.press("印を全部外す");
        assert!(!b.shows("ごみ箱へ…"));
    }

    #[test]
    fn picking_leaves_programs_to_people() {
        let t = Temp::new("ui-apps");
        for app in ["道具/甲", "道具/乙"] {
            t.put(&format!("{app}/ffmpeg.exe"), vec![1; 9000]);
        }
        for app in ["アプリ/丙", "アプリ/丁"] {
            t.put(&format!("{app}/本体.dll"), app);
            t.put(&format!("{app}/resources.dat"), vec![2; 5000]);
        }
        let mut b = Bench::new();
        play_safe(&mut b, &t);
        let ctx = b.ctx.clone();
        b.app.open_dupes(t.path(""), &ctx);
        b.settle();
        assert!(b.shows("消せません: アプリの一部") && b.shows("プログラムのある場所"), "{:?}", b.texts);
        b.press("1つ残して選ぶ");
        assert!(b.shows("1つずつ選んでください") && !b.shows("ごみ箱へ…"), "{:?}", b.texts);
        // DLLのそばのものは、1つずつでも選べない
        b.click(b.check("resources.dat"), PointerButton::Primary, 1);
        assert!(!b.shows("ごみ箱へ…"));
        b.click(b.check("ffmpeg.exe"), PointerButton::Primary, 1);
        assert!(b.shows("ごみ箱へ…"), "{:?}", b.texts);
    }

    #[test]
    fn gathers_only_what_is_safe_to_clear() {
        let t = Temp::new("ui-gather");
        for (n, size) in [("大", 3_000_000), ("中", 2_000_000), ("小", 20_000)] {
            for k in 0..3 {
                t.put(&format!("写真{k}/{n}.jpg"), vec![size as u8 ^ 7; size]);
            }
        }
        for n in ["x", "y"] {
            t.put(&format!("単独/{n}.mp4"), vec![9; 1_200_000]);
            t.put(&format!("小物/{n}.txt"), vec![8; 900_000]);
            t.put(&format!("控え{n}/backup/z.zip"), vec![6; 1_900_000]);
        }
        // 食い違うまとまり、アプリの中、プロジェクトの中
        for top in ["甲", "乙", "丙/中"] {
            t.put(&format!("{top}/sub/a.bin"), vec![1; 1_500_000]);
            t.put(&format!("{top}/sub/b.bin"), vec![2; 1_600_000]);
            if top != "丙/中" {
                t.put(&format!("{top}/c.bin"), vec![3; 1_700_000]);
            }
        }
        for app in ["アプリ/丙", "アプリ/丁"] {
            t.put(&format!("{app}/本体.dll"), app);
            t.put(&format!("{app}/部品.dat"), vec![4; 1_300_000]);
            t.put(&format!("開発/{app}/.git/x"), app);
            t.put(&format!("開発/{app}/図.png"), vec![5; 1_400_000]);
        }
        let open = |room: u64| {
            let mut b = Bench::new();
            play_safe(&mut b, &t);
            let d = t.0.clone();
            b.app.dupes.gear.bin = Arc::new(move || {
                let mut bin = crate::remove::tests::FakeBin::new(&d);
                bin.room = room;
                Box::new(bin)
            });
            let ctx = b.ctx.clone();
            b.app.open_dupes(t.path(""), &ctx);
            b.settle();
            b.press("まとめて選ぶ");
            b.settle();
            assert!(!b.app.dupes.asking());
            b
        };
        // ごみ箱に入る分だけ。大きいものが入らなくても、小さいものは選ぶ
        let b = open(2_500_000);
        assert!(b.shows("ごみ箱に入りきらない ") && b.shows("印を全部外す"), "{:?}", b.texts);

        let mut b = open(u64::MAX);
        assert!(b.shows("印をつけました。まだ消えていません") && b.shows("消せないか、必要かもしれない ") && b.shows("1MB未満 3組"), "{:?}", b.texts);
        assert!(!b.shows("まとめて選ぶ"));
        // 選んだものどうしが食い違わないので、そのまま確認へ進める
        b.press("ごみ箱へ…");
        assert!(b.app.dupes.asking(), "{:?}", b.texts);
        std::thread::sleep(Duration::from_millis(650));
        b.press("ごみ箱へ移す");
        b.settle();
        assert!(!b.shows("安全のため残したもの") && !b.shows("想定外"), "{:?}", b.texts);
        let left = |p: &[&str]| p.iter().filter(|p| t.0.join(p).exists()).count();
        for n in ["大", "中", "小"] {
            assert_eq!(left(&[&format!("写真0/{n}.jpg"), &format!("写真1/{n}.jpg"), &format!("写真2/{n}.jpg")]), 1, "{n}は1つだけ残る");
        }
        // 食い違うまとまりは、一度に全部は片づかないことがある。残す側に倒れていればよい
        assert_eq!(left(&["甲/sub/a.bin", "乙/sub/a.bin", "丙/中/sub/a.bin"]), 1);
        assert_eq!(left(&["甲/c.bin", "乙/c.bin"]), 2);
        assert_eq!(left(&["単独/x.mp4", "単独/y.mp4"]), 1);
        assert_eq!(left(&["小物/x.txt", "小物/y.txt", "控えx/backup/z.zip", "控えy/backup/z.zip"]), 4);
        assert_eq!(left(&["アプリ/丙/部品.dat", "アプリ/丁/部品.dat", "開発/アプリ/丙/図.png", "開発/アプリ/丁/図.png"]), 4, "触ってはいけないもの");
    }

    #[test]
    fn contradicting_marks_are_refused() {
        let t = Temp::new("ui-conflict");
        for top in ["甲", "乙", "丙/中"] {
            t.put(&format!("{top}/sub/a.bin"), vec![1; 5000]);
            t.put(&format!("{top}/sub/b.bin"), vec![2; 6000]);
            if top != "丙/中" {
                t.put(&format!("{top}/c.bin"), vec![3; 7000]);
            }
        }
        let mut b = Bench::new();
        play_safe(&mut b, &t);
        let ctx = b.ctx.clone();
        b.app.open_dupes(t.path(""), &ctx);
        b.settle();
        // 「甲と乙」と「甲\sub、乙\sub、丙\中\sub」の2つのまとまりになる
        let rows = |b: &Bench, s: &str| b.texts.iter().filter(|x| x.0 == s && x.1.left() < 700.0).map(|x| x.1.center().y).collect::<Vec<_>>();
        let otsu = rows(&b, "乙");
        assert!(!otsu.is_empty() && rows(&b, "sub").len() >= 3, "{:?}", b.texts);
        // 乙を消す。もう一方では、乙の中のものを残して、甲と丙の中のものを消す
        b.click(pos2(40.0, *otsu.last().unwrap()), PointerButton::Primary, 1);
        let folder_of = |b: &Bench, s: &str| b.find(s, |r| r.left() < 700.0).y;
        for f in ["甲\\", "丙\\中\\"] {
            let y = folder_of(&b, f);
            b.click(pos2(40.0, y), PointerButton::Primary, 1);
        }
        b.press("ごみ箱へ…");
        assert!(!b.app.dupes.asking() && b.shows("印を見直してください"), "{:?}", b.texts);
    }

    /// README用の画像を、架空のデータから作り直す:
    /// `cargo test --release --locked -- --ignored readme_screenshot`
    #[test]
    #[ignore = "docs/diff.png と docs/dupes.png を書き換える"]
    fn readme_screenshot_of_tools() {
        use crate::folder::tests::made_up;
        const MB: u64 = 1 << 20;
        const DAY: u32 = 86_400;
        const T: u32 = 1_790_000_000;
        // 名前の中の # を番号に変えて、n個ずつ並べる
        let many = |v: &[(&str, u64, u64, u32)]| -> Vec<(String, u64, u32)> {
            let one = |&(name, n, mb, at): &(&str, u64, u64, u32)| {
                (0..n).map(move |k| (name.replace('#', &format!("{:04}", k + 1)), mb * MB + k * 7919, at + k as u32 * 60)).collect::<Vec<_>>()
            };
            v.iter().flat_map(one).collect()
        };
        let shared = [
            (r"2024\紅葉\IMG_#.jpg", 210, 5, T - 700 * DAY),
            (r"2025\花見\IMG_#.jpg", 164, 6, T - 540 * DAY),
            (r"2025\海\IMG_#.jpg", 98, 6, T - 400 * DAY),
        ];
        let mut left = many(&shared);
        let mut right = left.clone();
        left.extend(many(&[
            (r"2025\運動会\ダイジェスト.mp4", 1, 912, T - 30 * DAY),
            (r"2025\運動会\入場.mp4", 1, 388, T - 340 * DAY),
            (r"2026\夏の旅行\IMG_#.jpg", 143, 7, T - 40 * DAY),
            (r"2026\誕生日\ケーキ.jpg", 1, 6, T - 90 * DAY),
            (r"2026\誕生日\集合写真.jpg", 1, 8, T - 90 * DAY),
            (r"猫\IMG_#.jpg", 77, 4, T - 200 * DAY),
            ("アルバムの表紙.psd", 1, 96, T - 3 * DAY),
            ("撮影メモ.txt", 1, 0, T - 60 * DAY),
        ]));
        right.extend(many(&[
            (r"2025\運動会\ダイジェスト.mp4", 1, 874, T - 330 * DAY),
            (r"2025\運動会\入場.mp4", 1, 388, T - 340 * DAY),
            (r"2025\ぼけた写真\IMG_#.jpg", 12, 5, T - 410 * DAY),
            (r"2026\誕生日\ケーキ.jpg", 1, 6, T - 90 * DAY),
            (r"2026\誕生日\集合写真.jpg", 1, 8, T - 90 * DAY),
            (r"ペット\猫\IMG_#.jpg", 77, 4, T - 200 * DAY),
            ("アルバムの表紙.psd", 1, 91, T - 45 * DAY),
        ]));
        left.last_mut().unwrap().1 = 1840;
        let (diff, checks) = crate::diff::Diff::new(made_up(r"D:\写真", &left).into(), made_up(r"F:\バックアップ\写真", &right).into());
        assert!(checks.is_empty());

        let copies = made_up(r"D:\", &many(&[
            (r"ビデオ\旅行\沖縄.mp4", 1, 4310, T - 500 * DAY),
            (r"ダウンロード\沖縄.mp4", 1, 4310, T - 80 * DAY),
            (r"デスクトップ\沖縄 (1).mp4", 1, 4310, T - 20 * DAY),
            (r"写真\2025\IMG_#.jpg", 320, 6, T - 400 * DAY),
            (r"デスクトップ\2025 - コピー\IMG_#.jpg", 320, 6, T - 400 * DAY),
            (r"ダウンロード\linux.iso", 1, 5900, T - 100 * DAY),
            (r"ダウンロード\setup.exe", 1, 214, T - 70 * DAY),
            (r"ダウンロード\setup (1).exe", 1, 214, T - 69 * DAY),
            (r"ダウンロード\setup (2).exe", 1, 214, T - 12 * DAY),
            (r"書類\見積書.pdf", 1, 3, T - 30 * DAY),
            (r"書類\送付済み\見積書_最終.pdf", 1, 3, T - 29 * DAY),
        ]));
        let report = crate::dupes::tests::by_size(&copies);
        let t = &copies.tree;
        let node = |p: &str| t.find_typed(&p.split('\\').map(Into::into).collect::<Vec<_>>()).unwrap();
        let marks = [r"ダウンロード\沖縄.mp4", r"デスクトップ\沖縄 (1).mp4", r"デスクトップ\2025 - コピー"].map(node);

        let mut app = App::with_drives(vec![], true);
        let shoot = |app: &mut App, to: &std::path::Path, size: [u32; 2]| {
            let ctx = egui::Context::default();
            setup_style(&ctx);
            let image = render::render(&ctx, size, 1.25, |ctx| app.draw(ctx));
            std::fs::write(to, encode_png(&image).unwrap()).unwrap();
        };
        let docs = std::path::Path::new("docs");
        app.diff.pretend(diff, 0.4);
        app.dupes.gear.rules = Arc::new(|| Some(crate::remove::tests::rules_on_paper()));
        app.dupes.gear.now = |_| None;
        app.dupes.gear.place = |_, _| None;
        let t = Temp::new("shots");
        let dir = t.0.clone();
        app.dupes.gear.bin = Arc::new(move || Box::new(crate::remove::tests::FakeBin::new(&dir)));
        app.dupes.pretend(copies, report, 2.1);
        app.dupes.pretend_marks(&marks);
        // 目で確かめるときは、ボタンのある画面や狭い画面も作る
        if let Some(to) = std::env::var_os("PICTURES").map(std::path::PathBuf::from) {
            for (mode, name) in [(Mode::Diff, "diff"), (Mode::Dupes, "dupes")] {
                app.mode = mode;
                shoot(&mut app, &to.join(format!("{name}-full.png")), [1600, 900]);
                shoot(&mut app, &to.join(format!("{name}-small.png")), [1125, 650]);
            }
            for k in 0..3 {
                app.dupes.pretend_dialog(k);
                shoot(&mut app, &to.join(format!("sweep-{k}.png")), [1600, 900]);
            }
            app.dupes.dismiss();
            app.dupes.pretend_marks(&[]);
            shoot(&mut app, &to.join("dupes-none.png"), [1600, 900]);
            app.dupes.pretend_marks(&marks);
        }
        for (mode, name) in [(Mode::Diff, "diff.png"), (Mode::Dupes, "dupes.png")] {
            app.mode = mode;
            shoot(&mut app, &docs.join(name), [1600, 660]);
        }
    }

    #[test]
    fn never_opens_a_file_as_a_folder() {
        let exe = win::windows_dir().join("explorer.exe").display().to_string();
        assert!(open_explorer(&exe, true).is_err());
        assert!(open_explorer(r"Q:\nothing", true).is_err());
    }

    #[test]
    fn png_round_trip() {
        let px = |i: u8| Color32::from_rgb(i, 100 + i, 200 + i);
        let image = egui::ColorImage::new([3, 2], (0..6).map(px).collect());
        let data = encode_png(&image).unwrap();
        let mut r = png::Decoder::new(std::io::Cursor::new(data)).read_info().unwrap();
        let mut buf = vec![0; r.output_buffer_size().unwrap()];
        let info = r.next_frame(&mut buf).unwrap();
        assert_eq!((info.width, info.height, info.color_type), (3, 2, png::ColorType::Rgb));
        assert_eq!(&buf[15..18], &[5, 105, 205]);
    }

    #[test]
    fn rescan_keeps_position_and_hdd_waits_for_click() {
        let mut b = Bench::new();
        let pos = b.in_tree("me");
        b.click(pos, PointerButton::Primary, 2);
        let new = tree(&[(50, 0, 90 * GB, 0, "new.bin")]);
        b.app.tx.send(Message::Scanned(0, Arc::default(), Ok(result(new)))).unwrap();
        b.frame(vec![]);
        b.frame(vec![]);
        assert_eq!(b.paths(), (r"X:\Users\me".into(), r"X:\Users\me".into()));
        b.in_tree("new.bin");

        let card = b.find("Y: test", |_| true);
        b.click(card, PointerButton::Primary, 1);
        assert_eq!(b.app.current, 1);
        b.find("このドライブを調べる", |_| true);
        assert!(b.app.tabs[1].scanning.is_none());
    }
}
