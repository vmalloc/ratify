use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use ratatui::{
    layout::{Constraint, Layout},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, List, ListItem, ListState, Paragraph, Tabs, Wrap},
    Frame,
};

use crate::reporting::{Counts, EntryStatus, ReportEntry, VerificationReport};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Filter {
    Problems,
    All,
    Ok,
    Errors,
    Missing,
    Unknown,
}

impl Filter {
    const ALL: [Self; 6] = [
        Self::Problems,
        Self::All,
        Self::Ok,
        Self::Errors,
        Self::Missing,
        Self::Unknown,
    ];

    fn label(self) -> &'static str {
        match self {
            Self::Problems => "Problems",
            Self::All => "All",
            Self::Ok => "OK",
            Self::Errors => "Errors",
            Self::Missing => "Missing",
            Self::Unknown => "Unknown",
        }
    }

    fn hotkey(self) -> char {
        match self {
            Self::Problems => 'p',
            Self::All => 'a',
            Self::Ok => 'o',
            Self::Errors => 'e',
            Self::Missing => 'm',
            Self::Unknown => 'u',
        }
    }

    fn from_hotkey(key: char) -> Option<Self> {
        Self::ALL.into_iter().find(|filter| filter.hotkey() == key)
    }

    fn color(self) -> Color {
        match self {
            Self::Problems | Self::All => Color::White,
            Self::Ok => Color::Green,
            Self::Errors => Color::Red,
            Self::Missing => Color::Magenta,
            Self::Unknown => Color::Yellow,
        }
    }

    fn matches(self, status: &EntryStatus) -> bool {
        match self {
            Self::Problems => !matches!(status, EntryStatus::Ok),
            Self::All => true,
            Self::Ok => matches!(status, EntryStatus::Ok),
            Self::Errors => matches!(status, EntryStatus::VerificationError),
            Self::Missing => matches!(status, EntryStatus::Missing),
            Self::Unknown => matches!(status, EntryStatus::Unknown),
        }
    }

    fn count(self, counts: &Counts) -> usize {
        match self {
            Self::Problems => counts.total() - counts.ok,
            Self::All => counts.total(),
            Self::Ok => counts.ok,
            Self::Errors => counts.failed,
            Self::Missing => counts.missing,
            Self::Unknown => counts.unknown,
        }
    }
}

fn status_color(status: &EntryStatus) -> Color {
    match status {
        EntryStatus::Ok => Color::Green,
        EntryStatus::VerificationError => Color::Red,
        EntryStatus::Missing => Color::Magenta,
        EntryStatus::Unknown => Color::Yellow,
    }
}

const PAGE_SIZE: isize = 10;

struct App<'a> {
    report: &'a VerificationReport,
    counts: Counts,
    filter_index: usize,
    search: String,
    searching: bool,
    visible: Vec<usize>,
    list_state: ListState,
}

impl<'a> App<'a> {
    fn new(report: &'a VerificationReport) -> Self {
        let counts = report.counts();
        let filter_index = if counts.total() == counts.ok {
            Filter::ALL
                .iter()
                .position(|&f| f == Filter::All)
                .unwrap_or(0)
        } else {
            0
        };
        let mut app = Self {
            report,
            counts,
            filter_index,
            search: String::new(),
            searching: false,
            visible: Vec::new(),
            list_state: ListState::default(),
        };
        app.recompute_visible();
        app
    }

    fn filter(&self) -> Filter {
        Filter::ALL[self.filter_index]
    }

    fn display_path(&self, entry: &ReportEntry) -> String {
        self.report.display_path(entry.path())
    }

    fn recompute_visible(&mut self) {
        let filter = self.filter();
        let search = self.search.to_lowercase();
        self.visible = self
            .report
            .entries()
            .iter()
            .enumerate()
            .filter(|(_, entry)| filter.matches(entry.status()))
            .filter(|(_, entry)| {
                search.is_empty() || self.display_path(entry).to_lowercase().contains(&search)
            })
            .map(|(index, _)| index)
            .collect();

        self.list_state.select(if self.visible.is_empty() {
            None
        } else {
            let selected = self.list_state.selected().unwrap_or(0);
            Some(selected.min(self.visible.len() - 1))
        });
    }

    fn set_filter_index(&mut self, index: usize) {
        if self.filter_index != index {
            self.filter_index = index;
            self.recompute_visible();
        }
    }

    fn set_filter(&mut self, filter: Filter) {
        if let Some(index) = Filter::ALL.iter().position(|&f| f == filter) {
            self.set_filter_index(index);
        }
    }

    fn next_filter(&mut self) {
        self.set_filter_index((self.filter_index + 1) % Filter::ALL.len());
    }

    fn prev_filter(&mut self) {
        self.set_filter_index((self.filter_index + Filter::ALL.len() - 1) % Filter::ALL.len());
    }

    fn selected_entry(&self) -> Option<&'a ReportEntry> {
        let selected = self.list_state.selected()?;
        let entry_index = *self.visible.get(selected)?;
        self.report.entries().get(entry_index)
    }

    /// Moves by one entry with wrap-around.
    fn step_selection(&mut self, delta: isize) {
        if self.visible.is_empty() {
            return;
        }
        let len = self.visible.len() as isize;
        let current = self.list_state.selected().unwrap_or(0) as isize;
        self.list_state
            .select(Some((current + delta).rem_euclid(len) as usize));
    }

    /// Moves by a page, or to an end, without wrap-around.
    fn jump_selection(&mut self, delta: isize) {
        if self.visible.is_empty() {
            return;
        }
        let last = self.visible.len() as isize - 1;
        let current = self.list_state.selected().unwrap_or(0) as isize;
        self.list_state
            .select(Some((current + delta).clamp(0, last) as usize));
    }

    fn edit_search(&mut self, code: KeyCode) {
        match code {
            KeyCode::Enter => self.searching = false,
            KeyCode::Esc => {
                self.searching = false;
                self.search.clear();
            }
            KeyCode::Backspace => {
                self.search.pop();
            }
            KeyCode::Char(c) => self.search.push(c),
            _ => return,
        }
        self.recompute_visible();
    }
}

pub fn run(report: &VerificationReport) -> anyhow::Result<()> {
    let mut terminal = ratatui::try_init()?;
    let result = run_app(&mut terminal, App::new(report));
    ratatui::restore();
    result
}

fn run_app(terminal: &mut ratatui::DefaultTerminal, mut app: App) -> anyhow::Result<()> {
    loop {
        terminal.draw(|frame| draw(frame, &mut app))?;

        let Event::Key(key) = event::read()? else {
            continue;
        };
        if key.kind != KeyEventKind::Press {
            continue;
        }
        if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
            break Ok(());
        }
        if app.searching {
            app.edit_search(key.code);
            continue;
        }
        match key.code {
            KeyCode::Char('q') | KeyCode::Esc => break Ok(()),
            KeyCode::Down | KeyCode::Char('j') => app.step_selection(1),
            KeyCode::Up | KeyCode::Char('k') => app.step_selection(-1),
            KeyCode::PageDown => app.jump_selection(PAGE_SIZE),
            KeyCode::PageUp => app.jump_selection(-PAGE_SIZE),
            KeyCode::Home | KeyCode::Char('g') => app.jump_selection(isize::MIN / 2),
            KeyCode::End | KeyCode::Char('G') => app.jump_selection(isize::MAX / 2),
            KeyCode::Tab => app.next_filter(),
            KeyCode::BackTab => app.prev_filter(),
            KeyCode::Char('/') => app.searching = true,
            KeyCode::Char(c) => {
                if let Some(filter) = Filter::from_hotkey(c) {
                    app.set_filter(filter);
                }
            }
            _ => {}
        }
    }
}

fn details_lines<'a>(app: &App, entry: &ReportEntry) -> Vec<Line<'a>> {
    let color = status_color(entry.status());
    let mut lines = vec![
        Line::from(format!("Path: {}", app.display_path(entry))),
        Line::from(vec![
            Span::raw("Status: "),
            Span::styled(entry.status().long_name(), Style::default().fg(color)),
        ]),
    ];
    if entry.processed_size() > 0 {
        lines.push(Line::from(format!(
            "Size: {}",
            human_bytes::human_bytes(entry.processed_size() as f64)
        )));
    }
    if let Some(hashes) = entry.hashes() {
        lines.push(Line::from(format!(
            "Expected: {}",
            hex::encode(&hashes.expected)
        )));
        lines.push(Line::from(format!(
            "Actual:   {}",
            hex::encode(&hashes.actual)
        )));
    }
    lines
}

fn draw(frame: &mut Frame, app: &mut App) {
    let [tabs_area, main_area, help_area] = Layout::vertical([
        Constraint::Length(3),
        Constraint::Min(0),
        Constraint::Length(1),
    ])
    .areas(frame.area());
    let [list_area, details_area] =
        Layout::horizontal([Constraint::Percentage(60), Constraint::Percentage(40)])
            .areas(main_area);

    let tab_titles: Vec<Line> = Filter::ALL
        .iter()
        .map(|&filter| {
            Line::from(Span::styled(
                format!(
                    "{} ({}) [{}]",
                    filter.label(),
                    filter.count(&app.counts),
                    filter.hotkey()
                ),
                Style::default().fg(filter.color()),
            ))
        })
        .collect();

    let tabs = Tabs::new(tab_titles)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title("Filter (Tab to cycle)"),
        )
        .select(app.filter_index)
        .highlight_style(Style::default().add_modifier(Modifier::REVERSED | Modifier::BOLD))
        .divider(" ");

    frame.render_widget(tabs, tabs_area);

    let items: Vec<ListItem> = app
        .visible
        .iter()
        .map(|&index| {
            let entry = &app.report.entries()[index];
            let color = status_color(entry.status());
            ListItem::new(Line::from(vec![
                Span::styled(
                    format!("[{}] ", entry.status().short_name()),
                    Style::default().fg(color).add_modifier(Modifier::BOLD),
                ),
                Span::raw(app.display_path(entry)),
            ]))
        })
        .collect();

    let mut list_title = format!("Entries ({}/{})", app.visible.len(), app.counts.total());
    if app.searching || !app.search.is_empty() {
        list_title.push_str(&format!(" search: {}", app.search));
        if app.searching {
            list_title.push('_');
        }
    }

    let list = List::new(items)
        .block(Block::default().borders(Borders::ALL).title(list_title))
        .highlight_style(Style::default().add_modifier(Modifier::REVERSED))
        .highlight_symbol("> ");

    frame.render_stateful_widget(list, list_area, &mut app.list_state);

    let details = match app.selected_entry() {
        Some(entry) => details_lines(app, entry),
        None => vec![Line::from("No entry selected")],
    };
    let details = Paragraph::new(details)
        .block(Block::default().borders(Borders::ALL).title("Details"))
        .wrap(Wrap { trim: false });

    frame.render_widget(details, details_area);

    let help_text = if app.searching {
        "Type to search   Enter: keep search   Esc: clear search"
    } else {
        "q/Esc: quit   ↑↓/jk: move   PgUp/PgDn g/G: jump   Tab: next filter   /: search"
    };
    let help = Paragraph::new(help_text).style(Style::default().fg(Color::DarkGray));

    frame.render_widget(help, help_area);
}
