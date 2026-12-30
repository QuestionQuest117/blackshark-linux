mod audio_setup;
mod autostart;
mod pipewire;

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::Result;
use blackshark_client::HeadsetProxy;
use slint::{ComponentHandle, ModelRc, VecModel};
use zbus::{fdo::RequestNameFlags, Connection};

/// Sliders emit every intermediate value while dragging; only send once they settle.
const SLIDER_DEBOUNCE: std::time::Duration = std::time::Duration::from_millis(150);

slint::include_modules!();

const GUI_NAME: &str = "net.blackshark1.Gui";
const GUI_PATH: &str = "/net/blackshark1/Gui";

/// Lets a second blackshark-gui bring this one to the front instead of opening again, and
/// the tray close it.
struct GuiInterface {
    window: slint::Weak<MainWindow>,
}

#[zbus::interface(name = "net.blackshark1.Gui")]
impl GuiInterface {
    fn show(&self) {
        let w = self.window.clone();
        slint::invoke_from_event_loop(move || {
            if let Some(win) = w.upgrade() {
                // Wayland has no way to raise a window; mapping it again puts it on top.
                let _ = win.hide();
                let _ = win.show();
                win.window().set_minimized(false);
            }
        })
        .ok();
    }

    /// Close as if the window was closed, so the PipeWire sinks are removed.
    fn quit(&self) {
        eprintln!("blackshark-gui: closing, the tray was quit");
        let _ = slint::quit_event_loop();
    }
}

/// Claim the GUI's bus name. Returns false if another instance is running; it is shown.
async fn claim_single_instance(conn: &Connection, window: &MainWindow) -> Result<bool> {
    let window = window.as_weak();
    conn.object_server()
        .at(GUI_PATH, GuiInterface { window })
        .await?;
    match conn
        .request_name_with_flags(GUI_NAME, RequestNameFlags::DO_NOT_QUEUE)
        .await
    {
        Ok(_) => Ok(true),
        Err(zbus::Error::NameTaken) => {
            eprintln!("blackshark-gui: already running, showing that window");
            conn.call_method(Some(GUI_NAME), GUI_PATH, Some(GUI_NAME), "Show", &())
                .await?;
            Ok(false)
        }
        Err(e) => Err(e.into()),
    }
}

async fn fetch_streams() -> Vec<SinkInputRow> {
    pipewire::list_sink_inputs()
        .await
        .into_iter()
        .map(|s| SinkInputRow {
            id: s.id as i32,
            name: s.app_name.into(),
            route: s.route.into(),
        })
        .collect()
}

async fn refresh_routing(
    rules: &Arc<Mutex<HashMap<String, String>>>,
    window_weak: &slint::Weak<MainWindow>,
) {
    let streams = fetch_streams().await;
    let rules_vec: Vec<RouteRule> = rules
        .lock()
        .unwrap()
        .iter()
        .map(|(name, route)| RouteRule {
            app_name: name.as_str().into(),
            route: route.as_str().into(),
        })
        .collect();
    let w = window_weak.clone();
    slint::invoke_from_event_loop(move || {
        if let Some(win) = w.upgrade() {
            win.set_streams(ModelRc::new(VecModel::from(streams)));
            win.set_rules(ModelRc::new(VecModel::from(rules_vec)));
        }
    })
    .ok();
}

async fn systemctl(args: &[&str]) {
    let _ = tokio::process::Command::new("systemctl")
        .arg("--user")
        .args(args)
        .status()
        .await;
}

async fn daemon_status() -> String {
    let out = tokio::process::Command::new("systemctl")
        .args(["--user", "is-active", "blacksharkd"])
        .output()
        .await;
    match out {
        Ok(o) => String::from_utf8(o.stdout)
            .unwrap_or_default()
            .trim()
            .to_owned(),
        Err(_) => "unknown".to_owned(),
    }
}

const REPLUG_NOTE: &str = "Unplug the dongle and plug it back in to apply this.";

/// Show whether the Game and Chat outputs can be set up. `message` replaces the note, which
/// otherwise stays until the state changes.
fn show_outputs_setup(
    outputs: audio_setup::Outputs,
    message: Option<String>,
    window_weak: &slint::Weak<MainWindow>,
) {
    use audio_setup::Setup;
    let w = window_weak.clone();
    slint::invoke_from_event_loop(move || {
        let Some(win) = w.upgrade() else { return };
        win.set_outputs_active(outputs.active);
        let (state, replug) = match outputs.setup {
            Setup::None(_) => (OutputsSetup::None, false),
            Setup::Offer => (OutputsSetup::Offer, false),
            Setup::Installed { replug } => (OutputsSetup::Installed, replug),
        };
        if let Some(message) = message {
            win.set_outputs_note(message.into());
        } else if replug {
            win.set_outputs_note(REPLUG_NOTE.into());
        } else if win.get_outputs_setup() != state || win.get_outputs_note() == REPLUG_NOTE {
            win.set_outputs_note("".into());
        }
        win.set_outputs_setup(state);
    })
    .ok();
}

/// Create null sinks and loopbacks; returns the list of module IDs created.
async fn setup_sinks(mix: u8) -> Vec<u32> {
    let mut modules = Vec::new();
    pipewire::cleanup_stale_sinks().await;
    let Some(headset_sink) = pipewire::find_headset_sink().await else {
        eprintln!("blackshark-gui: could not find headset sink — game/chat mix unavailable");
        return modules;
    };
    for (name, desc) in [
        ("blackshark-game", "BlackShark-Game"),
        ("blackshark-chat", "BlackShark-Chat"),
    ] {
        match pipewire::load_null_sink(name, desc).await {
            Ok(id) => modules.push(id),
            Err(e) => {
                eprintln!("blackshark-gui: failed to create {name} sink: {e}");
                return modules;
            }
        }
        let monitor = format!("{name}.monitor");
        match pipewire::load_loopback(&monitor, &headset_sink).await {
            Ok(id) => modules.push(id),
            Err(e) => eprintln!("blackshark-gui: failed to create {name} loopback: {e}"),
        }
    }
    pipewire::apply_mix_volumes(mix).await;
    modules
}

#[tokio::main]
async fn main() -> Result<()> {
    let conn = Connection::session().await?;
    let window = MainWindow::new()?;
    if !claim_single_instance(&conn, &window).await? {
        return Ok(());
    }
    window.set_app_version(env!("CARGO_PKG_VERSION").into());

    // PipeWire state owned by the GUI process.
    let modules: Arc<Mutex<Vec<u32>>> = Arc::new(Mutex::new(Vec::new()));
    let rules: Arc<Mutex<HashMap<String, String>>> = Arc::new(Mutex::new(HashMap::new()));
    let current_mix: Arc<AtomicU8> = Arc::new(AtomicU8::new(50));
    let pipewire_enabled: Arc<AtomicBool> = Arc::new(AtomicBool::new(false));

    // Load initial state from daemon.
    if let Ok(proxy) = HeadsetProxy::new(&conn).await {
        window.set_eq_refresh(proxy.eq_refresh().await.unwrap_or(true));
        if let Ok(connected) = proxy.connected().await {
            window.set_connected(connected);
            if connected {
                window.set_battery_pct(proxy.battery_percentage().await.unwrap_or(0) as i32);
                window.set_eq_preset(proxy.eq_preset().await.unwrap_or(0) as i32);
                window.set_game_chat_mix(50);
                window.set_sidetone(proxy.sidetone().await.unwrap_or(0) as i32);
                window.set_anc_enabled(proxy.anc_enabled().await.unwrap_or(false));
                window.set_anc_level(proxy.anc_level().await.unwrap_or(1) as i32);
                window.set_power_savings(proxy.power_savings_minutes().await.unwrap_or(0) as i32);
            }
        }
    }

    // Initial routing view.
    window.set_streams(ModelRc::new(VecModel::from(fetch_streams().await)));
    window.set_rules(ModelRc::new(VecModel::from(Vec::<RouteRule>::new())));

    // Initial daemon status.
    window.set_daemon_status(daemon_status().await.into());

    // Poll daemon status every 5s so the Advanced tab stays current.
    {
        let window_weak = window.as_weak();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(5));
            loop {
                interval.tick().await;
                let status = daemon_status().await;
                let w = window_weak.clone();
                slint::invoke_from_event_loop(move || {
                    if let Some(win) = w.upgrade() {
                        win.set_daemon_status(status.into());
                    }
                })
                .ok();
            }
        });
    }

    // Watch for a dongle whose Game and Chat outputs are not set up.
    window.set_outputs_rule(audio_setup::RULE.trim_end().into());
    window.set_outputs_rule_path(audio_setup::RULE_PATH.into());
    let outputs_busy = Arc::new(tokio::sync::Mutex::new(()));
    {
        let window_weak = window.as_weak();
        let outputs_busy = outputs_busy.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(5));
            let mut last = None;
            loop {
                interval.tick().await;
                let _guard = outputs_busy.lock().await;
                let outputs = audio_setup::detect().await;
                if last != Some(outputs) {
                    eprintln!("blackshark-gui: game/chat outputs: {outputs:?}");
                    show_outputs_setup(outputs, None, &window_weak);
                    last = Some(outputs);
                }
            }
        });
    }

    for install in [true, false] {
        let window_weak = window.as_weak();
        let outputs_busy = outputs_busy.clone();
        let run = move || {
            let window_weak = window_weak.clone();
            let outputs_busy = outputs_busy.clone();
            if let Some(win) = window_weak.upgrade() {
                win.set_outputs_busy(true);
                win.set_outputs_note("".into());
            }
            tokio::spawn(async move {
                let _guard = outputs_busy.lock().await;
                let result = if install {
                    audio_setup::install().await
                } else {
                    audio_setup::remove().await
                };
                let message = match result {
                    Ok(()) if install => format!("Done. {REPLUG_NOTE}"),
                    Ok(()) => format!("Removed. {REPLUG_NOTE}"),
                    Err(e) => {
                        eprintln!("blackshark-gui: game/chat outputs: {e:#}");
                        format!("Not done: {e:#}")
                    }
                };
                show_outputs_setup(audio_setup::detect().await, Some(message), &window_weak);
                let w = window_weak.clone();
                slint::invoke_from_event_loop(move || {
                    if let Some(win) = w.upgrade() {
                        win.set_outputs_busy(false);
                    }
                })
                .ok();
            });
        };
        if install {
            window.on_install_outputs(run);
        } else {
            window.on_remove_outputs(run);
        }
    }

    // Tail daemon logs in the background.
    {
        let log_buffer: Arc<Mutex<VecDeque<String>>> = Arc::new(Mutex::new(VecDeque::new()));
        let window_weak = window.as_weak();
        tokio::spawn(async move {
            use tokio::io::AsyncBufReadExt;
            let mut child = match tokio::process::Command::new("journalctl")
                .args([
                    "--user",
                    "-u",
                    "blacksharkd",
                    "-f",
                    "-n",
                    "100",
                    "--no-pager",
                ])
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::null())
                .spawn()
            {
                Ok(c) => c,
                Err(e) => {
                    eprintln!("journalctl spawn failed: {e}");
                    return;
                }
            };

            let stdout = child.stdout.take().unwrap();
            let mut lines = tokio::io::BufReader::new(stdout).lines();

            while let Ok(Some(line)) = lines.next_line().await {
                {
                    let mut buf = log_buffer.lock().unwrap();
                    buf.push_front(line);
                    if buf.len() > 200 {
                        buf.pop_back();
                    }
                }
                let strings: Vec<String> = log_buffer.lock().unwrap().iter().cloned().collect();
                let w = window_weak.clone();
                slint::invoke_from_event_loop(move || {
                    if let Some(win) = w.upgrade() {
                        let items: Vec<LogLine> = strings
                            .iter()
                            .map(|s| LogLine {
                                text: s.as_str().into(),
                            })
                            .collect();
                        win.set_log_lines(ModelRc::new(VecModel::from(items)));
                    }
                })
                .ok();
            }
        });
    }

    // Wire up headset-control callbacks (go via D-Bus as before).
    {
        let conn = conn.clone();
        window.on_set_eq(move |preset| {
            let conn = conn.clone();
            tokio::spawn(async move {
                if let Ok(proxy) = HeadsetProxy::new(&conn).await {
                    let _ = proxy.set_eq(preset as u8).await;
                }
            });
        });
    }

    {
        let conn = conn.clone();
        window.on_set_eq_refresh(move |enabled| {
            let conn = conn.clone();
            tokio::spawn(async move {
                if let Ok(proxy) = HeadsetProxy::new(&conn).await {
                    let _ = proxy.set_eq_refresh(enabled).await;
                }
            });
        });
    }

    {
        let conn = conn.clone();
        let generation = Arc::new(AtomicU64::new(0));
        window.on_set_sidetone(move |level| {
            let conn = conn.clone();
            let generation = generation.clone();
            let mine = generation.fetch_add(1, Ordering::SeqCst) + 1;
            tokio::spawn(async move {
                tokio::time::sleep(SLIDER_DEBOUNCE).await;
                if generation.load(Ordering::SeqCst) != mine {
                    return;
                }
                if let Ok(proxy) = HeadsetProxy::new(&conn).await {
                    let _ = proxy.set_sidetone(level as u8).await;
                }
            });
        });
    }

    {
        let conn = conn.clone();
        let generation = Arc::new(AtomicU64::new(0));
        window.on_set_anc(move |enabled, level| {
            let conn = conn.clone();
            let generation = generation.clone();
            let mine = generation.fetch_add(1, Ordering::SeqCst) + 1;
            tokio::spawn(async move {
                tokio::time::sleep(SLIDER_DEBOUNCE).await;
                if generation.load(Ordering::SeqCst) != mine {
                    return;
                }
                if let Ok(proxy) = HeadsetProxy::new(&conn).await {
                    let _ = proxy.set_anc(enabled, level as u8).await;
                }
            });
        });
    }

    {
        let conn = conn.clone();
        window.on_set_power_savings(move |minutes| {
            let conn = conn.clone();
            tokio::spawn(async move {
                if let Ok(proxy) = HeadsetProxy::new(&conn).await {
                    let _ = proxy.set_power_savings(minutes as u8).await;
                }
            });
        });
    }

    // Game/chat mix — handled locally, no D-Bus round-trip needed.
    {
        let current_mix = current_mix.clone();
        window.on_set_game_chat_mix(move |mix| {
            let mix = mix as u8;
            current_mix.store(mix, Ordering::Relaxed);
            tokio::spawn(async move {
                pipewire::apply_mix_volumes(mix).await;
            });
        });
    }

    // Routing callbacks — handled locally.
    {
        let rules = rules.clone();
        let window_weak = window.as_weak();
        window.on_set_route(move |id, route| {
            let rules = rules.clone();
            let window_weak = window_weak.clone();
            tokio::spawn(async move {
                let inputs = pipewire::list_sink_inputs().await;
                let Some(input) = inputs.iter().find(|s| s.id == id as u32) else {
                    return;
                };
                let app_name = input.app_name.clone();

                let sink_name = match route.as_str() {
                    "game" => "blackshark-game",
                    "chat" => "blackshark-chat",
                    "" => {
                        rules.lock().unwrap().remove(&app_name);
                        if let Some(headset) = pipewire::find_headset_sink().await {
                            pipewire::move_sink_input(id as u32, &headset).await;
                        }
                        refresh_routing(&rules, &window_weak).await;
                        return;
                    }
                    _ => return,
                };

                rules
                    .lock()
                    .unwrap()
                    .insert(app_name.clone(), route.to_string());
                for inp in inputs.iter().filter(|s| s.app_name == app_name) {
                    pipewire::move_sink_input(inp.id, sink_name).await;
                }
                refresh_routing(&rules, &window_weak).await;
            });
        });
    }

    {
        let rules = rules.clone();
        let window_weak = window.as_weak();
        window.on_remove_rule(move |name| {
            let rules = rules.clone();
            let window_weak = window_weak.clone();
            tokio::spawn(async move {
                rules.lock().unwrap().remove(name.as_str());
                refresh_routing(&rules, &window_weak).await;
            });
        });
    }

    {
        let rules = rules.clone();
        let window_weak = window.as_weak();
        window.on_refresh_streams(move || {
            let rules = rules.clone();
            let window_weak = window_weak.clone();
            tokio::spawn(async move {
                refresh_routing(&rules, &window_weak).await;
            });
        });
    }

    // Background task: watch D-Bus signals and update UI.
    // Also manages PipeWire sink lifecycle on connect/disconnect.
    {
        let window_weak = window.as_weak();
        let conn = conn.clone();
        let modules = modules.clone();
        let current_mix = current_mix.clone();
        let pipewire_enabled = pipewire_enabled.clone();
        tokio::spawn(async move {
            use futures_util::StreamExt;
            let Ok(proxy) = HeadsetProxy::new(&conn).await else {
                return;
            };

            let mut battery_stream = proxy.receive_battery_changed().await.ok();
            let mut connected_stream = proxy.receive_connected_changed().await;
            let mut eq_stream = proxy.receive_eq_preset_changed().await;
            let mut sidetone_stream = proxy.receive_sidetone_changed().await;
            let mut anc_stream = proxy.receive_anc_enabled_changed().await;
            let mut anc_level_stream = proxy.receive_anc_level_changed().await;
            let mut ps_stream = proxy.receive_power_savings_minutes_changed().await;

            loop {
                tokio::select! {
                    Some(sig) = async { battery_stream.as_mut()?.next().await } => {
                        if let Ok(args) = sig.args() {
                            let pct      = args.percentage as i32;
                            let charging = args.charging;
                            let w = window_weak.clone();
                            slint::invoke_from_event_loop(move || {
                                if let Some(win) = w.upgrade() {
                                    win.set_battery_pct(pct);
                                    win.set_charging(charging);
                                }
                            }).ok();
                        }
                    }
                    Some(change) = connected_stream.next() => {
                        if let Ok(val) = change.get().await {
                            let w = window_weak.clone();
                            slint::invoke_from_event_loop(move || {
                                if let Some(win) = w.upgrade() { win.set_connected(val); }
                            }).ok();

                            if pipewire_enabled.load(Ordering::Relaxed) {
                                let has_modules = !modules.lock().unwrap().is_empty();
                                match (has_modules, val) {
                                    (false, true) => {
                                        let mix = current_mix.load(Ordering::Relaxed);
                                        let new_mods = setup_sinks(mix).await;
                                        let active = !new_mods.is_empty();
                                        modules.lock().unwrap().extend(new_mods);
                                        let w = window_weak.clone();
                                        slint::invoke_from_event_loop(move || {
                                            if let Some(win) = w.upgrade() { win.set_sinks_active(active); }
                                        }).ok();
                                    }
                                    (true, false) => {
                                        let mods: Vec<u32> = modules.lock().unwrap().drain(..).collect();
                                        for id in mods {
                                            pipewire::unload_module(id).await;
                                        }
                                        let w = window_weak.clone();
                                        slint::invoke_from_event_loop(move || {
                                            if let Some(win) = w.upgrade() { win.set_sinks_active(false); }
                                        }).ok();
                                    }
                                    _ => {}
                                }
                            }
                        }
                    }
                    Some(change) = eq_stream.next() => {
                        if let Ok(val) = change.get().await {
                            let w = window_weak.clone();
                            slint::invoke_from_event_loop(move || {
                                if let Some(win) = w.upgrade() { win.set_eq_preset(val as i32); }
                            }).ok();
                        }
                    }
                    Some(change) = sidetone_stream.next() => {
                        if let Ok(val) = change.get().await {
                            let w = window_weak.clone();
                            slint::invoke_from_event_loop(move || {
                                if let Some(win) = w.upgrade() { win.set_sidetone(val as i32); }
                            }).ok();
                        }
                    }
                    Some(change) = anc_stream.next() => {
                        if let Ok(val) = change.get().await {
                            let w = window_weak.clone();
                            slint::invoke_from_event_loop(move || {
                                if let Some(win) = w.upgrade() { win.set_anc_enabled(val); }
                            }).ok();
                        }
                    }
                    Some(change) = anc_level_stream.next() => {
                        if let Ok(val) = change.get().await {
                            let w = window_weak.clone();
                            slint::invoke_from_event_loop(move || {
                                if let Some(win) = w.upgrade() { win.set_anc_level(val as i32); }
                            }).ok();
                        }
                    }
                    Some(change) = ps_stream.next() => {
                        if let Ok(val) = change.get().await {
                            let w = window_weak.clone();
                            slint::invoke_from_event_loop(move || {
                                if let Some(win) = w.upgrade() { win.set_power_savings(val as i32); }
                            }).ok();
                        }
                    }
                }
            }
        });
    }

    // Advanced tab: start the tray at login.
    window.set_tray_autostart(autostart::is_enabled());
    {
        let window_weak = window.as_weak();
        window.on_set_tray_autostart(move |enable| {
            if let Err(e) = autostart::set_enabled(enable) {
                eprintln!("blackshark-gui: tray autostart: {e:#}");
            }
            if let Some(win) = window_weak.upgrade() {
                win.set_tray_autostart(autostart::is_enabled());
            }
        });
    }

    // Advanced tab: daemon controls.
    {
        let window_weak = window.as_weak();
        window.on_start_daemon(move || {
            let window_weak = window_weak.clone();
            tokio::spawn(async move {
                systemctl(&["start", "blacksharkd"]).await;
                let status = daemon_status().await;
                let w = window_weak.clone();
                slint::invoke_from_event_loop(move || {
                    if let Some(win) = w.upgrade() {
                        win.set_daemon_status(status.into());
                    }
                })
                .ok();
            });
        });
    }

    {
        let window_weak = window.as_weak();
        window.on_stop_daemon(move || {
            let window_weak = window_weak.clone();
            tokio::spawn(async move {
                systemctl(&["stop", "blacksharkd"]).await;
                let status = daemon_status().await;
                let w = window_weak.clone();
                slint::invoke_from_event_loop(move || {
                    if let Some(win) = w.upgrade() {
                        win.set_daemon_status(status.into());
                    }
                })
                .ok();
            });
        });
    }

    {
        let window_weak = window.as_weak();
        window.on_restart_daemon(move || {
            let window_weak = window_weak.clone();
            tokio::spawn(async move {
                systemctl(&["restart", "blacksharkd"]).await;
                let status = daemon_status().await;
                let w = window_weak.clone();
                slint::invoke_from_event_loop(move || {
                    if let Some(win) = w.upgrade() {
                        win.set_daemon_status(status.into());
                    }
                })
                .ok();
            });
        });
    }

    // Advanced tab: manual sink tear-down.
    {
        let modules = modules.clone();
        let window_weak = window.as_weak();
        window.on_teardown_sinks(move || {
            let modules = modules.clone();
            let window_weak = window_weak.clone();
            tokio::spawn(async move {
                let mods: Vec<u32> = modules.lock().unwrap().drain(..).collect();
                for id in mods {
                    pipewire::unload_module(id).await;
                }
                let w = window_weak.clone();
                slint::invoke_from_event_loop(move || {
                    if let Some(win) = w.upgrade() {
                        win.set_sinks_active(false);
                    }
                })
                .ok();
            });
        });
    }

    // Advanced tab: manual sink rebuild (only when PipeWire feature is enabled).
    {
        let modules = modules.clone();
        let current_mix = current_mix.clone();
        let pipewire_enabled = pipewire_enabled.clone();
        let window_weak = window.as_weak();
        window.on_rebuild_sinks(move || {
            let modules = modules.clone();
            let current_mix = current_mix.clone();
            let pipewire_enabled = pipewire_enabled.clone();
            let window_weak = window_weak.clone();
            tokio::spawn(async move {
                if !pipewire_enabled.load(Ordering::Relaxed) {
                    return;
                }
                // Tear down any existing modules first.
                let mods: Vec<u32> = modules.lock().unwrap().drain(..).collect();
                for id in mods {
                    pipewire::unload_module(id).await;
                }
                let mix = current_mix.load(Ordering::Relaxed);
                let new_mods = setup_sinks(mix).await;
                let active = !new_mods.is_empty();
                modules.lock().unwrap().extend(new_mods);
                let w = window_weak.clone();
                slint::invoke_from_event_loop(move || {
                    if let Some(win) = w.upgrade() {
                        win.set_sinks_active(active);
                    }
                })
                .ok();
            });
        });
    }

    // Toggle PipeWire routing on/off.
    {
        let modules = modules.clone();
        let current_mix = current_mix.clone();
        let pipewire_enabled = pipewire_enabled.clone();
        let window_weak = window.as_weak();
        window.on_toggle_pipewire(move |enable| {
            let modules = modules.clone();
            let current_mix = current_mix.clone();
            let pipewire_enabled = pipewire_enabled.clone();
            let window_weak = window_weak.clone();
            tokio::spawn(async move {
                pipewire_enabled.store(enable, Ordering::Relaxed);
                if enable {
                    // Set up sinks if not already running.
                    let already_up = !modules.lock().unwrap().is_empty();
                    if !already_up {
                        let mix = current_mix.load(Ordering::Relaxed);
                        let new_mods = setup_sinks(mix).await;
                        let active = !new_mods.is_empty();
                        modules.lock().unwrap().extend(new_mods);
                        let w = window_weak.clone();
                        slint::invoke_from_event_loop(move || {
                            if let Some(win) = w.upgrade() {
                                win.set_sinks_active(active);
                            }
                        })
                        .ok();
                    }
                } else {
                    // Tear down sinks immediately.
                    let mods: Vec<u32> = modules.lock().unwrap().drain(..).collect();
                    for id in mods {
                        pipewire::unload_module(id).await;
                    }
                    let w = window_weak.clone();
                    slint::invoke_from_event_loop(move || {
                        if let Some(win) = w.upgrade() {
                            win.set_sinks_active(false);
                        }
                    })
                    .ok();
                }
            });
        });
    }

    // Not `run()`, which would also end when `GuiInterface::show` hides the window.
    window.window().on_close_requested(|| {
        let _ = slint::quit_event_loop();
        slint::CloseRequestResponse::HideWindow
    });
    window.show()?;
    slint::run_event_loop_until_quit()?;

    // Tear down PipeWire sinks when the window closes.
    let mods: Vec<u32> = modules.lock().unwrap().drain(..).collect();
    for id in mods {
        pipewire::unload_module(id).await;
    }

    Ok(())
}
