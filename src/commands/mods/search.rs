use std::collections::{HashMap, HashSet};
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
use tokio::sync::mpsc;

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
    let chosen = run_tui(
        &dl,
        q,
        hits,
        current_loader.clone(),
        current_mc.clone(),
        installed_slugs,
        limit,
    )
    .await?;

    // 4. Install the mods marked with [Space] (or the highlighted one)
    if chosen.is_empty() {
        return Ok(());
    }
    if inst.is_none() {
        util::info(format!("selected mods: {}", chosen.join(", ")));
        util::warn(
            "current directory is not an mcv instance. Run 'mcv init' first, or use 'mcv add <slug>' inside an instance.",
        );
        return Ok(());
    }

    let total = chosen.len();
    let mut failures: Vec<String> = Vec::new();
    for (i, slug) in chosen.iter().enumerate() {
        if total > 1 {
            util::info(format!("installing {slug} ({}/{total})...", i + 1));
        } else {
            util::info(format!("installing {slug} into current instance..."));
        }
        if let Err(e) =
            crate::commands::mods::add::run(slug.clone(), None, false, false, false).await
        {
            util::warn(format!("failed to install {slug}: {e:#}"));
            failures.push(slug.clone());
        }
    }
    if !failures.is_empty() {
        anyhow::bail!(
            "{} of {total} mods failed to install: {}",
            failures.len(),
            failures.join(", ")
        );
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

/// A project's dependency information, as cached for the tree preview.
#[derive(Clone, Default)]
struct DepInfo {
    slug: String,
    title: String,
    /// (project_id, dependency_type) pairs
    deps: Vec<(String, String)>,
    /// The lookup failed (usually: no version matches this instance's loader/version)
    failed: bool,
}

/// Incremental result from the background dependency fetcher.
struct DepUpdate {
    root: String,
    entries: Vec<(String, DepInfo)>,
    done: bool,
    error: Option<String>,
}

/// How deep the preview tree is expanded, and how many projects it may touch.
const DEP_MAX_DEPTH: usize = 2;
const DEP_MAX_NODES: usize = 40;

struct AppState {
    query: String,
    focus: Focus,
    hits: Vec<ModSearchHit>,
    selected_index: usize,
    installed: HashSet<String>,
    /// Slugs marked for install with [Space], in the order they were picked.
    marked: Vec<String>,
    marked_set: HashSet<String>,
    loader: Option<String>,
    mc: Option<String>,
    status_msg: String,
    limit: usize,
    #[allow(dead_code)]
    is_searching: bool,
    /// Dependency preview: project id -> info, plus fetch bookkeeping.
    dep_cache: HashMap<String, DepInfo>,
    /// Roots of the previewed forest: the marked projects, or the highlighted one.
    dep_roots: Vec<String>,
    fetched_roots: HashSet<String>,
    loading_roots: HashSet<String>,
    dep_error: Option<String>,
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
) -> Result<Vec<String>> {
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
        marked: Vec::new(),
        marked_set: HashSet::new(),
        loader,
        mc,
        status_msg: String::new(),
        limit,
        is_searching: false,
        dep_cache: HashMap::new(),
        dep_roots: Vec::new(),
        fetched_roots: HashSet::new(),
        loading_roots: HashSet::new(),
        dep_error: None,
    };

    let (dep_tx, mut dep_rx) = mpsc::unbounded_channel::<DepUpdate>();
    let mut chosen: Vec<String> = Vec::new();

    loop {
        // Absorb dependency results from the background fetcher (live tree updates)
        while let Ok(upd) = dep_rx.try_recv() {
            for (id, info) in upd.entries {
                state.dep_cache.insert(id, info);
            }
            if state.dep_roots.contains(&upd.root)
                && let Some(err) = upd.error
            {
                state.dep_error = Some(err);
            }
            if upd.done {
                state.loading_roots.remove(&upd.root);
                state.fetched_roots.insert(upd.root.clone());
            }
        }

        // Preview the highlighted project, or the whole marked selection
        sync_dep_fetches(&mut state, dl, &dep_tx);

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
                    KeyCode::Char(' ') => {
                        toggle_mark(&mut state);
                    }
                    KeyCode::Enter => {
                        if !state.marked.is_empty() {
                            chosen = state.marked.clone();
                            break;
                        }
                        if let Some(hit) = state.hits.get(state.selected_index) {
                            chosen = vec![hit.slug.clone()];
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

/// [Space]: add/remove the highlighted project from the install queue.
fn toggle_mark(state: &mut AppState) {
    let Some(hit) = state.hits.get(state.selected_index) else {
        return;
    };
    let slug = hit.slug.clone();
    if state.marked_set.remove(&slug) {
        state.marked.retain(|s| s != &slug);
        state.status_msg = format!("deselected {slug} ({} selected)", state.marked.len());
    } else {
        state.marked_set.insert(slug.clone());
        state.marked.push(slug.clone());
        state.status_msg = format!("selected {slug} ({} selected)", state.marked.len());
    }
}

/// Keep the previewed forest in sync with the selection.
///
/// With nothing marked the pane previews the highlighted project; once projects are marked
/// it becomes the install plan for the whole selection. Unknown roots are fetched in the
/// background so the tree fills in without blocking input.
fn sync_dep_fetches(state: &mut AppState, dl: &Downloader, tx: &mpsc::UnboundedSender<DepUpdate>) {
    let mut roots: Vec<String> = Vec::new();
    let marked_ids: Vec<String> = state
        .hits
        .iter()
        .filter(|h| state.marked_set.contains(&h.slug))
        .map(|h| h.project_id.clone())
        .collect();
    // Slugs marked from an earlier search may no longer be in `hits`; fall back to the cache.
    for slug in &state.marked {
        if state
            .hits
            .iter()
            .any(|h| &h.slug == slug || state.marked_set.contains(&h.slug))
        {
            continue;
        }
        if let Some((pid, _)) = state.dep_cache.iter().find(|(_, info)| &info.slug == slug) {
            roots.push(pid.clone());
        }
    }

    if marked_ids.is_empty() && roots.is_empty() {
        if let Some(hit) = state.hits.get(state.selected_index) {
            roots.push(hit.project_id.clone());
        }
    } else {
        roots.extend(marked_ids);
    }

    // Highlighted project first so the preview stays predictable
    if !state.marked.is_empty()
        && let Some(hit) = state.hits.get(state.selected_index)
        && let Some(pos) = roots.iter().position(|r| r == &hit.project_id)
    {
        let pid = roots.remove(pos);
        roots.insert(0, pid);
    }
    roots.dedup();
    if roots != state.dep_roots {
        state.dep_roots = roots;
        state.dep_error = None;
    }

    for pid in state.dep_roots.clone() {
        if state.fetched_roots.contains(&pid) || state.loading_roots.contains(&pid) {
            continue;
        }
        let Some(hit) = state.hits.iter().find(|h| h.project_id == pid) else {
            continue;
        };
        let (slug, title) = (hit.slug.clone(), hit.title.clone());
        state.loading_roots.insert(pid.clone());
        state
            .dep_cache
            .entry(pid.clone())
            .or_insert_with(|| DepInfo {
                slug: slug.clone(),
                title: title.clone(),
                deps: Vec::new(),
                failed: false,
            });

        let dl = dl.clone();
        let tx = tx.clone();
        let loader = state.loader.clone().unwrap_or_else(|| "none".to_string());
        let mc = state.mc.clone().unwrap_or_default();
        tokio::spawn(async move {
            fetch_dep_tree(dl, pid, slug, title, loader, mc, tx).await;
        });
    }
}

/// Walk a project's dependency graph breadth-first, streaming results as they arrive.
async fn fetch_dep_tree(
    dl: Downloader,
    root: String,
    root_slug: String,
    root_title: String,
    loader: String,
    mc: String,
    tx: mpsc::UnboundedSender<DepUpdate>,
) {
    let mut queue: Vec<(String, String, String, usize)> =
        vec![(root.clone(), root_slug, root_title, 0)];
    let mut visited: HashSet<String> = HashSet::new();
    let mut pending: Vec<(String, DepInfo)> = Vec::new();
    let mut error: Option<String> = None;
    let mut head = 0;

    while head < queue.len() && visited.len() <= DEP_MAX_NODES {
        let (pid, slug, title, depth) = queue[head].clone();
        head += 1;
        if !visited.insert(pid.clone()) {
            continue;
        }

        let mut info = DepInfo {
            slug,
            title,
            deps: Vec::new(),
            failed: false,
        };

        if depth < DEP_MAX_DEPTH {
            match modrinth::latest_version_dependencies(&dl, &pid, &loader, &mc).await {
                Ok(deps) => {
                    let child_ids: Vec<String> =
                        deps.iter().filter_map(|d| d.project_id.clone()).collect();
                    let metas = modrinth::projects_by_ids(&dl, &child_ids)
                        .await
                        .unwrap_or_default();
                    let by_id: HashMap<String, modrinth::Project> =
                        metas.into_iter().map(|p| (p.id.clone(), p)).collect();

                    for d in &deps {
                        let Some(cid) = d.project_id.clone() else {
                            continue;
                        };
                        if cid == pid {
                            continue;
                        }
                        info.deps.push((cid.clone(), d.dependency_type.clone()));
                        let (cslug, ctitle) = match by_id.get(&cid) {
                            Some(p) => (p.slug.clone(), p.title.clone()),
                            None => (String::new(), cid.clone()),
                        };
                        queue.push((cid, cslug, ctitle, depth + 1));
                    }
                }
                Err(e) => {
                    info.failed = true;
                    if depth == 0 {
                        error = Some(format!("{e:#}"));
                    }
                }
            }
        }

        pending.push((pid, info));
        let entries = std::mem::take(&mut pending);
        if tx
            .send(DepUpdate {
                root: root.clone(),
                entries,
                done: false,
                error: None,
            })
            .is_err()
        {
            return;
        }
    }

    let _ = tx.send(DepUpdate {
        root,
        entries: pending,
        done: true,
        error,
    });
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

    // 2. Middle Body: Left List (45%) + Right Details over Dependency Tree (55%)
    let body_chunks = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(45), Constraint::Percentage(55)])
        .split(chunks[1]);

    let right_chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(7), Constraint::Percentage(45)])
        .split(body_chunks[1]);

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
            let is_marked = state.marked_set.contains(&hit.slug);

            let mut header_spans = vec![
                Span::styled(
                    if is_marked { "[x] " } else { "[ ] " },
                    Style::default()
                        .fg(if is_marked {
                            Color::Cyan
                        } else {
                            Color::DarkGray
                        })
                        .add_modifier(Modifier::BOLD),
                ),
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
                "      {} · {} downloads · by {}",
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
            } else if is_marked {
                Style::default().bg(Color::Rgb(20, 35, 30))
            } else {
                Style::default()
            };

            ListItem::new(item_lines).style(style)
        })
        .collect();

    let marked_note = if state.marked.is_empty() {
        String::new()
    } else {
        format!(" · {} selected", state.marked.len())
    };
    let list_title = format!(" Mod List ({} results{}) ", state.hits.len(), marked_note);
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
            "─".repeat(right_chunks[0].width.saturating_sub(4) as usize),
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
        f.render_widget(detail_paragraph, right_chunks[0]);
    } else {
        let empty_msg = Paragraph::new("No mod selected or no results found")
            .block(preview_block)
            .alignment(Alignment::Center);
        f.render_widget(empty_msg, right_chunks[0]);
    }

    // 2c. Dependency tree preview (live, follows the highlighted project)
    render_dep_tree(f, state, right_chunks[1]);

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
            " [Space] ",
            Style::default()
                .fg(Color::Black)
                .bg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw(" Select   "),
        Span::styled(
            " [Enter] ",
            Style::default()
                .fg(Color::Black)
                .bg(Color::Green)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw(if state.marked.is_empty() {
            " Install/Search   "
        } else {
            " Install selected   "
        }),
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

// ---------- Dependency tree preview ----------

/// Render the dependency preview pane: the install plan for the marked selection, or the
/// highlighted project's tree when nothing is marked.
fn render_dep_tree(f: &mut ratatui::Frame, state: &AppState, area: ratatui::layout::Rect) {
    let title = if state.marked.is_empty() {
        let name = state
            .dep_roots
            .first()
            .and_then(|r| state.dep_cache.get(r))
            .map(|i| i.title.clone())
            .filter(|t| !t.is_empty())
            .unwrap_or_else(|| "highlighted project".to_string());
        format!(" Dependency Tree — {name} ")
    } else {
        format!(" Install Plan — {} selected ", state.marked.len())
    };

    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(if state.marked.is_empty() {
            Color::DarkGray
        } else {
            Color::Cyan
        }))
        .title(Span::styled(
            title,
            Style::default()
                .fg(Color::LightBlue)
                .add_modifier(Modifier::BOLD),
        ));

    // Reserve the pane's borders, the summary line and the install hint
    let reserved = if state.marked.is_empty() { 3 } else { 4 };
    let budget = (area.height as usize).saturating_sub(reserved).max(1);
    let lines = dep_tree_lines(state, budget);
    f.render_widget(Paragraph::new(lines).block(block), area);
}

fn dep_tree_lines(state: &AppState, max_rows: usize) -> Vec<Line<'static>> {
    if state.dep_roots.is_empty() {
        return vec![Line::styled(
            "no project selected",
            Style::default().fg(Color::DarkGray),
        )];
    }

    if let Some(err) = &state.dep_error {
        return vec![Line::styled(
            format!("dependency lookup failed: {err}"),
            Style::default().fg(Color::Red),
        )];
    }

    let roots = state.dep_roots.clone();
    let loading = roots.iter().any(|r| state.loading_roots.contains(r));
    let known = roots
        .iter()
        .filter_map(|r| state.dep_cache.get(r))
        .collect::<Vec<_>>();

    if known.is_empty() {
        return vec![Line::styled(
            "loading dependencies...",
            Style::default().fg(Color::DarkGray),
        )];
    }

    let has_any_edge = known.iter().any(|i| !i.deps.is_empty());
    if !has_any_edge {
        return vec![Line::styled(
            if loading {
                "loading dependencies..."
            } else {
                "no dependencies"
            },
            Style::default().fg(Color::DarkGray),
        )];
    }

    let mut out: Vec<Line<'static>> = Vec::new();
    let mut seen: HashSet<String> = roots.iter().cloned().collect();
    let multi_root = roots.len() > 1;

    for (ri, root) in roots.iter().enumerate() {
        let Some(info) = state.dep_cache.get(root) else {
            continue;
        };
        if multi_root {
            let label = if info.title.is_empty() {
                info.slug.clone()
            } else {
                info.title.clone()
            };
            let is_highlight = state
                .hits
                .get(state.selected_index)
                .map(|h| &h.project_id == root)
                .unwrap_or(false);
            out.push(Line::from(vec![
                Span::styled(
                    if is_highlight { "▸ " } else { "  " },
                    Style::default().fg(Color::Cyan),
                ),
                Span::styled(
                    label,
                    Style::default()
                        .fg(Color::White)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    if state.loading_roots.contains(root) {
                        "  (loading…)"
                    } else {
                        ""
                    },
                    Style::default().fg(Color::DarkGray),
                ),
            ]));
        }
        let deps = info.deps.clone();
        for (i, (pid, dep_type)) in deps.iter().enumerate() {
            let is_last = i + 1 == deps.len();
            let prefix = if multi_root { "  " } else { "" };
            push_dep_lines(
                state, pid, prefix, is_last, dep_type, &mut seen, &mut out, 0, max_rows,
            );
        }
        let _ = ri;
    }

    if loading {
        out.push(Line::styled("…", Style::default().fg(Color::DarkGray)));
    }
    out.push(Line::raw(""));
    out.push(summary_line(state, &roots));
    if !state.marked.is_empty() {
        let missing = state
            .marked_set
            .iter()
            .filter(|s| !state.installed.contains(*s))
            .count();
        out.push(Line::from(vec![
            Span::styled("→ ", Style::default().fg(Color::DarkGray)),
            Span::styled(
                format!("[Enter] installs {} mods", state.marked.len()),
                Style::default().fg(Color::Green),
            ),
            Span::styled(
                format!("  ({missing} of them new)"),
                Style::default().fg(Color::DarkGray),
            ),
        ]));
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn push_dep_lines(
    state: &AppState,
    pid: &str,
    prefix: &str,
    is_last: bool,
    dep_type: &str,
    seen: &mut HashSet<String>,
    out: &mut Vec<Line<'static>>,
    depth: usize,
    max_rows: usize,
) {
    if out.len() >= max_rows {
        return;
    }

    let branch = if is_last { "└─ " } else { "├─ " };
    let child_prefix = format!("{prefix}{}", if is_last { "   " } else { "│  " });

    let Some(info) = state.dep_cache.get(pid) else {
        out.push(Line::from(vec![
            Span::styled(
                format!("{prefix}{branch}"),
                Style::default().fg(Color::DarkGray),
            ),
            Span::styled("resolving…", Style::default().fg(Color::DarkGray)),
        ]));
        return;
    };

    let label = if info.title.is_empty() {
        info.slug.clone()
    } else {
        info.title.clone()
    };

    let (glyph, color, note) = if info.failed && info.deps.is_empty() {
        ("✗", Color::Red, "no compatible version")
    } else if !info.slug.is_empty() && state.installed.contains(&info.slug) {
        ("✓", Color::Green, "installed")
    } else if !info.slug.is_empty() && state.marked_set.contains(&info.slug) {
        ("✚", Color::Cyan, "also selected")
    } else {
        match dep_type {
            "optional" => ("○", Color::DarkGray, "optional"),
            "incompatible" => ("✗", Color::Red, "conflicts"),
            "embedded" => ("◆", Color::DarkGray, "embedded"),
            _ => ("↓", Color::Yellow, "will install"),
        }
    };

    let mut spans = vec![
        Span::styled(
            format!("{prefix}{branch}"),
            Style::default().fg(Color::DarkGray),
        ),
        Span::styled(
            format!("{glyph} {label}"),
            Style::default().fg(color).add_modifier(if depth == 0 {
                Modifier::BOLD
            } else {
                Modifier::empty()
            }),
        ),
        Span::styled(format!("  ({note})"), Style::default().fg(Color::DarkGray)),
    ];
    if info.deps.is_empty()
        && !info.failed
        && dep_type == "required"
        && state.loading_roots.contains(pid)
    {
        spans.push(Span::styled("  …", Style::default().fg(Color::DarkGray)));
    }
    out.push(Line::from(spans));

    if !seen.insert(pid.to_string()) {
        return;
    }
    let children = info.deps.clone();
    for (i, (cid, ctype)) in children.iter().enumerate() {
        let is_last = i + 1 == children.len();
        if seen.contains(cid) {
            out.push(Line::from(vec![
                Span::styled(
                    format!("{child_prefix}{}", if is_last { "└─ " } else { "├─ " }),
                    Style::default().fg(Color::DarkGray),
                ),
                Span::styled(
                    format!(
                        "{} (already listed above)",
                        state
                            .dep_cache
                            .get(cid)
                            .map(|d| d.title.clone())
                            .filter(|t| !t.is_empty())
                            .unwrap_or_else(|| cid.clone())
                    ),
                    Style::default().fg(Color::DarkGray),
                ),
            ]));
            continue;
        }
        push_dep_lines(
            state,
            cid,
            &child_prefix,
            is_last,
            ctype,
            seen,
            out,
            depth + 1,
            max_rows,
        );
    }
}

/// Totals for the previewed forest, counting each project once.
fn summary_line(state: &AppState, roots: &[String]) -> Line<'static> {
    let mut total = 0usize;
    let mut already = 0usize;
    let mut queued = 0usize;
    let mut optional = 0usize;
    let mut broken = 0usize;

    let mut stack: Vec<(String, String)> = roots
        .iter()
        .flat_map(|r| {
            state
                .dep_cache
                .get(r)
                .map(|i| i.deps.clone())
                .unwrap_or_default()
        })
        .collect();
    let mut visited: HashSet<String> = HashSet::new();

    while let Some((pid, dep_type)) = stack.pop() {
        if !visited.insert(pid.clone()) {
            continue;
        }
        let Some(node) = state.dep_cache.get(&pid) else {
            continue;
        };
        total += 1;
        if node.failed && node.deps.is_empty() {
            broken += 1;
        } else if state.installed.contains(&node.slug) {
            already += 1;
        } else if state.marked_set.contains(&node.slug) {
            queued += 1;
        }
        if dep_type == "optional" {
            optional += 1;
        }
        stack.extend(node.deps.iter().cloned());
    }

    let mut spans = vec![
        Span::styled("Σ ", Style::default().fg(Color::DarkGray)),
        Span::styled(
            format!("{total} dependencies"),
            Style::default().fg(Color::White),
        ),
    ];
    if already > 0 {
        spans.push(Span::styled(
            format!("  ·  {already} installed"),
            Style::default().fg(Color::Green),
        ));
    }
    if queued > 0 {
        spans.push(Span::styled(
            format!("  ·  {queued} also selected"),
            Style::default().fg(Color::Cyan),
        ));
    }
    if optional > 0 {
        spans.push(Span::styled(
            format!("  ·  {optional} optional"),
            Style::default().fg(Color::DarkGray),
        ));
    }
    if broken > 0 {
        spans.push(Span::styled(
            format!("  ·  {broken} incompatible"),
            Style::default().fg(Color::Red),
        ));
    }
    Line::from(spans)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hit(slug: &str, project_id: &str, title: &str) -> ModSearchHit {
        ModSearchHit {
            project_id: project_id.to_string(),
            slug: slug.to_string(),
            title: title.to_string(),
            description: String::new(),
            author: String::new(),
            categories: Vec::new(),
            downloads: 0,
            follows: 0,
            client_side: "required".to_string(),
            server_side: "unsupported".to_string(),
            versions: Vec::new(),
        }
    }

    fn base_state() -> AppState {
        AppState {
            query: String::new(),
            focus: Focus::List,
            hits: vec![
                hit("modmenu", "mOgUt4GM", "Mod Menu"),
                hit("sodium", "AANobbMI", "Sodium"),
            ],
            selected_index: 0,
            installed: HashSet::new(),
            marked: Vec::new(),
            marked_set: HashSet::new(),
            loader: Some("fabric".to_string()),
            mc: Some("1.21.1".to_string()),
            status_msg: String::new(),
            limit: 20,
            is_searching: false,
            dep_cache: HashMap::new(),
            dep_roots: Vec::new(),
            fetched_roots: HashSet::new(),
            loading_roots: HashSet::new(),
            dep_error: None,
        }
    }

    fn dep(slug: &str, title: &str, deps: Vec<(&str, &str)>) -> DepInfo {
        DepInfo {
            slug: slug.to_string(),
            title: title.to_string(),
            deps: deps
                .into_iter()
                .map(|(p, t)| (p.to_string(), t.to_string()))
                .collect(),
            failed: false,
        }
    }

    fn flatten(lines: &[Line<'static>]) -> Vec<String> {
        lines
            .iter()
            .map(|l| {
                l.spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<String>()
                    .trim_end()
                    .to_string()
            })
            .collect()
    }

    #[test]
    fn space_marks_and_unmarks_the_highlighted_project() {
        let mut state = base_state();
        toggle_mark(&mut state);
        assert_eq!(state.marked, vec!["modmenu"]);
        assert!(state.marked_set.contains("modmenu"));

        state.selected_index = 1;
        toggle_mark(&mut state);
        assert_eq!(state.marked, vec!["modmenu", "sodium"]);

        state.selected_index = 0;
        toggle_mark(&mut state);
        assert_eq!(state.marked, vec!["sodium"]);
        assert!(!state.marked_set.contains("modmenu"));
    }

    #[test]
    fn mark_toggle_is_stable_when_list_is_empty() {
        let mut state = base_state();
        state.hits.clear();
        toggle_mark(&mut state);
        assert!(state.marked.is_empty());
    }

    #[test]
    fn tree_marks_installed_and_selected_nodes() {
        let mut state = base_state();
        state.dep_roots = vec!["mOgUt4GM".to_string()];
        state.installed.insert("fabric-api".to_string());
        state.marked.push("cloth-config".to_string());
        state.marked_set.insert("cloth-config".to_string());
        state.dep_cache.insert(
            "mOgUt4GM".to_string(),
            dep(
                "modmenu",
                "Mod Menu",
                vec![("P7dR8mSH", "required"), ("9s6osm5g", "required")],
            ),
        );
        state.dep_cache.insert(
            "P7dR8mSH".to_string(),
            dep("fabric-api", "Fabric API", vec![]),
        );
        state.dep_cache.insert(
            "9s6osm5g".to_string(),
            dep("cloth-config", "Cloth Config API", vec![]),
        );

        let text = flatten(&dep_tree_lines(&state, 40)).join("\n");
        assert!(
            text.contains("✓ Fabric API"),
            "missing installed marker: {text}"
        );
        assert!(
            text.contains("(installed)"),
            "missing installed note: {text}"
        );
        assert!(
            text.contains("✚ Cloth Config API"),
            "missing selected marker: {text}"
        );
        assert!(
            text.contains("(also selected)"),
            "missing selected note: {text}"
        );
        // branch glyphs: last child closes the tree
        assert!(text.contains("├─ ✓ Fabric API"), "missing branch: {text}");
        assert!(
            text.contains("└─ ✚ Cloth Config API"),
            "missing last branch: {text}"
        );
    }

    #[test]
    fn tree_renders_nested_children_with_indentation() {
        let mut state = base_state();
        state.dep_roots = vec!["root".to_string()];
        state.dep_cache.insert(
            "root".to_string(),
            dep("root", "Root", vec![("child", "required")]),
        );
        state.dep_cache.insert(
            "child".to_string(),
            dep("child", "Child", vec![("grand", "required")]),
        );
        state
            .dep_cache
            .insert("grand".to_string(), dep("grand", "Grand", vec![]));

        let lines = flatten(&dep_tree_lines(&state, 40));
        let child_line = lines.iter().position(|l| l.contains("Child")).unwrap();
        let grand_line = lines.iter().position(|l| l.contains("Grand")).unwrap();
        assert!(grand_line > child_line);
        assert!(
            lines[grand_line].starts_with("│  └─") || lines[grand_line].starts_with("   └─"),
            "grandchild not indented: {}",
            lines[grand_line]
        );
    }

    #[test]
    fn tree_reports_missing_dependency_lookup() {
        let mut state = base_state();
        state.dep_roots = vec!["root".to_string()];
        state.dep_cache.insert(
            "root".to_string(),
            dep("root", "Root", vec![("broken", "required")]),
        );
        state.dep_cache.insert(
            "broken".to_string(),
            DepInfo {
                slug: "broken".to_string(),
                title: "Broken".to_string(),
                deps: Vec::new(),
                failed: true,
            },
        );

        let text = flatten(&dep_tree_lines(&state, 40)).join("\n");
        assert!(
            text.contains("✗ Broken  (no compatible version)"),
            "expected incompatibility note: {text}"
        );
    }

    #[test]
    fn tree_shows_loading_and_empty_states() {
        let mut state = base_state();
        assert!(flatten(&dep_tree_lines(&state, 40))[0].contains("no project selected"));

        state.dep_roots = vec!["root".to_string()];
        assert!(flatten(&dep_tree_lines(&state, 40))[0].contains("loading dependencies"));

        state
            .dep_cache
            .insert("root".to_string(), dep("root", "Root", vec![]));
        assert!(flatten(&dep_tree_lines(&state, 40))[0].contains("no dependencies"));
    }

    #[test]
    fn tree_surfaces_root_level_errors() {
        let mut state = base_state();
        state.dep_roots = vec!["root".to_string()];
        state
            .dep_cache
            .insert("root".to_string(), dep("root", "Root", vec![]));
        state.dep_error = Some("network unreachable".to_string());
        let text = flatten(&dep_tree_lines(&state, 40)).join("\n");
        assert!(text.contains("dependency lookup failed: network unreachable"));
    }

    #[test]
    fn repeated_dependency_is_listed_once() {
        let mut state = base_state();
        state.dep_roots = vec!["root".to_string()];
        // two branches pointing at the same project
        state.dep_cache.insert(
            "root".to_string(),
            dep("root", "Root", vec![("a", "required"), ("b", "required")]),
        );
        state
            .dep_cache
            .insert("a".to_string(), dep("a", "A", vec![("shared", "required")]));
        state
            .dep_cache
            .insert("b".to_string(), dep("b", "B", vec![("shared", "required")]));
        state
            .dep_cache
            .insert("shared".to_string(), dep("shared", "Shared Lib", vec![]));

        let text = flatten(&dep_tree_lines(&state, 40)).join("\n");
        assert_eq!(
            text.matches("Shared Lib").count(),
            2,
            "expected one expansion plus one back-reference: {text}"
        );
        assert!(
            text.contains("(already listed above)"),
            "missing back-reference: {text}"
        );
    }
}
