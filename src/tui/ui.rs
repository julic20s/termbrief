use crate::llm::providers::{
    pad_display_width, resolve_provider_credential, CredentialSource, ModelSpec,
};
use crate::memory::SessionStatus;
use crate::terminal::format_window_title;
use crate::tui::state::{
    ActiveTab, ModalState, ProbeStatus, RedactionListKind, RedactionPane, TuiState,
};
use ratatui::{
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Clear, List, ListItem, ListState, Paragraph, Tabs, Wrap},
    Frame,
};

pub fn draw(f: &mut Frame<'_>, state: &TuiState) {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3), // Top header + daemon status
            Constraint::Length(3), // Tab bar
            Constraint::Min(12),   // Main content area
            Constraint::Length(3), // Bottom status banner / keybinding hints
        ])
        .split(f.area());

    draw_header(f, state, chunks[0]);
    draw_tabs(f, state, chunks[1]);

    match state.tab {
        ActiveTab::Llm => draw_llm_tab(f, state, chunks[2]),
        ActiveTab::Capture => draw_capture_tab(f, state, chunks[2]),
        ActiveTab::Title => draw_title_tab(f, state, chunks[2]),
        ActiveTab::Redaction => draw_redaction_tab(f, state, chunks[2]),
        ActiveTab::Sandbox => draw_sandbox_tab(f, state, chunks[2]),
    }

    draw_footer(f, state, chunks[3]);

    match &state.modal {
        ModalState::None => {}
        ModalState::EditText {
            title,
            buf,
            cursor,
            error,
            ..
        } => draw_text_modal(f, title, buf, *cursor, error.as_deref()),
        ModalState::ConnectProvider {
            search,
            cursor,
            selected,
        } => draw_connect_provider_modal(f, state, search, *cursor, *selected),
        ModalState::EnterProviderKey {
            provider,
            has_existing,
            buf,
            cursor,
            reveal,
            error,
        } => draw_enter_provider_key_modal(
            f,
            provider,
            *has_existing,
            buf,
            *cursor,
            *reveal,
            error.as_deref(),
        ),
        ModalState::AddCustomProvider {
            field,
            id,
            name,
            api,
            base_url,
            key,
            reveal,
            error,
        } => draw_add_custom_provider_modal(
            f,
            *field,
            id,
            name,
            *api,
            base_url,
            key,
            *reveal,
            error.as_deref(),
        ),
        ModalState::SelectModel {
            for_small,
            query,
            cursor,
            selected,
            error,
        } => draw_select_model_modal(
            f,
            state,
            *for_small,
            query,
            *cursor,
            *selected,
            error.as_deref(),
        ),
        ModalState::EditCustomRule {
            index,
            field,
            name,
            pattern,
            placeholder,
            error,
        } => draw_custom_rule_modal(
            f,
            index.is_some(),
            *field,
            name,
            pattern,
            placeholder,
            error.as_deref(),
        ),
        ModalState::ConfirmQuit => draw_confirm_quit_modal(f),
    }
}

fn draw_header(f: &mut Frame<'_>, state: &TuiState, area: Rect) {
    let dirty_span = if state.is_dirty() {
        Span::styled(
            " [未保存修改 *] ",
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        )
    } else {
        Span::styled(" [已同步] ", Style::default().fg(Color::Green))
    };

    let daemon_span = if state.daemon.online {
        if state.daemon.last_config_error.is_some() {
            Span::styled(
                format!(
                    " ● tbriefd PID {} (热加载告警!) ",
                    state.daemon.pid.unwrap_or(0)
                ),
                Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
            )
        } else {
            Span::styled(
                format!(
                    " ● tbriefd 运行中 (PID {}, Gen #{}) ",
                    state.daemon.pid.unwrap_or(0),
                    state.daemon.config_generation
                ),
                Style::default().fg(Color::Cyan),
            )
        }
    } else {
        Span::styled(
            " ○ tbriefd 未启动 (保存或执行命令时将自动唤醒) ",
            Style::default().fg(Color::DarkGray),
        )
    };

    let line = Line::from(vec![
        Span::styled(
            " termbrief 配置中心 ",
            Style::default()
                .fg(Color::Black)
                .bg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw(" "),
        Span::styled(
            state.config_path.display().to_string(),
            Style::default().fg(Color::Gray),
        ),
        dirty_span,
        Span::raw("│"),
        daemon_span,
    ]);

    let block = Block::default().borders(Borders::ALL);
    f.render_widget(Paragraph::new(line).block(block), area);
}

fn draw_tabs(f: &mut Frame<'_>, state: &TuiState, area: Rect) {
    let titles: Vec<Line<'_>> = ActiveTab::ALL
        .iter()
        .map(|t| Line::from(t.title()))
        .collect();
    let tabs = Tabs::new(titles)
        .block(Block::default().borders(Borders::ALL))
        .select(state.tab.index())
        .style(Style::default().fg(Color::White))
        .highlight_style(
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD | Modifier::UNDERLINED),
        );
    f.render_widget(tabs, area);
}

fn draw_llm_tab(f: &mut Frame<'_>, state: &TuiState, area: Rect) {
    let cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(58), Constraint::Percentage(42)])
        .split(area);

    let providers = state.all_providers();
    let ready_providers: Vec<String> = providers
        .iter()
        .filter_map(|p| {
            let (_, src) = resolve_provider_credential(p, &state.auth, false);
            let is_ready = if p.is_builtin && p.keyless_local {
                state.auth.has_api_key(&p.id) || state.draft.providers.contains_key(&p.id)
            } else {
                src.is_ready()
            };
            if is_ready {
                Some(p.id.clone())
            } else {
                None
            }
        })
        .collect();

    let resolved = state.resolved_targets();
    let primary_disp = if state.draft.llm.model.trim().is_empty() {
        if let Some((ref sum_t, _)) = resolved {
            format!("(自动: {})", sum_t.full_spec())
        } else {
            "(自动匹配)".to_string()
        }
    } else {
        state.draft.llm.model.clone()
    };

    let small_disp = if state.draft.llm.small_model.trim().is_empty() {
        if let Some((_, ref title_t)) = resolved {
            format!("(跟随: {})", title_t.full_spec())
        } else {
            "(跟随主模型)".to_string()
        }
    } else {
        state.draft.llm.small_model.clone()
    };

    let connect_disp = if ready_providers.is_empty() {
        "尚未连接 (回车绑定密钥)".to_string()
    } else {
        format!(
            "已就绪 {} 个 ({})",
            ready_providers.len(),
            ready_providers.join(", ")
        )
    };

    let rows = vec![
        ("连接服务商 / 管理密钥 [c]", connect_disp),
        ("主模型 (llm.model)", primary_disp),
        ("轻量标题模型 (llm.small_model)", small_disp),
        (
            "标题接口关闭思考模式",
            bool_badge(state.draft.llm.disable_title_thinking),
        ),
        (
            "输出语言 (language)",
            format!("◀ {} ▶", state.draft.llm.language),
        ),
        (
            "采样温度 (temperature)",
            format!("{:.2}", state.draft.llm.temperature),
        ),
        (
            "请求超时 (timeout_secs)",
            format!("{} 秒", state.draft.llm.timeout_secs),
        ),
    ];

    render_kv_list(f, " 模型与服务商设置 ", &rows, state.llm_idx, true, cols[0]);

    let (route_line_1, route_line_2, key_status_line) = if let Some((sum_t, title_t)) = resolved {
        let r1 = Line::from(vec![
            Span::styled("总结路由: ", Style::default().fg(Color::Gray)),
            Span::styled(
                sum_t.full_spec(),
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!(" ({})", sum_t.api.as_str()),
                Style::default().fg(Color::DarkGray),
            ),
        ]);
        let r2 = Line::from(vec![
            Span::styled("标题路由: ", Style::default().fg(Color::Gray)),
            Span::styled(title_t.full_spec(), Style::default().fg(Color::Yellow)),
        ]);
        let ks = if sum_t.is_ready() {
            Line::from(Span::styled(
                sum_t.credential_source.badge(),
                Style::default().fg(Color::Green),
            ))
        } else {
            Line::from(Span::styled(
                format!(
                    "⚠ {} — 按 [c] 一键绑定密钥",
                    sum_t.credential_source.badge()
                ),
                Style::default().fg(Color::Yellow),
            ))
        };
        (r1, r2, ks)
    } else {
        (
            Line::from(Span::styled(
                "✗ 当前模型格式无效，请回车重新选择模型",
                Style::default().fg(Color::Red),
            )),
            Line::from(""),
            Line::from(""),
        )
    };

    let probe_line = match &state.probe {
        ProbeStatus::Idle => Line::from(Span::styled(
            "按 [t] 键使用当前配置发起实时连通性测速",
            Style::default().fg(Color::Gray),
        )),
        ProbeStatus::Testing => Line::from(Span::styled(
            "⏳ 正在请求模型接口验证连通性...",
            Style::default().fg(Color::Yellow),
        )),
        ProbeStatus::Success { ms, spec } => Line::from(Span::styled(
            format!("🟢 接口连通正常 ({spec})! 耗时: {ms} ms"),
            Style::default()
                .fg(Color::Green)
                .add_modifier(Modifier::BOLD),
        )),
        ProbeStatus::Failed(err) => Line::from(Span::styled(
            format!("🔴 连接失败: {err}"),
            Style::default().fg(Color::Red),
        )),
    };

    let help = llm_item_help(state);

    let mut right_lines = vec![
        Line::from(Span::styled(
            "生效路由与凭证状态",
            Style::default().add_modifier(Modifier::BOLD),
        )),
        route_line_1,
        route_line_2,
        key_status_line,
        Line::from(""),
        Line::from(Span::styled(
            "在线连通性探测 [快捷键: t]",
            Style::default().add_modifier(Modifier::BOLD),
        )),
        probe_line,
        Line::from(""),
        Line::from(Span::styled(
            "当前项说明",
            Style::default().add_modifier(Modifier::BOLD),
        )),
        format_help_title_line(help.title),
    ];
    for para in help.body.lines() {
        right_lines.push(Line::from(Span::styled(
            para.to_string(),
            Style::default().fg(Color::White),
        )));
    }
    right_lines.push(Line::from(""));
    right_lines.push(Line::from(Span::styled(
        help.hint,
        Style::default().fg(Color::DarkGray),
    )));

    let right_block = Block::default().title(" 诊断与说明 ").borders(Borders::ALL);
    f.render_widget(
        Paragraph::new(right_lines)
            .block(right_block)
            .wrap(Wrap { trim: true }),
        cols[1],
    );
}

fn draw_capture_tab(f: &mut Frame<'_>, state: &TuiState, area: Rect) {
    let cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(58), Constraint::Percentage(42)])
        .split(area);

    let rows = vec![
        (
            "终端采集模式 (capture.mode)",
            format!("◀ {} ▶", state.draft.capture.mode.as_str()),
        ),
        (
            "单命令最大保留行数",
            format!("{} 行", state.draft.capture.max_lines_per_cmd),
        ),
        (
            "慢命令后台轮询间隔",
            format!("{} 秒", state.draft.capture.poll_running_interval_secs),
        ),
        (
            "慢命令轮询退避上限",
            format!("{} 秒", state.draft.capture.poll_max_interval_secs),
        ),
        (
            "画面无变化跳过轮询",
            bool_badge(state.draft.capture.skip_unchanged_poll),
        ),
        (
            "连续命令防抖窗口 (debounce)",
            format!("{} 秒", state.draft.trigger.debounce_secs),
        ),
        (
            "报错非零退出立即触发",
            bool_badge(state.draft.trigger.immediate_on_error),
        ),
        (
            "切换 Git 仓库立即触发",
            bool_badge(state.draft.trigger.immediate_on_repo_change),
        ),
        (
            "自动跳过纯浏览命令 (ls/pwd等)",
            bool_badge(state.draft.trigger.skip_trivial_commands),
        ),
        (
            "L0 原始增量缓冲条数上限",
            format!("{} 条", state.draft.memory.max_l0_events),
        ),
        (
            "L2 阶段里程碑保留上限",
            format!("{} 条", state.draft.memory.max_l2_episodes),
        ),
        (
            "历史会话自动清理天数",
            format!("{} 天", state.draft.memory.retention_days),
        ),
        (
            "守护进程空闲自动退出秒数",
            format!("{} 秒", state.draft.daemon.idle_exit_secs),
        ),
        (
            "守护进程日志级别 (log_level)",
            format!("◀ {} ▶", state.draft.daemon.log_level),
        ),
        (
            "单日志文件轮转上限",
            format!("{} MB", state.draft.daemon.max_log_size_mb),
        ),
    ];

    render_kv_list(
        f,
        " 采集、触发与增量记忆参数 ",
        &rows,
        state.capture_idx,
        true,
        cols[0],
    );

    let help = capture_item_help(state);
    render_item_help_block(f, " 当前项说明 ", &help, cols[1]);
}

fn draw_title_tab(f: &mut Frame<'_>, state: &TuiState, area: Rect) {
    let cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(55), Constraint::Percentage(45)])
        .split(area);

    let rows = vec![
        (
            "启用自动修改窗口标题",
            bool_badge(state.draft.title.enabled),
        ),
        (
            "显示状态图标 (show_status_icon)",
            bool_badge(state.draft.title.show_status_icon),
        ),
        (
            "最大显示宽度 (中文占2宽)",
            format!("{} 列", state.draft.title.max_width),
        ),
        (
            "标题格式模板 (template)",
            state.draft.title.template.clone(),
        ),
        (
            "tmux 标题同步目标",
            format!("◀ {} ▶", state.draft.title.tmux_target.as_str()),
        ),
        (
            "tmux 多分屏聚合策略",
            format!("◀ {} ▶", state.draft.title.tmux_multi_pane.as_str()),
        ),
    ];

    render_kv_list(f, " 窗口标题样式 ", &rows, state.title_idx, true, cols[0]);

    let right_chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(7), Constraint::Min(7)])
        .split(cols[1]);

    let sample_titles = [
        (SessionStatus::Active, "重构用户鉴权中间件"),
        (SessionStatus::Running, "编译 Release 二进制产物"),
        (SessionStatus::Debugging, "排查数据库连接池超时异常"),
        (SessionStatus::Succeeded, "全量集成测试通过"),
    ];

    let preview_header = if state.draft.title.enabled {
        Line::from(Span::styled(
            "实时终端 Tab 标题渲染预览:",
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ))
    } else {
        Line::from(Span::styled(
            "⚠ 自动修改标题已关闭 (以下为开启时的效果预览):",
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ))
    };

    let mut preview_lines = vec![preview_header];
    for (st, raw) in sample_titles {
        let rendered = format_window_title(raw, st, &state.draft.title);
        preview_lines.push(Line::from(vec![
            Span::styled(
                format!(" {:<10} -> ", st.as_str()),
                Style::default().fg(Color::DarkGray),
            ),
            Span::styled(
                format!(" {} ", rendered),
                Style::default()
                    .fg(Color::White)
                    .bg(Color::DarkGray)
                    .add_modifier(Modifier::BOLD),
            ),
        ]));
    }

    f.render_widget(
        Paragraph::new(preview_lines)
            .block(Block::default().title(" 效果预览 ").borders(Borders::ALL))
            .wrap(Wrap { trim: true }),
        right_chunks[0],
    );

    let help = title_item_help(state);
    render_item_help_block(f, " 当前项说明 ", &help, right_chunks[1]);
}

fn draw_redaction_tab(f: &mut Frame<'_>, state: &TuiState, area: Rect) {
    let cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(48), Constraint::Percentage(52)])
        .split(area);

    let r = &state.draft.redaction;
    let switch_rows = vec![
        ("总开关 (redaction.enabled)", bool_badge(r.enabled)),
        (
            "一致性占位符 (<IP_1>, <SECRET_1>)",
            bool_badge(r.consistent_placeholders),
        ),
        (
            "拦截已知云/AI API Keys & 私钥",
            bool_badge(r.redact_api_keys),
        ),
        (
            "拦截命令行密码参数/Bearer/连接串",
            bool_badge(r.redact_cli_secrets),
        ),
        ("内存匹配敏感环境变量值", bool_badge(r.redact_env_values)),
        ("高信息熵随机密钥检测", bool_badge(r.redact_high_entropy)),
        ("脱敏 IPv4 地址", bool_badge(r.redact_ips)),
        ("仅脱敏内网私有 IP", bool_badge(r.redact_private_ips_only)),
        ("脱敏邮箱地址", bool_badge(r.redact_emails)),
        ("将用户家目录替换为 ~", bool_badge(r.redact_home_dir)),
        ("前导空格命令跳过采集", bool_badge(r.ignore_leading_space)),
        ("高熵检测最小串长", format!("{} 字符", r.entropy_min_len)),
        ("香农熵触发阈值", format!("{:.2}", r.entropy_threshold)),
    ];

    render_kv_list(
        f,
        " 内置脱敏开关 (按 h/l 切换左右栏) ",
        &switch_rows,
        state.redaction_switch_idx,
        state.redaction_pane == RedactionPane::Switches,
        cols[0],
    );

    // Right pane: Custom Rules / Allowlist / Ignored Commands / Ignored Dirs manager
    let right_focused = state.redaction_pane == RedactionPane::Lists;
    let border_style = if right_focused {
        Style::default().fg(Color::Cyan)
    } else {
        Style::default().fg(Color::DarkGray)
    };

    let right_chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3),
            Constraint::Min(5),
            Constraint::Length(7),
        ])
        .split(cols[1]);

    let cat_spans: Vec<Span<'_>> = RedactionListKind::ALL
        .iter()
        .flat_map(|&k| {
            let selected = k == state.redaction_list_kind;
            let st = if selected {
                Style::default()
                    .fg(Color::Black)
                    .bg(if right_focused {
                        Color::Cyan
                    } else {
                        Color::Gray
                    })
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(Color::Gray)
            };
            vec![Span::styled(format!(" {} ", k.label()), st), Span::raw(" ")]
        })
        .collect();

    f.render_widget(
        Paragraph::new(Line::from(cat_spans)).block(
            Block::default()
                .title(" 规则列表分类 (按 [ / ] 切换分类) ")
                .borders(Borders::ALL)
                .border_style(border_style),
        ),
        right_chunks[0],
    );

    let items: Vec<ListItem<'_>> = match state.redaction_list_kind {
        RedactionListKind::CustomRules => {
            if r.custom_rules.is_empty() {
                vec![ListItem::new("  (暂无自定义正则规则 — 按 [a] 新增规则)")]
            } else {
                r.custom_rules
                    .iter()
                    .enumerate()
                    .map(|(i, rule)| {
                        let ph = rule.placeholder.as_deref().unwrap_or(&rule.name);
                        let line = format!("{}  /{}/  -> <{}>", rule.name, rule.pattern, ph);
                        styled_list_item(line, i == state.redaction_list_idx && right_focused)
                    })
                    .collect()
            }
        }
        RedactionListKind::AllowPatterns => render_str_list(
            &r.allow_patterns,
            state.redaction_list_idx,
            right_focused,
            "(暂无白名单正则 — 按 [a] 新增)",
        ),
        RedactionListKind::IgnoredCommands => render_str_list(
            &r.ignored_commands,
            state.redaction_list_idx,
            right_focused,
            "(暂无零采集命令通配 — 按 [a] 新增)",
        ),
        RedactionListKind::IgnoredDirs => render_str_list(
            &r.ignored_dirs,
            state.redaction_list_idx,
            right_focused,
            "(暂无零采集目录 — 按 [a] 新增)",
        ),
    };

    let list_block = Block::default()
        .title(" 条目管理 ([a]新增  [Enter]编辑  [d]删除) ")
        .borders(Borders::ALL)
        .border_style(border_style);
    f.render_widget(List::new(items).block(list_block), right_chunks[1]);

    let help = redaction_item_help(state);
    render_item_help_block(f, " 当前项说明 ", &help, right_chunks[2]);
}

fn draw_sandbox_tab(f: &mut Frame<'_>, state: &TuiState, area: Rect) {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Percentage(45), Constraint::Percentage(55)])
        .split(area);

    let input_block = Block::default()
        .title(" 待测试原始命令 / 日志文本 (按 [Enter] 编辑样例，按 [r] 恢复默认样例) ")
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Cyan));
    f.render_widget(
        Paragraph::new(state.sandbox_input.as_str())
            .block(input_block)
            .wrap(Wrap { trim: false }),
        chunks[0],
    );

    let (out_title, out_text, out_color) = match state.render_sandbox_output() {
        Ok(res) => (
            " 本地四级脱敏实时预览结果 (基于当前未保存草稿配置) ",
            res,
            Color::Green,
        ),
        Err(err) => (" 脱敏配置错误 ", err, Color::Red),
    };

    let out_block = Block::default()
        .title(out_title)
        .borders(Borders::ALL)
        .border_style(Style::default().fg(out_color));
    f.render_widget(
        Paragraph::new(out_text)
            .style(Style::default().fg(out_color))
            .block(out_block)
            .wrap(Wrap { trim: false }),
        chunks[1],
    );
}

fn draw_footer(f: &mut Frame<'_>, state: &TuiState, area: Rect) {
    let line = if let Some((ref msg, is_err)) = state.status_banner {
        Line::from(vec![
            Span::styled(
                if is_err { " ✗ " } else { " ✓ " },
                Style::default()
                    .fg(if is_err { Color::Red } else { Color::Green })
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                msg.as_str(),
                Style::default().fg(if is_err { Color::Red } else { Color::Green }),
            ),
            Span::raw("   │ [Ctrl+S] 保存热更新  [Tab/1-5] 切页  [q] 退出"),
        ])
    } else if let Some(ref daemon_err) = state.daemon.last_config_error {
        Line::from(Span::styled(
            format!(
                " ⚠ tbriefd 最近一次自动热加载报错 (已回退旧配置): {}",
                daemon_err
            ),
            Style::default().fg(Color::Red),
        ))
    } else {
        Line::from(vec![
            Span::styled(" [1-5/Tab] ", Style::default().fg(Color::Cyan)),
            Span::raw("切页  "),
            Span::styled("[↑↓/jk] ", Style::default().fg(Color::Cyan)),
            Span::raw("移动  "),
            Span::styled("[Space/←→/Enter] ", Style::default().fg(Color::Cyan)),
            Span::raw("切换/编辑  "),
            Span::styled(
                "[Ctrl+S] ",
                Style::default()
                    .fg(Color::Green)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw("保存并热同步  "),
            Span::styled("[q] ", Style::default().fg(Color::Yellow)),
            Span::raw("退出"),
        ])
    };

    f.render_widget(
        Paragraph::new(line).block(Block::default().borders(Borders::ALL)),
        area,
    );
}

fn render_kv_list(
    f: &mut Frame<'_>,
    title: &str,
    rows: &[(&str, String)],
    selected_idx: usize,
    focused: bool,
    area: Rect,
) {
    let items: Vec<ListItem<'_>> = rows
        .iter()
        .enumerate()
        .map(|(i, (label, val))| {
            let active = focused && i == selected_idx;
            let prefix = if active { "▸ " } else { "  " };
            let style = if active {
                Style::default()
                    .fg(Color::Black)
                    .bg(Color::Cyan)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default()
            };
            let line = Line::from(vec![
                Span::styled(
                    format!("{}{} ", prefix, pad_display_width(label, 32)),
                    style,
                ),
                Span::styled(
                    val.clone(),
                    if active {
                        style
                    } else {
                        Style::default().fg(Color::Yellow)
                    },
                ),
            ]);
            ListItem::new(line)
        })
        .collect();

    let border_style = if focused {
        Style::default().fg(Color::Cyan)
    } else {
        Style::default().fg(Color::DarkGray)
    };
    let block = Block::default()
        .title(title)
        .borders(Borders::ALL)
        .border_style(border_style);
    let mut list_state = ListState::default();
    if !items.is_empty() {
        list_state.select(Some(selected_idx.min(items.len() - 1)));
    }
    f.render_stateful_widget(List::new(items).block(block), area, &mut list_state);
}

fn render_str_list<'a>(
    items: &'a [String],
    selected: usize,
    focused: bool,
    empty_hint: &'a str,
) -> Vec<ListItem<'a>> {
    if items.is_empty() {
        return vec![ListItem::new(format!("  {}", empty_hint))];
    }
    items
        .iter()
        .enumerate()
        .map(|(i, s)| styled_list_item(s.clone(), focused && i == selected))
        .collect()
}

fn styled_list_item(text: String, active: bool) -> ListItem<'static> {
    if active {
        ListItem::new(Line::from(Span::styled(
            format!("▸ {}", text),
            Style::default()
                .fg(Color::Black)
                .bg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        )))
    } else {
        ListItem::new(format!("  {}", text))
    }
}

fn bool_badge(v: bool) -> String {
    if v {
        "[✓ 开启]".to_string()
    } else {
        "[  关闭]".to_string()
    }
}

fn draw_text_modal(f: &mut Frame<'_>, title: &str, buf: &str, cursor: usize, error: Option<&str>) {
    let area = centered_rect(68, 9, f.area());
    f.render_widget(Clear, area);

    let before: String = buf.chars().take(cursor).collect();
    let cur_ch: String = buf
        .chars()
        .nth(cursor)
        .map(|c| c.to_string())
        .unwrap_or_else(|| " ".to_string());
    let after: String = buf.chars().skip(cursor + 1).collect();

    let mut lines = vec![
        Line::from(""),
        Line::from(vec![
            Span::raw("  "),
            Span::styled(before, Style::default().fg(Color::White)),
            Span::styled(cur_ch, Style::default().fg(Color::Black).bg(Color::Cyan)),
            Span::styled(after, Style::default().fg(Color::White)),
        ]),
        Line::from(""),
    ];

    if let Some(err) = error {
        lines.push(Line::from(Span::styled(
            format!("  ✗ {}", err),
            Style::default().fg(Color::Red),
        )));
    } else {
        lines.push(Line::from(Span::styled(
            "  [Enter] 确认修改  [Esc] 取消",
            Style::default().fg(Color::DarkGray),
        )));
    }

    let block = Block::default()
        .title(format!(" 编辑: {} ", title))
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Cyan));
    f.render_widget(Paragraph::new(lines).block(block), area);
}

fn draw_custom_rule_modal(
    f: &mut Frame<'_>,
    is_edit: bool,
    active_field: usize,
    name: &str,
    pattern: &str,
    placeholder: &str,
    error: Option<&str>,
) {
    let area = centered_rect(72, 13, f.area());
    f.render_widget(Clear, area);

    let regex_live_status = if pattern.trim().is_empty() {
        Span::styled("请输入 Rust 正则表达式", Style::default().fg(Color::Gray))
    } else {
        match regex::Regex::new(pattern.trim()) {
            Ok(_) => Span::styled("✓ 正则语法合法", Style::default().fg(Color::Green)),
            Err(e) => Span::styled(
                format!("✗ 正则语法错误: {}", e),
                Style::default().fg(Color::Red),
            ),
        }
    };

    let field_line = |idx: usize, label: &str, val: &str| {
        let focused = active_field == idx;
        let st = if focused {
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Color::White)
        };
        Line::from(vec![
            Span::styled(
                format!(" {} {:<20}: ", if focused { "▸" } else { " " }, label),
                st,
            ),
            Span::styled(val.to_string(), st),
            if focused {
                Span::styled("█", Style::default().fg(Color::Cyan))
            } else {
                Span::raw("")
            },
        ])
    };

    let mut lines = vec![
        Line::from(""),
        field_line(0, "规则名称 (name)", name),
        field_line(1, "正则表达式 (pattern)", pattern),
        field_line(2, "替换标签 (可选)", placeholder),
        Line::from(""),
        Line::from(vec![Span::raw("   校验: "), regex_live_status]),
    ];

    if let Some(err) = error {
        lines.push(Line::from(Span::styled(
            format!("   ✗ {}", err),
            Style::default().fg(Color::Red),
        )));
    } else {
        lines.push(Line::from(Span::styled(
            "   [Tab/↑↓] 切换输入框  [Enter] 保存该规则  [Esc] 取消",
            Style::default().fg(Color::DarkGray),
        )));
    }

    let block = Block::default()
        .title(if is_edit {
            " 编辑自定义脱敏规则 "
        } else {
            " 新增自定义脱敏规则 "
        })
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Cyan));
    f.render_widget(Paragraph::new(lines).block(block), area);
}

fn draw_connect_provider_modal(
    f: &mut Frame<'_>,
    state: &TuiState,
    search: &str,
    cursor: usize,
    selected: usize,
) {
    let area = centered_rect(76, 22, f.area());
    f.render_widget(Clear, area);

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3),
            Constraint::Min(10),
            Constraint::Length(3),
        ])
        .split(area);

    let b: String = search.chars().take(cursor).collect();
    let c: String = search
        .chars()
        .nth(cursor)
        .map(|ch| ch.to_string())
        .unwrap_or_else(|| " ".to_owned());
    let a: String = search.chars().skip(cursor + 1).collect();
    let search_line = Line::from(vec![
        Span::styled(" 🔍 筛选服务商: ", Style::default().fg(Color::Cyan)),
        Span::styled(b, Style::default().fg(Color::White)),
        Span::styled(c, Style::default().fg(Color::Black).bg(Color::Cyan)),
        Span::styled(a, Style::default().fg(Color::White)),
    ]);
    f.render_widget(
        Paragraph::new(search_line).block(
            Block::default()
                .title(" 连接服务商 / 管理 auth.json 密钥 ")
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::Cyan)),
        ),
        chunks[0],
    );

    let providers = state.all_providers();
    let filtered = state.filtered_provider_indices(search);
    let mut items: Vec<ListItem<'_>> = Vec::with_capacity(filtered.len() + 1);

    for (row_idx, &prov_idx) in filtered.iter().enumerate() {
        let p = &providers[prov_idx];
        let active = row_idx == selected;
        let (_, src) = resolve_provider_credential(p, &state.auth, false);
        let status = match src {
            CredentialSource::AuthFile => "✓ auth.json (已配置)".to_owned(),
            CredentialSource::EnvVar(v) => format!("✓ 环境变量 (${v})"),
            CredentialSource::LocalKeyless => "⚡ 本地免密端点 (回车一键启用)".to_owned(),
            CredentialSource::Missing {
                suggested_env: Some(ev),
            } => format!("○ 未连接 (支持 ${ev})"),
            CredentialSource::Missing {
                suggested_env: None,
            } => "○ 未连接".to_owned(),
        };
        let text = format!("{:<14} {} {}", p.id, pad_display_width(&p.name, 24), status);
        items.push(styled_list_item(text, active));
    }

    items.push(styled_list_item(
        "+ 新增自定义服务商 (OpenAI 兼容网关 / Anthropic 代理)".to_owned(),
        selected == filtered.len(),
    ));

    let mut list_state = ListState::default();
    list_state.select(Some(selected.min(items.len() - 1)));
    f.render_stateful_widget(
        List::new(items).block(
            Block::default()
                .borders(Borders::LEFT | Borders::RIGHT)
                .border_style(Style::default().fg(Color::Cyan)),
        ),
        chunks[1],
        &mut list_state,
    );

    let footer = Line::from(Span::styled(
        " [Enter] 录入密钥/启用  [Ctrl+D] 删除已存密钥  [Esc] 关闭",
        Style::default().fg(Color::DarkGray),
    ));
    f.render_widget(
        Paragraph::new(footer).block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::Cyan)),
        ),
        chunks[2],
    );
}

fn draw_enter_provider_key_modal(
    f: &mut Frame<'_>,
    provider: &crate::llm::providers::ProviderDescriptor,
    has_existing: bool,
    buf: &str,
    cursor: usize,
    reveal: bool,
    error: Option<&str>,
) {
    let height = if has_existing { 12 } else { 11 };
    let area = centered_rect(72, height, f.area());
    f.render_widget(Clear, area);

    let mut lines = vec![Line::from(Span::styled(
        format!("  端点: {} ({})", provider.base_url, provider.api.label()),
        Style::default().fg(Color::Gray),
    ))];

    if has_existing {
        lines.push(Line::from(Span::styled(
            "  已存凭证: ✓ 已配置（已锁定不可查看；输入新密钥回车覆盖，Ctrl+D 清除）",
            Style::default().fg(Color::Green),
        )));
    }

    lines.push(Line::from(""));

    if buf.is_empty() {
        let placeholder = if has_existing {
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
        let shown = if reveal {
            buf.to_owned()
        } else {
            "•".repeat(buf.chars().count())
        };
        let b: String = shown.chars().take(cursor).collect();
        let c: String = shown
            .chars()
            .nth(cursor)
            .map(|ch| ch.to_string())
            .unwrap_or_else(|| " ".to_owned());
        let a: String = shown.chars().skip(cursor + 1).collect();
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
    } else if !buf.is_empty() {
        lines.push(Line::from(Span::styled(
            "  [Enter] 立即写入 auth.json (0600)  [Ctrl+R] 核对当前输入  [Esc] 返回",
            Style::default().fg(Color::DarkGray),
        )));
    } else if has_existing {
        lines.push(Line::from(Span::styled(
            "  [输入新密钥后回车] 覆盖已存密钥  [Ctrl+D] 清除已存密钥  [Esc] 返回",
            Style::default().fg(Color::DarkGray),
        )));
    } else {
        lines.push(Line::from(Span::styled(
            "  [输入密钥后回车] 写入 auth.json (0600)  [Esc] 返回",
            Style::default().fg(Color::DarkGray),
        )));
    }

    f.render_widget(
        Paragraph::new(lines).block(
            Block::default()
                .title(format!(" 绑定密钥: {} ({}) ", provider.name, provider.id))
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::Cyan)),
        ),
        area,
    );
}

#[expect(
    clippy::too_many_arguments,
    reason = "Modal rendering directly consumes borrowed form slices"
)]
fn draw_add_custom_provider_modal(
    f: &mut Frame<'_>,
    active_field: usize,
    id: &str,
    name: &str,
    api: crate::llm::providers::ProviderApi,
    base_url: &str,
    key: &str,
    reveal: bool,
    error: Option<&str>,
) {
    let area = centered_rect(74, 15, f.area());
    f.render_widget(Clear, area);

    let shown_key = if reveal {
        key.to_owned()
    } else {
        "•".repeat(key.chars().count())
    };

    let field_line = |idx: usize, label: &str, val: &str, hint: &str| {
        let focused = active_field == idx;
        let st = if focused {
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Color::White)
        };
        let content_span = if val.is_empty() && !focused {
            Span::styled(hint.to_owned(), Style::default().fg(Color::DarkGray))
        } else {
            Span::styled(val.to_owned(), st)
        };
        Line::from(vec![
            Span::styled(
                format!(" {} {:<18}: ", if focused { "▸" } else { " " }, label),
                st,
            ),
            content_span,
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
        field_line(0, "服务商 ID", id, "例如 oneapi / vllm (必填)"),
        field_line(1, "显示名称", name, "例如 公司内网网关 (可选)"),
        field_line(2, "接口协议", &api_disp, ""),
        field_line(3, "Base URL", base_url, "例如 https://api.example.com/v1"),
        field_line(4, "API Key", &shown_key, "可选，填写后存入 auth.json"),
        Line::from(""),
    ];
    if let Some(err) = error {
        lines.push(Line::from(Span::styled(
            format!("  ✗ {err}"),
            Style::default().fg(Color::Red),
        )));
    } else if !key.is_empty() {
        lines.push(Line::from(Span::styled(
            "  [Tab/↑↓] 切换字段  [←/→] 切换协议  [Ctrl+R] 核对当前输入  [Enter] 确认添加  [Esc] 返回",
            Style::default().fg(Color::DarkGray),
        )));
    } else {
        lines.push(Line::from(Span::styled(
            "  [Tab/↑↓] 切换字段  [←/→] 切换协议  [Enter] 确认添加  [Esc] 返回",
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

fn draw_select_model_modal(
    f: &mut Frame<'_>,
    state: &TuiState,
    for_small: bool,
    query: &str,
    cursor: usize,
    selected: usize,
    error: Option<&str>,
) {
    let area = centered_rect(78, 24, f.area());
    f.render_widget(Clear, area);

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3),
            Constraint::Min(12),
            Constraint::Length(3),
        ])
        .split(area);

    let b: String = query.chars().take(cursor).collect();
    let c: String = query
        .chars()
        .nth(cursor)
        .map(|ch| ch.to_string())
        .unwrap_or_else(|| " ".to_owned());
    let a: String = query.chars().skip(cursor + 1).collect();
    let sync_hint = if state.syncing_models {
        Span::styled(
            "  ⏳ 同步在线 /models...",
            Style::default().fg(Color::Yellow),
        )
    } else {
        Span::raw("")
    };

    let search_line = Line::from(vec![
        Span::styled(" 🔍 搜索模型: ", Style::default().fg(Color::Cyan)),
        Span::styled(b, Style::default().fg(Color::White)),
        Span::styled(c, Style::default().fg(Color::Black).bg(Color::Cyan)),
        Span::styled(a, Style::default().fg(Color::White)),
        sync_hint,
    ]);
    f.render_widget(
        Paragraph::new(search_line).block(
            Block::default()
                .title(if for_small {
                    " 选择轻量标题模型 (llm.small_model) "
                } else {
                    " 选择主模型 (llm.model) "
                })
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::Cyan)),
        ),
        chunks[0],
    );

    let filtered = state.filtered_model_indices(query);
    let show_auto_row = query.trim().is_empty();
    let custom_spec = if ModelSpec::parse(query).is_ok()
        && !filtered.iter().any(|&i| {
            state.model_choices[i]
                .full_spec
                .eq_ignore_ascii_case(query.trim())
        }) {
        Some(query.trim())
    } else {
        None
    };

    let mut items: Vec<ListItem<'_>> = Vec::new();
    if show_auto_row {
        let auto_label = if for_small {
            "(自动跟随主模型 — 不单独指定 small_model)"
        } else {
            "(自动模式 — 自动选用首个已连接服务商推荐模型)"
        };
        items.push(styled_list_item(auto_label.to_owned(), selected == 0));
    }

    let offset = usize::from(show_auto_row);
    for (pos, &choice_idx) in filtered.iter().enumerate() {
        let row_idx = pos + offset;
        let choice = &state.model_choices[choice_idx];
        let dot = if choice.connected { "●" } else { "○" };
        let live_tag = if choice.from_live_api {
            " [在线探测]"
        } else {
            ""
        };
        let label = format!(
            "{dot} {:<36} {}{live_tag}",
            choice.full_spec,
            pad_display_width(&choice.provider_name, 22)
        );
        items.push(styled_list_item(label, row_idx == selected));
    }

    if let Some(cs) = custom_spec {
        let row_idx = offset + filtered.len();
        items.push(styled_list_item(
            format!("+ 直接使用输入的模型标识: {cs}"),
            row_idx == selected,
        ));
    }

    if items.is_empty() {
        items.push(ListItem::new(
            "  (无匹配模型 — 可直接输入 `provider/model` 格式自定义模型名)",
        ));
    }

    let mut list_state = ListState::default();
    list_state.select(Some(selected.min(items.len() - 1)));
    f.render_stateful_widget(
        List::new(items).block(
            Block::default()
                .borders(Borders::LEFT | Borders::RIGHT)
                .border_style(Style::default().fg(Color::Cyan)),
        ),
        chunks[1],
        &mut list_state,
    );

    let footer = if let Some(err) = error {
        Line::from(Span::styled(
            format!(" ✗ {err}"),
            Style::default().fg(Color::Red),
        ))
    } else {
        Line::from(Span::styled(
            " [↑/↓] 移动  [Enter] 确认选择 (别忘了 Ctrl+S 保存配置)  [Esc] 取消",
            Style::default().fg(Color::DarkGray),
        ))
    };
    f.render_widget(
        Paragraph::new(footer).block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::Cyan)),
        ),
        chunks[2],
    );
}

fn draw_confirm_quit_modal(f: &mut Frame<'_>) {
    let area = centered_rect(58, 8, f.area());
    f.render_widget(Clear, area);

    let lines = vec![
        Line::from(""),
        Line::from(Span::styled(
            "  检测到尚未保存的配置修改，是否保存并同步给守护进程？",
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        )),
        Line::from(""),
        Line::from(vec![
            Span::styled(
                "  [Y / Enter] ",
                Style::default()
                    .fg(Color::Green)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw("保存并退出   "),
            Span::styled(
                "[N] ",
                Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
            ),
            Span::raw("放弃修改退出   "),
            Span::styled("[Esc] ", Style::default().fg(Color::Cyan)),
            Span::raw("取消"),
        ]),
    ];

    let block = Block::default()
        .title(" 未保存更改确认 ")
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Yellow));
    f.render_widget(Paragraph::new(lines).block(block), area);
}

fn centered_rect(percent_x: u16, height: u16, r: Rect) -> Rect {
    let popup_vert = Layout::default()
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
        .split(popup_vert[1])[1]
}

struct ItemHelp {
    title: &'static str,
    body: String,
    hint: &'static str,
}

fn format_help_title_line(raw_title: &str) -> Line<'static> {
    if let Some((name, rest)) = raw_title.split_once(" (") {
        Line::from(vec![
            Span::styled(
                format!("▸ {name}"),
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(format!(" ({rest}"), Style::default().fg(Color::Yellow)),
        ])
    } else {
        Line::from(Span::styled(
            format!("▸ {raw_title}"),
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ))
    }
}

fn render_item_help_block(f: &mut Frame<'_>, block_title: &str, help: &ItemHelp, area: Rect) {
    let compact = area.height <= 8;
    let mut lines = vec![format_help_title_line(help.title)];
    if !compact {
        lines.push(Line::from(""));
    }
    for para in help.body.lines() {
        lines.push(Line::from(Span::styled(
            para.to_string(),
            Style::default().fg(Color::White),
        )));
    }
    if !compact {
        lines.push(Line::from(""));
    }
    lines.push(Line::from(Span::styled(
        help.hint,
        Style::default().fg(Color::DarkGray),
    )));

    f.render_widget(
        Paragraph::new(lines)
            .block(Block::default().title(block_title).borders(Borders::ALL))
            .wrap(Wrap { trim: true }),
        area,
    );
}

fn llm_item_help(state: &TuiState) -> ItemHelp {
    match state.llm_idx {
        0 => ItemHelp {
            title: "连接服务商 / 管理密钥 (auth.json)",
            body: "独立管理各服务商 API Key（以 0600 权限存储在 ~/.local/share/termbrief/auth.json），确认保存后单向锁定不可回看（仅支持覆盖更新或清除），切换模型或服务商时凭证长期保留、绝不互相覆盖；也可在此新增自定义 OpenAI 兼容网关或 Anthropic 代理。".into(),
            hint: "操作: [Enter / c] 打开服务商连接与密钥管理弹窗 · [t] 连通测速",
        },
        1 => ItemHelp {
            title: "主模型 (llm.model)",
            body: "执行 `tbrief` / `tbr` / `Alt+s` 生成深度窗口总结或 `-q` 提问时使用的模型，统一采用 `provider/model` 格式（如 `deepseek/deepseek-chat`、`anthropic/claude-sonnet-4-5`）。留空时自动匹配首个已就绪服务商。".into(),
            hint: "操作: [Enter] 打开模糊搜索选模型弹窗 (自动拉取在线 /models 列表)",
        },
        2 => ItemHelp {
            title: "轻量标题模型 (llm.small_model)",
            body: "每次命令执行后用于后台 O(1) 增量更新 L1 工作记忆与生成窗口短标题的快速轻量模型。留空时默认跟随主模型（自动模式下选用服务商轻量推荐模型），也可单独指定如 `anthropic/claude-haiku-4-5`。".into(),
            hint: "操作: [Enter] 选择轻量模型或设为跟随主模型",
        },
        3 => ItemHelp {
            title: "标题接口关闭思考模式 (llm.disable_title_thinking)",
            body: "推荐开启：针对混合推理模型（DeepSeek / Qwen3 / GLM / OpenRouter）在高频标题更新时自动注入关闭思考参数，大幅节省输出 Token 并避免 max_tokens 截断；不影响 `tbrief sum`。".into(),
            hint: "操作: [Space/←/→/Enter] 切换开关",
        },
        4 => ItemHelp {
            title: "输出语言 (llm.language)",
            body: format!(
                "控制自动窗口标题、L1/L2 增量记忆摘要以及 `tbrief sum` 复盘报告的输出语言（当前：{}）。",
                state.draft.llm.language
            ),
            hint: "操作: [Space/←/→/Enter] 切换 zh-CN / en",
        },
        5 => ItemHelp {
            title: "采样温度 (llm.temperature)",
            body: "控制模型采样随机性（范围 0.0 ~ 2.0，默认 0.20；Anthropic 接口自动钳制在 0.0 ~ 1.0）。保持较低温度有助于 JSON 增量状态机稳定解析。".into(),
            hint: "操作: [←/→] 每次微调 0.1 · [Enter] 直接输入数值",
        },
        _ => ItemHelp {
            title: "请求超时 (llm.timeout_secs)",
            body: "单次大模型 HTTP 请求的最大超时秒数（范围 5 ~ 300 秒，默认 25 秒）。超时或断网时会自动降级为本地启发式标题，绝不阻塞命令行输入。".into(),
            hint: "操作: [←/→] 每次调整 5 秒 · [Enter] 直接输入秒数",
        },
    }
}

fn capture_item_help(state: &TuiState) -> ItemHelp {
    match state.capture_idx {
        0 => {
            let active_desc = match state.draft.capture.mode {
                crate::config::CaptureMode::Auto => {
                    "当前【auto (推荐默认)】：在 tmux / WezTerm / Kitty / Zellij 下自动调用原生接口无损抓屏；在普通裸终端下若未运行 `tbrief wrap` 则采集命令、目录、Git 分支、退出码与耗时。"
                }
                crate::config::CaptureMode::Pty => {
                    "当前【pty (裸终端全量捕获)】：在无原生抓屏接口的普通终端启动时，自动挂载内置透明 VT100 PTY 代理完整捕获 stdout/stderr，并自动忽略 vim/htop 备用屏幕（保存后新开 Tab 生效，当前窗口可执行 `tbrief wrap`）。"
                }
                crate::config::CaptureMode::Multiplexer => {
                    "当前【multiplexer】：仅在支持的终端复用器/模拟器下抓屏，普通裸终端仅记录命令元数据。"
                }
                crate::config::CaptureMode::Telemetry => {
                    "当前【telemetry (极简隐私模式)】：在任何终端下均不采集屏幕输出，仅凭命令文本、工作目录、退出码与耗时推理标题。"
                }
            };
            ItemHelp {
                title: "终端采集模式 (capture.mode)",
                body: format!(
                    "{active_desc}\n可选模式：auto | pty | multiplexer | telemetry"
                ),
                hint: "操作: [←/→/Space/Enter] 切换采集模式",
            }
        }
        1 => ItemHelp {
            title: "单命令最大保留行数 (capture.max_lines_per_cmd)",
            body: "单条命令输出写入本地 L0 记忆时的最大保留行数（默认 60 行，范围 20 ~ 300）。超出上限时会自动保留首部、中间 error/panic/failed 关键异常行与尾部摘要，平衡排障准确度与 Token 成本。".into(),
            hint: "操作: [←/→] 每次增减 10 行",
        },
        2 => ItemHelp {
            title: "慢命令后台轮询间隔 (capture.poll_running_interval_secs)",
            body: "长耗时命令（如编译、测试、训练脚本）运行满该秒数后，后台首次抓取屏幕增量并刷新运行态标题（默认 15 秒；设为 0 关闭运行中轮询）。vim/ssh/htop/claude 等交互式 TUI 仅首次触发一次。".into(),
            hint: "操作: [←/→] 每次增减 5 秒 (0 = 关闭后台轮询)",
        },
        3 => ItemHelp {
            title: "慢命令轮询退避上限 (capture.poll_max_interval_secs)",
            body: "持续运行的长耗时命令采用指数退避轮询（例如 15s -> 60s -> 300s），该项限制退避后的最大轮询间隔上限（默认 300 秒），防止长驻任务频繁消耗大模型请求。".into(),
            hint: "操作: [←/→] 每次增减 30 秒",
        },
        4 => ItemHelp {
            title: "画面无变化跳过轮询 (capture.skip_unchanged_poll)",
            body: "开启后，后台定时轮询长耗时命令时若检测到当前屏幕增量输出与上一次轮询完全相同（如程序静默等待网络或锁），将直接跳过本次 LLM 调用。".into(),
            hint: "操作: [Space/←/→/Enter] 切换开关",
        },
        5 => ItemHelp {
            title: "连续命令防抖窗口 (trigger.debounce_secs)",
            body: "连续快速敲击多条命令时的合并等待秒数（默认 4 秒，范围 1 ~ 30）。窗口期内若又有新命令触发会自动顺延计时，将一连串操作合并为一次增量记忆与标题更新。".into(),
            hint: "操作: [←/→] 每次增减 1 秒",
        },
        6 => ItemHelp {
            title: "报错非零退出立即触发 (trigger.immediate_on_error)",
            body: "开启后，当命令返回非 0 退出码（执行失败）时跳过长防抖等待（500ms 内立即触发），第一时间将窗口标题切换为 🔴 排障状态并捕获报错上下文。".into(),
            hint: "操作: [Space/←/→/Enter] 切换开关",
        },
        7 => ItemHelp {
            title: "切换 Git 仓库立即触发 (trigger.immediate_on_repo_change)",
            body: "开启后，当终端 cd 切换到另一个 Git 仓库根目录时，无需等待完整防抖窗口即可立即更新窗口标题与当前工作区记忆。".into(),
            hint: "操作: [Space/←/→/Enter] 切换开关",
        },
        8 => ItemHelp {
            title: "自动跳过纯浏览命令 (trigger.skip_trivial_commands)",
            body: "开启后，成功执行的纯浏览/辅助内建命令（如 ls、ll、pwd、clear、history、jobs 等，可在 config.toml 自定义列表）在窗口已有标题时不会单独触发大模型请求。".into(),
            hint: "操作: [Space/←/→/Enter] 切换开关",
        },
        9 => ItemHelp {
            title: "L0 原始增量缓冲条数上限 (memory.max_l0_events)",
            body: "单个终端会话在本地 SQLite 中滚动保留的近期原始命令与脱敏输出片段（L0 层）最大条数（默认 25 条，范围 10 ~ 100），超出后自动淘汰最早记录。".into(),
            hint: "操作: [←/→] 每次增减 5 条",
        },
        10 => ItemHelp {
            title: "L2 阶段里程碑保留上限 (memory.max_l2_episodes)",
            body: "当会话发生任务或主题切换时，旧阶段成果会自动压缩归档至 L2 历史时间线。该项限制单会话最多保留的阶段里程碑条数（默认 50 条，范围 10 ~ 200），供 `tbrief sum` 回溯完整脉络。".into(),
            hint: "操作: [←/→] 每次增减 10 条",
        },
        11 => ItemHelp {
            title: "历史会话自动清理天数 (memory.retention_days)",
            body: "守护进程启动时自动从本地 SQLite 清理超过 N 天无任何更新的历史会话记录（默认 14 天；设为 0 则永久保留不自动清理）。".into(),
            hint: "操作: [←/→] 每次增减 1 天 (0 = 永久保留)",
        },
        12 => ItemHelp {
            title: "守护进程空闲自动退出秒数 (daemon.idle_exit_secs)",
            body: "当所有窗口均无运行中命令且无 IPC 交互超过该秒数时，后台 `tbriefd` 自动优雅退出释放内存（默认 7200 秒即 2 小时；设为 0 则常驻不退出，下次执行命令仍会自动拉起）。".into(),
            hint: "操作: [←/→] 每次增减 600 秒 (0 = 常驻不退出)",
        },
        13 => {
            let lvl = state.draft.daemon.log_level.to_ascii_lowercase();
            let lvl_desc = match lvl.as_str() {
                "error" => "当前【error】：仅记录严重运行错误。",
                "warn" => "当前【warn】：仅记录异常回退与配置热更新告警。",
                "debug" => "当前【debug】：输出防抖跳过、屏幕无变化轮询跳过与 IPC 细节，便于排查触发逻辑。",
                "trace" => "当前【trace】：输出最详尽的底层框架与网络追踪日志（日志量较大）。",
                _ => "当前【info (推荐默认)】：记录守护进程启停、会话生命周期、每次标题请求耗时与热重载状态。",
            };
            ItemHelp {
                title: "守护进程日志级别 (daemon.log_level)",
                body: format!(
                    "{lvl_desc}\n保存后立即热同步生效，可执行 `tbrief logs -f` 实时追踪日志。"
                ),
                hint: "操作: [←/→/Space/Enter] 循环切换 error | warn | info | debug | trace",
            }
        }
        _ => ItemHelp {
            title: "单日志文件轮转上限 (daemon.max_log_size_mb)",
            body: "后台运行日志 `~/.local/share/termbrief/daemon.log` 达到该体积上限（默认 10 MB，范围 1 ~ 200 MB）时自动轮转备份为 `daemon.log.1`，防止日志无限增长。".into(),
            hint: "操作: [←/→] 每次增减 5 MB",
        },
    }
}

fn title_item_help(state: &TuiState) -> ItemHelp {
    match state.title_idx {
        0 => ItemHelp {
            title: "启用自动修改窗口标题 (title.enabled)",
            body: "自动标题总开关。开启后后台会通过终端 OSC 0/1/2 序列及 tmux/WezTerm/Kitty/Zellij 原生接口实时刷新窗口标题；关闭后不再改动标题，但增量记忆与 `tbrief sum` 仍正常工作。".into(),
            hint: "操作: [Space/←/→/Enter] 切换开关",
        },
        1 => ItemHelp {
            title: "显示状态图标 (title.show_status_icon)",
            body: "开启时按模板展示会话状态 Emoji（⚡ 活跃、⏳ 运行中、🔴 报错排障、🟢 完成、💤 空闲）；关闭后忽略模板修饰，仅输出纯文本任务标题。".into(),
            hint: "操作: [Space/←/→/Enter] 切换开关",
        },
        2 => ItemHelp {
            title: "最大显示宽度 (title.max_width)",
            body: "按终端等宽列数截断标题（CJK 中文字符计 2 列宽，英文/数字计 1 列宽，超出自动在末尾补 `…`），避免标题过长撑宽终端 Tab 栏。".into(),
            hint: "操作: [←/→] 每次增减 2 列 (范围 10 ~ 80)",
        },
        3 => ItemHelp {
            title: "标题格式模板 (title.template)",
            body: "自定义开启状态图标时的标题拼装格式。可用占位符：`{icon}` 状态图标、`{title}` 智能摘要短标题、`{status}` 英文状态名（如 active / debugging）。".into(),
            hint: "操作: [Enter] 编辑模板字符串",
        },
        4 => {
            let target_desc = match state.draft.title.tmux_target {
                crate::config::TmuxTarget::Both => {
                    "当前【both (默认)】：同时更新 tmux 状态栏上的 Window 名称与当前 Pane 标题。"
                }
                crate::config::TmuxTarget::Window => {
                    "当前【window】：仅重命名 tmux Window 名称，不修改单个 Pane 标题。"
                }
                crate::config::TmuxTarget::Pane => {
                    "当前【pane】：仅更新 tmux Pane 标题（适合开启 `set -g pane-border-status top` 展示），保持原窗口名不变。"
                }
                crate::config::TmuxTarget::UserVar => {
                    "当前【uservar】：仅写入 `@termbrief_title` Pane 变量，完全不覆盖原有窗口/分屏名，便于在自定义 tmux 状态栏模板中按需引用。"
                }
            };
            ItemHelp {
                title: "tmux 标题同步目标 (title.tmux_target)",
                body: format!(
                    "{target_desc}\n可选值：both | window | pane | uservar（非 tmux 终端不受此项影响）。"
                ),
                hint: "操作: [←/→/Space/Enter] 循环切换同步目标",
            }
        }
        _ => {
            let mp_desc = match state.draft.title.tmux_multi_pane {
                crate::config::TmuxMultiPaneStrategy::Active => {
                    "当前【active (默认)】：同一 tmux Window 含多个分屏时，由最新触发更新的活跃分屏直接决定窗口标题，零额外模型开销。"
                }
                crate::config::TmuxMultiPaneStrategy::Merge => {
                    "当前【merge】：检测到同一 tmux Window 下存在多个活跃分屏时，自动调用轻量模型将各分屏任务合成为一个概括全局的窗口总标题。"
                }
            };
            ItemHelp {
                title: "tmux 多分屏聚合策略 (title.tmux_multi_pane)",
                body: format!("{mp_desc}\n可选值：active | merge。"),
                hint: "操作: [←/→/Space/Enter] 切换 active / merge",
            }
        }
    }
}

fn redaction_item_help(state: &TuiState) -> ItemHelp {
    if state.redaction_pane == RedactionPane::Lists {
        return match state.redaction_list_kind {
            RedactionListKind::CustomRules => ItemHelp {
                title: "自定义脱敏规则 (redaction.custom_rules)",
                body: "按自定义 Rust 正则表达式匹配私有敏感格式（如内部工号、专有域名），命中片段会替换为 `<标签_N>`，在内置规则之前最高优先级执行。".into(),
                hint: "操作: [a] 新增 · [Enter/e] 编辑 · [d] 删除 · [[ / ]] 切换分类 · [h] 返回左栏",
            },
            RedactionListKind::AllowPatterns => ItemHelp {
                title: "白名单正则 (redaction.allow_patterns)",
                body: "匹配白名单正则的文本片段会被保护豁免，绝不会被后续的内置密钥规则或高信息熵检测误伤（例如固定前缀的公开构建号 `BUILD_[A-Za-z0-9]+`）。".into(),
                hint: "操作: [a] 新增 · [Enter/e] 编辑 · [d] 删除 · [[ / ]] 切换分类 · [h] 返回左栏",
            },
            RedactionListKind::IgnoredCommands => ItemHelp {
                title: "零采集命令通配 (redaction.ignored_commands)",
                body: "大小写不敏感的 Glob 通配列表（如 `*cat *.env*`、`pass *`）。命中时仅记录执行过敏感命令，完全丢弃原始命令参数与终端屏幕输出。".into(),
                hint: "操作: [a] 新增 · [Enter/e] 编辑 · [d] 删除 · [[ / ]] 切换分类 · [h] 返回左栏",
            },
            RedactionListKind::IgnoredDirs => ItemHelp {
                title: "零采集目录列表 (redaction.ignored_dirs)",
                body: "敏感工作目录列表（支持 `~/` 前缀，如 `~/.ssh`、`~/.gnupg`）。当终端处于这些目录及其子目录下时，所有命令均完全跳过采集。".into(),
                hint: "操作: [a] 新增 · [Enter/e] 编辑 · [d] 删除 · [[ / ]] 切换分类 · [h] 返回左栏",
            },
        };
    }

    match state.redaction_switch_idx {
        0 => ItemHelp {
            title: "总开关 (redaction.enabled)",
            body: "本地四级隐私脱敏引擎总开关。强烈建议保持开启：所有命令与屏幕输出在落盘 SQLite 及发往大模型前均先在本地内存脱敏，未脱敏原文永不出网。".into(),
            hint: "操作: [Space/←/Enter] 切换开关 · [l/→] 切到右侧规则列表",
        },
        1 => ItemHelp {
            title: "一致性占位符 (redaction.consistent_placeholders)",
            body: "开启后同一会话内相同的敏感值会映射为稳定序号（如 `<IP_1>`、`<SECRET_1>`），隐藏真实值的同时保留排障因果拓扑；关闭则统一替换为无编号 `<IP>`。".into(),
            hint: "操作: [Space/←/Enter] 切换开关 · [l/→] 切到右侧规则列表",
        },
        2 => ItemHelp {
            title: "拦截已知云/AI API Keys & 私钥 (redaction.redact_api_keys)",
            body: "内置特征库自动识别 OpenAI (`sk-...`)、Google、AWS (`AKIA...`)、GitHub (`ghp_...`)、GitLab、Slack、HuggingFace、npm/PyPI 令牌、JWT 及 PEM 私钥块。".into(),
            hint: "操作: [Space/←/Enter] 切换开关 · [l/→] 切到右侧规则列表",
        },
        3 => ItemHelp {
            title: "拦截命令行密码参数/Bearer/连接串 (redaction.redact_cli_secrets)",
            body: "自动遮蔽 `--password`/`--token` 参数、`curl -u user:pass`、`Authorization: Bearer` 请求头、数据库连接串内嵌密码及 `SECRET=...` 赋值。".into(),
            hint: "操作: [Space/←/Enter] 切换开关 · [l/→] 切到右侧规则列表",
        },
        4 => ItemHelp {
            title: "内存匹配敏感环境变量值 (redaction.redact_env_values)",
            body: "基于 Aho-Corasick 自动机纯内存匹配当前环境中符合 `*KEY*`/`*TOKEN*`/`*SECRET*`/`*PASS*` 等通配名且长度 ≥ 8 的敏感变量真实值，无前缀裸输出也能精准拦截。".into(),
            hint: "操作: [Space/←/Enter] 切换开关 · [l/→] 切到右侧规则列表",
        },
        5 => ItemHelp {
            title: "高信息熵随机密钥检测 (redaction.redact_high_entropy)",
            body: "计算候选长串的香农信息熵以拦截未知格式的随机密钥（自动排除纯字母标识符、路径与 40 位十六进制 Git Commit SHA 以降低误报）。".into(),
            hint: "操作: [Space/←/Enter] 切换开关 · [l/→] 切到右侧规则列表",
        },
        6 => ItemHelp {
            title: "脱敏 IPv4 地址 (redaction.redact_ips)",
            body: "将命令与日志中的 IPv4 地址替换为 `<IP_N>`（自动保留本机回环 `127.0.0.1` 与 `0.0.0.0`），可在第 5 页签沙盒中实时预览效果。".into(),
            hint: "操作: [Space/←/Enter] 切换开关 · [l/→] 切到右侧规则列表",
        },
        7 => {
            let dep_note = if state.draft.redaction.redact_ips {
                "当前「脱敏 IPv4 地址」已开启，本子开关处于生效状态。"
            } else {
                "注意：当前「脱敏 IPv4 地址」处于关闭状态，需先开启上一项后本开关才会生效。"
            };
            ItemHelp {
                title: "仅脱敏内网私有 IP (redaction.redact_private_ips_only)",
                body: format!(
                    "开启后仅遮蔽 10.0.0.0/8、172.16.0.0/12、192.168.0.0/16 私有内网地址，保留公网 IP 不脱敏。{dep_note}"
                ),
                hint: "操作: [Space/←/Enter] 切换开关 · [l/→] 切到右侧规则列表",
            }
        }
        8 => ItemHelp {
            title: "脱敏邮箱地址 (redaction.redact_emails)",
            body: "将输出与命令中的电子邮箱地址（如 `dev@corp.example.com`）替换为 `<EMAIL_N>`，避免提交历史或告警日志中的邮箱外发。".into(),
            hint: "操作: [Space/←/Enter] 切换开关 · [l/→] 切到右侧规则列表",
        },
        9 => ItemHelp {
            title: "将用户家目录替换为 ~ (redaction.redact_home_dir)",
            body: "自动把工作目录与命令输出中的当前系统用户家目录路径（如 `/home/alice`）归一化替换为 `~`，既保护本地系统用户名又节省 Token。".into(),
            hint: "操作: [Space/←/Enter] 切换开关 · [l/→] 切到右侧规则列表",
        },
        10 => ItemHelp {
            title: "前导空格命令跳过采集 (redaction.ignore_leading_space)",
            body: "与 Zsh `HIST_IGNORE_SPACE` / Bash `ignorespace` 习惯一致：凡是以空格或 Tab 开头的临时敏感命令，将完全跳过事件采集与记忆记录。".into(),
            hint: "操作: [Space/←/Enter] 切换开关 · [l/→] 切到右侧规则列表",
        },
        11 => ItemHelp {
            title: "高熵检测最小串长 (redaction.entropy_min_len)",
            body: "参与香农信息熵检测的最短候选 Token 长度（默认 20 字符，范围 12 ~ 64）。调小更严格，调大可避免短随机参数被误判为密钥。".into(),
            hint: "操作: [←/→] 每次增减 2 字符 · [l] 切到右侧规则列表",
        },
        _ => ItemHelp {
            title: "香农熵触发阈值 (redaction.entropy_threshold)",
            body: "判定候选长串为随机密钥的信息熵阈值（默认 4.20，范围 2.0 ~ 6.5）。数值越低越敏感，数值越高仅拦截随机度极高的密钥串。".into(),
            hint: "操作: [←/→] 每次微调 0.1 · [Enter] 直接输入 · [l] 切到右侧规则列表",
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use ratatui::{backend::TestBackend, Terminal};
    use std::path::PathBuf;

    fn render_right_half_to_string(state: &TuiState) -> String {
        use unicode_width::UnicodeWidthStr;
        let backend = TestBackend::new(140, 34);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|f| draw(f, state)).unwrap();
        let buf = terminal.backend().buffer();
        let mut out = String::new();
        // Extract right-hand pane columns so assertions strictly verify the right explanation panel
        for y in 6..buf.area.height.saturating_sub(3) {
            let mut x = 70;
            while x < buf.area.width {
                let sym = buf[(x, y)].symbol();
                out.push_str(sym);
                let w = UnicodeWidthStr::width(sym).max(1) as u16;
                x += w;
            }
            out.push('\n');
        }
        out
    }

    fn assert_help_visible(right_screen: &str, help: &ItemHelp) {
        let short_title = help.title.split(" (").next().unwrap();
        assert!(
            right_screen.contains(short_title),
            "missing title '{}' in:\n{}",
            short_title,
            right_screen
        );
        if let Some((_, key_part)) = help.title.split_once(" (") {
            assert!(
                right_screen.contains(key_part),
                "missing key '({}' in:\n{}",
                key_part,
                right_screen
            );
        }
    }

    #[test]
    fn test_cursor_navigation_updates_right_help_across_all_option_tabs() {
        let mut state = TuiState::new(PathBuf::from("/tmp/config.toml"), Config::default());

        // Tab 1: LLM (7 items)
        state.tab = ActiveTab::Llm;
        let mut prev_screen = String::new();
        for idx in 0..7 {
            state.llm_idx = idx;
            let help = llm_item_help(&state);
            let right_screen = render_right_half_to_string(&state);
            assert_help_visible(&right_screen, &help);
            assert_ne!(right_screen, prev_screen);
            prev_screen = right_screen;
        }

        // Tab 2: Capture & Trigger (15 items)
        state.tab = ActiveTab::Capture;
        prev_screen.clear();
        for idx in 0..15 {
            state.capture_idx = idx;
            let help = capture_item_help(&state);
            let right_screen = render_right_half_to_string(&state);
            assert_help_visible(&right_screen, &help);
            assert_ne!(right_screen, prev_screen);
            prev_screen = right_screen;
        }

        // Tab 3: Window Title (6 items)
        state.tab = ActiveTab::Title;
        prev_screen.clear();
        for idx in 0..6 {
            state.title_idx = idx;
            let help = title_item_help(&state);
            let right_screen = render_right_half_to_string(&state);
            assert_help_visible(&right_screen, &help);
            assert_ne!(right_screen, prev_screen);
            prev_screen = right_screen;
        }

        // Tab 4: Redaction switches (13 items) & rule lists (4 categories)
        state.tab = ActiveTab::Redaction;
        state.redaction_pane = RedactionPane::Switches;
        prev_screen.clear();
        for idx in 0..13 {
            state.redaction_switch_idx = idx;
            let help = redaction_item_help(&state);
            let right_screen = render_right_half_to_string(&state);
            assert_help_visible(&right_screen, &help);
            assert_ne!(right_screen, prev_screen);
            prev_screen = right_screen;
        }

        state.redaction_pane = RedactionPane::Lists;
        prev_screen.clear();
        for kind in RedactionListKind::ALL {
            state.redaction_list_kind = kind;
            let help = redaction_item_help(&state);
            let right_screen = render_right_half_to_string(&state);
            assert_help_visible(&right_screen, &help);
            assert_ne!(right_screen, prev_screen);
            prev_screen = right_screen;
        }
    }
}
