use std::collections::{HashMap, HashSet};
use std::io::stdout;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use crossterm::event::{
    self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEventKind, KeyModifiers,
};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, List, ListItem, ListState, Paragraph, Wrap};
use ratatui::Terminal;
use reqwest::Client;
use tokio::sync::mpsc;

use crate::cache::{filename_from_url, Cache};
use crate::config::{Config, Viewer};
use crate::fetch::{
    download_recording, expected_fetch_units, expected_load_more_units, spawn_initial_fetch,
    spawn_load_more_archive, FetchEvent,
};
use crate::play::run_viewer;
use crate::recording::Recording;

enum Mode {
    List,
    /// Pick a named viewer, then play the selected recording.
    ViewerPick,
    /// Add / remove NetHack account names, then search.
    EditPlayers,
    Message(String),
}

struct PlayersEdit {
    draft: Vec<String>,
    list_state: ListState,
    input: String,
}

pub struct App {
    players: Vec<String>,
    cfg: Arc<Config>,
    client: Client,
    cache: Cache,
    recordings: Vec<Recording>,
    list_state: ListState,
    status: String,
    errors: Vec<String>,
    term_cols: u16,
    term_rows: u16,
    mode: Mode,
    viewers: Vec<Viewer>,
    /// Index into `viewers` used for Enter play / footer label.
    viewer_idx: usize,
    pick_state: ListState,
    players_edit: Option<PlayersEdit>,
    fetching: bool,
    /// Bumped on refresh / player-list apply so in-flight fetch events are ignored.
    fetch_epoch: u64,
    /// Outstanding top-level tasks (for idle detection).
    fetch_tasks_open: usize,
    /// Atomic work units: NAO queries + HDF game×region pages.
    fetch_units_total: usize,
    fetch_units_done: usize,
    fetch_activity: String,
    spinner_idx: usize,
    /// (source, player) -> next archive page to request
    archive_next: HashMap<(String, String), u32>,
    visible_limit: usize,
    /// First `g` of a pending `gg` (go-to-top) chord.
    pending_g: bool,
    rx: mpsc::UnboundedReceiver<(u64, FetchEvent)>,
    tx: mpsc::UnboundedSender<(u64, FetchEvent)>,
    use_fixtures: bool,
}

const SPINNER: &[&str] = &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
const HELP_LINE: &str = "j/k  PgUp/PgDn  Enter play  r refresh  p players  l more  v viewers  q quit";

impl App {
    pub fn new(
        players: Vec<String>,
        cfg: Config,
        client: Client,
        use_fixtures: bool,
    ) -> Result<Self> {
        let cache = Cache::new(cfg.cache_dir.clone())?;
        let (tx, rx) = mpsc::unbounded_channel();
        let viewers = cfg.viewers.clone();
        let viewer_idx = cfg.viewer_index(&cfg.default_viewer).unwrap_or(0);
        let page_size = cfg.page_size;
        let cfg = Arc::new(cfg);
        let mut pick_state = ListState::default();
        pick_state.select(Some(viewer_idx));
        let mut app = Self {
            players,
            cfg,
            client,
            cache,
            recordings: Vec::new(),
            list_state: ListState::default(),
            status: "Ready".into(),
            errors: Vec::new(),
            term_cols: 80,
            term_rows: 24,
            mode: Mode::List,
            viewers,
            viewer_idx,
            pick_state,
            players_edit: None,
            fetching: false,
            fetch_epoch: 0,
            fetch_tasks_open: 0,
            fetch_units_total: 0,
            fetch_units_done: 0,
            fetch_activity: String::new(),
            spinner_idx: 0,
            archive_next: HashMap::new(),
            visible_limit: page_size,
            pending_g: false,
            rx,
            tx,
            use_fixtures,
        };
        app.refresh_term_size();
        Ok(app)
    }

    fn players_label(&self) -> String {
        if self.players.is_empty() {
            "(no players)".into()
        } else {
            self.players.join(" ")
        }
    }

    /// Show a player column when more than one account has recordings listed.
    fn show_player_column(&self) -> bool {
        let mut seen = HashSet::new();
        for r in &self.recordings {
            seen.insert(r.player.as_str());
            if seen.len() > 1 {
                return true;
            }
        }
        false
    }

    fn refresh_term_size(&mut self) {
        if let Ok((c, r)) = crossterm::terminal::size() {
            self.term_cols = c;
            self.term_rows = r;
        }
    }

    fn viewer_name(&self) -> &str {
        self.viewers
            .get(self.viewer_idx)
            .map(|v| v.name.as_str())
            .unwrap_or("viewer")
    }

    fn clear_results(&mut self) {
        self.recordings.clear();
        self.list_state.select(None);
        self.errors.clear();
        self.archive_next.clear();
        self.visible_limit = self.cfg.page_size;
        self.fetching = false;
        self.fetch_tasks_open = 0;
        self.fetch_units_total = 0;
        self.fetch_units_done = 0;
        self.fetch_activity.clear();
    }

    /// Invalidate in-flight fetches, clear the list, and search again.
    fn refresh_search(&mut self) {
        self.fetch_epoch = self.fetch_epoch.wrapping_add(1);
        self.clear_results();
        self.start_fetch();
    }

    fn start_fetch(&mut self) {
        if self.players.is_empty() {
            self.fetching = false;
            self.status = "No players — press p to edit".into();
            return;
        }
        if self.use_fixtures {
            self.recordings = self
                .players
                .iter()
                .flat_map(|p| fixture_recordings(p))
                .collect();
            self.recordings
                .sort_by(|a, b| b.started_at.cmp(&a.started_at));
            if !self.recordings.is_empty() {
                self.list_state.select(Some(0));
            }
            self.status = format!("Fixtures  {} recordings", self.recordings.len());
            self.fetching = false;
            return;
        }
        self.fetching = true;
        self.fetch_tasks_open = 0;
        self.fetch_units_total = expected_fetch_units(&self.cfg, self.players.len());
        self.fetch_units_done = 0;
        self.fetch_activity = "starting search…".into();
        self.status = "Searching…".into();
        spawn_initial_fetch(
            self.client.clone(),
            Arc::clone(&self.cfg),
            self.players.clone(),
            self.fetch_epoch,
            self.tx.clone(),
        );
    }

    fn open_players_edit(&mut self) {
        let mut list_state = ListState::default();
        if !self.players.is_empty() {
            list_state.select(Some(0));
        }
        self.players_edit = Some(PlayersEdit {
            draft: self.players.clone(),
            list_state,
            input: String::new(),
        });
        self.mode = Mode::EditPlayers;
    }

    fn cancel_players_edit(&mut self) {
        self.players_edit = None;
        self.mode = Mode::List;
    }

    fn apply_players_edit(&mut self) {
        let Some(mut edit) = self.players_edit.take() else {
            self.mode = Mode::List;
            return;
        };
        let typed = edit.input.trim().to_string();
        if !typed.is_empty() {
            Self::push_player_unique(&mut edit.draft, typed);
        }
        self.players = edit.draft;
        self.mode = Mode::List;
        self.refresh_search();
    }

    fn push_player_unique(draft: &mut Vec<String>, name: String) {
        if draft.iter().any(|p| p == &name) {
            return;
        }
        draft.push(name);
    }

    fn handle_players_edit_key(&mut self, key: crossterm::event::KeyEvent) {
        match key.code {
            KeyCode::Esc => {
                self.cancel_players_edit();
                return;
            }
            KeyCode::Char('s') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.apply_players_edit();
                return;
            }
            KeyCode::Enter => {
                let empty = self
                    .players_edit
                    .as_ref()
                    .map(|e| e.input.trim().is_empty())
                    .unwrap_or(true);
                if empty {
                    self.apply_players_edit();
                    return;
                }
            }
            _ => {}
        }

        let Some(edit) = self.players_edit.as_mut() else {
            return;
        };
        match key.code {
            KeyCode::Enter => {
                let typed = edit.input.trim().to_string();
                edit.input.clear();
                Self::push_player_unique(&mut edit.draft, typed);
                let len = edit.draft.len();
                edit.list_state.select(Some(len.saturating_sub(1)));
            }
            KeyCode::Backspace => {
                edit.input.pop();
            }
            KeyCode::Delete => {
                if let Some(i) = edit.list_state.selected() {
                    if i < edit.draft.len() {
                        edit.draft.remove(i);
                        if edit.draft.is_empty() {
                            edit.list_state.select(None);
                        } else {
                            edit.list_state
                                .select(Some(i.min(edit.draft.len() - 1)));
                        }
                    }
                }
            }
            KeyCode::Char('d') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                if let Some(i) = edit.list_state.selected() {
                    if i < edit.draft.len() {
                        edit.draft.remove(i);
                        if edit.draft.is_empty() {
                            edit.list_state.select(None);
                        } else {
                            edit.list_state
                                .select(Some(i.min(edit.draft.len() - 1)));
                        }
                    }
                }
            }
            KeyCode::Up => {
                let len = edit.draft.len();
                if len == 0 {
                    return;
                }
                let cur = edit.list_state.selected().unwrap_or(0);
                edit.list_state.select(Some(cur.saturating_sub(1)));
            }
            KeyCode::Down => {
                let len = edit.draft.len();
                if len == 0 {
                    return;
                }
                let cur = edit.list_state.selected().unwrap_or(0);
                edit.list_state.select(Some((cur + 1).min(len - 1)));
            }
            KeyCode::Char(c)
                if !key.modifiers.contains(KeyModifiers::CONTROL)
                    && !key.modifiers.contains(KeyModifiers::ALT)
                    && !c.is_control() =>
            {
                edit.input.push(c);
            }
            _ => {}
        }
    }

    fn tick_spinner(&mut self) {
        if self.fetching {
            self.spinner_idx = (self.spinner_idx + 1) % SPINNER.len();
        }
    }

    fn fetch_banner(&self) -> String {
        if !self.fetching {
            return String::new();
        }
        let spin = SPINNER[self.spinner_idx % SPINNER.len()];
        let units = if self.fetch_units_total > 0 {
            format!(
                " {}/{}",
                self.fetch_units_done.min(self.fetch_units_total),
                self.fetch_units_total
            )
        } else {
            String::new()
        };
        format!("  {spin}{units} · {} recs", self.recordings.len())
    }

    fn merge_recordings(&mut self, incoming: Vec<Recording>) {
        if incoming.is_empty() {
            return;
        }
        // O(n) dedup via key index — O(n²) find() freezes the UI for large NAO
        // archives (e.g. TheLocehiliosan ~2k rows vs TeaTime ~300).
        let mut key_to_idx: HashMap<String, usize> = HashMap::new();
        for (i, r) in self.recordings.iter().enumerate() {
            for k in r.dedup_keys() {
                key_to_idx.insert(k, i);
            }
        }

        for r in incoming {
            let keys = r.dedup_keys();
            let existing = keys.iter().find_map(|k| key_to_idx.get(k).copied());
            if let Some(i) = existing {
                if r.prefer_over(&self.recordings[i]) {
                    self.recordings[i] = r;
                    for k in self.recordings[i].dedup_keys() {
                        key_to_idx.insert(k, i);
                    }
                }
            } else {
                let i = self.recordings.len();
                for k in keys {
                    key_to_idx.insert(k, i);
                }
                self.recordings.push(r);
            }
        }

        self.recordings
            .sort_by(|a, b| b.started_at.cmp(&a.started_at));
        if self.list_state.selected().is_none() && !self.recordings.is_empty() {
            self.list_state.select(Some(0));
        }
    }

    fn visible(&self) -> &[Recording] {
        let end = self.visible_limit.min(self.recordings.len());
        &self.recordings[..end]
    }

    fn load_more(&mut self) {
        if self.visible_limit < self.recordings.len() {
            self.visible_limit = (self.visible_limit + self.cfg.page_size).min(self.recordings.len());
            self.status = format!(
                "Showing {}/{}",
                self.visible_limit,
                self.recordings.len()
            );
            return;
        }
        let pending: Vec<(String, String, u32)> = self
            .archive_next
            .iter()
            .map(|((source, player), page)| (source.clone(), player.clone(), *page))
            .collect();
        if pending.is_empty() {
            self.status = "No more archive pages".into();
            return;
        }
        let mut units = 0usize;
        for (source, player, page) in pending {
            units += expected_load_more_units(&self.cfg, &source);
            spawn_load_more_archive(
                self.client.clone(),
                Arc::clone(&self.cfg),
                player,
                source,
                page,
                self.fetch_epoch,
                self.tx.clone(),
            );
        }
        self.fetching = true;
        self.fetch_tasks_open = 0;
        self.fetch_units_total = units;
        self.fetch_units_done = 0;
        self.fetch_activity = "loading more…".into();
        self.status = "Loading more…".into();
    }

    fn drain_events(&mut self) {
        while let Ok((epoch, ev)) = self.rx.try_recv() {
            if epoch != self.fetch_epoch {
                continue;
            }
            match ev {
                FetchEvent::TaskStart => {
                    self.fetch_tasks_open += 1;
                    self.fetching = true;
                }
                FetchEvent::Activity(msg) => {
                    self.fetch_activity = msg.clone();
                    self.status = msg;
                }
                FetchEvent::UnitDone => {
                    self.fetch_units_done += 1;
                    self.maybe_finish_fetch();
                }
                FetchEvent::TaskDone => {
                    self.fetch_tasks_open = self.fetch_tasks_open.saturating_sub(1);
                    self.maybe_finish_fetch();
                }
                FetchEvent::SourceError { source, message } => {
                    self.errors.push(format!("{source}: {message}"));
                    if self.errors.len() > 20 {
                        self.errors.remove(0);
                    }
                }
                FetchEvent::Recordings(recs) => {
                    self.merge_recordings(recs);
                    self.status = format!(
                        "{} · {} recordings",
                        self.fetch_activity, self.recordings.len()
                    );
                }
                FetchEvent::ArchivePage {
                    source,
                    player,
                    page,
                } => {
                    self.merge_recordings(page.recordings);
                    let key = (source, player);
                    if let Some(next) = page.next_page {
                        self.archive_next.insert(key, next);
                    } else {
                        self.archive_next.remove(&key);
                    }
                    if self.visible_limit < self.recordings.len()
                        && self.visible_limit >= self.cfg.page_size
                    {
                        self.visible_limit =
                            (self.visible_limit + self.cfg.page_size).min(self.recordings.len());
                    }
                    self.status = format!(
                        "{} · {} recordings",
                        self.fetch_activity, self.recordings.len()
                    );
                }
                FetchEvent::Done => {
                    self.fetch_tasks_open = 0;
                    if self.fetch_units_total > 0 {
                        self.fetch_units_done = self.fetch_units_done.max(self.fetch_units_total);
                    }
                    self.finish_fetch();
                }
            }
        }
    }

    fn maybe_finish_fetch(&mut self) {
        let units_done = self.fetch_units_total == 0
            || self.fetch_units_done >= self.fetch_units_total;
        if self.fetch_tasks_open == 0 && units_done {
            self.finish_fetch();
        }
    }

    fn finish_fetch(&mut self) {
        self.fetching = false;
        self.status = format!("{} recordings", self.recordings.len());
        self.fetch_activity.clear();
    }

    fn selected(&self) -> Option<&Recording> {
        self.list_state
            .selected()
            .and_then(|i| self.visible().get(i))
    }

    /// Rows visible in the list pane (approx), for PageUp/Down.
    fn list_page_rows(&self) -> usize {
        let errors_h = if self.errors.is_empty() { 0 } else { 4 };
        // header 1 + footer 2 + optional errors + list borders
        let chrome = 1 + 2 + errors_h + 2;
        let usable = self.term_rows.saturating_sub(chrome as u16) as usize;
        usable.max(1)
    }

    fn status_text(&self) -> &str {
        if self.fetching && !self.fetch_activity.is_empty() {
            &self.fetch_activity
        } else {
            &self.status
        }
    }

    fn half_page_rows(&self) -> usize {
        (self.list_page_rows() / 2).max(1)
    }

    fn move_selection_by(&mut self, delta: isize) {
        let len = self.visible().len();
        if len == 0 {
            return;
        }
        let cur = self.list_state.selected().unwrap_or(0) as isize;
        let next = (cur + delta).clamp(0, (len - 1) as isize) as usize;
        self.list_state.select(Some(next));
    }

    fn move_selection_to(&mut self, index: usize) {
        let len = self.visible().len();
        if len == 0 {
            return;
        }
        self.list_state.select(Some(index.min(len - 1)));
    }

    fn move_pick_by(&mut self, delta: isize) {
        let len = self.viewers.len();
        if len == 0 {
            return;
        }
        let cur = self.pick_state.selected().unwrap_or(0) as isize;
        let next = (cur + delta).clamp(0, (len - 1) as isize) as usize;
        self.pick_state.select(Some(next));
    }

    fn open_viewer_pick(&mut self) {
        if self.viewers.is_empty() {
            self.mode = Mode::Message("No viewers configured".into());
            return;
        }
        if self.selected().is_none() {
            self.mode = Mode::Message("No recording selected".into());
            return;
        }
        self.pick_state.select(Some(self.viewer_idx));
        self.mode = Mode::ViewerPick;
    }

    fn play_selected(
        &mut self,
        terminal: &mut Terminal<CrosstermBackend<std::io::Stdout>>,
        viewer_idx: Option<usize>,
    ) -> Result<()> {
        let Some(rec) = self.selected().cloned() else {
            self.mode = Mode::Message("No recording selected".into());
            return Ok(());
        };
        let idx = viewer_idx.unwrap_or(self.viewer_idx);
        let Some(viewer) = self.viewers.get(idx).cloned() else {
            self.mode = Mode::Message("No viewer configured".into());
            return Ok(());
        };
        self.viewer_idx = idx;

        disable_raw_mode()?;
        execute!(
            terminal.backend_mut(),
            LeaveAlternateScreen,
            DisableMouseCapture
        )?;
        terminal.show_cursor()?;

        let play_result = (|| -> Result<()> {
            if rec.download_url.contains("example.invalid") {
                anyhow::bail!(
                    "fixture recording has no real download; use live search"
                );
            }
            if !self.cache.has(&rec) {
                println!("Downloading {} …", rec.download_url);
                let client = self.client.clone();
                let url = rec.download_url.clone();
                let bytes = tokio::task::block_in_place(|| {
                    tokio::runtime::Handle::current()
                        .block_on(download_recording(&client, &url))
                })?;
                let name = filename_from_url(&rec.download_url);
                self.cache.store_download(&rec, &bytes, &name)?;
            }
            let raw = self.cache.materialize_raw(&rec)?;
            println!("Playing {} with {} …", raw.display(), viewer.name);
            run_viewer(&viewer.cmd, &raw)?;
            Ok(())
        })();

        enable_raw_mode()?;
        execute!(
            terminal.backend_mut(),
            EnterAlternateScreen,
            EnableMouseCapture
        )?;
        terminal.hide_cursor()?;
        terminal.clear()?;

        match play_result {
            Ok(()) => self.status = format!("Returned from {}", viewer.name),
            Err(e) => {
                self.mode = Mode::Message(format!("Play failed: {e:#}"));
            }
        }
        Ok(())
    }
}

pub fn run_tui(
    players: Vec<String>,
    cfg: Config,
    client: Client,
    use_fixtures: bool,
) -> Result<()> {
    let mut app = App::new(players, cfg, client, use_fixtures)?;
    if app.players.is_empty() {
        app.status = "No players — press p to edit".into();
        app.open_players_edit();
    } else {
        app.start_fetch();
    }

    enable_raw_mode()?;
    let mut stdout = stdout();
    execute!(stdout, EnterAlternateScreen, EnableMouseCapture)?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;

    let result = run_loop(&mut terminal, &mut app);

    disable_raw_mode()?;
    execute!(
        terminal.backend_mut(),
        LeaveAlternateScreen,
        DisableMouseCapture
    )?;
    terminal.show_cursor()?;
    result
}

fn run_loop(
    terminal: &mut Terminal<CrosstermBackend<std::io::Stdout>>,
    app: &mut App,
) -> Result<()> {
    let frame = Duration::from_millis(50);
    loop {
        let frame_start = Instant::now();

        while event::poll(Duration::ZERO)? {
            match event::read()? {
                Event::Resize(_, _) => app.refresh_term_size(),
                Event::Key(key) if key.kind == KeyEventKind::Press => {
                    match &app.mode {
                        Mode::Message(_) => {
                            app.mode = Mode::List;
                        }
                        Mode::EditPlayers => app.handle_players_edit_key(key),
                        Mode::ViewerPick => match key.code {
                            KeyCode::Esc => app.mode = Mode::List,
                            KeyCode::Up | KeyCode::Char('k') => app.move_pick_by(-1),
                            KeyCode::Down | KeyCode::Char('j') => app.move_pick_by(1),
                            KeyCode::Enter => {
                                let idx = app.pick_state.selected().unwrap_or(app.viewer_idx);
                                app.mode = Mode::List;
                                app.play_selected(terminal, Some(idx))?;
                            }
                            _ => {}
                        },
                        Mode::List => {
                            let mut clear_pending_g = true;
                            match key.code {
                                KeyCode::Char('q') => return Ok(()),
                                KeyCode::Char('c')
                                    if key.modifiers.contains(KeyModifiers::CONTROL) =>
                                {
                                    return Ok(());
                                }
                                KeyCode::Down | KeyCode::Char('j') => {
                                    app.move_selection_by(1);
                                }
                                KeyCode::Up | KeyCode::Char('k') => {
                                    app.move_selection_by(-1);
                                }
                                KeyCode::PageDown => {
                                    app.move_selection_by(app.list_page_rows() as isize);
                                }
                                KeyCode::PageUp => {
                                    app.move_selection_by(-(app.list_page_rows() as isize));
                                }
                                KeyCode::Char('d')
                                    if key.modifiers.contains(KeyModifiers::CONTROL) =>
                                {
                                    app.move_selection_by(app.half_page_rows() as isize);
                                }
                                KeyCode::Char('u')
                                    if key.modifiers.contains(KeyModifiers::CONTROL) =>
                                {
                                    app.move_selection_by(-(app.half_page_rows() as isize));
                                }
                                KeyCode::Char('G') => {
                                    let len = app.visible().len();
                                    if len > 0 {
                                        app.move_selection_to(len - 1);
                                    }
                                }
                                KeyCode::Char('g') => {
                                    if app.pending_g {
                                        app.move_selection_to(0);
                                        clear_pending_g = true;
                                    } else {
                                        app.pending_g = true;
                                        clear_pending_g = false;
                                    }
                                }
                                KeyCode::Char('r') => app.refresh_search(),
                                KeyCode::Char('p') => app.open_players_edit(),
                                KeyCode::Char('l') | KeyCode::Char('L') => app.load_more(),
                                KeyCode::Char('v') => app.open_viewer_pick(),
                                KeyCode::Enter => {
                                    app.play_selected(terminal, None)?;
                                }
                                _ => {}
                            }
                            if clear_pending_g {
                                app.pending_g = false;
                            }
                        }
                    }
                }
                _ => {}
            }
        }

        app.drain_events();
        app.tick_spinner();
        app.refresh_term_size();
        terminal.draw(|f| draw(f, &mut *app))?;

        let remaining = frame.saturating_sub(frame_start.elapsed());
        if remaining > Duration::ZERO {
            let _ = event::poll(remaining);
        }
    }
}

fn draw(f: &mut ratatui::Frame, app: &mut App) {
    let show_errors = !app.errors.is_empty();

    let mut constraints = vec![Constraint::Length(1)]; // header
    constraints.push(Constraint::Min(5)); // list
    if show_errors {
        constraints.push(Constraint::Length(4));
    }
    constraints.push(Constraint::Length(2)); // footer

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints(constraints)
        .split(f.area());

    let header = Paragraph::new(Line::from(vec![
        Span::styled("ttyreview", Style::default().add_modifier(Modifier::BOLD)),
        Span::raw(format!("  {}  ", app.players_label())),
        Span::styled(
            format!("Size {}x{}", app.term_cols, app.term_rows),
            Style::default().fg(Color::Cyan),
        ),
        if app.fetching {
            Span::styled(app.fetch_banner(), Style::default().fg(Color::Yellow))
        } else {
            Span::raw("")
        },
    ]));
    f.render_widget(header, chunks[0]);

    let show_player = app.show_player_column();
    let items: Vec<ListItem> = app
        .visible()
        .iter()
        .map(|r| {
            let size = r
                .size_bytes
                .map(|b| format!("{b}"))
                .unwrap_or_else(|| "-".into());
            let line = if show_player {
                format!(
                    "{}  {:16}  {:12}  {:20}  {:>8}  {:?}",
                    r.started_at.format("%Y-%m-%d %H:%M:%S"),
                    r.player,
                    r.display_server(),
                    r.game,
                    size,
                    r.source
                )
            } else {
                format!(
                    "{}  {:12}  {:20}  {:>8}  {:?}",
                    r.started_at.format("%Y-%m-%d %H:%M:%S"),
                    r.display_server(),
                    r.game,
                    size,
                    r.source
                )
            };
            ListItem::new(line)
        })
        .collect();

    let list = List::new(items)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title("Recordings"),
        )
        .highlight_style(
            Style::default()
                .bg(Color::DarkGray)
                .add_modifier(Modifier::BOLD),
        )
        .highlight_symbol("> ");
    f.render_stateful_widget(list, chunks[1], &mut app.list_state);

    let mut idx = 2usize;
    if show_errors {
        let err_text = app
            .errors
            .iter()
            .rev()
            .take(3)
            .cloned()
            .collect::<Vec<_>>()
            .join("\n");
        let errors = Paragraph::new(err_text).wrap(Wrap { trim: true }).block(
            Block::default()
                .borders(Borders::TOP)
                .title("Source Errors"),
        );
        f.render_widget(errors, chunks[idx]);
        idx += 1;
    }

    let footer = Paragraph::new(vec![
        Line::from(vec![
            Span::raw("Viewer  "),
            Span::styled(
                app.viewer_name().to_string(),
                Style::default().add_modifier(Modifier::BOLD),
            ),
            Span::raw(format!(
                "    {}/{}    Status  {}",
                app.visible().len(),
                app.recordings.len(),
                app.status_text()
            )),
        ]),
        Line::from(Span::styled(
            HELP_LINE,
            Style::default().fg(Color::DarkGray),
        )),
    ]);
    f.render_widget(footer, chunks[idx]);

    if let Mode::ViewerPick = app.mode {
        draw_viewer_pick(f, app);
    }
    if let Mode::EditPlayers = app.mode {
        draw_players_edit(f, app);
    }
    if let Mode::Message(msg) = &app.mode {
        draw_centered_msg(f, msg);
    }
}

fn draw_players_edit(f: &mut ratatui::Frame, app: &mut App) {
    let Some(edit) = app.players_edit.as_mut() else {
        return;
    };
    let list_h = (edit.draft.len() as u16).clamp(1, 8).saturating_add(6);
    let area = centered_rect(60, list_h.min(16), f.area());
    f.render_widget(Clear, area);

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Min(3),
            Constraint::Length(3),
            Constraint::Length(1),
        ])
        .split(area);

    let items: Vec<ListItem> = if edit.draft.is_empty() {
        vec![ListItem::new("(none)")]
    } else {
        edit.draft
            .iter()
            .map(|p| ListItem::new(p.as_str()))
            .collect()
    };
    let list = List::new(items)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title("Players"),
        )
        .highlight_style(
            Style::default()
                .bg(Color::DarkGray)
                .add_modifier(Modifier::BOLD),
        )
        .highlight_symbol("> ");
    f.render_stateful_widget(list, chunks[0], &mut edit.list_state);

    let input = Paragraph::new(format!("Add: {}_", edit.input)).block(
        Block::default()
            .borders(Borders::ALL)
            .title("Type name"),
    );
    f.render_widget(input, chunks[1]);

    let help = Paragraph::new(Line::from(Span::styled(
        "Enter add/apply  ↑↓ select  Del/Ctrl-D remove  Ctrl-S search  Esc cancel",
        Style::default().fg(Color::DarkGray),
    )));
    f.render_widget(help, chunks[2]);
}

fn draw_viewer_pick(f: &mut ratatui::Frame, app: &mut App) {
    let area = centered_rect(50, (app.viewers.len() as u16).saturating_add(4).min(12), f.area());
    f.render_widget(Clear, area);
    let items: Vec<ListItem> = app
        .viewers
        .iter()
        .enumerate()
        .map(|(i, v)| {
            let mark = if i == app.viewer_idx { " *" } else { "" };
            ListItem::new(format!("{}{mark}", v.name))
        })
        .collect();
    let list = List::new(items)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title("Viewers  Enter play  Esc cancel"),
        )
        .highlight_style(
            Style::default()
                .bg(Color::DarkGray)
                .add_modifier(Modifier::BOLD),
        )
        .highlight_symbol("> ");
    f.render_stateful_widget(list, area, &mut app.pick_state);
}

fn draw_centered_msg(f: &mut ratatui::Frame, msg: &str) {
    let area = centered_rect(60, 7, f.area());
    f.render_widget(Clear, area);
    let p = Paragraph::new(format!("{msg}\n\n(press any key)"))
        .wrap(Wrap { trim: true })
        .block(Block::default().borders(Borders::ALL).title("Message"));
    f.render_widget(p, area);
}

fn centered_rect(percent_x: u16, height: u16, r: Rect) -> Rect {
    let popup = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Percentage((100 - height.min(100)) / 2),
            Constraint::Length(height),
            Constraint::Percentage((100 - height.min(100)) / 2),
        ])
        .split(r);
    Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage((100 - percent_x) / 2),
            Constraint::Percentage(percent_x),
            Constraint::Percentage((100 - percent_x) / 2),
        ])
        .split(popup[1])[1]
}

fn fixture_recordings(player: &str) -> Vec<Recording> {
    use chrono::{TimeZone, Utc};
    use crate::recording::RecordingSource;
    vec![
        Recording {
            server: "nao".into(),
            region: None,
            game: "NetHack".into(),
            player: player.into(),
            started_at: Utc.with_ymd_and_hms(2026, 11, 28, 20, 15, 0).unwrap(),
            size_bytes: Some(1_200_000),
            download_url: "https://example.invalid/fixture1.ttyrec.gz".into(),
            cache_key: format!("fixture|1|{player}"),
            source: RecordingSource::Recent,
        },
        Recording {
            server: "hardfought".into(),
            region: Some("us".into()),
            game: "NetHack 36x/37x-hdf".into(),
            player: player.into(),
            started_at: Utc.with_ymd_and_hms(2026, 11, 27, 11, 0, 0).unwrap(),
            size_bytes: Some(800_000),
            download_url: "https://example.invalid/fixture2.ttyrec.gz".into(),
            cache_key: format!("fixture|2|{player}"),
            source: RecordingSource::Archive,
        },
        Recording {
            server: "hardfought".into(),
            region: Some("eu".into()),
            game: "TNNT".into(),
            player: player.into(),
            started_at: Utc.with_ymd_and_hms(2026, 11, 20, 8, 30, 12).unwrap(),
            size_bytes: Some(450_000),
            download_url: "https://example.invalid/fixture3.ttyrec.gz".into(),
            cache_key: format!("fixture|3|{player}"),
            source: RecordingSource::Archive,
        },
    ]
}
