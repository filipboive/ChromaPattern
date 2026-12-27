mod app_info;
mod audio_choice;
mod commands;
mod crash;
mod episode_name;
mod history;
mod media_identity;
mod mpris;
mod plugins;
mod preview;
mod progress;
mod series;
mod state_file;
mod subtitles;
mod way_back_choice;
mod window;

use adw::prelude::*;
use app_info::{APP_ID, APP_NAME};
use commands::AppCommand;
use showtime_rust::{chapters, player};
use std::{cell::Cell, rc::Rc, sync::OnceLock};

fn main() -> glib::ExitCode {
    // GStreamer detects UTF-8 and Unicode BOMs first. Older Western
    // subtitles commonly use Windows punctuation in the 0x80–0x9f range.
    if std::env::var_os("GST_SUBTITLE_ENCODING").is_none() {
        // SAFETY: before initializing GTK, GStreamer or any worker threads.
        unsafe { std::env::set_var("GST_SUBTITLE_ENCODING", "WINDOWS-1252") };
    }
    glib::set_application_name(APP_NAME);
    player::warm_registry_async();
    // AdwApplication initializes GTK during primary startup. A process
    // forwarding its command line needs no display connection of its own.
    register_resources();

    let app = adw::Application::builder()
        .application_id(APP_ID)
        .register_session(true)
        .flags(gio::ApplicationFlags::HANDLES_OPEN | gio::ApplicationFlags::HANDLES_COMMAND_LINE)
        .build();
    app.add_main_option(
        "new-window",
        glib::Char::from(b'n'),
        glib::OptionFlags::NONE,
        glib::OptionArg::None,
        "Open a new window",
        None,
    );
    let mpris_slot = Rc::new(Cell::new(None));
    let mpris_slot_startup = mpris_slot.clone();
    app.connect_startup(move |app| {
        install_ui_theme();
        handle_termination_signals();
        crash::start();
        let weak = app.downgrade();
        glib::timeout_add_seconds_local(10, move || {
            let Some(app) = weak.upgrade() else {
                return glib::ControlFlow::Break;
            };
            window::Window::checkpoint_all(&app);
            glib::ControlFlow::Continue
        });
        if let Ok(dir) = state_file::app_data_dir() {
            // Old temporary writes are never read. Startup can go on while
            // the worker checks their ages and removes stale ones.
            drop(gio::spawn_blocking(move || {
                state_file::discard_old_temporary_files(&dir);
            }));
        }

        AppCommand::install(app, |app, command| match command {
            AppCommand::NewWindow => window::Window::present(app, None),
            AppCommand::Quit => window::Window::close_all(app),
            AppCommand::Shortcuts => {
                if let Some(window) = app.active_window() {
                    commands::show_shortcuts(&window);
                }
            }
        });
        mpris_slot_startup.set(match mpris::Mpris::new(app) {
            Ok(mpris) => Some(mpris),
            Err(error) => {
                eprintln!("Could not start MPRIS: {error}");
                None
            }
        });
    });
    app.connect_query_end(window::Window::finish_checkpoint);
    app.connect_window_removed(|app, _| window::Window::limit_pending_writes(app));
    app.connect_shutdown(move |app| {
        // Session end can bypass both Quit and window removal.
        window::Window::close_all(app);
        if let Some(mpris) = mpris_slot.take() {
            mpris.finish();
        }
    });
    app.connect_activate(|app| {
        if let Some(active) = window::Window::active(app) {
            active.present_window();
        } else {
            window::Window::present(app, None);
        }
    });
    app.connect_open(|app, files, _| window::Window::present_files(app, files));
    app.connect_command_line(|app, command_line| {
        let args = command_line.arguments();
        let new_window = command_line.options_dict().contains("new-window");
        let mut files = Vec::new();
        let mut after_separator = false;
        for arg in args.iter().skip(1) {
            if arg == "--" {
                after_separator = true;
            } else if after_separator || !arg.to_string_lossy().starts_with('-') {
                files.push(command_line.create_file_for_arg(arg));
            }
        }
        if !files.is_empty() {
            window::Window::present_files(app, &files);
        } else if new_window {
            window::Window::present(app, None);
        } else {
            app.activate();
        }
        0.into()
    });
    // Stay the owner between these two calls. Otherwise a player that is still
    // being released could run its GTK work on its own thread.
    let context = glib::MainContext::default();
    let _owner = context.acquire();
    let status = app.run();
    player::finish_releases();
    status
}

// GLib dispatches these through GTK's main context. The Rust glib crate
// no longer includes the Unix signal bindings.
fn handle_termination_signals() {
    unsafe extern "C" {
        fn g_unix_signal_add(
            signum: libc::c_int,
            callback: glib::ffi::GSourceFunc,
            data: glib::ffi::gpointer,
        ) -> libc::c_uint;
    }
    unsafe extern "C" fn quit(_: glib::ffi::gpointer) -> glib::ffi::gboolean {
        if let Some(app) = gio::Application::default() {
            app.activate_action("quit", None);
        }
        glib::ffi::G_SOURCE_CONTINUE
    }
    for signal in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
        // SAFETY: the callback has static lifetime, ignores the null user
        // data and runs on the main thread outside signal context.
        unsafe { g_unix_signal_add(signal, Some(quit), std::ptr::null_mut()) };
    }
}

pub(crate) fn register_resources() {
    static REGISTERED: OnceLock<()> = OnceLock::new();
    REGISTERED.get_or_init(|| {
        let bytes = glib::Bytes::from_static(include_bytes!(concat!(
            env!("OUT_DIR"),
            "/showtime-rust.gresource"
        )));
        let resource =
            gio::Resource::from_data(&bytes).expect("could not load application resources");
        gio::resources_register(&resource);
    });
}

pub(crate) fn install_ui_theme() {
    adw::StyleManager::default().set_color_scheme(adw::ColorScheme::PreferDark);
    let provider = gtk::CssProvider::new();
    provider.load_from_resource("/io/github/filipboive/ChromaPattern/style.css");
    let display = gtk::gdk::Display::default().expect("no display");
    gtk::style_context_add_provider_for_display(
        &display,
        &provider,
        gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
    );
    gtk::IconTheme::for_display(&display)
        .add_resource_path("/io/github/filipboive/ChromaPattern/icons");
}
