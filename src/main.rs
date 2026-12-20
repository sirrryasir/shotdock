mod capture;
mod compositor;
mod config;
mod image;
mod runtime;
mod theme;
mod ui;

use capture::{CaptureMode, execute_capture, frame_existing_image};
use config::{CanvasTheme, Config};
use gtk4::Application;
use gtk4::prelude::*;
use std::env;
use std::path::Path;

fn toggle_if_running() -> bool {
    let pid_file = runtime::get_dock_pid_file();
    if let Ok(content) = std::fs::read_to_string(&pid_file)
        && let Ok(pid) = content.trim().parse::<u32>()
    {
        let current_pid = std::process::id();
        if pid != current_pid && runtime::is_process_running_with_comm(pid, "shotdock") {
            runtime::send_signal(pid, runtime::SIGTERM);
            runtime::cleanup_dock_pid();
            return true;
        }
    }
    runtime::cleanup_dock_pid();
    false
}

fn print_help() {
    println!("shotdock - Automated window framing & studio screen capture for Wayland");
    println!();
    println!("Usage:");
    println!("  shotdock [OPTIONS]");
    println!("  shotdock frame <FILE> [OPTIONS]");
    println!();
    println!("Capture Options:");
    println!("  (none)            Launch floating macOS toolbar (toggles if running)");
    println!("  -a, --area        Capture selected area or click window");
    println!("  -w, --window      Capture active window");
    println!("  -f, --full        Capture focused monitor");
    println!("  -p, --all         Capture all connected monitors");
    println!("  -z, --freeze      Freeze screen during area selection");
    println!("  -e, --edit        Open immediately in annotation editor (swappy/satty)");
    println!("  --no-edit         Do not open in editor");
    println!("  --no-shadow       Disable drop shadow");
    println!("  --no-titlebar     Disable macOS mock titlebar");
    println!("  -t, --text        Extract text from selected area (OCR)");
    println!("  -r, --record      Toggle screen recording (60 FPS)");
    println!("  --record-area     Toggle area screen recording");
    println!("  -v, --version     Print version information");
    println!("  -h, --help        Show this help message");
    println!();
    println!("Frame Subcommand:");
    println!(
        "  shotdock frame <FILE> [-o OUTPUT] [--theme THEME] [--no-shadow] [--no-titlebar] [-c]"
    );
    println!("  Apply macOS titlebar, Gaussian shadows, and canvas presets to an existing image.");
}

fn handle_frame_command(args: &[String], config: &Config) {
    if args.len() < 3 {
        eprintln!("Error: 'shotdock frame' requires an image file path.");
        eprintln!(
            "Usage: shotdock frame <FILE> [-o OUTPUT] [--theme THEME] [--no-shadow] [--no-titlebar] [-c]"
        );
        std::process::exit(1);
    }

    let input_file = &args[2];
    let mut output_file: Option<&Path> = None;
    let mut theme_override: Option<CanvasTheme> = None;
    let mut shadow = config.window_shadow;
    let mut titlebar = config.macos_titlebar;
    let mut copy_clipboard = config.copy_to_clipboard;

    let mut i = 3;
    while i < args.len() {
        match args[i].as_str() {
            "-o" | "--output" => {
                if i + 1 < args.len() {
                    output_file = Some(Path::new(&args[i + 1]));
                    i += 1;
                }
            }
            "--theme" => {
                if i + 1 < args.len() {
                    if let Some(t) = CanvasTheme::from_str_loose(&args[i + 1]) {
                        theme_override = Some(t);
                    } else {
                        eprintln!(
                            "Warning: Unknown canvas theme '{}'. Using default.",
                            args[i + 1]
                        );
                    }
                    i += 1;
                }
            }
            "--no-shadow" => shadow = false,
            "--no-titlebar" => titlebar = false,
            "-c" | "--clipboard" => copy_clipboard = true,
            _ => {}
        }
        i += 1;
    }

    match frame_existing_image(
        Path::new(input_file),
        output_file,
        theme_override,
        shadow,
        titlebar,
        copy_clipboard,
        config,
    ) {
        Ok(path) => {
            println!("Framed image saved to: {}", path.display());
        }
        Err(e) => {
            eprintln!("Framing failed: {}", e);
            std::process::exit(1);
        }
    }
}

fn run_freeze_overlay(image_path: &str) {
    let image_path = image_path.to_string();

    let mon_name = std::env::var("SHOTDOCK_FREEZE_MON").ok();
    let app_id = format!(
        "org.yasir.shotdock.freeze{}",
        mon_name
            .as_deref()
            .unwrap_or_default()
            .replace(|c: char| !c.is_ascii_alphanumeric(), "")
    );
    let app = Application::builder().application_id(app_id).build();

    app.connect_activate(move |app| {
        let win = gtk4::ApplicationWindow::builder()
            .application(app)
            .title("shotdock-freeze")
            .build();

        use gtk4_layer_shell::{Edge, KeyboardMode, Layer, LayerShell};
        win.init_layer_shell();
        win.set_layer(Layer::Top);
        win.set_namespace(Some("shotdock-freeze"));
        win.set_keyboard_mode(KeyboardMode::None);
        for edge in [Edge::Top, Edge::Bottom, Edge::Left, Edge::Right] {
            win.set_anchor(edge, true);
        }
        // Cover everything, ignoring exclusive zones (bars/docks)
        win.set_exclusive_zone(-1);

        let mut view = None;
        if let Some(ref name) = mon_name {
            use gtk4::gdk::prelude::MonitorExt;
            let display = gtk4::gdk::Display::default().expect("no display");
            let monitors = display.monitors();
            for i in 0..monitors.n_items() {
                if let Some(mon) = monitors.item(i).and_downcast::<gtk4::gdk::Monitor>()
                    && mon.connector().as_deref() == Some(name.as_str())
                {
                    win.set_monitor(Some(&mon));
                    let g = mon.geometry();
                    let geom = format!("{},{} {}x{}", g.x(), g.y(), g.width(), g.height());
                    view = capture::monitor_view(image_path.as_ref(), &geom);
                    break;
                }
            }
        }

        let picture = match view {
            Some(pix) => gtk4::Picture::for_paintable(&gtk4::gdk::Texture::for_pixbuf(&pix)),
            None => gtk4::Picture::for_filename(&image_path),
        };
        picture.set_hexpand(true);
        picture.set_vexpand(true);
        win.set_child(Some(&picture));
        win.present();
    });

    app.run_with_args::<&str>(&[]);
    std::process::exit(0);
}

fn main() {
    if env::var("GSK_RENDERER").is_err() {
        unsafe {
            env::set_var("GSK_RENDERER", "gl");
        }
    }

    let args: Vec<String> = env::args().collect();
    let mut config = Config::load();

    if args.len() == 1 && toggle_if_running() {
        return;
    }

    if args.len() > 1 {
        let has_flag = |short: &str, long: &str| args.iter().any(|a| a == short || a == long);
        let freeze = has_flag("-z", "--freeze");

        // Internal: fullscreen frozen-snapshot overlay spawned by ScreenFreeze
        if args[1] == "--freeze-overlay" && args.len() > 2 {
            run_freeze_overlay(&args[2]);
            return;
        }

        if has_flag("-e", "--edit") {
            config.open_in_editor = true;
        } else if has_flag("--no-edit", "--no-editor") {
            config.open_in_editor = false;
        }

        if has_flag("--no-shadow", "--no-shadow") {
            config.window_shadow = false;
        }
        if has_flag("--no-titlebar", "--no-titlebar") {
            config.macos_titlebar = false;
        }

        if args[1] == "frame" {
            handle_frame_command(&args, &config);
            return;
        }

        if has_flag("-v", "--version") {
            println!("shotdock {}", env!("CARGO_PKG_VERSION"));
            return;
        }

        if has_flag("-h", "--help") {
            print_help();
            return;
        }

        let valid_flags = [
            "-a",
            "--area",
            "-w",
            "--window",
            "-f",
            "--full",
            "-p",
            "--all",
            "-z",
            "--freeze",
            "-e",
            "--edit",
            "--no-edit",
            "--no-editor",
            "--no-shadow",
            "--no-titlebar",
            "-t",
            "--text",
            "-r",
            "--record",
            "--record-area",
            "-h",
            "--help",
            "-v",
            "--version",
        ];

        for arg in &args[1..] {
            if arg.starts_with('-') && !valid_flags.contains(&arg.as_str()) {
                eprintln!("shotdock: unrecognized option '{}'", arg);
                eprintln!("Try 'shotdock --help' for more information.");
                std::process::exit(1);
            }
        }

        if has_flag("-p", "--all") {
            let mut raw_config = config.clone();
            raw_config.window_shadow = false;
            raw_config.macos_titlebar = false;
            execute_capture(CaptureMode::AllScreens, freeze, &raw_config);
            return;
        }

        if has_flag("-f", "--full") {
            execute_capture(CaptureMode::FullScreen, freeze, &config);
            return;
        }

        if has_flag("-w", "--window") {
            execute_capture(CaptureMode::ActiveWindow, freeze, &config);
            return;
        }

        if has_flag("-a", "--area") || (freeze && args.len() == 2) {
            let mut raw_config = config.clone();
            raw_config.window_shadow = false;
            raw_config.macos_titlebar = false;
            execute_capture(CaptureMode::Area, freeze, &raw_config);
            return;
        }

        if has_flag("-t", "--text") {
            execute_capture(CaptureMode::TextOcr, freeze, &config);
            return;
        }

        if has_flag("-r", "--record") {
            execute_capture(CaptureMode::RecordScreen, freeze, &config);
            return;
        }

        if args.iter().any(|a| a == "--record-area") {
            execute_capture(CaptureMode::RecordArea, freeze, &config);
            return;
        }
    }

    // Register active PID in secure runtime directory
    runtime::write_dock_pid();

    // Launch native floating GTK4 LayerShell toolbar
    let app = Application::builder()
        .application_id("org.yasir.shotdock")
        .build();

    app.connect_activate(ui::build_ui);
    app.run_with_args::<&str>(&[]);

    // Clean up pid on normal exit
    runtime::cleanup_dock_pid();
}
