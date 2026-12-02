# termbrief (`tbrief`)

跨终端、跨 Shell（一等公民支持 **Oh-My-Zsh / Zsh**，同时兼容 Bash / Fish 与多终端复用器）的命令行窗口智能简报与自动标题工具。

核心特性：
- **自动动态标题**：后台异步总结当前窗口工作焦点并实时刷新终端 Tab/Window 标题，与 Oh-My-Zsh 无缝协作（不打断命令行输入，退出 `vim`/`ssh` 自动恢复智能标题）。
- **一键总结当前窗口 (`tbrief` / `tbr` / `Alt+s`)**：流式输出当前窗口进度、时间线脉络、关键报错与下一步建议；支持跨窗口总览 (`tbrief sum --all`) 与针对性追问 (`tbrief sum -q "..."`)。
- **L0/L1/L2 三层增量记忆**：每次增量更新仅消耗恒定 ~500-1000 Tokens（复杂度 $O(1)$），自动识别任务切换并归档历史阶段里程碑。
- **可高度自定义的本地四级脱敏**：命令黑名单、敏感环境变量内存匹配、内置密钥库、香农信息熵检测与一致性伪匿名占位符（如 `<IP_1>`、`<SECRET_1>`），未脱敏原文永不落盘、永不出网。
- **可切换多终端内容采集模式**：原生支持 `tmux` / `WezTerm` / `Kitty` / `Zellij` 屏幕抓取，并提供可选的内置透明 **VT100 PTY 包装器**（在普通裸终端下同样可无损捕获 `stdout/stderr`，且自动忽略 `vim`/`htop` 等备用屏幕）。

---

## 1. 快速安装（Oh-My-Zsh 推荐方式）

```bash
# 1. 编译 Release 单二进制 (生成 target/release/tbrief)
cargo build --release

# 2. 软链接项目目录到 Oh-My-Zsh 自定义插件目录 (插件名为 termbrief)
ln -s "$(pwd)" "${ZSH_CUSTOM:-$HOME/.oh-my-zsh/custom}/plugins/termbrief"
```

编辑 `~/.zshrc`，将 `termbrief` 加入 `plugins` 列表：

```zsh
plugins=(git termbrief)
```

重新加载配置并初始化默认配置文件：

```bash
source ~/.zshrc
tbrief config init
```

> **其他 Shell 接入方式**（将 `target/release/tbrief` 放入 `$PATH` 后）：
> - 纯 Zsh（无 OMZ）：`eval "$(tbrief init zsh)"`
> - Bash (4.4+)：`eval "$(tbrief init bash)"`
> - Fish：`tbrief init fish | source`

### VS Code / Cursor 内置终端显示标题设置

VS Code 默认将终端标签页标题固定为进程名（`"${process}"`，即只显示 `zsh` 或 `tbrief`），**默认不展示终端 OSC 标题序列（`${sequence}`）**。请在本地客户端打开 `Preferences: Open User Settings (JSON)` 添加以下两行配置即可立即显示动态智能标题：

```json
{
  "terminal.integrated.tabs.title": "${sequence}",
  "terminal.integrated.tabs.description": "${cwdFolder}"
}
```

---

## 2. 极简模型接入与交互式配置中心

参考 OpenCode 与 SillyTavern 的凭证安全实践，`termbrief` 将**服务商凭证**独立存储在 `~/.local/share/termbrief/auth.json`（原子 `0600` 权限，加载时自动校验收紧过宽权限）：密钥确认保存后**单向锁定、禁止二次查看**（仅支持输入新值覆盖或删除，列表与提示零明文字符回显），切换服务商与模型不再互相覆盖，且支持环境变量零配置自动识别。

### 2.1 两步接入模型（`tbrief auth` + `tbrief model`）

内置支持 **DeepSeek / OpenAI / Anthropic (`/v1/messages` 原生协议) / 通义千问 (DashScope) / OpenRouter / SiliconFlow / Google Gemini / 智谱 GLM / Kimi / 火山豆包 / Groq / 本地 Ollama & LM Studio** 等主流服务商：

```bash
# 方式 A：交互式向导一键绑定 API Key（或添加自定义网关；保存后单向隐藏不可回看）
tbrief auth          # 别名: tbrief connect

# 脚本或密码管理器管道安全写入（避免明文留在 Shell 历史记录中）
pass show llm/deepseek | tbrief auth login deepseek --key-stdin

# 交互式模糊搜索切换模型（自动合并内置精选目录与在线 GET /models 动态列表）
tbrief model         # 别名: tbrief models

# 方式 B：零配置环境变量识别（若已在 .zshrc 中 export 对应变量，无需额外配置即可自动启用！）
export DEEPSEEK_API_KEY="sk-..."   # 或 ANTHROPIC_API_KEY / OPENAI_API_KEY / DASHSCOPE_API_KEY 等

# 命令行直接指定主模型或轻量标题模型（格式: provider/model）
tbrief model deepseek/deepseek-chat
tbrief model --small anthropic/claude-haiku-4-5   # 可选：单独指定高频窗口标题轻量模型
```

如需接入企业内网网关、OneAPI 或本地 vLLM，可在 `tbrief auth` 向导中选择 **“+ 新增自定义服务商”**，或在 `~/.config/termbrief/config.toml` 中添加：

```toml
[llm]
model = "my-gateway/qwen3-32b"
small_model = ""                  # 留空自动跟随主模型

[providers.my-gateway]
name = "公司内网网关"
api = "openai-compatible"         # "openai-compatible" (默认) | "anthropic"
base_url = "https://llm.corp.example.com/v1"
env = ["CORP_LLM_API_KEY"]        # 或运行 `tbrief auth` / `--key-stdin` 安全存入 auth.json
models = ["qwen3-32b", "deepseek-v3"]
```

### 2.2 全屏交互式配置中心 TUI (`~/.config/termbrief/config.toml`)

直接运行以下命令即可打开全屏交互式配置工作台（支持保留注释写回与守护进程实时热同步）：

```bash
tbrief config      # 或 tbrief tui / tbrief ui
```

TUI 包含五个核心工作页签（按 `1-5` 或 `Tab` 切换，`Ctrl+S` 保存）：
- **`[1] 模型与API`**：按 `c` 弹窗管理多服务商密钥与自定义网关，回车模糊搜索切换 `model` / `small_model`，按 **`t`** 键实时发起连通性测速。
- **`[2] 采集与触发`**：可视化切换 `auto` / `pty` / `multiplexer` / `telemetry` 四种采集模式、防抖秒数与记忆保留策略。
- **`[3] 窗口标题`**：自定义状态图标与中英文截断宽度，右侧实时预览 4 种运行状态下的终端 Tab 标题效果。
- **`[4] 隐私与脱敏`**：管理内置脱敏开关，支持通过弹窗新增/编辑/删除**自定义脱敏正则规则**（实时校验正则语法）、白名单与零采集命令。
- **`[5] 实时脱敏沙盒`**：输入任意命令或日志，按键级实时对比当前草稿配置的脱敏输出效果。

> **守护进程双重热更新**：无论是修改 `~/.config/termbrief/config.toml` 还是更新 `~/.local/share/termbrief/auth.json`，后台 `tbriefd` 均会在 `300ms` 内自动防抖校验并无感热重载；若不慎写入语法错误，守护进程会自动保留上一份有效配置并在 `tbrief status` 与 TUI 状态栏给出告警提示。

### 2.3 窗口输出采集模式设置 (`capture.mode`)

支持 4 种模式按需切换：

```bash
# 1. 默认智能模式 (存在 tmux/WezTerm/Kitty/Zellij 接口时抓屏，普通裸终端采集命令+目录+退出码+耗时)
tbrief config set capture.mode auto

# 2. 自动透明 PTY 模式 (推荐普通裸终端开启：启动 Shell 时自动挂载内置 VT100 PTY 缓冲，完整捕获命令输出)
tbrief config set capture.mode pty

# 3. 仅复用器模式
tbrief config set capture.mode multiplexer

# 4. 极简遥测模式 (绝不采集任何 stdout/stderr，仅记录命令结构元数据)
tbrief config set capture.mode telemetry
```

> 在 `auto` 模式下，你也可以随时在当前窗口手动执行 `tbrief wrap` 临时进入完整输出捕获子会话。

### 2.4 自定义脱敏规则 (`[redaction]`)

支持通过命令行开关或编辑 `~/.config/termbrief/config.toml` 自定义：

```bash
# 开启 IPv4 / 邮箱伪匿名脱敏 (映射为 <IP_1>, <IP_2> 保留排障拓扑关系)
tbrief config set redaction.redact_ips true
tbrief config set redaction.redact_emails true
```

在 `~/.config/termbrief/config.toml` 中添加自定义正则、白名单或敏感命令阻断：

```toml
[redaction]
enabled = true
consistent_placeholders = true
ignore_leading_space = true   # 以空格开头的命令完全跳过采集

# 豁免高熵误伤的白名单正则
allow_patterns = ["BUILD_ID_[A-Za-z0-9]+"]

# 自定义脱敏正则规则
[[redaction.custom_rules]]
name = "CORP_DOMAIN"
pattern = "[a-z0-9-]+\\.corp\\.example\\.com"
placeholder = "CORP_HOST"
```

随时在本地测试你的脱敏配置或审计实际发送内容：

```bash
# 测试脱敏效果
tbrief redact "curl -H 'Authorization: Bearer sk-proj-1234567890abcdefgh' https://api.corp.example.com"

# 审查当前窗口发往大模型的已脱敏 Payload
tbrief inspect
```

---

## 3. 常用命令与快捷键一览

| 命令 / 快捷键 | 说明 |
| :--- | :--- |
| `tbrief` 或 `tbr` 或 `tbrief sum` | 流式总结**当前终端窗口**的目标、时间线、关键问题与后续建议 |
| `tbrief auth` 或 `tbrief connect` | **连接服务商 / 管理密钥**（交互式绑定内置服务商或自定义网关，支持 `list` / `logout`） |
| `tbrief model` 或 `tbrief models` | **模糊搜索选模型**（合并在线 `/models` 动态探测，或直接 `tbrief model provider/model`） |
| `tbrief config` 或 `tbrief tui` | 打开**全屏交互式配置工作台**（服务商连接、连通测速、脱敏规则与沙盒预览） |
| `Alt + s` (Zsh 快捷键) | 即使当前命令行敲了一半命令，直接弹出窗口总结并在结束后恢复输入缓冲区 |
| `tbrief sum --all` | **全局盘点**当前机器上所有活跃终端窗口各自正在进行的任务 |
| `tbrief sum -q "刚才哪个测试挂了"` | 基于当前窗口的三层增量记忆直接提问 |
| `tbrief sum --export note.md` | 将当前窗口总结导出为已脱敏的 Markdown 排障笔记 |
| `tbrief pin "线上数据库隧道"` | 手动锁定当前窗口标题，不被自动更新覆盖（`tbrief unpin` 解锁） |
| `tbrief pause` / `tbrief resume` | 临时暂停 / 恢复当前窗口的采集与总结 |
| `tbrief status` | 查看后台守护进程状态、当前采集模式与活跃会话列表 |
| `tbrief logs [-f]` | 查看或实时追踪后台守护进程运行日志（`--level debug` 可切换调试日志，`--clear` 清空） |
| `tbrief daemon --restart` | 重启后台 `tbriefd` 守护进程 |
| `tbrief inspect` | 查看当前会话脱敏后的真实 LLM 输入内容 |
| `tbrief redact "<文本>"` | 本地实时验证脱敏规则（也支持管道 `cat app.log \| tbrief redact`） |
