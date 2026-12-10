# CLI 命令、MCP 工具与配置速查

## CLI 命令

```bash
engram init [--no-build] [--json]               # 初始化配置、首次构建并打印 MCP 接入片段
engram install workbuddy [--dry-run] [--no-build]  # 一键安装 Skill 到 ~/.workbuddy/skills/ 并安全合并 ~/.workbuddy/mcp.json（支持 workbuddy | codebuddy | all）
engram probe [--json]                           # 探测本机所有 AI 客户端转录（零写入）
engram build [--force] [--allow-prune] [--quiet] [--json]  # 增量刷新（未变文件直接跳过，>30% 批量删除需 --allow-prune）
engram search "登录态" --since 90d --limit 6     # SQLite FTS5 BM25 + 双语同义词 + 时间衰减 + CWD 加权
engram show <id> --mode conclusions             # 极简结论视图（mode: summary | conclusions | full，默认 1500 tok）
engram topics [--archives] [--json]             # 列出多标签主题页及 read_hint
engram read-topic rust --filter "WAL"           # 按 read_hint 安全读取主题页（默认 3000 tok）
engram related sqlite [--limit 10] [--json]     # 查询实体/主题共现图谱
engram report [--json]                          # 输出审核报告
engram lint [--json]                            # 统一脱敏扫描 + 结构/DB 对账（泄露返回码 5，结构/IO 错误返回码 6）
engram stats [--json]                           # 查看库统计与门禁详情
engram mcp                                      # 启动 JSON-RPC 2.0 Stdio MCP Server
engram bench --sessions 250                     # 自带合成基准测试（冷建/增量/BM25 延迟，不依赖用户配置）
```

## MCP 工具（`engram mcp`）

| 工具名 | 作用 |
|---|---|
| `engram_status` | 查看 `gate.json` 状态、统计与客户端来源 |
| `engram_refresh` | 增量 CPU 刷新索引与 Wiki |
| `engram_search` | FTS5 BM25 + 双语同义词检索（支持 `since`/`agent`/`cwd`/`tag`/`limit`） |
| `engram_show` | 带 `max_tokens` 预算控制的会话展开（全端统一且强制脱敏） |
| `engram_read_topic` | 按 `read_hint` 保护读取主题页 |
| `engram_related` | 实体共现图谱查询 |

## `config.json` 完整配置项

```json
{
  "kb_root": "~/engram-kb",
  "sources": [],
  "sources_only": false,
  "domain_words": ["Antigravity", "Engram", "FTS5"],
  "synonyms": [
    ["工单", "ticket", "jira", "issue"]
  ],
  "gate": {
    "min_sessions": 20,
    "min_compression": 8.0,
    "min_payoff": 1.0,
    "overhead_tokens": 900
  },
  "read_hint": {
    "max_page_tokens": 6000,
    "read_ratio": 1.5,
    "dilute_sessions": 12,
    "dilute_tokens": 2500
  },
  "clustering": {
    "max_topics": 80,
    "min_sessions_per_topic": 2,
    "max_topics_per_session": 3,
    "max_topic_df_ratio": 0.35
  }
}
```
