//! Startup: the daemon subscription, and a watch on the config. The
//! stylesheets reload themselves (`bar_anchor::look`).

use crate::drawer::{Board, Msg};
use bar_anchor::{boot, link};
use gtk::glib;
use gtk::prelude::*;
use rh_core::protocol::{Event, SubKind};
use std::io::{BufRead, BufReader};

/// Subscribes to the daemon. Through rh-core rather than
/// `link::connect_unix`, which would skip its check that the runtime
/// directory is the user's own (mode 0700).
fn subscribe() -> std::io::Result<Box<dyn BufRead + Send>> {
    let s =
        rh_core::protocol::subscribe_raw_stream(SubKind::Board).map_err(std::io::Error::other)?;
    Ok(Box::new(BufReader::new(s)))
}

pub fn main() -> glib::ExitCode {
    if boot::version_flag("rh-board", env!("CARGO_PKG_VERSION")) {
        return glib::ExitCode::SUCCESS;
    }
    let app = boot::application("io.github.nathanielinman.Roundhouse");
    boot::on_activate_once(&app, |app| {
        if !bar_anchor::drawer::layer_shell_available() {
            eprintln!("rh-board: no wlr-layer-shell here; the drawer is a plain window");
        }
        let (tx, rx) = async_channel::unbounded::<Msg>();
        let board = Board::new(app);
        board.enable_idle_exit(app, std::time::Duration::from_secs(600));
        // One drawer open at a time across the apps: another app's drawer
        // opening closes this one; ignore notifications while hidden.
        let drawers = boot::join_drawers_when("roundhouse", board.open_flag(), &tx, || {
            Msg::OtherDrawerOpened
        });
        {
            let (board, app) = (board.clone(), app.clone());
            boot::on_terminate(move || board.quit(&app));
        }
        let config = {
            let tx = tx.clone();
            boot::watch_files([rh_core::paths::config_file()], move || {
                let _ = tx.send_blocking(Msg::Config);
            })
        };
        link::follow(
            "rh-board",
            subscribe,
            |line| serde_json::from_str::<Event>(line).ok(),
            move |l| tx.send_blocking(Msg::Link(l)).is_ok(),
        );
        boot::run_loop(rx, (drawers, config), move |msg| board.handle(msg));
    });
    app.run_with_args::<&str>(&[])
}
