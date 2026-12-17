//! Drawing: a pure function of the [`App`], so tests draw on ratatui's `TestBackend`.

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{
    Block, BorderType, Borders, Cell, Clear, List, ListItem, ListState, Paragraph, Row, Table,
    TableState, Wrap,
};
use taskr_model::StatusCategory;

use super::app::{App, Mode, PromptKind};
use super::view::{Card, ComponentView};

/// The keys, for `?`.
pub const HELP: &[(&str, &str)] = &[
    ("←↓↑→ / hjkl", "move the selection"),
    (
        "H / L, shift+←/→",
        "move the card to the previous/next lane",
    ),
    ("g / G", "first / last card"),
    ("enter", "task details (description, deps, links, history)"),
    ("e", "edit the title"),
    ("s", "set the status (tab cycles the workflow)"),
    ("a", "assign to me"),
    ("c / r", "claim / release"),
    (
        "/",
        "filter every component (taskr list syntax); esc clears",
    ),
    ("o / O", "table: sort by the next column / reverse"),
    (
        "tab / shift+tab",
        "next / previous component (then the next board)",
    ),
    ("b", "choose a board"),
    ("?", "this help"),
    ("q", "quit"),
];

fn category_color(c: Option<StatusCategory>) -> Color {
    match c {
        Some(StatusCategory::Todo) => Color::Blue,
        Some(StatusCategory::Active) => Color::Yellow,
        Some(StatusCategory::Done) => Color::Green,
        Some(StatusCategory::Cancelled) => Color::DarkGray,
        None => Color::Magenta,
    }
}

/// Draws the whole UI.
pub fn render(app: &App, frame: &mut Frame) {
    let area = frame.area();
    let filter_lines = match (&app.mode, &app.filter_error) {
        (_, Some(report)) => u16::try_from(report.lines().count()).unwrap_or(0) + 1,
        (Mode::Filter { .. }, None) => 1,
        _ if !app.filter.is_empty() => 1,
        _ => 0,
    };
    let [header, body, filter, status] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(3),
        Constraint::Length(filter_lines),
        Constraint::Length(1),
    ])
    .areas(area);

    render_header(app, frame, header);
    let body = match &app.mode {
        Mode::Detail { .. } => {
            let [main, detail] =
                Layout::horizontal([Constraint::Percentage(55), Constraint::Percentage(45)])
                    .areas(body);
            render_detail(app, frame, detail);
            main
        }
        _ => body,
    };
    match app.view.components.get(app.component) {
        Some(ComponentView::Kanban { lanes, card_fields }) => {
            render_kanban(app, frame, body, lanes.len(), card_fields);
        }
        Some(ComponentView::Table { title, columns, .. }) => {
            render_table(app, frame, body, title, columns);
        }
        Some(ComponentView::Error(e)) => {
            let p = Paragraph::new(e.as_str())
                .wrap(Wrap { trim: false })
                .block(Block::bordered().title(" error "));
            frame.render_widget(p, body);
        }
        None => {
            let p = Paragraph::new("This board has no components.").block(Block::bordered());
            frame.render_widget(p, body);
        }
    }
    if filter_lines > 0 {
        render_filter(app, frame, filter);
    }
    render_status(app, frame, status);

    match &app.mode {
        Mode::Help => render_help(frame, area),
        Mode::Prompt { kind, input, .. } => render_prompt(app, frame, area, *kind, input),
        Mode::Picker { selected } => render_picker(app, frame, area, *selected),
        _ => {}
    }
}

fn render_header(app: &App, frame: &mut Frame, area: Rect) {
    let mut spans = vec![
        Span::styled(" taskr ", Style::new().add_modifier(Modifier::REVERSED)),
        Span::raw(" "),
        Span::styled(
            app.project.clone(),
            Style::new().add_modifier(Modifier::BOLD),
        ),
        Span::raw(" · "),
        Span::raw(app.view.name.clone()),
    ];
    if app.boards.len() > 1 {
        spans.push(Span::styled(
            format!(" [board {}/{}]", app.board + 1, app.boards.len()),
            Style::new().fg(Color::DarkGray),
        ));
    }
    let n = app.view.components.len();
    if n > 1 {
        let kind = app
            .view
            .components
            .get(app.component)
            .map_or("", ComponentView::kind);
        spans.push(Span::styled(
            format!(" [{kind} {}/{n}]", app.component + 1),
            Style::new().fg(Color::DarkGray),
        ));
    }
    spans.push(Span::styled(
        format!("  ({})", app.link),
        Style::new().fg(Color::DarkGray),
    ));
    frame.render_widget(Line::from(spans), area);
}

/// A card's second line: the board's card fields (default priority, assignee, tags) and the
/// claim marker.
fn card_meta(card: &Card, fields: &[String]) -> Vec<Span<'static>> {
    let default = ["priority", "assignee", "tags"].map(str::to_owned);
    let fields = if fields.is_empty() {
        &default[..]
    } else {
        fields
    };
    let mut spans = Vec::new();
    for f in fields {
        let (text, style) = match f.as_str() {
            "title" | "id" => continue,
            "priority" => match card.priority {
                Some(p) => (format!("p{p}"), Style::new().fg(Color::Red)),
                None => continue,
            },
            "assignee" => match &card.assignee {
                Some(a) => (format!("@{a}"), Style::new().fg(Color::Cyan)),
                None => continue,
            },
            "tags" => {
                if card.tags.is_empty() {
                    continue;
                }
                let tags: Vec<String> = card.tags.iter().map(|t| format!("#{t}")).collect();
                (tags.join(" "), Style::new().fg(Color::Magenta))
            }
            "status" => (
                card.status.clone(),
                Style::new().fg(category_color(card.category)),
            ),
            other => {
                let v = card.display(other);
                if v.is_empty() {
                    continue;
                }
                (v, Style::new().fg(Color::DarkGray))
            }
        };
        spans.push(Span::styled(text, style));
        spans.push(Span::raw(" "));
    }
    if let Some(by) = &card.claim {
        spans.push(Span::styled(
            format!("⚑ {by}"),
            Style::new().fg(Color::Yellow).add_modifier(Modifier::BOLD),
        ));
    }
    spans
}

fn render_kanban(app: &App, frame: &mut Frame, area: Rect, n: usize, card_fields: &[String]) {
    if n == 0 {
        frame.render_widget(
            Paragraph::new("This kanban has no lanes.").block(Block::bordered()),
            area,
        );
        return;
    }
    let ComponentView::Kanban { lanes, .. } = &app.view.components[app.component] else {
        return;
    };
    let n32 = u32::try_from(n).unwrap_or(1);
    let areas = Layout::horizontal((0..n).map(|_| Constraint::Ratio(1, n32))).split(area);
    let (sel_lane, sel_row) = app.cursor(app.component);
    for (i, lane) in lanes.iter().enumerate() {
        let cards = app.lane_cards(app.component, i);
        let active = i == sel_lane;
        let width = usize::from(areas[i].width.saturating_sub(2));
        let items: Vec<ListItem> = cards
            .iter()
            .map(|card| {
                let mut first = vec![
                    Span::styled(
                        card.id.clone(),
                        Style::new().fg(Color::Yellow).add_modifier(Modifier::BOLD),
                    ),
                    Span::raw(" "),
                ];
                if card.claim.is_some() {
                    first.push(Span::styled("⚑ ", Style::new().fg(Color::Yellow)));
                }
                let used: usize = first.iter().map(Span::width).sum();
                first.push(Span::raw(truncate(&card.title, width.saturating_sub(used))));
                let meta = card_meta(card, card_fields);
                let mut lines = vec![Line::from(first)];
                if !meta.is_empty() {
                    lines.push(Line::from(meta));
                }
                lines.push(Line::raw(""));
                ListItem::new(Text::from(lines))
            })
            .collect();
        let title = format!(" {} ({}) ", lane.title, cards.len());
        let mut block = Block::bordered().title(Line::from(Span::styled(
            title,
            Style::new().add_modifier(Modifier::BOLD),
        )));
        if active {
            block = block
                .border_type(BorderType::Thick)
                .border_style(Style::new().fg(Color::Cyan));
        }
        let list = List::new(items)
            .block(block)
            .highlight_style(Style::new().add_modifier(Modifier::REVERSED));
        let mut state = ListState::default();
        if active && !cards.is_empty() {
            state.select(Some(sel_row));
        }
        frame.render_stateful_widget(list, areas[i], &mut state);
    }
}

fn render_table(app: &App, frame: &mut Frame, area: Rect, title: &str, columns: &[String]) {
    let (rows, total) = app.table_rows(app.component);
    let sort = app.table_sort_keys(app.component);
    let header = Row::new(columns.iter().map(|c| {
        let mark = if sort.first().is_some_and(|s| s == c) {
            " ▲"
        } else if sort.first().is_some_and(|s| s.strip_prefix('-') == Some(c)) {
            " ▼"
        } else {
            ""
        };
        Cell::from(format!("{}{mark}", c.to_uppercase()))
    }))
    .style(Style::new().add_modifier(Modifier::BOLD));
    let body: Vec<Row> = rows
        .iter()
        .map(|card| {
            Row::new(columns.iter().map(|c| {
                let text = card.display(c);
                let style = match c.as_str() {
                    "id" => Style::new().fg(Color::Yellow),
                    "status" => Style::new().fg(category_color(card.category)),
                    _ => Style::new(),
                };
                let text = if c == "title" && card.claim.is_some() {
                    format!("⚑ {text}")
                } else {
                    text
                };
                Cell::from(text).style(style)
            }))
        })
        .collect();
    let widths: Vec<Constraint> = columns
        .iter()
        .map(|c| match c.as_str() {
            "title" => Constraint::Fill(3),
            "id" => Constraint::Length(10),
            "priority" => Constraint::Length(11),
            _ => Constraint::Fill(1),
        })
        .collect();
    let shown = if rows.len() < total {
        format!(" {title} ({} of {total}) ", rows.len())
    } else {
        format!(" {title} ({total}) ")
    };
    let table = Table::new(body, widths)
        .header(header)
        .block(
            Block::bordered()
                .title(shown)
                .border_type(BorderType::Thick)
                .border_style(Style::new().fg(Color::Cyan)),
        )
        .row_highlight_style(Style::new().add_modifier(Modifier::REVERSED));
    let mut state = TableState::default();
    if !rows.is_empty() {
        state.select(Some(app.cursor(app.component).1));
    }
    frame.render_stateful_widget(table, area, &mut state);
}

fn render_detail(app: &App, frame: &mut Frame, area: Rect) {
    let scroll = match app.mode {
        Mode::Detail { scroll, .. } => scroll,
        _ => 0,
    };
    let text: Vec<Line> = app.detail.iter().map(|l| Line::raw(l.clone())).collect();
    let p = Paragraph::new(text)
        .wrap(Wrap { trim: false })
        .scroll((scroll, 0))
        .block(Block::bordered().title(" task (esc closes, j/k scroll) "));
    frame.render_widget(Clear, area);
    frame.render_widget(p, area);
}

fn render_filter(app: &App, frame: &mut Frame, area: Rect) {
    let typing = matches!(app.mode, Mode::Filter { .. });
    let mut lines = vec![Line::from(vec![
        Span::styled("/", Style::new().fg(Color::Cyan)),
        Span::raw(app.filter.clone()),
        Span::styled(if typing { "▏" } else { "" }, Style::new().fg(Color::Cyan)),
    ])];
    if let Some(report) = &app.filter_error {
        lines.extend(
            report
                .lines()
                .map(|l| Line::styled(l.to_owned(), Style::new().fg(Color::Red))),
        );
    }
    frame.render_widget(Paragraph::new(lines), area);
}

fn render_status(app: &App, frame: &mut Frame, area: Rect) {
    let line = match &app.message {
        Some(m) => Line::styled(format!(" {m}"), Style::new().fg(Color::Yellow)),
        None => {
            let hint = match app.mode {
                Mode::Filter { .. } => " type a filter · enter keeps it · esc restores",
                _ => " ? help · q quit · / filter · enter details · H/L move · e s a c r",
            };
            Line::styled(hint, Style::new().fg(Color::DarkGray))
        }
    };
    frame.render_widget(line, area);
}

/// A centered box of at most `w` by `h`.
fn centered(area: Rect, w: u16, h: u16) -> Rect {
    let w = w.min(area.width);
    let h = h.min(area.height);
    Rect {
        x: area.x + (area.width - w) / 2,
        y: area.y + (area.height - h) / 2,
        width: w,
        height: h,
    }
}

fn render_help(frame: &mut Frame, area: Rect) {
    let lines: Vec<Line> = HELP
        .iter()
        .map(|(k, v)| {
            Line::from(vec![
                Span::styled(format!(" {k:<18}"), Style::new().fg(Color::Cyan)),
                Span::raw(*v),
            ])
        })
        .collect();
    let h = u16::try_from(lines.len()).unwrap_or(0) + 2;
    let rect = centered(area, 80, h);
    frame.render_widget(Clear, rect);
    frame.render_widget(
        Paragraph::new(lines).block(Block::bordered().title(" keys (any key closes) ")),
        rect,
    );
}

fn render_prompt(app: &App, frame: &mut Frame, area: Rect, kind: PromptKind, input: &str) {
    let (title, hint) = match kind {
        PromptKind::Title => (" title (enter saves, esc cancels) ", String::new()),
        PromptKind::Status => (
            " status (tab cycles, enter saves, esc cancels) ",
            app.statuses.join(" "),
        ),
    };
    let mut lines = vec![Line::from(vec![
        Span::raw(input.to_owned()),
        Span::styled("▏", Style::new().fg(Color::Cyan)),
    ])];
    if !hint.is_empty() {
        lines.push(Line::styled(hint, Style::new().fg(Color::DarkGray)));
    }
    let h = u16::try_from(lines.len()).unwrap_or(1) + 2;
    let rect = centered(area, 70, h);
    frame.render_widget(Clear, rect);
    frame.render_widget(
        Paragraph::new(lines).block(
            Block::default()
                .borders(Borders::ALL)
                .border_type(BorderType::Thick)
                .title(title),
        ),
        rect,
    );
}

fn render_picker(app: &App, frame: &mut Frame, area: Rect, selected: usize) {
    let items: Vec<ListItem> = app
        .boards
        .iter()
        .map(|b| ListItem::new(format!(" {}", b.name)))
        .collect();
    let h = u16::try_from(items.len()).unwrap_or(0) + 2;
    let rect = centered(area, 50, h);
    let list = List::new(items)
        .block(Block::bordered().title(" boards (enter opens) "))
        .highlight_style(Style::new().add_modifier(Modifier::REVERSED));
    let mut state = ListState::default();
    state.select(Some(selected));
    frame.render_widget(Clear, rect);
    frame.render_stateful_widget(list, rect, &mut state);
}

/// `s` cut to `width` columns, with `…` when cut.
fn truncate(s: &str, width: usize) -> String {
    if s.chars().count() <= width {
        return s.to_owned();
    }
    if width == 0 {
        return String::new();
    }
    let mut out: String = s.chars().take(width - 1).collect();
    out.push('…');
    out
}
