use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use ratatui::{
    layout::{Constraint, Layout},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, List, ListItem, ListState, Paragraph, Tabs, Wrap},
    Frame,
};

use crate::reporting::{EntryStatus, ReportEntry, VerificationReport};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Filter {
    All,
    Ok,
    Errors,
    Missing,
    Unknown,
}

impl Filter {
    const ALL: [Self; 5] = [
        Self::All,
        Self::Ok,
        Self::Errors,
        Self::Missing,
        Self::Unknown,
    ];

    fn label(self) -> &'static str {
        match self {
            Self::All => "All",
            Self::Ok => "OK",
            Self::Errors => "Errors",
            Self::Missing => "Missing",
            Self::Unknown => "Unknown",
        }
    }

    fn color(self) -> Color {
        match self {
            Self::All => Color::White,
            Self::Ok => Color::Green,
            Self::Errors => Color::Red,
            Self::Missing => Color::Magenta,
            Self::Unknown => Color::Yellow,
        }
    }

    fn matches(self, status: &EntryStatus) -> bool {
        match self {
            Self::All => true,
            Self::Ok => matches!(status, EntryStatus::Ok),
            Self::Errors => matches!(status, EntryStatus::VerificationError),
            Self::Missing => matches!(status, EntryStatus::Missing),
            Self::Unknown => matches!(status, EntryStatus::Unknown),
        }
    }

    fn count(self, counts: &Counts) -> usize {
        match self {
            Self::All => counts.total,
            Self::Ok => counts.ok,
            Self::Errors => counts.errors,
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

struct Counts {
    total: usize,
    ok: usize,
    errors: usize,
    missing: usize,
    unknown: usize,
}

impl Counts {
    fn compute(report: &VerificationReport) -> Self {
        let mut counts = Self {
            total: 0,
            ok: 0,
            errors: 0,
            missing: 0,
            unknown: 0,
        };
        for entry in report.entries() {
            counts.total += 1;
            match entry.status() {
                EntryStatus::Ok => counts.ok += 1,
                EntryStatus::VerificationError => counts.errors += 1,
                EntryStatus::Missing => counts.missing += 1,
                EntryStatus::Unknown => counts.unknown += 1,
            }
        }
        counts
    }
}

struct App<'a> {
    report: &'a VerificationReport,
    counts: Counts,
    filter_index: usize,
    visible: Vec<usize>,
    list_state: ListState,
}

impl<'a> App<'a> {
    fn new(report: &'a VerificationReport) -> Self {
        let counts = Counts::compute(report);
        let mut app = Self {
            report,
            counts,
            filter_index: 0,
            visible: Vec::new(),
            list_state: ListState::default(),
        };
        app.recompute_visible();
        app
    }

    fn filter(&self) -> Filter {
        Filter::ALL[self.filter_index]
    }

    fn recompute_visible(&mut self) {
        let filter = self.filter();
        self.visible = self
            .report
            .entries()
            .iter()
            .enumerate()
            .filter(|(_, entry)| filter.matches(entry.status()))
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

    fn move_selection(&mut self, delta: isize) {
        if self.visible.is_empty() {
            return;
        }
        let len = self.visible.len() as isize;
        let current = self.list_state.selected().unwrap_or(0) as isize;
        self.list_state
            .select(Some((current + delta).rem_euclid(len) as usize));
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

        if let Event::Key(key) = event::read()? {
            if key.kind != KeyEventKind::Press {
                continue;
            }
            match key.code {
                KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => break Ok(()),
                KeyCode::Char('q') | KeyCode::Esc => break Ok(()),
                KeyCode::Down | KeyCode::Char('j') => app.move_selection(1),
                KeyCode::Up | KeyCode::Char('k') => app.move_selection(-1),
                KeyCode::Tab => app.next_filter(),
                KeyCode::BackTab => app.prev_filter(),
                KeyCode::Char('a') => app.set_filter(Filter::All),
                KeyCode::Char('o') => app.set_filter(Filter::Ok),
                KeyCode::Char('e') => app.set_filter(Filter::Errors),
                KeyCode::Char('m') => app.set_filter(Filter::Missing),
                KeyCode::Char('u') => app.set_filter(Filter::Unknown),
                _ => {}
            }
        }
    }
}

fn draw(frame: &mut Frame, app: &mut App) {
    let [tabs_area, main_area, help_area] = Layout::vertical([
        Constraint::Length(3),
        Constraint::Min(0),
        Constraint::Length(1),
    ])
    .areas(frame.area());
    let [list_area, details_area] =
        Layout::horizontal([Constraint::Percentage(65), Constraint::Percentage(35)])
            .areas(main_area);

    let tab_titles: Vec<Line> = Filter::ALL
        .iter()
        .map(|&filter| {
            Line::from(Span::styled(
                format!("{} ({})", filter.label(), filter.count(&app.counts)),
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
                Span::raw(entry.path().display().to_string()),
            ]))
        })
        .collect();

    let list_title = format!("Entries ({}/{})", app.visible.len(), app.counts.total);

    let list = List::new(items)
        .block(Block::default().borders(Borders::ALL).title(list_title))
        .highlight_style(Style::default().add_modifier(Modifier::REVERSED))
        .highlight_symbol("> ");

    frame.render_stateful_widget(list, list_area, &mut app.list_state);

    let details_lines = if let Some(entry) = app.selected_entry() {
        let color = status_color(entry.status());
        vec![
            Line::from(vec![
                Span::raw("Path: "),
                Span::raw(entry.path().display().to_string()),
            ]),
            Line::from(vec![
                Span::raw("Status: "),
                Span::styled(entry.status().short_name(), Style::default().fg(color)),
            ]),
            Line::from(format!(
                "Processed: {}",
                human_bytes::human_bytes(entry.processed_size() as f64)
            )),
        ]
    } else {
        vec![Line::from("No entry selected")]
    };

    let details = Paragraph::new(details_lines)
        .block(Block::default().borders(Borders::ALL).title("Details"))
        .wrap(Wrap { trim: false });

    frame.render_widget(details, details_area);

    let help = Paragraph::new(
        "q/Esc/Ctrl+C: quit   ↑/k ↓/j: navigate   Tab/Shift+Tab: switch filter   a/o/e/m/u: jump to filter",
    )
    .style(Style::default().fg(Color::DarkGray));

    frame.render_widget(help, help_area);
}
