mod browser;
mod cloud;
mod crypt;
mod format;
mod mcp;
mod names;
mod media;
mod fsops;
mod model;
mod tasks;
mod openers;
mod phone;
mod player;
mod playerview;
mod preview;
mod props;
mod slideshow;
mod theme;
mod usage;
mod vpn;
mod version;

use std::path::PathBuf;

use gpui::{
    px, size, App, AppContext, Application, Bounds, TitlebarOptions, WindowBounds, WindowOptions,
};

fn main() {
    let mut args = std::env::args().skip(1);
    if let Some(arg) = args.next() {
        if arg == "--help" || arg == "-h" {
            print_usage();
            return;
        }
        if arg == "--version" || arg == "-V" {
            println!("beefile {}", version::label());
            return;
        }
        if arg == "--mcp" {
            // stdout carries the protocol: nothing else may print there.
            mcp::serve();
            return;
        }
        if arg == "--run-plan" {
            let Some(id) = args.next() else {
                eprintln!("beefile --run-plan PLAN_ID");
                std::process::exit(2);
            };
            if let Err(err) = mcp::run_plan_cli(&id) {
                eprintln!("beefile: {err}");
                std::process::exit(1);
            }
            return;
        }
        if arg == "--import-phone" {
            if let Err(err) = phone::import_cli(args.next(), args.next()) {
                eprintln!("beefile: {err}");
                std::process::exit(1);
            }
            return;
        }
        let (cwd, select) = fsops::launch_target(Some(PathBuf::from(arg)));
        run(cwd, select);
        return;
    }
    let (cwd, select) = fsops::launch_target(None);
    run(cwd, select);
}

fn print_usage() {
    println!(
        "\
BeeFile {version}
A fast file manager for Omarchy.

Usage:
  beefile [PATH]
  beefile --mcp                 MCP server on stdio, for AI agents
  beefile --run-plan PLAN_ID    run an MCP import plan here, with progress
  beefile --import-phone [MEGA_FOLDER]
                                upload the new photos of a connected iPhone
  beefile --help

PATH is a directory, or a file (opens its folder and selects the file).
With no PATH, BeeFile opens the current directory.

Press ? in the window for keys. Scripts:
  scripts/dev.sh              debug build and run
  scripts/run.sh              release build and run
  scripts/test.sh             unit tests
  scripts/smoke.sh            build, launch on Wayland, expect it to stay open
  scripts/install-omarchy.sh  install the binary and enable the bar plugin",
        version = version::label()
    );
}

fn run(cwd: PathBuf, select: Option<String>) {
    Application::new().run(move |cx: &mut App| {
        browser::bind_keys(cx);
        cx.on_window_closed(|cx| {
            if cx.windows().is_empty() {
                cx.quit();
            }
        })
        .detach();

        let bounds = Bounds::centered(None, size(px(1120.), px(740.)), cx);
        let open = cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                titlebar: Some(TitlebarOptions {
                    title: Some(format!("BeeFile {}", version::label()).into()),
                    ..Default::default()
                }),
                app_id: Some("BeeFile".into()),
                window_min_size: Some(size(px(720.), px(420.))),
                ..Default::default()
            },
            |window, cx| cx.new(|cx| browser::Browser::new(cwd, select, window, cx)),
        );
        if let Err(err) = open {
            eprintln!("BeeFile failed to open a window: {err:#}");
            cx.quit();
            return;
        }
        cx.activate(true);
    });
}
