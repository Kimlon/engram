# Engram (`engram`)

[![CI](https://github.com/Kimlon/engram/actions/workflows/ci.yml/badge.svg)](https://github.com/Kimlon/engram/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/Kimlon/engram)](https://github.com/Kimlon/engram/releases)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](./LICENSE)
[![Rust](https://img.shields.io/badge/Rust-1.89%2B-orange.svg)](https://www.rust-lang.org/)

> **为所有 AI 编程助手刻录本地记忆印迹（Memory Engrams）—— 纯 Rust 单文件、零 LLM、零 API Key、SQLite FTS5 BM25 + 原生 MCP Server 的跨客户端对话档案与毫秒级召回引擎。**
>
> *Zero-LLM local conversation archive, SQLite FTS5 BM25 recall engine, and native stdio MCP server for 15+ AI coding clients — compiled into a single self-contained Rust binary.*

---

## 目录

- [它解决什么痛点？](#它解决什么痛点)
- [核心优势](#核心优势)
- [方案对比](#方案对比)
- [工作原理](#工作原理)
- [安装](#安装)
- [快速上手（30 秒跑通）](#快速上手30-秒跑通)
- [接入各 AI 客户端](#接入各-ai-客户端)
- [日常怎么用？](#日常怎么用)
- [常用进阶配置与自定义](#常用进阶配置与自定义)
- [实测性能基准](#实测性能基准)
- [致谢与 License](#致谢与-license)

---

## 它解决什么痛点？

每天你在 **Antigravity（反重力）、ChatGPT / Codex、Claude Code、WorkBuddy / CodeBuddy、Cursor / VS Code Copilot、Gemini CLI、Cline、OpenCode** 之间切换：

- 每次新开会话，AI 就彻底失忆；
- 上周刚踩过的坑、敲定的架构决策、调通的命令参数，这周换个工具又得从头解释一遍；
- 原始聊天记录动辄上百万 Token，直接丢给大模型总结不仅烧钱、慢，还面临**API 密钥与公司代码上传云端**的隐私风险。

**Engram 的解法**：不靠大模型，用纯本地 Rust CPU 算法，把你电脑上 15+ AI 客户端的历史对话自动收拢、清洗、脱敏、索引成一份统一的本地知识库（`~/engram-kb`），再通过 **原生 MCP Server + Skill** 开放给所有 AI 工具按需毫秒级调用——**在 Antigravity 踩过的坑，切到 Codex 或 WorkBuddy 照样能一秒查到。**

---

## 核心优势

### 1. 建库 0 Token、0 GPU、100% 本地离线
- 全程在你的本机 CPU 完成解析、分词、抽取结论、主题聚类、实体建图与倒排索引，**不调用任何大模型，不消耗 API 额度，不上传一个字节到云端**。
- 实测 379 个真实历史文件（约 140 万原始 Token）冷启动全量建库仅需 **~3.5 秒**；后续增量刷新跳过未变文件仅需 **~5–10 毫秒**。

### 2. 单文件原生二进制，零环境依赖
- 纯 Rust 编译，内嵌 **bundled SQLite FTS5** 与 **`jieba-rs`** 中文分词器。
- 无需安装 Python、无需折腾 `venv` / `pip` / PEP 668 / 外部 SQLite 版本，下载一个二进制即可在 **macOS / Linux / Windows** 开箱即用。

### 3. 为代码与中英双语量身定制的毫秒级检索引擎
- **SQLite FTS5 + 6 栏加权 BM25**：按 `title` / `tags` / `conclusions` / `prompts` / `artifacts` / `body` 差异化加权，叠加**时间衰减**与**当前工作目录（CWD）亲和度**，查询均耗时 **~2 ms**。
- **代码标识符与报错感知**：自动拆分 `CamelCase`、`snake_case`、`kebab-case`（搜索 `auth` 或 `middleware` 都能命中 `UserAuthMiddleware`），同时保留小写技术词、端口号（`8080`）与错误码（`0x80070005`）。
- **零 GPU 中英同义词召回**：内置 20 组中英技术同义词图谱（搜“登录态”自动召回“鉴权 / JWT / OAuth”），并支持在 `config.json` 中自定义团队黑话与同义词。

### 4. 经济回本门禁（Economic Gate）+ 严格 Token 预算
- **绝不反向浪费上下文**：每次建库自动测算全库压缩比与单次回溯回本比；语料过少或压缩收益不足时自动保持 `dormant` 休眠状态，AI 不会瞎查乱读。
- **三级按需召回 + 硬预算截断**：先检索标题与命中片段 → 再用 `--mode conclusions` 只看提炼的决策/踩坑/修复 → 最后才按需展开；单次输出严格限制在 `max_tokens` 内，典型场景下把百万级原始对话压缩 **15×–35×**。

### 5. 跨 15+ 客户端统一归档 + 降噪去重
- 自动发现并解析 **Antigravity、WorkBuddy / CodeBuddy、Codex CLI / Desktop、Claude Code、Gemini CLI、Qwen / iFlow、Copilot (VS Code / Cursor / Windsurf / Trae / Kiro)、Cline / Roo Code、Continue、OpenCode、aider、ChatGPT / Claude Web 官方导出**。
- **原生深度适配与降噪**：
  - 自动关联 `~/.workbuddy/workbuddy.db` 与 `~/.codex/sqlite/codex.db` 补全真实会话标题与 `cwd`；
  - 自动剥离 Antigravity 系统标签、自动跳过 Claude Code `isSidechain` 与 Codex `subagent` 后台子代理噪音，绝不污染主会话。
- **多标签主题与实体共现图谱**：每会话可归属最多 3 个主题，自动生成 `_system/graph.json` 与 `[[关联主题]]`，支持顺藤摸瓜查询相关技术栈（`engram related`）。

### 6. 生产级安全脱敏防火墙与原子构建
- **单一真源脱敏**：写库前、FTS5 分词索引写入前、召回输出前、以及 `engram lint` 体检共享同一套 `Redactor`（覆盖 JWT / Bearer / PEM 私钥 / DB URI 凭据 / OpenAI / Anthropic / Stripe / GitHub / Slack / 手机号 / 中文密钥与弱密码等），支持全库 Markdown + SQLite 全表零泄漏校验。
- **工程级数据安全**：支持 staging 临时库原子切换、并发文件锁、崩溃残留检测、以及 >30% 批量误删熔断保护（外接硬盘未挂载时绝不清空已有缓存）。

---

## 方案对比

| 维度 | 云端记忆插件 / 向量 RAG | 轻量 Python 归档脚本 | **Engram (Rust)** |
|---|---|---|---|
| **建库费用** | 持续消耗 Embedding / LLM API | 0 Token | **0 Token（纯 CPU）** |
| **隐私安全** | 聊天记录上传第三方云端 | 本地 | **100% 本地 + 统一脱敏防火墙 + 全表 Lint** |
| **部署依赖** | 云账号 / 向量数据库 / Docker | Python 3.9+ / pip / venv | **单个原生二进制，零外部依赖** |
| **代码与双语检索** | 语义向量对精确符号/报错码较弱 | 内存子串扫描，常丢英文技术词 | **SQLite FTS5 BM25 + 驼峰拆分 + 中英同义词** |
| **构建与查询速度** | 秒级~分钟级（受网络与模型限速） | 串行全量重扫 | **Rayon 并行增量 ~5 ms，查询 ~2 ms** |
| **Agent 集成方式** | 专有 SaaS API | 仅 CLI | **原生 Stdio MCP（6 工具）+ Skill + CLI** |
| **防 Token 膨胀** | 易无脑塞入大量无关 chunk | 缺少硬预算控制 | **回本门禁 + `read_hint` 保护 + 严格 `max_tokens`** |

---

## 工作原理

理解 Engram 只需抓住**双向流向**：

```text
  [收：数据源，自动发现 15+ 客户端]
  Antigravity / Codex / Claude Code / WorkBuddy / Cursor / ChatGPT导出 ...
                         │
                         ▼  engram build（纯 CPU · 0 Token · 并行增量 · 自动脱敏）
                ┌─────────────────────┐
                │    ~/engram-kb/     │
                │  ├─ _system/engram.db (SQLite FTS5 + BM25 + 图谱 + 缓存)
                │  ├─ wiki/*.md         (多标签主题页 + read_hint)
                │  └─ raw/*.md          (脱敏后的可溯源快照)
                └─────────────────────┘
                         │
                         ▼  MCP (engram mcp) / CLI (engram search|show|related)
  [用：召回端，所有 AI 工具共享同一份记忆]
  Antigravity / ChatGPT(Codex) / WorkBuddy / Claude Code / Cursor / 终端
```

---

## 安装

### 方式 1：下载预编译二进制（推荐，免装 Rust）

前往 [GitHub Releases](https://github.com/Kimlon/engram/releases) 下载对应平台压缩包：
- macOS Apple Silicon：`engram-*-aarch64-apple-darwin.tar.gz`
- macOS Intel：`engram-*-x86_64-apple-darwin.tar.gz`
- Linux x64：`engram-*-x86_64-unknown-linux-gnu.tar.gz`
- Windows x64：`engram-*-x86_64-pc-windows-msvc.zip`

解压后将 `engram` 安装到 `PATH`（macOS / Linux）：

```bash
mkdir -p ~/.local/bin
install -m 755 ./engram ~/.local/bin/engram
engram --version
```

> **macOS Apple Silicon 提示**：日后升级覆盖 `~/.local/bin/engram` 时，推荐使用 `install -m 755`（或先 `rm` 再 `cp`）分配新 inode，避免 macOS 代码签名页缓存引发 `Killed: 9`。

### 方式 2：从源码编译（需要 Rust 1.89+）

```bash
git clone https://github.com/Kimlon/engram.git
cd engram
cargo build --release

mkdir -p ~/.local/bin
install -m 755 target/release/engram ~/.local/bin/engram
```

> 确保 `~/.local/bin` 已在你的 shell `PATH` 中（如 `~/.zshrc` 加入 `export PATH="$HOME/.local/bin:$PATH"`）。

---

## 快速上手（30 秒跑通）

```bash
# 1. 零写入探测本机已发现的所有 AI 客户端与会话数
engram probe

# 2. 初始化配置 (~/.engram/config.json)、首次建库 (~/engram-kb) 并打印 MCP 接入 JSON
engram init

# 3. 跑一次全库脱敏与结构完整性自检（期望输出 leak_count: 0）
engram lint

# 4. 试试第一次跨客户端检索！
engram search "SQLite" --since 90d
```

---

## 接入各 AI 客户端

把 Engram 接入你的 AI 工具只需要两样东西：**注册 MCP Server**（让 AI 有工具可调）+ **安装 `SKILL.md`**（教会 AI 遵守回本门禁、静默刷新、三级按需召回）。

### 1. WorkBuddy Desktop / CodeBuddy CLI（一条命令搞定）

Engram 内置了 WorkBuddy / CodeBuddy 一键安装器（自动安装嵌入的 Skill + 备份并无损合并 `mcp.json`）：

```bash
# 先预览计划（零写入）
engram install workbuddy --dry-run

# 正式安装（可选 target：workbuddy | codebuddy | all）
engram install workbuddy
# 或同时接入 WorkBuddy + CodeBuddy CLI：
engram install all
```

重启 WorkBuddy 后，即可在 Skill 列表看到 **Engram · 印迹**，并自动挂载 6 个 `engram_*` MCP 工具。

---

### 2. Antigravity（反重力）

- **数据读取**：自动发现 `~/.gemini/antigravity/brain/*/transcript.jsonl`，无需额外配置。
- **接入调用（两步）**：
  1. 在 `~/.gemini/config/mcp_config.json` 中添加（请将 `/Users/<you>` 改为你的实际路径）：
     ```json
     {
       "mcpServers": {
         "engram": {
           "command": "/Users/<you>/.local/bin/engram",
           "args": [
             "--config", "/Users/<you>/.engram/config.json",
             "--kb", "/Users/<you>/engram-kb",
             "mcp"
           ]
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
  3. 刷新或重启反重力，在 **Additional Options (...) → MCP Servers** 中即可看到 `engram`。

---

### 3. ChatGPT Desktop / OpenAI Codex（CLI & App）

- **数据读取**：自动发现 `~/.codex/sessions/**/rollout-*.jsonl` 与 `~/.codex/thread_history_*.sqlite`（自动跳过后台 `subagent` 转录）。
- **接入调用**：
  1. 方式 A（CLI 一条命令）：
     ```bash
     codex mcp add engram -- ~/.local/bin/engram --config ~/.engram/config.json --kb ~/engram-kb mcp
     ```
  2. 方式 B（直接编辑 `~/.codex/config.toml`）：
     ```toml
     [mcp_servers.engram]
     command = "/Users/<you>/.local/bin/engram"
     args = [
       "--config", "/Users/<you>/.engram/config.json",
       "--kb", "/Users/<you>/engram-kb",
       "mcp"
     ]
     ```
  3. 安装 Codex Skill：
     ```bash
     mkdir -p ~/.codex/skills/engram/references
     cp SKILL.md ~/.codex/skills/engram/
     cp references/*.md ~/.codex/skills/engram/references/
     ```
  4. 重启 ChatGPT / Codex App 或新开 `codex` 会话即可生效。

---

### 4. Claude Code / Cursor / Windsurf 等标准 Stdio MCP 客户端

在对应客户端的 MCP 配置文件（如 `~/.claude.json`、`~/.cursor/mcp.json`）中加入 `engram init` 打印的 JSON 片段：

```json
{
  "mcpServers": {
    "engram": {
      "command": "/path/to/engram",
      "args": [
        "--config", "/path/to/.engram/config.json",
        "--kb", "/path/to/engram-kb",
        "mcp"
      ]
    }
  }
}
```

---

### 5. ChatGPT 网页版 / Claude Web 官方导出归档

网页版对话不落盘本地，但你可以随时把官方导出包纳入统一检索：

1. 在 ChatGPT / Claude 网页端进入 **Settings → Data controls → Export data**，下载并解压得到 `conversations.json`。
2. 在 `~/.engram/config.json` 的 `sources` 中登记路径：
   ```json
   {
     "kb_root": "~/engram-kb",
     "sources": [
       { "agent": "chatgpt", "root": "~/Downloads/chatgpt-export/conversations.json" },
       { "agent": "claude_web", "root": "~/Downloads/claude-export/conversations.json" }
     ]
   }
   ```
3. 运行 `engram build`，网页版历史即可与本机所有 IDE / CLI 会话一起被检索。

---

## 日常怎么用？

### 姿势 A：在 AI 对话中无感自动使用（推荐）

装好 MCP + Skill 后，你**不需要记任何命令**。在反重力、Codex、WorkBuddy 或 Claude Code 里正常聊天，只要出现回溯意图，AI 会自动执行「门禁检查 → 毫秒级静默刷新 → 一级检索 → 按预算展开结论」：

- *“查一下我们之前怎么解决 SQLite WAL 锁竞争的？”*
- *“沿用上次在另一个工具里定好的鉴权方案继续写。”*
- *“以前部署 Docker + Nginx 踩过什么坑？帮我避开。”*
- *“我记得之前调过 `UserAuthMiddleware`，帮我找一下当时的结论和命令。”*

### 姿势 B：终端 CLI 手动检索与维护

```bash
# 关键词检索（支持时间窗口、客户端、工作目录、主题标签过滤）
engram search "登录态" --since 90d --limit 6
engram search "WAL" --agent codex --cwd my-project
engram search "内存泄漏" --tag rust

# 查看指定会话的提炼结论（省 Token，最常用）或完整快照
engram show <session_id> --mode conclusions
engram show <session_id> --mode full --max-tokens 2000

# 浏览多标签主题页 & 实体关联图谱
engram topics
engram read-topic rust --filter "FTS5"
engram related sqlite --limit 10

# 增量刷新、统计概览、审核报告与安全体检
engram build                    # 毫秒级增量更新
engram build --force            # 强制全量重建
engram stats                    # 查看各客户端会话数、压缩比与门禁状态
engram report                   # 输出可读审核报告
engram lint                     # 全库脱敏 + 结构一致性审计（退出码 0 表示通过）
```

### MCP 工具一览（`engram mcp`）

| 工具名 | 用途 |
|---|---|
| `engram_status` | 查看经济门禁状态（`active`/`dormant`）、库统计与客户端来源 |
| `engram_refresh` | 纯 CPU 增量刷新索引与多标签 Wiki（单批限流 1 次） |
| `engram_search` | FTS5 BM25 + 双语同义词 + 时间衰减检索（支持分页与多维过滤） |
| `engram_show` | 严格 `max_tokens` 预算控制的会话展开（`summary` / `conclusions` / `full`） |
| `engram_read_topic` | 遵循 `read_hint`（`page`/`either`/`grep`）策略安全读取主题页 |
| `engram_related` | 遍历实体/主题共现图谱，发现关联技术栈与历史会话 |

---

## 常用进阶配置与自定义

编辑 `~/.engram/config.json` 可按你的业务领域进一步提升召回精度（改完后运行 `engram build` 自动生效）：

```json
{
  "kb_root": "~/engram-kb",
  "sources": [],
  "sources_only": false,
  "domain_words": ["Antigravity", "Engram", "WorkBuddy", "FTS5"],
  "synonyms": [
    ["工单", "ticket", "jira", "issue"],
    ["埋点", "上报", "telemetry", "analytics"]
  ],
  "gate": {
    "min_sessions": 20,
    "min_compression": 8.0,
    "min_payoff": 1.0,
    "overhead_tokens": 900
  }
}
```

- `domain_words`：添加你的项目名、内部框架或专有名词，防止中文分词器切碎。
- `synonyms`：添加业务同义词组，查中文业务名也能秒中英文代码会话。
- 环境变量覆盖：`ENGRAM_CONFIG` 指定配置文件路径，`ENGRAM_KB` 指定知识库目录。

更多客户端路径、完整 CLI 参数、退出码规范请查看：
- [references/clients.md](./references/clients.md) — 15+ 客户端全平台发现路径
- [references/commands.md](./references/commands.md) — 完整 CLI / MCP / `config.json` 速查
- [SKILL.md](./SKILL.md) — Agent 侧标准操作规程

---

## 实测性能基准

内置离线基准测试（不依赖用户数据，可随时复现）：

```bash
engram bench --sessions 250
```

| 场景 | 实测表现（Apple Silicon） |
|---|---|
| 合成 250 会话冷启动全量建库（~171k tok） | **~309 ms**（有效压缩比 **8.3:1**） |
| 零变更增量刷新（250/250 跳过） | **~5 ms** |
| FTS5 BM25 + 双语同义词查询均值 | **~2.3 ms** |
| 真实 379 文件跨三端建库（~1.42M tok） | **~3.56 s**（有效压缩比 **16.3:1**，拦截 233 凭据，Lint **0 泄漏**） |

---

## 致谢与 License

- 本项目受 [dseasea-byte/super-larder](https://github.com/dseasea-byte/super-larder) 的核心思想（零模型 CPU 抽取 + 经济回本门禁 + 原文可溯源）启发，采用 Rust 从零重新架构与实现。
- 开源协议：[MIT License](./LICENSE)
