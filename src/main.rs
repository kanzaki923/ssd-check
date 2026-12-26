//! SSDのどのフォルダが容量を使っているかをサクッと見るツール。
//! 見るだけで、ファイルの削除や変更をする機能は持たない。

mod cli;
mod fmt;
mod hints;
mod icon;
mod mft;
mod ntfs;
mod render;
mod report;
mod scan;
mod tree;
mod treemap;
mod ui;
mod walk;
mod win;

use std::process::ExitCode;

use cli::Command;
use eframe::egui;

fn main() -> ExitCode {
    win::harden();
    let args: Vec<String> = std::env::args_os().skip(1).map(|a| a.to_string_lossy().into()).collect();
    match cli::parse(&args) {
        Ok(Command::Help) => cli::print(cli::HELP),
        Ok(Command::Version) => cli::print(&format!("{}\n", cli::VERSION)),
        Ok(Command::Run(job)) => return cli::run(job),
        Ok(Command::Open { target, elevate }) => return open_window(target, elevate),
        Err(e) => {
            cli::complain(&format!("{e}\n使い方は ssd-check --help で見られます\n"));
            return ExitCode::from(2);
        }
    }
    ExitCode::SUCCESS
}

fn open_window(target: Option<cli::Target>, elevate: bool) -> ExitCode {
    // MFTを読むには管理者権限がいる。断られたら、そのまま遅い方法で動く
    let elevated = win::is_elevated();
    if !elevated && elevate && win::relaunch_elevated() {
        return ExitCode::SUCCESS;
    }
    win::close_own_console();
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1440.0, 860.0])
            .with_min_inner_size([900.0, 520.0])
            .with_icon(window_icon()),
        ..Default::default()
    };
    let app = Box::new(move |cc: &eframe::CreationContext<'_>| {
        Ok(Box::new(ui::App::new(cc, elevated, target)) as Box<dyn eframe::App>)
    });
    let run = std::panic::AssertUnwindSafe(|| eframe::run_native("SSDチェック", options, app));
    let why = match std::panic::catch_unwind(run) {
        Ok(Ok(())) => return ExitCode::SUCCESS,
        Ok(Err(e)) => format!(
            "画面を開けませんでした。\n\n{e}\n\n\
             画面の表示にはOpenGL 2.0以上が必要です。\n\
             コマンドなら、画面を使わずに調べられます:\n    ssd-check C --image .\n"
        ),
        Err(_) => "予期しないエラーが起きたため、終了します。\n".into(),
    };
    // ダブルクリックで開いた場合、文字を出しても誰にも見えない
    if win::has_console() { cli::complain(&why) } else { win::message_box("SSDチェック", &why) }
    ExitCode::FAILURE
}

fn window_icon() -> egui::IconData {
    const N: u32 = 64;
    egui::IconData { rgba: icon::draw(N), width: N, height: N }
}
