#![windows_subsystem = "windows"]

mod config;
mod engine;
mod log;
mod probe;
mod tray;
mod ui;
mod update;
mod win;
mod wmi;

use std::env;
use std::process;

const WINDOW_TITLE: &str = "omenfan — HP 风扇控制";

fn main() {
    let args: Vec<String> = env::args().collect();

    if args.iter().any(|a| a == "--probe") {
        process::exit(probe::run(&args));
    }

    let demo = args.iter().any(|a| a == "--demo");
    log::line(&format!(
        "启动 pid={} demo={} args={:?}",
        process::id(),
        demo,
        &args[1..]
    ));

    if !demo && !win::is_admin() {
        // 普通权限启动：用 UAC 重新拉起自己
        if win::relaunch_elevated() {
            process::exit(0);
        }
        win::error_box(
            WINDOW_TITLE,
            "需要管理员权限才能控制风扇。\n请在 UAC 提示里点「是」后重试。",
        );
        process::exit(1);
    }

    let _instance = match win::acquire_single_instance(WINDOW_TITLE, demo) {
        Some(i) => i,
        None => process::exit(0),
    };

    ui::run(engine::spawn(demo), WINDOW_TITLE, demo);
}
