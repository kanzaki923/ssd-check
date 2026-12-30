//! フォルダ比較の画面。左右のフォルダを並べて、片側にないものは「穴」として見せる。

use std::cmp::Ordering;
use std::collections::VecDeque;

use super::*;
use crate::diff::{Check, Diff, STATES, State, label, newer, text as report_text, verify};
use crate::folder::{Folder, locate};

/// まん中の、状態を出す列の幅。
const GUTTER: f32 = 104.0;
/// 最初に開いておく行数の目安。
const UNFOLD: usize = 300;

fn color(s: State) -> Color32 {
    match s {
        State::Same => INK_DIM,
        State::Left => Color32::from_rgb(0xf2, 0x8c, 0x38),
        State::Right => Color32::from_rgb(0x2b, 0xb8, 0xa6),
        State::Differs => Color32::from_rgb(0xb4, 0x86, 0xf5),
        State::Moved => Color32::from_rgb(0x8f, 0xb4, 0xd9),
        State::Unsure => WARNING,
    }
}

pub enum Event {
    Ready(Result<Box<Diff>, String>),
    Checked(Vec<(Check, Option<bool>)>),
    /// 終わった。中身まで全部確かめたなら `whole`。
    Done { whole: bool },
}

#[derive(Default)]
pub struct Panel {
    pub left: String,
    pub right: String,
    job: Option<Job>,
    error: Option<String>,
    shown: Option<Shown>,
}

struct Shown {
    diff: Diff,
    places: (String, String),
    seconds: f32,
    finished: u32,
    /// 日時だけ違うものの中身を、まだ確かめている。
    checking: bool,
    /// 同じとみなしたものも、中身まで確かめた。
    whole: bool,
    show: [bool; STATES.len()],
    open: HashSet<u32>,
    /// 自分で開け閉めしたら、勝手に開くのをやめる。
    touched: bool,
    rows: Vec<(u32, u16)>,
    stale: bool,
    selected: u32,
    reveal: bool,
}

impl Panel {
    pub fn set(&mut self, left: &str, right: &str) {
        (self.left, self.right) = (tidy(left), tidy(right));
    }

    pub fn busy(&self) -> bool {
        self.job.is_some()
    }

    pub fn finished(&self) -> u32 {
        self.shown.as_ref().map_or(0, |s| s.finished)
    }

    pub fn text(&self) -> Option<String> {
        self.shown.as_ref().map(|s| report_text(&s.diff, s.finished))
    }

    pub fn cancel(&mut self) {
        if let Some((p, _)) = self.job.take() {
            p.cancel();
        }
        if let Some(s) = &mut self.shown {
            (s.checking, s.stale) = (false, true);
        }
    }

    pub fn start(&mut self, tx: &Sender<Message>, ctx: &egui::Context) {
        self.cancel();
        let (left, right) = (tidy(&self.left), tidy(&self.right));
        self.set(&left, &right);
        // 同じ場所の読み直しなら、終わるまで前の結果を見せておく
        self.shown.take_if(|s| s.places != (left.clone(), right.clone()));
        self.error = None;
        if left.is_empty() || right.is_empty() {
            self.error = Some("左と右のフォルダを、両方選んでください".into());
            return;
        }
        self.spawn(tx, ctx, move |progress, send| {
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                if locate(&left)? == locate(&right)? {
                    return Err("左と右が同じフォルダです".into());
                }
                let scan = |path: &str| Folder::scan(path, false, progress).map(Arc::new);
                let (l, r) = std::thread::scope(|s| {
                    let other = s.spawn(|| scan(&right));
                    (scan(&left), other.join().unwrap_or_else(|_| Err("予期しないエラーが起きました".into())))
                });
                Ok(Diff::new(l?, r?))
            }));
            match r.unwrap_or_else(|_| Err("くらべている間に、予期しないエラーが起きました".into())) {
                Err(e) => send(Event::Ready(Err(e))),
                Ok((diff, checks)) => {
                    let (l, r) = (diff.left.clone(), diff.right.clone());
                    send(Event::Ready(Ok(Box::new(diff))));
                    verify(&l, &r, checks, progress, &|v| send(Event::Checked(v)));
                    send(Event::Done { whole: false });
                }
            }
        });
    }

    /// 同じとみなしたものを、中身まで全部確かめる。
    pub fn verify(&mut self, tx: &Sender<Message>, ctx: &egui::Context) {
        let Some(s) = self.shown.as_ref().filter(|_| self.job.is_none()) else { return };
        let (l, r, checks) = (s.diff.left.clone(), s.diff.right.clone(), s.diff.doubts());
        self.spawn(tx, ctx, move |progress, send| {
            verify(&l, &r, checks, progress, &|v| send(Event::Checked(v)));
            send(Event::Done { whole: true });
        });
    }

    fn spawn(&mut self, tx: &Sender<Message>, ctx: &egui::Context, work: impl FnOnce(&Progress, &(dyn Fn(Event) + Sync)) + Send + 'static) {
        let progress = Arc::new(Progress::default());
        self.job = Some((progress.clone(), Instant::now()));
        let (tx, ctx) = (tx.clone(), ctx.clone());
        std::thread::spawn(move || {
            work(&progress, &|e| {
                let _ = tx.send(Message::Diff(progress.clone(), e));
                ctx.request_repaint();
            });
        });
    }

    /// 見本の画像用。くらべたことにして、結果だけを入れる。
    #[cfg(test)]
    pub fn pretend(&mut self, diff: Diff, seconds: f32) {
        self.set(&diff.left.tree.path(diff.left.tree.root), &diff.right.tree.path(diff.right.tree.root));
        let p = Arc::new(Progress::default());
        self.job = Some((p.clone(), Instant::now()));
        self.receive(&p, Event::Ready(Ok(Box::new(diff))));
        self.receive(&p, Event::Done { whole: false });
        self.shown.as_mut().unwrap().seconds = seconds;
    }

    pub fn receive(&mut self, from: &Arc<Progress>, e: Event) {
        // やめたあとに届いた結果は捨てる
        let Some((_, since)) = self.job.as_ref().filter(|j| Arc::ptr_eq(&j.0, from)) else { return };
        match e {
            Event::Ready(Err(e)) => {
                (self.job, self.shown, self.error) = (None, None, Some(e));
            }
            Event::Ready(Ok(diff)) => {
                let show = self.shown.as_ref().map_or([false, true, true, true, true, true], |s| s.show);
                let mut s = Shown::new(*diff, (self.left.clone(), self.right.clone()), show);
                s.seconds = since.elapsed().as_secs_f32();
                self.shown = Some(s);
            }
            Event::Checked(v) => {
                let Some(s) = &mut self.shown else { return };
                for (c, same) in v {
                    s.diff.settle(c, same);
                }
                s.update();
            }
            Event::Done { whole } => {
                self.job = None;
                let Some(s) = &mut self.shown else { return };
                (s.checking, s.whole) = (false, whole);
                s.update();
            }
        }
    }

    pub fn status(&self) -> Status {
        let Some(s) = &self.shown else { return Default::default() };
        let d = &s.diff;
        let left = if s.rows.is_empty() { String::new() } else { d.relative(s.selected) };
        let mut right = format!("{}件・{:.1}秒", count(d.len() as u64 - 1), s.seconds);
        let denied = d.left.denied + d.right.denied;
        if denied > 0 {
            right += &format!("・開けないフォルダ {}", count(denied as u64));
        }
        let how = if s.whole {
            "ファイルの中身まで全部確かめました"
        } else {
            "サイズと更新日時が同じなら、同じファイルとみなしています。日時だけ違うものは中身を確かめています"
        };
        (left, right, Some(how.into()))
    }

    pub fn keyboard(&mut self, ctx: &egui::Context) {
        let Some(s) = &mut self.shown else { return };
        s.refresh();
        let pressed = |k| ctx.input(|i| i.key_pressed(k));
        let step = pressed(Key::ArrowDown) as isize - pressed(Key::ArrowUp) as isize;
        let at = s.rows.iter().position(|r| r.0 == s.selected);
        let sel = s.selected;
        if step != 0 {
            let to = at.map_or(0, |a| a.saturating_add_signed(step)).min(s.rows.len().saturating_sub(1));
            if let Some(&(n, _)) = s.rows.get(to) {
                (s.selected, s.reveal) = (n, true);
            }
        } else if at.is_none() {
        } else if pressed(Key::ArrowRight) && !s.open.contains(&sel) || pressed(Key::Enter) {
            s.toggle(sel);
        } else if pressed(Key::ArrowLeft) {
            let parent = s.diff.node(sel).parent;
            if s.open.contains(&sel) {
                s.toggle(sel);
            } else if parent != 0 {
                (s.selected, s.reveal) = (parent, true);
            }
        }
    }

    pub fn draw(&mut self, ctx: &egui::Context, still: bool) -> Option<PanelCommand> {
        let mut command = None;
        egui::TopBottomPanel::top("diff-top").frame(panel(PLANE)).show(ctx, |ui| {
            command = self.places(ui);
            ui.add_space(4.0);
            command = self.summary(ui, still).or(command.take());
        });
        egui::CentralPanel::default().frame(egui::Frame::new().fill(SURFACE).inner_margin(egui::Margin::symmetric(6, 6))).show(ctx, |ui| {
            if let Some(s) = &mut self.shown {
                s.refresh();
                if s.rows.is_empty() {
                    command = s.nothing(ui, self.job.as_ref()).or(command.take());
                } else {
                    command = s.table(ui).or(command.take());
                }
            } else if let Some(job) = &self.job {
                if working(ui, "2つのフォルダをくらべています", job) {
                    command = Some(PanelCommand::Cancel);
                }
            } else if let Some(e) = &self.error {
                message(ui, Some(("⚠", WARNING)), e, "上の欄で選び直して、「くらべる」を押してください");
            } else {
                let about = "上の「参照…」で選ぶか、エクスプローラーからここへドロップ（左半分に落とすと左、右半分なら右。2つ同時でもOK）";
                message(ui, None, "2つのフォルダを選ぶと、違うところだけを並べます", about);
            }
        });
        command
    }

    /// 左右のフォルダの入力欄。下の一覧の左右と、位置をそろえてある。
    fn places(&mut self, ui: &mut Ui) -> Option<PanelCommand> {
        let mut command = None;
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 0.0;
            let half = (ui.available_width() - GUTTER) / 2.0;
            command = path_field(ui, Slot::Left, "左のフォルダ", &mut self.left, half);
            let ready = !self.left.trim().is_empty() && !self.right.trim().is_empty();
            let (area, _) = ui.allocate_exact_size(vec2(GUTTER, 30.0), Sense::hover());
            let text = RichText::new("くらべる").font(bold(13.5)).color(if ready { Color32::WHITE } else { INK_DIM });
            let b = egui::Button::new(text).fill(if ready { DEPTH[3].0 } else { TRACK });
            if ui.add_enabled_ui(ready, |ui| ui.put(area.shrink2(vec2(8.0, 1.0)), b)).inner.clicked() {
                command = Some(PanelCommand::Start);
            }
            command = path_field(ui, Slot::Right, "右のフォルダ", &mut self.right, half).or(command.take());
        });
        command
    }

    /// 違いの数。押すと、その種類を出したり隠したりできる。
    fn summary(&mut self, ui: &mut Ui, still: bool) -> Option<PanelCommand> {
        let mut command = None;
        let mut narrow = false;
        ui.horizontal(|ui| {
            ui.set_min_height(28.0);
            let Some(s) = &mut self.shown else { return };
            for state in [State::Left, State::Right, State::Differs, State::Moved, State::Unsure, State::Same] {
                let n = s.diff.total(state);
                if n == 0 && matches!(state, State::Moved | State::Unsure) {
                    continue;
                }
                let k = state as usize;
                let mut t = format!("{} {}", if state == State::Unsure && s.checking { "確認中" } else { label(state) }, count(n as u64));
                if n > 0 && matches!(state, State::Left | State::Right) {
                    t += &format!("（{}）", bytes(s.diff.sizes[k]));
                }
                if chip(ui, &t, color(state), s.show[k], n > 0).on_hover_text(explain(state)).clicked() {
                    s.show[k] = !s.show[k];
                    s.stale = true;
                }
            }
            // ボタンが入りきらなければ、次の行に分ける
            narrow = ui.available_width() < 420.0;
            if !narrow {
                command = self.actions(ui, still);
            }
        });
        if narrow && self.shown.is_some() {
            ui.horizontal(|ui| command = self.actions(ui, still));
        }
        command
    }

    /// 右端に寄せたボタン。くらべている間は、進み具合と「キャンセル」。
    fn actions(&mut self, ui: &mut Ui, still: bool) -> Option<PanelCommand> {
        let mut command = None;
        let s = self.shown.as_ref()?;
        ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
            if still {
                ui.label(RichText::new(format!("{} 調べ", win::local_time(s.finished))).color(INK_DIM));
                return;
            }
            if let Some((p, _)) = &self.job {
                if ui.button("キャンセル").on_hover_text("やめる (Esc)").clicked() {
                    command = Some(PanelCommand::Cancel);
                }
                let what = if p.total.load(std::sync::atomic::Ordering::Relaxed) > 0 { "中身をくらべています" } else { "読み直しています" };
                ui.label(RichText::new(format!("{what} {}", p.describe())).color(INK));
                ui.spinner();
                return;
            }
            if ui.button("↻ もう一度").on_hover_text("読み直してくらべる (F5)").clicked() {
                command = Some(PanelCommand::Start);
            }
            if let Some(e) = export_menu(ui, true) {
                command = Some(PanelCommand::Export(e));
            }
            if ui.button("⇄ 左右入れかえ").clicked() {
                std::mem::swap(&mut self.left, &mut self.right);
                command = Some(PanelCommand::Start);
            }
            if !s.whole && s.diff.total(State::Same) + s.diff.total(State::Moved) > 0 && ui.button("中身も全部確かめる").on_hover_text(WHOLE).clicked() {
                command = Some(PanelCommand::Verify);
            }
        });
        command
    }
}

const WHOLE: &str = "サイズと更新日時が同じものや移動したものも、中身を最後まで読んでくらべます。\nバックアップが無事かを確かめたいときに（量に応じて時間がかかります）";

fn explain(s: State) -> &'static str {
    match s {
        State::Same => "サイズと更新日時が同じか、中身が同じもの",
        State::Left => "左にあって、右にないもの",
        State::Right => "右にあって、左にないもの",
        State::Differs => "両方にあるが、中身が違うもの",
        State::Moved => "反対側では、別の場所か別の名前になっているもの",
        State::Unsure => "サイズは同じで日時が違い、中身を確かめられていないもの",
    }
}

/// 色の点・文字つきの切り替えボタン。
fn chip(ui: &mut Ui, s: &str, c: Color32, on: bool, any: bool) -> Response {
    let ink = if on && any { INK } else { INK_DIM };
    let g = ui.painter().layout_no_wrap(s.to_owned(), bold(13.5), ink);
    let (rect, resp) = ui.allocate_exact_size(vec2(g.size().x + 34.0, 28.0), Sense::click());
    let p = ui.painter();
    let fill = if on && any { mix(SURFACE, c, 0.22) } else if resp.hovered() { HOVER } else { PLANE };
    p.rect_filled(rect, 14.0, fill);
    p.rect_stroke(rect, 14.0, Stroke::new(1.0_f32, if on && any { c } else { HAIRLINE }), StrokeKind::Inside);
    let dot = pos2(rect.left() + 14.0, rect.center().y);
    if on {
        p.circle_filled(dot, 4.5, if any { c } else { TRACK });
    } else {
        p.circle_stroke(dot, 4.0, Stroke::new(1.5_f32, if any { c } else { TRACK }));
    }
    p.galley(pos2(rect.left() + 24.0, rect.center().y - g.size().y / 2.0), g, ink);
    resp
}

/// 半分のうち、サイズと日時の右端。
fn columns(half: Rect) -> (f32, f32) {
    let date = half.right() - 8.0;
    (date - 118.0 - if half.width() > 480.0 { 46.0 } else { 0.0 }, date)
}

impl Shown {
    fn new(diff: Diff, places: (String, String), show: [bool; STATES.len()]) -> Self {
        let mut s = Self {
            diff,
            places,
            seconds: 0.0,
            finished: win::now(),
            checking: true,
            whole: false,
            show,
            open: HashSet::new(),
            touched: false,
            rows: vec![],
            stale: true,
            selected: 0,
            reveal: false,
        };
        s.update();
        s
    }

    fn update(&mut self) {
        self.stale = true;
        if !self.touched {
            self.unfold();
        }
    }

    fn visible(&self, i: u32) -> bool {
        // 確認中のものは、結果が出るまで並べない(出たり消えたりすると読みにくい)
        let on = |s: State| self.show[s as usize] && !(s == State::Unsure && self.checking);
        STATES.into_iter().any(|s| on(s) && self.diff.node(i).counts[s as usize] > 0)
    }

    /// 違うところが見えるように、上の階層から順に開く。多すぎるときは途中で止める。
    fn unfold(&mut self) {
        let mut queue = VecDeque::from([0]);
        let mut rows = 0;
        while let Some(i) = queue.pop_front() {
            let kids: Vec<u32> = self.diff.children(i).filter(|&c| self.visible(c)).collect();
            if i != 0 && rows + kids.len() > UNFOLD {
                continue;
            }
            rows += kids.len();
            self.open.insert(i);
            // 片側にしかないフォルダは、あることが分かれば足りるので閉じておく。
            // ただし、移動してきたものが入っているなら、それが見えるように開く
            queue.extend(kids.into_iter().filter(|&c| {
                let n = self.diff.node(c);
                let both = n.left != NONE && n.right != NONE;
                let moved = n.counts[State::Moved as usize] > 0 && !self.diff.partner.contains_key(&c);
                self.diff.is_dir(c) && self.diff.state(c) != Some(State::Same) && (both || moved)
            }));
        }
    }

    fn toggle(&mut self, i: u32) {
        if self.diff.children(i).is_empty() {
            return;
        }
        if !self.open.remove(&i) {
            self.open.insert(i);
        }
        (self.touched, self.stale) = (true, true);
    }

    fn refresh(&mut self) {
        if !std::mem::take(&mut self.stale) {
            return;
        }
        self.rows.clear();
        let mut stack: Vec<(u32, u16)> = self.diff.children(0).rev().map(|c| (c, 0)).collect();
        while let Some((i, level)) = stack.pop() {
            if !self.visible(i) {
                continue;
            }
            self.rows.push((i, level));
            if self.open.contains(&i) {
                stack.extend(self.diff.children(i).rev().map(|c| (c, level + 1)));
            }
        }
        if !self.rows.iter().any(|r| r.0 == self.selected) {
            self.selected = self.rows.first().map_or(0, |r| r.0);
        }
    }

    /// `i` が見えるように、親を全部開いて選ぶ。
    fn go_to(&mut self, i: u32) {
        let mut at = self.diff.node(i).parent;
        while at != NONE {
            self.open.insert(at);
            at = self.diff.node(at).parent;
        }
        (self.selected, self.reveal, self.stale) = (i, true, true);
    }

    /// 並べるものがないときの画面。
    fn nothing(&self, ui: &mut Ui, job: Option<&Job>) -> Option<PanelCommand> {
        let d = &self.diff;
        if let Some(job) = job {
            return working(ui, "中身をくらべています", job).then_some(PanelCommand::Cancel);
        }
        if !d.identical() {
            message(ui, None, "表示する種類が選ばれていません", "上の「左だけ」「右だけ」などを押すと、並びます");
            return None;
        }
        let amount = format!("{}件・{}", count(d.total(State::Same) as u64), bytes(d.sizes[State::Same as usize]));
        if self.whole {
            message(ui, Some(("✓", GOOD)), "左と右は、まったく同じです", &format!("{amount}。中身まで全部確かめました"));
            return None;
        }
        message(ui, Some(("✓", GOOD)), "左と右は同じです", &format!("{amount}。サイズと更新日時で確かめました"));
        let mut command = None;
        ui.vertical_centered(|ui| {
            if d.sizes[State::Same as usize] > 0 && ui.button("中身も全部確かめる").on_hover_text(WHOLE).clicked() {
                command = Some(PanelCommand::Verify);
            }
        });
        command
    }

    fn table(&mut self, ui: &mut Ui) -> Option<PanelCommand> {
        ui.spacing_mut().item_spacing.y = 0.0;
        let (head, _) = ui.allocate_exact_size(vec2(ui.available_width(), ROW), Sense::hover());
        let bar_width = ui.spacing().scroll.bar_width + ui.spacing().scroll.bar_inner_margin;
        let p = ui.painter();
        for half in halves(head.with_max_x(head.right() - bar_width)) {
            let (size, date) = columns(half);
            let label = |x, a, s| text(p, pos2(x, head.center().y), a, s, body(12.0), INK_DIM, 110.0);
            label(half.left() + 26.0, Align2::LEFT_CENTER, "名前");
            label(size, Align2::RIGHT_CENTER, "サイズ");
            label(date, Align2::RIGHT_CENTER, "更新日時");
        }
        p.hline(head.x_range(), head.bottom(), Stroke::new(1.0_f32, HAIRLINE));

        let id = ui.make_persistent_id("diff-offset");
        let mut area = ScrollArea::vertical().auto_shrink(false).animated(false);
        if std::mem::take(&mut self.reveal) {
            let at = self.rows.iter().position(|r| r.0 == self.selected);
            if let Some(y) = at.and_then(|at| scroll_to(ui, id, at)) {
                area = area.vertical_scroll_offset(y);
            }
        }
        let mut did = None;
        let out = area.show_rows(ui, ROW, self.rows.len(), |ui, range| {
            for k in range {
                let (i, level) = self.rows[k];
                let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), ROW), Sense::click());
                did = self.row(ui, i, level, rect, &resp).or(did.take());
            }
        });
        ui.data_mut(|d| d.insert_temp(id, out.state.offset.y));
        match did? {
            Did::Select(i) => self.selected = i,
            Did::Toggle(i) => {
                self.selected = i;
                self.toggle(i);
            }
            Did::GoTo(i) => self.go_to(i),
            Did::Ask(c) => return Some(c),
        }
        None
    }

    fn row(&self, ui: &Ui, i: u32, level: u16, rect: Rect, resp: &Response) -> Option<Did> {
        let (d, p) = (&self.diff, ui.painter());
        let n = d.node(i);
        let (l, r) = (&d.left.tree, &d.right.tree);
        let is_dir = d.is_dir(i);
        let both = n.left != NONE && n.right != NONE;
        let state = d.state(i);
        let expandable = !d.children(i).is_empty();
        let [left, right] = halves(rect);
        let cy = rect.center().y;
        let x = 4.0 + level as f32 * 16.0;
        let picked = i == self.selected;

        // 同じ状態でそろっている行だけに色をつける。混ざったフォルダは無色
        let tint = state.filter(|&s| s != State::Same && !(both && is_dir));
        let ground = if picked { SELECTED } else if resp.hovered() || resp.context_menu_opened() { HOVER } else { SURFACE };
        p.rect_filled(rect, 3.0, ground);
        let times = [(l, n.left), (r, n.right)].map(|(t, k)| if k == NONE { 0 } else { t.node(k).modified });
        for (half, t, k, other, at) in [(left, l, n.left, times[1], times[0]), (right, r, n.right, times[0], times[1])] {
            let area = half.shrink2(vec2(0.0, 1.0));
            if k == NONE {
                p.rect_filled(area, 2.0, if picked { mix(PLANE, SELECTED, 0.5) } else { PLANE });
                self.hole(p, i, half, x);
                continue;
            }
            if let Some(s) = tint {
                p.rect_filled(area, 2.0, mix(ground, color(s), 0.16));
            }
            let m = t.node(k);
            let (size_x, date_x) = columns(half);
            let x = half.left() + x;
            if expandable {
                arrow(p, pos2(x + 6.0, cy), self.open.contains(&i));
            }
            icon(p, pos2(x + 22.0, cy), m.is_dir());
            let room = size_x - 76.0 - (x + 34.0);
            let font = if is_dir { bold(13.5) } else { body(13.5) };
            text(p, pos2(x + 34.0, cy), Align2::LEFT_CENTER, t.name(k), font, INK, room);
            let right = |x: f32, s: &str, font, c| text(p, pos2(x, cy), Align2::RIGHT_CENTER, s, font, c, 118.0);
            if m.is_link() {
                right(size_x, "リンク", body(13.0), INK_DIM);
                continue;
            }
            right(size_x, &bytes(m.size), body(13.0), if state == Some(State::Same) { INK_DIM } else { INK });
            if m.is_dir() {
                right(date_x, &format!("{}ファイル", count(m.files as u64)), body(13.0), INK_DIM);
            } else if at > 0 {
                let new = both && newer(at, other) == Ordering::Greater;
                let w = right(date_x, &win::local_time(at), if new { bold(13.0) } else { body(13.0) }, if new { INK } else { INK_DIM });
                if new && half.width() > 480.0 {
                    right(date_x - w - 8.0, "新しい", bold(11.5), color(State::Differs));
                }
            }
        }

        let (s, c) = match state {
            Some(State::Same) => ("同じ".to_owned(), INK_DIM),
            // フォルダ自体は新しく(古く)、中身だけが移ってきた(いった)
            Some(State::Moved) if !both && expandable && !self.within_move(i) => {
                (if n.left == NONE { "移動先" } else { "移動元" }.into(), color(State::Moved))
            }
            Some(s) if !(both && is_dir && expandable) => (label(s).into(), color(s)),
            _ => {
                let same = n.counts[State::Same as usize];
                (format!("違い {}", count((n.counts.iter().sum::<u32>() - same) as u64)), INK)
            }
        };
        text(p, rect.center(), Align2::CENTER_CENTER, &s, bold(12.5), c, GUTTER - 6.0);

        let mut did = None;
        resp.context_menu(|ui| {
            let mut item = |ui: &mut Ui, s: &str, a: Did| {
                if ui.button(s).clicked() {
                    did = Some(a);
                    ui.close();
                }
            };
            let sides = [("左", l, n.left), ("右", r, n.right)].into_iter().filter(|s| s.2 != NONE);
            for (side, t, k) in sides.clone() {
                item(ui, &format!("{side}をエクスプローラーで開く"), Did::Ask(PanelCommand::Explorer(t.path(k), t.node(k).is_dir())));
            }
            for (side, t, k) in sides {
                item(ui, &format!("{side}のパスをコピー"), Did::Ask(PanelCommand::CopyPath(t.path(k))));
            }
            if let Some(&to) = d.partner.get(&i) {
                item(ui, "移動の相手を見る", Did::GoTo(to));
            }
        });
        did.or_else(|| {
            let at = resp.interact_pointer_pos()?;
            let on_arrow = [left, right].iter().any(|h| (h.left() + x - 6.0..h.left() + x + 16.0).contains(&at.x));
            if resp.clicked() && expandable && (on_arrow != resp.double_clicked()) {
                return Some(Did::Toggle(i));
            }
            if resp.double_clicked() && !is_dir {
                let (t, k) = if n.right == NONE || (n.left != NONE && at.x < rect.center().x) { (l, n.left) } else { (r, n.right) };
                return Some(Did::Ask(PanelCommand::Explorer(t.path(k), false)));
            }
            (resp.clicked() || resp.secondary_clicked()).then_some(Did::Select(i))
        })
    }

    /// 自分か、上のどれかのフォルダが、丸ごと移動しているか。
    fn within_move(&self, mut i: u32) -> bool {
        while i != NONE {
            if self.diff.partner.contains_key(&i) {
                return true;
            }
            i = self.diff.node(i).parent;
        }
        false
    }

    /// 片側にないところ。移動したものなら、どこにあるかを書く。
    fn hole(&self, p: &Painter, i: u32, half: Rect, x: f32) {
        let d = &self.diff;
        let at = pos2(half.left() + x + 16.0, half.center().y);
        let room = half.right() - at.x - 8.0;
        if let Some(&to) = d.partner.get(&i) {
            let s = format!("{} にあります", d.relative(to));
            text(p, at, Align2::LEFT_CENTER, &s, body(12.5), color(State::Moved), room);
            return;
        }
        // 中身の行でも「なし」と繰り返すとうるさいので、いちばん上だけに書く
        let parent = d.node(d.node(i).parent);
        if parent.left != NONE && parent.right != NONE {
            text(p, at, Align2::LEFT_CENTER, "なし", body(12.5), mix(PLANE, INK_DIM, 0.7), room);
        }
    }
}

enum Did {
    Select(u32),
    Toggle(u32),
    GoTo(u32),
    Ask(PanelCommand),
}

fn halves(r: Rect) -> [Rect; 2] {
    let w = (r.width() - GUTTER) / 2.0;
    [r.with_max_x(r.left() + w), r.with_min_x(r.right() - w)]
}
