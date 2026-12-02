use crate::auth::AuthStore;
use crate::config::{AppPaths, Config};
use crate::ipc::{send_request, IpcRequest};
use crate::llm::providers::{
    collect_model_choices, fetch_provider_models, pad_display_width, resolve_active_targets,
    resolve_all_providers, resolve_provider, resolve_provider_credential, CredentialSource,
    CustomProviderConfig, ModelChoice, ModelSpec, ProviderApi, ProviderDescriptor,
};
use crate::tui::state::{backspace_at, delete_at, insert_char_at};
use anyhow::{Context, Result};
use crossterm::{
    event::{self, Event, KeyCode, KeyEventKind, KeyModifiers},
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};
use ratatui::{
    backend::CrosstermBackend,
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Clear, List, ListItem, ListState, Paragraph},
    Frame, Terminal,
};
use std::collections::BTreeMap;
use std::io;
use std::time::Duration;
use tokio::net::UnixStream;
use tokio::sync::mpsc;

struct PickerTerminalGuard;

impl PickerTerminalGuard {
    fn enter() -> Result<Self> {
        enable_raw_mode().context("Failed to enable raw mode")?;
        execute!(io::stdout(), EnterAlternateScreen).context("Failed to enter alternate screen")?;
        Ok(Self)
    }
}

impl Drop for PickerTerminalGuard {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let _ = execute!(io::stdout(), LeaveAlternateScreen);
    }
}

/// Multi-token substring + subsequence fuzzy scorer for model & provider search.
pub fn fuzzy_match_score(haystack: &str, query: &str) -> Option<i32> {
    let q_trim = query.trim();
    if q_trim.is_empty() {
        return Some(0);
    }
    let hay = haystack.to_ascii_lowercase();
    let mut total_score = 0i32;

    for raw_tok in q_trim.split_whitespace() {
        let tok = raw_tok.to_ascii_lowercase();
        if tok.is_empty() {
            continue;
        }
        if let Some(pos) = hay.find(&tok) {
            let boundary_bonus = if pos == 0
                || hay
                    .as_bytes()
                    .get(pos.saturating_sub(1))
                    .is_some_and(|&b| matches!(b, b'/' | b'-' | b'_' | b' ' | b':'))
            {
                40
            } else {
                15
            };
            total_score += 100 + boundary_bonus - (pos as i32).min(30);
        } else {
            let subseq_score = subsequence_score(&hay, &tok)?;
            total_score += subseq_score;
        }
    }

    Some(total_score)
}

fn subsequence_score(hay: &str, needle: &str) -> Option<i32> {
    let mut h_chars = hay.chars().enumerate();
    let mut score = 20i32;
    let mut prev_idx: Option<usize> = None;

    for nc in needle.chars() {
        let mut found = None;
        for (idx, hc) in h_chars.by_ref() {
            if hc == nc {
                found = Some(idx);
                break;
            }
        }
        let idx = found?;
        if let Some(p) = prev_idx {
            if idx == p + 1 {
                score += 8;
            } else {
                score -= ((idx - p) as i32).min(6);
            }
        }
        prev_idx = Some(idx);
    }
    Some(score.max(1))
}

pub fn filter_model_choices(choices: &[ModelChoice], query: &str) -> Vec<usize> {
    let q = query.trim();
    if q.is_empty() {
        return (0..choices.len()).collect();
    }

    let mut scored: Vec<(usize, i32, bool)> = choices
        .iter()
        .enumerate()
        .filter_map(|(idx, c)| {
            let target = format!("{} {} {}", c.full_spec, c.provider_name, c.model_id);
            fuzzy_match_score(&target, q).map(|sc| (idx, sc, c.connected))
        })
        .collect();

    scored.sort_by(|a, b| {
        b.2.cmp(&a.2)
            .then_with(|| b.1.cmp(&a.1))
            .then_with(|| a.0.cmp(&b.0))
    });
    scored.into_iter().map(|(idx, _, _)| idx).collect()
}

async fn notify_daemon_reload(paths: &AppPaths) {
    if paths.socket_file.exists() && UnixStream::connect(&paths.socket_file).await.is_ok() {
        let _ = send_request(paths, &IpcRequest::ReloadConfig, false).await;
    }
}

enum ModelPickerEvent {
    LiveLoaded(Vec<ModelChoice>),
}

/// Interactive fuzzy-searchable model selector (`tbrief model` / `tbrief models`).
pub async fn run_model_picker(paths: &AppPaths, initial_query: Option<&str>) -> Result<()> {
    // SAFETY: `STDOUT_FILENO` is a valid descriptor; `isatty` has no preconditions.
    if unsafe { libc::isatty(libc::STDOUT_FILENO) } != 1 {
        anyhow::bail!(
            "交互式模型选择器需在终端 TTY 中运行；脚本环境请使用 `tbrief model <provider/model>` 或 `tbrief models --list`。"
        );
    }

    let mut cfg = Config::load_file_only(&paths.config_file)?;
    let auth = AuthStore::load(&paths.auth_file)?;

    let mut choices = collect_model_choices(&cfg.providers, &auth, true, false).await;
    let mut query = initial_query.unwrap_or("").to_owned();
    let mut query_cursor = query.chars().count();
    let mut selected_pos: usize = 0;
    let mut syncing_live = true;
    let mut banner: Option<(String, bool)> = None;
    let mut finished_msg: Option<String> = None;

    // Pre-select currently active primary model if query is empty
    if query.is_empty() {
        if let Ok((sum_target, _)) =
            resolve_active_targets(&cfg.llm.model, &cfg.llm.small_model, &cfg.providers, &auth)
        {
            let active_spec = sum_target.full_spec();
            if let Some(idx) = choices.iter().position(|c| c.full_spec == active_spec) {
                selected_pos = idx;
            }
        }
    }

    let (tx, mut rx) = mpsc::unbounded_channel::<ModelPickerEvent>();
    {
        let custom_clone = cfg.providers.clone();
        let auth_clone = auth.clone();
        tokio::spawn(async move {
            let live_choices = collect_model_choices(&custom_clone, &auth_clone, true, true).await;
            let _ = tx.send(ModelPickerEvent::LiveLoaded(live_choices));
        });
    }

    let prev_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = disable_raw_mode();
        let _ = execute!(io::stdout(), LeaveAlternateScreen);
        prev_hook(info);
    }));

    let guard = PickerTerminalGuard::enter()?;
    let backend = CrosstermBackend::new(io::stdout());
    let mut terminal = Terminal::new(backend)?;
    terminal.clear()?;

    loop {
        while let Ok(ev) = rx.try_recv() {
            match ev {
                ModelPickerEvent::LiveLoaded(new_choices) => {
                    let prev_selected_spec = filter_model_choices(&choices, &query)
                        .get(selected_pos)
                        .and_then(|&i| choices.get(i))
                        .map(|c| c.full_spec.clone());
                    choices = new_choices;
                    syncing_live = false;
                    let filtered = filter_model_choices(&choices, &query);
                    if let Some(spec) = prev_selected_spec {
                        if let Some(new_pos) =
                            filtered.iter().position(|&i| choices[i].full_spec == spec)
                        {
                            selected_pos = new_pos;
                        } else {
                            selected_pos = 0;
                        }
                    }
                }
            }
        }

        let filtered = filter_model_choices(&choices, &query);
        let custom_spec_candidate = if ModelSpec::parse(&query).is_ok()
            && !filtered
                .iter()
                .any(|&i| choices[i].full_spec.eq_ignore_ascii_case(query.trim()))
        {
            Some(query.trim().to_owned())
        } else {
            None
        };

        let total_rows = filtered.len() + usize::from(custom_spec_candidate.is_some());
        if total_rows == 0 {
            selected_pos = 0;
        } else if selected_pos >= total_rows {
            selected_pos = total_rows - 1;
        }

        let (resolved_sum, resolved_title) =
            resolve_active_targets(&cfg.llm.model, &cfg.llm.small_model, &cfg.providers, &auth)
                .ok()
                .map(|(s, t)| (s.full_spec(), t.full_spec()))
                .unwrap_or_default();

        terminal.draw(|f| {
            draw_model_picker_ui(
                f,
                &choices,
                &filtered,
                custom_spec_candidate.as_deref(),
                &query,
                query_cursor,
                selected_pos,
                syncing_live,
                &resolved_sum,
                &resolved_title,
                &cfg.llm.small_model,
                banner.as_ref(),
            );
        })?;

        if event::poll(Duration::from_millis(50))? {
            if let Event::Key(key) = event::read()? {
                if key.kind != KeyEventKind::Press {
                    continue;
                }
                if (key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c'))
                    || key.code == KeyCode::Esc
                {
                    break;
                }

                // Reset `small_model` to follow `model` via Ctrl+R
                if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('r') {
                    cfg.llm.small_model.clear();
                    if let Err(e) = cfg.save(&paths.config_file) {
                        banner = Some((format!("保存失败: {e}"), true));
                    } else {
                        notify_daemon_reload(paths).await;
                        banner = Some(("✓ 已恢复轻量标题模型为自动跟随主模型".to_owned(), false));
                    }
                    continue;
                }

                // Set `small_model` via Tab or Ctrl+T
                if key.code == KeyCode::Tab
                    || (key.modifiers.contains(KeyModifiers::CONTROL)
                        && key.code == KeyCode::Char('t'))
                {
                    if let Some(chosen) = resolve_chosen_spec(
                        &choices,
                        &filtered,
                        custom_spec_candidate.as_deref(),
                        selected_pos,
                    ) {
                        let prev = cfg.llm.small_model.clone();
                        cfg.llm.small_model = chosen.clone();
                        if let Err(e) = cfg.save(&paths.config_file) {
                            cfg.llm.small_model = prev;
                            banner = Some((format!("无效模型: {e}"), true));
                        } else {
                            notify_daemon_reload(paths).await;
                            banner = Some((
                                format!(
                                    "✓ 已将轻量标题模型设为 {chosen} (继续按 Enter 可选主模型，按 Esc 完成)"
                                ),
                                false,
                            ));
                        }
                    }
                    continue;
                }

                match key.code {
                    KeyCode::Down => {
                        if total_rows > 0 {
                            selected_pos = (selected_pos + 1) % total_rows;
                        }
                    }
                    KeyCode::Up => {
                        if total_rows > 0 {
                            selected_pos = (selected_pos + total_rows - 1) % total_rows;
                        }
                    }
                    KeyCode::Enter => {
                        if let Some(chosen) = resolve_chosen_spec(
                            &choices,
                            &filtered,
                            custom_spec_candidate.as_deref(),
                            selected_pos,
                        ) {
                            let prev = cfg.llm.model.clone();
                            cfg.llm.model = chosen.clone();
                            if let Err(e) = cfg.save(&paths.config_file) {
                                cfg.llm.model = prev;
                                banner = Some((format!("保存失败: {e}"), true));
                            } else {
                                notify_daemon_reload(paths).await;
                                let cred_note = if let Ok(spec) = ModelSpec::parse(&chosen) {
                                    if let Some(desc) =
                                        resolve_provider(&spec.provider_id, &cfg.providers)
                                    {
                                        let (_, src) =
                                            resolve_provider_credential(&desc, &auth, true);
                                        if !src.is_ready() {
                                            format!(
                                                "\n  ⚠ 提示: 服务商 '{}' 尚未绑定密钥，可执行 `tbrief auth login {}` 完成授权。",
                                                desc.name, desc.id
                                            )
                                        } else {
                                            String::new()
                                        }
                                    } else {
                                        String::new()
                                    }
                                } else {
                                    String::new()
                                };
                                finished_msg = Some(format!(
                                    "✓ 已切换主模型为: {chosen} (守护进程已热同步){cred_note}"
                                ));
                                break;
                            }
                        }
                    }
                    KeyCode::Left => {
                        query_cursor = query_cursor.saturating_sub(1);
                    }
                    KeyCode::Right => {
                        let len = query.chars().count();
                        if query_cursor < len {
                            query_cursor += 1;
                        }
                    }
                    KeyCode::Home => query_cursor = 0,
                    KeyCode::End => query_cursor = query.chars().count(),
                    KeyCode::Backspace => {
                        backspace_at(&mut query, &mut query_cursor);
                        selected_pos = 0;
                    }
                    KeyCode::Delete => {
                        delete_at(&mut query, query_cursor);
                        selected_pos = 0;
                    }
                    KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                        insert_char_at(&mut query, &mut query_cursor, c);
                        selected_pos = 0;
                    }
                    _ => {}
                }
            }
        }
    }

    drop(guard);
    if let Some(msg) = finished_msg {
        println!("{msg}");
    }
    Ok(())
}

fn resolve_chosen_spec(
    choices: &[ModelChoice],
    filtered: &[usize],
    custom_spec_candidate: Option<&str>,
    selected_pos: usize,
) -> Option<String> {
    if selected_pos < filtered.len() {
        choices
            .get(filtered[selected_pos])
            .map(|c| c.full_spec.clone())
    } else {
        custom_spec_candidate.map(str::to_owned)
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "UI render function takes immutable view slices directly without allocating wrapper structs"
)]
fn draw_model_picker_ui(
    f: &mut Frame<'_>,
    choices: &[ModelChoice],
    filtered: &[usize],
    custom_spec_candidate: Option<&str>,
    query: &str,
    query_cursor: usize,
    selected_pos: usize,
    syncing_live: bool,
    active_sum_spec: &str,
    active_title_spec: &str,
    raw_small_model: &str,
    banner: Option<&(String, bool)>,
) {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3),
            Constraint::Length(3),
            Constraint::Min(8),
            Constraint::Length(3),
        ])
        .split(f.area());

    let sync_span = if syncing_live {
        Span::styled(
            " ⏳ 正在同步在线 /models 列表... ",
            Style::default().fg(Color::Yellow),
        )
    } else {
        Span::styled(" ✓ 模型目录已就绪 ", Style::default().fg(Color::Green))
    };

    let title_disp = if raw_small_model.trim().is_empty() {
        format!("{active_title_spec} (跟随主模型)")
    } else {
        active_title_spec.to_owned()
    };

    let header = Line::from(vec![
        Span::styled(
            " termbrief 模型选择 ",
            Style::default()
                .fg(Color::Black)
                .bg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw(" 主模型: "),
        Span::styled(
            active_sum_spec.to_owned(),
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw(" │ 标题模型: "),
        Span::styled(title_disp, Style::default().fg(Color::Yellow)),
        Span::raw(" │"),
        sync_span,
    ]);
    f.render_widget(
        Paragraph::new(header).block(Block::default().borders(Borders::ALL)),
        chunks[0],
    );

    // Search input bar
    let before: String = query.chars().take(query_cursor).collect();
    let cur_ch: String = query
        .chars()
        .nth(query_cursor)
        .map(|c| c.to_string())
        .unwrap_or_else(|| " ".to_owned());
    let after: String = query.chars().skip(query_cursor + 1).collect();
    let search_line = Line::from(vec![
        Span::styled(" 🔍 搜索: ", Style::default().fg(Color::Cyan)),
        Span::styled(before, Style::default().fg(Color::White)),
        Span::styled(cur_ch, Style::default().fg(Color::Black).bg(Color::Cyan)),
        Span::styled(after, Style::default().fg(Color::White)),
        if query.is_empty() {
            Span::styled(
                "  (输入关键字模糊筛选，或直接输入 provider/model)",
                Style::default().fg(Color::DarkGray),
            )
        } else {
            Span::raw("")
        },
    ]);
    f.render_widget(
        Paragraph::new(search_line).block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::Cyan)),
        ),
        chunks[1],
    );

    let mut items: Vec<ListItem<'_>> = Vec::with_capacity(filtered.len() + 1);
    for (row_idx, &choice_idx) in filtered.iter().enumerate() {
        let c = &choices[choice_idx];
        let active = row_idx == selected_pos;
        let dot = if c.connected { "●" } else { "○" };
        let dot_color = if c.connected {
            Color::Green
        } else {
            Color::DarkGray
        };

        let mut tags = Vec::new();
        if c.full_spec == active_sum_spec {
            tags.push("[当前主模型]");
        }
        if !raw_small_model.trim().is_empty() && c.full_spec == active_title_spec {
            tags.push("[当前标题模型]");
        }
        if c.from_live_api {
            tags.push("[在线探测]");
        }
        let tag_str = if tags.is_empty() {
            String::new()
        } else {
            format!("  {}", tags.join(" "))
        };

        if active {
            items.push(ListItem::new(Line::from(Span::styled(
                format!(
                    "▸ {dot} {:<38} {}{tag_str}",
                    c.full_spec,
                    pad_display_width(&c.provider_name, 24)
                ),
                Style::default()
                    .fg(Color::Black)
                    .bg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ))));
        } else {
            items.push(ListItem::new(Line::from(vec![
                Span::raw("  "),
                Span::styled(format!("{dot} "), Style::default().fg(dot_color)),
                Span::styled(
                    format!("{:<38} ", c.full_spec),
                    Style::default().fg(if c.connected {
                        Color::White
                    } else {
                        Color::Gray
                    }),
                ),
                Span::styled(
                    pad_display_width(&c.provider_name, 24),
                    Style::default().fg(Color::DarkGray),
                ),
                Span::styled(tag_str, Style::default().fg(Color::Yellow)),
            ])));
        }
    }

    if let Some(custom_spec) = custom_spec_candidate {
        let active = selected_pos == filtered.len();
        let text = format!("+ 直接使用输入的模型标识: {custom_spec}");
        if active {
            items.push(ListItem::new(Line::from(Span::styled(
                format!("▸ {text}"),
                Style::default()
                    .fg(Color::Black)
                    .bg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ))));
        } else {
            items.push(ListItem::new(Line::from(Span::styled(
                format!("  {text}"),
                Style::default().fg(Color::Green),
            ))));
        }
    }

    if items.is_empty() {
        items.push(ListItem::new(
            "  (无匹配模型 — 可按 `provider/model` 格式直接输入任意模型 ID)",
        ));
    }

    let mut list_state = ListState::default();
    if !items.is_empty() {
        list_state.select(Some(selected_pos.min(items.len() - 1)));
    }
    let list_block = Block::default()
        .title(" 可选模型列表 (● 已就绪服务商优先置顶) ")
        .borders(Borders::ALL);
    f.render_stateful_widget(
        List::new(items).block(list_block),
        chunks[2],
        &mut list_state,
    );

    let footer_line = if let Some((msg, is_err)) = banner {
        Line::from(Span::styled(
            format!(" {msg}"),
            Style::default().fg(if *is_err { Color::Red } else { Color::Green }),
        ))
    } else {
        Line::from(vec![
            Span::styled(
                " [Enter] ",
                Style::default()
                    .fg(Color::Green)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw("设为主模型并退出  "),
            Span::styled("[Tab/Ctrl+T] ", Style::default().fg(Color::Cyan)),
            Span::raw("设为轻量标题模型  "),
            Span::styled("[Ctrl+R] ", Style::default().fg(Color::Cyan)),
            Span::raw("标题跟随主模型  "),
            Span::styled("[Esc] ", Style::default().fg(Color::Yellow)),
            Span::raw("退出"),
        ])
    };
    f.render_widget(
        Paragraph::new(footer_line).block(Block::default().borders(Borders::ALL)),
        chunks[3],
    );
}

#[derive(Debug, Clone)]
enum AuthWizardStage {
    SelectProvider,
    EnterKey {
        provider: ProviderDescriptor,
        has_existing: bool,
        key_buf: String,
        cursor: usize,
        reveal: bool,
        error: Option<String>,
    },
    AddCustomProvider {
        field: usize, // 0 = id, 1 = name, 2 = api, 3 = base_url, 4 = key
        id: String,
        name: String,
        api: ProviderApi,
        base_url: String,
        key: String,
        reveal: bool,
        error: Option<String>,
    },
}

/// Interactive provider onboarding wizard (`tbrief auth` / `tbrief connect`).
pub async fn run_auth_wizard(paths: &AppPaths, preselected_provider: Option<&str>) -> Result<()> {
    // SAFETY: `STDOUT_FILENO` is a valid descriptor; `isatty` has no preconditions.
    if unsafe { libc::isatty(libc::STDOUT_FILENO) } != 1 {
        anyhow::bail!(
            "交互式授权向导需在终端 TTY 中运行；非交互环境请使用 `tbrief auth login <provider> --key-stdin`。"
        );
    }

    let mut cfg = Config::load_file_only(&paths.config_file)?;
    let mut auth = AuthStore::load(&paths.auth_file)?;

    let mut search = String::new();
    let mut search_cursor = 0usize;
    let mut selected_idx = 0usize;
    let mut stage = AuthWizardStage::SelectProvider;
    let mut banner: Option<(String, bool)> = None;
    let mut completion_note: Option<String> = None;

    if let Some(pre_id) = preselected_provider {
        if let Some(desc) = resolve_provider(pre_id, &cfg.providers) {
            let has_existing = auth.has_api_key(&desc.id);
            stage = AuthWizardStage::EnterKey {
                provider: desc,
                has_existing,
                key_buf: String::new(),
                cursor: 0,
                reveal: false,
                error: None,
            };
        } else {
            anyhow::bail!(
                "未找到服务商 '{}' (可运行无参数 `tbrief auth` 选择内置服务商或新增自定义服务商)",
                pre_id
            );
        }
    }

    let prev_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = disable_raw_mode();
        let _ = execute!(io::stdout(), LeaveAlternateScreen);
        prev_hook(info);
    }));

    let guard = PickerTerminalGuard::enter()?;
    let backend = CrosstermBackend::new(io::stdout());
    let mut terminal = Terminal::new(backend)?;
    terminal.clear()?;

    loop {
        let providers = resolve_all_providers(&cfg.providers);
        let filtered_providers: Vec<usize> = providers
            .iter()
            .enumerate()
            .filter_map(|(i, p)| {
                let target = format!("{} {} {}", p.id, p.name, p.base_url);
                fuzzy_match_score(&target, &search).map(|_| i)
            })
            .collect();
        // Last item in SelectProvider is `+ 新增自定义服务商`
        let total_items = filtered_providers.len() + 1;
        if selected_idx >= total_items {
            selected_idx = total_items.saturating_sub(1);
        }

        terminal.draw(|f| {
            draw_auth_wizard_ui(
                f,
                &providers,
                &filtered_providers,
                &auth,
                &search,
                search_cursor,
                selected_idx,
                &stage,
                banner.as_ref(),
            );
        })?;

        if event::poll(Duration::from_millis(50))? {
            if let Event::Key(key) = event::read()? {
                if key.kind != KeyEventKind::Press {
                    continue;
                }
                if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
                    break;
                }

                match &mut stage {
                    AuthWizardStage::SelectProvider => {
                        if key.code == KeyCode::Esc {
                            break;
                        }
                        if key.modifiers.contains(KeyModifiers::CONTROL)
                            && key.code == KeyCode::Char('d')
                            && selected_idx < filtered_providers.len()
                        {
                            let prov = &providers[filtered_providers[selected_idx]];
                            if auth.remove(&prov.id) {
                                auth.save(&paths.auth_file)?;
                                notify_daemon_reload(paths).await;
                                banner = Some((
                                    format!("✓ 已从 auth.json 移除 {} 的密钥", prov.name),
                                    false,
                                ));
                            } else {
                                banner = Some((
                                    format!("{} 在 auth.json 中无已保存密钥", prov.name),
                                    true,
                                ));
                            }
                            continue;
                        }

                        match key.code {
                            KeyCode::Down => {
                                selected_idx = (selected_idx + 1) % total_items;
                            }
                            KeyCode::Up => {
                                selected_idx = (selected_idx + total_items - 1) % total_items;
                            }
                            KeyCode::Enter => {
                                if selected_idx < filtered_providers.len() {
                                    let prov = providers[filtered_providers[selected_idx]].clone();
                                    if prov.keyless_local {
                                        // Local provider (e.g. Ollama / LM Studio): auto-discover models & set default
                                        let discovered = fetch_provider_models(
                                            &prov,
                                            None,
                                            Duration::from_millis(800),
                                        )
                                        .await
                                        .ok()
                                        .filter(|m| !m.is_empty());
                                        let chosen_model = discovered
                                            .as_ref()
                                            .and_then(|v| v.first().cloned())
                                            .or_else(|| prov.default_model.clone())
                                            .unwrap_or_else(|| "local-model".to_owned());
                                        let full_spec = format!("{}/{chosen_model}", prov.id);
                                        cfg.llm.model = full_spec.clone();
                                        cfg.save(&paths.config_file)?;
                                        notify_daemon_reload(paths).await;
                                        completion_note = Some(format!(
                                            "✓ 已启用本地服务商 {}，当前主模型设为 `{full_spec}` (运行 `tbrief model` 可随时切换其他本地模型)",
                                            prov.name
                                        ));
                                        break;
                                    }
                                    let has_existing = auth.has_api_key(&prov.id);
                                    stage = AuthWizardStage::EnterKey {
                                        provider: prov,
                                        has_existing,
                                        key_buf: String::new(),
                                        cursor: 0,
                                        reveal: false,
                                        error: None,
                                    };
                                } else {
                                    stage = AuthWizardStage::AddCustomProvider {
                                        field: 0,
                                        id: String::new(),
                                        name: String::new(),
                                        api: ProviderApi::OpenaiCompatible,
                                        base_url: String::new(),
                                        key: String::new(),
                                        reveal: false,
                                        error: None,
                                    };
                                }
                            }
                            KeyCode::Left => {
                                search_cursor = search_cursor.saturating_sub(1);
                            }
                            KeyCode::Right => {
                                let len = search.chars().count();
                                if search_cursor < len {
                                    search_cursor += 1;
                                }
                            }
                            KeyCode::Backspace => {
                                backspace_at(&mut search, &mut search_cursor);
                                selected_idx = 0;
                            }
                            KeyCode::Delete => {
                                delete_at(&mut search, search_cursor);
                                selected_idx = 0;
                            }
                            KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                                insert_char_at(&mut search, &mut search_cursor, c);
                                selected_idx = 0;
                            }
                            _ => {}
                        }
                    }
                    AuthWizardStage::EnterKey {
                        provider,
                        has_existing,
                        key_buf,
                        cursor,
                        reveal,
                        error,
                    } => {
                        if key.modifiers.contains(KeyModifiers::CONTROL)
                            && key.code == KeyCode::Char('r')
                        {
                            if !key_buf.is_empty() {
                                *reveal = !*reveal;
                            } else {
                                *reveal = false;
                            }
                            continue;
                        }
                        if key.modifiers.contains(KeyModifiers::CONTROL)
                            && key.code == KeyCode::Char('d')
                            && *has_existing
                        {
                            let pid = provider.id.clone();
                            let pname = provider.name.clone();
                            key_buf.clear();
                            if auth.remove(&pid) {
                                auth.save(&paths.auth_file)?;
                                notify_daemon_reload(paths).await;
                            }
                            if preselected_provider.is_some() {
                                completion_note =
                                    Some(format!("✓ 已从 auth.json 移除 {pname} 的密钥。"));
                                break;
                            }
                            banner = Some((format!("✓ 已从 auth.json 移除 {pname} 的密钥"), false));
                            stage = AuthWizardStage::SelectProvider;
                            continue;
                        }
                        match key.code {
                            KeyCode::Esc => {
                                key_buf.clear();
                                if preselected_provider.is_some() {
                                    break;
                                }
                                stage = AuthWizardStage::SelectProvider;
                            }
                            KeyCode::Enter => {
                                let mut trimmed = key_buf.trim().to_owned();
                                if trimmed.is_empty() {
                                    let msg = if *has_existing {
                                        "请输入新 API Key 覆盖保存（按 Esc 取消，或按 Ctrl+D 清除已存密钥）"
                                    } else {
                                        "API Key 不能为空 (按 Esc 取消)"
                                    };
                                    *error = Some(msg.to_owned());
                                    continue;
                                }
                                let pid = provider.id.clone();
                                let pname = provider.name.clone();
                                let def_model = provider.default_model.clone();
                                auth.set_api_key(&pid, &trimmed);
                                trimmed.clear();
                                key_buf.clear();
                                auth.save(&paths.auth_file)?;

                                // If current configured model is missing credentials, switch or auto-enable seamlessly!
                                let mut auto_switched_note = String::new();
                                if !cfg.llm.model.trim().is_empty() {
                                    if let Ok((sum_t, _)) = resolve_active_targets(
                                        &cfg.llm.model,
                                        &cfg.llm.small_model,
                                        &cfg.providers,
                                        &auth,
                                    ) {
                                        if !sum_t.is_ready() {
                                            if let Some(ref dm) = def_model {
                                                let new_spec = format!("{pid}/{dm}");
                                                cfg.llm.model = new_spec.clone();
                                                let _ = cfg.save(&paths.config_file);
                                                auto_switched_note =
                                                    format!("，并已切换默认模型为 `{new_spec}`");
                                            }
                                        }
                                    }
                                }

                                notify_daemon_reload(paths).await;
                                let (eff_sum, _) = resolve_active_targets(
                                    &cfg.llm.model,
                                    &cfg.llm.small_model,
                                    &cfg.providers,
                                    &auth,
                                )?;
                                completion_note = Some(format!(
                                    "✓ 已保存 {pname} 凭证至 {}{auto_switched_note}。\n  当前生效主模型: `{}` (运行 `tbrief model` 可搜索切换其他模型)",
                                    paths.auth_file.display(),
                                    eff_sum.full_spec()
                                ));
                                break;
                            }
                            KeyCode::Left => *cursor = cursor.saturating_sub(1),
                            KeyCode::Right => {
                                let len = key_buf.chars().count();
                                if *cursor < len {
                                    *cursor += 1;
                                }
                            }
                            KeyCode::Home => *cursor = 0,
                            KeyCode::End => *cursor = key_buf.chars().count(),
                            KeyCode::Backspace => {
                                *error = None;
                                backspace_at(key_buf, cursor);
                                if key_buf.is_empty() {
                                    *reveal = false;
                                }
                            }
                            KeyCode::Delete => {
                                *error = None;
                                delete_at(key_buf, *cursor);
                                if key_buf.is_empty() {
                                    *reveal = false;
                                }
                            }
                            KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                                *error = None;
                                insert_char_at(key_buf, cursor, c);
                            }
                            _ => {}
                        }
                    }
                    AuthWizardStage::AddCustomProvider {
                        field,
                        id,
                        name,
                        api,
                        base_url,
                        key: key_buf,
                        reveal,
                        error,
                    } => {
                        if key.modifiers.contains(KeyModifiers::CONTROL)
                            && key.code == KeyCode::Char('r')
                        {
                            if !key_buf.is_empty() {
                                *reveal = !*reveal;
                            } else {
                                *reveal = false;
                            }
                            continue;
                        }
                        match key.code {
                            KeyCode::Esc => {
                                key_buf.clear();
                                stage = AuthWizardStage::SelectProvider;
                            }
                            KeyCode::Tab | KeyCode::Down => {
                                *field = (*field + 1) % 5;
                            }
                            KeyCode::BackTab | KeyCode::Up => {
                                *field = (*field + 4) % 5;
                            }
                            KeyCode::Left | KeyCode::Right | KeyCode::Char(' ') if *field == 2 => {
                                *api = api.toggle();
                            }
                            KeyCode::Enter => {
                                let clean_id = id.trim().to_ascii_lowercase();
                                let clean_url = base_url.trim().to_owned();
                                if clean_id.is_empty()
                                    || clean_id.contains('/')
                                    || clean_id.contains(' ')
                                {
                                    *error = Some(
                                        "服务商 ID 不能为空且不能含空格或 '/' (例如 oneapi)"
                                            .to_owned(),
                                    );
                                    continue;
                                }
                                if !clean_url.starts_with("http://")
                                    && !clean_url.starts_with("https://")
                                {
                                    *error =
                                        Some("Base URL 必须以 http:// 或 https:// 开头".to_owned());
                                    continue;
                                }

                                let custom_entry = CustomProviderConfig {
                                    name: if name.trim().is_empty() {
                                        None
                                    } else {
                                        Some(name.trim().to_owned())
                                    },
                                    api: *api,
                                    base_url: clean_url,
                                    env: Vec::new(),
                                    models: Vec::new(),
                                    extra_headers: BTreeMap::new(),
                                };
                                cfg.providers.insert(clean_id.clone(), custom_entry);

                                let mut trimmed_key = key_buf.trim().to_owned();
                                if !trimmed_key.is_empty() {
                                    auth.set_api_key(&clean_id, &trimmed_key);
                                    auth.save(&paths.auth_file)?;
                                }

                                // Probe `/models` to pre-populate model list if reachable
                                if let Some(desc) = resolve_provider(&clean_id, &cfg.providers) {
                                    if let Ok(live_models) = fetch_provider_models(
                                        &desc,
                                        if trimmed_key.is_empty() {
                                            None
                                        } else {
                                            Some(trimmed_key.as_str())
                                        },
                                        Duration::from_millis(2500),
                                    )
                                    .await
                                    {
                                        if let Some(first) = live_models.first().cloned() {
                                            if let Some(entry) = cfg.providers.get_mut(&clean_id) {
                                                entry.models =
                                                    live_models.into_iter().take(20).collect();
                                            }
                                            if cfg.llm.model.trim().is_empty() {
                                                cfg.llm.model = format!("{clean_id}/{first}");
                                            }
                                        }
                                    }
                                }
                                trimmed_key.clear();
                                key_buf.clear();

                                cfg.save(&paths.config_file)?;
                                notify_daemon_reload(paths).await;
                                completion_note = Some(format!(
                                    "✓ 已添加自定义服务商 `{clean_id}`！现在可运行 `tbrief model` 选择该网关下的模型。"
                                ));
                                break;
                            }
                            KeyCode::Backspace => {
                                *error = None;
                                match *field {
                                    0 => {
                                        id.pop();
                                    }
                                    1 => {
                                        name.pop();
                                    }
                                    3 => {
                                        base_url.pop();
                                    }
                                    4 => {
                                        key_buf.pop();
                                        if key_buf.is_empty() {
                                            *reveal = false;
                                        }
                                    }
                                    _ => {}
                                }
                            }
                            KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                                *error = None;
                                match *field {
                                    0 => id.push(c),
                                    1 => name.push(c),
                                    3 => base_url.push(c),
                                    4 => key_buf.push(c),
                                    _ => {}
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
        }
    }

    drop(guard);
    if let Some(note) = completion_note {
        println!("{note}");
    }
    Ok(())
}

#[expect(
    clippy::too_many_arguments,
    reason = "UI render function renders immutable wizard state directly"
)]
fn draw_auth_wizard_ui(
    f: &mut Frame<'_>,
    providers: &[ProviderDescriptor],
    filtered: &[usize],
    auth: &AuthStore,
    search: &str,
    search_cursor: usize,
    selected_idx: usize,
    stage: &AuthWizardStage,
    banner: Option<&(String, bool)>,
) {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3),
            Constraint::Length(3),
            Constraint::Min(10),
            Constraint::Length(3),
        ])
        .split(f.area());

    let connected_count = providers
        .iter()
        .filter(|p| {
            let (_, src) = resolve_provider_credential(p, auth, false);
            if p.is_builtin && p.keyless_local {
                auth.has_api_key(&p.id)
            } else {
                src.is_ready()
            }
        })
        .count();

    let header = Line::from(vec![
        Span::styled(
            " termbrief 服务商连接向导 ",
            Style::default()
                .fg(Color::Black)
                .bg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw(format!(
            " 已配置凭证服务商: {connected_count} 个 │ 密钥独立保存于 ~/.local/share/termbrief/auth.json (0600)"
        )),
    ]);
    f.render_widget(
        Paragraph::new(header).block(Block::default().borders(Borders::ALL)),
        chunks[0],
    );

    let before: String = search.chars().take(search_cursor).collect();
    let cur_ch: String = search
        .chars()
        .nth(search_cursor)
        .map(|c| c.to_string())
        .unwrap_or_else(|| " ".to_owned());
    let after: String = search.chars().skip(search_cursor + 1).collect();
    let search_line = Line::from(vec![
        Span::styled(" 🔍 筛选服务商: ", Style::default().fg(Color::Cyan)),
        Span::styled(before, Style::default().fg(Color::White)),
        Span::styled(cur_ch, Style::default().fg(Color::Black).bg(Color::Cyan)),
        Span::styled(after, Style::default().fg(Color::White)),
    ]);
    f.render_widget(
        Paragraph::new(search_line).block(Block::default().borders(Borders::ALL)),
        chunks[1],
    );

    let mut items: Vec<ListItem<'_>> = Vec::with_capacity(filtered.len() + 1);
    for (row_idx, &prov_idx) in filtered.iter().enumerate() {
        let p = &providers[prov_idx];
        let active = row_idx == selected_idx;
        let (_, src) = resolve_provider_credential(p, auth, false);
        let status_text = match &src {
            CredentialSource::AuthFile => "✓ auth.json (已配置)".to_owned(),
            CredentialSource::EnvVar(v) => format!("✓ 环境变量 (${v})"),
            CredentialSource::LocalKeyless => "⚡ 本地免密接口 (回车一键探测启用)".to_owned(),
            CredentialSource::Missing {
                suggested_env: Some(ev),
            } => format!("未连接 (支持 ${ev} 或直绑密钥)"),
            CredentialSource::Missing {
                suggested_env: None,
            } => "未连接".to_owned(),
        };

        if active {
            items.push(ListItem::new(Line::from(Span::styled(
                format!(
                    "▸ {:<14} {} {}",
                    p.id,
                    pad_display_width(&p.name, 26),
                    status_text
                ),
                Style::default()
                    .fg(Color::Black)
                    .bg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ))));
        } else {
            let status_color = match src {
                CredentialSource::AuthFile | CredentialSource::EnvVar(_) => Color::Green,
                CredentialSource::LocalKeyless => Color::Cyan,
                CredentialSource::Missing { .. } => Color::DarkGray,
            };
            items.push(ListItem::new(Line::from(vec![
                Span::raw("  "),
                Span::styled(format!("{:<14} ", p.id), Style::default().fg(Color::Yellow)),
                Span::styled(
                    format!("{} ", pad_display_width(&p.name, 26)),
                    Style::default().fg(Color::White),
                ),
                Span::styled(status_text, Style::default().fg(status_color)),
            ])));
        }
    }

    // Final row: Add Custom Provider
    {
        let active = selected_idx == filtered.len();
        let label = "+ 新增自定义服务商 (OpenAI 兼容网关 / OneAPI / vLLM / Anthropic 代理)";
        if active {
            items.push(ListItem::new(Line::from(Span::styled(
                format!("▸ {label}"),
                Style::default()
                    .fg(Color::Black)
                    .bg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ))));
        } else {
            items.push(ListItem::new(Line::from(Span::styled(
                format!("  {label}"),
                Style::default()
                    .fg(Color::Green)
                    .add_modifier(Modifier::BOLD),
            ))));
        }
    }

    let mut list_state = ListState::default();
    list_state.select(Some(selected_idx.min(items.len() - 1)));
    f.render_stateful_widget(
        List::new(items).block(
            Block::default()
                .title(" 选择服务商 ")
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::Cyan)),
        ),
        chunks[2],
        &mut list_state,
    );

    let footer = if let Some((msg, is_err)) = banner {
        Line::from(Span::styled(
            format!(" {msg}"),
            Style::default().fg(if *is_err { Color::Red } else { Color::Green }),
        ))
    } else {
        Line::from(vec![
            Span::styled(
                " [Enter] ",
                Style::default()
                    .fg(Color::Green)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw("配置/绑定密钥  "),
            Span::styled("[Ctrl+D] ", Style::default().fg(Color::Red)),
            Span::raw("清除已存密钥  "),
            Span::styled("[Esc] ", Style::default().fg(Color::Yellow)),
            Span::raw("退出"),
        ])
    };
    f.render_widget(
        Paragraph::new(footer).block(Block::default().borders(Borders::ALL)),
        chunks[3],
    );

    match stage {
        AuthWizardStage::SelectProvider => {}
        AuthWizardStage::EnterKey {
            provider,
            has_existing,
            key_buf,
            cursor,
            reveal,
            error,
        } => {
            let height = if *has_existing { 12 } else { 11 };
            let area = modal_rect(72, height, f.area());
            f.render_widget(Clear, area);

            let mut lines = vec![Line::from(Span::styled(
                format!(
                    "  接口地址: {} ({})",
                    provider.base_url,
                    provider.api.label()
                ),
                Style::default().fg(Color::Gray),
            ))];

            if *has_existing {
                lines.push(Line::from(Span::styled(
                    "  已存凭证: ✓ 已配置（已锁定不可查看；输入新密钥回车覆盖，Ctrl+D 清除）",
                    Style::default().fg(Color::Green),
                )));
            }

            lines.push(Line::from(""));

            if key_buf.is_empty() {
                let placeholder = if *has_existing {
                    " (输入新 API Key 以覆盖已保存密钥)"
                } else {
                    " (粘贴或输入 API Key)"
                };
                lines.push(Line::from(vec![
                    Span::styled("  API Key: ", Style::default().fg(Color::Cyan)),
                    Span::styled(" ", Style::default().fg(Color::Black).bg(Color::Cyan)),
                    Span::styled(placeholder, Style::default().fg(Color::DarkGray)),
                ]));
            } else {
                let shown = if *reveal {
                    key_buf.clone()
                } else {
                    "•".repeat(key_buf.chars().count())
                };
                let b: String = shown.chars().take(*cursor).collect();
                let c: String = shown
                    .chars()
                    .nth(*cursor)
                    .map(|ch| ch.to_string())
                    .unwrap_or_else(|| " ".to_owned());
                let a: String = shown.chars().skip(*cursor + 1).collect();
                lines.push(Line::from(vec![
                    Span::styled("  API Key: ", Style::default().fg(Color::Cyan)),
                    Span::styled(b, Style::default().fg(Color::White)),
                    Span::styled(c, Style::default().fg(Color::Black).bg(Color::Cyan)),
                    Span::styled(a, Style::default().fg(Color::White)),
                ]));
            }

            lines.push(Line::from(""));

            if let Some(err) = error {
                lines.push(Line::from(Span::styled(
                    format!("  ✗ {err}"),
                    Style::default().fg(Color::Red),
                )));
            } else if !key_buf.is_empty() {
                lines.push(Line::from(Span::styled(
                    "  [Enter] 保存至 auth.json (0600)  [Ctrl+R] 核对当前输入  [Esc] 返回",
                    Style::default().fg(Color::DarkGray),
                )));
            } else if *has_existing {
                lines.push(Line::from(Span::styled(
                    "  [输入新密钥后回车] 覆盖已存密钥  [Ctrl+D] 清除已存密钥  [Esc] 返回",
                    Style::default().fg(Color::DarkGray),
                )));
            } else {
                lines.push(Line::from(Span::styled(
                    "  [输入密钥后回车] 保存至 auth.json (0600)  [Esc] 返回",
                    Style::default().fg(Color::DarkGray),
                )));
            }
            f.render_widget(
                Paragraph::new(lines).block(
                    Block::default()
                        .title(format!(" 绑定凭证: {} ({}) ", provider.name, provider.id))
                        .borders(Borders::ALL)
                        .border_style(Style::default().fg(Color::Cyan)),
                ),
                area,
            );
        }
        AuthWizardStage::AddCustomProvider {
            field,
            id,
            name,
            api,
            base_url,
            key,
            reveal,
            error,
        } => {
            let area = modal_rect(74, 15, f.area());
            f.render_widget(Clear, area);
            let shown_key = if *reveal {
                key.clone()
            } else {
                "•".repeat(key.chars().count())
            };
            let row = |idx: usize, label: &str, val: &str, placeholder: &str| {
                let focused = *field == idx;
                let st = if focused {
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(Color::White)
                };
                let disp = if val.is_empty() && !focused {
                    Span::styled(placeholder.to_owned(), Style::default().fg(Color::DarkGray))
                } else {
                    Span::styled(val.to_owned(), st)
                };
                Line::from(vec![
                    Span::styled(
                        format!(" {} {:<18}: ", if focused { "▸" } else { " " }, label),
                        st,
                    ),
                    disp,
                    if focused && idx != 2 {
                        Span::styled("█", Style::default().fg(Color::Cyan))
                    } else {
                        Span::raw("")
                    },
                ])
            };

            let api_disp = format!("◀ {} ▶", api.label());
            let mut lines = vec![
                Line::from(""),
                row(0, "服务商 ID", id, "例如 oneapi / vllm (必填)"),
                row(1, "显示名称", name, "例如 公司内网网关 (可选)"),
                row(2, "接口协议", &api_disp, ""),
                row(3, "Base URL", base_url, "例如 https://api.example.com/v1"),
                row(4, "API Key", &shown_key, "本地免密服务可留空"),
                Line::from(""),
            ];
            if let Some(err) = error {
                lines.push(Line::from(Span::styled(
                    format!("  ✗ {err}"),
                    Style::default().fg(Color::Red),
                )));
            } else if !key.is_empty() {
                lines.push(Line::from(Span::styled(
                    "  [Tab/↑↓] 切换字段  [←/→] 切换协议  [Ctrl+R] 核对当前输入  [Enter] 保存并探测模型  [Esc] 取消",
                    Style::default().fg(Color::DarkGray),
                )));
            } else {
                lines.push(Line::from(Span::styled(
                    "  [Tab/↑↓] 切换字段  [←/→] 切换协议  [Enter] 保存并探测模型  [Esc] 取消",
                    Style::default().fg(Color::DarkGray),
                )));
            }
            f.render_widget(
                Paragraph::new(lines).block(
                    Block::default()
                        .title(" 新增自定义服务商 ")
                        .borders(Borders::ALL)
                        .border_style(Style::default().fg(Color::Cyan)),
                ),
                area,
            );
        }
    }
}

fn modal_rect(percent_x: u16, height: u16, r: Rect) -> Rect {
    let vert = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Min(1),
            Constraint::Length(height.min(r.height)),
            Constraint::Min(1),
        ])
        .split(r);
    Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage((100 - percent_x) / 2),
            Constraint::Percentage(percent_x),
            Constraint::Percentage((100 - percent_x) / 2),
        ])
        .split(vert[1])[1]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_fuzzy_match_score_substring_and_subsequence() {
        assert!(fuzzy_match_score("deepseek/deepseek-chat", "dschat").is_some());
        assert!(fuzzy_match_score("anthropic/claude-sonnet-4-5", "anth sonnet").is_some());
        assert!(fuzzy_match_score("openai/gpt-4o-mini", "claude").is_none());

        // Exact substring ranks higher than scattered subsequence
        let exact = fuzzy_match_score("deepseek/deepseek-chat", "deepseek").unwrap();
        let subseq = fuzzy_match_score("dashscope/qwen-plus", "dsp").unwrap();
        assert!(exact > subseq);
    }
}
