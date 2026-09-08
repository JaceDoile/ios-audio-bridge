#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod audio;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};

use eframe::egui;
use serde::{Deserialize, Serialize};
use tray_icon::{
    menu::{Menu, MenuEvent, MenuItem},
    MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent,
};

use audio::{Cmd, DevStatus, Update};

// ---------------------------------------------------------------- config ----

#[derive(Default, Serialize, Deserialize)]
struct Config {
    auto_connect: bool,
    /// id -> friendly name (name kept so saved devices still render if the
    /// enumeration hasn't run yet).
    saved: HashMap<String, String>,
}

fn config_path() -> PathBuf {
    let mut p = dirs::config_dir().unwrap_or_else(|| PathBuf::from("."));
    p.push("iphone-audio-bridge");
    let _ = std::fs::create_dir_all(&p);
    p.push("config.json");
    p
}

impl Config {
    fn load() -> Self {
        std::fs::read_to_string(config_path())
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }
    fn save(&self) {
        if let Ok(s) = serde_json::to_string_pretty(self) {
            let _ = std::fs::write(config_path(), s);
        }
    }
}

// ------------------------------------------------------------------ tray ----

enum TrayMsg {
    Show,
    Quit,
}

fn make_tray_icon() -> tray_icon::Icon {
    // Simple generated icon: blue circle, no asset files needed.
    let size = 32u32;
    let mut rgba = vec![0u8; (size * size * 4) as usize];
    for y in 0..size {
        for x in 0..size {
            let dx = x as f32 - 15.5;
            let dy = y as f32 - 15.5;
            if (dx * dx + dy * dy).sqrt() < 14.0 {
                let i = ((y * size + x) * 4) as usize;
                rgba[i..i + 4].copy_from_slice(&[0, 122, 255, 255]);
            }
        }
    }
    tray_icon::Icon::from_rgba(rgba, size, size).expect("icon")
}

// ------------------------------------------------------------------- app ----

struct App {
    // channels
    cmd_tx: Sender<Cmd>,
    up_rx: Receiver<Update>,
    tray_rx: Receiver<TrayMsg>,

    // keep the tray alive for the lifetime of the app
    _tray: TrayIcon,

    // state
    config: Config,
    devices: Vec<(String, String)>,
    statuses: HashMap<String, DevStatus>,
    quitting: bool,
}

impl App {
    fn new(cc: &eframe::CreationContext<'_>) -> Self {
        // ---- tray ----
        let menu = Menu::new();
        let show_item = MenuItem::new("Show window", true, None);
        let quit_item = MenuItem::new("Quit", true, None);
        let _ = menu.append_items(&[&show_item, &quit_item]);
        let (show_id, quit_id) = (show_item.id().clone(), quit_item.id().clone());

        let tray = TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            .with_tooltip("iPhone Audio Bridge")
            .with_icon(make_tray_icon())
            .build()
            .expect("failed to create tray icon");

        // Forward tray events into a channel and wake the UI (which may be
        // hidden and therefore not repainting on its own).
        let (tray_tx, tray_rx) = mpsc::channel::<TrayMsg>();
        {
            let ctx = cc.egui_ctx.clone();
            let tx = tray_tx.clone();
            std::thread::spawn(move || {
                while let Ok(ev) = TrayIconEvent::receiver().recv() {
                    if let TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    } = ev
                    {
                        let _ = tx.send(TrayMsg::Show);
                        ctx.request_repaint();
                    }
                }
            });
        }
        {
            let ctx = cc.egui_ctx.clone();
            std::thread::spawn(move || {
                while let Ok(ev) = MenuEvent::receiver().recv() {
                    let msg = if ev.id == show_id {
                        Some(TrayMsg::Show)
                    } else if ev.id == quit_id {
                        Some(TrayMsg::Quit)
                    } else {
                        None
                    };
                    if let Some(m) = msg {
                        let _ = tray_tx.send(m);
                        ctx.request_repaint();
                    }
                }
            });
        }

        // ---- audio worker ----
        let (cmd_tx, cmd_rx) = mpsc::channel::<Cmd>();
        let (up_tx, up_rx) = mpsc::channel::<Update>();
        audio::spawn(cc.egui_ctx.clone(), cmd_rx, up_tx);

        // ---- initial state ----
        let config = Config::load();
        let _ = cmd_tx.send(Cmd::SetSaved(config.saved.keys().cloned().collect()));
        let _ = cmd_tx.send(Cmd::SetAuto(config.auto_connect));
        let _ = cmd_tx.send(Cmd::Refresh);

        Self {
            cmd_tx,
            up_rx,
            tray_rx,
            _tray: tray,
            config,
            devices: Vec::new(),
            statuses: HashMap::new(),
            quitting: false,
        }
    }

    fn push_saved(&self) {
        let _ = self
            .cmd_tx
            .send(Cmd::SetSaved(self.config.saved.keys().cloned().collect()));
        self.config.save();
    }
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // ---- drain tray events ----
        while let Ok(msg) = self.tray_rx.try_recv() {
            match msg {
                TrayMsg::Show => {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                    ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                }
                TrayMsg::Quit => {
                    self.quitting = true;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            }
        }

        // ---- drain worker updates ----
        while let Ok(up) = self.up_rx.try_recv() {
            match up {
                Update::Devices(d) => self.devices = d,
                Update::Status(id, st) => {
                    self.statuses.insert(id, st);
                }
            }
        }

        // ---- close button -> hide to tray instead of quitting ----
        if ctx.input(|i| i.viewport().close_requested()) && !self.quitting {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
        }

        // ---- UI ----
        egui::CentralPanel::default().show(ctx, |ui| {
            ui.heading("iPhone Audio Bridge");
            ui.label("Pair your iPhone in Windows Bluetooth settings first, then connect here.");
            ui.add_space(8.0);

            ui.horizontal(|ui| {
                if ui.button("↻ Refresh devices").clicked() {
                    let _ = self.cmd_tx.send(Cmd::Refresh);
                }
                if ui.button("Minimize to tray").clicked() {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
                }
            });

            let mut auto = self.config.auto_connect;
            if ui
                .checkbox(&mut auto, "Auto-connect to saved devices")
                .changed()
            {
                self.config.auto_connect = auto;
                let _ = self.cmd_tx.send(Cmd::SetAuto(auto));
                self.config.save();
            }

            ui.separator();

            // Merge enumerated devices with saved-but-not-found ones.
            let mut rows: Vec<(String, String, bool)> = self
                .devices
                .iter()
                .map(|(id, name)| (id.clone(), name.clone(), true))
                .collect();
            for (id, name) in &self.config.saved {
                if !rows.iter().any(|(rid, _, _)| rid == id) {
                    rows.push((id.clone(), format!("{name} (not found)"), false));
                }
            }

            if rows.is_empty() {
                ui.label("No compatible Bluetooth devices found. Pair your iPhone in Windows Settings → Bluetooth & devices, then hit Refresh.");
            }

            egui::ScrollArea::vertical().show(ui, |ui| {
                for (id, name, present) in rows {
                    let status = self
                        .statuses
                        .get(&id)
                        .cloned()
                        .unwrap_or(DevStatus::Disconnected);

                    ui.group(|ui| {
                        ui.horizontal(|ui| {
                            ui.strong(&name);
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    let mut saved = self.config.saved.contains_key(&id);
                                    if ui.checkbox(&mut saved, "Save").changed() {
                                        if saved {
                                            self.config.saved.insert(id.clone(), name.clone());
                                        } else {
                                            self.config.saved.remove(&id);
                                        }
                                        self.push_saved();
                                    }
                                },
                            );
                        });
                        ui.horizontal(|ui| {
                            let connected = !matches!(
                                status,
                                DevStatus::Disconnected | DevStatus::Error(_)
                            );
                            if connected {
                                if ui.button("Disconnect").clicked() {
                                    let _ = self.cmd_tx.send(Cmd::Disconnect(id.clone()));
                                }
                            } else if present && ui.button("Connect").clicked() {
                                self.statuses.insert(id.clone(), DevStatus::Waiting);
                                let _ = self.cmd_tx.send(Cmd::Connect(id.clone()));
                            }
                            let color = match &status {
                                DevStatus::Connected => egui::Color32::from_rgb(0, 170, 0),
                                DevStatus::Error(_) => egui::Color32::from_rgb(200, 60, 60),
                                _ => ui.visuals().text_color(),
                            };
                            ui.colored_label(color, status.label());
                        });
                    });
                }
            });

            ui.add_space(8.0);
            ui.separator();
            ui.small("Once connected, open Control Center on the iPhone, tap the audio card's AirPlay icon, and choose this PC. Audio plays through Windows' default output device. Closing this window hides it to the tray.");
        });
    }
}

fn main() -> eframe::Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([460.0, 520.0])
            .with_min_inner_size([380.0, 300.0]),
        ..Default::default()
    };
    eframe::run_native(
        "iPhone Audio Bridge",
        options,
        Box::new(|cc| Ok(Box::new(App::new(cc)))),
    )
}
