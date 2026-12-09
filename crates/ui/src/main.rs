//! EchoFiles — a fast, Omarchy-native file manager.
//!
//! Flags: `echofiles [FOLDER]`, `--settings` (open Settings), `--background` (start with no
//! window; used at login), `--sync-agent-skill` (apply the saved Settings switch).
//!
//! Environment:
//! - `ECHOFILES_TIMING=1` prints startup and listing timings.
//! - `ECHOFILES_BENCH=<dir>` opens `dir`, scrolls it for 600 frames and prints frame times.
//! - `ECHOFILES_NO_FONT_PREWARM=1` restores Iced's synchronous font loading (for measurements).
//! - `WGPU_POWER_PREF`, `WGPU_BACKEND`, `VK_LOADER_DRIVERS_SELECT` override `gpu::configure`.

mod actions;
mod app;
mod app_index;
mod app_search;
mod cloud;
mod cloud_index;
mod cloud_live;
mod cloud_settings;
mod codec;
mod columns;
mod connect;
mod drives;
mod file_list;
mod file_list_shader;
mod folders;
mod gpu;
mod indexer;
mod jpeg;
mod keys;
mod kinds;
mod network;
mod overlay;
mod pane;
mod phone;
mod phone_link;
mod phone_view;
mod preview;
mod remote;
mod scribe;
mod search;
mod settings;
mod style;
mod system;
mod thumbs;
mod tools;
mod view;
mod widgets;

use std::sync::OnceLock;
use std::time::Instant;

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

static START: OnceLock<Instant> = OnceLock::new();

pub fn since_start_ms() -> f64 {
    START.get().map_or(0.0, |s| s.elapsed().as_secs_f64() * 1000.0)
}

fn main() -> iced::Result {
    START.get_or_init(Instant::now);
    // The search index crawl runs in a child process (indexer::build_all).
    if std::env::args_os().nth(1).is_some_and(|a| a == "--index-worker") {
        std::process::exit(if indexer::worker_main() == std::process::ExitCode::SUCCESS { 0 } else { 1 });
    }
    // Integrated GPU, Vulkan, and on hybrid laptops no NVIDIA driver load (see gpu.rs).
    // SAFETY: still single-threaded; nothing else reads the environment yet.
    unsafe { gpu::configure() };

    // One EchoFiles: a second launch hands its request to the running one and exits.
    let args: Vec<String> = std::env::args_os().skip(1).map(|a| a.to_string_lossy().into_owned()).collect();
    if args.iter().any(|a| a == "--sync-agent-skill") {
        if let Err(e) = system::sync_skill_from_settings() {
            eprintln!("{e}");
            std::process::exit(1);
        }
        return Ok(());
    }
    let mut owns_socket = false;
    if std::env::var_os("ECHOFILES_BENCH").is_none() {
        let request = if args.iter().any(|a| a == "--settings") {
            system::Request::Settings
        } else {
            std::env::args_os()
                .skip(1)
                .find(|a| !a.as_encoded_bytes().starts_with(b"--"))
                .map(|a| system::request_for_os(&a))
                .unwrap_or(system::Request::Open(None))
        };
        if system::forward_to_running(&request) {
            return Ok(());
        }
        owns_socket = system::listen();
        if !owns_socket {
            for _ in 0..20 {
                if system::forward_to_running(&request) {
                    return Ok(());
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            eprintln!(
                "EchoFiles couldn't start: another copy holds its lock, or it couldn't listen on {} (check that folder is private and writable)",
                ef_config::socket_path().display()
            );
            return Ok(());
        }
        // Answer `ef` from here: settings, index maps and threads stay loaded.
        ef_index::cli::server::spawn();
        ef_index::phone::set_link(Box::new(phone_link::Bridge));
        // Sync agent skill off the synchronous startup critical path.
        std::thread::Builder::new()
            .name("ef-skill-sync".into())
            .spawn(|| {
                if let Err(e) = system::sync_skill_from_settings() {
                    eprintln!("{e}");
                }
            })
            .ok();
    }

    // Iced parses every system font before it can draw text (714 files, ~450 ms here). Load
    // just the UI font now and the rest on a background thread (vendor/iced_graphics patch).
    if std::env::var_os("ECHOFILES_NO_FONT_PREWARM").is_none() {
        let ui_fonts = style::find_font_files("JetBrainsMono Nerd Font");
        if !ui_fonts.is_empty() && iced::advanced::graphics::text::set_startup_fonts(ui_fonts.clone()) {
            std::thread::spawn(move || {
                let t = Instant::now();
                let fallbacks = style::find_fallback_fonts(ui_fonts);
                iced::advanced::graphics::text::load_fallback_fonts_deferred(fallbacks);
                if std::env::var_os("ECHOFILES_TIMING").is_some() {
                    eprintln!("startup: fallback fonts ready {:.1} ms later (background)", t.elapsed().as_secs_f64() * 1000.0);
                }
            });
        }
    }

    // A daemon, so closing the window can leave EchoFiles running (Settings → General).
    let result = iced::daemon(app::App::boot, app::App::update, app::App::view)
        .title(app::App::title)
        .subscription(app::App::subscription)
        .theme(app::App::theme)
        .default_font(style::FONT)
        .antialiasing(false)
        .run();
    if owns_socket {
        system::remove_own_socket();
    }
    result
}
