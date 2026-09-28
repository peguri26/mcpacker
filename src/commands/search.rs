use std::collections::HashSet;
use std::io::{IsTerminal, stdout};
use std::time::Duration;

use anyhow::{Context, Result};
use crossterm::event::{self, Event, KeyCode, KeyModifiers};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Alignment, Constraint, Direction, Layout};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, List, ListItem, Paragraph, Wrap};

use crate::core::config::Config;
use crate::core::instance::Instance;
use crate::core::lock::Lock;
use crate::mc::modrinth::{self, ModSearchHit};
use crate::net::download::Downloader;
use crate::util;

pub async fn run(
    initial_query: Option<String>,
    limit: usize,
    loader: Option<String>,
    mc: Option<String>,
    plain: bool,
    json: bool,
) -> Result<()> {
    let dir = std::env::current_dir().unwrap_or_default();
    let inst = Instance::load(&dir).ok();
    let lock = Lock::load(&dir).ok();

    let mut installed_slugs = HashSet::new();
    if let Some(l) = &lock {
        for m in &l.mods {
            installed_slugs.insert(m.slug.clone());
        }
    }

    let cfg = Config::load()?;
    let dl = Downloader::new(&cfg);

    // 自动检测实例配置（loader & mc）
    let (current_loader, current_mc) =
        resolve_filters(&dl, inst.as_ref(), lock.as_ref(), loader, mc).await;

    if let Some(inst) = &inst {
        crate::util::info(format!(
            "detected instance '{}' (mc={}, loader={})",
            inst.instance.name,
            current_mc.as_deref().unwrap_or("any"),
            current_loader.as_deref().unwrap_or("any")
        ));
    }

    let q = initial_query.unwrap_or_default();
    crate::util::info(format!(
        "searching Modrinth (mc={}, loader={})...",
        current_mc.as_deref().unwrap_or("any"),
        current_loader.as_deref().unwrap_or("any")
    ));
    let hits = modrinth::search_mods(
        &dl,
        &q,
        current_loader.as_deref(),
        current_mc.as_deref(),
        limit,
    )
    .await?;

    // 1. JSON output
    if json {
        println!("{}", serde_json::to_string_pretty(&hits)?);
        return Ok(());
    }

    // 2. Plain text output (non-TTY or --plain flag)
    if plain || !stdout().is_terminal() {
        print_plain_results(&hits, &installed_slugs);
        return Ok(());
    }

    // 3. Interactive TUI browsing mode
    let selected_slug = run_tui(
        &dl,
        q,
        hits,
        current_loader.clone(),
        current_mc.clone(),
        installed_slugs,
        limit,
    )
    .await?;

    // 4. Install selected mod if confirmed
    if let Some(slug) = selected_slug {
        if inst.is_none() {
            util::info(format!("selected mod: {slug}"));
            util::warn(
                "current directory is not an mcv instance. Run 'mcv init' first, or use 'mcv add <slug>' inside an instance.",
            );
            return Ok(());
        }
        util::info(format!("installing {slug} into current instance..."));
        crate::commands::add::run(slug, None, false, false).await?;
    }

    Ok(())
}

fn print_plain_results(hits: &[ModSearchHit], installed: &HashSet<String>) {
    if hits.is_empty() {
        util::info("no matching mods found.");
        return;
    }
    util::info(format!("found {} results:\n", hits.len()));
    for (i, hit) in hits.iter().enumerate() {
        let is_inst = if installed.contains(&hit.slug) {
            " [installed]"
        } else {
            ""
        };
        println!(
            "{:2}. {} ({}){} - {} downloads",
            i + 1,
            hit.title,
            hit.slug,
            is_inst,
            format_count(hit.downloads)
        );
        println!("    {}", hit.description.trim());
        let cats = hit.categories.join(", ");
        println!("    author: {} | categories: {}\n", hit.author, cats);
    }
    util::info("use 'mcv add <slug>' to install a mod.");
}

fn format_count(count: u64) -> String {
    if count >= 1_000_000 {
        format!("{:.1}M", count as f64 / 1_000_000.0)
    } else if count >= 1_000 {
        format!("{:.1}K", count as f64 / 1_000.0)
    } else {
        count.to_string()
    }
}

fn format_thousands(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::new();
    let len = s.len();
    for (i, c) in s.chars().enumerate() {
        out.push(c);
        let rem = len - 1 - i;
        if rem > 0 && rem.is_multiple_of(3) {
            out.push(',');
        }
    }
    out
}

async fn resolve_filters(
    dl: &Downloader,
    inst: Option<&Instance>,
    lock: Option<&Lock>,
    cli_loader: Option<String>,
    cli_mc: Option<String>,
) -> (Option<String>, Option<String>) {
    let loader = match cli_loader.as_deref() {
        Some("all") => None,
        Some(l) => Some(l.to_string()),
        None => inst.and_then(|i| {
            if i.instance.loader == "none" {
                None
            } else {
                Some(i.instance.loader.clone())
            }
        }),
    };

    let mc = match cli_mc.as_deref() {
        Some("all") => None,
        Some(m) => Some(m.to_string()),
        None => {
            if let Some(l) = lock
                && !l.minecraft.id.is_empty()
            {
                Some(l.minecraft.id.clone())
            } else if let Some(i) = inst {
                Some(resolve_concrete_mc(dl, &i.instance.minecraft).await)
            } else {
                None
            }
        }
    };

    (loader, mc)
}

async fn resolve_concrete_mc(dl: &Downloader, raw: &str) -> String {
    if raw == "latest-release" || raw == "latest-snapshot" || raw.ends_with(".x") {
        const MANIFEST_URL: &str =
            "https://piston-meta.mojang.com/mc/game/version_manifest_v2.json";
        if let Ok(text) = dl.get_text(MANIFEST_URL).await
            && let Ok(manifest) =
                serde_json::from_str::<crate::mc::manifest::VersionManifest>(&text)
            && let Ok(v) = crate::mc::manifest::resolve_version(&manifest, raw, None)
        {
            return v.id.clone();
        }
    }
    raw.to_string()
}

// ---------- Interactive TUI Engine ----------

#[derive(PartialEq, Eq)]
enum Focus {
    Input,
    List,
}

struct AppState {
    query: String,
    focus: Focus,
    hits: Vec<ModSearchHit>,
    selected_index: usize,
    installed: HashSet<String>,
    loader: Option<String>,
    mc: Option<String>,
    status_msg: String,
    limit: usize,
    #[allow(dead_code)]
    is_searching: bool,
}

struct TerminalCleanup;
impl Drop for TerminalCleanup {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let _ = execute!(stdout(), LeaveAlternateScreen, crossterm::cursor::Show);
    }
}

async fn run_tui(
    dl: &Downloader,
    initial_query: String,
    initial_hits: Vec<ModSearchHit>,
    loader: Option<String>,
    mc: Option<String>,
    installed: HashSet<String>,
    limit: usize,
) -> Result<Option<String>> {
    enable_raw_mode().context("failed to enable terminal raw mode")?;
    let mut out = stdout();
    execute!(out, EnterAlternateScreen, crossterm::cursor::Hide)?;
    let _cleanup = TerminalCleanup;

    let backend = CrosstermBackend::new(out);
    let mut terminal = Terminal::new(backend)?;

    let mut state = AppState {
        query: initial_query,
        focus: Focus::List,
        hits: initial_hits,
        selected_index: 0,
        installed,
        loader,
        mc,
        status_msg: String::new(),
        limit,
        is_searching: false,
    };

    let mut chosen: Option<String> = None;

    loop {
        terminal.draw(|f| render_ui(f, &state))?;

        if event::poll(Duration::from_millis(100))?
            && let Event::Key(key) = event::read()?
        {
            if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
                break;
            }

            match state.focus {
                Focus::Input => match key.code {
                    KeyCode::Esc => {
                        state.focus = Focus::List;
                        state.status_msg.clear();
                    }
                    KeyCode::Tab | KeyCode::Down => {
                        state.focus = Focus::List;
                    }
                    KeyCode::Backspace => {
                        state.query.pop();
                    }
                    KeyCode::Char(c) => {
                        state.query.push(c);
                    }
                    KeyCode::Enter => {
                        state.is_searching = true;
                        state.status_msg = "searching...".to_string();
                        terminal.draw(|f| render_ui(f, &state))?;

                        match modrinth::search_mods(
                            dl,
                            &state.query,
                            state.loader.as_deref(),
                            state.mc.as_deref(),
                            state.limit,
                        )
                        .await
                        {
                            Ok(new_hits) => {
                                state.hits = new_hits;
                                state.selected_index = 0;
                                state.status_msg = format!("found {} results", state.hits.len());
                                state.focus = Focus::List;
                            }
                            Err(e) => {
                                state.status_msg = format!("search error: {e:#}");
                            }
                        }
                        state.is_searching = false;
                    }
                    _ => {}
                },
                Focus::List => match key.code {
                    KeyCode::Esc | KeyCode::Char('q') => {
                        break;
                    }
                    KeyCode::Tab | KeyCode::Char('/') => {
                        state.focus = Focus::Input;
                        state.status_msg = "type search query and press [Enter]".to_string();
                    }
                    KeyCode::Up | KeyCode::Char('k') => {
                        if state.selected_index > 0 {
                            state.selected_index -= 1;
                        }
                    }
                    KeyCode::Down | KeyCode::Char('j') => {
                        if state.selected_index + 1 < state.hits.len() {
                            state.selected_index += 1;
                        }
                    }
                    KeyCode::PageUp => {
                        state.selected_index = state.selected_index.saturating_sub(5);
                    }
                    KeyCode::PageDown => {
                        if !state.hits.is_empty() {
                            state.selected_index =
                                (state.selected_index + 5).min(state.hits.len() - 1);
                        }
                    }
                    KeyCode::Enter => {
                        if let Some(hit) = state.hits.get(state.selected_index) {
                            chosen = Some(hit.slug.clone());
                            break;
                        }
                    }
                    _ => {}
                },
            }
        }
    }

    Ok(chosen)
}

fn render_ui(f: &mut ratatui::Frame, state: &AppState) {
    let area = f.area();

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3),
            Constraint::Min(8),
            Constraint::Length(1),
        ])
        .split(area);

    // 1. Top Header (Search input)
    let input_border_color = if state.focus == Focus::Input {
        Color::Cyan
    } else {
        Color::DarkGray
    };
    let input_title = format!(
        " Search Mod [MC: {} | Loader: {}] ",
        state.mc.as_deref().unwrap_or("any"),
        state.loader.as_deref().unwrap_or("any")
    );
    let input_content = if state.query.is_empty() && state.focus != Focus::Input {
        Line::from(Span::styled(
            "Press [/] to type search query...",
            Style::default().fg(Color::DarkGray),
        ))
    } else {
        Line::from(vec![
            Span::styled(&state.query, Style::default().fg(Color::White)),
            if state.focus == Focus::Input {
                Span::styled("█", Style::default().fg(Color::Cyan))
            } else {
                Span::raw("")
            },
        ])
    };
    let input_block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(input_border_color))
        .title(Span::styled(
            input_title,
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ));
    let input_paragraph = Paragraph::new(input_content).block(input_block);
    f.render_widget(input_paragraph, chunks[0]);

    // 2. Middle Body: Left List (45%) + Right Details (55%)
    let body_chunks = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(45), Constraint::Percentage(55)])
        .split(chunks[1]);

    // 2a. Left List
    let list_border_color = if state.focus == Focus::List {
        Color::Green
    } else {
        Color::DarkGray
    };
    let list_items: Vec<ListItem> = state
        .hits
        .iter()
        .enumerate()
        .map(|(i, hit)| {
            let is_selected = i == state.selected_index;
            let is_inst = state.installed.contains(&hit.slug);

            let mut header_spans = vec![
                Span::styled(
                    format!("{:2}. ", i + 1),
                    Style::default().fg(Color::DarkGray),
                ),
                Span::styled(
                    &hit.title,
                    if is_selected {
                        Style::default()
                            .fg(Color::Yellow)
                            .add_modifier(Modifier::BOLD)
                    } else {
                        Style::default().fg(Color::White)
                    },
                ),
            ];
            if is_inst {
                header_spans.push(Span::styled(
                    " [installed]",
                    Style::default()
                        .fg(Color::Green)
                        .add_modifier(Modifier::BOLD),
                ));
            }

            let sub_line = format!(
                "    {} · {} downloads · by {}",
                hit.slug,
                format_count(hit.downloads),
                hit.author
            );

            let item_lines = vec![
                Line::from(header_spans),
                Line::from(Span::styled(sub_line, Style::default().fg(Color::DarkGray))),
            ];

            let style = if is_selected {
                Style::default().bg(Color::Rgb(30, 45, 60))
            } else {
                Style::default()
            };

            ListItem::new(item_lines).style(style)
        })
        .collect();

    let list_title = format!(" Mod List ({} results) ", state.hits.len());
    let list_block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(list_border_color))
        .title(Span::styled(
            list_title,
            Style::default()
                .fg(Color::Green)
                .add_modifier(Modifier::BOLD),
        ));
    let list_widget = List::new(list_items).block(list_block);
    f.render_widget(list_widget, body_chunks[0]);

    // 2b. Right Details
    let preview_block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::DarkGray))
        .title(Span::styled(
            " Details ",
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ));

    if let Some(selected) = state.hits.get(state.selected_index) {
        let is_inst = state.installed.contains(&selected.slug);
        let mut detail_lines = Vec::new();

        detail_lines.push(Line::from(vec![
            Span::styled(
                &selected.title,
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw("  ("),
            Span::styled(&selected.slug, Style::default().fg(Color::Yellow)),
            Span::raw(")"),
        ]));
        detail_lines.push(Line::from(vec![
            Span::styled("Author: ", Style::default().fg(Color::DarkGray)),
            Span::styled(&selected.author, Style::default().fg(Color::White)),
            Span::styled("  ID: ", Style::default().fg(Color::DarkGray)),
            Span::styled(&selected.project_id, Style::default().fg(Color::DarkGray)),
        ]));
        detail_lines.push(Line::raw(""));

        detail_lines.push(Line::from(vec![
            Span::styled("Status: ", Style::default().fg(Color::DarkGray)),
            if is_inst {
                Span::styled(
                    "✓ Installed in current instance",
                    Style::default()
                        .fg(Color::Green)
                        .add_modifier(Modifier::BOLD),
                )
            } else {
                Span::styled("○ Not installed", Style::default().fg(Color::Yellow))
            },
        ]));
        detail_lines.push(Line::from(vec![
            Span::styled("Downloads: ", Style::default().fg(Color::DarkGray)),
            Span::styled(
                format_thousands(selected.downloads),
                Style::default().fg(Color::White),
            ),
            Span::styled("   Follows: ", Style::default().fg(Color::DarkGray)),
            Span::styled(
                format_thousands(selected.follows),
                Style::default().fg(Color::White),
            ),
        ]));
        detail_lines.push(Line::from(vec![
            Span::styled("Environment: ", Style::default().fg(Color::DarkGray)),
            Span::styled(
                format!(
                    "client [{}] · server [{}]",
                    selected.client_side, selected.server_side
                ),
                Style::default().fg(Color::LightBlue),
            ),
        ]));
        detail_lines.push(Line::raw(""));

        let cat_spans: Vec<Span> = selected
            .categories
            .iter()
            .map(|c| Span::styled(format!(" [{c}] "), Style::default().fg(Color::Magenta)))
            .collect();
        detail_lines.push(Line::from(cat_spans));
        detail_lines.push(Line::raw(""));

        detail_lines.push(Line::from(Span::styled(
            "─".repeat(body_chunks[1].width as usize - 4),
            Style::default().fg(Color::DarkGray),
        )));
        detail_lines.push(Line::styled(
            "Description:",
            Style::default().fg(Color::Yellow),
        ));
        detail_lines.push(Line::styled(
            &selected.description,
            Style::default().fg(Color::White),
        ));

        let detail_paragraph = Paragraph::new(detail_lines)
            .block(preview_block)
            .wrap(Wrap { trim: true });
        f.render_widget(detail_paragraph, body_chunks[1]);
    } else {
        let empty_msg = Paragraph::new("No mod selected or no results found")
            .block(preview_block)
            .alignment(Alignment::Center);
        f.render_widget(empty_msg, body_chunks[1]);
    }

    // 3. Bottom Footer
    let status_span = if !state.status_msg.is_empty() {
        Span::styled(
            format!("  {}  ", state.status_msg),
            Style::default().fg(Color::Yellow),
        )
    } else {
        Span::raw("")
    };

    let help_line = Line::from(vec![
        Span::styled(
            " [Enter] ",
            Style::default()
                .fg(Color::Black)
                .bg(Color::Green)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw(" Install/Search   "),
        Span::styled(" [/] ", Style::default().fg(Color::Black).bg(Color::Cyan)),
        Span::raw(" Query   "),
        Span::styled(
            " [Tab] ",
            Style::default().fg(Color::Black).bg(Color::LightYellow),
        ),
        Span::raw(" Switch Focus   "),
        Span::styled(
            " [↑/↓/j/k] ",
            Style::default().fg(Color::Black).bg(Color::White),
        ),
        Span::raw(" Navigate   "),
        Span::styled(
            " [Esc/q] ",
            Style::default().fg(Color::Black).bg(Color::Red),
        ),
        Span::raw(" Quit"),
        status_span,
    ]);
    let help_paragraph =
        Paragraph::new(help_line).style(Style::default().bg(Color::Rgb(20, 20, 20)));
    f.render_widget(help_paragraph, chunks[2]);
}
