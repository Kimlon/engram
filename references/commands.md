# CLI 命令、MCP 工具与配置速查

## CLI 命令

全局参数为 `--config <配置文件>` 和 `--kb <知识库目录>`。从旧版本升级时先确认来源可用，沿用原配置运行 `engram build` 和 `engram lint`。1.1 起，客户端解析规则、索引规则和数据库结构分别管理版本。1.2 起按需迁移数据库并建立长正文索引。1.3 起默认发现 [DeepSeek Harness 会话](./clients.md)。

```bash
engram probe --json                          # 查看来源、会话数和超限跳过的文件
engram init                                  # 初始化配置、首次建库并打印 MCP 接入片段
engram install workbuddy --dry-run           # 预览安装，也可选 codebuddy
engram install dsh --dry-run                 # 预览 DeepSeek Harness 的 Skill 和 MCP 安装
engram build --json                          # 增量更新并查看统计与警告
engram stats --json                          # 统计与门禁详情
engram report                                # 可读的审核报告
engram lint --json                           # 扫描疑似凭据并检查结构
engram mcp                                   # 启动 stdio MCP 服务
engram bench --sessions 250                  # 合成数据性能与检索质量评测
```

- `install dsh` 也可写作 `install deepseek-harness`。去掉 `--dry-run` 执行安装。`install all` 只包含 WorkBuddy 和 CodeBuddy。
- `init` 和 `install` 支持 `--no-build` 跳过初次建库。`install` 还可用 `--no-skill` 或 `--no-mcp` 跳过对应的客户端配置。
- `build --quiet` 减少输出，`build --force` 强制全量重建。`--allow-prune` 允许清理受保护的历史会话。遇到离线来源或批量删除警告时先核对来源，避免把该选项当作日常刷新参数。
- `init`、`install` 和 `report` 也支持 `--json`。用 `engram <子命令> --help` 查看完整参数。

### 检索与展开

```bash
engram search "登录态" --since 90d --limit 5 --offset 0 --json
engram search "登录态" --since 90d --limit 5 --offset 5 --json
engram search "WAL" --agent codex --cwd my-project --tag rust
engram search "SQLite" --agent dsh --json
engram show 'codex:example' --mode conclusions
engram show 'codex:example' --mode full --query "登录态" --max-tokens 1200
engram topics --archives --json
engram read-topic rust --filter "WAL SQLite"
engram related sqlite --limit 10 --json
```

- `search` 默认返回 6 条，最多 100 条。省略关键词可列出最近会话。`--offset` 从 0 开始计数，翻页时保持查询条件、过滤项和知识库版本一致。`--no-synonyms` 可关闭同义词扩展。
- 将示例 ID 换为 `search --json` 返回的 `hits[].canonical_id`。若结果有 `match_location`，如 `assistant #0 @ char 1780`，编号按角色从 0 开始，偏移按该消息的字符数计算。
- `show` 默认 `summary`。用 `conclusions` 看结论与产物，用 `full` 读已归档的脱敏正文。`--query` 仅用于 `full`，优先展示关键词周围的段落。单条消息归档时最多保留 32,768 个字符的正文。
- `read-topic` 按 `read_hint` 控制展开。对 `either` 或 `grep` 页，`--filter` 接受空格分隔的词，先找同时包含全部词的行，无匹配时再找包含任一词的行。

## MCP 工具（`engram mcp`）

| 工具名 | 参数与返回内容 |
|---|---|
| `engram_status` | 无参数。返回 `gate`、`has_unindexed_changes`、统计与客户端来源 |
| `engram_refresh` | 默认增量刷新，`force=true` 强制重建。每批 JSON-RPC 请求最多刷新一次，含休眠时的自动刷新 |
| `engram_search` | 必填 `query`。支持 `since`、`agent`、`cwd`、`tag`、`limit`（1–20）、`offset`（0–500，超出范围返回参数错误）和 `use_synonyms` |
| `engram_show` | 必填 `session_id`。支持 `mode`、`max_tokens`，`full` 模式可加 `query` |
| `engram_read_topic` | 必填 `topic`。支持 `filter_query`、`max_tokens` 和 `force_full` |
| `engram_related` | 必填 `entity`。可传 `limit`（1–50）控制关联数 |

用 `engram_search(query="SQLite", agent="dsh")` 检索 DeepSeek Harness 会话，再把命中的会话 ID 传给 `engram_show(session_id="dsh:example", mode="full", query="SQLite", max_tokens=1200)`。

### 预算与门禁

预算按字符估算。CLI 使用 `--max-tokens`，MCP 使用 `max_tokens`，最小值为 1。预算过小时可能只返回部分文字。CLI 的 `search --json` 按结果条数返回结构化数据，文本预算不裁剪 JSON。

| 文本输出 | 默认估算 Token | CLI 上限 | MCP 上限 |
|---|---:|---:|---:|
| 检索报告 | 4,000 | 16,000 | 固定 4,000 |
| 会话展开 | 1,500 | 12,000 | 6,000 |
| 主题阅读 | 3,000 | 12,000 | 5,000 |

CLI 的 `show` 和 `read-topic` 支持人工检查时用 `--unlimited` 解除输出预算。该参数无法恢复归档时裁掉的内容。

`engram_status` 只读状态。若 `gate.status` 为 `dormant` 且 `has_unindexed_changes` 为真，下一次检索、展开会话、读取主题或查询关联会尝试刷新并重算门禁。仍休眠时停止读取。仅在用户明确要求时用 `--force-gate` 或 `force_gate=true` 跳过本次休眠判断。门禁缺失或损坏时，先执行 `engram build` 或 `engram_refresh`。

### CLI 常见退出码

| 退出码 | 含义 |
|---|---|
| 0 | 命令完成。检索成功但没有命中时，`hits` 为空 |
| 1 | 执行失败，如显式配置不存在，或基准质量检查未通过 |
| 2 | 命令行参数解析错误 |
| 3 | 门禁仍在休眠 |
| 4 | `show` 未找到唯一会话，或 `read-topic` 未找到主题 |
| 5 | `lint` 或 `bench` 检出疑似凭据 |
| 6 | 门禁未初始化或损坏，或 `lint`、`bench` 报告结构或 I/O 错误 |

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
