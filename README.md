# Engram (`engram`)

[![CI](https://github.com/Kimlon/engram/actions/workflows/ci.yml/badge.svg)](https://github.com/Kimlon/engram/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/Kimlon/engram)](https://github.com/Kimlon/engram/releases)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](./LICENSE)
[![Rust](https://img.shields.io/badge/Rust-1.89%2B-orange.svg)](https://www.rust-lang.org/)

> **为所有 AI 编程助手刻录本地记忆印迹（Memory Engrams）—— 纯 Rust 单文件、零 LLM、零 API Key、SQLite FTS5 BM25 + 原生 MCP Server 的跨客户端对话档案与毫秒级召回引擎。**
>
> *Zero-LLM local conversation archive, SQLite FTS5 BM25 recall engine, and native stdio MCP server for 15+ AI coding clients — compiled into a single Rust binary.*

---

## 为什么做 Engram？

每天你在 **Antigravity、Claude Code、Codex、WorkBuddy / CodeBuddy、Cursor / VS Code Copilot、Gemini CLI、Cline、OpenCode、ChatGPT** 之间切换，大量有价值的架构决策、排错根因和踩坑记录都散落在各自的 JSONL / SQLite 日志里。

**Engram** 用纯 CPU 算法把这些散落的历史对话沉淀成一份**本地、离线、自动脱敏、跨工具共享**的知识库（`~/engram-kb`），并通过原生 **MCP Server (`engram mcp`)** 和 **Skill (`SKILL.md`)** 开放给所有 AI 助手按需调用：

- **建库 0 Token**：全程纯 CPU，不调用任何大模型，不消耗 API 费用，数据 100% 留在本地。
- **单文件零依赖**：内嵌 bundled SQLite FTS5 + `jieba-rs` 中英文分词，无需 Python / venv / 外部 SQLite。
- **毫秒级召回**：SQLite FTS5 加权 BM25 + 代码标识符拆分（`CamelCase` / `snake_case`）+ 20 组中英技术同义词 + 时间衰减 + CWD 亲和度。
- **经济回本门禁（Economic Gate）**：自动测算压缩比与回本比，语料不足或读页不划算时自动进入 `dormant` 休眠，绝不反向浪费上下文 Token。
- **单一真源脱敏防火墙**：写库前与 `engram lint` 共享同一套 `Redactor` 规则（JWT / Bearer / PEM 私钥 / DB URI 凭据 / OpenAI / Anthropic / Stripe / GitHub / Slack / 弱密码等），全库 Markdown 与 SQLite 全表零泄漏校验。

## 核心能力一览

| 维度 | 设计亮点 |
|---|---|
| **运行形态** | 单个原生 Rust 二进制（内嵌 SQLite FTS5 + `jieba-rs`），支持 macOS / Linux / Windows |
| **检索引擎** | SQLite FTS5 + 6 栏加权 BM25（`title`/`tags`/`conclusions`/`prompts`/`artifacts`/`body`）+ 时间衰减 + CWD 加权 |
| **代码与中英分词** | 保留小写英文技术词 + 自动拆分 `UserAuthMiddleware` / `snake_case` / 端口号与错误码（`8080` / `0x80070005`） |
| **零 GPU 跨词召回** | 内置中英技术同义词图谱 + 自定义 `synonyms`（问“登录态”自动命中“鉴权/JWT”），主词 1.0× / 同义词 0.45× |
| **多标签与图谱** | 多标签主题归属（每会话最多 3 主题）+ 实体共现图谱（`_system/graph.json` + `[[关联主题]]` + `engram related`） |
| **并发增量构建** | Rayon 多核并行 + SQLite `file_cache` + 依赖签名（未变文件直接跳过）+ >30% 批量误删熔断保护 |
| **双语结论与产物** | 中英双语抽取 `decision` / `pitfall` / `fix` / `finding` + 代码路径 / 壳命令 / SemVer / URL / 错误签名 |
| **15+ 客户端发现** | 自动发现 Antigravity、WorkBuddy / CodeBuddy、Claude Code、Codex、Gemini CLI、Qwen / iFlow、Copilot (VS Code/Cursor/Windsurf/Trae/Kiro)、Cline / Roo Code、Continue、OpenCode、aider、ChatGPT / Claude Web 导出 |
| **安全与审计** | 统一脱敏 + `engram lint` 全表扫描 + 严格 Token 预算截断 + 原子 staging 数据库切换 |

## 实测基准（250 会话，Apple Silicon）

```bash
engram bench --sessions 250
```

| 指标 | 实测结果 |
|---|---|
| 冷启动全量构建（250 会话 / ~171k tok） | **~310 ms**（有效压缩比 **8.3:1**） |
| 零变更增量刷新 | **~5 ms**（250/250 跳过） |
| FTS5 BM25 + 双语同义词查询平均延迟 | **~2.3 ms** |
| 全库 Lint 审计（268 文件 + 565 DB 行） | **0 泄漏 / 0 结构错误** |

---

## 安装

### 方式 1：下载预编译二进制（推荐）

前往 [Releases](https://github.com/Kimlon/engram/releases) 下载对应平台压缩包（macOS Apple Silicon / Intel、Linux x64、Windows x64），解压后将 `engram` 放入 `PATH`（例如 `~/.local/bin/engram`）。

### 方式 2：从源码编译（需要 Rust 1.89+）

```bash
git clone https://github.com/Kimlon/engram.git
cd engram
cargo build --release

mkdir -p ~/.local/bin
cp target/release/engram ~/.local/bin/engram
```

---

## 快速开始

```bash
# 1. 零写入探测本机已发现的所有 AI 客户端与会话数
engram probe

# 2. 初始化配置 (~/.engram/config.json)、首次构建 ~/engram-kb 并打印 MCP 接入片段
engram init

# 3. 检索历史对话、结论与关联技术栈
engram search "登录态" --since 90d
engram show <session_id> --mode conclusions
engram related sqlite
engram lint
```

---

## 接入各 AI 客户端

### 1. WorkBuddy / CodeBuddy（一键自动接入）

Engram 原生读取 `~/.workbuddy/projects/*/*.jsonl` 并自动关联 `~/.workbuddy/workbuddy.db` 中的真实标题与 `cwd`，支持一条命令安装 Skill 并安全合并 `mcp.json`（自动备份 `mcp.json.bak`）：

```bash
# 先预览计划（不写入任何文件）
engram install workbuddy --dry-run

# 正式安装（workbuddy | codebuddy | all）
engram install workbuddy
```

重启 WorkBuddy 后即可自动加载 `Engram · 印迹` Skill 与 6 个 MCP 工具。

### 2. Antigravity（反重力）

Engram 自动发现 `~/.gemini/antigravity/brain/*/transcript.jsonl`。让 Antigravity 调用 Engram：

1. 在 `~/.gemini/config/mcp_config.json` 中添加：
   ```json
   {
     "mcpServers": {
       "engram": {
         "command": "/path/to/engram",
         "args": ["mcp"]
       }
     }
   }
   ```
2. 安装全局 Skill：
   ```bash
   mkdir -p ~/.gemini/config/skills/engram/references
   cp SKILL.md ~/.gemini/config/skills/engram/
   cp references/*.md ~/.gemini/config/skills/engram/references/
   ```

### 3. OpenAI Codex CLI / Desktop

Engram 自动发现 `~/.codex/sessions/` 与 `~/.codex/thread_history_*.sqlite`。注册 MCP：

```bash
codex mcp add engram -- /path/to/engram mcp
```

或在 `~/.codex/config.toml` 中加入：

```toml
[mcp_servers.engram]
command = "/path/to/engram"
args = ["mcp"]
```

### 4. Claude Code / Cursor / 其他 Stdio MCP 客户端

在客户端的 MCP 配置中添加（`engram init` 会直接打印适配本机绝对路径的完整 JSON）：

```json
{
  "mcpServers": {
    "engram": {
      "command": "/path/to/engram",
      "args": ["--config", "/path/to/config.json", "--kb", "/path/to/engram-kb", "mcp"]
    }
  }
}
```

### 5. ChatGPT / Claude Web 官方导出归档

在网页端导出数据（`Settings → Data controls → Export data`），解压出 `conversations.json` 后写入 `~/.engram/config.json`：

```json
{
  "kb_root": "~/engram-kb",
  "sources": [
    { "agent": "chatgpt", "root": "~/Downloads/chatgpt-export/conversations.json" },
    { "agent": "claude_web", "root": "~/Downloads/claude-export/conversations.json" }
  ]
}
```

再运行 `engram build` 即可纳入统一检索。

---

## MCP 工具列表（`engram mcp`）

| 工具 | 作用 |
|---|---|
| `engram_status` | 查看回本门禁状态（`active`/`dormant`）、库统计与已发现客户端来源 |
| `engram_refresh` | 纯 CPU 增量刷新 SQLite 索引与多标签 Wiki（每批限流 1 次） |
| `engram_search` | FTS5 BM25 + 双语同义词 + 时间衰减检索（支持 `since`/`agent`/`cwd`/`tag`/`offset`） |
| `engram_show` | 严格 Token 预算控制的会话展开（`summary` / `conclusions` / `full`），强制脱敏 |
| `engram_read_topic` | 遵循 `read_hint`（`page`/`either`/`grep`）保护策略读取主题页 |
| `engram_related` | 查询实体/主题共现图谱 |

更多 CLI 子命令、退出码约定与 `config.json` 配置说明请参见：
- [references/clients.md](./references/clients.md) — 支持的 15+ 客户端路径与全平台发现
- [references/commands.md](./references/commands.md) — 完整 CLI / MCP / 配置速查
- [SKILL.md](./SKILL.md) — 面向 AI Agent 的操作规程与三级召回协议

---

## 致谢与灵感

本项目受 [dseasea-byte/super-larder](https://github.com/dseasea-byte/super-larder) 的核心思想（零模型 CPU 抽取 + 经济回本门禁 + 原文可溯源）启发，采用 Rust 从零重新架构与实现。

## License

[MIT](./LICENSE)
