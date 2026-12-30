//! 重複の片づけの画面。どれを消すかの印と、最後の確認と、結果。
//!
//! 印は、人が選ぶまで1つもつけない。どのまとまりでも、消せる場所のものが最低1つは残るようにする。

use std::cell::RefCell;

use super::*;
use crate::dupes::Group;
use crate::folder::Folder;
use crate::remove::{Bin, Outcome, Pair, RealBin, Rules, Surroundings, need, refusal_now};

/// 片づけに使う道具。テストでは作り物に差し替える。
#[derive(Clone)]
pub struct Gear {
    pub rules: Arc<dyn Fn() -> Option<Rules> + Send + Sync>,
    pub bin: Arc<dyn Fn() -> Box<dyn Bin> + Send + Sync>,
    /// ファイルの今の状態からみた、消せない理由。
    pub now: fn(&str) -> Option<&'static str>,
    /// 置いてある場所の今の状態からみた、消せない理由。
    pub place: fn(&Rules, &str) -> Option<&'static str>,
}

impl Default for Gear {
    fn default() -> Self {
        Self { rules: Arc::new(Rules::load), bin: Arc::new(|| Box::new(RealBin::new())), now: refusal_now, place: Rules::place_refusal }
    }
}

/// 消す印と、消してはいけないものの見分け。
pub struct Marks {
    pub set: HashSet<u32>,
    rules: Option<(Rules, Surroundings)>,
    now: fn(&str) -> Option<&'static str>,
    place: fn(&Rules, &str) -> Option<&'static str>,
    /// 同じフォルダのファイルなら答えも同じなので、1回だけ聞く。
    places: RefCell<HashMap<u32, Option<&'static str>>>,
    refusals: RefCell<HashMap<u32, Option<&'static str>>>,
}

impl Marks {
    pub fn new(folder: &Folder, gear: &Gear) -> Self {
        Self {
            set: HashSet::new(),
            rules: (gear.rules)().map(|r| {
                let around = Surroundings::new(folder, &r);
                (r, around)
            }),
            now: gear.now,
            place: gear.place,
            places: RefCell::default(),
            refusals: RefCell::default(),
        }
    }

    /// 消せない理由。消せるなら None。
    pub fn refusal(&self, f: &Folder, g: &Group, k: usize) -> Option<&'static str> {
        let node = g.copies[k].node;
        if let Some(&known) = self.refusals.borrow().get(&node) {
            return known;
        }
        let why = self.look(f, g, k);
        self.refusals.borrow_mut().insert(node, why);
        why
    }

    fn look(&self, f: &Folder, g: &Group, k: usize) -> Option<&'static str> {
        let (t, c) = (&f.tree, &g.copies[k]);
        let Some((rules, around)) = &self.rules else { return Some("大事な場所を確かめられない") };
        if c.links > 1 {
            return Some("ハードリンク（消しても空かない）");
        }
        let real = f.real_path(c.node);
        if let Some(why) = rules.refusal(&real, g.is_dir).or_else(|| around.refusal(f, rules, c.node)) {
            return Some(why);
        }
        if g.is_dir {
            let mut stack = vec![c.node];
            while let Some(i) = stack.pop() {
                for &c in t.children(i) {
                    if rules.refusal(&f.real_path(c), t.node(c).is_dir()).is_some() {
                        return Some("中に、消せないものがある");
                    }
                    stack.push(c);
                }
            }
        }
        let place = if g.is_dir { c.node } else { t.node(c.node).parent };
        (self.now)(&real).or_else(|| *self.places.borrow_mut().entry(place).or_insert_with(|| (self.place)(rules, &real)))
    }

    /// 消せるが、必要なものかもしれない理由。あれば、まとめて印をつけるときは避ける。
    pub fn doubt(&self, f: &Folder, node: u32) -> Option<&'static str> {
        let (rules, around) = self.rules.as_ref()?;
        around.doubt(f, rules, node)
    }

    pub fn any(&self, g: &Group) -> bool {
        g.copies.iter().any(|c| self.set.contains(&c.node))
    }

    /// 消せる場所にあって、印のついていないもの。
    fn staying(&self, f: &Folder, g: &Group) -> Vec<usize> {
        (0..g.copies.len()).filter(|&k| !self.set.contains(&g.copies[k].node) && self.refusal(f, g, k).is_none()).collect()
    }

    /// 印をつけ外しする。つけられないときは、その理由。
    pub fn toggle(&mut self, f: &Folder, g: &Group, k: usize) -> Result<(), String> {
        let node = g.copies[k].node;
        if self.set.remove(&node) {
            return Ok(());
        }
        if let Some(why) = self.refusal(f, g, k) {
            return Err(format!("これは消せません: {why}"));
        }
        if self.staying(f, g).len() < 2 {
            let others = g.copies.len() > 1 && !self.any(g);
            return Err(if others {
                "消せる場所にあるのは、これ1つだけです。アプリなどが管理しているものだけを残すと、あとで一緒に消えるおそれがあるので、残します"
            } else {
                "1つは必ず残します"
            }
            .into());
        }
        self.set.insert(node);
        Ok(())
    }

    /// 1つだけ残して、ほかに印をつける。
    pub fn pick(&mut self, f: &Folder, g: &Group) -> Result<(), String> {
        let chosen = self.choose(f, g)?;
        self.set.extend(chosen);
        Ok(())
    }

    /// 1つだけ残すとしたら、どれを消すか。
    fn choose(&self, f: &Folder, g: &Group) -> Result<Vec<u32>, String> {
        let t = &f.tree;
        let free = self.staying(f, g);
        // いちばん古いもの。日時で決まらなければ、「(1)」や「コピー」のつかない短い名前のもの。
        // ただし、いつか一緒に消えそうな場所(プロジェクトの出力先や一時フォルダなど)のものは、残す1つにしない
        let keep = free.iter().copied().min_by_key(|&k| {
            let c = &g.copies[k];
            (self.doubt(f, c.node).is_some(), c.created, t.name(c.node).chars().count())
        });
        let rest: Vec<u32> = free.iter().filter(|&&k| Some(k) != keep).map(|&k| g.copies[k].node).collect();
        if rest.is_empty() {
            return Err("このまとまりには、消してよいものが見つかりません（理由は、それぞれの行の右に出ています）".into());
        }
        let safe: Vec<u32> = rest.into_iter().filter(|&n| self.doubt(f, n).is_none()).collect();
        if safe.is_empty() {
            return Err("プロジェクトやプログラム、控えなどの場所にあるので、必要なものかもしれません。消してよいものを、1つずつ選んでください".into());
        }
        Ok(safe)
    }

    /// 印から、残すものと消すものの組を作る。
    pub fn pairs(&self, f: &Folder, groups: &[Group]) -> Result<Vec<Pair>, String> {
        let t = &f.tree;
        let (mut pairs, mut kept) = (Vec::new(), HashSet::new());
        for g in groups.iter().filter(|g| self.any(g)) {
            let staying = self.staying(f, g);
            let Some(&first) = staying.iter().min_by_key(|&&k| self.doubt(f, g.copies[k].node).is_some()) else { return Err("残すものがないまとまりがあります".into()) };
            kept.extend(g.copies.iter().map(|c| c.node).filter(|n| !self.set.contains(n)));
            let gone = g.copies.iter().map(|c| c.node).filter(|n| self.set.contains(n));
            pairs.extend(gone.map(|remove| Pair { keep: g.copies[first].node, remove }));
        }
        // あるまとまりで「残す」としたものが、別のまとまりで消すフォルダに入っている、といった食い違い
        let above = |mut i: u32, sets: &[&HashSet<u32>]| {
            i = t.node(i).parent;
            while i != NONE {
                if sets.iter().any(|s| s.contains(&i)) {
                    return true;
                }
                i = t.node(i).parent;
            }
            false
        };
        for &n in &kept {
            if self.set.contains(&n) || above(n, &[&self.set]) {
                return Err(format!("「{}」は残すことになっていますが、消すフォルダの中にあります。印を見直してください", t.relative(n)));
            }
        }
        for &n in &self.set {
            if above(n, &[&self.set, &kept]) {
                return Err(format!("「{}」は、残すか消すかを別に決めたフォルダの中にあります。どちらかの印を外してください", t.relative(n)));
            }
        }
        Ok(pairs)
    }
}

/// 全部のまとまりから、まとめて選ぶ。数が多いと時間がかかるので、画面を描く合間に少しずつ進める。
///
/// 1つずつ選ぶときと同じ決まりに加えて、ほかのまとまりと食い違うもの、ごみ箱に入りきらないもの、
/// 小さいもの(何かの部品のことが多く、片づけても空きはほとんど増えない)は選ばない。
pub struct Gather {
    at: usize,
    /// 1つがこれより小さければ選ばない。
    least: u64,
    /// ごみ箱の空きの残り。
    room: u64,
    kept: HashSet<u32>,
    /// 残すものの上にあるフォルダと、消すものの上にあるフォルダ。
    over_kept: HashSet<u32>,
    over_set: HashSet<u32>,
    chosen: u64,
    small: u64,
    skipped: u64,
    too_big: u64,
}

impl Gather {
    pub fn new(room: u64) -> Self {
        // ほかのものが捨てられることもあるので、少し空けておく
        let room = room / 20 * 19;
        let none = HashSet::new;
        Self { at: 0, least: 1 << 20, room, kept: none(), over_kept: none(), over_set: none(), chosen: 0, small: 0, skipped: 0, too_big: 0 }
    }

    /// `time` だけ進める。終わったら true。
    pub fn step(&mut self, f: &Folder, groups: &[Group], marks: &mut Marks, time: Duration) -> bool {
        let since = Instant::now();
        while let Some(g) = groups.get(self.at) {
            self.at += 1;
            self.add(f, g, marks);
            if since.elapsed() > time {
                return false;
            }
        }
        true
    }

    fn add(&mut self, f: &Folder, g: &Group, marks: &mut Marks) {
        if g.size < self.least {
            self.small += 1;
            return;
        }
        let t = &f.tree;
        let up = |n: u32| std::iter::successors(Some(t.node(n).parent), |&i| (i != NONE).then(|| t.node(i).parent)).take_while(|&i| i != NONE);
        let Ok(gone) = marks.choose(f, g) else {
            self.skipped += 1;
            return;
        };
        let gone: HashSet<u32> = gone.into_iter().collect();
        let kept: HashSet<u32> = g.copies.iter().map(|c| c.node).filter(|n| !gone.contains(n)).collect();
        // Marks::pairs が断る組み合わせを、ここで避ける
        let removed = |n: &u32| marks.set.contains(n) || gone.contains(n);
        let stays = |n: &u32| self.kept.contains(n) || kept.contains(n);
        let clash = kept.iter().any(|n| marks.set.contains(n) || self.over_set.contains(n) || up(*n).any(|i| removed(&i)))
            || gone.iter().any(|n| {
                self.kept.contains(n) || self.over_kept.contains(n) || self.over_set.contains(n) || up(*n).any(|i| removed(&i) || stays(&i))
            });
        if clash {
            self.skipped += 1;
            return;
        }
        let (files, size) = amount(t, gone.iter().copied());
        // フォルダは、空になったあとでもう1つ分いる
        let Some(room) = self.room.checked_sub(need(files + gone.len() as u64, size)) else {
            self.too_big += 1;
            return;
        };
        self.room = room;
        self.chosen += 1;
        self.over_kept.extend(kept.iter().flat_map(|&n| up(n)));
        self.over_set.extend(gone.iter().flat_map(|&n| up(n)));
        self.kept.extend(kept);
        marks.set.extend(gone);
    }

    /// (うまくいったか, 結果の説明)。
    pub fn summary(&self) -> (bool, String) {
        let mut s = match self.chosen {
            0 => "まとめて選べるものはありませんでした".to_owned(),
            n => format!("{}組に印をつけました。まだ消えていません", count(n)),
        };
        let left = [("1MB未満", self.small), ("消せないか、必要かもしれない", self.skipped), ("ごみ箱に入りきらない", self.too_big)];
        let left: Vec<String> = left.iter().filter(|l| l.1 > 0).map(|(why, n)| format!("{why} {}組", count(*n))).collect();
        if !left.is_empty() {
            s += &format!("。選ばなかったもの: {}", left.join("、"));
        }
        (self.chosen > 0, s)
    }
}

/// (ファイルの数, 大きさ)。
pub fn amount(t: &Tree, nodes: impl Iterator<Item = u32>) -> (u64, u64) {
    nodes.fold((0, 0), |(n, size), i| (n + if t.node(i).is_dir() { t.node(i).files as u64 } else { 1 }, size + t.node(i).size))
}

/// 画面の上に重ねて出すもの。出ている間は、ほかの操作を受けつけない。
pub enum Dialog {
    Gather(Gather),
    Ask { pairs: Vec<Pair>, since: Instant },
    Working(Job),
    Done(Outcome),
}

pub enum Answer {
    Close,
    Go(Vec<Pair>),
    OpenBin,
}

impl Dialog {
    pub fn show(&self, ctx: &egui::Context, f: &Folder, marks: &Marks) -> Option<Answer> {
        let frame = egui::Frame::new().fill(HOVER).stroke(Stroke::new(1.0_f32, TRACK)).corner_radius(8.0).inner_margin(egui::Margin::same(18));
        let shown = egui::Modal::new(egui::Id::new("sweep")).frame(frame).backdrop_color(Color32::from_black_alpha(170)).show(ctx, |ui| {
            let room = ctx.content_rect().size();
            ui.set_width((room.x - 80.0).min(720.0));
            ui.spacing_mut().item_spacing.y = 6.0;
            match self {
                Self::Gather(g) => {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label(RichText::new(format!("消してよいものを選んでいます… {}組め", count(g.at as u64))).font(bold(15.0)).color(INK));
                    });
                    ui.button("やめる").clicked().then_some(Answer::Close)
                }
                Self::Ask { pairs, since } => ask(ui, f, marks, pairs, *since, room.y * 0.45),
                Self::Working((p, since)) => {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label(RichText::new(format!("1つずつ中身を確かめながら、ごみ箱へ移しています… {}", p.describe())).font(bold(15.0)).color(INK));
                    });
                    ui.label(RichText::new(format!("{:.0}秒", since.elapsed().as_secs_f32())).color(INK_DIM));
                    let stopping = p.is_cancelled();
                    let text = if stopping { "止めています…" } else { "ここでやめる" };
                    ui.add_enabled(!stopping, egui::Button::new(text)).on_hover_text("移し終えたものは、そのままごみ箱に残ります").clicked().then(|| p.cancel());
                    None
                }
                Self::Done(o) => done(ui, o, room.y * 0.4),
            }
        });
        shown.inner
    }
}

fn ask(ui: &mut Ui, f: &Folder, marks: &Marks, pairs: &[Pair], since: Instant, height: f32) -> Option<Answer> {
    let t = &f.tree;
    let (files, size) = amount(t, pairs.iter().map(|p| p.remove));
    ui.label(RichText::new(format!("{}ファイル（{}）をごみ箱へ移します", count(files), bytes(size))).font(bold(17.0)).color(INK));
    ui.label(RichText::new("移す直前に、残すほうと中身を最後までくらべ直します。少しでも違えば移しません").color(INK_DIM));
    // 残すもの、消すもの、の順に並べる
    let mut rows: Vec<(bool, u32)> = Vec::new();
    let mut last = None;
    for p in pairs {
        if last.replace(p.keep) != Some(p.keep) {
            rows.push((true, p.keep));
        }
        rows.push((false, p.remove));
    }
    egui::Frame::new().fill(PLANE).corner_radius(4.0).inner_margin(egui::Margin::symmetric(8, 6)).show(ui, |ui| {
        ui.spacing_mut().item_spacing.y = 0.0;
        ScrollArea::vertical().max_height(height).auto_shrink([false, true]).show_rows(ui, 21.0, rows.len(), |ui, range| {
            for &(keep, node) in &rows[range] {
                let (r, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 21.0), Sense::hover());
                let (p, y) = (ui.painter(), r.center().y);
                let (what, color) = if keep { ("残す", GOOD) } else { ("消す", CRITICAL) };
                text(p, pos2(r.left(), y), Align2::LEFT_CENTER, what, bold(12.5), color, 40.0);
                let name = format!("{}{}", t.name(node), if t.node(node).is_dir() { "\\（中のもの全部）" } else { "" });
                let folder = t.relative(node);
                let folder = &folder[..folder.len() - t.name(node).len()];
                // 似た名前のものを取り違えないように、狭くても名前は必ず見せる
                path_text(p, pos2(r.left() + 40.0, y), folder, &name, 13.0, r.width() - 44.0);
                resp.on_hover_text(t.path(node));
            }
        });
    });
    let doubts = pairs.iter().filter(|p| marks.doubt(f, p.remove).is_some()).count();
    if doubts > 0 {
        let s = format!("⚠ プロジェクトやプログラム、控えなどの場所のものが {doubts}件あります。必要なものでないか、もう一度見てください");
        ui.label(RichText::new(s).color(WARNING));
    }
    if pairs.iter().any(|p| marks.doubt(f, p.keep).is_some() && marks.doubt(f, p.remove).is_none()) {
        let s = "⚠ 残すほうが、プロジェクトの出力先や一時フォルダなど、あとで消えるかもしれない場所にあるものがあります";
        ui.label(RichText::new(s).color(WARNING));
    }
    ui.label(RichText::new("まちがえても、ごみ箱から元に戻せます。空き容量が増えるのは、ごみ箱を空にしたあとです").color(INK_DIM));
    if files > 500 {
        ui.label(RichText::new("数が多いので、数分以上かかることがあります。途中でやめられます").color(INK_DIM));
    }
    ui.add_space(4.0);
    let mut answer = None;
    ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
        // 前の画面でのクリックの勢いで押してしまわないように、出てすぐは押せない
        let ready = since.elapsed() > Duration::from_millis(600);
        if !ready {
            ui.ctx().request_repaint_after(Duration::from_millis(100));
        }
        let go = egui::Button::new(RichText::new("ごみ箱へ移す").font(bold(13.5)).color(Color32::WHITE)).fill(CRITICAL).min_size(vec2(110.0, 28.0));
        if ui.add_enabled(ready, go).clicked() {
            answer = Some(Answer::Go(pairs.to_vec()));
        }
        if ui.add(egui::Button::new("やめる").min_size(vec2(90.0, 28.0))).clicked() {
            answer = Some(Answer::Close);
        }
    });
    answer
}

fn done(ui: &mut Ui, o: &Outcome, height: f32) -> Option<Answer> {
    if let Some(alarm) = &o.alarm {
        ui.label(RichText::new("⚠ 想定外のことが起きたので、止めました").font(bold(17.0)).color(CRITICAL));
        ui.label(RichText::new(alarm).color(INK));
    }
    if o.files > 0 {
        ui.label(RichText::new(format!("✓ {}ファイル（{}）をごみ箱へ移しました", count(o.files as u64), bytes(o.size))).font(bold(17.0)).color(INK));
        ui.label(RichText::new("元に戻したいときは、ごみ箱で右クリックして「元に戻す」。空き容量が増えるのは、ごみ箱を空にしたあとです").color(INK_DIM));
    } else if o.alarm.is_none() {
        ui.label(RichText::new("何も移していません").font(bold(17.0)).color(INK));
    }
    if o.cancelled {
        ui.label(RichText::new("途中でやめました。残りには触っていません").color(INK));
    }
    if !o.left.is_empty() {
        ui.add_space(4.0);
        ui.label(RichText::new(format!("安全のため残したもの {}件", count(o.left.len() as u64))).font(bold(13.5)).color(WARNING));
        ScrollArea::vertical().max_height(height).auto_shrink([false, true]).show(ui, |ui| {
            for (path, why) in o.left.iter().take(200) {
                ui.label(RichText::new(path).color(INK));
                ui.label(RichText::new(format!("　{why}")).color(INK_DIM));
            }
            if o.left.len() > 200 {
                ui.label(RichText::new(format!("ほか {}件", count(o.left.len() as u64 - 200))).color(INK_DIM));
            }
        });
    }
    ui.add_space(4.0);
    let mut answer = None;
    ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
        if ui.add(egui::Button::new("閉じる").min_size(vec2(90.0, 28.0))).clicked() {
            answer = Some(Answer::Close);
        }
        if o.files > 0 && ui.add(egui::Button::new("ごみ箱を開く").min_size(vec2(110.0, 28.0))).clicked() {
            answer = Some(Answer::OpenBin);
        }
    });
    answer
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::folder::tests::Temp;
    use crate::remove::tests::{FakeBin, rules};
    use std::collections::BTreeSet;

    fn contents(dir: &Path, out: &mut BTreeSet<Vec<u8>>) -> usize {
        let mut n = 0;
        for e in std::fs::read_dir(dir).unwrap().flatten() {
            if e.path().is_dir() {
                n += contents(&e.path(), out);
            } else {
                out.insert(std::fs::read(e.path()).unwrap());
                n += 1;
            }
        }
        n
    }

    /// いちばん古くても、いつか一緒に消えそうな場所のものを、残す1つにはしない。
    #[test]
    fn keeps_the_copy_in_a_lasting_place() {
        let t = Temp::new("lasting");
        let movie = vec![5; 1_200_000];
        t.put("企画/package.json", "{}");
        t.put("企画/out/映像.mp4", &movie);
        t.put("企画/写真/1.jpg", vec![6; 700_000]);
        t.put("企画/写真/2.jpg", vec![7; 700_000]);
        std::thread::sleep(Duration::from_millis(1100));
        t.put("動画/映像.mp4", &movie);
        t.put("長い名前の写真/1.jpg", vec![6; 700_000]);
        t.put("長い名前の写真/2.jpg", vec![7; 700_000]);
        std::thread::sleep(Duration::from_millis(1100));
        t.put("動画2/映像.mp4", &movie);
        t.put("写真/1.jpg", vec![6; 700_000]);
        t.put("写真/2.jpg", vec![7; 700_000]);
        let r = t.0.clone();
        let gear = Gear { rules: Arc::new(move || Some(rules(&r))), ..Default::default() };
        let f = Folder::scan(&t.path(""), true, &Progress::default()).unwrap();
        let report = crate::dupes::search(&f, &Progress::default(), &|_| {});
        let mut marks = Marks::new(&f, &gear);
        let mut g = Gather::new(u64::MAX);
        while !g.step(&f, &report.groups, &mut marks, Duration::ZERO) {}
        let pairs = marks.pairs(&f, &report.groups).unwrap();
        let mut names: Vec<_> = pairs.iter().map(|p| (f.tree.relative(p.keep), f.tree.relative(p.remove))).collect();
        names.sort();
        // フォルダも、名前の短いほうではなく、古いほうを残す
        let want = [(r"動画\映像.mp4", r"動画2\映像.mp4"), ("長い名前の写真", "写真")];
        assert_eq!(names, want.map(|(a, b)| (a.to_owned(), b.to_owned())));
    }

    /// でたらめに作ったフォルダを、まとめて片づける。どの中身も、必ず1つは残ること。
    #[test]
    fn every_content_survives_gathering() {
        let mut seed = 20_261_231u64;
        let mut roll = |n: u64| {
            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
            (seed >> 33) % n
        };
        let (mut cleared, mut skipped) = (0, 0);
        for round in 0..15 {
            let t = Temp::new(&format!("gather-{round}"));
            // 中身も名前も種類を少なくして、フォルダごとの重複や入れ子の重複がたくさんできるようにする
            for _ in 0..70 {
                let depth = roll(4);
                let mut path = String::new();
                for _ in 0..depth {
                    path += &format!("{}/", ["あ", "い", "う"][roll(3) as usize]);
                }
                path += ["1.jpg", "2.jpg", "3.txt"][roll(3) as usize];
                let kind = roll(4);
                t.put(&path, vec![kind as u8; 3000 + kind as usize * 1000]);
            }
            let mut before = BTreeSet::new();
            contents(&t.0, &mut before);
            let (r, d) = (t.0.clone(), t.0.clone());
            let gear = Gear { rules: Arc::new(move || Some(rules(&r))), bin: Arc::new(move || Box::new(FakeBin::new(&d))), ..Default::default() };
            for _ in 0..4 {
                let f = Folder::scan(&t.path(""), true, &Progress::default()).unwrap();
                let report = crate::dupes::search(&f, &Progress::default(), &|_| {});
                let mut marks = Marks::new(&f, &gear);
                let mut g = Gather::new(u64::MAX);
                g.least = 0;
                while !g.step(&f, &report.groups, &mut marks, Duration::ZERO) {}
                let pairs = marks.pairs(&f, &report.groups).expect("選んだものどうしが食い違わない");
                if pairs.is_empty() {
                    break;
                }
                let o = crate::remove::run(&f, &pairs, &rules(&t.0), &*(gear.bin)(), &Progress::default());
                assert!(o.alarm.is_none() && o.left.is_empty(), "{o:?}");
                (cleared, skipped) = (cleared + o.files, skipped + g.skipped);
                let mut after = BTreeSet::new();
                contents(&t.0, &mut after);
                assert_eq!(before, after, "消えてしまった中身がある");
            }
            assert_eq!(contents(&t.0, &mut BTreeSet::new()), before.len(), "繰り返せば、最後は1つずつになる");
        }
        assert!(cleared > 100 && skipped > 0, "片づけた {cleared}、食い違いで飛ばした {skipped}");
    }
}
