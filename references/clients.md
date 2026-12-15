# 支持的 AI 客户端与全平台发现

运行 `engram probe` 可零写入查看本机已发现的所有客户端与会话数。

| 客户端 | 标识 | 默认发现路径（macOS / Linux / Windows） |
|---|---|---|
| **Antigravity** | `antigravity` | `~/.gemini/antigravity/brain/<conv-id>/.system_generated/logs/transcript.jsonl` |
| **Codex CLI / Desktop** | `codex` | `~/.codex/sessions/**/rollout-*.jsonl` |
| **Codex Desktop 实时库** | `codex` | `~/.codex/thread_history_1.sqlite`（自动关联 `sqlite/codex.db` 标题与 cwd） |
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
| **ChatGPT 官方导出** | `chatgpt` | `conversations.json`（含 `mapping`） |
| **Claude Web 官方导出** | `claude_web` | `conversations.json`（含 `chat_messages`） |
| **aider** | `aider` | `.aider.chat.history.md` |
| **任意自定义 Agent** | `generic` | 含 `role`/`sender` + `content`/`text` 的 JSON / JSONL |

## DeepSeek Harness（DSH）

`DSH_HOME` 默认为 `~/.dsh`。如果 DSH 使用了自定义目录，运行 Engram 时也要设置同一个环境变量，或在 `sources` 中指定会话目录。

- 同一会话目录保留多代日志时，读取版本号最高的一代。支持 v0–v4 的普通 JSONL 和 Zstandard 压缩日志，如 `session.v4.jsonl.zstd`。
- 支持 SQLite v2/v3 的事件行存储。使用旧版 v1 数据库时，需先由 DSH 升级。增量构建会检查数据库、WAL 和冷归档的变化。迁移后若保留原日志，`probe` 可能在两个来源中分别统计同一会话，建库时按会话 ID 去重。
- 普通日志解压后上限为 64 MiB，SQLite 冷归档解压后上限为 256 MiB，单行上限为 4 MiB。损坏或超限时会报告错误，Engram 不会改写源日志。
- 只归档用户输入和助手回复中的文本，跳过系统提醒、工具调用及结果、推理过程和子代理会话。用 `engram search "关键词" --agent dsh` 限定检索范围。

## 添加自定义来源

在 `~/.engram/config.json` 的 `sources` 中添加目录或导出文件：

```json
{
  "kb_root": "~/engram-kb",
  "sources": [
    { "agent": "dsh", "root": "~/my-dsh/sessions" },
    { "agent": "chatgpt", "root": "~/Downloads/chatgpt-export/conversations.json" },
    { "agent": "generic", "root": "~/my-agent/transcripts" }
  ]
}
```
