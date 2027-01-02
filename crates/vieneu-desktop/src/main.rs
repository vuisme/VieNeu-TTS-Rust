#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

//! VieNeu TTS Rust — Standalone Desktop Application (`vieneu-studio`).
//!
//! Launches a dedicated native desktop window (`tao` + `wry` WebView2 / WKWebView /
//! WebKitGTK with `--features linux-webview`, or chromeless `--app` window fallback on
//! bare Linux) backed by an ephemeral `127.0.0.1:0` loopback IPC server.

mod backend;
mod cuda_runtime;
mod telemetry;
mod updater;

use std::{
    path::{Path, PathBuf},
    sync::{Arc, atomic::AtomicBool},
};
use tokio::sync::oneshot;
use vieneu_tts::resolve_home;

use backend::{
    DesktopState, EngineCmd, WorkerConfig, build_router, default_downloads_dir,
    ensure_bundled_voices_seeded, generate_session_token, spawn_engine_worker,
};

struct LaunchArgs {
    home: Option<PathBuf>,
    check_boot: bool,
}

fn parse_args() -> LaunchArgs {
    let mut out = LaunchArgs {
        home: None,
        check_boot: false,
    };
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--home" => {
                if let Some(v) = args.next() {
                    out.home = Some(PathBuf::from(v));
                }
            }
            "--check-boot" => {
                out.check_boot = true;
            }
            _ => {}
        }
    }
    out
}

fn pick_new_or_legacy_dir(primary: PathBuf, legacy: PathBuf) -> PathBuf {
    if !primary.exists() && legacy.is_dir() {
        legacy
    } else {
        primary
    }
}

fn resolve_desktop_home(override_home: Option<&Path>) -> PathBuf {
    if let Some(p) = override_home
        && !p.as_os_str().is_empty()
    {
        return p.to_path_buf();
    }
    if let Ok(env_home) = std::env::var("VIENEU_HOME") {
        let trimmed = env_home.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    #[cfg(target_os = "windows")]
    {
        if let Some(dir) = std::env::var_os("LOCALAPPDATA")
            .or_else(|| std::env::var_os("APPDATA"))
            .filter(|v| !v.is_empty())
        {
            let base = PathBuf::from(dir);
            return pick_new_or_legacy_dir(base.join("VieNeu TTS Rust"), base.join("VieNeu Studio"));
        }
    }
    #[cfg(target_os = "macos")]
    {
        if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
            let base = PathBuf::from(home).join("Library").join("Application Support");
            return pick_new_or_legacy_dir(base.join("VieNeu TTS Rust"), base.join("VieNeu Studio"));
        }
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        if let Some(xdg) = std::env::var_os("XDG_DATA_HOME").filter(|v| !v.is_empty()) {
            let base = PathBuf::from(xdg);
            return pick_new_or_legacy_dir(
                base.join("vieneu-tts-rust"),
                base.join("vieneu-studio"),
            );
        }
        if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
            let base = PathBuf::from(home).join(".local").join("share");
            return pick_new_or_legacy_dir(
                base.join("vieneu-tts-rust"),
                base.join("vieneu-studio"),
            );
        }
    }
    resolve_home(None)
}

fn main() {
    let args = parse_args();
    let home = resolve_desktop_home(args.home.as_deref());
    let _ = std::fs::create_dir_all(&home);
    ensure_bundled_voices_seeded(&home);
    cuda_runtime::cleanup_stale_cuda_files(&home);
    let downloads_dir = default_downloads_dir(&home);
    let session_token = generate_session_token();

    let (initial_cfg, initial_ui_prefs) = WorkerConfig::load_for_home(home.clone());
    let initial_is_dark = initial_ui_prefs.theme.as_deref() != Some("light");
    let model_loaded = Arc::new(AtomicBool::new(false));

    // Placeholder meta initialized before worker spawn; worker owns the engine exclusively.
    let (boot_tx, boot_rx) = oneshot::channel::<Result<(std::net::SocketAddr, DesktopState), String>>();
    let server_home = home.clone();
    let server_downloads = downloads_dir.clone();
    let server_token = session_token.clone();
    let server_loaded = model_loaded.clone();

    std::thread::Builder::new()
        .name("vieneu-desktop-ipc".to_string())
        .spawn(move || {
            let rt = match tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .worker_threads(2)
                .build()
            {
                Ok(rt) => rt,
                Err(e) => {
                    let _ = boot_tx.send(Err(format!("Không khởi tạo được runtime: {e}")));
                    return;
                }
            };
            rt.block_on(async move {
                let listener = match tokio::net::TcpListener::bind("127.0.0.1:0").await {
                    Ok(l) => l,
                    Err(e) => {
                        let _ = boot_tx.send(Err(format!("Không mở được cổng nội bộ: {e}")));
                        return;
                    }
                };
                let addr = match listener.local_addr() {
                    Ok(a) => a,
                    Err(e) => {
                        let _ = boot_tx.send(Err(format!("Không đọc được địa chỉ cục bộ: {e}")));
                        return;
                    }
                };

                // Build state + spawn dedicated engine worker thread (CPU default, 20s idle release).
                let (dummy_tx, _) = tokio::sync::mpsc::channel(1);
                let (mut state, meta) = DesktopState::new(
                    server_home.clone(),
                    server_downloads,
                    server_token,
                    &initial_cfg,
                    dummy_tx,
                    server_loaded.clone(),
                );
                let worker_tx = spawn_engine_worker(initial_cfg, meta, server_loaded);
                state.tx = worker_tx;

                let router = build_router(state.clone());
                let _ = boot_tx.send(Ok((addr, state)));
                let _ = axum::serve(listener, router).await;
            });
        })
        .expect("spawn vieneu-desktop-ipc thread");

    let (addr, state) = match boot_rx.blocking_recv() {
        Ok(Ok(pair)) => pair,
        Ok(Err(err)) => {
            eprintln!("VieNeu TTS Rust khởi động thất bại: {err}");
            std::process::exit(1);
        }
        Err(_) => {
            eprintln!("VieNeu TTS Rust không nhận được phản hồi từ tiến trình nền.");
            std::process::exit(1);
        }
    };

    if args.check_boot {
        println!(
            "OK port={} cpu_default={} auto_release={}",
            addr.port(),
            !state.read_meta().want_cuda,
            state.read_meta().idle_timeout_secs > 0
        );
        shutdown_worker(&state);
        return;
    }

    let launch_url = format!("http://127.0.0.1:{}/?s={}", addr.port(), session_token);
    run_desktop_window(&home, &launch_url, &state, initial_is_dark);
    shutdown_worker(&state);
}

fn shutdown_worker(state: &DesktopState) {
    let (rtx, rrx) = oneshot::channel();
    if state.tx.blocking_send(EngineCmd::Unload { reply: rtx }).is_ok() {
        let _ = rrx.blocking_recv();
    }
    let _ = state;
}

#[cfg(any(
    target_os = "windows",
    target_os = "macos",
    all(target_os = "linux", feature = "linux-webview")
))]
#[derive(Debug, Clone)]
enum WindowUserEvent {
    Drag,
    Minimize,
    ToggleMaximize,
    Close,
    SetTheme(bool), // true = dark, false = light
    OpenUrl(String),
}

#[cfg(any(
    target_os = "windows",
    target_os = "macos",
    all(target_os = "linux", feature = "linux-webview")
))]
fn open_external_url(url: &str) {
    let trimmed = url.trim();
    if !trimmed.starts_with("https://")
        || trimmed.contains(['\r', '\n', '\0'])
        || trimmed.len() > 2048
    {
        return;
    }
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let _ = std::process::Command::new("rundll32.exe")
            .args(["url.dll,FileProtocolHandler", trimmed])
            .creation_flags(CREATE_NO_WINDOW)
            .spawn();
    }
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("open").arg(trimmed).spawn();
    }
    #[cfg(all(target_os = "linux", feature = "linux-webview"))]
    {
        let _ = std::process::Command::new("xdg-open").arg(trimmed).spawn();
    }
}

#[cfg(any(
    target_os = "windows",
    target_os = "macos",
    all(target_os = "linux", feature = "linux-webview")
))]
fn run_desktop_window(
    home: &PathBuf,
    launch_url: &str,
    state: &DesktopState,
    initial_is_dark: bool,
) {
    use tao::{
        dpi::LogicalSize,
        event::{Event, WindowEvent},
        event_loop::{ControlFlow, EventLoopBuilder},
        window::{Theme, WindowBuilder},
    };
    use wry::{PermissionKind, PermissionResponse, WebContext, WebViewBuilder};

    let event_loop = EventLoopBuilder::<WindowUserEvent>::with_user_event().build();
    let proxy = event_loop.create_proxy();
    let window_title = format!("VieNeu TTS Rust v{}", env!("CARGO_PKG_VERSION"));

    #[allow(unused_mut)]
    let mut wb = WindowBuilder::new()
        .with_title(&window_title)
        .with_inner_size(LogicalSize::new(1240.0, 820.0))
        .with_min_inner_size(LogicalSize::new(920.0, 620.0))
        .with_theme(Some(if initial_is_dark {
            Theme::Dark
        } else {
            Theme::Light
        }));

    #[cfg(target_os = "windows")]
    let chrome_mode = {
        use tao::platform::windows::WindowBuilderExtWindows;
        wb = wb.with_decorations(false).with_undecorated_shadow(true);
        "custom"
    };

    #[cfg(target_os = "macos")]
    let chrome_mode = {
        use tao::{dpi::LogicalPosition, platform::macos::WindowBuilderExtMacOS};
        wb = wb
            .with_titlebar_transparent(true)
            .with_title_hidden(true)
            .with_fullsize_content_view(true)
            .with_traffic_light_inset(LogicalPosition::new(16.0, 20.0));
        "macos-overlay"
    };

    #[cfg(all(target_os = "linux", feature = "linux-webview"))]
    let chrome_mode = {
        wb = wb.with_decorations(false);
        "custom"
    };

    let window = wb.build(&event_loop).expect("create desktop window");

    let init_script = format!(
        "window.__VIENEU_WINDOW_CHROME__ = \"{chrome_mode}\";\n\
         if (document.documentElement) document.documentElement.setAttribute('data-window-chrome', '{chrome_mode}');\n\
         document.addEventListener('DOMContentLoaded', function() {{ document.documentElement.setAttribute('data-window-chrome', '{chrome_mode}'); }}, {{ once: true }});"
    );

    let mut web_context = WebContext::new(Some(home.join("webview_data")));
    let builder = WebViewBuilder::new_with_web_context(&mut web_context)
        .with_url(launch_url)
        .with_initialization_script(&init_script)
        .with_autoplay(true)
        .with_clipboard(true)
        .with_ipc_handler(move |req| {
            let body = req.body().trim();
            let cmd = if let Some(url) = body.strip_prefix("open:") {
                Some(WindowUserEvent::OpenUrl(url.to_string()))
            } else {
                match body {
                    "win:drag" => Some(WindowUserEvent::Drag),
                    "win:minimize" => Some(WindowUserEvent::Minimize),
                    "win:toggle_maximize" => Some(WindowUserEvent::ToggleMaximize),
                    "win:close" => Some(WindowUserEvent::Close),
                    "win:theme:dark" => Some(WindowUserEvent::SetTheme(true)),
                    "win:theme:light" => Some(WindowUserEvent::SetTheme(false)),
                    _ => None,
                }
            };
            if let Some(ev) = cmd {
                let _ = proxy.send_event(ev);
            }
        })
        .with_permission_handler(|kind| match kind {
            PermissionKind::Microphone => PermissionResponse::Allow,
            _ => PermissionResponse::Default,
        });

    #[cfg(any(target_os = "windows", target_os = "macos"))]
    let webview = builder.build(&window).expect("create native webview");

    #[cfg(all(target_os = "linux", feature = "linux-webview"))]
    let webview = {
        use tao::platform::unix::WindowExtUnix;
        use wry::WebViewBuilderExtUnix;
        let vbox = window.default_vbox().expect("gtk default vbox");
        builder.build_gtk(vbox).expect("create webkitgtk webview")
    };

    let state_for_close = state.clone();
    let mut last_maximized = window.is_maximized();
    event_loop.run(move |event, _, control_flow| {
        *control_flow = ControlFlow::Wait;
        match event {
            Event::WindowEvent {
                event: WindowEvent::CloseRequested,
                ..
            } => {
                shutdown_worker(&state_for_close);
                *control_flow = ControlFlow::Exit;
            }
            Event::WindowEvent {
                event: WindowEvent::Resized(_),
                ..
            } => {
                let cur = window.is_maximized();
                if cur != last_maximized {
                    last_maximized = cur;
                    let _ = webview.evaluate_script(&format!(
                        "window.__VIENEU_SET_MAXIMIZED__ && window.__VIENEU_SET_MAXIMIZED__({cur});"
                    ));
                }
            }
            Event::UserEvent(user_ev) => match user_ev {
                WindowUserEvent::Drag => {
                    let _ = window.drag_window();
                }
                WindowUserEvent::Minimize => {
                    window.set_minimized(true);
                }
                WindowUserEvent::ToggleMaximize => {
                    let next = !window.is_maximized();
                    window.set_maximized(next);
                    last_maximized = next;
                    let _ = webview.evaluate_script(&format!(
                        "window.__VIENEU_SET_MAXIMIZED__ && window.__VIENEU_SET_MAXIMIZED__({next});"
                    ));
                }
                WindowUserEvent::Close => {
                    shutdown_worker(&state_for_close);
                    *control_flow = ControlFlow::Exit;
                }
                WindowUserEvent::SetTheme(is_dark) => {
                    window.set_theme(Some(if is_dark { Theme::Dark } else { Theme::Light }));
                }
                WindowUserEvent::OpenUrl(url) => {
                    open_external_url(&url);
                }
            },
            _ => {}
        }
    });
}

#[cfg(all(target_os = "linux", not(feature = "linux-webview")))]
fn run_desktop_window(
    home: &PathBuf,
    launch_url: &str,
    state: &DesktopState,
    _initial_is_dark: bool,
) {
    use std::time::Duration;
    let profile_dir = home.join("desktop_profile");
    let _ = std::fs::create_dir_all(&profile_dir);
    let profile_arg = format!("--user-data-dir={}", profile_dir.to_string_lossy());
    let app_arg = format!("--app={launch_url}");

    let candidates = [
        "google-chrome",
        "chromium",
        "chromium-browser",
        "brave-browser",
        "microsoft-edge",
    ];
    let mut child_opt = None;
    for bin in candidates {
        if let Ok(child) = std::process::Command::new(bin)
            .arg(&app_arg)
            .arg("--window-size=1240,820")
            .arg(&profile_arg)
            .arg("--no-first-run")
            .arg("--no-default-browser-check")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
        {
            child_opt = Some(child);
            break;
        }
    }

    if child_opt.is_none() {
        let _ = std::process::Command::new("xdg-open")
            .arg(launch_url)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn();
    }

    // Monitor window lifecycle via heartbeat / close beacon so the background process exits cleanly.
    let mut started = std::time::Instant::now();
    loop {
        std::thread::sleep(Duration::from_secs(1));
        if state.heartbeat.is_closed() {
            break;
        }
        if let Some(ref mut child) = child_opt
            && let Ok(Some(_)) = child.try_wait()
        {
            // Browser app window exited; wait briefly in case it handed off to another tab.
            std::thread::sleep(Duration::from_millis(800));
            if !state.heartbeat.saw_any_ping()
                || state.heartbeat.idle_since_last_ping() > Duration::from_secs(4)
            {
                break;
            }
            started = std::time::Instant::now();
        }
        if state.heartbeat.saw_any_ping()
            && state.heartbeat.idle_since_last_ping() > Duration::from_secs(15)
        {
            break;
        }
        if !state.heartbeat.saw_any_ping() && started.elapsed() > Duration::from_secs(30) {
            // No browser window connected within 30s (e.g., headless environment).
            break;
        }
    }
}
