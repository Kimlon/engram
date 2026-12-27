# 支持的 AI 客户端与全平台发现

运行 `engram probe` 可只读查看本机已发现的客户端与来源。从 2.6.0 起，同一客户端的根目录重叠时，相同文件路径只在最先发现它的根目录下计数，仍列出其他来源根目录。不同文件中同一会话可能重复计数，建库时按完整会话 ID 去重。

| 客户端 | 标识 | 默认发现路径（macOS / Linux / Windows） |
|---|---|---|
| **Antigravity** | `antigravity` | `~/.gemini/antigravity/brain/<conv-id>/.system_generated/logs/transcript.jsonl` |
| **Codex CLI / Desktop** | `codex` | `~/.codex/sessions/**/rollout-*.jsonl` 和 `rollout-*.jsonl.zst` |
| **Codex Desktop 实时库** | `codex` | `~/.codex/thread_history_*.sqlite`（关联同目录的 `state_*.sqlite` 与 `sqlite/codex.db`） |
| **DeepSeek Harness** | `dsh` | `$DSH_HOME/sessions/<项目>/<会话>/session[.vN].jsonl[.zstd]` |
| **DeepSeek Harness 可选 SQLite 后端** | `dsh` | `$DSH_HOME/sessions/.segments/sessions.sqlite`（含 `sessions.sqlite.cold/` 冷归档） |
| **Claude Code** | `claude` | `~/.claude/projects/**/*.jsonl`（自动跳过 `isSidechain` 子代理） |
| **Gemini CLI** | `gemini` | `~/.gemini/tmp/*/chats/*.json` |
| **Qwen Code / iFlow CLI** | `qwen` | `~/.qwen/tmp`、`~/.iflow/tmp` |
| **WorkBuddy / CodeBuddy** | `workbuddy` | `~/.workbuddy/projects/*/*.jsonl`（自动关联 `~/.workbuddy/workbuddy.db` 真实标题与 cwd）、`~/.codebuddy/projects/*/*.jsonl` |
| **GitHub Copilot Chat** | `copilot` | VS Code / Cursor / Windsurf / VSCodium / Trae / Qoder / Kiro 的 `User/workspaceStorage/*/chatSessions/*.json`（自动覆盖 macOS `Library/Application Support`、Linux `~/.config`、Windows `%APPDATA%`） |
| **Cline / Roo Code** | `cline` | 上述编辑器的 `User/globalStorage/{saoudrizwan.claude-dev,rooveterinaryinc.roo-cline}/tasks/*/api_conversation_history.json` |
| **Continue** | `continue` | `~/.continue/sessions/*.json` |
| **OpenCode** | `opencode` | `~/.local/share/opencode/storage/message/<sid>/*.json` |
| **ChatGPT 官方导出** | `chatgpt` | `conversations.json`（含 `mapping`）或指定 ZIP 文件 |
| **Claude Web 官方导出** | `claude_web` | `conversations.json`（含 `chat_messages`）或指定 ZIP 文件 |
| **aider** | `aider` | `.aider.chat.history.md` |
| **任意自定义 Agent** | `generic` | 含 `role`/`sender` + `content`/`text` 的 JSON / JSONL |

用表中的标识限定客户端，例如 `engram inbox --agent codex --view review`。回查近期会话范围外的[个人标记](./commands.md#管理个人标记)时，同样遵守客户端筛选条件。若保存检查点时指定了 `--agent codex`，下次用 `engram inbox --agent codex --since-last` [查看待办变化](./commands.md#查看待办变化)。省略 `--agent` 时，跨客户端查询使用独立的检查点。

## 核对客户端版本

```bash
engram clients
engram clients --home /path/to/test-home
# 从目标客户端的同一次 engram_status 取 server_version 和 skill_bundle
engram clients --mcp-version "$server_version" --mcp-bundle "$skill_bundle"
```

`clients` 只读比较当前 CLI 内嵌的 `SKILL.md`、`references/clients.md`、`references/commands.md` 与本机副本，不启动 MCP、不安装或更新文件。返回 JSON 中的 `cli_version` 和 `skill_bundle` 标识当前 CLI 及内嵌文档。

- `skills` 检查 `~/.<客户端>/skills/engram` 下的 Codex、Claude、Gemini、WorkBuddy、CodeBuddy、DSH 副本，另以 `gemini_config` 检查 `~/.gemini/config/skills/engram`。默认读取 `CODEX_HOME` 和 `DSH_HOME` 的自定义目录。指定 `--home` 后只查该主目录下的标准位置。
- 各副本列出 `version`、`files` 及整体 `status`。三份文件完全一致为 `match`，全部缺失为 `missing`，读取异常为 `unreadable`，部分缺失或内容不同为 `drift`。副本存在不能证明客户端已加载它。
- `mcp` 默认为 `unknown`。仅传版本且一致为 `version_only`，版本和内嵌文档指纹都一致为 `match`，不同为 `drift`。`--mcp-bundle` 必须搭配 `--mcp-version`。替换 CLI 后，已运行的 MCP 可能仍是旧版，重启后从目标客户端重新核实。

## 目录核对依据

`engram workspace review` 只读核对未归属会话，不刷新索引。多个候选目录标为 `conflict`，来源签名变化、目录证据不可靠或涉及已排除项目时标为 `unavailable`。需要人工核对并批准后，才用 [`workspace apply --confirm`](./commands.md#批量核对) 写入绑定。

- Codex JSONL 要求唯一的 `session_meta`，优先核对 `payload.id`，缺失时核对 `payload.session_id`，排除子代理。`payload.source.subagent` 为 `false` 或 `null` 时可继续核对。目录取自 `turn_context.payload.cwd` 等结构化元数据。
- Gemini 的 `chats/*.json` 主会话须匹配 `sessionId` 或旧字段 `session_id`。两者同时存在时不推荐目录。核对 `chats` 父目录下 `.project_root` 内的绝对路径，要求其 SHA-256 与 `projectHash` 一致。无标记时不推荐，不匹配时标为 `unavailable`。
- Antigravity 建库时仅以一致、具体的会话目录声明作为原始目录。已完成的工具调用中的工作目录只供复核。

## Codex

- 2.7.0 起支持直接读取 Zstandard 压缩的 `rollout-*.jsonl.zst`。同一目录下同名的普通日志优先。压缩日志流式解压，不另存副本，解压后最多 256 MiB（含图片）。单行超过 4 MiB 时仅省略 `image_url` 内嵌图片的 Base64 数据，其余内容含换行仍限 4 MiB。增量构建复用未变化的文件缓存，压缩文件变化时从头读取。
- 默认不扫描 `~/.codex/archived_sessions/`。在 `~/.engram/config.json` 中设置 `"codex_archived_sessions": true` 可将它加入默认来源。若 `sources_only` 为 `true`，仅扫描显式来源，需在 `sources` 中添加 `{"agent": "codex", "root": "~/.codex/archived_sessions"}`。
- 从 1.3.1 起，SQLite 中的助手回复优先读取 `agentMessage.text`，为空时读取 `content` 的文本块。按 `rollout_ordinal` 保留顺序，来源提供阶段时区分进度和最终答复。
- `sqlite/codex.db` 可提供标题和工作目录。`state_*.sqlite` 按数字版本从新到旧补全缺失的 `cwd`，并帮助排除子代理线程。JSONL 同时有 `id` 和 `session_id` 时以线程 `id` 为准。子代理可能与父会话共享 `session_id`。旧客户端可缺少状态库。已有状态库无法读取时会报错，避免把已排除的会话纳入检索。
- 增量构建也检查 SQLite 的 WAL，能识别尚未写回主库的变化。未压缩的 Codex JSONL 前缀通过 SHA-256 校验后只解码追加记录。旧日志缺少换行、元数据或可用时间戳，存在待去重的用户事件，或已知前缀被改写时，重新解析整个文件。脱敏扫描期间仍可追加新记录，扫描范围之外的内容会在后续刷新时处理。已扫描部分在解析前被改写时，本轮跳过该文件并报告错误。
- 对以换行结束、至少 64 KiB 的未压缩 Codex JSONL，1.7.0 起保存文件路径摘要、已扫描长度、引入敏感值的行偏移和校验值。缓存不含凭据明文。下次仍读取和校验整个已知前缀，在内存中重读相关行以恢复跨文件脱敏上下文，再扫描新增内容。改写、截断、偏移损坏或规则变更时重新扫描。

## 日志大小与截断

除 DSH 外，单个 `.jsonl` 文件上限为 256 MiB，逐行读取时每行最多 4 MiB（含换行符）。单行超限时会报告该文件读取失败，增量构建保留此前的有效归档。单个 `.json` 文件和 aider 的 `.aider.chat.history.md` 各限 32 MiB，读取时也检查实际字节数。

OpenCode 的整个 `message/` 目录按一个来源单位处理。发现消息、`info/` 或 `session/` 中需要读取的 JSON 超限时，跳过整个消息目录，避免用不完整的记录覆盖旧会话。用 `engram probe --json` 的 `skipped_files` 查具体文件。若任一显式来源因超限被全部跳过，`explicit_roots_all_skipped` 会列出该根目录，`probe` 和 `build` 都返回退出码 1。修复超限文件后再构建。

读取外部客户端 SQLite 数据库前会检查文件类型和大小。每个数据库必须是普通文件，最大 2 GiB，Codex 的 `sqlite/codex.db` 和 `state_*.sqlite` 也适用。连接使用只读模式并设置 `query_only=ON`、`trusted_schema=OFF`，仍可读取 WAL 中已提交的记录。

单条消息最多归档 262,144 个字符。超长消息保留首尾，中间有截断标记。`engram report --json` 的 `health` 按客户端统计截断消息和超限文件。增大查询预算无法恢复已截掉的正文。

## DeepSeek Harness（DSH）

`DSH_HOME` 默认为 `~/.dsh`。如果 DSH 使用了自定义目录，运行 Engram 时也要设置同一个环境变量，或在 `sources` 中指定会话目录。

- 同一会话目录保留多代日志时，读取版本号最高的一代。支持 v0–v4 的普通 JSONL 和 Zstandard 压缩日志，如 `session.v4.jsonl.zstd`。
- 支持 SQLite v2/v3 的事件行存储。使用旧版 v1 数据库时，需先由 DSH 升级。增量构建会检查数据库、WAL 和冷归档的变化。迁移后若保留原日志，`probe` 可能在两个来源中分别统计同一会话，建库时按会话 ID 去重。
- 普通日志解压后上限为 64 MiB，SQLite 冷归档解压后上限为 256 MiB，单行上限为 4 MiB。损坏或超限时会报告错误，Engram 不会改写源日志。
- 只归档用户输入和助手回复中的文本，跳过系统提醒、工具调用及结果、推理过程和子代理会话。用 `engram search "关键词" --agent dsh` 限定检索范围。

## 日志覆盖

`engram probe --json` 逐个解析来源，顶层及 `sources[]` 都有 `coverage`。每个来源文件只计一类。OpenCode 的消息目录按一个来源单位计。

- `parsed` 含至少一个解析出的会话。一个文件可含多个会话。建库还会去重并应用隐私策略。
- `subagent` 只有排除结果或未产生会话且检测到子代理标记，适用于 Codex、Claude Code 侧链和 DSH 独立日志。
- `empty` 为空或没有可归档对话。`failed` 为解析器报错。普通 Codex JSONL 仍能在部分行损坏时保留有效对话。压缩 Codex 主日志采用更严格的校验，任一非空行解析为无效 JSON 时整份失败，计入 `coverage.failed`，避免用不完整的压缩副本替换历史。
- 四项相加等于 `files`。超限的 `skipped_files` 和未支持的压缩日志另计。

`probe --json`、`report --json` 和 MCP `engram_status` 都返回 `unsupported_logs.total` 与按客户端汇总的 `by_agent`。依据已知目录、日志文件名和压缩后缀（例如 Claude 的 `.jsonl.zst`）提示，不能发现所有新格式。汇总不含文件名或正文。后两者不会为统计重新解析日志。遇到同名未支持的压缩替代文件，先保留原日志和旧库，核对格式再构建。

Claude Code 普通 JSONL 首次升级会重新解析。未改写、以换行结尾且含时间戳的完整前缀，可在后续追加时复用。前缀改写、截断、脱敏改变内容或解析状态不完整时重新读取。

## 导出包

在 `sources` 中用 `chatgpt` 或 `claude_web` 明确指定 ZIP 文件路径。不会批量导入目录里的 ZIP。读取同一目录内的 `conversations.json` 或从 0 或 1 开始连续编号的 `conversations-N.json`，不解压附件、不落地中间文件。支持未压缩和 Deflate。每条会话须有唯一原生 ID。分卷缺号、混用、损坏、重复 ID 和超限都会报错。

ZIP 最多 16,384 个条目，文件和解压后的会话 JSON 总量分别不超过 256 MiB，每个会话 JSON 文件最多 32 MiB。首次导入无法从连续编号判断是否缺了末卷，请核对导出会话数。同路径替换时默认阻止丢失已归档会话 ID 的更新。

## 添加自定义来源

在 `~/.engram/config.json` 的 `sources` 中添加目录或导出文件。默认还会发现内置来源。只收录指定来源时设置 `sources_only` 为 `true`。

```json
{
  "kb_root": "~/engram-kb",
  "sources": [
    { "agent": "dsh", "root": "~/my-dsh/sessions" },
    { "agent": "chatgpt", "root": "~/Downloads/chatgpt-export.zip" },
    { "agent": "generic", "root": "~/my-agent/transcripts" }
  ]
}
```
