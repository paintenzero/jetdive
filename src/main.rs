mod agent;
mod app;
mod audio;
mod config;
mod cursor;
mod dexter;
mod h264;
mod history;
mod jetkvm;
mod keyboard;
mod keymap;
mod live;
mod mouse;
mod planner;
mod progress;
mod tavily;
mod usage;
mod video;

use anyhow::{anyhow, Context, Result};
use app::RemoteApp;
use config::Config;
use eframe::egui;
use jetkvm::Shared;
use std::path::PathBuf;
use std::sync::Arc;

fn print_help() {
    println!(
        "jetkvm-remote - basic JetKVM remote control client\n\
         \n\
         USAGE:\n\
         \tjetkvm-remote [--config PATH]\n\
         \n\
         OPTIONS:\n\
         \t-c, --config PATH   Path to the TOML config file (default: config.toml)\n\
         \t-V, --version       Show the application version\n\
         \t-h, --help          Show this help\n\
         \n\
         The config file sets the JetKVM URL, optional password and window options."
    );
}

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "jetkvm_remote=info".into()),
        )
        .init();

    let mut config_path = PathBuf::from("config.toml");
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-c" | "--config" => {
                config_path = args.next().context("--config needs a path")?.into();
            }
            "-V" | "--version" => {
                println!("jetkvm-remote {}", env!("CARGO_PKG_VERSION"));
                return Ok(());
            }
            "-h" | "--help" => {
                print_help();
                return Ok(());
            }
            other => {
                eprintln!("Unknown argument: {other}\n");
                print_help();
                std::process::exit(2);
            }
        }
    }

    let config = Config::load(&config_path)?;
    let history = history::History::open(&config.url)?;
    let shared = Arc::new(Shared::new());
    match history.volume() {
        Ok(Some(volume)) => shared.audio.set_volume(volume),
        Ok(None) => {}
        Err(e) => tracing::warn!("Could not restore JetKVM volume: {e}"),
    }
    let (input_tx, input_rx) = tokio::sync::mpsc::unbounded_channel();

    let native_options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title(&config.window_title)
            .with_inner_size([config.window_width as f32, config.window_height as f32])
            .with_min_inner_size([320.0, 240.0])
            // On Linux, keep Hyprland from using direct scanout on Mesa/V3D.
            .with_transparent(cfg!(target_os = "linux")),
        ..Default::default()
    };

    let title = config.window_title.clone();
    let worker_config = config.clone();
    let worker_shared = shared.clone();

    eframe::run_native(
        &title,
        native_options,
        Box::new(move |cc| {
            cc.egui_ctx.set_theme(egui::Theme::Dark);
            jetkvm::spawn_worker(
                worker_config,
                worker_shared.clone(),
                input_rx,
                cc.egui_ctx.clone(),
            );
            Ok(Box::new(RemoteApp::new(
                worker_shared,
                input_tx,
                config,
                history,
            )))
        }),
    )
    .map_err(|e| anyhow!("window error: {e}"))?;

    Ok(())
}
