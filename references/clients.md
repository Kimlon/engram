# 支持的 AI 客户端与全平台发现

运行 `engram probe` 可零写入查看本机已发现的所有客户端与会话数。

| 客户端 | 标识 | 默认发现路径（macOS / Linux / Windows） |
|---|---|---|
| **Antigravity** | `antigravity` | `~/.gemini/antigravity/brain/<conv-id>/.system_generated/logs/transcript.jsonl` |
| **Codex CLI / Desktop** | `codex` | `~/.codex/sessions/**/rollout-*.jsonl` |
| **Codex Desktop 实时库** | `codex` | `~/.codex/thread_history_1.sqlite`（自动关联 `sqlite/codex.db` 标题与 cwd） |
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

## 添加自定义来源

在 `~/.engram/config.json` 的 `sources` 中添加目录或导出文件：

```json
{
  "kb_root": "~/engram-kb",
  "sources": [
    { "agent": "chatgpt", "root": "~/Downloads/chatgpt-export/conversations.json" },
    { "agent": "generic", "root": "~/my-agent/transcripts" }
  ]
}
```
