#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod adapters;
mod config;
mod deck;
mod gitinfo;
mod gpu;
mod gpuproc;
mod persist;
mod sysmon;
mod win;

use deck::{Deck, Snapshot};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};
use tauri::menu::{CheckMenuItem, Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Emitter, LogicalSize, Manager, PhysicalPosition, RunEvent, State, WebviewWindow, WindowEvent, Wry};

const WIDTH: f64 = 384.0;

#[derive(Clone)]
struct Shared(Arc<Mutex<Deck>>);
impl Shared {
    fn lock(&self) -> MutexGuard<'_, Deck> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
}

struct PinItem(CheckMenuItem<Wry>);

/// The content height the page last asked for (CSS px), re-applied when the window lands on a
/// monitor with a different display scale (the page doesn't notice those moves itself).
struct ContentHeight(Mutex<f64>);

/// The widget lives on the desktop layer, under every window. Opening it (launch, tray,
/// Ctrl+Alt+D) raises it above everything and focuses it; when it loses focus it sinks
/// back to the desktop. Pinned means always on top instead.
struct Peek {
    raised: AtomicBool,
    /// Was DevDeck the app in use at the last check (every 150 ms)?
    was_ours: AtomicBool,
    blurred_at: Mutex<Option<Instant>>,
    /// Started by the Startup-folder shortcut: appear on the desktop without jumping in front.
    startup: bool,
}

// ---------------------------------------------------------------- commands

#[tauri::command]
fn snapshot(deck: State<'_, Shared>) -> Snapshot {
    let mut d = deck.lock();
    match d.last.clone() {
        Some(s) => s,
        None => d.tick(),
    }
}

#[tauri::command]
fn start(deck: State<'_, Shared>, id: String) -> Result<(), String> {
    deck.lock().start(&id)
}

#[tauri::command]
fn stop(deck: State<'_, Shared>, id: String) -> Result<(), String> {
    deck.lock().stop(&id)
}

#[tauri::command]
fn restart(deck: State<'_, Shared>, id: String) -> Result<(), String> {
    deck.lock().restart(&id)
}

#[tauri::command]
fn stop_all(deck: State<'_, Shared>) {
    deck.lock().stop_all();
}

#[tauri::command]
fn kill_external(deck: State<'_, Shared>, id: String) -> Result<(), String> {
    deck.lock().kill_external(&id)
}

#[tauri::command]
fn tail_log(id: String, lines: usize) -> Vec<String> {
    deck::tail_log(&id, lines.min(400))
}

#[tauri::command]
fn open_url(deck: State<'_, Shared>, id: String) -> Result<(), String> {
    let d = deck.lock();
    let url = d
        .last
        .as_ref()
        .and_then(|s| s.projects.iter().find(|p| p.id == id))
        .and_then(|p| p.url.clone())
        .or_else(|| d.project(&id).and_then(|p| p.url))
        .ok_or("No url set for this project in projects.json.")?;
    drop(d);
    if win::shell_open(&url) {
        Ok(())
    } else {
        Err(format!("Windows couldn't open {url}."))
    }
}

#[tauri::command]
fn open_dir(deck: State<'_, Shared>, id: String) -> Result<(), String> {
    let p = deck.lock().project(&id).ok_or("Unknown project.")?;
    win::shell_open(&p.dir.display().to_string());
    Ok(())
}

#[tauri::command]
fn open_terminal(deck: State<'_, Shared>, id: String) -> Result<(), String> {
    let p = deck.lock().project(&id).ok_or("Unknown project.")?;
    let wt = std::process::Command::new("wt.exe").arg("-d").arg(&p.dir).spawn();
    if wt.is_err() {
        std::process::Command::new("cmd.exe")
            .args(["/c", "start", "", "/d"])
            .arg(&p.dir)
            .arg("powershell.exe")
            .creation_flags_no_window()
            .spawn()
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

trait NoWindow {
    fn creation_flags_no_window(&mut self) -> &mut Self;
}
impl NoWindow for std::process::Command {
    fn creation_flags_no_window(&mut self) -> &mut Self {
        use std::os::windows::process::CommandExt;
        self.creation_flags(win::CREATE_NO_WINDOW_FLAG)
    }
}

#[tauri::command]
fn open_log(id: String) -> Result<(), String> {
    let path = deck::log_path(&id);
    if !path.exists() {
        return Err("No log yet: it's written the first time the server starts.".into());
    }
    open_text(&path.display().to_string());
    Ok(())
}

fn open_text(path: &str) {
    if !win::shell_open(path) {
        let _ = std::process::Command::new("notepad.exe").arg(path).spawn();
    }
}

#[tauri::command]
fn open_config(deck: State<'_, Shared>) {
    let path = deck.lock().config_path();
    open_text(&path.display().to_string());
}

#[tauri::command]
fn open_logs() {
    let _ = std::fs::create_dir_all(deck::logs_dir());
    win::shell_open(&deck::logs_dir().display().to_string());
}

/// The page asks for the height its content needs; the window follows (up to the screen).
#[tauri::command]
fn fit(window: WebviewWindow, height: f64) -> f64 {
    *window.state::<ContentHeight>().0.lock().unwrap_or_else(|e| e.into_inner()) = height;
    apply_size(&window, height)
}

/// Size the window to `height` CSS pixels of content at the monitor's current scale.
fn apply_size(window: &WebviewWindow, height: f64) -> f64 {
    let max = window
        .current_monitor()
        .ok()
        .flatten()
        .map(|m| m.size().height as f64 / m.scale_factor() - 48.0)
        .unwrap_or(900.0);
    let h = height.clamp(80.0, max.max(200.0)).ceil();
    let _ = window.set_size(LogicalSize::new(WIDTH, h));
    h
}

#[tauri::command]
fn ready(app: AppHandle, window: WebviewWindow) {
    if app.state::<Peek>().startup {
        let _ = window.show();
    } else {
        summon(&app);
    }
}

#[tauri::command]
fn hide(app: AppHandle) {
    hide_window(&app);
}

#[tauri::command]
fn set_pinned(app: AppHandle, deck: State<'_, Shared>, pinned: bool) {
    apply_pinned(&app, pinned);
    let mut d = deck.lock();
    d.persist.pinned = pinned;
    d.mark_dirty();
}

#[tauri::command]
fn quit(app: AppHandle) {
    app.exit(0);
}

// ---------------------------------------------------------------- window & tray

fn apply_pinned(app: &AppHandle, pinned: bool) {
    if let Some(w) = app.get_webview_window("main") {
        if pinned {
            let _ = w.set_always_on_bottom(false);
            let _ = w.set_always_on_top(true);
        } else {
            let _ = w.set_always_on_top(false);
            if win::foreground_is_ours() {
                // stay put while it's being used; sink when focus leaves
                app.state::<Peek>().raised.store(true, Ordering::SeqCst);
            } else {
                let _ = w.set_always_on_bottom(true);
            }
        }
    }
    if let Some(item) = app.try_state::<PinItem>() {
        let _ = item.0.set_checked(pinned);
    }
}

/// Bring the widget in front of every window and give it focus.
fn summon(app: &AppHandle) {
    let Some(w) = app.get_webview_window("main") else { return };
    let pinned = app.state::<Shared>().lock().persist.pinned;
    let _ = w.show();
    let _ = w.unminimize();
    if !pinned {
        let _ = w.set_always_on_bottom(false);
        let _ = w.set_always_on_top(true); // jump above everything...
        let _ = w.set_always_on_top(false); // ...then behave like a normal window until it loses focus
        app.state::<Peek>().raised.store(true, Ordering::SeqCst);
    }
    let _ = w.set_focus();
}

fn hide_window(app: &AppHandle) {
    let Some(w) = app.get_webview_window("main") else { return };
    let _ = w.hide();
    if !app.state::<Shared>().lock().persist.pinned {
        let _ = w.set_always_on_bottom(true);
        app.state::<Peek>().raised.store(false, Ordering::SeqCst);
    }
}

/// Tray click and Ctrl+Alt+D: hide it if you were just using it, otherwise bring it forward.
/// (A tray click takes focus away first, so "just lost focus" counts as "was using it".)
fn toggle_window(app: &AppHandle) {
    let Some(w) = app.get_webview_window("main") else { return };
    let just_left = app
        .state::<Peek>()
        .blurred_at
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .is_some_and(|t| t.elapsed() < Duration::from_millis(500));
    let peek = app.state::<Peek>();
    let in_use = win::foreground_is_ours() || peek.was_ours.load(Ordering::SeqCst) || just_left;
    if w.is_visible().unwrap_or(false) && in_use {
        hide_window(app);
    } else {
        summon(app);
    }
}

/// Last saved spot if it is still on a screen, else the top-right corner of the primary one.
fn place_window(w: &WebviewWindow, saved: Option<[i32; 2]>) {
    let monitors = w.available_monitors().unwrap_or_default();
    if let Some([x, y]) = saved {
        let on_screen = monitors.iter().any(|m| {
            let (p, s) = (m.position(), m.size());
            x >= p.x - 40 && y >= p.y - 10 && x < p.x + s.width as i32 - 80 && y < p.y + s.height as i32 - 80
        });
        if on_screen {
            let _ = w.set_position(PhysicalPosition::new(x, y));
            return;
        }
    }
    if let Ok(Some(m)) = w.primary_monitor() {
        let sf = m.scale_factor();
        let x = m.position().x + m.size().width as i32 - ((WIDTH + 24.0) * sf) as i32;
        let y = m.position().y + (24.0 * sf) as i32;
        let _ = w.set_position(PhysicalPosition::new(x, y));
    }
}

fn build_tray(app: &tauri::App, pinned: bool, hotkey: bool) -> tauri::Result<()> {
    let show_label = if hotkey { "Show DevDeck    Ctrl+Alt+D" } else { "Show DevDeck" };
    let toggle = MenuItem::with_id(app, "show", show_label, true, None::<&str>)?;
    let hide = MenuItem::with_id(app, "hide", "Hide DevDeck", true, None::<&str>)?;
    let pin = CheckMenuItem::with_id(app, "pin", "Keep on top of windows", true, pinned, None::<&str>)?;
    let stop_all = MenuItem::with_id(app, "stopall", "Stop all servers", true, None::<&str>)?;
    let edit = MenuItem::with_id(app, "config", "Edit projects.json", true, None::<&str>)?;
    let logs = MenuItem::with_id(app, "logs", "Open logs folder", true, None::<&str>)?;
    let quit = MenuItem::with_id(app, "quit", "Quit DevDeck and stop its servers", true, None::<&str>)?;
    let sep = PredefinedMenuItem::separator(app)?;
    let sep2 = PredefinedMenuItem::separator(app)?;
    let menu = Menu::with_items(app, &[&toggle, &hide, &pin, &sep, &stop_all, &edit, &logs, &sep2, &quit])?;
    app.manage(PinItem(pin));

    TrayIconBuilder::with_id("main")
        .icon(app.default_window_icon().cloned().expect("icon"))
        .tooltip("DevDeck")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| {
            let deck = app.state::<Shared>();
            match event.id.as_ref() {
                "show" => summon(app),
                "hide" => hide_window(app),
                "pin" => {
                    let pinned = {
                        let mut d = deck.lock();
                        d.persist.pinned = !d.persist.pinned;
                        d.mark_dirty();
                        d.persist.pinned
                    };
                    apply_pinned(app, pinned);
                    let _ = app.emit("pinned", pinned);
                }
                "stopall" => deck.lock().stop_all(),
                "config" => {
                    let path = deck.lock().config_path();
                    open_text(&path.display().to_string());
                }
                "logs" => open_logs(),
                "quit" => app.exit(0),
                _ => {}
            }
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } = event {
                toggle_window(tray.app_handle());
            }
        })
        .build(app)?;
    Ok(())
}

/// When you switch to another app, a raised (unpinned) widget sinks back to the desktop layer.
fn spawn_focus_watch(app: AppHandle) {
    let _ = std::thread::Builder::new().name("focus".into()).spawn(move || loop {
        std::thread::sleep(Duration::from_millis(150));
        let ours = win::foreground_is_ours();
        let peek = app.state::<Peek>();
        if peek.was_ours.swap(ours, Ordering::SeqCst) && !ours {
            *peek.blurred_at.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
            let pinned = app.state::<Shared>().lock().persist.pinned;
            if !pinned && peek.raised.swap(false, Ordering::SeqCst) {
                if let Some(w) = app.get_webview_window("main") {
                    let _ = w.set_always_on_bottom(true);
                }
            }
        }
    });
}

fn spawn_sampler(app: AppHandle, deck: Shared) {
    std::thread::Builder::new()
        .name("sampler".into())
        .spawn(move || {
            let mut tip = String::new();
            loop {
                let t = Instant::now();
                let snap = deck.lock().tick();
                let live = snap.projects.iter().filter(|p| matches!(p.status, "live" | "booting")).count();
                let new_tip = match live {
                    0 => "DevDeck: nothing running".to_string(),
                    1 => "DevDeck: 1 server running".to_string(),
                    n => format!("DevDeck: {n} servers running"),
                };
                if new_tip != tip {
                    if let Some(tray) = app.tray_by_id("main") {
                        let _ = tray.set_tooltip(Some(&new_tip));
                    }
                    tip = new_tip;
                }
                let _ = app.emit("tick", &snap);
                std::thread::sleep(Duration::from_millis(1000).saturating_sub(t.elapsed()));
            }
        })
        .expect("sampler thread");
}

fn main() {
    // a second launch asks the running widget to come forward, then exits
    let args: Vec<String> = std::env::args().collect();
    let Some(bells) = win::single_instance(args.iter().any(|a| a == "--quit")) else { return };
    let startup = args.iter().any(|a| a == "--startup");
    let shared = Shared(Arc::new(Mutex::new(Deck::new())));
    let on_exit = shared.clone();

    let app = tauri::Builder::default()
        .manage(shared.clone())
        .manage(ContentHeight(Mutex::new(0.0)))
        .manage(Peek { raised: AtomicBool::new(false), was_ours: AtomicBool::new(false), blurred_at: Mutex::new(None), startup })
        .invoke_handler(tauri::generate_handler![
            snapshot, start, stop, restart, stop_all, kill_external, tail_log, open_url, open_dir, open_terminal, open_log,
            open_config, open_logs, fit, ready, hide, set_pinned, quit
        ])
        .setup(move |app| {
            let (saved, pinned) = {
                let d = shared.lock();
                (d.persist.window, d.persist.pinned)
            };
            let h = app.handle().clone();
            win::on_event(bells.summon, move || summon(&h));
            let h = app.handle().clone();
            win::on_event(bells.quit, move || h.exit(0));
            let h = app.handle().clone();
            let hotkey = win::on_hotkey(move || toggle_window(&h));
            spawn_focus_watch(app.handle().clone());
            build_tray(app, pinned, hotkey)?;
            if let Some(w) = app.get_webview_window("main") {
                place_window(&w, saved);
            }
            apply_pinned(app.handle(), pinned);
            spawn_sampler(app.handle().clone(), shared.clone());
            // if the page never reports in, show the window anyway
            let handle = app.handle().clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_secs(4));
                if let Some(w) = handle.get_webview_window("main") {
                    if !w.is_visible().unwrap_or(true) {
                        let _ = w.show();
                    }
                }
            });
            Ok(())
        })
        .on_window_event(|window, event| match event {
            WindowEvent::CloseRequested { api, .. } => {
                api.prevent_close();
                hide_window(window.app_handle());
            }
            WindowEvent::ScaleFactorChanged { .. } => {
                // let Windows finish its own DPI resize first, then restore our size
                let app = window.app_handle().clone();
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(60));
                    let h = *app.state::<ContentHeight>().0.lock().unwrap_or_else(|e| e.into_inner());
                    if let (Some(w), true) = (app.get_webview_window("main"), h > 0.0) {
                        apply_size(&w, h);
                    }
                });
            }
            WindowEvent::Moved(pos) => {
                let deck = window.state::<Shared>();
                let mut d = deck.lock();
                d.persist.window = Some([pos.x, pos.y]);
                d.mark_dirty();
            }
            _ => {}
        })
        .build(tauri::generate_context!())
        .expect("error while building DevDeck");

    app.run(move |_app, event| {
        if let RunEvent::Exit = event {
            on_exit.lock().shutdown();
        }
    });
}
