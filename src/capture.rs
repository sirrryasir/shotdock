use crate::compositor;
use crate::config::Config;
use crate::image;
use crate::runtime;
use chrono::Local;
use gtk4::gdk_pixbuf::Pixbuf;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureMode {
    AllScreens,
    FullScreen,
    ActiveWindow,
    Area,
    TextOcr,
    RecordScreen,
    RecordArea,
}

pub struct ScreenFreeze {
    children: Vec<std::process::Child>,
    snapshot: PathBuf,
    // Logical layout origin and width, to map slurp's logical geometry onto snapshot pixels.
    origin: (f64, f64),
    logical_w: f64,
}

impl ScreenFreeze {
    /// Freeze the screen by grabbing it once with grim and showing that image
    /// as a fullscreen overlay per monitor. This deliberately avoids
    /// `hyprpicker -r -z`: on Hyprland 0.56.2 + mesa 26.2.5 (iris) its
    /// screencopy path segfaults the compositor (CScreenshareFrame::copyShm
    /// -> CGLFramebuffer::readPixels) and kills the whole session.
    pub fn new(cursor: bool) -> Option<Self> {
        let snapshot =
            std::env::temp_dir().join(format!("shotdock-freeze-{}.png", std::process::id()));

        let mut grim = Command::new("grim");
        grim.args(["-l", "1"]);
        if cursor {
            grim.arg("-c");
        }
        let grim = grim
            .arg(snapshot.to_str()?)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .ok()?;
        if !grim.success() {
            return None;
        }

        let exe = std::env::current_exe().ok()?;
        let monitors = active_monitor_names();

        let mut children = Vec::new();
        for mon in monitors {
            let child = Command::new(&exe)
                .arg("--freeze-overlay")
                .arg(&snapshot)
                .env("SHOTDOCK_FREEZE_MON", &mon)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .ok();
            if let Some(child) = child {
                children.push(child);
            }
        }

        if children.is_empty() {
            let _ = std::fs::remove_file(&snapshot);
            return None;
        }

        thread::sleep(Duration::from_millis(350));
        let (origin, logical_w) = layout_bounds();
        Some(Self {
            children,
            snapshot,
            origin,
            logical_w,
        })
    }

    /// The selected region cut out of the frozen snapshot, as PNG bytes: the shot is exactly what was
    /// frozen, never a fresh grab of a screen that has since started closing or fading.
    pub fn crop(&self, geom: &str) -> Option<Vec<u8>> {
        cut(&self.snapshot, self.origin, self.logical_w, geom)?
            .save_to_bufferv("png", &[])
            .ok()
    }
}

/// One monitor's part of the snapshot, so its overlay shows that screen and not the whole layout.
pub fn monitor_view(snapshot: &Path, geom: &str) -> Option<Pixbuf> {
    let (origin, logical_w) = layout_bounds();
    cut(snapshot, origin, logical_w, geom)
}

/// Cut a logical "x,y wxh" region out of the snapshot's pixels.
fn cut(snapshot: &Path, origin: (f64, f64), logical_w: f64, geom: &str) -> Option<Pixbuf> {
    let pix = Pixbuf::from_file(snapshot).ok()?;
    let (pos, size) = geom.split_once(' ')?;
    let (x, y) = pos.split_once(',')?;
    let (w, h) = size.split_once('x')?;
    let k = pix.width() as f64 / logical_w;
    let px = |v: f64| (v * k).round() as i32;
    let x0 = px(x.parse::<f64>().ok()? - origin.0).clamp(0, pix.width() - 1);
    let y0 = px(y.parse::<f64>().ok()? - origin.1).clamp(0, pix.height() - 1);
    let w = px(w.parse().ok()?).min(pix.width() - x0);
    let h = px(h.parse().ok()?).min(pix.height() - y0);
    if w < 1 || h < 1 {
        return None;
    }
    Some(pix.new_subpixbuf(x0, y0, w, h))
}

// shortcut: assumes unrotated monitors and one scale across the layout (grim composites at the max scale);
// rotated or mixed-scale setups would need per-output crops.
fn layout_bounds() -> ((f64, f64), f64) {
    let mut min = (f64::MAX, f64::MAX);
    let mut max_x = f64::MIN;
    if let Ok(out) = Command::new("hyprctl").args(["monitors", "-j"]).output()
        && let Ok(json) = serde_json::from_slice::<serde_json::Value>(&out.stdout)
        && let Some(list) = json.as_array()
    {
        for m in list {
            let g = |k: &str| m.get(k).and_then(|v| v.as_f64()).unwrap_or(0.0);
            let scale = if g("scale") > 0.0 { g("scale") } else { 1.0 };
            min = (min.0.min(g("x")), min.1.min(g("y")));
            max_x = max_x.max(g("x") + g("width") / scale);
        }
    }
    if max_x <= min.0 {
        return ((0.0, 0.0), 1.0);
    }
    (min, max_x - min.0)
}

impl Drop for ScreenFreeze {
    fn drop(&mut self) {
        for child in self.children.drain(..) {
            let mut child = child;
            let _ = child.kill();
            let _ = child.wait();
        }
        let _ = std::fs::remove_file(&self.snapshot);
    }
}

fn active_monitor_names() -> Vec<String> {
    if let Ok(out) = Command::new("hyprctl").args(["monitors", "-j"]).output()
        && let Ok(json) = serde_json::from_slice::<serde_json::Value>(&out.stdout)
        && let Some(list) = json.as_array()
    {
        let names: Vec<String> = list
            .iter()
            .filter_map(|m| m.get("name").and_then(|n| n.as_str()).map(String::from))
            .collect();
        if !names.is_empty() {
            return names;
        }
    }
    vec![String::new()]
}

pub fn execute_capture(mode: CaptureMode, freeze: bool, config: &Config) {
    if config.timer_seconds > 0 {
        let _ = Command::new("notify-send")
            .args([
                "-a",
                "shotdock",
                "-t",
                "1000",
                &format!("Taking screenshot in {}s...", config.timer_seconds),
            ])
            .spawn();
        thread::sleep(Duration::from_secs(config.timer_seconds as u64));
    }

    match mode {
        CaptureMode::AllScreens => capture_all_screens(config),
        CaptureMode::FullScreen => capture_fullscreen(config),
        CaptureMode::ActiveWindow => capture_active_window(freeze, config),
        CaptureMode::Area => capture_area(freeze, config),
        CaptureMode::TextOcr => capture_ocr(config),
        CaptureMode::RecordScreen => toggle_screen_recording(false, config),
        CaptureMode::RecordArea => toggle_screen_recording(true, config),
    }
}

fn get_save_path(config: &Config) -> PathBuf {
    let now = Local::now();
    let filename = now.format("%Y%m%d_%Hh%Mm%Ss_screenshot.png").to_string();
    let dir = shellexpand(&config.save_dir);
    let _ = fs::create_dir_all(&dir);
    dir.join(filename)
}

fn shellexpand(path: &str) -> PathBuf {
    if let Some(rest) = path.strip_prefix("~/")
        && let Ok(home) = std::env::var("HOME")
    {
        return PathBuf::from(home).join(rest);
    }
    PathBuf::from(path)
}

fn capture_all_screens(config: &Config) {
    let mut args = Vec::new();
    if config.show_cursor {
        args.push("-c".to_string());
    }
    let apply_shadow = config.window_shadow;
    let add_titlebar = config.macos_titlebar;
    run_grim_pipeline(&args, config, apply_shadow, add_titlebar);
}

fn capture_fullscreen(config: &Config) {
    let mut args = Vec::new();
    if config.show_cursor {
        args.push("-c".to_string());
    }

    if let Some(name) = compositor::focused_output() {
        args.push("-o".to_string());
        args.push(name);
    }

    let apply_shadow = config.window_shadow;
    let add_titlebar = config.macos_titlebar;
    run_grim_pipeline(&args, config, apply_shadow, add_titlebar);
}

fn capture_active_window(freeze: bool, config: &Config) {
    let _freeze_guard = if freeze || config.freeze {
        ScreenFreeze::new(config.show_cursor)
    } else {
        None
    };

    let boxes = compositor::window_boxes();
    let mut slurp_cmd = Command::new("slurp");
    slurp_cmd.args([
        "-d",
        "-b",
        "#00000088",
        "-c",
        "#7AA4C2",
        "-s",
        "#7AA4C222",
        "-w",
        "2",
    ]);

    let slurp_out = if let Some(ref b) = boxes {
        slurp_cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .and_then(|mut c| {
                if let Some(mut stdin) = c.stdin.take() {
                    let _ = stdin.write_all(b.as_bytes());
                }
                c.wait_with_output()
            })
            .ok()
    } else {
        slurp_cmd.output().ok()
    };

    let Some(geom) = picked_geometry(slurp_out) else {
        return;
    };
    {
        let mut args = vec!["-g".to_string(), geom.clone()];
        if config.show_cursor {
            args.push("-c".to_string());
        }

        // Studio framing: user wants macOS titlebar, shadow, and canvas applied according to config!
        let add_titlebar = config.macos_titlebar;
        let apply_shadow = config.window_shadow;

        let mut frame_config = config.clone();
        if std::env::args().any(|a| a == "-w" || a == "--window")
            && !std::env::args().any(|a| a == "-e" || a == "--edit")
        {
            frame_config.open_in_editor = false;
        }

        if let Some(freeze) = _freeze_guard {
            let shot = freeze.crop(&geom);
            drop(freeze); // the overlay goes only after the crop
            match shot {
                Some(raw) => finish_capture(raw, &frame_config, apply_shadow, add_titlebar),
                None => capture_failed(),
            }
            return;
        }
        run_grim_pipeline(&args, &frame_config, apply_shadow, add_titlebar);
    }
}

/// slurp's geometry, or None when it was cancelled, empty, or an accidental tiny click (under 10 px).
fn picked_geometry(slurp_out: Option<std::process::Output>) -> Option<String> {
    let output = slurp_out.filter(|o| o.status.success())?;
    let geom = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let (_, size) = geom.split_once(' ')?;
    let (w, h) = size.split_once('x')?;
    let (w, h) = (w.parse::<u32>().ok()?, h.parse::<u32>().ok()?);
    (w >= 10 && h >= 10).then_some(geom)
}

fn capture_failed() {
    let _ = Command::new("notify-send")
        .args([
            "-a",
            "shotdock",
            "Capture Failed",
            "Could not take screenshot.",
        ])
        .spawn();
}

fn capture_area(freeze: bool, config: &Config) {
    let _freeze_guard = if freeze || config.freeze {
        ScreenFreeze::new(config.show_cursor)
    } else {
        None
    };

    let boxes = compositor::window_boxes();
    let mut slurp_cmd = Command::new("slurp");
    slurp_cmd.args([
        "-d",
        "-b",
        "#00000088",
        "-c",
        "#7AA4C2",
        "-s",
        "#7AA4C222",
        "-w",
        "2",
    ]);

    let slurp_out = if let Some(ref b) = boxes {
        slurp_cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .and_then(|mut c| {
                if let Some(mut stdin) = c.stdin.take() {
                    let _ = stdin.write_all(b.as_bytes());
                }
                c.wait_with_output()
            })
            .ok()
    } else {
        slurp_cmd.output().ok()
    };

    let Some(geom) = picked_geometry(slurp_out) else {
        return;
    };
    let apply_shadow = config.window_shadow;
    let add_titlebar = config.macos_titlebar;
    if let Some(freeze) = _freeze_guard {
        let shot = freeze.crop(&geom);
        drop(freeze); // the overlay goes only after the crop, so nothing on screen moves first
        match shot {
            Some(raw) => finish_capture(raw, config, apply_shadow, add_titlebar),
            None => capture_failed(),
        }
        return;
    }

    let mut args = vec!["-g".to_string(), geom];
    if config.show_cursor {
        args.push("-c".to_string());
    }
    run_grim_pipeline(&args, config, apply_shadow, add_titlebar);
}

fn capture_ocr(config: &Config) {
    let slurp_out = Command::new("slurp")
        .args([
            "-d",
            "-b",
            "#00000088",
            "-c",
            "#7AA4C2",
            "-s",
            "#7AA4C222",
            "-w",
            "2",
        ])
        .output();

    if let Ok(output) = slurp_out
        && output.status.success()
    {
        let geom = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if geom.is_empty() {
            return;
        }

        let grim_out = Command::new("grim").args(["-g", &geom, "-"]).output();
        let lang = config.ocr_lang.as_deref().unwrap_or("eng");

        if let Ok(grim_res) = grim_out
            && grim_res.status.success()
            && let Ok(mut tess) = Command::new("tesseract")
                .args(["stdin", "stdout", "-l", lang])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
        {
            if let Some(mut stdin) = tess.stdin.take() {
                let _ = stdin.write_all(&grim_res.stdout);
            }
            if let Ok(tess_out) = tess.wait_with_output() {
                let text = String::from_utf8_lossy(&tess_out.stdout).trim().to_string();
                if !text.is_empty() {
                    if let Ok(mut child) = Command::new("wl-copy").stdin(Stdio::piped()).spawn() {
                        if let Some(mut stdin) = child.stdin.take() {
                            let _ = stdin.write_all(text.as_bytes());
                        }
                        let _ = child.wait();
                    }

                    let preview = if text.chars().count() > 80 {
                        format!("{}...", text.chars().take(80).collect::<String>())
                    } else {
                        text
                    };

                    let _ = Command::new("notify-send")
                        .args([
                            "-a",
                            "shotdock",
                            "-t",
                            "3000",
                            "Text Extracted to Clipboard",
                            &preview,
                        ])
                        .spawn();
                    return;
                }
            }
        }
    }

    let _ = Command::new("notify-send")
        .args([
            "-a",
            "shotdock",
            "-t",
            "2000",
            "OCR Notice",
            "No readable text found in selected area.",
        ])
        .spawn();
}

fn resolve_preferred_editor(config: &Config) -> String {
    if let Some(ref ed) = config.editor {
        let trimmed = ed.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    if Command::new("which")
        .arg("satty")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
    {
        "satty".to_string()
    } else {
        "swappy".to_string()
    }
}

fn run_grim_pipeline(
    grim_args: &[String],
    config: &Config,
    apply_shadow: bool,
    add_titlebar: bool,
) {
    let mut cmd = Command::new("grim");
    cmd.args(["-l", "1"]); // Fast lossless PNG compression (sub-150ms)
    for arg in grim_args {
        cmd.arg(arg);
    }
    cmd.arg("-");

    match cmd.output() {
        Ok(out) if out.status.success() => {
            finish_capture(out.stdout, config, apply_shadow, add_titlebar)
        }
        _ => capture_failed(),
    }
}

/// Decorate, save, copy and open (or announce) a captured PNG.
fn finish_capture(raw_output: Vec<u8>, config: &Config, apply_shadow: bool, add_titlebar: bool) {
    let output = if apply_shadow {
        image::apply_macos_decorations(&raw_output, add_titlebar, config.canvas_theme)
    } else {
        raw_output
    };

    let save_path = if config.save_to_disk {
        let path = get_save_path(config);
        if let Ok(mut file) = fs::File::create(&path) {
            let _ = file.write_all(&output);
            Some(path)
        } else {
            None
        }
    } else {
        None
    };

    if config.copy_to_clipboard
        && let Ok(mut child) = Command::new("wl-copy")
            .args(["--type", "image/png"])
            .stdin(Stdio::piped())
            .spawn()
    {
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(&output);
        }
        let _ = child.wait();
    }

    let runtime_dir = runtime::get_runtime_dir();
    let preview_path = runtime_dir.join("latest.png");
    let preview_str = preview_path.to_string_lossy().to_string();
    let _ = fs::write(&preview_path, &output);

    let (saved_file_arg, body_text) = match (&save_path, config.copy_to_clipboard) {
        (Some(p), true) => (
            p.to_string_lossy().to_string(),
            "Copied to clipboard & saved",
        ),
        (Some(p), false) => (p.to_string_lossy().to_string(), "Saved to Screenshots"),
        (None, true) => (String::new(), "Copied to clipboard"),
        (None, false) => (String::new(), "Capture complete"),
    };

    let editor_bin = resolve_preferred_editor(config);

    if config.open_in_editor {
        let editor_target = if !saved_file_arg.is_empty() {
            &saved_file_arg
        } else {
            &preview_str
        };
        // Launch editor immediately in milliseconds
        let _ = Command::new(&editor_bin)
            .args(["-f", editor_target])
            .spawn();
        return;
    }

    let _ = Command::new("notify-send")
        .args([
            "-a",
            "shotdock",
            "-i",
            &preview_str,
            "-h",
            &format!("string:image-path:{}", preview_str),
            "-t",
            "3000",
            "Screenshot Captured",
            body_text,
        ])
        .spawn();
}

enum RecordTarget {
    Output(String),
    Geometry(String),
}

fn select_recording_target(is_area: bool) -> Option<RecordTarget> {
    if is_area {
        let mut slurp_cmd = Command::new("slurp");
        slurp_cmd.args([
            "-d",
            "-b",
            "#00000088",
            "-c",
            "#7AA4C2",
            "-s",
            "#7AA4C222",
            "-w",
            "2",
        ]);
        let boxes = compositor::window_boxes();
        let slurp_out = if let Some(ref b) = boxes {
            slurp_cmd
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .and_then(|mut c| {
                    if let Some(mut stdin) = c.stdin.take() {
                        let _ = stdin.write_all(b.as_bytes());
                    }
                    c.wait_with_output()
                })
                .ok()
        } else {
            slurp_cmd.output().ok()
        };

        let geom = slurp_out.and_then(|o| {
            if o.status.success() {
                let s = String::from_utf8_lossy(&o.stdout).trim().to_string();
                if !s.is_empty() { Some(s) } else { None }
            } else {
                None
            }
        })?;
        return Some(RecordTarget::Geometry(geom));
    }

    // First priority: Standard Hyprland screen cast picker (hyprland-share-picker)
    if compositor::detect() == compositor::Compositor::Hyprland
        && Command::new("which")
            .arg("hyprland-share-picker")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
        && let Ok(picker_out) = Command::new("hyprland-share-picker").output()
        && picker_out.status.success()
    {
        let out_str = String::from_utf8_lossy(&picker_out.stdout);
        for line in out_str.lines() {
            let trimmed = line.trim();
            if let Some(rest) = trimmed.strip_prefix("[SELECTION]/") {
                if let Some(screen_name) = rest.strip_prefix("screen:") {
                    let name = screen_name.trim();
                    if !name.is_empty() {
                        return Some(RecordTarget::Output(name.to_string()));
                    }
                } else if let Some(addr) = rest.strip_prefix("window:") {
                    if let Some(geom) = compositor::window_geometry_by_address(addr.trim()) {
                        return Some(RecordTarget::Geometry(geom));
                    }
                } else if let Some(region_str) = rest.strip_prefix("region:") {
                    let parts: Vec<&str> = region_str.split_whitespace().collect();
                    if parts.len() >= 5 {
                        let geom = format!("{},{} {}x{}", parts[1], parts[2], parts[3], parts[4]);
                        return Some(RecordTarget::Geometry(geom));
                    }
                }
            }
        }
        // If user closed or cancelled the picker window, cleanly return None
        return None;
    }

    let outputs = compositor::outputs();
    if outputs.len() <= 1 {
        return compositor::focused_output()
            .or_else(|| outputs.first().map(|(n, _)| n.clone()))
            .map(RecordTarget::Output);
    }

    let rofi_check = Command::new("which")
        .arg("rofi")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);

    if rofi_check {
        let mut menu_items = Vec::new();
        for (name, desc) in &outputs {
            if desc.is_empty() {
                menu_items.push(format!("Display: {}", name));
            } else {
                menu_items.push(format!("Display: {} ({})", name, desc));
            }
        }
        menu_items.push("Window or Custom Area".to_string());

        let input_text = menu_items.join("\n");
        let mut rofi_cmd = Command::new("rofi");
        rofi_cmd.args([
            "-dmenu",
            "-p",
            "Record Target",
            "-mesg",
            "Choose display, window, or region to record",
            "-theme-str",
            "window {width: 450px;}",
        ]);
        rofi_cmd.stdin(Stdio::piped()).stdout(Stdio::piped());

        if let Ok(mut child) = rofi_cmd.spawn() {
            if let Some(mut stdin) = child.stdin.take() {
                let _ = stdin.write_all(input_text.as_bytes());
            }
            if let Ok(out) = child.wait_with_output()
                && out.status.success()
            {
                let selection = String::from_utf8_lossy(&out.stdout).trim().to_string();
                if selection == "Window or Custom Area" {
                    return select_recording_target(true);
                }
                for (name, _) in &outputs {
                    if selection.contains(name) {
                        return Some(RecordTarget::Output(name.clone()));
                    }
                }
            }
        }
        None
    } else {
        compositor::focused_output().map(RecordTarget::Output)
    }
}

fn toggle_screen_recording(is_area: bool, config: &Config) {
    let runtime_dir = runtime::get_runtime_dir();
    let pid_file = runtime_dir.join("record.pid");
    let file_track = runtime_dir.join("record_file.txt");

    if pid_file.exists() {
        if let Ok(pid_str) = fs::read_to_string(&pid_file)
            && let Ok(pid) = pid_str.trim().parse::<u32>()
            && runtime::is_process_running_with_comm(pid, "wf-recorder")
        {
            runtime::send_signal(pid, runtime::SIGINT);
            // Wait up to 1.5s for wf-recorder to cleanly flush MP4 headers and exit
            for _ in 0..15 {
                if !runtime::is_process_running_with_comm(pid, "wf-recorder") {
                    break;
                }
                thread::sleep(Duration::from_millis(100));
            }
        }
        let _ = fs::remove_file(&pid_file);

        let target_file = fs::read_to_string(&file_track).unwrap_or_default();
        let _ = fs::remove_file(&file_track);

        let target_clean = target_file.trim().to_string();

        if !target_clean.is_empty() && std::path::Path::new(&target_clean).exists() {
            // Copy saved video file path to clipboard
            if let Ok(mut child) = Command::new("wl-copy").stdin(Stdio::piped()).spawn() {
                if let Some(mut stdin) = child.stdin.take() {
                    let _ = stdin.write_all(target_clean.as_bytes());
                }
                let _ = child.wait();
            }

            let fname = std::path::Path::new(&target_clean)
                .file_name()
                .and_then(|f| f.to_str())
                .unwrap_or("recording.mp4");

            let _ = Command::new("notify-send")
                .args([
                    "-a",
                    "shotdock",
                    "-i",
                    "video-x-generic",
                    "-t",
                    "3000",
                    "Recording Stopped",
                    &format!("Saved: {}\n(Path copied to clipboard)", fname),
                ])
                .spawn();
        } else {
            let _ = Command::new("notify-send")
                .args([
                    "-a",
                    "shotdock",
                    "-t",
                    "3000",
                    "Recording Stopped",
                    "Saved to Videos/Recordings",
                ])
                .spawn();
        }
        return;
    }

    if runtime::is_user_process_running("wf-recorder") {
        runtime::pkill_user_process("wf-recorder", "-INT");
        thread::sleep(Duration::from_millis(300));
        let _ = Command::new("notify-send")
            .args([
                "-a",
                "shotdock",
                "-t",
                "3000",
                "Recording Stopped",
                "Saved to Videos/Recordings",
            ])
            .spawn();
        return;
    }

    let target = match select_recording_target(is_area) {
        Some(t) => t,
        None => return, // User cancelled target selection (e.g. Escape in rofi)
    };

    let check_rec = Command::new("which").arg("wf-recorder").output();
    if check_rec.map(|o| o.status.success()).unwrap_or(false) {
        let now = Local::now();
        let filename = now.format("%Y%m%d_%Hh%Mm%Ss_recording.mp4").to_string();
        let videos_dir = std::env::var("HOME").unwrap_or_default() + "/Videos/Recordings";
        let _ = fs::create_dir_all(&videos_dir);
        let save_file = format!("{}/{}", videos_dir, filename);

        let mut cmd = Command::new("wf-recorder");
        cmd.arg("-y");
        cmd.args(["-f", &save_file]);
        cmd.stdin(Stdio::null());

        if config.studio_quality {
            let fps = config.record_fps.max(30).to_string();
            cmd.args([
                "-c",
                "libx264",
                "-p",
                "crf=18",
                "-p",
                "preset=veryfast",
                "-p",
                "pix_fmt=yuv420p",
                "-r",
                &fps,
            ]);
        }

        match target {
            RecordTarget::Output(out_name) => {
                cmd.args(["-o", &out_name]);
            }
            RecordTarget::Geometry(geom) => {
                cmd.args(["-g", &geom]);
            }
        }

        if let Ok(child) = cmd.spawn() {
            let pid = child.id();
            let _ = fs::write(&pid_file, pid.to_string());
            let _ = fs::write(&file_track, &save_file);

            let _ = Command::new("notify-send")
                .args([
                    "-a",
                    "shotdock",
                    "-t",
                    "3000",
                    "Recording Started",
                    "Run shotdock -r again to stop.",
                ])
                .spawn();
        }
    } else {
        let _ = Command::new("notify-send")
            .args([
                "-a",
                "shotdock",
                "-t",
                "3000",
                "Recorder Not Installed",
                "Install wf-recorder with: sudo pacman -S wf-recorder",
            ])
            .spawn();
    }
}

pub fn frame_existing_image(
    input_path: &std::path::Path,
    output_path: Option<&std::path::Path>,
    theme_override: Option<crate::config::CanvasTheme>,
    shadow: bool,
    titlebar: bool,
    copy_clipboard: bool,
    config: &Config,
) -> Result<PathBuf, String> {
    if !input_path.exists() {
        return Err(format!("Input file not found: {:?}", input_path));
    }

    let raw_bytes = fs::read(input_path).map_err(|e| e.to_string())?;
    let png_bytes = if image::get_png_dimensions(&raw_bytes).is_some() {
        raw_bytes
    } else {
        let mut cmd = Command::new("magick");
        cmd.args(["-", "png32:-"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut child = cmd.spawn().map_err(|e| e.to_string())?;
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(&raw_bytes);
        }
        let out = child.wait_with_output().map_err(|e| e.to_string())?;
        if !out.status.success() || out.stdout.is_empty() {
            return Err("Failed to convert image to PNG".to_string());
        }
        out.stdout
    };

    let theme = theme_override.unwrap_or(config.canvas_theme);
    let framed = if shadow || titlebar || theme != crate::config::CanvasTheme::Transparent {
        image::apply_macos_decorations(&png_bytes, titlebar, theme)
    } else {
        png_bytes
    };

    let target_path = if let Some(p) = output_path {
        p.to_path_buf()
    } else {
        let stem = input_path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("image");
        let dir = shellexpand(&config.save_dir);
        let _ = fs::create_dir_all(&dir);
        dir.join(format!("{}_framed.png", stem))
    };

    fs::write(&target_path, &framed).map_err(|e| e.to_string())?;

    if copy_clipboard
        && let Ok(mut child) = Command::new("wl-copy")
            .args(["-t", "image/png"])
            .stdin(Stdio::piped())
            .spawn()
    {
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(&framed);
        }
        let _ = child.wait();
    }

    let target_str = target_path.to_string_lossy().to_string();
    let _ = Command::new("notify-send")
        .args([
            "-a",
            "shotdock",
            "-i",
            &target_str,
            "-h",
            &format!("string:image-path:{}", target_str),
            "-t",
            "3000",
            "Image Framed",
            &format!("Saved to {}", target_str),
        ])
        .spawn();

    Ok(target_path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use gtk4::gdk_pixbuf::{Colorspace, Pixbuf, prelude::*};

    #[test]
    fn picked_geometry_drops_cancel_and_tiny_clicks() {
        use std::os::unix::process::ExitStatusExt;
        let out = |code: i32, s: &str| {
            Some(std::process::Output {
                status: std::process::ExitStatus::from_raw(code << 8),
                stdout: s.into(),
                stderr: vec![],
            })
        };
        assert_eq!(
            picked_geometry(out(0, "10,20 300x200\n")),
            Some("10,20 300x200".into())
        );
        assert_eq!(picked_geometry(out(0, "10,20 3x200")), None);
        assert_eq!(picked_geometry(out(1, "10,20 300x200")), None);
    }

    #[test]
    fn crop_cuts_the_frozen_snapshot_at_layout_scale() {
        // A 400x200 snapshot of a 200x100 logical layout (scale 2), origin at (-50, 0).
        let path = std::env::temp_dir().join(format!("shotdock-test-{}.png", std::process::id()));
        let pix = Pixbuf::new(Colorspace::Rgb, false, 8, 400, 200).unwrap();
        pix.fill(0x112233ff);
        pix.savev(&path, "png", &[]).unwrap();
        let f = ScreenFreeze {
            children: vec![],
            snapshot: path,
            origin: (-50.0, 0.0),
            logical_w: 200.0,
        };
        let png = f.crop("0,10 30x20").unwrap();
        let out = gtk4::gdk_pixbuf::PixbufLoader::new();
        out.write(&png).unwrap();
        out.close().unwrap();
        let p = out.pixbuf().unwrap();
        assert_eq!((p.width(), p.height()), (60, 40));
        assert!(f.crop("0,10 30x0").is_none());
    }
}
