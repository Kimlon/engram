# Engram (`engram`)

[![CI](https://github.com/Kimlon/engram/actions/workflows/ci.yml/badge.svg)](https://github.com/Kimlon/engram/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/Kimlon/engram)](https://github.com/Kimlon/engram/releases)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](./LICENSE)
[![Rust](https://img.shields.io/badge/Rust-1.89%2B-orange.svg)](https://www.rust-lang.org/)

> **用一个 Rust 二进制文件归档多个 AI 编程客户端的本地对话，通过 SQLite FTS5、CLI 和 MCP 搜索历史决策与代码片段。建库无需大模型或 API Key。**
>
> *Zero-LLM local conversation archive, SQLite FTS5 BM25 recall engine, and native stdio MCP server for 15+ AI coding clients — compiled into a single self-contained Rust binary.*

---

## 目录

- [它解决什么痛点？](#它解决什么痛点)
- [核心优势](#核心优势)
- [方案对比](#方案对比)
- [工作原理](#工作原理)
- [安装](#安装)
- [从旧版升级](#从旧版升级)
- [快速上手](#快速上手)
- [接入各 AI 客户端](#接入各-ai-客户端)
- [日常怎么用？](#日常怎么用)
- [常用进阶配置与自定义](#常用进阶配置与自定义)
- [性能与检索质量基准](#性能与检索质量基准)
- [致谢与 License](#致谢与-license)

---

## 它解决什么痛点？

每天你在 **Antigravity（反重力）、ChatGPT / Codex、Claude Code、WorkBuddy / CodeBuddy、Cursor / VS Code Copilot、Gemini CLI、Cline、OpenCode** 之间切换：

- 每次新开会话，AI 就彻底失忆；
- 上周刚踩过的坑、敲定的架构决策、调通的命令参数，这周换个工具又得从头解释一遍；
- 原始聊天记录动辄上百万 Token，直接丢给大模型总结不仅烧钱、慢，还面临**API 密钥与公司代码上传云端**的隐私风险。

Engram 在本机清洗、脱敏并索引历史对话，默认把知识库存放在 `~/engram-kb`。例如，在 Antigravity 排查过 SQLite 锁竞争，切到 Codex 或 WorkBuddy 后仍可用当时的报错或函数名找到相关记录。

---

## 核心优势

### 1. 建库 0 Token、0 GPU、100% 本地离线
- Engram 在本机完成解析、分词、结论抽取、主题聚类、实体建图和索引，无需调用模型。通过 MCP 返回的片段会进入调用客户端的上下文，请按客户端的数据处理方式选择归档范围。
- 增量构建复用未变化的文件和主题词统计。无变化且无需修复时，构建可跳过中文分词器初始化。

### 2. 单文件原生二进制，零环境依赖
- 纯 Rust 编译，内嵌 **bundled SQLite FTS5** 与 **`jieba-rs`** 中文分词器。
- 无需安装 Python、无需折腾 `venv` / `pip` / PEP 668 / 外部 SQLite 版本，下载一个二进制即可在 **macOS / Linux / Windows** 开箱即用。

### 3. 代码与中英双语检索
- 用 SQLite FTS5 和 BM25 对标题、标签、结论、提问、产物与正文分别加权，结合时间和指定工作目录排序。长回答的中段按块补入同一索引。同一会话的多处命中合并为一条结果，时间权重以库内最新会话为基准。
- **代码标识符与报错感知**：自动拆分 `CamelCase`、`snake_case`、`kebab-case`（搜索 `auth` 或 `middleware` 都能命中 `UserAuthMiddleware`），同时保留小写技术词、端口号（`8080`）与错误码（`0x80070005`）。
- **零 GPU 中英同义词召回**：内置 20 组中英技术同义词图谱（搜“登录态”自动召回“鉴权 / JWT / OAuth”），并支持在 `config.json` 中自定义团队黑话与同义词。

### 4. 回本门禁与估算 Token 预算
- 建库时按会话数量、有效压缩比和回溯收益判断是否启用检索。未达到配置阈值时保持 `dormant`，发现变化后可在下次检索时刷新并重新判断。
- 先看命中片段，再用 `--mode conclusions` 查看提炼的结论，必要时用 `--mode full --query` 展开相关段落。文本预算按字符估算，实际 Token 数随模型分词器而异。

### 5. 跨 15+ 客户端统一归档 + 降噪去重
- 自动发现 Antigravity、WorkBuddy / CodeBuddy、DeepSeek Harness、Codex、Claude Code、Gemini CLI、Qwen / iFlow、Copilot、Cline / Roo Code、Continue、OpenCode 等客户端的本地记录。aider 和网页版官方导出可在 `sources` 中指定。
- **原生深度适配与降噪**：
  - 自动关联 `~/.workbuddy/workbuddy.db` 与 `~/.codex/sqlite/codex.db` 补全真实会话标题与 `cwd`；
  - 清理 Antigravity 系统标签，跳过标有 `isSidechain` 的 Claude Code 消息。对 Codex，按已识别的子代理线程 ID 在 JSONL 和 SQLite 来源间统一排除。
- **多标签主题与实体共现图谱** 默认每条会话最多归入 3 个主题。构建时自动生成 `_system/graph.json` 与 `[[关联主题]]`，可用 `engram related` 查询相关技术栈。

### 6. 规则脱敏与重建保护
- 归档和检索使用同一套脱敏规则，覆盖常见的 JWT、Bearer、PEM 私钥和数据库连接凭据等。`engram lint` 检查归档结构并扫描疑似凭据。即使未检出，也请妥善保管知识库和备份。
- 强制重建和数据库迁移先在临时目录生成新库、快照和主题页，再持锁切换。遇到未完成构建时，先执行 `engram build` 恢复一致性。

---

## 方案对比

| 维度 | 云端记忆插件 / 向量 RAG | 轻量 Python 归档脚本 | **Engram (Rust)** |
|---|---|---|---|
| **建库费用** | 持续消耗 Embedding / LLM API | 0 Token | **0 Token（纯 CPU）** |
| **隐私安全** | 取决于服务提供方 | 本地 | **本地建库、规则脱敏与归档检查** |
| **部署依赖** | 云账号 / 向量数据库 / Docker | Python 3.9+ / pip / venv | **单个原生二进制，零外部依赖** |
| **代码与双语检索** | 语义向量对精确符号/报错码较弱 | 内存子串扫描，常丢英文技术词 | **SQLite FTS5 BM25 + 驼峰拆分 + 中英同义词** |
| **构建与查询** | 受网络与模型服务影响 | 常见做法为全量扫描 | **Rayon 并行增量、FTS5 分块检索** |
| **Agent 集成方式** | 专有 SaaS API | 仅 CLI | **原生 Stdio MCP（6 工具）+ Skill + CLI** |
| **上下文控制** | 由检索策略决定 | 需自行实现 | **回本门禁、`read_hint` 与估算 Token 预算** |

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
                │  └─ raw/*/*.md        (脱敏后的 Markdown 摘录)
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
cargo build --release --locked

mkdir -p ~/.local/bin
install -m 755 target/release/engram ~/.local/bin/engram
```

> 确保 `~/.local/bin` 已在你的 shell `PATH` 中（如 `~/.zshrc` 加入 `export PATH="$HOME/.local/bin:$PATH"`）。

---

## 从旧版升级

- **1.1.0** 分别跟踪数据库结构、客户端解析规则、索引与脱敏规则的版本。单个客户端的解析规则变化时，构建会重新读取相关文件。主题词统计可复用，未变化的主题页无需重写。
- **1.2.0** 为长对话增加分块索引。检索后可按关键词展开命中位置，分页使用稳定排序。休眠状态下有待索引变化时，下一次检索会尝试自动刷新。
- **1.3.0** 新增 DeepSeek Harness（`dsh`）。默认配置下，下一次构建会自动纳入本地 DSH 会话。若设置了 `sources_only: true`，请按[客户端路径说明](./references/clients.md)手动添加来源。

先接回存放历史对话的磁盘，确认原始来源仍可用。替换二进制文件后，沿用原配置和知识库路径执行以下命令。

```bash
engram --version
engram probe --json
engram build
engram lint --json
```

首次 `build` 会按需迁移旧库，可能需要重新读取来源并生成索引。检查跳过的文件和构建警告。若提示来源离线或将删除大量归档，请先核对来源路径和挂载状态。只有确认要清理旧会话时才使用 `--allow-prune`。`--force` 用于全量重建，仍受删除保护。

若使用 MCP，请同步更新客户端安装的 `SKILL.md` 与 `references/`，再重启对应 MCP 服务，让客户端加载新的参数定义。

---

## 快速上手

```bash
# 1. 零写入探测本机已发现的所有 AI 客户端与会话数
engram probe

# 2. 初始化配置 (~/.engram/config.json)、首次建库 (~/engram-kb) 并打印 MCP 接入 JSON
engram init

# 3. 检查归档结构和疑似凭据
engram lint --json

# 4. 试试第一次跨客户端检索！
engram search "SQLite" --since 90d
```

初次建库后若显示 `dormant`，运行 `engram stats` 查看未达到的阈值。想手动试查一次，可用 `engram search "SQLite" --force-gate`。该选项仅跳过本次休眠判断。门禁文件缺失或损坏时，请先运行 `engram build`。

---

## 接入各 AI 客户端

把 Engram 接入你的 AI 工具只需要两样东西：**注册 MCP Server**（让 AI 有工具可调）+ **安装 `SKILL.md`**（教会 AI 遵守回本门禁、静默刷新、三级按需召回）。

### 1. WorkBuddy Desktop / CodeBuddy CLI（一条命令搞定）

Engram 内置了 WorkBuddy / CodeBuddy 一键安装器（自动安装嵌入的 Skill + 备份并无损合并 `mcp.json`）：

```bash
# 先预览计划（零写入）
engram install workbuddy --dry-run

# 安装到 WorkBuddy
engram install workbuddy
# 或同时接入 WorkBuddy + CodeBuddy CLI：
engram install all
```

重启 WorkBuddy 后，即可在 Skill 列表看到 **Engram · 印迹**，并自动挂载 6 个 `engram_*` MCP 工具。

---

### 2. DeepSeek Harness（Desktop / Web）

只想从其他客户端检索 DSH 历史时，运行 `engram build` 即可。要在 DSH 里查询其他客户端的记录，先预览安装路径，再安装 Skill 和 MCP 服务。

```bash
engram install dsh --dry-run
engram install dsh
```

安装器将 Skill 写入 `$DSH_HOME/skills/engram/`，在全局 `$DSH_HOME/cordis.patch.yml` 中单独注册 `engram` 服务。`DSH_HOME` 默认为 `~/.dsh`。修改已有补丁前会先备份。

若已手动注册同名服务，可用 `engram install dsh --no-mcp --no-build` 更新 Skill 并跳过建库。为兼容旧脚本，`install all` 仍只安装到 WorkBuddy 和 CodeBuddy。

重启 DSH 后，在新会话中让它调用 `mcp__engram__engram_status` 查看知识库状态。按 [DSH 0.3.0-rc.2 的服务配置方式](https://github.com/deepseek-ai/deepseek-harness/blob/dsh-v0.3.0-rc.2/packages/mcp/mcp-manager/README.zh.md)，独立注册的服务不会出现在 Settings 的可编辑列表中。

---

### 3. Antigravity（反重力）

- **数据读取**：自动发现 `~/.gemini/antigravity/brain/*/.system_generated/logs/transcript.jsonl`，无需额外配置。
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

### 4. ChatGPT Desktop / OpenAI Codex（CLI & App）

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

### 5. Claude Code / Cursor / Windsurf 等标准 Stdio MCP 客户端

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

### 6. ChatGPT 网页版 / Claude Web 官方导出归档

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
3. 运行 `engram probe --json` 检查 `skipped_files`。单个 JSON 文件上限为 32 MiB。确认来源已识别后，运行 `engram build` 将它们纳入检索。

---

## 日常怎么用？

### 姿势 A：在 AI 对话中无感自动使用（推荐）

装好 MCP 和 Skill 后，可以直接在客户端里问之前做过的事。

- *“查一下我们之前怎么解决 SQLite WAL 锁竞争的？”*
- *“沿用上次在另一个工具里定好的鉴权方案继续写。”*
- *“以前部署 Docker + Nginx 踩过什么坑？帮我避开。”*
- *“我记得之前调过 `UserAuthMiddleware`，帮我找一下当时的结论和命令。”*

### 姿势 B：终端 CLI 手动检索与维护

```bash
# 关键词检索（支持时间窗口、客户端、工作目录、主题标签过滤）
engram search "登录态" --since 90d --limit 6
engram search "WAL" --agent codex --cwd my-project
engram search "SQLite" --agent dsh --json
engram search "内存泄漏" --tag rust

# 相同查询分两页检索，每页 5 条
engram search "UserAuthMiddleware" --limit 5 --offset 0 --json
engram search "UserAuthMiddleware" --limit 5 --offset 5 --json

# 将示例 ID 换成上一步 hits 中的 canonical_id
engram show 'codex:example' --mode conclusions
engram show 'codex:example' --mode full --query "UserAuthMiddleware" --max-tokens 1200

# 浏览多标签主题页 & 实体关联图谱
engram topics
engram read-topic rust --filter "FTS5"
engram related sqlite --limit 10

# 增量刷新、统计概览、审核报告与安全体检
engram build                    # 增量更新
engram build --force            # 强制全量重建
engram stats                    # 查看各客户端会话数、压缩比与门禁状态
engram report                   # 输出可读审核报告
engram lint                     # 扫描疑似凭据并检查结构一致性
```

分页时保持查询、过滤条件和知识库版本一致。刷新后排序可能改变，请从第一页重新查询。

能定位到正文的结果在 `search --json` 中带有 `match_location`。例如 `assistant #0 @ char 1780` 表示第一条已归档助手消息中偏移 1,780 个字符的位置。消息按角色分别编号，序号和字符偏移均从 0 开始。

`show --mode full` 按角色分组展示已归档的脱敏正文，`--query` 会优先展示相关段落。若库中缺少对应的正文记录，工具会回退到 Markdown 快照或摘要。单条消息归档时最多保留 32,768 个字符的正文，`--unlimited` 只解除 CLI 输出预算，无法恢复入库前已裁掉的内容。

### MCP 工具一览（`engram mcp`）

| 工具名 | 用途 |
|---|---|
| `engram_status` | 查看 `gate.status`、是否有待索引变化（`has_unindexed_changes`）、库统计与客户端来源 |
| `engram_refresh` | 纯 CPU 增量刷新索引与多标签 Wiki（每批最多刷新一次，含自动刷新） |
| `engram_search` | FTS5 BM25 + 双语同义词 + 时间衰减检索（支持分页与多维过滤） |
| `engram_show` | 按估算预算展开会话。`mode="full"` 时可加 `query` 定位正文 |
| `engram_read_topic` | 遵循 `read_hint`（`page`/`either`/`grep`）策略安全读取主题页 |
| `engram_related` | 遍历实体/主题共现图谱，发现关联技术栈与历史会话 |

例如，调用 `engram_show` 时可传入以下参数。请将 `session_id` 换成检索结果中的会话 ID。

```json
{
  "session_id": "codex:example",
  "mode": "full",
  "query": "UserAuthMiddleware",
  "max_tokens": 1200
}
```

`engram_status` 只查询状态。休眠且 `has_unindexed_changes` 为真时，检索、展开会话、读取主题或查询关联会尝试增量刷新并重算门禁。若仍在休眠，工具会说明原因。已启用的库需要更新时，调用 `engram_refresh`。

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
- `synonyms`：添加业务同义词组，用中文名检索英文代码会话。
- `ENGRAM_CONFIG` 指定配置文件。未显式指定配置时，`ENGRAM_KB` 可覆盖默认知识库目录。也可直接传 `--kb` 指定目录。

用 `engram <子命令> --help` 查看完整参数。以下文档可按需查阅。

- [references/clients.md](./references/clients.md) — 15+ 客户端全平台发现路径
- [references/commands.md](./references/commands.md) — CLI 与 MCP 参数、预算、退出码和 `config.json` 速查
- [SKILL.md](./SKILL.md) — Agent 侧标准操作规程

---

## 性能与检索质量基准

以下命令使用合成数据在本机运行，无需读取个人对话。

```bash
engram bench --sessions 250
```

基准在同一进程中创建合成会话，依次测量全量建库、无变化刷新和检索耗时。独立启动 CLI 还会产生进程启动等开销。比较版本时，请使用相同设备、构建模式和会话数。

Top-5 命中率统计前 5 条结果中包含预期工作区的查询占比。基准还检查长正文中段关键词能否定位并在 `full` 模式展开，以及分页拼接能否与一次查询一致且无重复。评测未通过时命令以非零状态退出。这些检查覆盖合成样本，实际检索质量还取决于你的语料和词表。

---

## 致谢与 License

- 本项目受 [dseasea-byte/super-larder](https://github.com/dseasea-byte/super-larder) 的核心思想（零模型 CPU 抽取 + 经济回本门禁 + 原文可溯源）启发，采用 Rust 从零重新架构与实现。
- 开源协议：[MIT License](./LICENSE)
