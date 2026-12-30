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
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--window") {
        let mut view = None;
        let mut host = None;
        let mut it = args.iter();
        while let Some(a) = it.next() {
            if a == "--view" {
                view = it.next().cloned();
            } else if let Some(v) = a.strip_prefix("--view=") {
                view = Some(v.to_string());
            } else if a == "--host" {
                host = it.next().cloned();
            } else if let Some(h) = a.strip_prefix("--host=") {
                host = Some(h.to_string());
            }
        }
        return crate::window::main(view, host);
    }
    let app = boot::application("io.github.nathanielinman.Roundhouse");
    boot::on_activate_once(&app, |app| {
        if !bar_anchor::drawer::layer_shell_available() {
            eprintln!("rh-board: no wlr-layer-shell here; the drawer is a plain window");
        }
        let (tx, rx) = async_channel::unbounded::<Msg>();
        // Start connecting to the daemon before GTK builds all widgets.
        let link_tx = tx.clone();
        link::follow(
            "rh-board",
            subscribe,
            |line| serde_json::from_str::<Event>(line).ok(),
            move |l| link_tx.send_blocking(Msg::Link(l)).is_ok(),
        );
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
        glib::spawn_future_local(async move {
            let _keep = (drawers, config);
            let mut pending: Vec<Msg> = Vec::new();
            while let Ok(first) = rx.recv().await {
                pending.push(first);
                while let Ok(next) = rx.try_recv() {
                    let coalesce = match (pending.last(), &next) {
                        (
                            Some(Msg::Link(link::Link::Event(Event::Snapshot { .. }))),
                            Msg::Link(link::Link::Event(Event::Snapshot { .. })),
                        ) => true,
                        (
                            Some(Msg::Link(link::Link::Event(Event::RemoteSnapshot {
                                host: prev,
                                ..
                            }))),
                            Msg::Link(link::Link::Event(Event::RemoteSnapshot { host, .. })),
                        ) => prev == host,
                        _ => false,
                    };
                    if coalesce {
                        *pending.last_mut().unwrap() = next;
                    } else {
                        pending.push(next);
                    }
                }
                for msg in pending.drain(..) {
                    board.handle(msg);
                }
            }
        });
    });
    app.run_with_args::<&str>(&[])
}
