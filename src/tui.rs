//! `epm tui`: a full-screen interface to the same functions as the commands.
//!
//! The printer is slow, so every request runs on its own thread and reports
//! back through a channel; the screen stays responsive meanwhile.
use std::collections::BTreeMap;
use std::io::IsTerminal;
use std::ops::Range;
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use ratatui::Frame;
use ratatui::crossterm::event::{
    self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEvent, KeyEventKind,
    KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::crossterm::execute;
use ratatui::layout::{Constraint, Layout, Position, Rect};
use ratatui::style::{Color, Modifier, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Clear, List, ListItem, ListState, Paragraph, Wrap};

use crate::http::{LoginRequired, Printer, Saved, WrongPassword};
use crate::settings::{Settings, Tab, Values, convert, display, is_choice, is_editable, kind};
use crate::text::clean;
use crate::usb::{Network, UsbPrinter, join_payload};
use crate::xml::Elem;
use crate::{snmp, status};

const TICK: Duration = Duration::from_millis(100);
/// Many terminals send several wheel events for one notch. Those arrive together,
/// while even fast scrolling leaves more time than this between notches.
const NOTCH: Duration = Duration::from_millis(20);

pub fn run(printer: Printer, device: Option<PathBuf>) -> Result<()> {
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        bail!("the full-screen page needs a terminal");
    }
    let mut app = App::new(printer, device);
    app.start();
    // Runs after ratatui's own panic hook, which does not know about the mouse.
    let hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = execute!(std::io::stdout(), DisableMouseCapture);
        hook(info);
    }));
    let mut terminal = ratatui::try_init()?;
    let result = (|| {
        execute!(std::io::stdout(), EnableMouseCapture)?;
        while !app.quit {
            while let Ok(message) = app.inbox.try_recv() {
                app.receive(message);
            }
            terminal.draw(|frame| app.draw(frame))?;
            if event::poll(TICK)? {
                match event::read()? {
                    Event::Key(key) if key.kind != KeyEventKind::Release => app.key(key),
                    Event::Mouse(mouse) => app.mouse(mouse),
                    _ => {}
                }
            }
        }
        Ok(())
    })();
    let _ = execute!(std::io::stdout(), DisableMouseCapture);
    ratatui::restore();
    result
}

/// Something that needs the admin password, kept so it can be retried.
#[derive(Clone)]
enum Write {
    Save(Values),
    Press(String),
}

enum Message {
    Found(Result<BTreeMap<std::net::Ipv4Addr, String>>),
    Status(Result<Vec<(&'static str, String)>>),
    Settings(Result<Settings>),
    Written(Write, Result<Option<Saved>>),
    Scanned(Result<Vec<Network>>),
    Joining,
    Joined(Result<()>),
}

enum Input {
    Setting(String),
    WifiKey(Network),
    Login(Write),
}

enum Question {
    Write(Write),
    Join { ssid: String, payload: String },
    Quit,
}

enum Popup {
    Input {
        purpose: Input,
        title: String,
        text: String,
        secret: bool,
        error: String,
    },
    /// Choose a value for a setting: (wire value, label).
    Choice {
        setting: String,
        options: Vec<(String, String)>,
        state: ListState,
    },
    Printer {
        found: Vec<(String, String)>,
        state: ListState,
    },
    Confirm {
        question: Question,
        lines: Vec<String>,
    },
}

/// A running job. Quitting has to wait for one that changes the printer.
struct Busy {
    text: &'static str,
    writes: bool,
}

struct App {
    printer: Printer,
    device: Option<PathBuf>,
    settings: Option<Settings>,
    status: Option<Result<Vec<(&'static str, String)>>>,
    networks: Vec<Network>,
    /// Edits that are not saved yet.
    pending: Values,
    /// 0 is the status page, the last one is Wi-Fi, the printer's own tabs are between.
    page: usize,
    /// Where each visible tab was last drawn: columns and page.
    tab_columns: Vec<(Range<u16>, usize)>,
    /// Where the list that takes input was last drawn: the popup's, else the page's.
    list_area: Rect,
    last_scroll: Option<(KeyCode, Instant)>,
    list: ListState,
    popup: Option<Popup>,
    busy: Option<Busy>,
    message: (String, bool), // text, is an error
    quit: bool,
    outbox: Sender<Message>,
    inbox: Receiver<Message>,
}

impl App {
    fn new(printer: Printer, device: Option<PathBuf>) -> Self {
        let (outbox, inbox) = channel();
        App {
            printer,
            device,
            settings: None,
            status: None,
            networks: Vec::new(),
            pending: Values::new(),
            page: 0,
            tab_columns: Vec::new(),
            list_area: Rect::ZERO,
            last_scroll: None,
            list: ListState::default().with_selected(Some(0)),
            popup: None,
            busy: None,
            message: Default::default(),
            quit: false,
            outbox,
            inbox,
        }
    }

    // --- Jobs ---

    fn spawn(&self, job: impl FnOnce(&Sender<Message>) + Send + 'static) {
        let outbox = self.outbox.clone();
        thread::spawn(move || job(&outbox));
    }

    fn begin(&mut self, text: &'static str, writes: bool) {
        self.busy = Some(Busy { text, writes });
        self.message = Default::default();
    }

    /// Find the printer if needed, then load everything.
    fn start(&mut self) {
        if self.printer.host.is_empty() {
            self.begin("Looking for printers", false);
            let community = self.printer.community.clone();
            self.spawn(move |out| {
                let _ = out.send(Message::Found(snmp::discover(&community)));
            });
            return;
        }
        self.begin("Reading settings", false);
        self.status = None;
        let printer = self.printer.clone();
        self.spawn(move |out| {
            let _ = out.send(Message::Settings(printer.settings()));
        });
        let printer = self.printer.clone();
        self.spawn(move |out| {
            let _ = out.send(Message::Status(status::read(&printer)));
        });
    }

    fn write(&mut self, write: Write) {
        self.begin("Sending to the printer", true);
        let printer = self.printer.clone();
        self.spawn(move |out| {
            let result = match &write {
                Write::Save(values) => printer.save(values).map(Some),
                Write::Press(name) => printer
                    .store(&[(name.clone(), "PRESSED".to_string())])
                    .map(|()| None),
            };
            let _ = out.send(Message::Written(write, result));
        });
    }

    fn scan(&mut self) {
        self.begin("Scanning over USB", false);
        let device = self.device.clone();
        self.spawn(move |out| {
            let result = UsbPrinter::open(device.as_deref()).and_then(|usb| usb.scan());
            let _ = out.send(Message::Scanned(result));
        });
    }

    fn join(&mut self, ssid: String, payload: String) {
        self.begin("Sending the Wi-Fi settings", true);
        let device = self.device.clone();
        self.spawn(move |out| {
            let result = (|| {
                let usb = UsbPrinter::open(device.as_deref())?;
                usb.configure(&payload)?;
                let _ = out.send(Message::Joining);
                usb.wait_connected(&ssid)
            })();
            let _ = out.send(Message::Joined(result));
        });
    }

    fn receive(&mut self, message: Message) {
        // The status page loads on its own and never blocks anything.
        if let Message::Status(result) = message {
            self.status = Some(result);
            return;
        }
        if let Message::Joining = message {
            self.begin("Accepted, waiting for the printer to connect", false);
            return;
        }
        self.busy = None;
        match message {
            Message::Found(Err(e)) => self.fail(&e),
            Message::Found(Ok(found)) => {
                let mut found: Vec<_> = found
                    .into_iter()
                    .map(|(ip, model)| (ip.to_string(), model))
                    .collect();
                match found.len() {
                    0 => self.error(
                        "No printer found on the network. Press r to retry, or set up Wi-Fi over USB on the last tab.",
                    ),
                    1 => {
                        self.printer.host = found.remove(0).0;
                        self.start();
                    }
                    _ => {
                        self.popup = Some(Popup::Printer {
                            found,
                            state: ListState::default().with_selected(Some(0)),
                        });
                    }
                }
            }
            Message::Settings(Ok(settings)) => self.replace_settings(settings),
            Message::Settings(Err(e)) => self.fail(&e),
            Message::Written(write, result) => self.written(write, result),
            Message::Scanned(Ok(networks)) => {
                self.networks = networks.into_iter().filter(|n| !n.is_self).collect();
                self.message.0 = match self.networks.len() {
                    0 => "The printer sees no networks. Press r to scan again.".into(),
                    n => format!("{n} networks. Press Enter to join one."),
                };
                self.select(0);
            }
            Message::Scanned(Err(e)) | Message::Joined(Err(e)) => self.fail(&e),
            Message::Joined(Ok(())) => {
                // Its address may be new.
                self.printer.host.clear();
                self.start();
            }
            Message::Status(_) | Message::Joining => {}
        }
    }

    fn written(&mut self, write: Write, result: Result<Option<Saved>>) {
        let error = match result {
            Ok(saved) => {
                self.message = match &saved {
                    None => ("Sent.".into(), false),
                    Some(Saved::Verified(_)) => ("Saved and verified.".into(), false),
                    Some(Saved::Unchecked(e)) => (
                        format!("Sent, but could not read the settings back: {e:#}"),
                        true,
                    ),
                };
                if saved.is_some() {
                    self.pending.clear();
                }
                if let Some(Saved::Verified(settings)) = saved {
                    self.replace_settings(settings);
                }
                return;
            }
            Err(e) => e,
        };
        let wrong = error.is::<WrongPassword>();
        if !wrong && !error.is::<LoginRequired>() {
            return self.fail(&error);
        }
        self.printer.password = None;
        self.popup = Some(Popup::Input {
            title: format!("Password for {}", self.printer.user),
            purpose: Input::Login(write),
            text: String::new(),
            secret: true,
            error: if wrong {
                error.to_string()
            } else {
                String::new()
            },
        });
    }

    fn replace_settings(&mut self, settings: Settings) {
        self.pending
            .retain(|(name, value)| settings.exact(name).is_some() && !settings.holds(name, value));
        self.settings = Some(settings);
        self.page = self.page.min(self.wifi_page());
        self.select(self.list.selected().unwrap_or(0));
    }

    fn error(&mut self, text: &str) {
        self.message = (clean(text), true);
    }

    fn fail(&mut self, e: &anyhow::Error) {
        self.error(&format!("{e:#}"));
    }

    // --- What is on screen ---

    fn wifi_page(&self) -> usize {
        self.settings.as_ref().map_or(0, |s| s.tabs.len()) + 1
    }

    fn tab(&self) -> Option<(&Settings, &Tab)> {
        let settings = self.settings.as_ref()?;
        Some((settings, settings.tabs.get(self.page.checked_sub(1)?)?))
    }

    fn row(&self) -> Option<(&Settings, &Elem)> {
        let (settings, tab) = self.tab()?;
        Some((settings, tab.rows.get(self.list.selected()?)?))
    }

    fn row_count(&self) -> usize {
        match self.tab() {
            Some((_, tab)) => tab.rows.len(),
            None if self.page == self.wifi_page() => self.networks.len(),
            None => 0,
        }
    }

    fn select(&mut self, index: usize) {
        self.list
            .select(Some(index.min(self.row_count().saturating_sub(1))));
    }

    fn pending(&self, name: &str) -> Option<&str> {
        let (_, value) = self.pending.iter().find(|(k, _)| k == name)?;
        Some(value)
    }

    fn stage(&mut self, name: &str, value: String) {
        self.pending.retain(|(k, _)| k != name);
        if let Some(settings) = &self.settings
            && !settings.holds(name, &value)
        {
            self.pending.push((name.to_string(), value));
        }
    }

    // --- Keys ---

    fn key(&mut self, key: KeyEvent) {
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            if key.code == KeyCode::Char('c') {
                self.quit = true;
            }
            return;
        }
        if let Some(popup) = self.popup.take() {
            return self.popup_key(popup, key.code);
        }
        let selected = self.list.selected().unwrap_or(0);
        match key.code {
            KeyCode::Char('q') => return self.ask_quit(),
            KeyCode::Right | KeyCode::Tab | KeyCode::Char('l') => {
                return self.turn((self.page + 1) % (self.wifi_page() + 1));
            }
            KeyCode::Left | KeyCode::BackTab | KeyCode::Char('h') => {
                return self.turn(self.page.checked_sub(1).unwrap_or(self.wifi_page()));
            }
            KeyCode::Down | KeyCode::Char('j') => return self.select(selected + 1),
            KeyCode::Up | KeyCode::Char('k') => return self.select(selected.saturating_sub(1)),
            KeyCode::PageDown => return self.select(selected + 10),
            KeyCode::PageUp => return self.select(selected.saturating_sub(10)),
            KeyCode::Home => return self.select(0),
            KeyCode::End => return self.select(usize::MAX),
            _ => {}
        }
        // Everything below starts something or changes the edits.
        if self.busy.is_some() {
            return;
        }
        let wifi = self.page == self.wifi_page();
        match key.code {
            KeyCode::Char('r') if wifi => self.scan(),
            KeyCode::Char('r') => self.start(),
            KeyCode::Enter if wifi => self.pick_network(),
            KeyCode::Enter => self.edit(),
            KeyCode::Char('s') => self.review(),
            KeyCode::Char('u') => {
                if let Some(tag) = self.row().map(|(_, e)| e.tag.clone()) {
                    self.pending.retain(|(name, _)| *name != tag);
                }
            }
            KeyCode::Char('d') => {
                let values = self.tab().map(|(settings, tab)| settings.factory(tab));
                if let Some(values) = values {
                    for (name, value) in values {
                        self.stage(&name, value);
                    }
                    self.message = (
                        "Factory values filled in for this tab. Press s to review and save.".into(),
                        false,
                    );
                }
            }
            _ => {}
        }
    }

    /// Clicking a tab opens it. Clicking a row selects it, and clicking the selected
    /// row is like Enter. The wheel works like the arrow keys.
    fn mouse(&mut self, mouse: MouseEvent) {
        match mouse.kind {
            MouseEventKind::ScrollDown => self.scroll(KeyCode::Down, Instant::now()),
            MouseEventKind::ScrollUp => self.scroll(KeyCode::Up, Instant::now()),
            MouseEventKind::Down(MouseButton::Left) => {
                self.click(Position::new(mouse.column, mouse.row));
            }
            _ => {}
        }
    }

    /// One step per notch of the wheel.
    fn scroll(&mut self, direction: KeyCode, now: Instant) {
        let repeated = self
            .last_scroll
            .is_some_and(|(last, at)| last == direction && now.duration_since(at) < NOTCH);
        if !repeated {
            self.last_scroll = Some((direction, now));
            self.key(direction.into());
        }
    }

    fn click(&mut self, at: Position) {
        let rows = self.row_count();
        let (state, len) = match &mut self.popup {
            None if at.y == 0 => {
                let hit = self.tab_columns.iter().find(|(c, _)| c.contains(&at.x));
                if let Some(&(_, page)) = hit {
                    self.turn(page);
                }
                return;
            }
            None => (&mut self.list, rows),
            Some(Popup::Choice { options, state, .. }) => (state, options.len()),
            Some(Popup::Printer { found, state }) => (state, found.len()),
            Some(_) => return,
        };
        if !self.list_area.contains(at) {
            return;
        }
        let row = state.offset() + (at.y - self.list_area.y) as usize;
        if row >= len {
            return;
        }
        if state.selected() == Some(row) {
            self.key(KeyCode::Enter.into());
        } else {
            state.select(Some(row));
        }
    }

    fn turn(&mut self, page: usize) {
        self.page = page;
        self.message = Default::default();
        self.select(0);
        if page == self.wifi_page() && self.networks.is_empty() {
            self.message.0 = "Connect the printer by USB, then press r to scan.".into();
        }
    }

    fn ask_quit(&mut self) {
        if self.busy.as_ref().is_some_and(|b| b.writes) {
            self.error("Still sending to the printer; wait a moment.");
        } else if self.pending.is_empty() {
            self.quit = true;
        } else {
            self.popup = Some(Popup::Confirm {
                question: Question::Quit,
                lines: vec![format!(
                    "Quit and lose {} unsaved change(s)?",
                    self.pending.len()
                )],
            });
        }
    }

    /// Enter on a row: change the setting, or run the action.
    fn edit(&mut self) {
        let Some((settings, e)) = self.row() else {
            return;
        };
        let title = clean(e.attr("STRING").filter(|s| !s.is_empty()).unwrap_or(&e.tag));
        if kind(e) == "BUTTON" {
            if let Some(url) = e.attr("URL").filter(|u| !u.is_empty()) {
                let text = format!("Open this in a web browser: {}{url}", self.printer.base());
                self.message = (clean(&text), false);
                return;
            }
            let mut lines = vec![format!("{title} on {}?", clean(&self.printer.host))];
            if let Some(help) = e.child("HELPTEXT").and_then(|h| h.attr("STRING")) {
                lines.insert(0, clean(help));
            }
            let question = Question::Write(Write::Press(e.tag.clone()));
            self.popup = Some(Popup::Confirm { question, lines });
            return;
        }
        if !is_editable(e) {
            return self.error("This value is read-only.");
        }
        if let Some(reason) = settings.blocked(&e.tag, &self.pending) {
            return self.error(&format!("{}: {reason}", e.tag));
        }
        let value = self.pending(&e.tag).or(e.attr("CURRENT"));
        let value = value.unwrap_or_default().to_string();
        self.popup = Some(if is_choice(e) {
            let options: Vec<_> = e
                .children
                .iter()
                .map(|c| (c.tag.clone(), clean(c.attr("STRING").unwrap_or(&c.tag))))
                .collect();
            let current = options.iter().position(|(tag, _)| *tag == value);
            Popup::Choice {
                setting: e.tag.clone(),
                options,
                state: ListState::default().with_selected(Some(current.unwrap_or(0))),
            }
        } else {
            let secret = kind(e) == "PWEDITBOX";
            let limits = match (kind(e), e.attr("MIN"), e.attr("MAX")) {
                ("INTEGER", Some(min), Some(max)) => {
                    format!(" ({})", clean(&format!("{min}..{max}")))
                }
                _ => String::new(),
            };
            Popup::Input {
                title: title + &limits,
                purpose: Input::Setting(e.tag.clone()),
                text: if secret { String::new() } else { value },
                secret,
                error: String::new(),
            }
        });
    }

    fn review(&mut self) {
        let Some(settings) = &self.settings else {
            return;
        };
        if self.pending.is_empty() {
            self.message = ("Nothing to save.".into(), false);
            return;
        }
        let blocked = self.pending.iter().find_map(|(name, _)| {
            let reason = settings.blocked(name, &self.pending)?;
            Some(format!("{name}: {reason}"))
        });
        if let Some(reason) = blocked {
            return self.error(&reason);
        }
        let mut lines: Vec<_> = self
            .pending
            .iter()
            .filter_map(|(name, value)| {
                let e = settings.exact(name)?;
                let old = display(e, e.attr("CURRENT"), false);
                let new = display(e, Some(value), false);
                Some(clean(&format!("{name}: {old} -> {new}")))
            })
            .collect();
        lines.push(format!("Save to {}?", clean(&self.printer.host)));
        self.popup = Some(Popup::Confirm {
            question: Question::Write(Write::Save(self.pending.clone())),
            lines,
        });
    }

    fn pick_network(&mut self) {
        let Some(network) = self
            .list
            .selected()
            .and_then(|i| self.networks.get(i))
            .cloned()
        else {
            return self.scan();
        };
        if network.needs_key() {
            self.popup = Some(Popup::Input {
                title: format!("Password for {}", clean(network.ssid())),
                purpose: Input::WifiKey(network),
                text: String::new(),
                secret: true,
                error: String::new(),
            });
        } else if let Err(e) = self.ask_join(&network, None) {
            self.fail(&e);
        }
    }

    fn ask_join(&mut self, network: &Network, key: Option<&str>) -> Result<()> {
        let payload = join_payload(network, key, None)?;
        let ssid = network.ssid().to_string();
        self.popup = Some(Popup::Confirm {
            lines: vec![format!(
                "Replace the printer's Wi-Fi settings and join {}?",
                clean(&ssid)
            )],
            question: Question::Join { ssid, payload },
        });
        Ok(())
    }

    /// Handle a key in a popup, and put the popup back if it stays open.
    fn popup_key(&mut self, mut popup: Popup, key: KeyCode) {
        if key == KeyCode::Esc {
            return;
        }
        match &mut popup {
            Popup::Input { text, error, .. } => match key {
                KeyCode::Enter => return self.submit(popup),
                KeyCode::Backspace => {
                    text.pop();
                }
                KeyCode::Char(c) => {
                    text.push(c);
                    error.clear();
                }
                _ => {}
            },
            Popup::Choice {
                setting,
                options,
                state,
            } => {
                if key == KeyCode::Enter {
                    let value = state.selected().and_then(|i| options.get(i));
                    if let Some((value, _)) = value {
                        self.stage(setting, value.clone());
                    }
                    return;
                }
                move_in(state, options.len(), key);
            }
            Popup::Printer { found, state } => {
                if key == KeyCode::Enter {
                    if let Some((ip, _)) = state.selected().and_then(|i| found.get(i)) {
                        self.printer.host = ip.clone();
                        self.start();
                    }
                    return;
                }
                move_in(state, found.len(), key);
            }
            Popup::Confirm { .. } => match key {
                KeyCode::Char('y' | 'Y') => {
                    let Popup::Confirm { question, .. } = popup else {
                        return;
                    };
                    return match question {
                        Question::Write(write) => self.write(write),
                        Question::Join { ssid, payload } => self.join(ssid, payload),
                        Question::Quit => self.quit = true,
                    };
                }
                KeyCode::Char('n' | 'N') => return,
                _ => {}
            },
        }
        self.popup = Some(popup);
    }

    /// Enter in a text popup. A refused value keeps it open and says why.
    fn submit(&mut self, popup: Popup) {
        let Popup::Input {
            purpose,
            title,
            text,
            secret,
            ..
        } = popup
        else {
            return;
        };
        let result = match &purpose {
            Input::Setting(name) => match self.settings.as_ref().and_then(|s| s.exact(name)) {
                Some(e) => convert(e, &text).map(|value| self.stage(name, value)),
                None => Ok(()),
            },
            Input::WifiKey(network) => self.ask_join(network, Some(&text)),
            Input::Login(write) => {
                self.printer.password = Some(text.clone());
                self.write(write.clone());
                Ok(())
            }
        };
        if let Err(e) = result {
            self.popup = Some(Popup::Input {
                purpose,
                title,
                text,
                secret,
                error: format!("{e:#}"),
            });
        }
    }

    // --- Drawing ---

    fn draw(&mut self, frame: &mut Frame) {
        let [tabs, body, footer] = Layout::vertical([
            Constraint::Length(2),
            Constraint::Min(0),
            Constraint::Length(2),
        ])
        .areas(frame.area());
        self.list_area = body;
        frame.render_widget(self.tab_bar(tabs.width), tabs);
        if self.page == 0 {
            frame.render_widget(self.status_view(), body);
        } else {
            let rows = match self.tab() {
                Some((settings, tab)) => self.setting_rows(settings, tab),
                None => self.networks.iter().map(network_row).collect(),
            };
            let list = List::new(rows).highlight_style(Modifier::REVERSED);
            frame.render_stateful_widget(list, body, &mut self.list);
        }
        frame.render_widget(self.footer(), footer);
        self.draw_popup(frame);
    }

    fn tab_bar(&mut self, width: u16) -> Paragraph<'static> {
        let mut names = vec!["Status".to_string()];
        if let Some(settings) = &self.settings {
            names.extend(settings.tabs.iter().map(|t| match t.title.as_str() {
                "" => clean(&t.tag),
                title => clean(title),
            }));
        }
        names.push("Wi-Fi setup".to_string());
        // Keep the current tab in view on narrow terminals.
        let mut first = 0;
        let size = |names: &[String]| names.iter().map(|n| n.chars().count() + 3).sum::<usize>();
        while first < self.page && size(&names[first..=self.page]) > width as usize {
            first += 1;
        }
        let mut spans = Vec::new();
        let mut column = 0;
        self.tab_columns.clear();
        for (i, name) in names.into_iter().enumerate().skip(first) {
            let style = if i == self.page {
                Style::new().add_modifier(Modifier::REVERSED | Modifier::BOLD)
            } else {
                Style::new()
            };
            let span = Span::styled(format!(" {name} "), style);
            let end = column + span.width() as u16;
            self.tab_columns.push((column..end, i));
            column = end + 1;
            spans.push(span);
            spans.push(Span::raw(" "));
        }
        Paragraph::new(Line::from(spans))
    }

    fn status_view(&self) -> Paragraph<'static> {
        let lines = match &self.status {
            Some(Ok(rows)) => rows
                .iter()
                .map(|(name, value)| {
                    Line::from(vec![
                        format!(" {name:<13}").bold(),
                        Span::raw(value.clone()),
                    ])
                })
                .collect(),
            Some(Err(e)) => vec![Line::from(clean(&format!(" No status: {e:#}")).red())],
            None if self.printer.host.is_empty() => Vec::new(),
            None => vec![Line::from(" Reading status...")],
        };
        Paragraph::new(lines).wrap(Wrap { trim: false })
    }

    fn setting_rows(&self, settings: &Settings, tab: &Tab) -> Vec<ListItem<'static>> {
        tab.rows
            .iter()
            .map(|e| {
                if kind(e) == "BUTTON" {
                    let title = clean(e.attr("STRING").unwrap_or_default());
                    return ListItem::new(format!(" {:<27}[{title}]", clean(&e.tag)));
                }
                let editable = is_editable(e);
                let edited = self.pending(&e.tag).filter(|_| editable);
                let value = clean(&display(e, edited.or(e.attr("CURRENT")), false));
                let note = match editable {
                    true => settings.blocked(&e.tag, &self.pending),
                    false => Some("read-only".to_string()),
                };
                let mark = if edited.is_some() { '*' } else { ' ' };
                let style = match (edited, &note) {
                    (Some(_), _) => Style::new().fg(Color::Yellow),
                    (None, Some(_)) => Style::new().add_modifier(Modifier::DIM),
                    (None, None) => Style::new(),
                };
                let note = note.map_or(String::new(), |n| format!("   ({})", clean(&n)));
                ListItem::new(format!("{mark}{:<27}{value}{note}", clean(&e.tag))).style(style)
            })
            .collect()
    }

    fn footer(&self) -> Paragraph<'static> {
        let first = match (&self.busy, &self.message) {
            (Some(busy), _) => Line::from(format!(" {}...", busy.text)).cyan(),
            (None, (text, true)) => Line::from(format!(" {text}")).red(),
            (None, (text, false)) => Line::from(format!(" {text}")),
        };
        let mut keys = String::from(" \u{2190}\u{2192} tabs  ");
        if self.page == self.wifi_page() {
            keys += "Enter join  r scan  ";
        } else {
            if self.page > 0 {
                keys += "Enter change  u undo  d factory values  ";
            }
            keys += "r reload  ";
        }
        if !self.pending.is_empty() {
            keys += &format!("s save {} change(s)  ", self.pending.len());
        }
        keys += "q quit";
        Paragraph::new(vec![first, Line::from(keys).dim()])
    }

    fn draw_popup(&mut self, frame: &mut Frame) {
        let area = frame.area();
        match &mut self.popup {
            None => {}
            Some(Popup::Input {
                title,
                text,
                secret,
                error,
                ..
            }) => {
                let inner = open_popup(frame, title, 60, if error.is_empty() { 2 } else { 4 });
                let shown = match secret {
                    true => "*".repeat(text.chars().count()),
                    false => clean_keeping_spaces(text),
                };
                // Show the end of long values, with room for the cursor.
                let room = inner.width.saturating_sub(1) as usize;
                let skip = shown.chars().count().saturating_sub(room);
                let line = Line::from(shown.chars().skip(skip).collect::<String>());
                let cursor = inner.x + line.width() as u16;
                let hint = Line::from("Enter accept  Esc cancel").dim();
                let mut lines = vec![line, hint];
                if !error.is_empty() {
                    lines.insert(1, Line::from(clean(error)).red());
                }
                frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);
                if inner.height > 0 && cursor < inner.right() {
                    frame.set_cursor_position((cursor, inner.y));
                }
            }
            Some(Popup::Choice {
                setting,
                options,
                state,
            }) => {
                let inner = open_popup(frame, setting, 50, options.len() as u16);
                self.list_area = inner;
                let rows = options
                    .iter()
                    .map(|(_, label)| ListItem::new(label.clone()));
                let list = List::new(rows).highlight_style(Modifier::REVERSED);
                frame.render_stateful_widget(list, inner, state);
            }
            Some(Popup::Printer { found, state }) => {
                let inner = open_popup(frame, "Choose a printer", 60, found.len() as u16);
                self.list_area = inner;
                let rows = found
                    .iter()
                    .map(|(ip, model)| ListItem::new(format!("{ip:<16}{model}")));
                let list = List::new(rows).highlight_style(Modifier::REVERSED);
                frame.render_stateful_widget(list, inner, state);
            }
            Some(Popup::Confirm { lines, .. }) => {
                // Keep the question visible even if the list of changes is too long.
                let room = area.height.saturating_sub(4) as usize;
                let mut shown = lines.clone();
                if shown.len() > room && room >= 2 {
                    let question = shown.pop().unwrap_or_default();
                    let hidden = shown.len() - (room - 2);
                    shown.truncate(room - 2);
                    shown.push(format!("...and {hidden} more"));
                    shown.push(question);
                }
                let widest = shown.iter().map(|l| l.chars().count()).max().unwrap_or(0);
                let width = (widest as u16 + 2).clamp(40, area.width.max(42) - 2);
                let wrapped = |l: &String| l.chars().count().div_ceil(width as usize - 2).max(1);
                let height = shown.iter().map(wrapped).sum::<usize>() as u16 + 1;
                let inner = open_popup(frame, "Confirm", width, height);
                let mut text: Vec<_> = shown.into_iter().map(Line::from).collect();
                text.push(Line::from("y yes  n no").dim());
                frame.render_widget(Paragraph::new(text).wrap(Wrap { trim: false }), inner);
            }
        }
    }
}

fn move_in(state: &mut ListState, len: usize, key: KeyCode) {
    let at = state.selected().unwrap_or(0);
    let to = match key {
        KeyCode::Down | KeyCode::Char('j') => at + 1,
        KeyCode::Up | KeyCode::Char('k') => at.saturating_sub(1),
        _ => at,
    };
    state.select(Some(to.min(len.saturating_sub(1))));
}

/// Like `clean`, but typed spaces stay visible.
fn clean_keeping_spaces(text: &str) -> String {
    text.chars()
        .map(|c| if crate::text::is_printable(c) { c } else { ' ' })
        .collect()
}

fn network_row(n: &Network) -> ListItem<'static> {
    ListItem::new(format!(
        " {:<34}{:<12}ch {:<5}{}",
        clean(n.ssid()),
        clean(n.security()),
        clean(n.get("CHANNEL").unwrap_or("?")),
        clean(n.get("LINK_QUALITY").unwrap_or_default())
    ))
}

/// Draw an empty box in the middle of the screen and return its inside.
fn open_popup(frame: &mut Frame, title: &str, width: u16, height: u16) -> Rect {
    let area = frame.area();
    let (width, height) = ((width + 2).min(area.width), (height + 2).min(area.height));
    let area = Rect {
        x: area.x + (area.width - width) / 2,
        y: area.y + (area.height - height) / 2,
        width,
        height,
    };
    let block = Block::bordered().title(format!(" {} ", clean(title)));
    let inner = block.inner(area);
    frame.render_widget(Clear, area);
    frame.render_widget(block, area);
    inner
}

#[cfg(test)]
#[path = "../tests/mock/mod.rs"]
mod mock;

#[cfg(test)]
mod tests {
    use super::mock::{Auth, Mock};
    use super::*;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    fn start(mock: &Mock) -> App {
        let printer = Printer {
            host: format!("127.0.0.1:{}", mock.port),
            community: "public".into(),
            user: "admin".into(),
            password: None,
        };
        let mut app = App::new(printer, Some("/nonexistent".into()));
        app.start();
        settle(&mut app);
        app
    }

    fn settle(app: &mut App) {
        while app.busy.is_some() {
            let message = app.inbox.recv_timeout(Duration::from_secs(10)).unwrap();
            app.receive(message);
        }
    }

    /// Press keys: `<Name>` for special ones, anything else is typed.
    fn press(app: &mut App, keys: &str) {
        let mut rest = keys;
        while let Some(c) = rest.chars().next() {
            let special = rest.strip_prefix('<').and_then(|r| r.split_once('>'));
            let code = match special {
                Some((name, after)) => {
                    rest = after;
                    match name {
                        "Enter" => KeyCode::Enter,
                        "Esc" => KeyCode::Esc,
                        "Back" => KeyCode::Backspace,
                        "Down" => KeyCode::Down,
                        "Right" => KeyCode::Right,
                        "Left" => KeyCode::Left,
                        _ => panic!("unknown key {name}"),
                    }
                }
                None => {
                    rest = &rest[c.len_utf8()..];
                    KeyCode::Char(c)
                }
            };
            app.key(code.into());
            settle(app);
        }
    }

    fn screen(app: &mut App, width: u16, height: u16) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|frame| app.draw(frame)).unwrap();
        terminal.backend().to_string()
    }

    #[test]
    fn edit_log_in_and_save() {
        for auth in [Auth::Basic, Auth::Digest] {
            let mock = Mock::new(auth, false);
            let mut app = start(&mock);
            press(&mut app, "<Right><Enter><Back>99<Enter>");
            let text = screen(&mut app, 80, 24);
            assert!(text.contains("must be 1..60"), "{text}");
            assert!(text.contains(" Power Save (1..60) "), "{text}");
            press(&mut app, "<Back><Back>7<Enter>");
            let text = screen(&mut app, 80, 24);
            assert!(text.contains("*PowerSave"), "{text}");
            press(&mut app, "s");
            assert!(screen(&mut app, 80, 24).contains("PowerSave: 1 -> 7"));
            assert!(mock.posts().is_empty());
            press(&mut app, "ybad<Enter>");
            let text = screen(&mut app, 80, 24);
            assert!(text.contains("wrong user name"), "{text}");
            assert!(mock.posts().is_empty());
            press(&mut app, "pw");
            assert!(!screen(&mut app, 80, 24).contains("pw"));
            press(&mut app, "<Enter>");
            assert!(screen(&mut app, 80, 24).contains("Saved and verified"));
            assert!(app.pending.is_empty());
            assert!(app.settings.as_ref().unwrap().holds("PowerSave", "7"));
            assert_eq!(mock.posts().len(), 1);
        }
    }

    #[test]
    fn dependencies_and_choices() {
        let mock = Mock::new(Auth::None, false);
        let mut app = start(&mock);
        press(&mut app, "<Right><Right><Down><Down><Down><Down><Enter>");
        assert!(
            app.message.0.contains("requires Assign"),
            "{:?}",
            app.message
        );
        press(&mut app, "k<Enter><Down><Enter><Down><Enter>");
        assert!(matches!(app.popup, Some(Popup::Input { .. })));
        press(&mut app, "<Back>9<Enter>s");
        let text = screen(&mut app, 80, 24);
        assert!(text.contains("Assign: Automatic -> Manually"), "{text}");
        assert!(text.contains("IPAddress: 10.0.0.2 -> 10.0.0.9"), "{text}");
        // Undoing the first edit leaves the second one impossible.
        press(&mut app, "nkus");
        assert!(app.popup.is_none() && app.message.1);
        assert!(mock.posts().is_empty());
    }

    #[test]
    fn nothing_is_sent_without_yes() {
        let mock = Mock::new(Auth::None, false);
        let mut app = start(&mock);
        press(&mut app, "<Right>ds<Esc>s<Enter>n");
        press(&mut app, "<Right><Right><Enter>n<Enter><Esc>");
        assert!(mock.posts().is_empty());
        press(&mut app, "<Enter>y");
        assert!(
            mock.posts()[0]
                .1
                .contains("<PrintConfig CURRENT=\"PRESSED\" />")
        );
        // Unsaved factory values: quitting asks first.
        press(&mut app, "q");
        assert!(!app.quit);
        press(&mut app, "y");
        assert!(app.quit);
    }

    #[test]
    fn failed_save_keeps_the_edits() {
        let mock = Mock::new(Auth::None, true);
        let mut app = start(&mock);
        press(&mut app, "<Right><Enter>5<Enter>sy");
        assert!(app.message.0.contains("did not change: PowerSave"));
        assert_eq!(app.pending("PowerSave"), Some("15"));
    }

    #[test]
    fn keys_wait_for_running_jobs() {
        let mock = Mock::new(Auth::None, false);
        let mut app = start(&mock);
        app.begin("Sending", true);
        for key in ['q', 'r', 's', 'd'] {
            app.key(KeyCode::Char(key).into());
        }
        assert!(!app.quit && app.popup.is_none() && app.pending.is_empty());
        app.key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert!(app.quit);
    }

    #[test]
    fn mouse_opens_tabs_and_scrolls() {
        let mock = Mock::new(Auth::None, false);
        let mut app = start(&mock);
        let event = |kind, column, row| MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        };
        let click = |column, row| event(MouseEventKind::Down(MouseButton::Left), column, row);
        // On a narrow screen the first tabs scroll away, so positions depend on the page.
        for width in [80, 24] {
            for page in 0..=app.wifi_page() {
                app.turn(page);
                screen(&mut app, width, 24);
                for (columns, target) in app.tab_columns.clone() {
                    for column in [columns.start, columns.end - 1] {
                        app.turn(page);
                        app.mouse(click(column, 0));
                        assert_eq!(app.page, target);
                    }
                }
            }
        }
        app.turn(1);
        let text = screen(&mut app, 80, 24);
        let column = text.lines().next().unwrap().find("Network").unwrap() as u16 - 1;
        app.mouse(click(column, 1));
        app.mouse(click(79, 0));
        assert_eq!(app.page, 1);
        app.mouse(event(MouseEventKind::ScrollDown, 5, 5));
        assert_eq!(app.list.selected(), Some(1));
        press(&mut app, "<Enter>");
        app.mouse(click(column, 0));
        assert!(app.page == 1 && app.popup.is_some());
        press(&mut app, "<Esc>");
        app.mouse(click(column, 0));
        assert_eq!(app.page, 2);
    }

    #[test]
    fn wheel_moves_one_row_per_notch() {
        let mock = Mock::new(Auth::None, false);
        let mut app = start(&mock);
        app.turn(2);
        let begin = Instant::now();
        let mut scroll = |direction, milliseconds| {
            app.scroll(direction, begin + Duration::from_millis(milliseconds));
            app.list.selected().unwrap()
        };
        for (notch, start) in [(1, 0), (2, 40), (3, 80)] {
            for event in 0..3 {
                assert_eq!(scroll(KeyCode::Down, start + event), notch);
            }
        }
        // Turning back works at once.
        assert_eq!(scroll(KeyCode::Up, 85), 2);
        assert_eq!(scroll(KeyCode::Up, 86), 2);
    }

    #[test]
    fn mouse_picks_rows() {
        /// Click the first place on screen that shows `text`.
        fn click(app: &mut App, height: u16, text: &str) {
            let shown = screen(app, 80, height);
            let (row, line) = shown
                .lines()
                .enumerate()
                .find(|(_, l)| l.contains(text))
                .unwrap_or_else(|| panic!("no {text} in {shown}"));
            // Each line starts with a quote that is not on screen.
            let column = line[..line.find(text).unwrap()].chars().count() - 1;
            app.click(Position::new(column as u16, row as u16));
            settle(app);
        }
        let mock = Mock::new(Auth::None, false);
        let mut app = start(&mock);
        click(&mut app, 24, "System");
        click(&mut app, 24, "AutoOff");
        assert!(app.popup.is_none() && app.list.selected() == Some(1));
        click(&mut app, 24, "AutoOff");
        assert!(matches!(app.popup, Some(Popup::Choice { .. })));
        // Outside the popup's list nothing happens, not even on a tab.
        click(&mut app, 24, "PowerSave");
        click(&mut app, 24, "Network");
        assert!(app.page == 1 && app.popup.is_some());
        app.click(Position::new(app.list_area.x, app.list_area.y)); // Off
        assert!(app.popup.is_some());
        app.click(Position::new(app.list_area.x, app.list_area.y));
        assert!(app.popup.is_none());
        assert_eq!(app.pending("AutoOff"), Some("Off"));
        // Empty space below the rows, and a list scrolled on a short screen.
        screen(&mut app, 80, 24);
        app.click(Position::new(5, 20));
        assert!(app.popup.is_none() && app.list.selected() == Some(1));
        click(&mut app, 24, "Network");
        app.select(5);
        click(&mut app, 7, "Assign ");
        assert_eq!(app.row().unwrap().1.tag, "Assign");
        assert!(app.list.offset() > 0);
        assert!(mock.posts().is_empty());
    }

    #[test]
    fn wifi_setup() {
        let mock = Mock::new(Auth::None, false);
        let mut app = start(&mock);
        press(&mut app, "<Left>r");
        assert!(app.message.0.contains("cannot open"), "{:?}", app.message);
        let network = |xml: &str| {
            crate::usb::test_networks(&format!(
                "<ROOT><PRINTERSETTINGSINFO>{xml}</PRINTERSETTINGSINFO></ROOT>"
            ))
        };
        app.receive(Message::Scanned(Ok(network(
            r#"<INFORMATION><SSID current="portthru"/></INFORMATION>
            <INFORMATION><SSID current="Home"/><SECURITY current="WPA2"/></INFORMATION>
            <INFORMATION><SSID current="Office"/><SECURITY current="WEP"/></INFORMATION>"#,
        ))));
        let text = screen(&mut app, 80, 24);
        assert!(
            text.contains("Home") && !text.contains("portthru"),
            "{text}"
        );
        press(&mut app, "<Enter>short<Enter>");
        assert!(screen(&mut app, 80, 24).contains("8-63"));
        press(&mut app, "but longer<Enter>");
        let text = screen(&mut app, 80, 24);
        assert!(text.contains("join Home?"), "{text}");
        assert!(!text.contains("longer"), "{text}");
        press(&mut app, "n<Down><Enter>");
        assert!(app.message.0.contains("WEP networks are not supported"));
    }

    #[test]
    fn draws_at_any_size() {
        let mock = Mock::new(Auth::None, false);
        let mut app = start(&mock);
        for keys in [
            "",
            "<Right>",
            "<Enter>",
            "<Esc>ds",
            "n<Down><Enter>",
            "<Esc><Left><Left>",
        ] {
            press(&mut app, keys);
            for (width, height) in [(1, 1), (2, 3), (10, 4), (39, 6), (80, 24), (300, 90)] {
                screen(&mut app, width, height);
            }
        }
        assert!(!screen(&mut app, 80, 24).contains("hunter22"));
    }
}
