# Engram (`engram`)

[![CI](https://github.com/Kimlon/engram/actions/workflows/ci.yml/badge.svg)](https://github.com/Kimlon/engram/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/Kimlon/engram)](https://github.com/Kimlon/engram/releases)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](./LICENSE)
[![Rust](https://img.shields.io/badge/Rust-1.89%2B-orange.svg)](https://www.rust-lang.org/)

**Engram 把多个 AI 客户端的本地会话整理成一份可检索的项目档案。** 在项目目录运行 `engram recall`，就能回顾上次的决定、后续修正和待验证事项。知道报错或代码片段时，也可以直接查到原消息。建库使用 SQLite FTS5，无需模型或 API Key。

*Local conversation search and project recall for 15+ AI clients, available as a Rust CLI and a stdio MCP server.*

**Engram 2.8.0** 自动识别 [Git 工作树](#git-工作树范围)。在工作树根目录运行 `engram recall`，可以接续同一仓库其他工作树的讨论。只想看当前工作树时，加上 `--worktree-only`。

2.7.3 修复相邻凭据和手机号漏脱敏的问题，保护 `search --json` 返回的历史结论。MCP 项目查询会在刷新前核对项目范围。已有归档请先看[升级步骤](#从旧版升级)。

2.7.2 加快建库、增量更新和常用词检索，缩小内置词典与程序体积，保留可独立阅读的 Markdown 快照。修复增量更新时跨会话引用可能漏脱敏的问题。

2.7.1 改进中文问句检索。询问某个版本是否发布时，Engram 会核对版本和答复，优先展示较新的明确结果，包括撤回或失败。仍可通过引用展开原文。[查看检索说明](./references/commands.md#跨客户端检索与展开)

2.7.0 新增[日志覆盖统计与格式提示](./references/clients.md#日志覆盖)，支持 Claude Code 追加解析和 ChatGPT、Claude Web 导出 ZIP 直读。可直接读取 Codex 的 `rollout-*.jsonl.zst`，无需另存解压副本。已有副本请先按[升级步骤](#从旧版升级)核对原文。归档目录默认关闭，详见 [Codex 来源说明](./references/clients.md#codex)。

**Engram 2.6.0** 合并了 2.4 和 2.5 的改进。你可以在检索前判断是否需要历史记录，在检索后查看返回了多少内容。已有 2.3.0 知识库可沿用 SQLite 结构版本 5。[下载预编译程序](#下载预编译程序) · [查看升级步骤](#从旧版升级)

- 接续任务时先判断是否值得检索。可用 `engram recall "翻译以下内容" --plan` 获取建议。用 `engram recall --measure` 查看证据、正文估算量和可复用的指纹。
- `engram savings --query "登录态" --query "登录态"` 在同一快照上回放两次检索。比较完整读取相关会话一次与每次接收检索结果的估算成本，重复输出也计入。净值可为负，不能换算为实际账单。[查看计量口径](./references/commands.md#离线回放与计量口径)
- `engram memory health` 列出需要人工核对的记忆。`engram clients` 检查本地 Skill 副本。[核对运行中的 MCP](./references/clients.md#核对客户端版本) 后再判断是否需要更新。

从 2.3.0 起，Engram 优先列出跨会话重复出现的[记忆候选](#项目长期记忆)，并提供项目规则和 Skill 的只读修订建议。你可以记录记忆可能失效的原因，折叠已由代码或测试落实的规则。目标文件有变化时，Engram 会重新显示仍然有效的规则，提醒你复核。

```bash
# 建库后，在项目根目录运行
engram recall
engram recall "为什么选择 SQLite"
engram search "SQLITE_BUSY" --cwd .
```

---

## 目录

- [如何选择入口](#如何选择入口)
- [核心优势](#核心优势)
- [工作原理](#工作原理)
- [安装](#安装)
- [从旧版升级](#从旧版升级)
- [快速上手](#快速上手)
- [接入各 AI 客户端](#接入各-ai-客户端)
- [日常怎么用？](#日常怎么用)
- [手工指定会话所属项目](#手工指定会话所属项目)
- [常用进阶配置与自定义](#常用进阶配置与自定义)
- [性能与检索质量基准](#性能与检索质量基准)
  - [工具与 Skill 的固定开销](#工具与-skill-的固定开销)
- [还能改进什么](#还能改进什么)
- [致谢与 License](#致谢与-license)

---

## 如何选择入口

| 需求 | 在终端中运行 | 在 MCP 客户端中调用 |
| --- | --- | --- |
| 换了客户端，继续当前项目 | `engram recall` | `engram_recall`，传项目根目录 `cwd` |
| 追查某个方案为什么被替换 | `engram decisions "缓存策略"` | `engram_decisions` |
| 核对反复纠正的问题是否已写进项目规则 | `engram memory suggest --rules --since 30d` | 仅 CLI |
| 检查哪些工作仍待验证 | `engram inbox --summary` | `engram_inbox`，传 `summary=true` |
| 只查当前项目里助手的答复 | `engram search "SQLITE_BUSY" --cwd . --role assistant` | `engram_search`，传项目目录、查询词和 `role="assistant"` |
| 只记得报错，不确定在哪个项目 | `engram search "SQLITE_BUSY"` | 确认需要跨项目后，调用 `engram_search` 并省略 `cwd` |
| 确认一句话是谁说的 | `engram show <会话ID> --at '<引用>'` | `engram_show`，传同一条结果的 `session_id` 和 `at` |

默认知识库位于 `~/engram-kb`。**不带项目范围的 `search` 会搜索整个知识库**，限定当前项目请加 `--cwd .`。MCP 项目工具使用绝对目录或已配置的别名。项目内检索为空时不会自动扩大范围。

在 Git 工作树根目录查询时，默认也能找到主工作树和其他关联工作树的会话。只查当前工作树可用 `engram recall --worktree-only`，详见[工作树范围](#git-工作树范围)。

---

## 核心优势

### 1. 本地建库无需调用模型
- Engram 在本机完成解析、分词、结论抽取、主题聚类、实体建图和索引，无需调用模型。通过 MCP 返回的片段会进入调用客户端的上下文，请按客户端的数据处理方式选择归档范围。
- 增量构建复用未变化的文件和主题词统计。无变化且无需修复时，构建可跳过中文分词器初始化。

### 2. 单文件程序
- 内嵌 **SQLite FTS5** 和基于 **`jieba-rs` 0.12.1** 的中文分词器。完整词典按需解码，分词和词性模型无损压缩，首次运行也无需下载资源。
- 使用预编译程序无需安装 Rust、Python 或独立的 SQLite。各平台验证情况见[对应版本的发布说明](https://github.com/Kimlon/engram/releases)。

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
- `raw/` 由 Engram 管理。强制重建、迁移或修复时，程序会清理不在当前快照清单中的文件。请把个人笔记保存在该目录之外。

---

## 工作原理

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

### 下载预编译程序

在 [GitHub Releases](https://github.com/Kimlon/engram/releases) 查看平台验证情况，下载对应压缩包和同版本的 `SHA256SUMS.txt`。已有旧版时，先看[升级步骤](#从旧版升级)。

| 平台 | 压缩包文件名后缀或下载说明 |
| --- | --- |
| macOS Apple Silicon | `aarch64-apple-darwin.tar.gz` |
| macOS Intel | `x86_64-apple-darwin.tar.gz` |
| Linux x64 | `x86_64-unknown-linux-gnu.tar.gz` |
| Windows x64 | 本版暂未验证，建议暂缓升级 |

以下以 macOS Apple Silicon 版 2.8.0 的文件名为例。请以发布页实际提供的版本和平台为准，在下载目录中核对 SHA-256，显示 `OK` 后再解压。Linux 可用 `sha256sum`。

```bash
archive=engram-v2.8.0-aarch64-apple-darwin.tar.gz
grep -F "  $archive" SHA256SUMS.txt | shasum -a 256 -c -
```

```bash
tar -xzf "$archive"
cd "${archive%.tar.gz}"
mkdir -p "$HOME/.local/bin"
install -m 755 ./engram "$HOME/.local/bin/engram"
"$HOME/.local/bin/engram" --version
```

保留解压目录中的 `SKILL.md` 和 `references/`，接入 AI 客户端时可直接使用。

### 从源码编译

需要 Rust 1.89 或更新版本。在源码根目录运行以下命令，本版预期输出 `engram 2.8.0`。已有旧版时，请在安装前先看[升级步骤](#从旧版升级)。

```bash
cargo build --release --locked
./target/release/engram --version
```

如果更看重体积，可以用 `cargo build --profile compact --locked` 生成 `target/compact/engram`。它保留相同的功能和离线词典，建库可能稍慢。以下安装示例使用默认的 release 版本。

```bash
mkdir -p ~/.local/bin
install -m 755 target/release/engram ~/.local/bin/engram
```

> 确保 `~/.local/bin` 已在你的 shell `PATH` 中（如 `~/.zshrc` 加入 `export PATH="$HOME/.local/bin:$PATH"`）。

---

## 从旧版升级

### 从 2.7.3 升级到 2.8.0

工作树范围在查询时识别，沿用 SQLite 结构版本 5，无需重建索引。更新 CLI 和各客户端的 Skill 与参考文档后，重启 MCP 并[核对版本](./references/clients.md#核对客户端版本)。

如果各工作树需要分开查，在配置中设置 `"worktree_only": true`。查询范围变化后，`inbox --since-last` 可能需要重新保存检查点。更早版本升级时，请先核对下方对应版本的升级步骤。

### 从 2.7.2 升级到 2.7.3

SQLite 结构版本仍为 5。旧版处理仅隔一个逗号、空格或换行的多个 AWS 访问密钥 ID、Telegram 机器人令牌或中国大陆手机号时，可能漏掉后一个值。新版读取旧库时会对 `search --json` 的结论再次脱敏。**仅替换程序不会改写已有归档。**

1. 保留旧程序、配置和原始日志，确认来源完整且在线。用旧版 `engram backup <新目录>` 备份，在新版程序所在目录执行 `./engram restore <备份目录> --to <测试库>`，恢复到另一个新目录。自定义配置时各步传入相同的 `--config`，备份和正式升级时用 `--kb` 指向正式库。
2. 执行 `./engram --kb <测试库> upgrade-check`。它在临时副本上预演，测试库本身不会更新。确认 `ready` 为真且会话差异符合预期，再依次执行 `./engram --kb <测试库> build --json` 和 `./engram --kb <测试库> lint --json`。首次构建会按新规则重新扫描并更新归档。核对构建警告、疑似凭据和相关快照。
3. 如果来源缺失、超限或预检未通过，先核对 `engram probe --json` 和原始日志，不要自动加 `--allow-prune`。旧备份不会随构建更新，离线来源和无标签引用中的明文也可能保留。即使 `lint` 未检出，也要妥善保管知识库和备份。
4. 核对测试库后，更新正式 CLI，在正式库上执行 `engram build --json` 和 `engram lint --json`。同步各客户端的 `SKILL.md` 和 `references/`，重启 MCP 并[核对版本](./references/clients.md#核对客户端版本)。

**首次升级建议使用普通 `build`。** 直接运行 `build --force` 会把重建前的索引保存在 `_system/engram.db.bak`，其中可能仍有旧版漏掉的明文。`lint` 也会检查这个文件。如果报告只指向该备份，请将它按敏感数据保管，确认回滚需求后再决定如何处理。

### 从 2.7.1 升级到 2.7.2

沿用 SQLite 结构版本 5。旧库可以直接检索，首次运行 `engram build` 时会补建辅助索引，可能额外占用时间和磁盘空间。

1. 保留旧程序和配置，用旧版 `engram backup <新目录>` 备份知识库。用新版 `engram restore <备份目录> --to <测试库>` 恢复到新目录。
2. 用新版执行 `engram --kb <测试库> upgrade-check` 和 `engram --kb <测试库> lint --json`。使用自定义配置时一并传入 `--config`。核对来源和会话差异后再更新 CLI、客户端 Skill 和 references，重启 MCP。
3. **零变更刷新不会清除历史明文。** 如果旧归档可能含有未遮盖的跨会话引用，请妥善保护备份，确认原始来源完整后，在副本上从来源重建并复核相关快照。单独的无标签引用可能无法通过 `lint` 发现。

### 从 2.7.0 升级到 2.7.1

沿用 SQLite 结构版本 5，无需重建索引。先备份知识库和旧程序，再更新 CLI 和各客户端的 Skill 及 references，重启 MCP。用 `engram clients` 核对 Skill，用 `engram_status` 核对运行中的服务版本。

### 从 2.6.0 升级到 2.7.0

1. 保留旧程序、配置、Skill 和已有解压副本，用旧版 `engram backup <新目录>` 备份知识库。用新版 `engram restore <备份目录> --to <新目录>` 恢复一份测试库。
2. 复制配置。若曾把解压副本单独加到 `sources`，仅在测试配置中移除这一项，并确认仍覆盖原始压缩日志。用新版执行 `upgrade-check`，确认 `ready` 为真且会话差异符合预期后，再运行 `build` 和 `lint --json`。三条命令都要传入 `--config <测试配置>` 和 `--kb <测试库>`。
3. 对照旧库核对相关会话的原文、时间线和项目归属。同一会话可能还有 SQLite 来源，仅凭会话数无法判断原文是否完整。确认无遗漏后再切换程序和配置，移除额外的来源项。对正式库运行 `build` 和 `lint --json`，同步 Skill 并重启 MCP。复核正式库后再决定是否清理解压副本。

如果预检发现原文缺失，先在同一测试配置和测试库上运行 `engram probe --json`，检查 `coverage.failed`、`unsupported_logs` 和 `skipped_files`。同目录的普通日志即使超过大小限制，也会阻止读取同名压缩文件，以免导入过期内容。Codex 压缩主日志中即使只有一行 JSON 解析失败，整份文件也会计入 `coverage.failed`。压缩文件损坏、解压超限或替换前后会话 ID 不一致时，保留原件与已有副本，先核对来源再重试。

### 从 2.3.0 升级到 2.6.0

2.6.0 沿用 SQLite 结构版本 5。分词器已更新，首次运行 `build` 会重新分词并刷新全文索引和聚类缓存，耗时可能比日常增量更新长。未变化的归档来源可复用。2.4 和 2.5 的开发版本也适用以下步骤。

1. 确认原始来源在线，保留旧程序、配置和 Skill。用旧程序执行 `engram backup "$HOME/engram-backup-pre-2.6.0"`，备份到尚不存在的目录。自定义配置或知识库路径时，各步使用相同的 `--config` 和 `--kb`。
2. 在新包解压目录中运行 `./engram --version` 和 `./engram upgrade-check`。确认版本为 `2.6.0`、`ready` 为真且会话差异符合预期。若来源缺失或差异异常，保留旧版并先排查。
3. 按[安装说明](#安装)替换 CLI，运行 `engram build` 和 `engram lint --json`。同步各客户端的 `SKILL.md` 和 `references/`，重启 MCP 服务，按[客户端核对步骤](./references/clients.md#核对客户端版本)确认运行版本和文档指纹。
4. 需要回退时，恢复旧程序和对应的 Skill，用 `engram restore "$HOME/engram-backup-pre-2.6.0" --to "$HOME/engram-restored-2.3.0"` 恢复到新目录。通过 `--kb` 指向该目录，核对数据后再切换。

### 从 2.1.0 升级到 2.3.0

2.3.0 沿用 SQLite 结构版本 5，可直接读取旧记忆。2.2.0 是未单独发布的开发版，其中的记忆候选排序和只读规则审查功能已并入 2.3.0。以下步骤也适用于 2.2.0。

1. 保留旧程序、配置和 Skill，用旧程序执行 `engram backup "$HOME/engram-backup-pre-2.3.0"`，备份到新目录。
2. 在 2.3.0 解压目录中执行 `./engram upgrade-check`。从源码编译时，在仓库根目录执行 `./target/release/engram upgrade-check`。确认 `ready` 为真且会话差异符合预期。
3. 更新共用此库的 CLI、各客户端的 `SKILL.md` 和 `references/`，重启 MCP 服务。若脚本读取 `memory suggest` 的输出，请核对[新增字段和排序变化](./references/commands.md#核对记忆候选和复现次数)。

**旧程序会拒读格式 2 的记忆文件。** 读取不会改写 `_system/memory.json`。只有保存了非 `unknown` 的衰减类型或绑定了落实规则的文件时，才会写入格式 2，历史记录也计入。需要回退时，将升级前的备份恢复到新目录，供旧程序使用。

### 从 2.0.x 升级到 2.1.0

2.1.0 沿用 SQLite 结构版本 5，无需全量重建。保留旧程序、配置和 Skill，先用 `engram backup "$HOME/engram-backup-pre-2.1.0"` 备份到新目录。在解压目录中用新程序执行 `./engram upgrade-check`，确认 `ready` 为真且会话差异符合预期。按[安装说明](#安装)替换程序，同步更新客户端的 `SKILL.md` 和 `references/`。运行一次 `engram build`，让新规则重新解析已收录的 Antigravity 来源，然后重启 MCP 服务。

**回退前请检查手工归属。** 只要通用对话标记或它的撤销记录仍在，`_system/workspaces.json` 就使用格式 2，旧版会拒绝读取。需要回退时，建议用 `engram restore "$HOME/engram-backup-pre-2.1.0" --to "$HOME/engram-restored"` 将升级前的备份恢复到新目录，再让旧版通过 `--kb "$HOME/engram-restored"` 读取。

从 2.0.0 升级且脚本依赖原返回条数时，在 MCP 的 `engram_search` 中显式传 `limit=6`，在 CLI 文本检索中加 `--limit 6`。`engram search "关键词" --json` 默认仍返回最多 6 条。

### 从 1.3.0 升级

从结构版本 4 升至 5 时会从原始会话重建索引。请先接回存放会话的磁盘，保留旧程序、旧 Skill、配置及原始记录。在编译产物目录 `target/release` 或发布包解压目录中用**新程序**备份和预演。自定义路径请给每条命令传入相同的 `--config` 和 `--kb`。备份目录须尚不存在，父目录须已存在。

```bash
./engram probe --json
./engram backup "$HOME/engram-backup-pre-migration"
./engram upgrade-check
```

预演在副本中完成。核对 `ready`、新增和移除的会话数及解析结果。确认来源都在线、差异符合预期后再运行以下命令。

```bash
./engram build
./engram report --json
./engram lint --json
```

构建成功后再替换程序、更新 Skill 并重启 MCP 服务。若触发删除保护，先核对来源路径和挂载状态。只有确认要清理旧会话时才使用 `--allow-prune`。

回退时用新程序执行 `./engram restore "$HOME/engram-backup-pre-migration" --to "$HOME/engram-restored"`，恢复到新目录。还原会校验清单、哈希和 SQLite。然后配套使用旧程序及旧 Skill，指定 `--kb "$HOME/engram-restored"`。1.3.0 不支持新版的记忆和隐私规则。详见[版本记录](./references/changes.md)。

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

安装器会写入内嵌的 Skill，并将 Engram 合并到 `mcp.json`。修改已有配置前会先保存 `mcp.json.bak`。已有备份会保留，后续依次使用 `mcp.json.bak.1`、`mcp.json.bak.2` 等。配置未变化时不重复备份，备份失败时不覆盖原配置。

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

- **数据读取**：自动发现 `~/.codex/sessions/` 下的 `rollout-*.jsonl`、`rollout-*.jsonl.zst` 与 `~/.codex/thread_history_*.sqlite`，跳过后台 `subagent` 转录。要同时读取 `~/.codex/archived_sessions/`，在配置中设置 `"codex_archived_sessions": true`。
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

1. 在 ChatGPT / Claude 网页端进入 **Settings → Data controls → Export data**，下载导出 ZIP，或使用已解压的 `conversations.json`。
2. 在 `~/.engram/config.json` 的 `sources` 中登记路径：
   ```json
   {
     "kb_root": "~/engram-kb",
     "sources": [
       { "agent": "chatgpt", "root": "~/Downloads/chatgpt-export.zip" },
       { "agent": "claude_web", "root": "~/Downloads/claude-export.zip" }
     ]
   }
   ```
3. 运行 `engram probe --json` 检查 `skipped_files`。同时检查 `parse_errors` 和会话数。单个会话 JSON 文件上限为 32 MiB，ZIP 文件和解压后的会话数据各限 256 MiB。详见[导出包要求](./references/clients.md#导出包)。确认来源已识别后，运行 `engram build` 将它们纳入检索。

---

## 日常怎么用？

### 一次查询接续项目或查找历史

在项目根目录运行 `engram recall`，先看上次做到了哪一步、用户改过哪些要求、还有什么待验证。从别处运行时，用 `--cwd /work/reader` 指定项目根目录，也可以用[已配置的别名](#常用进阶配置与自定义)。

```bash
engram recall
engram recall "还有什么没做"
engram recall "为什么选择 SQLite"
engram recall "项目约定"
engram recall "升级后保留原有文件" --intent search --cwd /work/reader
```

默认的 `auto` 按中英文提问选择一种查询，并在结果中标明。也可用 `--intent` 指定 `resume`（接续）、`inbox`（待办）、`decisions`（决策）、`memory`（长期记忆）或 `search`（检索），此时问题只填主题。未命中时不会自动扩大项目范围或放宽匹配条件。

### Git 工作树范围

比如在主工作树讨论过 SQLite，后来切到另一个 Git worktree 修复问题。在新工作树根目录运行下面的命令，就能回查当时的讨论。

```bash
engram recall "为什么选择 SQLite"
engram search "SQLite" --cwd . --worktree-only  # 仅查当前工作树
```

`recall`、`context`、`decisions`、`inbox` 和指定了 `--cwd` 的 `search` 通常查所选目录及其子目录。选中本机 Git 工作树根目录时，Engram 还会查同一仓库中仍可核实的其他工作树及其子目录。独立克隆即使同名或远端地址相同也不会自动合并。显式传入指向工作树根目录的软链接时，查询同时匹配传入路径和真实路径。指定子目录或配置的别名时按原范围查。

只查一个工作树时，指定它的根目录并加 `--worktree-only`。这会排除嵌套在其中的其他有效工作树。MCP 对应 `worktree_only=true`，例如 `engram_recall` 传 `{"cwd":"/work/reader","worktree_only":true}`。单次限定范围时须用目录路径，不能用别名或片段。手工记忆、记忆候选、会话归属和隐私设置仍按原目录处理。详见[识别条件与限制](./references/commands.md#git-工作树范围)。

### 在 AI 客户端里提问

接入 MCP 和 Skill 后，可以直接交代项目范围和需要的证据。

- “接着做 `/work/reader`。先列出我上次改过的要求和还没验证的事项，附上出处。”
- “我记得说过‘升级后保留原有文件’。在这个项目里找到原话，连同当时的答复一起给我看。”

客户端调用 `engram_recall` 时，`cwd` 必填，使用项目绝对路径或别名。省略 `query` 即可接续项目。要查第二个问题中用户的原话，2.1.0 可传 `{"cwd":"/work/reader","query":"升级后保留原有文件","role":"prompt"}`。

### 查找原话与翻页

记得原话中的几个字时，可以直接用 `search`。**省略 `--cwd` 会跨项目检索**，即使你正在项目根目录下运行命令。只查当前项目时加 `--cwd .`。

```bash
# 2.1.0 可以限定发言人。先看一条用户原话
engram search "升级后保留原有文件" --cwd /work/reader --role prompt

# 有更多结果时，保留发言人和项目，跳过第 1 条，最多再读 4 条
engram search "升级后保留原有文件" --cwd /work/reader --role prompt --offset 1 --limit 4

# 只查提到这段话的助手答复
engram recall "升级后保留原有文件" --cwd /work/reader --role assistant

# 忘了项目名，只记得来源和时间时，跨项目找
engram search "升级后保留原有文件" --agent codex --since 90d
```

**明确指定发言人**时，`prompt` 只查用户消息，`assistant` 只查助手消息。两者都需要非空关键词。`recall` 的 `auto` 此时会选择 `search`，也可显式指定 `--intent search`。从预览续查时切换到 `search`，MCP 对应 `engram_search`，例如 `{"cwd":"/work/reader","query":"升级后保留原有文件","role":"prompt","offset":1,"limit":4}`。

**省略发言人**时，像“你上次怎么解决 SQLITE_BUSY”这样的问法会优先找助手答复，也可能返回其他相关消息。查长回复里的连续原话时，程序会按需利用分块位置回到原消息核对。若提示用户和助手都提到同一段文字，用 `show --at` 核对发言人，再从同一会话的时间线查看前后文。

| 查询方式 | 默认返回 | 如何指定条数 |
| --- | --- | --- |
| `engram recall` 和 `engram_recall` 选中 `search` 时 | 1 条预览。CLI 加 `--json` 仍返回 `intent` 和 `text` | 翻页用 `search` 或 `engram_search` |
| `engram search "关键词"` | 1 条文本预览 | 指定 `--limit` 可看详细列表，范围为 1–100 |
| `engram_search` | 1 条预览，必填 `query` | `limit` 为 1–20，多条时显示详细列表。`offset` 为 0–500 |
| `engram search "关键词" --json` | 仍在 `hits` 中返回最多 6 条，兼容已有脚本 | `--limit` 为 1–100 |
| `engram search` 不带关键词 | 最近的会话，最多 6 条 | `--limit` 为 1–100 |

`offset` 从 0 开始，表示跳过多少条结果。翻页时保留原查询和所有筛选条件。刷新索引或调整会话归属后，排序可能变化，请从第一页重查。

首页未命中时，先看有无未索引变化，再按提示核对项目归属、日期、客户端、标签或发言人。`search --json` 中的 `empty_hint` 提供可用线索。库中有未归属会话，并不代表其中一定有目标消息。

#### 精确回查原消息

预览中的省略号可能连接同一条消息的不同片段。引用原话前，从**同一条结果**复制完整会话 ID 和带校验码的引用，分别赋给 `session_id` 和 `reference`。

```bash
engram show "$session_id" --at "$reference"

# 没有精确引用时，按关键词查看相邻消息
engram show "$session_id" --mode timeline --query "升级后保留原有文件" --max-tokens 1200
```

| JSON 来源 | 会话 ID | 传给 `--at` 的引用 |
| --- | --- | --- |
| `search --json` | `hits[].canonical_id` | `hits[].reference`，能定位到正文时提供 |
| `context --brief --json` | `items[].session_id` | `items[].reference` |
| `memory suggest` 的每条证据 | `[].evidence[].session_id` | `[].evidence[].reference` |
| `decisions --json`、`inbox --json` | `events[].session_id` | `events[].reference`。直达待办关键词命中处用 `events[].query_match.reference` |

MCP 用 `engram_show(session_id=hit.canonical_id, at=hit.reference)`。`--at` 自动使用 `timeline`，不能与 `--query` 同用。校验失败时请重新检索，单纯追加消息不影响原引用。旧字段 `match_location` 和 `location` 仍可用，回查时会提示未校验。详见[精确回查](./references/commands.md#精确回查)。

### 项目长期记忆

```bash
engram memory suggest --cwd .
engram memory suggest --rules --since 30d
engram memory suggest --rules --target .agents/skills/example/SKILL.md
```

`suggest` 从项目最近 24 个会话各检查最近 16 条用户消息，归并相同短句后按优先级列出最多 20 条。近 30 天内至少有 3 条用户消息提及同一短句，且分属至少 2 个会话时，标为 `recommended`。你也可以核对只说过一次的明确约定。

`--rules` 只看跨会话重复的规则、流程、踩坑经验和用户纠正。默认对照项目根目录的 `AGENTS.md`，可用 `--target` 选择项目内的规则或 Skill 文件。先[核对原话和建议差异](./references/commands.md#只读审查项目规则和-skill)，再决定是否修改。Engram 不会改写这些文件。

确认要保留的记忆后，用 `add` 保存。

```bash
engram memory add storage "本项目继续使用 SQLite" --kind decision
engram memory list
engram recall --intent memory
```

`add` 可加 `--session "$session_id" --at "$reference"` 关联项目内原话。同一项目的同一主题沿用同一个键，如上例的 `storage`。类别支持 `preference`、`rule`、`decision`、`pitfall`、`workflow`、`background`。

`engram memory list` 输出 JSON，列出全部记录和来源。`engram recall --intent memory` 只显示有效记忆，可按键或正文中的连续文字筛选。用 `recall` 接续项目时，预算充足就会留出最多约三分之一的篇幅给相关记忆。

修改记忆只能通过 CLI，写入范围限定为单个根目录，默认当前目录，可用 `--cwd` 指定。将完整记忆 ID 赋给 `mid` 后，按需[修订、停用或删除记录](./references/commands.md#项目长期记忆)。

| 操作 | 命令 |
| --- | --- |
| 修订并保留历史 | `engram memory replace "$mid" storage "修订后的决定" --kind decision` |
| 停用并保留历史 | `engram memory revoke "$mid"` |
| 永久删除这条记忆，保留原始会话 | `engram memory forget "$mid" --apply` |

#### 核实长期记忆

同一项目同一键有多个当前值时全部列为冲突。用 `engram memory confirm "$mid"` 选择其中一个或重新启用已撤销的记录，同键其他当前值转为已替代。已过期记忆须用 `replace` 明确修订。替代和确认保留历史，撤销不会让旧值自动复活。

新增或修订可用 [`--decay-type`](./references/commands.md#核实长期记忆) 说明记忆为什么可能失效。例如 `--decay-type dependency --version-is 2.0.1` 表示判断依赖项目版本，并要求清单版本等于 2.0.1。原因不明时默认 `unknown`，Engram 不会推算到期日。

`--expires 2027-06-30` 表示有效至本地当天结束。还可选一个核实条件，除 `--version-is` 外，`--file src/lib.rs` 要求项目内文件存在，`--commit 479612d` 要求该提交在当前 HEAD 的历史中。再次读取时重新核实。来源失效、条件不符或无法核实时显示 `pending`，不会作为有效记忆返回。修订时重新指定所需的来源、衰减类型、期限和条件。

#### 折叠已落实的规则

遇到反复出现的问题，优先改进代码或 API，其次用测试、lint 或 CI 检查，最后再考虑补充文字规则。确认某条有效的 `rule` 或 `pitfall` 已有检查覆盖后，可[绑定对应文件](./references/commands.md#折叠已落实的规则)。以下以 Engram 仓库中的测试为例，`mid` 为该记忆的完整 ID。

```bash
engram memory enforce "$mid" --kind test --target tests/memory.rs --symbol expiration_and_file_checks_are_derived_at_read_time
engram memory list
engram lint --json
```

文件指纹未变时，`recall` 的 `memory` 和 `resume` 会折叠正文。文件变化、丢失或无法读取时，仍有效的规则恢复展示并提示复核。Engram 不执行测试，也不改项目文件。人工核对后可再次 `enforce` 更新指纹，或用 `engram memory unenforce "$mid"` 解除绑定。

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

### 使用专项命令

用 `context` **按时间、客户端或主题接续项目**。加 `--brief` 汇总多条会话，保留原话引用。若能确定单个本机目录，`context --brief` 和 `recall` 接续项目时还会单独列出可读取的项目版本、Git 提交和变更条目数。历史中的验证报告仍需结合当前代码核实。

```bash
engram context --brief --cwd /work/reader --since 30d --agent codex --json
engram context "登录态 崩溃" --cwd /work/reader --max-tokens 1200
```

`context` 默认最多选 3 个会话，`--limit` 可设为 1–8。带关键词时先从同一范围内检查最多 8 条候选，优先保留与主题相关的用户修正，再按条数截取。

`context` 和 `recall` 的默认文本预算为 1,200 Token，`recall` 追溯决策时为 2,000。CLI 用 `--max-tokens` 调整，最高 12,000。MCP 用 `max_tokens`，最高 6,000。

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

待办默认匹配连续短语。`--all-terms` 要求所有词出现在同一条陈述中，顺序不限。**匹配任一关键词只能手动开启，空结果不会自动放宽条件。** 例如 `engram inbox --query "构建 编译" --any-term`，MCP 对应 `engram_inbox` 的 `any_term=true`。翻页和展开详情时保留原开关。`--all-terms` 与 `--any-term` 互斥。

待办与决策用 `--cursor` [逐页查看证据](./references/commands.md#逐页查看证据)，保留原查询和筛选条件，复制最新游标。查看和翻页不会写入[个人标记](./references/commands.md#管理个人标记)或推进[检查点](./references/commands.md#保存与撤销检查点)。待办为空时可[检查筛选条件和扫描范围](./references/commands.md#检查待办搜索的空结果)。

**展开会话、浏览主题和维护索引**

`show --mode timeline` 按来源顺序展示相邻消息。带 `--query` 且预算至少为 400 Token 时，会尝试补入同轮答复和相关结论、修正。若来源标明回复阶段，可区分进度和最终答复。顺序未知时不要根据角色推断先后。`full` 按角色分组展示已归档的脱敏正文。

```bash
engram search "内存泄漏" --tag rust
engram show "$session_id" --mode conclusions
engram show "$session_id" --mode full --query "内存泄漏" --max-tokens 1200
engram topics
engram read-topic rust --filter "FTS5"
engram related sqlite --limit 10

engram build                    # 增量更新
engram build --force            # 强制全量重建
engram stats                    # 查看各客户端会话数、压缩比与门禁状态
engram report --json            # 按客户端检查归档质量
engram lint                     # 扫描疑似凭据、检查结构并列出需复核的记忆
```

单条消息最多归档 262,144 个字符，超长时保留首尾并标记截断。`--unlimited` 只解除 CLI 输出预算，无法恢复入库前已裁掉的内容。普通 JSONL 文件上限为 256 MiB，每行上限为 4 MiB。DSH 日志和冷归档使用[各自的大小限制](./references/clients.md#deepseek-harnessdsh)。

### 手工指定会话所属项目

如果 `search` 能找到一条旧会话，项目里的 `context` 却找不到，可以先检查会话的工作目录。下面以缺少目录的 Codex 会话为例，将 `codex:example` 换成列表中的完整会话 ID。

```bash
engram workspace list --missing --agent codex --json
engram workspace bind 'codex:example' --cwd /work/reader
engram context --cwd /work/reader
```

绑定后，`search --json` 的 `cwd` 是当前查询使用的目录，`original_cwd` 保留来源记录的目录。目录填错时，用正确的路径再次执行 `bind`。

如果项目搬过目录，用 `engram workspace related --cwd /work/reader` 查看哪些目录共享别名、存在手工改绑或收录了同一会话的副本。它只提供直接关联的线索，不会自行合并同名项目或扩大检索范围。

对不属于任何项目的会话，执行 `engram workspace general 'codex:example'` 标为通用对话。它仍可跨项目检索，不再出现在项目结果、`list --missing` 和 `review` 中。使用前请留意[旧版兼容性](#从旧版升级)。

运行 `engram workspace unbind 'codex:example'` 可清除手工标记，恢复来源记录的目录。`engram workspace undo 'codex:example'` 可撤销这条会话最近一次变更。每条会话只能撤销一步。

`engram workspace list` 默认列出手工绑定。绑定单独保存在本机的 `<kb_root>/_system/workspaces.json`，不会修改原始对话或索引中的来源目录。`engram build --force` 也会保留绑定。路径、别名和离线会话的处理见[命令速查](./references/commands.md#手工指定会话所属项目)。

如果待处理的会话较多，可以导出一份核对清单。

```bash
engram workspace review --cwd /work/reader
engram workspace review --export review.json
# 逐条核对归属，确认无误后再把该条的 approved 改为 true
engram workspace apply review.json
engram workspace apply review.json --confirm
```

只有最后一条命令会写入绑定。要在清单中标记通用对话，将该条的 `cwd` 设为 `null`，将 `general` 和 `approved` 都设为 `true`。清单含本地路径和已脱敏的会话摘要，请妥善保管。详见[批量核对](./references/commands.md#批量核对)。

Antigravity 会话声明了唯一、明确的项目目录时，建库会读取该目录。Codex 命令和 Antigravity 工具的工作目录仅供人工核对。

`review --cwd` 支持目录、路径片段和别名。它只筛选显示的证据，多个目录造成的冲突仍需人工判断。若希望只导出当前项目的相关条目，请在同一次 `review` 调用中同时指定 `--cwd` 和 `--export`。

### MCP 工具一览（`engram mcp`）

`engram_recall`、`engram_context`、`engram_inbox` 和 `engram_decisions` 的 `cwd` 必须传项目绝对路径或已配置的别名。传 `.` 或未配置的短名称会返回参数错误。`engram_search` 仍支持路径片段。各工具的可选参数见 [MCP 工具速查](./references/commands.md#mcp-工具engram-mcp)。

| 工具名 | 用途 |
|---|---|
| `engram_status` | 查看 `gate.status`、`has_unindexed_changes`、归档质量 `health` 与客户端来源 |
| `engram_refresh` | 增量刷新索引与多标签 Wiki。每批 JSON-RPC 请求最多刷新一次，含自动刷新 |
| `engram_recall` | 省略 `query` 接续项目，传入问题自动选择查询，也可用 `intent` 指定。带 `role` 时按发言人检索 |
| `engram_context` | 用 `brief=true` 汇总多条会话，可按 `query`、`since`、`agent` 筛选 |
| `engram_inbox` | 查看待办、个人标记和检查点以来的变化（`view="changes"`）。`summary` 看摘要，`compact` 看精简清单，`item` 展开单项，三者互斥 |
| `engram_decisions` | 用 `query` 指定主题，按需选 `overview` 看分类概览、`kind` 或 `kinds` 筛选类型、`status` 看历史状态 |
| `engram_search` | 按 `query` 检索，可用 `role` 限定发言人，省略 `cwd` 时跨项目。默认预览 1 条，用 `offset` 和 `limit` 续查 |
| `engram_show` | 传 `session_id` 和 `at` 精确回查，或在 `timeline` 和 `full` 模式下用 `query` 查找关键词 |
| `engram_read_topic` | 传 `topic` 读取主题页，按 `read_hint` 提示用 `filter_query` 筛选 |
| `engram_related` | 传 `entity` 查看常与它一起出现的实体和主题 |

CLI 修改绑定后，使用同一知识库的 MCP 服务在下次查询时就能读到新目录，无需刷新或重启。MCP 没有修改绑定的工具。

`engram_status` 不刷新索引。若 `has_unindexed_changes` 为真，已启用的库可用 `engram_refresh` 更新。休眠中的库有待索引变化时，下次查询可能自动刷新并写入本地知识库。按 Skill 使用时，每次会话最多刷新一次，自动刷新也计入。

---

## 常用进阶配置与自定义

编辑 `~/.engram/config.json` 可指定项目别名、领域词和同义词。更改索引配置后运行 `engram build`，重启常驻 MCP 服务以加载新配置。

```json
{
  "kb_root": "~/engram-kb",
  "sources": [],
  "sources_only": false,
  "codex_archived_sessions": false,
  "worktree_only": false,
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

- 设 `"worktree_only": true` 可默认关闭工作树自动合并。无需重建索引，修改配置后重启常驻 MCP 服务。
- `workspace_aliases` 把一个别名映射到一个或多个项目根目录，无需重建索引。上例中 `engram context --cwd reader` 只匹配列出的两个目录及其子目录，不自动加入其他工作树。CLI 的 `context` 和 `search` 会把未配置别名的短名称按路径片段匹配，同名项目请用绝对路径。`workspace bind` 只能使用指向单个目录的别名。
- `domain_words` 可添加项目名、内部框架或专有名词，防止中文分词器切碎。
- `synonyms` 可添加业务同义词组，用中文名检索英文代码会话。
- `ENGRAM_CONFIG` 指定配置文件。未显式指定配置时，`ENGRAM_KB` 可覆盖默认知识库目录。也可直接传 `--kb` 指定目录。

用 `engram <子命令> --help` 查看完整参数。以下文档可按需查阅。

- [references/clients.md](./references/clients.md) — 15+ 客户端全平台发现路径
- [references/commands.md](./references/commands.md) — CLI 与 MCP 参数、预算、退出码和 `config.json` 速查
- [SKILL.md](./SKILL.md) — Agent 侧标准操作规程

---

## 性能与检索质量基准

### 工具与 Skill 的固定开销

下表仅记录 2.0.0、2.0.1 和 2.1.0 的历史测量结果。三个版本都提供 10 个 MCP 工具。2.1.0 在原有检索入口增加了发言人筛选。按 `o200k_base` 对同一版本的 `SKILL.md` 全文和 `tools/list` 返回的 `tools` 数组分别计数，数组使用 UTF-8 紧凑 JSON。

| 完整加载一次 | 2.0.0 | 2.0.1 | 2.1.0 |
| --- | ---: | ---: | ---: |
| Skill 全文 | 1,964 | 1,090 | 1,094 |
| MCP 工具定义 | 2,825 | 1,949 | 1,973 |
| 合计 | 4,789 | 3,039 | 3,067 |

客户端可能延迟加载工具、只读部分 Skill 或复用缓存。表中数字只适用于完整加载一次的情况。每次检索的返回量取决于命中内容和展开次数。需要多条结果时，直接指定条数可以少一次往返。

### 用合成数据检查性能

以下命令使用合成数据在本机运行，无需读取个人对话。

```bash
engram bench --sessions 250
engram bench --sessions 10000   # 本机万级会话压力测试
```

基准在同一进程中运行。`测试数据生成` 单独统计生成会话内容和写入源文件的时间。`全量建库耗时` 和 `零变更刷新耗时` 从调用建库函数到返回，包含收尾工作，可能略高于上方按整数毫秒显示的建库内部计时。

`命中检索合计` 累加 5 次检索的实际耗时。会话不足 5 条时，查询次数等于会话数。`未命中检索合计` 累加一词、六词查询各 3 次的耗时。两项合计都不包含结果核对、额外质量评测、Lint 或清理。独立启动 CLI 还会产生进程启动等开销。比较版本时，请使用相同设备、构建模式和会话数。

无命中检索单独统计一词和六词查询各三次的中位数，覆盖全文索引和子串回退。真实库的 `build --json` 还提供 `source_record_changes` 和 `secret_scan_bytes_reused`，便于区分会话写入、来源记录变更和脱敏扫描复用。字段口径见[命令速查](./references/commands.md#cli-命令)。

增量脱敏会识别 JSON 中的 Unicode 转义、转义换行和不同写法的凭据字段。如果只有合并多段消息后才能识别某个值，下次扫描会重新解析该来源，确保其他会话中的引用也能遮盖。扫描缓存不保存明文凭据。脱敏规则升级后，首次构建会重新核对旧缓存。规则和来源都未变化时，日常刷新不会重复改写归档正文。单独的无标签引用可能无法通过 `lint` 发现，详见[升级步骤](#从旧版升级)。

对至少有 64 个会话的归档，`build` 会为子串补查建立辅助索引。每组最多 64 个连续的文档编号共用一张约 4 KiB 的位图。位图只用于排除不可能命中的组，候选仍按原文和查询范围逐条核对。旧库可以直接检索，下一次构建时补建索引。库中至少有 16 组数据且校验完整时，还可以排除不存在的两个 ASCII 字符、单个三字节字符，以及部分带空格的助手引文。每组额外保存约 1.2 KiB 的位图和校验信息。缺少索引、校验失败或无法确定时，仍会按原有方式扫描。

从 64 个会话起，`build` 还会在同一 SQLite 文件中保存排序所需的脱敏摘要，单条最多 3 KiB。普通检索命中较多时可直接用摘要评分，仍会取回当前页的会话。按发言人筛选、摘要缺失或损坏、需要核对助手原文时，会读取会话记录。如果合并消息或转换大小写会让摘要触发敏感信息规则，则跳过该条摘要，照常用会话记录评分。旧版程序更新会话时，数据库触发器会同步清除对应摘要。

普通关键词命中较多时，检索器每 256 个文档编号保存一组时间信息，并分别记录标题、摘要和助手回复样本可能包含的片段。根据这些信息估算最高得分，只有确定排不到当前页的候选才会跳过。同分候选仍会参与排序。需要查证完整引文时，还会取回原消息重新核对。

新建或重建时，对文档编号从 1 开始且连续的 1,536 至 250,000 个会话，程序会尝试保存常用词的加权词频。词频表使用词的摘要作为键，最多选取 128 个词。普通检索中，只有文档长度相同、每个查询词的加权次数也相同的记录才会共用 SQLite 计算的 BM25 分数。修改记录会使对应的词频块失效。小批量更新时，程序在写完标签后尝试从全文索引恢复受影响的块。单次最多修复 16 块，每块最多 1,024 条记录。超出处理范围、遇到不支持的字符或校验失败时，检索器会交给 SQLite 直接计算。

旧库可以直接检索。升级后首次运行 `engram build` 会补建缺少的子串索引和排序摘要，即使没有新增会话，也可能多用一些时间和磁盘空间。常用词的词频表仅在符合条件的全量建库时创建。旧库没有词频表也能检索。新建或重建数据库时，如果发现至少 1,024 份输入文件，会使用 16 KiB 的 SQLite 页。原地更新保留已有库的页大小。

Top-5 命中率统计前 5 条结果中包含预期工作区的查询占比。基准还检查长正文中段关键词能否定位并在 `full` 模式展开，以及分页拼接能否与一次查询一致且无重复。评测未通过时命令以非零状态退出。这些检查覆盖合成样本，实际检索质量还取决于你的语料和词表。

首条证据评测分别验证原话、改述、引用恢复和询问修正时的旧值误召回。样本数量小，适合回归对照，不能代表实际任务命中率。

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

## 还能改进什么

| 现有局限 | 现在怎么做 | 值得改进的地方 |
| --- | --- | --- |
| 常见短语可能命中太多会话，只有部分候选会回查长回复 | 补充上下文关键词，或指定 `--role assistant` 和项目目录 | 分别评测原话、改述和长回复中段的命中率 |
| 双方都说过同一句话，单条引用无法证明谁先提出 | 用 `show --at` 核对原消息、先后顺序及后续修正 | 在来源保留时序时，帮助区分最初陈述和后续转述 |
| 目录迁移缺少直接证据时，旧会话可能仍在原目录 | 用 `workspace related` 查看线索，再按需[调整会话归属](#手工指定会话所属项目) | 为更多客户端提取可核实的项目目录 |

---

## 致谢与 License

- 本项目受 [dseasea-byte/super-larder](https://github.com/dseasea-byte/super-larder) 的核心思想（零模型 CPU 抽取 + 经济回本门禁 + 原文可溯源）启发，采用 Rust 从零重新架构与实现。
- 开源协议：[MIT License](./LICENSE)
