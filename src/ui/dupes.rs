//! 重複さがしの画面。片づける効果の大きいものから順に並べる。

use std::sync::Mutex;

use super::sweep::{Answer, Dialog, Gather, Gear, Marks, amount};
use super::*;
use crate::dupes::{Copy, Group, Report, Totals, cloud_files, search, text as report_text};
use crate::folder::Folder;
use crate::remove::{self, Outcome, Pair};

/// 1つのまとまりで、最初に並べる数。
const FIRST: usize = 5;

pub enum Event {
    Listed(Result<Arc<Folder>, String>),
    Found(Vec<Group>),
    Done(Report),
    /// 片づけが終わった。
    Swept(Outcome),
}

#[derive(Default)]
pub struct Panel {
    pub path: String,
    job: Option<Job>,
    error: Option<String>,
    shown: Option<Shown>,
    dialog: Option<Dialog>,
    /// 画面下に出してほしい一言。よい知らせなら true。
    tell: Option<(bool, String)>,
    pub gear: Gear,
}

struct Shown {
    marks: Marks,
    folder: Arc<Folder>,
    report: Report,
    cloud: usize,
    /// 最後まで調べ終わったか。
    complete: bool,
    since: Instant,
    seconds: f32,
    finished: u32,
    rows: Vec<Row>,
    stale: bool,
    /// 「他 n個」を開いたまとまり。先頭のものの番号で覚える。
    whole: HashSet<u32>,
    selected: Option<u32>,
    reveal: bool,
}

#[derive(Clone, Copy)]
enum Row {
    Head(usize),
    Copy(usize, usize),
    More(usize),
}

enum Did {
    Select(u32),
    /// 消す印をつけ外しする。
    Mark(usize, usize),
    /// 1つ残して印をつける。もうついていれば外す。
    Pick(usize),
    More(u32),
    Ask(PanelCommand),
}

impl Panel {
    pub fn busy(&self) -> bool {
        self.job.is_some() || self.sweeping()
    }

    /// 片づけている最中か。
    pub fn sweeping(&self) -> bool {
        matches!(self.dialog, Some(Dialog::Working(_)))
    }

    /// 確認や結果の画面を出しているか。その間は、ほかの操作を受けつけない。
    pub fn asking(&self) -> bool {
        self.dialog.is_some()
    }

    /// 閉じる。片づけている最中なら、いま移しているもので止める。
    pub fn dismiss(&mut self) {
        if let Some(Dialog::Working((p, _))) = &self.dialog {
            p.cancel();
            return;
        }
        if let (Some(Dialog::Gather(_)), Some(s)) = (self.dialog.take(), &mut self.shown) {
            s.marks.set.clear();
        }
    }

    /// 片づけを始められるなら、ごみ箱の空きを返す。
    fn room(&self, folder: &Folder) -> Result<u64, String> {
        let root = folder.real_path(folder.tree.root);
        (self.gear.bin)().room(root.trim_start_matches(r"\\?\")).map_err(|why| format!("消せません: {why}"))
    }

    /// 全部のまとまりから、まとめて選び始める。
    fn gather(&mut self) -> Result<(), String> {
        let Some(s) = self.shown.as_ref().filter(|s| self.job.is_none() && self.dialog.is_none() && s.marks.set.is_empty()) else { return Ok(()) };
        self.dialog = Some(Dialog::Gather(Gather::new(self.room(&s.folder)?)));
        Ok(())
    }

    /// 印をつけたものを片づけてよいか、最後の確認を出す。
    fn ask(&mut self) -> Result<(), String> {
        let Some(s) = self.shown.as_ref().filter(|_| self.job.is_none() && self.dialog.is_none()) else { return Ok(()) };
        let pairs = s.marks.pairs(&s.folder, &s.report.groups)?;
        if !pairs.is_empty() {
            // ごみ箱に入らないと分かっているなら、確認の前に伝える
            let t = &s.folder.tree;
            let (files, size) = amount(t, pairs.iter().map(|p| p.remove));
            let (need, room) = (remove::need(files, size), self.room(&s.folder)?);
            if room < need {
                return Err(format!("ごみ箱に入りきりません（必要 {}、空き {}）。印を減らすか、ごみ箱を空にしてください", bytes(need), bytes(room)));
            }
            self.dialog = Some(Dialog::Ask { pairs, since: Instant::now() });
        }
        Ok(())
    }

    pub fn sweep(&mut self, pairs: Vec<Pair>, tx: &Sender<Message>, ctx: &egui::Context) {
        let Some(s) = &self.shown else { return };
        let progress = Arc::new(Progress::default());
        self.dialog = Some(Dialog::Working((progress.clone(), Instant::now())));
        let (folder, gear, tx, ctx) = (s.folder.clone(), self.gear.clone(), tx.clone(), ctx.clone());
        std::thread::spawn(move || {
            let failed = |why: String| Outcome { alarm: Some(why), ..Default::default() };
            let work = || match (gear.rules)() {
                Some(rules) => remove::run(&folder, &pairs, &rules, &*(gear.bin)(), &progress),
                None => failed("大事な場所を確かめられませんでした".into()),
            };
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                win::limited::without_admin(work).unwrap_or_else(|e| failed(format!("普段の権限に切り替えられないので、何もしていません: {e}")))
            }));
            let r = r.unwrap_or_else(|_| failed("予期しないエラーです。「もう一度」で調べ直してください".into()));
            let _ = tx.send(Message::Dupes(progress, Event::Swept(r)));
            ctx.request_repaint();
        });
    }

    pub fn finished(&self) -> u32 {
        self.shown.as_ref().map_or(0, |s| s.finished)
    }

    pub fn text(&self) -> Option<String> {
        self.shown.as_ref().map(|s| {
            let note = if s.complete { "" } else { "（途中まで調べた結果）\n" };
            format!("{note}{}", report_text(&s.folder, &s.report, s.finished))
        })
    }

    /// やめる。それまでに見つかった分は残す。
    pub fn cancel(&mut self) {
        if let Some((p, _)) = self.job.take() {
            p.cancel();
            if let Some(s) = &mut self.shown {
                s.stop();
            }
        }
    }

    pub fn start(&mut self, tx: &Sender<Message>, ctx: &egui::Context) {
        if self.asking() {
            return;
        }
        self.cancel();
        self.path = tidy(&self.path);
        (self.shown, self.error) = (None, None);
        if self.path.is_empty() {
            self.error = Some("重複をさがすフォルダを選んでください".into());
            return;
        }
        let progress = Arc::new(Progress::default());
        self.job = Some((progress.clone(), Instant::now()));
        let (path, tx, ctx) = (self.path.clone(), tx.clone(), ctx.clone());
        std::thread::spawn(move || {
            let send = |e| {
                let _ = tx.send(Message::Dupes(progress.clone(), e));
                ctx.request_repaint();
            };
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let folder = Arc::new(Folder::scan(&path, true, &progress)?);
                send(Event::Listed(Ok(folder.clone())));
                let batch = Mutex::new((Vec::new(), Instant::now()));
                let report = search(&folder, &progress, &|g| {
                    let mut b = batch.lock().unwrap();
                    b.0.push(g.clone());
                    if b.1.elapsed() > Duration::from_millis(100) {
                        send(Event::Found(std::mem::take(&mut b.0)));
                        b.1 = Instant::now();
                    }
                });
                send(Event::Done(report));
                Ok(())
            }));
            if let Err(e) = r.unwrap_or_else(|_| Err("調べている間に、予期しないエラーが起きました".into())) {
                send(Event::Listed(Err(e)));
            }
        });
    }

    /// 見本の画像用。調べたことにして、結果だけを入れる。
    #[cfg(test)]
    pub fn pretend(&mut self, folder: Folder, report: Report, seconds: f32) {
        self.path = folder.tree.path(folder.tree.root);
        let p = Arc::new(Progress::default());
        self.job = Some((p.clone(), Instant::now()));
        self.receive(&p, Event::Listed(Ok(Arc::new(folder))));
        self.receive(&p, Event::Done(report));
        self.shown.as_mut().unwrap().seconds = seconds;
    }

    #[cfg(test)]
    pub fn pretend_marks(&mut self, nodes: &[u32]) {
        self.shown.as_mut().unwrap().marks.set = nodes.iter().copied().collect();
    }

    /// 0 = 確認、1 = 結果、2 = 残したものがある結果。
    #[cfg(test)]
    pub fn pretend_dialog(&mut self, kind: usize) {
        self.dialog = None;
        self.ask().unwrap();
        let left = vec![
            (r"ダウンロード\沖縄.mp4".to_owned(), "ほかのアプリが使っている".to_owned()),
            (r"デスクトップ\2025 - コピー".to_owned(), "調べたあとで、中身が変わっている".to_owned()),
        ];
        match (kind, &mut self.dialog) {
            (0, Some(Dialog::Ask { since, .. })) => *since -= Duration::from_secs(5),
            (1, d) => *d = Some(Dialog::Done(Outcome { files: 322, size: 11 << 30, ..Default::default() })),
            (_, d) => *d = Some(Dialog::Done(Outcome { files: 1, size: 4310 << 20, left, ..Default::default() })),
        }
    }

    pub fn receive(&mut self, from: &Arc<Progress>, e: Event) {
        if let Event::Swept(o) = e {
            if !matches!(&self.dialog, Some(Dialog::Working((p, _))) if Arc::ptr_eq(p, from)) {
                return;
            }
            if let Some(s) = &mut self.shown {
                s.report.forget(&s.folder, &o.removed);
                (s.stale, s.selected) = (true, None);
                s.marks.set.clear();
            }
            self.dialog = Some(Dialog::Done(o));
            return;
        }
        // やめたあとに届いた結果は捨てる
        let Some((_, since)) = self.job.as_ref().filter(|j| Arc::ptr_eq(&j.0, from)) else { return };
        match e {
            Event::Listed(Err(e)) => (self.job, self.shown, self.error) = (None, None, Some(e)),
            Event::Listed(Ok(folder)) => self.shown = Some(Shown::new(folder, *since, &self.gear)),
            Event::Found(groups) => {
                let Some(s) = &mut self.shown else { return };
                groups.iter().for_each(|g| s.report.totals.add(g));
                s.report.groups.extend(groups);
                s.report.groups.sort_by_key(|g| std::cmp::Reverse(g.extra()));
                s.stale = true;
            }
            Event::Done(report) => {
                self.job = None;
                let Some(s) = &mut self.shown else { return };
                (s.report, s.complete) = (report, true);
                s.stop();
            }
            Event::Swept(_) => {}
        }
    }

    pub fn status(&self) -> Status {
        let Some(s) = &self.shown else { return Default::default() };
        let t = &s.folder.tree;
        let left = s.selected.map_or(String::new(), |n| t.path(n));
        let mut right = format!("{}ファイル", count(t.node(t.root).files as u64));
        if self.job.is_none() {
            right += &format!("・{:.1}秒", s.seconds);
        }
        for (n, what) in [
            (s.folder.denied, "開けないフォルダ"),
            (s.report.unreadable, "読めないファイル"),
            (s.cloud, "クラウドだけにあるファイル"),
        ] {
            if n > 0 {
                right += &format!("・{what} {}", count(n as u64));
            }
        }
        let how = "空のファイルは数えません。ハードリンク（1つの実体に複数の名前があるもの）は1つと数えます。\n\
                   クラウドだけにあるファイルは、ダウンロードが始まってしまうので調べません";
        (left, right, Some(how.into()))
    }

    pub fn keyboard(&mut self, ctx: &egui::Context) {
        let Some(s) = &mut self.shown else { return };
        s.refresh();
        let pressed = |k| ctx.input(|i| i.key_pressed(k));
        if pressed(Key::Space) && self.job.is_none() {
            if let Some(&Row::Copy(g, k)) = s.position().and_then(|at| s.rows.get(at)) {
                self.tell = s.marks.toggle(&s.folder, &s.report.groups[g], k).err().map(|e| (false, e));
            }
        }
        let step = pressed(Key::ArrowDown) as isize - pressed(Key::ArrowUp) as isize;
        if step == 0 {
            return;
        }
        let mut at = s.position().map_or(-1, |i| i as isize);
        if at < 0 && step < 0 {
            return;
        }
        loop {
            at += step;
            match usize::try_from(at).ok().and_then(|i| s.rows.get(i)) {
                None => return,
                Some(&Row::Copy(g, c)) => {
                    (s.selected, s.reveal) = (Some(s.report.groups[g].copies[c].node), true);
                    return;
                }
                Some(_) => {}
            }
        }
    }

    pub fn draw(&mut self, ctx: &egui::Context, still: bool) -> Option<PanelCommand> {
        let mut command = self.panels(ctx, still);
        if let (Some(Dialog::Gather(g)), Some(s)) = (&mut self.dialog, &mut self.shown) {
            if g.step(&s.folder, &s.report.groups, &mut s.marks, Duration::from_millis(30)) {
                // 見えないところに印がつかないように、隠れている分も並べる
                s.whole.extend(s.report.groups.iter().filter(|g| s.marks.any(g)).map(|g| g.copies[0].node));
                s.stale = true;
                self.tell = Some(g.summary());
                self.dialog = None;
            }
            ctx.request_repaint();
        }
        if let (Some(d), Some(s)) = (&self.dialog, &self.shown) {
            match d.show(ctx, &s.folder, &s.marks) {
                Some(Answer::Close) => self.dismiss(),
                Some(Answer::Go(pairs)) => command = Some(PanelCommand::Sweep(pairs)),
                Some(Answer::OpenBin) => command = Some(PanelCommand::OpenBin),
                None => {}
            }
        }
        command.or_else(|| self.tell.take().map(|(good, s)| PanelCommand::Tell(good, s)))
    }

    fn panels(&mut self, ctx: &egui::Context, still: bool) -> Option<PanelCommand> {
        let mut command = None;
        egui::TopBottomPanel::top("dupes-top").frame(panel(PLANE)).show(ctx, |ui| {
            ui.horizontal(|ui| {
                let button = 96.0;
                let width = ui.available_width() - button - 8.0;
                command = path_field(ui, Slot::Dupes, "重複をさがすフォルダ", &mut self.path, width);
                let ready = !self.path.trim().is_empty();
                let text = RichText::new("さがす").font(bold(13.5)).color(if ready { Color32::WHITE } else { INK_DIM });
                let b = egui::Button::new(text).fill(if ready { DEPTH[3].0 } else { TRACK }).min_size(vec2(button, 28.0));
                if ui.add_enabled(ready, b).clicked() {
                    command = Some(PanelCommand::Start);
                }
            });
            ui.add_space(4.0);
            command = self.summary(ui, still).or(command.take());
        });
        egui::CentralPanel::default().frame(egui::Frame::new().fill(SURFACE).inner_margin(egui::Margin::symmetric(6, 6))).show(ctx, |ui| {
            if let Some(s) = self.shown.as_mut().filter(|s| !s.report.groups.is_empty()) {
                s.refresh();
                let (c, tell) = s.table(ui, self.job.is_none() && !still);
                command = c.or(command.take());
                self.tell = tell.map(|s| (false, s)).or(self.tell.take());
            } else if let Some(job) = &self.job {
                let what = if self.shown.is_some() { "中身をくらべています" } else { "ファイルの一覧を作っています" };
                if working(ui, what, job) {
                    command = Some(PanelCommand::Cancel);
                }
            } else if let Some(s) = &self.shown {
                let files = format!("{}ファイルを調べました", count(s.folder.tree.node(s.folder.tree.root).files as u64));
                if s.complete {
                    message(ui, Some(("✓", GOOD)), "重複はありません", &files);
                } else {
                    message(ui, None, "途中でやめました", "そこまでに重複は見つかっていません");
                }
            } else if let Some(e) = &self.error {
                message(ui, Some(("⚠", WARNING)), e, "上の欄で選び直して、「さがす」を押してください");
            } else {
                let about = "上の「参照…」で選ぶか、エクスプローラーからここへドロップ。名前が違っていても、中身が同じなら見つけます";
                message(ui, None, "フォルダを選ぶと、中身が同じファイルを探します", about);
            }
        });
        command
    }

    fn summary(&mut self, ui: &mut Ui, still: bool) -> Option<PanelCommand> {
        let mut command = None;
        let (mut ask, mut clear, mut gather) = (false, false, false);
        ui.horizontal(|ui| {
            ui.set_min_height(28.0);
            let Some(s) = &self.shown else { return };
            ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                if let Some((p, _)) = &self.job {
                    if !s.report.groups.is_empty() {
                        if ui.button("キャンセル").on_hover_text("やめる。見つかった分は残ります (Esc)").clicked() {
                            command = Some(PanelCommand::Cancel);
                        }
                        let rest = p.rest.load(std::sync::atomic::Ordering::Relaxed);
                        let rest = format!("調べています {}・残りの余分は多くても {}", p.describe(), bytes(rest));
                        let about = "大きいものから順に調べています。残りが少なくなったら、やめても結果はほとんど変わりません";
                        ui.label(RichText::new(rest).color(INK)).on_hover_text(about);
                        ui.spinner();
                    }
                } else if !still {
                    if !s.marks.set.is_empty() {
                        let text = RichText::new("ごみ箱へ…").font(bold(13.5)).color(Color32::WHITE);
                        ask = ui.add(egui::Button::new(text).fill(CRITICAL)).on_hover_text("印をつけたものを片づけます（このあと、一覧を見て確かめられます）").clicked();
                    } else if !s.report.groups.is_empty() {
                        let hint = "全部の重複から、それぞれ1つだけ残して、ほかに「消す」の印をつけます。\n\
                                    1MB未満のものと、アプリやプロジェクトの中など、必要かもしれないものは選びません。\n印をつけるだけで、まだ消えません";
                        gather = ui.button("まとめて選ぶ").on_hover_text(hint).clicked();
                    }
                    if ui.button("↻ もう一度").on_hover_text("調べ直す (F5)").clicked() {
                        command = Some(PanelCommand::Start);
                    }
                    if let Some(e) = export_menu(ui, true) {
                        command = Some(PanelCommand::Export(e));
                    }
                }
                // 右側を先に置いて、残った幅に収める
                ui.with_layout(egui::Layout::left_to_right(Align::Center), |ui| {
                    let t = s.report.totals;
                    if !s.marks.set.is_empty() {
                        let (n, size) = amount(&s.folder.tree, s.marks.set.iter().copied());
                        ui.label(RichText::new(format!("{}ファイル・{}", count(n), bytes(size))).font(bold(19.0)).color(INK));
                        clear = ui.button("印を全部外す").clicked();
                        ui.add(egui::Label::new(RichText::new("に「消す」の印がついています。まだ消えていません").color(INK_DIM)).truncate());
                    } else if t.files > 0 {
                        ui.label(RichText::new(format!("余分 {}", bytes(t.size))).font(bold(19.0)).color(INK));
                        let so_far = if self.job.is_some() { "ここまでに" } else if s.complete { "" } else { "途中までで、" };
                        let about = format!("{so_far}同じ中身のファイルが {}個よけいにあります。1つずつ残せば、これだけ空きます", count(t.files as u64));
                        ui.add(egui::Label::new(RichText::new(about).color(INK_DIM)).truncate());
                    }
                });
            });
        });
        if ask {
            self.tell = self.ask().err().map(|e| (false, e));
        }
        if gather {
            self.tell = self.gather().err().map(|e| (false, e));
        }
        if let Some(s) = self.shown.as_mut().filter(|_| clear) {
            s.marks.set.clear();
        }
        command
    }
}

/// 消す印の四角。消せないものは、押せないと分かるように鍵を描く。
fn draw_check(p: &Painter, r: Rect, marked: bool, locked: bool, hovered: bool) {
    let c = r.center();
    if locked {
        let ink = mix(SURFACE, INK_DIM, 0.6);
        p.rect_filled(Rect::from_center_size(c + vec2(0.0, 2.0), vec2(9.0, 7.0)), 1.5, ink);
        let arc: Vec<Pos2> = (0..=8).map(|i| i as f32 / 8.0 * std::f32::consts::PI).map(|a| c + vec2(3.0 * a.cos(), -1.5 - 4.0 * a.sin())).collect();
        p.line(arc, Stroke::new(1.4_f32, ink));
    } else if marked {
        p.rect_filled(r, 3.0, CRITICAL);
        p.line(vec![c + vec2(-3.5, 0.0), c + vec2(-1.0, 3.0), c + vec2(4.0, -3.0)], Stroke::new(1.8_f32, Color32::WHITE));
    } else {
        p.rect(r, 3.0, PLANE, Stroke::new(1.2_f32, if hovered { INK } else { INK_DIM }), StrokeKind::Inside);
    }
}

/// 見出しの行の、右端からの並び。
struct Columns {
    extra: f32,
    bar: Rect,
    size: f32,
    copies: f32,
}

fn columns(r: Rect) -> Columns {
    let extra = r.right() - 8.0;
    let bar = Rect::from_center_size(pos2(extra - 130.0, r.center().y), vec2(80.0, 6.0));
    let size = bar.left() - 20.0;
    Columns { extra, bar, size, copies: size - 86.0 }
}

impl Shown {
    fn new(folder: Arc<Folder>, since: Instant, gear: &Gear) -> Self {
        Self {
            marks: Marks::new(&folder, gear),
            cloud: cloud_files(&folder),
            folder,
            report: Report { groups: vec![], totals: Totals::default(), unreadable: 0 },
            complete: false,
            since,
            seconds: 0.0,
            finished: 0,
            rows: vec![],
            stale: false,
            whole: HashSet::new(),
            selected: None,
            reveal: false,
        }
    }

    fn stop(&mut self) {
        (self.seconds, self.finished, self.stale) = (self.since.elapsed().as_secs_f32(), win::now(), true);
    }

    fn position(&self) -> Option<usize> {
        let node = self.selected?;
        self.rows.iter().position(|r| matches!(r, &Row::Copy(g, c) if self.report.groups[g].copies[c].node == node))
    }

    fn refresh(&mut self) {
        if !std::mem::take(&mut self.stale) {
            return;
        }
        self.rows.clear();
        for (g, group) in self.report.groups.iter().enumerate() {
            let n = group.copies.len();
            // 残り1〜2個だけを隠しても、手間が増えるだけ
            let shown = if n <= FIRST + 2 || self.whole.contains(&group.copies[0].node) { n } else { FIRST };
            self.rows.push(Row::Head(g));
            self.rows.extend((0..shown).map(|c| Row::Copy(g, c)));
            if shown < n {
                self.rows.push(Row::More(g));
            }
        }
    }

    /// `marking` なら、消す印をつけられる。(画面への頼みごと, 画面下に出す一言) を返す。
    fn table(&mut self, ui: &mut Ui, marking: bool) -> (Option<PanelCommand>, Option<String>) {
        ui.spacing_mut().item_spacing.y = 0.0;
        let (head, _) = ui.allocate_exact_size(vec2(ui.available_width(), ROW), Sense::hover());
        let bar_width = ui.spacing().scroll.bar_width + ui.spacing().scroll.bar_inner_margin;
        let c = columns(head.with_max_x(head.right() - bar_width));
        let p = ui.painter();
        let label = |x, a, s| text(p, pos2(x, head.center().y), a, s, body(12.0), INK_DIM, 300.0);
        label(head.left() + 34.0, Align2::LEFT_CENTER, "中身が同じもの（余分が大きい順）");
        label(c.copies, Align2::RIGHT_CENTER, "個数");
        label(c.size, Align2::RIGHT_CENTER, "1つのサイズ");
        label(c.extra, Align2::RIGHT_CENTER, "余分");
        p.hline(head.x_range(), head.bottom(), Stroke::new(1.0_f32, HAIRLINE));

        let id = ui.make_persistent_id("dupes-offset");
        let mut area = ScrollArea::vertical().auto_shrink(false).animated(false);
        if std::mem::take(&mut self.reveal) {
            if let Some(y) = self.position().and_then(|at| scroll_to(ui, id, at)) {
                area = area.vertical_scroll_offset(y);
            }
        }
        let mut did = None;
        let out = area.show_rows(ui, ROW, self.rows.len(), |ui, range| {
            for k in range {
                let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), ROW), Sense::click());
                did = match self.rows[k] {
                    Row::Head(g) => self.head(ui, g, rect, k > 0, marking),
                    Row::Copy(g, c) => self.copy(ui, g, c, rect, &resp, marking),
                    Row::More(g) => {
                        let copies = &self.report.groups[g].copies;
                        let s = format!("他 {}個を表示…", count((copies.len() - FIRST) as u64));
                        text(ui.painter(), pos2(rect.left() + 48.0, rect.center().y), Align2::LEFT_CENTER, &s, body(13.0), ACCENT, 300.0);
                        resp.clicked().then_some(Did::More(copies[0].node))
                    }
                }
                .or(did.take());
            }
        });
        ui.data_mut(|d| d.insert_temp(id, out.state.offset.y));
        let Some(did) = did else { return (None, None) };
        match did {
            Did::Select(n) => self.selected = Some(n),
            Did::Mark(g, k) => {
                let g = &self.report.groups[g];
                self.selected = Some(g.copies[k].node);
                return (None, self.marks.toggle(&self.folder, g, k).err());
            }
            Did::Pick(g) => {
                let g = &self.report.groups[g];
                if self.marks.any(g) {
                    self.marks.set.retain(|n| g.copies.iter().all(|c| c.node != *n));
                    return (None, None);
                }
                // 見えないところに印がつかないように、隠れている分も並べる
                self.whole.insert(g.copies[0].node);
                self.stale = true;
                return (None, self.marks.pick(&self.folder, g).err());
            }
            Did::More(n) => {
                self.whole.insert(n);
                self.stale = true;
            }
            Did::Ask(c) => return (Some(c), None),
        }
        (None, None)
    }

    fn head(&self, ui: &Ui, at: usize, rect: Rect, line: bool, marking: bool) -> Option<Did> {
        let (p, t, g) = (ui.painter(), &self.folder.tree, &self.report.groups[at]);
        let (c, cy) = (columns(rect), rect.center().y);
        p.rect_filled(rect, 0.0, mix(SURFACE, INK, 0.05));
        if line {
            p.hline(rect.x_range(), rect.top(), Stroke::new(1.0_f32, HAIRLINE));
        }
        let first = g.copies[0].node;
        icon(p, pos2(rect.left() + 18.0, cy), g.is_dir);
        let x = rect.left() + 34.0;
        let mut room = c.copies - 60.0 - x;
        let mut did = None;
        if marking {
            let marked = self.marks.any(g);
            let label = if marked { "印を外す" } else { "1つ残して選ぶ" };
            let button = Rect::from_center_size(pos2(c.copies - 108.0, cy), vec2(104.0, 19.0));
            let hint = "いちばん古いもの（日時で決まらなければ、名前の短いもの）を残して、ほかに「消す」の印をつけます。\n印をつけるだけで、まだ消えません";
            let resp = ui.interact(button, ui.id().with(("pick", g.copies[0].node)), Sense::click());
            let ink = if resp.hovered() { INK } else if marked { INK_DIM } else { ACCENT };
            p.rect(button, 4.0, if resp.hovered() { TRACK } else { SURFACE }, Stroke::new(1.0_f32, TRACK), StrokeKind::Inside);
            text(p, button.center(), Align2::CENTER_CENTER, label, body(12.0), ink, 100.0);
            did = resp.on_hover_text(hint).clicked().then_some(Did::Pick(at));
            room -= 110.0;
        }
        // 「2025 - コピー」より「2025」、「setup (1).exe」より「setup.exe」のほうが、元の名前らしい
        let name = g.copies.iter().map(|c| t.name(c.node)).min_by_key(|n| n.chars().count()).unwrap_or_default();
        let w = text(p, pos2(x, cy), Align2::LEFT_CENTER, name, bold(13.5), INK, room);
        if g.is_dir {
            let s = format!("フォルダごと同じ・{}ファイル", count(t.node(first).files as u64));
            text(p, pos2(x + w + 12.0, cy), Align2::LEFT_CENTER, &s, body(12.5), ACCENT, room - w - 12.0);
        }
        let right = |x: f32, s: &str, font, color| text(p, pos2(x, cy), Align2::RIGHT_CENTER, s, font, color, 90.0);
        right(c.copies, &format!("{}個", count(g.copies.len() as u64)), body(13.0), INK);
        right(c.size, &bytes(g.size), body(13.0), INK_DIM);
        p.rect_filled(c.bar, 3.0, TRACK);
        let ratio = g.extra() as f32 / self.report.totals.size.max(1) as f32;
        if ratio > 0.002 {
            let mut b = c.bar;
            b.set_width((b.width() * ratio.min(1.0)).max(2.0));
            p.rect_filled(b, 3.0, ACCENT);
        }
        right(c.extra, &bytes(g.extra()), bold(13.5), INK);
        did
    }

    fn copy(&self, ui: &Ui, at: usize, k: usize, rect: Rect, resp: &Response, marking: bool) -> Option<Did> {
        let (p, t, g) = (ui.painter(), &self.folder.tree, &self.report.groups[at]);
        let Copy { node, created, links } = g.copies[k];
        let cy = rect.center().y;
        let marked = self.marks.set.contains(&node);
        if marked {
            p.rect_filled(rect, 3.0, mix(SURFACE, CRITICAL, 0.22));
        }
        if self.selected == Some(node) || resp.hovered() || resp.context_menu_opened() {
            p.rect_filled(rect, 3.0, if self.selected == Some(node) { SELECTED } else { HOVER });
        }
        let right = |x: f32, s: &str, color| text(p, pos2(x, cy), Align2::RIGHT_CENTER, s, body(13.0), color, 280.0);
        let mut end = rect.right() - 8.0;
        let check = Rect::from_center_size(pos2(rect.left() + 34.0, cy), vec2(14.0, 14.0));
        let over_check = resp.hover_pos().is_some_and(|q| q.x < rect.left() + 46.0);
        let refusal = if marking { self.marks.refusal(&self.folder, g, k) } else { None };
        if marking {
            draw_check(p, check, marked, refusal.is_some(), over_check);
        }
        if created > 0 {
            end -= right(end, &format!("作成 {}", win::local_time(created)), INK_DIM) + 14.0;
        }
        if k == 0 && created > 0 && g.copies[1].created > created {
            end -= right(end, "いちばん古い（元のファイルかも）", GOOD) + 14.0;
        }
        if links > 1 {
            end -= right(end, &format!("ハードリンク（ほかに{}か所）", links - 1), WARNING) + 14.0;
        }
        if marked {
            end -= right(end, "消す", CRITICAL) + 14.0;
        } else if let Some(why) = refusal.filter(|_| links == 1) {
            end -= right(end, &format!("消せません: {why}"), INK_DIM) + 14.0;
        } else if marking && self.marks.any(g) {
            end -= right(end, "残す", GOOD) + 14.0;
        } else if let Some(why) = self.marks.doubt(&self.folder, node).filter(|_| marking) {
            end -= right(end, why, INK_DIM) + 14.0;
        }

        // 長いときは、見分けるのに大事な名前のほうを残して、フォルダを省略する
        let x = rect.left() + 50.0;
        let path = t.relative(node);
        let name = t.name(node);
        let (folder, _) = path.split_at(path.len() - name.len());
        path_text(p, pos2(x, cy), folder, name, 13.5, end - x);

        let mut did = None;
        resp.context_menu(|ui| {
            if ui.button("エクスプローラーで開く").clicked() {
                did = Some(Did::Ask(PanelCommand::Explorer(t.path(node), g.is_dir)));
                ui.close();
            }
            if ui.button("パスをコピー").clicked() {
                did = Some(Did::Ask(PanelCommand::CopyPath(t.path(node))));
                ui.close();
            }
        });
        did.or_else(|| {
            if marking && resp.clicked() && resp.interact_pointer_pos().is_some_and(|q| q.x < rect.left() + 46.0) {
                return Some(Did::Mark(at, k));
            }
            if resp.double_clicked() {
                return Some(Did::Ask(PanelCommand::Explorer(t.path(node), g.is_dir)));
            }
            (resp.clicked() || resp.secondary_clicked()).then_some(Did::Select(node))
        })
    }
}
