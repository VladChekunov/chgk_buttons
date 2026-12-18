#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod terminal;

use std::{
    io,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, Sender},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

use eframe::egui::{self, Color32, RichText};
use serialport::{DataBits, FlowControl, Parity, SerialPortInfo, SerialPortType, StopBits};
use terminal::{HexDump, Terminal, Utf8StreamDecoder};

const APP_TITLE: &str = "Serial Monitor";
// У Arduino Uno стандартный пример Serial.begin(9600), поэтому 9600 удобнее
// как начальное значение; скорость всегда можно сменить в интерфейсе.
const DEFAULT_BAUD: u32 = 9_600;
const BAUD_RATES: &[u32] = &[
    300, 600, 1_200, 2_400, 4_800, 9_600, 14_400, 19_200, 28_800, 38_400, 57_600, 115_200, 230_400,
    250_000, 460_800, 500_000, 921_600, 1_000_000, 1_500_000, 2_000_000,
];
const TERMINAL_CAPACITY_BYTES: usize = 256 * 1024;
const HEX_DUMP_CAPACITY_BYTES: usize = 16 * 1024;
const READ_TIMEOUT: Duration = Duration::from_millis(50);
const READ_BUFFER_SIZE: usize = 4096;
const ZOOM_MIN: f32 = 0.2;
const ZOOM_MAX: f32 = 5.0;

#[cfg(target_os = "linux")]
fn prefer_x11_for(override_backend: Option<&str>, display: Option<&str>) -> bool {
    match override_backend {
        Some("wayland") | Some("wayland-native") => false,
        Some("x11") => true,
        _ => display.is_some_and(|value| !value.is_empty()),
    }
}

#[cfg(target_os = "linux")]
fn prefer_x11_backend() -> bool {
    let override_backend = std::env::var("SERIAL_MONITOR_BACKEND").ok();
    let display = std::env::var("DISPLAY").ok();
    prefer_x11_for(override_backend.as_deref(), display.as_deref())
}

fn main() -> eframe::Result {
    let base_options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_app_id("serial-monitor")
            .with_title(APP_TITLE)
            .with_inner_size([980.0, 660.0])
            .with_min_inner_size([580.0, 380.0]),
        ..Default::default()
    };

    // На Linux с Wayland-сессией по умолчанию выбираем X11/XWayland, если
    // доступен DISPLAY. Иначе glutin/EGL на некоторых системах (например, с
    // Mesa без DRI_IMAGE_DRIVER) падает с unwrap() при создании контекста.
    // Принудительный выбор: SERIAL_MONITOR_BACKEND=x11|wayland.
    #[cfg(target_os = "linux")]
    let native_options = {
        let mut options = base_options;
        if prefer_x11_backend() {
            options.event_loop_builder = Some(Box::new(|builder| {
                use winit::platform::x11::EventLoopBuilderExtX11 as _;
                builder.with_x11();
            }));
        }
        options
    };

    #[cfg(not(target_os = "linux"))]
    let native_options = base_options;

    eframe::run_native(
        APP_TITLE,
        native_options,
        Box::new(|cc| Ok(Box::new(SerialMonitorApp::new(cc)))),
    )
}

#[derive(Clone)]
struct PortEntry {
    name: String,
    label: String,
}

impl PortEntry {
    fn from_info(info: &SerialPortInfo) -> Self {
        Self {
            name: info.port_name.clone(),
            label: describe_port(info),
        }
    }
}

fn describe_port(info: &SerialPortInfo) -> String {
    let mut label = info.port_name.clone();

    match &info.port_type {
        SerialPortType::UsbPort(usb) => {
            let device = [usb.manufacturer.as_deref(), usb.product.as_deref()]
                .into_iter()
                .flatten()
                .map(str::trim)
                .filter(|part| !part.is_empty())
                .collect::<Vec<_>>()
                .join(" ");

            let device = if device.is_empty() {
                "USB-устройство".to_owned()
            } else {
                device
            };

            label.push_str(&format!(" — {device} [{:04X}:{:04X}]", usb.vid, usb.pid));

            if let Some(serial) = usb
                .serial_number
                .as_deref()
                .map(str::trim)
                .filter(|serial| !serial.is_empty())
            {
                label.push_str(&format!(" SN:{serial}"));
            }
        }
        SerialPortType::BluetoothPort => label.push_str(" — Bluetooth"),
        SerialPortType::PciPort => label.push_str(" — PCI"),
        SerialPortType::Unknown => {}
    }

    label
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LinkState {
    Disconnected,
    Connecting,
    Connected,
}

enum SerialEventKind {
    Opened,
    Data { text: String, bytes: Vec<u8> },
    Closed { error: Option<String> },
}

struct SerialEvent {
    connection_id: u64,
    kind: SerialEventKind,
}

struct Connection {
    id: u64,
    port_name: String,
    baud: u32,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl Connection {
    fn stop_and_join(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

struct SerialMonitorApp {
    egui_ctx: egui::Context,
    tx: Sender<SerialEvent>,
    rx: Receiver<SerialEvent>,
    terminal: Terminal,
    hex_dump: HexDump,
    show_hex: bool,
    ports: Vec<PortEntry>,
    selected_port: Option<String>,
    baud: u32,
    link: LinkState,
    connection: Option<Connection>,
    next_connection_id: u64,
    always_on_top: bool,
    last_error: Option<String>,
    received_bytes: u64,
}

impl SerialMonitorApp {
    fn new(cc: &eframe::CreationContext<'_>) -> Self {
        let (tx, rx) = mpsc::channel();
        let mut app = Self {
            egui_ctx: cc.egui_ctx.clone(),
            tx,
            rx,
            terminal: Terminal::new(TERMINAL_CAPACITY_BYTES),
            hex_dump: HexDump::new(HEX_DUMP_CAPACITY_BYTES),
            show_hex: false,
            ports: Vec::new(),
            selected_port: None,
            baud: DEFAULT_BAUD,
            link: LinkState::Disconnected,
            connection: None,
            next_connection_id: 0,
            always_on_top: false,
            last_error: None,
            received_bytes: 0,
        };
        app.refresh_ports();
        app
    }

    fn refresh_ports(&mut self) {
        match serialport::available_ports() {
            Ok(mut ports) => {
                // USB-устройства показываем первыми: именно их чаще всего ищут.
                ports.sort_by(|a, b| {
                    let a_is_other = !matches!(a.port_type, SerialPortType::UsbPort(_));
                    let b_is_other = !matches!(b.port_type, SerialPortType::UsbPort(_));
                    a_is_other
                        .cmp(&b_is_other)
                        .then_with(|| a.port_name.cmp(&b.port_name))
                });

                self.ports = ports.iter().map(PortEntry::from_info).collect();

                let selection_still_exists = self
                    .selected_port
                    .as_ref()
                    .is_some_and(|selected| self.ports.iter().any(|port| &port.name == selected));

                if !selection_still_exists {
                    self.selected_port = self.ports.first().map(|port| port.name.clone());
                }

                self.last_error = None;
            }
            Err(err) => {
                self.ports.clear();
                self.selected_port = None;
                self.last_error = Some(format!("Не удалось получить список портов: {err}"));
            }
        }
    }

    fn selected_port_text(&self) -> String {
        let Some(selected) = self.selected_port.as_deref() else {
            return if self.ports.is_empty() {
                "Порты не найдены".to_owned()
            } else {
                "Выберите порт".to_owned()
            };
        };

        self.ports
            .iter()
            .find(|port| port.name == selected)
            .map(|port| port.label.clone())
            .unwrap_or_else(|| selected.to_owned())
    }

    fn connect(&mut self) {
        let Some(port_name) = self.selected_port.clone() else {
            self.last_error = Some("Сначала выберите последовательный порт.".to_owned());
            return;
        };

        self.stop_connection();
        self.last_error = None;

        self.next_connection_id = self.next_connection_id.wrapping_add(1);
        let connection_id = self.next_connection_id;
        let baud = self.baud;
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = Arc::clone(&stop);
        let tx = self.tx.clone();
        let ctx = self.egui_ctx.clone();
        let thread_port_name = port_name.clone();

        let spawn_result = thread::Builder::new()
            .name(format!("serial-reader-{connection_id}"))
            .spawn(move || {
                reader_loop(connection_id, thread_port_name, baud, thread_stop, tx, ctx);
            });

        match spawn_result {
            Ok(handle) => {
                self.connection = Some(Connection {
                    id: connection_id,
                    port_name,
                    baud,
                    stop,
                    handle: Some(handle),
                });
                self.link = LinkState::Connecting;
            }
            Err(err) => {
                self.link = LinkState::Disconnected;
                self.last_error = Some(format!("Не удалось запустить поток чтения: {err}"));
            }
        }
    }

    fn stop_connection(&mut self) {
        if let Some(mut connection) = self.connection.take() {
            connection.stop_and_join();
        }
        self.link = LinkState::Disconnected;
    }

    fn disconnect(&mut self) {
        self.stop_connection();
        self.last_error = None;
    }

    fn poll_serial(&mut self) {
        while let Ok(event) = self.rx.try_recv() {
            let is_current = self
                .connection
                .as_ref()
                .is_some_and(|connection| connection.id == event.connection_id);

            if !is_current {
                continue;
            }

            match event.kind {
                SerialEventKind::Opened => {
                    if self.link == LinkState::Connecting {
                        self.link = LinkState::Connected;
                        self.last_error = None;
                    }
                }
                SerialEventKind::Data { text, bytes } => {
                    self.received_bytes = self.received_bytes.saturating_add(bytes.len() as u64);
                    self.terminal.push_str(&text);
                    self.hex_dump.push(&bytes);
                }
                SerialEventKind::Closed { error } => {
                    if let Some(mut connection) = self.connection.take() {
                        connection.stop_and_join();
                    }
                    self.link = LinkState::Disconnected;
                    if let Some(error) = error {
                        self.last_error = Some(error);
                    }
                }
            }
        }
    }

    fn handle_zoom_gestures(&mut self, ctx: &egui::Context) {
        // Ctrl/Cmd + колесо мыши. Не используем InputState::zoom_delta напрямую:
        // один щелчок колеса даёт там слишком большой скачок масштаба.
        let wheel_steps = ctx.input(|input| {
            input
                .events
                .iter()
                .filter_map(|event| {
                    let egui::Event::MouseWheel {
                        unit,
                        delta,
                        modifiers,
                        ..
                    } = event
                    else {
                        return None;
                    };

                    if !(modifiers.ctrl || modifiers.command || modifiers.mac_cmd) {
                        return None;
                    }

                    let steps = match unit {
                        egui::MouseWheelUnit::Line => delta.y,
                        egui::MouseWheelUnit::Point => delta.y / 50.0,
                        egui::MouseWheelUnit::Page => delta.y * 10.0,
                    };
                    Some(steps)
                })
                .sum::<f32>()
        });

        if wheel_steps.abs() > f32::EPSILON {
            let factor = (wheel_steps * 0.1).exp();
            let new_zoom = (ctx.zoom_factor() * factor).clamp(ZOOM_MIN, ZOOM_MAX);
            ctx.set_zoom_factor(new_zoom);
        }
    }

    fn toolbar(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        let is_idle = self.link == LinkState::Disconnected;
        let port_combo_width = (ui.available_width() - 220.0).clamp(100.0, 380.0);

        ui.horizontal_wrapped(|ui| {
            ui.add_enabled_ui(is_idle, |ui| {
                ui.label("Порт:");
                let selected_text = self.selected_port_text();
                egui::ComboBox::from_id_salt("serial_port")
                    .selected_text(selected_text)
                    .width(port_combo_width)
                    .show_ui(ui, |ui| {
                        let ports = &self.ports;
                        let selected = &mut self.selected_port;
                        for port in ports {
                            ui.selectable_value(selected, Some(port.name.clone()), &port.label);
                        }
                    });

                if ui
                    .button("Обновить")
                    .on_hover_text("Обновить список последовательных портов")
                    .clicked()
                {
                    self.refresh_ports();
                }

                ui.separator();
                ui.label("Скорость:");
                egui::ComboBox::from_id_salt("baud_rate")
                    .selected_text(self.baud.to_string())
                    .width(86.0)
                    .show_ui(ui, |ui| {
                        for &baud in BAUD_RATES {
                            ui.selectable_value(&mut self.baud, baud, baud.to_string());
                        }
                    });
                ui.label("бод").on_hover_text(
                    "Формат порта: 8 бит данных, без чётности, 1 стоп-бит, без управления потоком",
                );
            });

            ui.separator();

            match self.link {
                LinkState::Disconnected => {
                    let can_connect = self.selected_port.is_some();
                    let button = ui
                        .add_enabled(can_connect, egui::Button::new("Подключиться"))
                        .on_hover_text("Открыть выбранный порт и начать чтение");
                    let button = if can_connect {
                        button
                    } else {
                        button.on_disabled_hover_text(
                            "Нет доступного порта. Подключите USB-устройство и нажмите «Обновить».",
                        )
                    };
                    if button.clicked() {
                        self.connect();
                    }
                }
                LinkState::Connecting => {
                    if ui
                        .button("Отмена")
                        .on_hover_text("Отменить подключение")
                        .clicked()
                    {
                        self.disconnect();
                    }
                }
                LinkState::Connected => {
                    if ui
                        .button("Отключиться")
                        .on_hover_text("Закрыть последовательный порт")
                        .clicked()
                    {
                        self.disconnect();
                    }
                }
            }
        });

        ui.add_space(2.0);

        ui.horizontal_wrapped(|ui| {
            let zoom = ctx.zoom_factor();
            ui.label("Масштаб:");
            if ui
                .add_enabled(zoom > ZOOM_MIN + 1e-4, egui::Button::new("−"))
                .on_hover_text("Уменьшить масштаб (Ctrl + −)")
                .clicked()
            {
                egui::gui_zoom::zoom_out(&ctx);
            }

            ui.label(format!("{:.0}%", zoom * 100.0)).on_hover_text(
                "Масштаб текста и интерфейса:\nCtrl + колесо мыши, Ctrl + +, Ctrl + −, Ctrl + 0",
            );

            if ui
                .add_enabled(zoom < ZOOM_MAX - 1e-4, egui::Button::new("+"))
                .on_hover_text("Увеличить масштаб (Ctrl + +)")
                .clicked()
            {
                egui::gui_zoom::zoom_in(&ctx);
            }

            if ui
                .add_enabled((zoom - 1.0).abs() > 1e-4, egui::Button::new("Сброс"))
                .on_hover_text("Сбросить масштаб на 100% (Ctrl + 0)")
                .clicked()
            {
                ctx.set_zoom_factor(1.0);
            }

            ui.separator();

            if ui
                .checkbox(&mut self.always_on_top, "Поверх окон")
                .on_hover_text(
                    "Закрепить окно поверх остальных приложений.\n\
                     Поддерживается в Windows, macOS и X11; на Wayland зависит от композитора.",
                )
                .changed()
            {
                let level = if self.always_on_top {
                    egui::WindowLevel::AlwaysOnTop
                } else {
                    egui::WindowLevel::Normal
                };
                ctx.send_viewport_cmd(egui::ViewportCommand::WindowLevel(level));
            }

            ui.separator();
            ui.label(RichText::new("8N1").weak())
                .on_hover_text("8 бит данных, без чётности, 1 стоп-бит, без управления потоком");
        });

        if let Some(error) = self.last_error.as_deref() {
            let color = ui.visuals().error_fg_color;
            ui.add(egui::Label::new(RichText::new(format!("Ошибка: {error}")).color(color)).wrap());
        }
    }

    fn terminal_panel(&mut self, ui: &mut egui::Ui) {
        let has_output = if self.show_hex {
            !self.hex_dump.is_empty()
        } else {
            !self.terminal.is_empty()
        };

        ui.horizontal(|ui| {
            ui.label(RichText::new("Вывод с порта").strong());
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui
                    .add_enabled(has_output, egui::Button::new("Копировать"))
                    .on_hover_text("Скопировать весь вывод в буфер обмена")
                    .clicked()
                {
                    let data = if self.show_hex {
                        self.hex_dump.as_str().to_owned()
                    } else {
                        self.terminal.as_str().to_owned()
                    };
                    ui.ctx().copy_text(data);
                }

                if ui
                    .add_enabled(has_output, egui::Button::new("Очистить"))
                    .on_hover_text("Очистить вывод")
                    .clicked()
                {
                    self.terminal.clear();
                    self.hex_dump.clear();
                    self.received_bytes = 0;
                }

                ui.separator();

                ui.checkbox(&mut self.show_hex, "HEX").on_hover_text(
                    "Показывать принятые байты в hex-виде.\n\
                         Удобно, если текст не читается: например, при неверной скорости \
                         порта приходят нули или «мусор».",
                );
            });
        });

        ui.add_space(4.0);

        let frame = egui::Frame::new()
            .fill(Color32::from_rgb(18, 20, 24))
            .stroke(ui.visuals().widgets.noninteractive.bg_stroke)
            .corner_radius(6)
            .inner_margin(10);

        frame.show(ui, |ui| {
            let scroll_height = ui.available_height();

            egui::ScrollArea::both()
                .id_salt("serial_output")
                .auto_shrink([false, false])
                .max_height(scroll_height)
                .stick_to_bottom(true)
                .show(ui, |ui| {
                    let output = if self.show_hex {
                        let text = self.hex_dump.as_str();
                        (!text.is_empty()).then_some(text)
                    } else {
                        (!self.terminal.is_empty()).then_some(self.terminal.as_str())
                    };

                    if let Some(text) = output {
                        ui.add(
                            egui::Label::new(
                                RichText::new(text)
                                    .monospace()
                                    .color(Color32::from_rgb(226, 232, 240)),
                            )
                            .selectable(true)
                            .extend(),
                        );
                    } else {
                        ui.label(
                            RichText::new(
                                "Здесь появится вывод с выбранного порта.\n\
                                 Подключите USB-устройство, выберите порт и нажмите «Подключиться».",
                            )
                            .monospace()
                            .color(Color32::from_rgb(130, 136, 148)),
                        );
                    }
                });
        });
    }

    fn status_bar(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            let dark_mode = ui.visuals().dark_mode;
            let success_color = if dark_mode {
                Color32::from_rgb(96, 205, 128)
            } else {
                Color32::from_rgb(24, 128, 62)
            };

            let (status, color) = match self.link {
                LinkState::Disconnected => {
                    ("Не подключено".to_owned(), ui.visuals().weak_text_color())
                }
                LinkState::Connecting => self
                    .connection
                    .as_ref()
                    .map(|connection| {
                        (
                            format!(
                                "Подключение: {} · {} бод…",
                                connection.port_name, connection.baud
                            ),
                            ui.visuals().warn_fg_color,
                        )
                    })
                    .unwrap_or_else(|| ("Подключение…".to_owned(), ui.visuals().warn_fg_color)),
                LinkState::Connected => self
                    .connection
                    .as_ref()
                    .map(|connection| {
                        (
                            format!(
                                "Подключено: {} · {} бод",
                                connection.port_name, connection.baud
                            ),
                            success_color,
                        )
                    })
                    .unwrap_or_else(|| ("Подключено".to_owned(), success_color)),
            };

            ui.colored_label(color, status);

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.label(format!("Принято: {}", format_bytes(self.received_bytes)));
            });
        });
    }
}

impl eframe::App for SerialMonitorApp {
    fn logic(&mut self, _ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.poll_serial();
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.handle_zoom_gestures(&ctx);

        egui::Panel::top("toolbar").show(ui, |ui| self.toolbar(ui));
        egui::Panel::bottom("status_bar").show(ui, |ui| self.status_bar(ui));
        egui::CentralPanel::default().show(ui, |ui| self.terminal_panel(ui));
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.stop_connection();
    }
}

impl Drop for SerialMonitorApp {
    fn drop(&mut self) {
        self.stop_connection();
    }
}

fn reader_loop(
    connection_id: u64,
    port_name: String,
    baud: u32,
    stop: Arc<AtomicBool>,
    tx: Sender<SerialEvent>,
    ctx: egui::Context,
) {
    let result = read_port(connection_id, &port_name, baud, &stop, &tx, &ctx);

    let kind = match result {
        Ok(()) => SerialEventKind::Closed { error: None },
        Err(error) => SerialEventKind::Closed { error: Some(error) },
    };

    let _ = tx.send(SerialEvent {
        connection_id,
        kind,
    });
    ctx.request_repaint();
}

fn read_port(
    connection_id: u64,
    port_name: &str,
    baud: u32,
    stop: &AtomicBool,
    tx: &Sender<SerialEvent>,
    ctx: &egui::Context,
) -> Result<(), String> {
    let mut port = serialport::new(port_name, baud)
        .data_bits(DataBits::Eight)
        .parity(Parity::None)
        .stop_bits(StopBits::One)
        .flow_control(FlowControl::None)
        .timeout(READ_TIMEOUT)
        .open()
        .map_err(|err| format!("Не удалось открыть {port_name} ({baud} бод): {err}"))?;

    if tx
        .send(SerialEvent {
            connection_id,
            kind: SerialEventKind::Opened,
        })
        .is_err()
    {
        return Ok(());
    }
    ctx.request_repaint();

    let mut decoder = Utf8StreamDecoder::new();
    let mut buffer = [0u8; READ_BUFFER_SIZE];

    while !stop.load(Ordering::Relaxed) {
        match port.read(&mut buffer) {
            Ok(0) => {
                // Таймаут чтения: ждём недолго, чтобы не нагружать процессор.
                thread::sleep(Duration::from_millis(5));
            }
            Ok(n) => {
                let bytes = buffer[..n].to_vec();
                let text = decoder.decode(&bytes);
                let event = SerialEvent {
                    connection_id,
                    kind: SerialEventKind::Data { text, bytes },
                };
                if tx.send(event).is_err() {
                    break;
                }
                ctx.request_repaint();
            }
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::TimedOut
                        | io::ErrorKind::WouldBlock
                        | io::ErrorKind::Interrupted
                ) => {}
            Err(err) => return Err(format!("Ошибка чтения {port_name}: {err}")),
        }
    }

    Ok(())
}

fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;

    let value = bytes as f64;
    if value < KB {
        format!("{bytes} Б")
    } else if value < MB {
        format!("{:.1} КБ", value / KB)
    } else if value < GB {
        format!("{:.2} МБ", value / MB)
    } else {
        format!("{:.2} ГБ", value / GB)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_byte_counts() {
        assert_eq!(format_bytes(0), "0 Б");
        assert_eq!(format_bytes(1023), "1023 Б");
        assert_eq!(format_bytes(1024), "1.0 КБ");
        assert_eq!(format_bytes(1024 * 1024), "1.00 МБ");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn prefers_x11_when_xwayland_display_is_available() {
        assert!(prefer_x11_for(None, Some(":0")));
        assert!(prefer_x11_for(None, Some(":1")));
        assert!(!prefer_x11_for(None, None));
        assert!(!prefer_x11_for(None, Some("")));
        assert!(prefer_x11_for(Some("x11"), None));
        assert!(!prefer_x11_for(Some("wayland"), Some(":0")));
        assert!(!prefer_x11_for(Some("wayland-native"), Some(":0")));
    }
}
