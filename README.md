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
- [手工指定会话所属项目](#手工指定会话所属项目)
- [常用进阶配置与自定义](#常用进阶配置与自定义)
- [性能与检索质量基准](#性能与检索质量基准)
- [致谢与 License](#致谢与-license)

---

## 它解决什么痛点？

每天你在 **Antigravity（反重力）、ChatGPT / Codex、Claude Code、WorkBuddy / CodeBuddy、Cursor / VS Code Copilot、Gemini CLI、Cline、OpenCode** 之间切换：

- 每次新开会话，AI 就彻底失忆；
- 上周刚踩过的坑、敲定的架构决策、调通的命令参数，这周换个工具又得从头解释一遍；
- 原始聊天记录动辄上百万 Token，直接丢给大模型总结不仅烧钱、慢，还面临**API 密钥与公司代码上传云端**的隐私风险。

Engram 在本机清洗、脱敏并索引历史对话，默认把知识库存放在 `~/engram-kb`。切换客户端后，在项目根目录运行 `engram recall`，就能回看这个项目最近的决定和待验证事项。只记得报错或函数名时，用 `engram search` 跨项目查找原会话。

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
- 支持中英同义词和多概念重排。搜索“登录态 崩溃”时，同时提到 `auth` 和 `crash` 的英文会话也能排在只提到登录态的记录前面。可在 `config.json` 中添加业务同义词。

### 4. 回本门禁与估算 Token 预算
- 建库时按会话数量、有效压缩比和回溯收益判断是否启用检索。未达到配置阈值时保持 `dormant`，发现变化后可在下次检索时刷新并重新判断。
- `context` 默认用约 1,200 Token 列出项目证据。用 `show --mode timeline --query` 核对相邻对话，或用 `--mode conclusions` 查看结论。预算按字符估算，实际 Token 数随模型分词器而异。

### 5. 跨 15+ 客户端统一归档 + 降噪去重
- 自动发现 Antigravity、WorkBuddy / CodeBuddy、DeepSeek Harness、Codex、Claude Code、Gemini CLI、Qwen / iFlow、Copilot、Cline / Roo Code、Continue、OpenCode 等客户端的本地记录。aider 和网页版官方导出可在 `sources` 中指定。
- **原生深度适配与降噪**：
  - 关联 `~/.workbuddy/workbuddy.db`、`~/.codex/sqlite/codex.db` 和 `~/.codex/state_*.sqlite`，补全可用的会话标题与工作目录。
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
| **Agent 集成方式** | 专有 SaaS API | 仅 CLI | **原生 Stdio MCP（10 个工具）+ Skill + CLI** |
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
                         ▼  MCP (engram mcp) / CLI (engram recall|context|inbox|decisions|search|show|related)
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

2.0 沿用 SQLite、FTS5 和数据库结构版本 5。原有 CLI 与 9 个 MCP 工具保留，新增统一入口 `engram_recall`。1.3.0 未实现记忆和隐私规则。回退请配套使用升级前的程序、Skill 和知识库副本，避免在已设置排除规则的库上运行旧版构建。

旧版升级会用原始会话重建索引。建议先在原库旁建一份独立备份，在隔离副本预演。命令均输出 JSON，目标目录必须尚不存在，父目录须已存在。

```bash
engram backup ~/engram-backup
engram upgrade-check
engram restore ~/engram-backup --to ~/engram-restored
```

核对 `ready`、新增和移除数量、解析与检查结果，确认差异符合预期后再更新原库。还原时会校验文件清单、哈希和 SQLite。需要回退时，用匹配旧库的程序加 `--kb ~/engram-restored` 读取恢复副本。备份包含归档和个人状态，请妥善保管。客户端原始会话和外置配置需另行备份。详见[版本记录](./references/changes.md)。

先接回存放历史对话的磁盘，确认原始来源仍可用。替换二进制文件后，沿用原配置和知识库路径执行以下命令。

```bash
engram --version
engram probe --json
engram build
engram report --json
engram lint --json
```

首次 `build` 会按需迁移到 schema 5，重新读取原始来源，在临时目录建库。成功后备份旧库并切换。若迁移因解析失败、来源离线或删除保护中止，先核对错误、路径和挂载状态，修复后重试。只有确认要清理旧会话时才使用 `--allow-prune`。`--force` 用于全量重建，仍受删除保护。

检查报告的 `health`。`missing_cwd` 统计原始记录缺少目录的会话，`unassigned` 统计手工绑定后仍未归属的会话，`workspace_overrides` 统计当前生效的手工绑定。更多字段见[命令速查](./references/commands.md#归档质量)。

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

# 4. 在项目根目录接续近期工作
engram recall

# 5. 跨项目和客户端查找历史记录
engram search "SQLite" --since 90d
```

初次建库后若显示 `dormant`，运行 `engram stats` 查看未达到的阈值。想手动试查一次，可用 `engram search "SQLite" --force-gate`。该选项仅跳过本次休眠判断。门禁文件缺失或损坏时，请先运行 `engram build`。

---

## 接入各 AI 客户端

注册 MCP Server 后，客户端可调用 Engram 工具。安装 `SKILL.md` 后，助手会按门禁和更新提示选择何时刷新、如何接续项目和核对原文。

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

重启 WorkBuddy 后，即可在 Skill 列表看到 **Engram · 印迹**，并自动挂载 10 个 `engram_*` MCP 工具。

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

### 一次查询接续项目或查找历史

```bash
engram recall
engram recall "还有什么没做"
engram recall "为什么选择 SQLite"
engram recall "SQLite WAL" --intent search --cwd . --json
```

在 MCP 中使用 `engram_recall`，传入项目绝对路径或别名 `cwd`。默认 `intent=auto` 按中英文关键词选一种查询。也可以指定 `resume`（接续）、`decisions`（决策）、`inbox`（待办）、`search`（检索）或 `memory`（长期记忆），此时 `query` 只填主题。待办按连续短语检索。结果标出实际选择，未命中不跨项目、也不改变匹配模式。需要日期、分页和类型筛选时用对应专用工具。CLI 的 `--json` 含 `intent` 和 `text`，决策默认预算 2,000 Token，其他模式 1,200。CLI 和 MCP 分别上限 12,000 和 6,000。

用 `engram context --brief` 接手项目。它从多条会话抽取用户修正、进展和未验证事项，保留原文引用。指定本机目录时还会单独列出可读取的项目版本、Git 提交与变更条目数。历史报告不能代替现场验证。

### 项目长期记忆

```bash
engram memory suggest --cwd .
engram memory add storage "本项目继续使用 SQLite" --kind decision
engram memory list
engram recall --intent memory
```

`suggest` 从项目最近 24 个会话各检查最近 16 条用户消息，最多列出 20 条候选，仅供确认，不自动写入。用 `add` 明确保存。可同时传 `--session "$id" --at "$reference"` 关联有校验码的项目内原话。类别支持 `preference`、`rule`、`decision`、`pitfall`、`workflow`、`background`。同主题沿用同一键，按项目隔离。

`memory` 各命令输出 JSON。写入限定单个根目录，可用 `--cwd` 指定，默认当前目录。用 `memory replace "$mid" storage "修订后的决定" --kind decision` 明确替代，`memory revoke "$mid"` 停用并保留历史，`memory forget "$mid" --apply` 从记忆库永久删除这一条，原始会话仍在。读写记录使用完整记忆 ID。所有个人修改都只通过 CLI 执行。

`memory list` 用于核对全部记录和来源。统一查询的 `memory` 只显示有效记忆，主题按键或正文的连续子串匹配。接续预算充足时也会留出不超过约三分之一的篇幅给相关记忆。建议和历史原话不能自行成为规则。

#### 核实长期记忆

同一项目同一键有多个当前值时全部列为冲突。用 `engram memory confirm "$mid"` 选择其中一个或重新启用已撤销的记录，同键其他当前值转为已替代。已过期记忆须用 `replace` 明确修订。替代和确认保留历史，撤销不会让旧值自动复活。

新增或修订可加 `--expires 2027-06-30`，有效至本地当天结束。还可以选择一个本地核实条件，`--file src/lib.rs` 要求项目内文件存在，`--commit 479612d` 要求该提交在当前 HEAD 的历史中，`--version-is 2.0.0` 核对项目清单版本。再次读取时重新检查。来源失效、目录离线、条件不符或无法核实时显示 `pending`，不会作为有效记忆返回。修订时重新指定所需的引用、到期日和条件，未指定的旧条件不会保留。

### 控制归档范围与遗忘

以下示例只预览，输出 JSON。要执行变更加 `--apply`。先核对当前库和会话数，执行会重建当前知识库，清理与排除会话关联的长期记忆及库内旧数据库备份。保留的客户端原始文件、外部备份、用户独立笔记和未关联来源的手工记忆不受影响。

```bash
engram privacy list
engram privacy exclude --cwd /work/private
engram privacy exclude --agent codex
engram privacy exclude --path /logs/private
engram privacy include --cwd /work/private
engram privacy forget "$session_id"
```

`--cwd` 匹配记录的原始或手动归属目录及其子目录，`--path` 指客户端的日志文件或目录。建库时仍需要读取来源以判断会话身份和完成全局脱敏。来源路径、文件指纹等建库元数据可能保留，排除的会话正文不会写入新索引或生成页面。同一完整 ID 的多个副本一并过滤。

`affected_sessions` 是现有索引中将被移除的数量。解除范围规则用 `include`，能够从来源重建的会话数要看执行结果，已删除的个人记忆不会自动恢复。`forget` 需要完整会话 ID，在本库保留不可逆的匹配指纹以防重新导入，解除范围规则不会撤销遗忘。旧备份的隐私规则可能不同，恢复后需重新核对。不要用旧程序重建已设置隐私规则的库。

### 在 AI 客户端里提问

装好 MCP 和 Skill 后，可以直接在客户端里问之前做过的事。

- *“查一下我们之前怎么解决 SQLite WAL 锁竞争的？”*
- *“沿用上次在另一个工具里定好的鉴权方案继续写。”*
- *“以前部署 Docker + Nginx 踩过什么坑？帮我避开。”*
- *“我记得之前调过 `UserAuthMiddleware`，帮我找一下当时的结论和命令。”*

### 使用专项命令

**接续当前项目**时，用 `context` 汇集相关客户端的会话。默认把 `.` 解析为当前绝对目录，匹配该目录及其子目录。若在项目子目录中运行，请显式指定项目根目录。省略关键词可看最近工作，查不到指定关键词时不会自动转去其他项目。

```bash
engram context
engram context "登录态 崩溃" --cwd /work/reader --max-tokens 1200
engram context --cwd /work/reader --limit 3 --since 30d --agent codex --json
```

先看用户修正、决定、待验证事项和产物。默认最多选 3 个会话，`--limit` 可设为 1–8。文本预算默认 1,200 Token，CLI 上限为 12,000，MCP 上限为 6,000。

带问题的项目接续在同一筛选范围内检查最多 8 条候选，再按请求条数截取。明确涉及查询主题的用户修正优先。同名标识符在另一个项目中的记录不会越过目录筛选。普通搜索保留自身的相关性顺序。

**盘点待办与追溯决策**

| 要做的事 | 常用命令 |
| --- | --- |
| [查看待办摘要](./references/commands.md#查看项目待办摘要) | `engram inbox --summary` |
| [限定关键词](./references/commands.md#按关键词查找待办) | `engram inbox --query "真机 验证" --all-terms` |
| [查看单项证据](./references/commands.md#展开单个事项) | `engram inbox --item "$id"` |
| [查看保存进度以来的变化](./references/commands.md#查看待办变化) | `engram inbox --since-last` |
| [补查近期窗口以外的会话](./references/commands.md#补查窗口外的变化) | `engram inbox --catch-up` |
| [按日期看证据分布](./references/commands.md#按日查看决策证据) | `engram decisions "开机启动" --overview --by-day` |
| [只查待核实与验证记录](./references/commands.md#按类型回查决策证据) | `engram decisions "开机启动" --kind pending --kind verification` |
| [查看历史状态](./references/commands.md#按事项查看历史状态) | `engram decisions "开机启动" --status` |
| [精确回查原话](./references/commands.md#精确回查) | `engram show "$session_id" --at "$reference"` |

**任一关键词匹配始终需要手动开启。** 待办默认匹配连续短语。确实需要匹配任一词时使用 `engram inbox --query "构建 编译" --any-term`，MCP 对应 `engram_inbox` 的 `any_term=true`。空结果不会自动放宽条件，翻页和展开详情要保留手动开关。`--all-terms` 与 `--any-term` 互斥。

摘要和空结果受候选范围、来源质量及预算影响。分页要保留原查询和筛选条件，复制最新游标。查看和翻页不会写入个人标记或推进检查点。管理操作见[个人标记](./references/commands.md#管理个人标记)和[检查点](./references/commands.md#保存与撤销检查点)。

**跨项目找历史记录**时，用 `search` 按关键词、时间或来源筛选。带上 `--cwd` 可缩小到指定项目。

```bash
engram search "登录态" --since 90d --limit 6
engram search "WAL" --agent codex --cwd /work/reader
engram search "SQLite" --agent dsh --json
engram search "内存泄漏" --tag rust

# 相同查询分两页检索，每页 5 条
engram search "UserAuthMiddleware" --limit 5 --offset 0 --json
engram search "UserAuthMiddleware" --limit 5 --offset 5 --json

# 将示例 ID 换成上一步 hits 中的 canonical_id
engram show 'codex:example' --mode conclusions
engram show 'codex:example' --mode timeline --query "UserAuthMiddleware" --max-tokens 1200
engram show 'codex:example' --mode full --query "UserAuthMiddleware" --max-tokens 1200

# 浏览多标签主题页 & 实体关联图谱
engram topics
engram read-topic rust --filter "FTS5"
engram related sqlite --limit 10

# 增量刷新、统计概览、审核报告与安全体检
engram build                    # 增量更新
engram build --force            # 强制全量重建
engram stats                    # 查看各客户端会话数、压缩比与门禁状态
engram report --json            # 按客户端检查归档质量
engram lint                     # 扫描疑似凭据并检查结构一致性
```

分页时保持查询、过滤条件和知识库版本一致。刷新索引或调整会话归属后，排序可能改变，请从第一页重新查询。

检索摘要可能用省略号连接同一条消息中的不同片段。需要引用连续原文时，请回查对应消息。

**精确回查原消息**时，从 `search --json` 的同一条命中取 `canonical_id` 和 `reference`，或从 `inbox --json`、`decisions --json` 的同一条事件取 `session_id` 和 `reference`。要直达待办关键词命中处，用该事件的 `query_match.reference`。文本结果中带校验码的位置可直接复制。MCP 调用示例为 `engram_show(session_id=event.session_id, at=event.reference)`。

`--at` 自动使用 `timeline`，不能与 `--query` 同用。校验覆盖会话 ID、位置和该条完整的已归档脱敏消息。单纯追加新消息不影响旧引用。保留原格式的 `match_location` 和 `location` 仍可使用，展示时会提示未校验。详见[精确回查](./references/commands.md#精确回查)。

`show --mode timeline` 按来源顺序查看相邻消息。带 `--query` 且预算至少为 400 Token 时，还会尝试补入同一轮的答复、匹配话题的结论与修正。省略部分用省略号标出。若来源记录了助手回复阶段，可区分进度和最终答复。顺序未知时不要根据角色推断先后。`show --mode full` 仍按角色分组展示已归档的脱敏正文，也支持 `--query`。

单条消息最多归档 262,144 个字符，超长时保留首尾并标记截断。`--unlimited` 只解除 CLI 输出预算，无法恢复入库前已裁掉的内容。普通 JSONL 文件上限为 256 MiB，每行上限为 4 MiB。DSH 日志和冷归档使用[各自的大小限制](./references/clients.md#deepseek-harnessdsh)。

### 手工指定会话所属项目

如果 `search` 能找到一条旧会话，项目里的 `context` 却找不到，可以先检查会话的工作目录。下面以缺少目录的 Codex 会话为例，将 `codex:example` 换成列表中的完整会话 ID。

```bash
engram workspace list --missing --agent codex --json
engram workspace bind 'codex:example' --cwd /work/reader
engram context --cwd /work/reader
```

绑定后，`search --json` 的 `cwd` 是当前查询使用的目录，`original_cwd` 保留来源记录的目录。目录填错时，用正确的路径再次执行 `bind`。

运行 `engram workspace unbind 'codex:example'` 可恢复来源记录的目录。`engram workspace undo 'codex:example'` 可撤销这条会话最近一次绑定、改绑或解绑。每条会话只能撤销一步。

`engram workspace list` 默认列出手工绑定。绑定单独保存在本机的 `<kb_root>/_system/workspaces.json`，不会修改原始对话或索引中的来源目录。`engram build --force` 也会保留绑定。路径、别名和离线会话的处理见[命令速查](./references/commands.md#手工指定会话所属项目)。

如果待处理的会话较多，可以导出一份核对清单。

```bash
engram workspace review --cwd /work/reader
engram workspace review --export review.json
# 确认每条会话的 cwd，把同意的条目的 approved 改成 true
engram workspace apply review.json
engram workspace apply review.json --confirm
```

只有最后一条命令会写入绑定。候选目录来自 Codex 的命令执行记录，可能与项目根目录不同。清单含本地路径和已脱敏的会话摘要，请妥善保管。详见[批量核对](./references/commands.md#批量核对)。

`review --cwd` 支持目录、路径片段和别名。它只筛选显示的证据，多个目录造成的冲突仍需人工判断。若希望只导出当前项目的相关条目，请在同一次 `review` 调用中同时指定 `--cwd` 和 `--export`。

### MCP 工具一览（`engram mcp`）

| 工具名 | 用途 |
|---|---|
| `engram_status` | 查看 `gate.status`、`has_unindexed_changes`、归档质量 `health` 与客户端来源 |
| `engram_refresh` | 纯 CPU 增量刷新索引与多标签 Wiki（每批最多刷新一次，含自动刷新） |
| `engram_recall` | 首选项目入口。必填 `cwd`，可选 `query`、`intent`、`max_tokens`、`force_gate`。省略问题时接续项目 |
| `engram_context` | 接续指定项目。必填 `cwd`，可选 `brief`、`query`、`limit`、`since`、`agent`、`max_tokens`、`force_gate` |
| `engram_inbox` | 只读查看项目待办、个人标记和上次保存以来的变化（`view="changes"`）。必填 `cwd`，可选 `query`、`all_terms`、`any_term`、`summary`、`compact`、`show_ids`、`item`、`view`、`catch_up`、`reason`、`state`、`deep`、`cursor`、`limit`、`since`、`agent`、`max_tokens`、`force_gate`。用 `compact=true` 逐页浏览精简清单，用 `item` 展开单项。`summary`、`compact` 和 `item` 三种模式互斥，摘要不传 `cursor` |
| `engram_decisions` | 按主题追溯项目决策。必填 `cwd` 和 `query`，可选 `overview`、`by_day`、`kind`、`kinds`、`status`、`deep`、`cursor`、`limit`、`since`、`before`、`agent`、`max_tokens`、`force_gate`。`by_day=true` 需要 `overview=true`。`overview=true`、`kind`、`kinds`、`status=true` 互斥。概览不接受 `cursor`，状态视图不接受 `before` |
| `engram_search` | FTS5 BM25 + 双语同义词 + 时间衰减检索（支持分页与多维过滤） |
| `engram_show` | 传 `session_id` 和 `at` 精确回查，或在 `timeline` 和 `full` 模式下用 `query` 查找关键词 |
| `engram_read_topic` | 遵循 `read_hint`（`page`/`either`/`grep`）策略安全读取主题页 |
| `engram_related` | 遍历实体/主题共现图谱，发现关联技术栈与历史会话 |

例如，调用 `engram_context` 时把示例路径换成项目绝对路径，避免误用 MCP 服务的启动目录。

```json
{
  "cwd": "/work/reader",
  "query": "登录态 崩溃",
  "max_tokens": 1200
}
```

CLI 修改绑定后，使用同一知识库的 MCP 服务在下次查询时就能读到新目录，无需刷新或重启。MCP 没有修改绑定的工具。

`engram_status` 只查询状态。若 `has_unindexed_changes` 为真，已启用的库可用 `engram_refresh` 更新。休眠中的库会在下一次项目接续、待办盘点、决策追溯、检索、展开会话、读取主题或查询关联时尝试刷新并重算门禁。若仍在休眠，工具会说明原因。

---

## 常用进阶配置与自定义

编辑 `~/.engram/config.json` 可指定项目别名、领域词和同义词。更改索引配置后运行 `engram build`，重启常驻 MCP 服务以加载新配置。

```json
{
  "kb_root": "~/engram-kb",
  "sources": [],
  "sources_only": false,
  "workspace_aliases": {
    "reader": ["/work/reader", "~/worktrees/reader-fix"]
  },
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

- `workspace_aliases` 把一个别名映射到一个或多个项目根目录，无需重建索引。上例中 `engram context --cwd reader` 会合并两个目录及其子目录的记录。`--cwd /work/reader` 只匹配第一个目录及其子目录，不会命中 `/work/reader-old`。未配置别名的短名称按路径片段匹配，同名项目请用绝对路径。`workspace bind` 只能使用指向单个目录的别名。
- `domain_words` 可添加项目名、内部框架或专有名词，防止中文分词器切碎。
- `synonyms` 可添加业务同义词组，用中文名检索英文代码会话。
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
engram bench --sessions 10000   # 本机万级会话压力测试
```

基准在同一进程中创建合成会话，依次测量全量建库、无变化刷新和检索耗时。独立启动 CLI 还会产生进程启动等开销。比较版本时，请使用相同设备、构建模式和会话数。

无命中检索单独统计一词和六词查询各三次的中位数，覆盖全文索引和子串回退。真实库的 `build --json` 还提供 `source_record_changes` 和 `secret_scan_bytes_reused`，便于区分会话写入、来源记录变更和脱敏扫描复用。字段口径见[命令速查](./references/commands.md#cli-命令)。

Top-5 命中率统计前 5 条结果中包含预期工作区的查询占比。基准还检查长正文中段关键词能否定位并在 `full` 模式展开，以及分页拼接能否与一次查询一致且无重复。评测未通过时命令以非零状态退出。这些检查覆盖合成样本，实际检索质量还取决于你的语料和词表。

另有一组固定的双语和精确标识符样本，独立于 `--sessions` 的取值。Hit@1 检查第一条是否为指定会话，MRR@5 计算前五名中目标排名倒数的平均值，未找到计 0。时间线和项目接续分别核对 1,200 Token 内能否找回查询词之外的预期证据。

### 手动记录使用效果

没有自动采集。只在你确认一次查询结果后运行 `engram feedback --outcome useful --calls 1`。可选结果有 `useful`（有效）、`miss`（未找到）、`irrelevant`（无关）、`stale`（过期）。`--calls` 是本次查找实际用了几次查询，默认 1。若用户需要重新交代背景，加 `--repeated`。

`engram feedback` 只读本库汇总。一次命中数为 `first_try`，记录总数为 `total`，总查询次数为 `calls`，重复解释次数为 `repeated`。只保存计数，不记录问题、答案、路径、时间或会话 ID。整库备份会包含这些计数。用 `engram feedback --clear` 清空本库计数。

### 用自己的问题复测

在仓库外准备[个人检索题库](./references/commands.md#回放个人检索题库)，写下问题、预期会话和一小段原文，也可以指定某个项目中不应命中的问题。

```bash
engram eval ~/engram-eval.json --rounds 3
engram eval ~/engram-eval.json --strict --json
```

要检查“用户后来改了什么、哪些验证还没做”，另建一份[决策追溯题库](./references/commands.md#回放决策追溯题库)。列出必须出现的证据和不能出现的事件，例如要求找回“真机重启尚未验证”，同时禁止把它归为验证通过。需要深度追溯的题目可单独设置 `"deep": true`。

```bash
engram eval ~/engram-decisions.json --decisions --rounds 3 --strict --json
engram eval ~/engram-decisions.json --decisions --all-pages --strict --json
```

决策评测默认只核对首页。`--all-pages` 在同一索引快照上核对每题的所有结果页，MCP 耗时仍只统计首页。

两种评测都只读门禁为 `active` 的当前索引，不自动唤醒、刷新或保存查询。报告按非敏感题号列出结果。比较版本时保持题库、配置、项目绑定和索引不变。MCP 耗时统计进程内工具调用，不含客户端和进程间通信。

在源码目录运行 `cargo test --locked --test quality`，可单独检查中英双概念查询的首条命中、用户修正、进度后的决策追溯、相邻消息、长回复尾部和项目隔离。

---

## 致谢与 License

- 本项目受 [dseasea-byte/super-larder](https://github.com/dseasea-byte/super-larder) 的核心思想（零模型 CPU 抽取 + 经济回本门禁 + 原文可溯源）启发，采用 Rust 从零重新架构与实现。
- 开源协议：[MIT License](./LICENSE)
