//! The management window (`atomic-usb-remote gui`): log in to a gateway, see the devices this
//! computer may use, and attach or detach them.
//!
//! It edits the same configuration as the commands, and the service does the attaching, so the
//! window can be closed without unplugging anything. Gateway calls run on a background thread
//! with its own runtime; the window only reads a shared model and sends requests.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use api::DeviceSummary;
use eframe::egui;
use tokio::sync::mpsc;

use crate::config::{Attachment, Config};
use crate::supervisor::{self, DeviceStatus, State};
use crate::{gateway, host, tls};

const REFRESH: Duration = Duration::from_secs(3);

#[derive(Default)]
struct Model {
    config: Config,
    /// The last answer from the gateway: its devices, or why there are none.
    devices: Option<Result<Vec<DeviceSummary>, String>>,
    /// What the service reports per attached device; `None` when it is not running.
    statuses: Option<BTreeMap<String, DeviceStatus>>,
    checks: Vec<(bool, String)>,
    /// A self-signed gateway certificate waiting for the person to compare and trust it.
    pending_trust: Option<PendingTrust>,
    busy: Option<String>,
    error: Option<String>,
    notice: Option<String>,
}

#[derive(Clone)]
struct PendingTrust {
    gateway: String,
    token: String,
    fingerprint: String,
}

enum Request {
    Refresh,
    Connect { gateway: String, token: String },
    Trust(PendingTrust),
    Attach(String),
    Detach(String),
}

pub fn run(path: PathBuf) -> anyhow::Result<()> {
    let model = Arc::new(Mutex::new(Model {
        config: Config::load(&path).unwrap_or_default(),
        checks: host::doctor(),
        ..Model::default()
    }));
    let (tx, rx) = mpsc::unbounded_channel();
    let ctx_slot: Arc<Mutex<Option<egui::Context>>> = Arc::default();

    let worker = Worker {
        path: path.clone(),
        model: model.clone(),
        ctx: ctx_slot.clone(),
    };
    std::thread::Builder::new().name("gateway".into()).spawn(move || {
        let runtime = tokio::runtime::Runtime::new().expect("tokio runtime");
        runtime.block_on(worker.serve(rx));
    })?;
    let _ = tx.send(Request::Refresh);

    let show_login = model.lock().unwrap().config.gateway.is_empty();
    let app = App {
        model,
        tx,
        path,
        login_gateway: String::new(),
        login_token: String::new(),
        show_login,
    };
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("atomic-usb-remote")
            .with_inner_size([760.0, 520.0])
            .with_min_inner_size([520.0, 360.0]),
        ..Default::default()
    };
    eframe::run_native(
        "atomic-usb-remote",
        options,
        Box::new(move |cc| {
            *ctx_slot.lock().unwrap() = Some(cc.egui_ctx.clone());
            Ok(Box::new(app))
        }),
    )
    .map_err(|e| anyhow::anyhow!("opening the window: {e}"))
}

struct Worker {
    path: PathBuf,
    model: Arc<Mutex<Model>>,
    ctx: Arc<Mutex<Option<egui::Context>>>,
}

impl Worker {
    async fn serve(self, mut rx: mpsc::UnboundedReceiver<Request>) {
        let mut tick = tokio::time::interval(REFRESH);
        loop {
            let request = tokio::select! {
                r = rx.recv() => match r { Some(r) => r, None => return },
                _ = tick.tick() => Request::Refresh,
            };
            let refresh_after = !matches!(request, Request::Refresh);
            if let Err(e) = self.handle(request).await {
                self.update(|m| m.error = Some(format!("{e:#}")));
            }
            if refresh_after {
                let _ = self.handle(Request::Refresh).await;
            }
            self.update(|m| m.busy = None);
        }
    }

    fn update(&self, f: impl FnOnce(&mut Model)) {
        f(&mut self.model.lock().unwrap());
        if let Some(ctx) = self.ctx.lock().unwrap().as_ref() {
            ctx.request_repaint();
        }
    }

    async fn handle(&self, request: Request) -> anyhow::Result<()> {
        match request {
            Request::Refresh => {
                let config = Config::load(&self.path).unwrap_or_default();
                let statuses = std::fs::read_to_string(supervisor::status_path(&self.path))
                    .ok()
                    .and_then(|t| serde_json::from_str(&t).ok());
                let devices = if config.gateway.is_empty() {
                    None
                } else {
                    Some(gateway::list(&config).await.map_err(|e| format!("{e:#}")))
                };
                self.update(|m| {
                    m.config = config;
                    m.statuses = statuses;
                    m.devices = devices;
                });
            }
            Request::Connect { gateway, token } => {
                self.update(|m| {
                    m.busy = Some("Connecting…".into());
                    m.error = None;
                    m.notice = None;
                });
                let gateway = gateway.trim().trim_end_matches('/').to_string();
                gateway::check_url(&gateway).map_err(anyhow::Error::msg)?;
                match tls::untrusted_fingerprint(&gateway).await? {
                    Some(fingerprint) => self.update(|m| {
                        m.pending_trust = Some(PendingTrust {
                            gateway,
                            token: token.trim().to_string(),
                            fingerprint,
                        })
                    }),
                    None => self.log_in(gateway, token.trim().to_string(), String::new()).await?,
                }
            }
            Request::Trust(p) => {
                self.update(|m| {
                    m.pending_trust = None;
                    m.busy = Some("Logging in…".into());
                });
                self.log_in(p.gateway, p.token, p.fingerprint).await?;
            }
            Request::Attach(device) => {
                let mut config = Config::load(&self.path)?;
                config.require_login()?;
                if !config.attachments.iter().any(|a| a.device == device) {
                    config.attachments.push(Attachment { device: device.clone() });
                    config.save(&self.path).map_err(permission_hint)?;
                }
                self.update(|m| m.notice = Some(format!("Attaching {device}…")));
            }
            Request::Detach(device) => {
                let mut config = Config::load(&self.path)?;
                config.attachments.retain(|a| a.device != device);
                config.save(&self.path).map_err(permission_hint)?;
                self.update(|m| m.notice = Some(format!("Detached {device}.")));
            }
        }
        Ok(())
    }

    async fn log_in(&self, gateway: String, token: String, fingerprint: String) -> anyhow::Result<()> {
        let mut config = Config::load(&self.path).unwrap_or_default();
        config.gateway = gateway;
        config.token = token;
        config.fingerprint = fingerprint;
        let devices = gateway::list(&config)
            .await
            .map_err(|e| e.context("checking the token with the gateway"))?;
        config.save(&self.path).map_err(permission_hint)?;
        self.update(|m| m.notice = Some(format!("Logged in; {} device(s) available.", devices.len())));
        Ok(())
    }
}

fn permission_hint(e: anyhow::Error) -> anyhow::Error {
    let denied = e
        .chain()
        .filter_map(|c| c.downcast_ref::<std::io::Error>())
        .any(|io| io.kind() == std::io::ErrorKind::PermissionDenied);
    if denied {
        e.context(if cfg!(windows) {
            "the configuration is shared with the service; open the window as administrator to change it"
        } else {
            "the configuration is shared with the service; open the window with sudo to change it"
        })
    } else {
        e
    }
}

struct App {
    model: Arc<Mutex<Model>>,
    tx: mpsc::UnboundedSender<Request>,
    path: PathBuf,
    login_gateway: String,
    login_token: String,
    show_login: bool,
}

impl eframe::App for App {
    fn ui(&mut self, root: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.debug_screenshot(root.ctx());
        let mut model = self.model.lock().unwrap();
        let mut send = Vec::new();

        egui::Panel::top("gateway").show(root, |ui| {
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.heading("atomic-usb-remote");
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.button("Refresh").clicked() {
                        send.push(Request::Refresh);
                    }
                    let label = if model.config.gateway.is_empty() { "Log in…" } else { "Change gateway…" };
                    if ui.button(label).clicked() {
                        self.show_login = !self.show_login;
                        self.login_gateway = model.config.gateway.clone();
                    }
                });
            });
            ui.horizontal(|ui| {
                ui.label("Gateway:");
                if model.config.gateway.is_empty() {
                    ui.weak("not logged in");
                } else {
                    ui.monospace(&model.config.gateway);
                    match &model.devices {
                        Some(Ok(_)) => ui.colored_label(egui::Color32::from_rgb(40, 160, 70), "connected"),
                        Some(Err(_)) => ui.colored_label(egui::Color32::from_rgb(200, 60, 50), "unreachable"),
                        None => ui.weak("…"),
                    };
                    if !model.config.fingerprint.is_empty() {
                        ui.weak("(pinned certificate)")
                            .on_hover_text(format!("SHA-256 {}", model.config.fingerprint));
                    }
                }
            });
            ui.horizontal(|ui| {
                ui.label("Service:");
                match &model.statuses {
                    Some(_) => ui.colored_label(egui::Color32::from_rgb(40, 160, 70), "running"),
                    None => ui
                        .colored_label(egui::Color32::from_rgb(200, 140, 30), "not running")
                        .on_hover_text("Devices are attached by the service. Install it with `atomic-usb-remote service install` (as administrator)."),
                };
                ui.weak(format!("config: {}", self.path.display()));
            });
            ui.add_space(4.0);
        });

        egui::Panel::bottom("messages").show(root, |ui| {
            ui.add_space(4.0);
            if let Some(busy) = &model.busy {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(busy);
                });
            }
            if let Some(error) = model.error.clone() {
                ui.horizontal(|ui| {
                    ui.colored_label(egui::Color32::from_rgb(200, 60, 50), error);
                    if ui.small_button("✕").clicked() {
                        model.error = None;
                    }
                });
            } else if let Some(notice) = &model.notice {
                ui.label(notice);
            }
            egui::CollapsingHeader::new("Checks").show(ui, |ui| {
                for (pass, line) in &model.checks {
                    ui.horizontal(|ui| {
                        if *pass {
                            ui.colored_label(egui::Color32::from_rgb(40, 160, 70), "✔");
                        } else {
                            ui.colored_label(egui::Color32::from_rgb(200, 60, 50), "✘");
                        }
                        ui.label(line);
                    });
                }
            });
            ui.add_space(4.0);
        });

        egui::CentralPanel::default().show(root, |ui| {
            if let Some(p) = model.pending_trust.clone() {
                ui.group(|ui| {
                    ui.strong("Trust this gateway's certificate?");
                    ui.label("It is self-signed, as expected for a gateway on the LAN. Compare its fingerprint with the one the cluster reports:");
                    ui.add(egui::Label::new(egui::RichText::new(&p.fingerprint).monospace()).wrap());
                    ui.weak("kubectl -n atomic-usb get secret atomic-usb-remote-tls -o jsonpath='{.data.tls\\.crt}' | base64 -d | openssl x509 -noout -fingerprint -sha256");
                    ui.horizontal(|ui| {
                        if ui.button("They match: trust and log in").clicked() {
                            send.push(Request::Trust(p.clone()));
                            self.show_login = false;
                        }
                        if ui.button("Cancel").clicked() {
                            model.pending_trust = None;
                        }
                    });
                });
                return;
            }

            if self.show_login {
                ui.group(|ui| {
                    ui.strong("Log in to a gateway");
                    egui::Grid::new("login").num_columns(2).spacing([8.0, 6.0]).show(ui, |ui| {
                        ui.label("Gateway URL");
                        ui.add(egui::TextEdit::singleline(&mut self.login_gateway).hint_text("https://usb.local").desired_width(320.0));
                        ui.end_row();
                        ui.label("Token");
                        ui.add(egui::TextEdit::singleline(&mut self.login_token).password(true).desired_width(320.0));
                        ui.end_row();
                    });
                    ui.horizontal(|ui| {
                        let ready = !self.login_gateway.trim().is_empty() && !self.login_token.trim().is_empty();
                        if ui.add_enabled(ready && model.busy.is_none(), egui::Button::new("Connect")).clicked() {
                            send.push(Request::Connect {
                                gateway: self.login_gateway.clone(),
                                token: std::mem::take(&mut self.login_token),
                            });
                            self.show_login = false;
                        }
                        if !model.config.gateway.is_empty() && ui.button("Cancel").clicked() {
                            self.show_login = false;
                        }
                    });
                });
                ui.add_space(8.0);
            }

            match &model.devices {
                None if model.config.gateway.is_empty() => {
                    ui.label("Log in to see the devices this computer may use.");
                }
                None => {
                    ui.spinner();
                }
                Some(Err(e)) => {
                    ui.colored_label(egui::Color32::from_rgb(200, 60, 50), format!("The gateway did not answer: {e}"));
                }
                Some(Ok(devices)) if devices.is_empty() => {
                    ui.label("No devices this computer may attach.");
                }
                Some(Ok(devices)) => {
                    let attached: Vec<String> = model.config.attachments.iter().map(|a| a.device.clone()).collect();
                    egui::ScrollArea::vertical().show(ui, |ui| {
                        ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Extend);
                        egui::Grid::new("devices").num_columns(4).striped(true).spacing([14.0, 8.0]).show(ui, |ui| {
                            ui.strong("Device");
                            ui.strong("Node");
                            ui.strong("State");
                            ui.label("");
                            ui.end_row();
                            for d in devices {
                                let here = attached.contains(&d.name);
                                ui.vertical(|ui| {
                                    ui.label(d.describe());
                                    ui.weak(egui::RichText::new(&d.name).monospace().small());
                                });
                                ui.label(d.node.as_deref().unwrap_or("–"));
                                state_label(ui, d, here, model.statuses.as_ref().and_then(|s| s.get(&d.name)));
                                if here {
                                    if ui.button("Detach").clicked() {
                                        send.push(Request::Detach(d.name.clone()));
                                    }
                                } else {
                                    let free = d.available && d.leased_to.is_none();
                                    if ui.add_enabled(free, egui::Button::new("Attach")).clicked() {
                                        send.push(Request::Attach(d.name.clone()));
                                    }
                                }
                                ui.end_row();
                            }
                        });
                    });
                }
            }
        });

        drop(model);
        for r in send {
            let _ = self.tx.send(r);
        }
    }
}

impl App {
    /// `AUR_GUI_SCREENSHOT=file.rgba` saves the window as raw RGBA (width and height in the first
    /// 8 bytes, little-endian) a few seconds after opening; for checking the layout without
    /// screen-recording permission.
    fn debug_screenshot(&self, ctx: &egui::Context) {
        let Some(path) = std::env::var_os("AUR_GUI_SCREENSHOT") else {
            return;
        };
        let images: Vec<_> = ctx.input(|i| {
            i.events
                .iter()
                .filter_map(|e| match e {
                    egui::Event::Screenshot { image, .. } => Some(image.clone()),
                    _ => None,
                })
                .collect()
        });
        if let Some(image) = images.first() {
            let mut bytes = Vec::with_capacity(8 + image.pixels.len() * 4);
            bytes.extend_from_slice(&(image.size[0] as u32).to_le_bytes());
            bytes.extend_from_slice(&(image.size[1] as u32).to_le_bytes());
            for p in &image.pixels {
                bytes.extend_from_slice(&p.to_array());
            }
            let _ = std::fs::write(&path, bytes);
            return;
        }
        if ctx.input(|i| i.time) > 6.0 && !std::path::Path::new(&path).exists() {
            ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(Default::default()));
        }
        ctx.request_repaint_after(Duration::from_millis(500));
    }
}

fn state_label(ui: &mut egui::Ui, d: &DeviceSummary, here: bool, status: Option<&DeviceStatus>) {
    let green = egui::Color32::from_rgb(40, 160, 70);
    let amber = egui::Color32::from_rgb(200, 140, 30);
    let red = egui::Color32::from_rgb(200, 60, 50);
    if here {
        match status {
            Some(s) => {
                let (color, word) = match s.state {
                    State::Attached => (green, "attached here"),
                    State::Connecting => (amber, "connecting"),
                    State::Waiting => (amber, "waiting"),
                    State::Retrying => (amber, "retrying"),
                    State::Error => (red, "error"),
                };
                ui.colored_label(color, word).on_hover_text(&s.message);
            }
            None => {
                ui.colored_label(amber, "queued")
                    .on_hover_text("The service attaches it once it is running.");
            }
        }
        return;
    }
    match (&d.leased_to, d.available) {
        (Some(holder), _) => ui.colored_label(amber, format!("in use: {holder}")),
        (None, true) => ui.label("free"),
        (None, false) => ui.weak("unplugged"),
    };
}
