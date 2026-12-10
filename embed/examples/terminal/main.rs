//! Minimal terminal app: portfolio total, and its change and the holdings ranked
//! by their return over a timeframe picked with Tab. Loads at startup, every
//! 10 seconds and on `r`, in one query. Built with ratatui.
//!
//!   cargo run --example terminal
//!   cargo run --example terminal -- --file-session
//!
//! The session goes to the OS keychain, or with `--file-session` to a file in
//! the config folder, which spares unsigned dev builds a keychain prompt after
//! every rebuild.
//!
//! API calls block, so a worker thread owns the `Client` (`worker.rs`). The
//! main thread sends it requests and, while any are outstanding, checks for
//! replies between short waits for keys. Otherwise it waits for a key until
//! the next refresh is due.

mod model;
mod numbers;
mod portfolio;
mod worker;

use std::io;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, TryRecvError};
use std::time::{Duration, Instant};

use anyhow::Context;
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Cell, Clear, Padding, Paragraph, Row, Table, Tabs};
use ratatui::{DefaultTerminal, Frame};
use scalable_embed::{
    Client, DeviceCodePrompt, LoginEvent, NextStep, Options, SessionBackendPreference,
};

use model::{Portfolio, TIMEFRAMES};
use numbers::{eur, plain, signed_eur, signed_pct};
use worker::{Reply, Request};

/// How long to wait for a key before checking for replies again.
const TICK: Duration = Duration::from_millis(50);
/// How long after a refresh the next one starts on its own.
const REFRESH_EVERY: Duration = Duration::from_secs(10);
/// The same, after the backend rate-limited a refresh without saying for how
/// long.
const RATE_LIMITED_WAIT: Duration = Duration::from_secs(5 * 60);
const COLUMN_GAP: u16 = 3;
const LOGIN_WIDTH: u16 = 46;
const LOGIN_HEIGHT: u16 = 9;

fn main() -> anyhow::Result<()> {
    let file_session = std::env::args().any(|arg| arg == "--file-session");
    // With files and a keychain entry of its own, apart from the `sc` CLI's.
    let home = std::env::home_dir().context("no home directory")?;
    let config_dir = home.join(".config/scalable-embed-example");
    let mut options = Options::new(config_dir, "dev.example.scalable-embed")?;
    if file_session {
        options.config.auth.session_backend = SessionBackendPreference::File;
    }
    let client = Client::new(options)?;
    let (requests, replies) = worker::spawn(client);
    ratatui::run(|terminal| App::new(requests, replies).run(terminal))?;
    Ok(())
}

struct App {
    requests: Sender<Request>,
    replies: Receiver<Reply>,
    session: Session,
    status: String,
    /// Index into `TIMEFRAMES`: whose returns the screen shows and sorts by.
    timeframe: usize,
    /// Whether the worker hasn't answered a refresh yet.
    refreshing: bool,
    /// The same for a login or logout. Logins and logouts wait for it, but
    /// not for refreshes: the worker runs them in order.
    auth_pending: bool,
    /// First visible holdings row.
    scroll: usize,
    /// When the next refresh starts on its own, unless one is running or
    /// nobody is logged in. None after a failure that retrying won't fix.
    refresh_at: Option<Instant>,
    quit: bool,
}

enum Session {
    LoggedOut,
    /// The login dialog is open.
    LoggingIn(LoginView),
    /// Logged in, or assumed to be at startup, with data once it arrives.
    LoggedIn(Option<Portfolio>),
}

struct LoginView {
    cancel: Arc<AtomicBool>,
    prompt: Option<DeviceCodePrompt>,
    status: &'static str,
}

impl LoginView {
    fn update(&mut self, event: LoginEvent) {
        self.status = match event {
            LoginEvent::DeviceCode(prompt) => {
                self.prompt = Some(prompt);
                "Open the browser and confirm this code."
            }
            LoginEvent::WaitingForSecondFactor => "Approve the login on your linked device.",
        };
    }
}

impl App {
    fn new(requests: Sender<Request>, replies: Receiver<Reply>) -> Self {
        Self {
            requests,
            replies,
            session: Session::LoggedIn(None),
            status: String::new(),
            timeframe: 0,
            refreshing: false,
            auth_pending: false,
            scroll: 0,
            refresh_at: Some(Instant::now() + REFRESH_EVERY),
            quit: false,
        }
    }

    fn run(mut self, terminal: &mut DefaultTerminal) -> io::Result<()> {
        self.refresh();
        while !self.quit {
            terminal.draw(|frame| self.draw(frame))?;
            // Replies don't end the wait for a key, so it's short while any
            // are outstanding. Otherwise it ends when the next refresh is due,
            // or lasts until a key if none is.
            let now = Instant::now();
            let timeout = if self.busy() {
                Some(TICK)
            } else {
                self.next_refresh()
                    .map(|at| at.saturating_duration_since(now))
            };
            if timeout.map_or(Ok(true), event::poll)?
                && let Event::Key(key) = event::read()?
                && key.is_press()
            {
                self.on_key(key);
            }
            self.handle_replies()?;
            self.refresh_if_due(Instant::now());
        }
        Ok(())
    }

    /// Handles the replies that have arrived. Fails once the worker is gone,
    /// which only a panic in its thread ends: no reply to what's outstanding
    /// would come.
    fn handle_replies(&mut self) -> io::Result<()> {
        loop {
            match self.replies.try_recv() {
                Ok(reply) => self.handle(reply),
                Err(TryRecvError::Empty) => return Ok(()),
                Err(TryRecvError::Disconnected) => {
                    return Err(io::Error::other("the worker thread panicked"));
                }
            }
        }
    }

    fn busy(&self) -> bool {
        self.refreshing || self.auth_pending
    }

    fn next_refresh(&self) -> Option<Instant> {
        let on = !self.busy() && matches!(self.session, Session::LoggedIn(_));
        self.refresh_at.filter(|_| on)
    }

    fn refresh_if_due(&mut self, now: Instant) {
        if self.next_refresh().is_some_and(|at| at <= now) {
            self.refresh();
        }
    }

    fn login_label(&self) -> Option<&'static str> {
        match self.session {
            _ if self.auth_pending => None,
            Session::LoggedOut => Some("Log In"),
            Session::LoggedIn(_) => Some("Log Out"),
            Session::LoggingIn(_) => None,
        }
    }

    // -----------------------------------------------------------------------
    // Keys and worker replies.

    fn on_key(&mut self, key: KeyEvent) {
        // The terminal is in raw mode, so Ctrl+C arrives as a key.
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            self.quit = true;
            return;
        }
        if let Session::LoggingIn(login) = &self.session {
            match key.code {
                KeyCode::Enter => {
                    if let Some(prompt) = &login.prompt {
                        open_in_browser(prompt.url());
                    }
                }
                KeyCode::Esc => {
                    login.cancel.store(true, Ordering::Relaxed);
                    self.session = Session::LoggedOut;
                    self.status = "Not logged in".to_string();
                }
                KeyCode::Char('q') => self.quit = true,
                _ => {}
            }
            return;
        }
        match key.code {
            KeyCode::Char('q') => self.quit = true,
            KeyCode::Char('r') => self.refresh(),
            KeyCode::Char('l') if self.login_label().is_some() => {
                if matches!(self.session, Session::LoggedOut) {
                    self.start_login();
                } else {
                    self.send(Request::Logout);
                }
            }
            KeyCode::Tab => self.timeframe = (self.timeframe + 1) % TIMEFRAMES.len(),
            KeyCode::BackTab => {
                self.timeframe = (self.timeframe + TIMEFRAMES.len() - 1) % TIMEFRAMES.len();
            }
            KeyCode::Up => self.scroll = self.scroll.saturating_sub(1),
            // Drawing keeps it within the list.
            KeyCode::Down => self.scroll += 1,
            _ => {}
        }
    }

    fn refresh(&mut self) {
        // Logged out, it could only fail.
        if !self.busy() && matches!(self.session, Session::LoggedIn(_)) {
            self.status = "Refreshing...".to_string();
            self.send(Request::Refresh);
        }
    }

    fn handle(&mut self, reply: Reply) {
        match reply {
            Reply::Data(_) | Reply::Failed(..) => self.refreshing = false,
            Reply::LoginDone(_) | Reply::LoggedOut(_) => self.auth_pending = false,
            Reply::Login(_) => {}
        }
        match reply {
            Reply::Data(portfolio) => {
                self.session = Session::LoggedIn(Some(portfolio));
                self.status = format!(
                    "Updated {}",
                    jiff::ZonedDateTime::now().strftime("%H:%M:%S")
                );
                self.refresh_at = Some(Instant::now() + REFRESH_EVERY);
            }
            Reply::Failed(NextStep::Login, _) => self.start_login(),
            Reply::Failed(next, err) => {
                self.status = format!("Error: {err}");
                let wait = match next {
                    // Never sooner than usual, even if the backend asks to.
                    NextStep::Wait(asked) => {
                        Some(asked.map_or(RATE_LIMITED_WAIT, |asked| asked.max(REFRESH_EVERY)))
                    }
                    NextStep::Retry => Some(REFRESH_EVERY),
                    // Only `r` or a login starts the next one.
                    NextStep::Login | NextStep::Stop => None,
                };
                self.refresh_at = wait.map(|wait| Instant::now() + wait);
            }
            Reply::Login(event) => {
                if let Session::LoggingIn(login) = &mut self.session {
                    login.update(event);
                }
            }
            Reply::LoginDone(Ok(())) => {
                // Cancellation may arrive after the session has been saved.
                self.session = Session::LoggedIn(None);
                self.refresh();
            }
            Reply::LoginDone(Err(err)) => {
                // A cancelled login's dialog is gone already.
                if matches!(self.session, Session::LoggingIn(_)) {
                    self.session = Session::LoggedOut;
                    self.status = format!("Login failed: {err}");
                }
            }
            Reply::LoggedOut(Ok(())) => {
                self.session = Session::LoggedOut;
                self.status = "Logged out".to_string();
            }
            Reply::LoggedOut(Err(err)) => self.status = format!("Logout failed: {err}"),
        }
    }

    fn start_login(&mut self) {
        if self.auth_pending || matches!(self.session, Session::LoggingIn(_)) {
            return;
        }
        let cancel = Arc::new(AtomicBool::new(false));
        self.session = Session::LoggingIn(LoginView {
            cancel: cancel.clone(),
            prompt: None,
            status: "Requesting a login code...",
        });
        self.status = "Logging in...".to_string();
        self.send(Request::Login(cancel));
    }

    fn send(&mut self, request: Request) {
        let flag = match request {
            Request::Refresh => &mut self.refreshing,
            Request::Login(_) | Request::Logout => &mut self.auth_pending,
        };
        if self.requests.send(request).is_ok() {
            *flag = true;
        }
    }

    // -----------------------------------------------------------------------
    // Drawing: timeframes on top, then the total and its change, the holdings
    // ranked by return, and the keys with the status beside them.

    fn draw(&mut self, frame: &mut Frame) {
        let [timeframes, _, total, change, holdings, footer] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Fill(1),
            Constraint::Length(1),
        ])
        .horizontal_margin(1)
        .areas(frame.area());

        let labels = TIMEFRAMES.iter().map(|choice| choice.label);
        let tabs = Tabs::new(labels)
            .select(self.timeframe)
            .padding("", "")
            .divider(" │ ");
        frame.render_widget(tabs, timeframes);

        let portfolio = match &self.session {
            Session::LoggedIn(portfolio) => portfolio.as_ref(),
            _ => None,
        };
        let amount = portfolio.and_then(|p| p.valuation);
        frame.render_widget(Line::from(eur(amount)).bold(), total);
        let amount = portfolio.and_then(|p| p.changes[self.timeframe]);
        let line = Line::from(vec![
            Span::styled(signed_eur(amount), gain_style(amount)),
            Span::raw("  "),
            TIMEFRAMES[self.timeframe].label.dim(),
        ]);
        frame.render_widget(line, change);

        self.draw_holdings(frame, holdings);
        // The status goes in the corner. If the line is too short for both, it
        // covers the keys, as it may be an error.
        let status = Line::from(self.status.as_str());
        let [keys, corner] = Layout::horizontal([
            Constraint::Fill(1),
            Constraint::Length(status.width() as u16),
        ])
        .spacing(2)
        .areas(footer);
        frame.render_widget(self.key_hints(), keys);
        frame.render_widget(status, corner);

        if let Session::LoggingIn(login) = &self.session {
            draw_login(frame, login);
        }
    }

    /// Holdings, or why there are none.
    fn draw_holdings(&mut self, frame: &mut Frame, area: Rect) {
        let block = Block::bordered().padding(Padding::horizontal(1));
        let inner = block.inner(area);
        frame.render_widget(block, area);
        let placeholder = match &self.session {
            Session::LoggedIn(Some(portfolio)) if !portfolio.holdings.is_empty() => {
                let table = holdings_table(portfolio, self.timeframe, inner, &mut self.scroll);
                frame.render_widget(table, inner);
                return;
            }
            Session::LoggedIn(Some(_)) => "No holdings",
            Session::LoggedIn(None) if self.busy() => "Loading...",
            // The status says what went wrong.
            Session::LoggedIn(None) => "No data",
            Session::LoggedOut | Session::LoggingIn(_) => "Not logged in",
        };
        frame.render_widget(
            Line::from(placeholder).dim().centered(),
            inner.centered_vertically(Constraint::Length(1)),
        );
    }

    fn key_hints(&self) -> Line<'_> {
        // The login dialog shows its own keys.
        let dialog = matches!(self.session, Session::LoggingIn(_));
        let logged_in = matches!(self.session, Session::LoggedIn(_));
        let hints = [
            logged_in.then_some(("r", "Refresh")),
            self.login_label().map(|label| ("l", label)),
            (!dialog).then_some(("Tab", "Timeframe")),
            Some(("q", "Quit")),
        ];
        let mut spans = Vec::new();
        for (key, label) in hints.into_iter().flatten() {
            spans.push(key.bold());
            spans.push(format!(" {label}   ").into());
        }
        Line::from(spans)
    }
}

/// The holdings by their return over `TIMEFRAMES[timeframe]` that fit `area`,
/// from row `scroll` on, which it keeps within the list.
fn holdings_table(
    portfolio: &Portfolio,
    timeframe: usize,
    area: Rect,
    scroll: &mut usize,
) -> Table<'static> {
    const HEADERS: [&str; 3] = ["Position", "Return", "Price"];
    let holdings = portfolio.ranked(timeframe);
    let cells: Vec<[String; 3]> = holdings
        .iter()
        .map(|holding| {
            [
                eur(holding.value),
                signed_pct(holding.returns[timeframe].map(|r| r * 100.0)),
                plain(holding.price),
            ]
        })
        .collect();
    let mut widths = HEADERS.map(|header| header.len() as u16);
    for cells in &cells {
        for (width, cell) in widths.iter_mut().zip(cells) {
            *width = (*width).max(cell.chars().count() as u16);
        }
    }
    let numbers = widths.iter().sum::<u16>() + 3 * COLUMN_GAP;
    let name_width = area.width.saturating_sub(numbers) as usize;

    let visible = area.height.saturating_sub(1).max(1) as usize;
    *scroll = (*scroll).min(holdings.len().saturating_sub(visible));

    let right = |text: String| Cell::from(Line::from(text).right_aligned());
    let header = Row::new(
        std::iter::once(Cell::from("Security"))
            .chain(HEADERS.map(|header| right(header.to_string()))),
    )
    .bold();
    let body = holdings.iter().zip(cells).skip(*scroll).take(visible).map(
        |(holding, [value, ret, price])| {
            Row::new([
                Cell::from(leader(&holding.name, name_width)),
                right(value),
                right(ret).style(gain_style(holding.returns[timeframe])),
                right(price),
            ])
        },
    );
    let [value, ret, price] = widths.map(Constraint::Length);
    Table::new(body, [Constraint::Fill(1), value, ret, price])
        .header(header)
        .column_spacing(COLUMN_GAP)
}

/// The login dialog: the device code, the login's progress, and the keys to
/// open the browser or cancel.
fn draw_login(frame: &mut Frame, login: &LoginView) {
    let area = frame.area().centered(
        Constraint::Length(LOGIN_WIDTH),
        Constraint::Length(LOGIN_HEIGHT),
    );
    let block = Block::bordered()
        .title("Log In to Scalable")
        .padding(Padding::uniform(1));
    let code = login.prompt.as_ref().map_or("", |p| p.user_code.as_str());
    let open = if login.prompt.is_some() {
        Style::new()
    } else {
        Style::new().dim()
    };
    let text = vec![
        Line::from(code).bold(),
        Line::default(),
        Line::from(login.status),
        Line::default(),
        Line::from(vec![
            Span::styled("Enter", open.bold()),
            Span::styled(" Open Browser   ", open),
            "Esc".bold(),
            " Cancel".into(),
        ]),
    ];
    frame.render_widget(Clear, area);
    frame.render_widget(Paragraph::new(text).centered().block(block), area);
}

/// `name` followed by dots up to `width` columns, which lead the eye to the
/// row's numbers.
fn leader(name: &str, width: usize) -> Line<'static> {
    let name = fit(name, width);
    let dots = width.saturating_sub(name.chars().count() + 1);
    Line::from(vec![name.into(), " ".into(), "·".repeat(dots).dim()])
}

/// Shortens `text` with an ellipsis to fit `width` columns.
fn fit(text: &str, width: usize) -> String {
    if text.chars().count() <= width {
        return text.to_string();
    }
    let short: String = text.chars().take(width.saturating_sub(1)).collect();
    format!("{}…", short.trim_end())
}

fn gain_style(value: Option<f64>) -> Style {
    match value {
        Some(v) if v > 0.0 => Style::new().green(),
        Some(v) if v < 0.0 => Style::new().red(),
        _ => Style::new(),
    }
}

fn open_in_browser(url: &str) {
    let program = if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    // Its output would land on the screen.
    let _ = Command::new(program)
        .arg(url)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
}
