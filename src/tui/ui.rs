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
            secret,
            reveal_secret,
            error,
            ..
        } => draw_text_modal(
            f,
            title,
            buf,
            *cursor,
            *secret && !*reveal_secret,
            *secret,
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

    let masked_key = if state.draft.llm.api_key.is_empty() {
        "(留空，推荐读取环境变量)".to_string()
    } else {
        format!(
            "•••••••• ({} chars)",
            state.draft.llm.api_key.chars().count()
        )
    };
    let summary_model_disp = if state.draft.llm.summary_model.trim().is_empty() {
        format!("(复用 {})", state.draft.llm.title_model)
    } else {
        state.draft.llm.summary_model.clone()
    };

    let rows = vec![
        (
            "服务商快速预设",
            format!("◀ {} ▶", state.current_preset().label()),
        ),
        ("接口地址 (base_url)", state.draft.llm.base_url.clone()),
        (
            "密钥环境变量 (api_key_env)",
            if state.draft.llm.api_key_env.is_empty() {
                "(无)".into()
            } else {
                state.draft.llm.api_key_env.clone()
            },
        ),
        ("直填密钥 (api_key)", masked_key),
        (
            "标题模型 (title_model)",
            state.draft.llm.title_model.clone(),
        ),
        ("总结模型 (summary_model)", summary_model_disp),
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

    render_kv_list(f, " 模型与接口设置 ", &rows, state.llm_idx, true, cols[0]);

    // Right pane: Env readiness + Live connectivity test result + field tips
    let env_name = state.draft.llm.api_key_env.trim();
    let env_ready = !env_name.is_empty()
        && std::env::var(env_name)
            .ok()
            .is_some_and(|v| !v.trim().is_empty());

    let key_status_line = if !state.draft.llm.api_key.trim().is_empty() {
        Line::from(Span::styled(
            "✓ 已配置直填 API Key (将以 0600 权限保存)",
            Style::default().fg(Color::Green),
        ))
    } else if env_ready {
        Line::from(Span::styled(
            format!("✓ 环境变量 ${} 已在当前终端就绪", env_name),
            Style::default().fg(Color::Green),
        ))
    } else if state.draft.llm.base_url.contains("127.0.0.1")
        || state.draft.llm.base_url.contains("localhost")
    {
        Line::from(Span::styled(
            "✓ 本地服务端点，无需 API Key",
            Style::default().fg(Color::Green),
        ))
    } else {
        Line::from(Span::styled(
            format!(
                "⚠ 当前环境尚未检测到 ${} (可在 .zshrc 中 export 或直填密钥)",
                if env_name.is_empty() {
                    "API_KEY"
                } else {
                    env_name
                }
            ),
            Style::default().fg(Color::Yellow),
        ))
    };

    let probe_line = match &state.probe {
        ProbeStatus::Idle => Line::from(Span::styled(
            "按 [t] 键使用当前表单配置发起实时连通性测速",
            Style::default().fg(Color::Gray),
        )),
        ProbeStatus::Testing => Line::from(Span::styled(
            "⏳ 正在请求模型接口验证连通性...",
            Style::default().fg(Color::Yellow),
        )),
        ProbeStatus::Success(ms) => Line::from(Span::styled(
            format!("🟢 接口连通正常! 响应耗时: {} ms", ms),
            Style::default()
                .fg(Color::Green)
                .add_modifier(Modifier::BOLD),
        )),
        ProbeStatus::Failed(err) => Line::from(Span::styled(
            format!("🔴 连接失败: {}", err),
            Style::default().fg(Color::Red),
        )),
    };

    let help_text = match state.llm_idx {
        0 => "左右方向键 [←/→] 或 [Space] 一键切换常见 OpenAI 兼容服务商预设（自动填入推荐地址与轻量模型）。",
        1 => "按 [Enter] 编辑 OpenAI 兼容基础路径（不含 /chat/completions 后缀）。",
        2 => "推荐将密钥保存在 .zshrc 环境变量中，此处仅配置变量名。",
        3 => "按 [Enter] 直接录入密钥（输入框内按 Ctrl+R 可切换明文/掩码显示）。",
        4 => "用于每次命令后增量更新 L1 记忆与生成窗口标题，强烈建议选用低延迟轻量模型（如 gpt-4o-mini / deepseek-flash / qwen-turbo）。",
        5 => "执行 `tbrief` / `tbr` 主动总结窗口时使用的模型；留空则自动复用标题模型。",
        6 => "推荐开启：在高频标题与增量记忆更新中自动关闭推理模型的思考模式（如 deepseek-flash），大幅节省输出 Token 并避免 max_tokens 截断；不影响 `tbrief sum` 深度总结。",
        7 => "切换自动标题与窗口总结的输出语言（zh-CN / en）。",
        _ => "按 [←/→] 微调数值，或按 [Enter] 直接输入。",
    };

    let right_lines = vec![
        Line::from(Span::styled(
            "密钥状态检查",
            Style::default().add_modifier(Modifier::BOLD),
        )),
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
        Line::from(Span::styled(help_text, Style::default().fg(Color::Gray))),
    ];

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

    let mode_desc = match state.draft.capture.mode {
        crate::config::CaptureMode::Auto => {
            "【auto (推荐默认)】在 tmux / WezTerm / Kitty / Zellij 下自动调用原生接口无损抓屏；在普通裸终端下若未运行 `tbrief wrap` 则采集命令、目录、Git分支、退出码与耗时。"
        }
        crate::config::CaptureMode::Pty => {
            "【pty (裸终端全量捕获)】在没有原生抓屏接口的普通终端（如常见 Oh-My-Zsh 终端）启动时，自动挂载内置透明 VT100 PTY 代理，完整捕获命令 stdout/stderr，并自动折叠进度条、忽略 vim/htop 备用屏幕。\n\n提示：保存后新开的终端 Tab 自动生效；当前窗口可执行 `tbrief wrap` 立即启用。"
        }
        crate::config::CaptureMode::Multiplexer => {
            "【multiplexer】仅在支持的终端复用器下采集屏幕内容，普通终端仅记录命令元数据。"
        }
        crate::config::CaptureMode::Telemetry => {
            "【telemetry (极简隐私模式)】在任何终端下均不读取屏幕输出，仅凭命令文本、目录、退出码和耗时推理窗口标题。"
        }
    };

    let right_lines = vec![
        Line::from(Span::styled(
            "当前采集模式详解",
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        )),
        Line::from(""),
        Line::from(mode_desc),
        Line::from(""),
        Line::from(Span::styled(
            "操作提示：使用 [←/→] 键快速增减数值或切换枚举，按 [Space] 切换布尔开关。",
            Style::default().fg(Color::Gray),
        )),
    ];
    f.render_widget(
        Paragraph::new(right_lines)
            .block(Block::default().title(" 模式说明 ").borders(Borders::ALL))
            .wrap(Wrap { trim: true }),
        cols[1],
    );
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

    let sample_titles = [
        (SessionStatus::Active, "重构用户鉴权中间件"),
        (SessionStatus::Running, "编译 Release 二进制产物"),
        (SessionStatus::Debugging, "排查数据库连接池超时异常"),
        (SessionStatus::Succeeded, "全量集成测试通过"),
    ];

    let mut preview_lines = vec![
        Line::from(Span::styled(
            "实时终端 Tab 标题渲染预览",
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        )),
        Line::from(""),
    ];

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
        preview_lines.push(Line::from(""));
    }

    preview_lines.push(Line::from(Span::styled(
        "可用模板占位符: {icon} 状态图标, {title} 智能摘要标题, {status} 英文状态名",
        Style::default().fg(Color::Gray),
    )));

    f.render_widget(
        Paragraph::new(preview_lines)
            .block(Block::default().title(" 效果预览 ").borders(Borders::ALL))
            .wrap(Wrap { trim: true }),
        cols[1],
    );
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
        .constraints([Constraint::Length(3), Constraint::Min(6)])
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
                Span::styled(format!("{}{:<30} ", prefix, label), style),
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

fn draw_text_modal(
    f: &mut Frame<'_>,
    title: &str,
    buf: &str,
    cursor: usize,
    mask: bool,
    is_secret_field: bool,
    error: Option<&str>,
) {
    let area = centered_rect(68, 9, f.area());
    f.render_widget(Clear, area);

    let shown: String = if mask {
        "•".repeat(buf.chars().count())
    } else {
        buf.to_string()
    };

    let before: String = shown.chars().take(cursor).collect();
    let cur_ch: String = shown
        .chars()
        .nth(cursor)
        .map(|c| c.to_string())
        .unwrap_or_else(|| " ".to_string());
    let after: String = shown.chars().skip(cursor + 1).collect();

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
    } else if is_secret_field {
        lines.push(Line::from(Span::styled(
            "  [Enter] 确认  [Ctrl+R] 切换明文/掩码  [Esc] 取消",
            Style::default().fg(Color::DarkGray),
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
