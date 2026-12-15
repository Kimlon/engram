---
name: engram
slug: engram
version: 1.3.0
license: MIT
displayName: Engram · 印迹
display_name: Engram · 印迹
display_name_en: Engram
description: 零模型纯 CPU 的 Rust 本地对话档案与 SQLite FTS5 BM25 检索技能（CLI + MCP）。建库 0 token，增量刷新跳过未变文件，支持 DeepSeek Harness、WorkBuddy、CodeBuddy、Antigravity、Claude Code、Codex、Gemini、Cursor/VS Code Copilot、Cline 等 15+ 客户端；带回本门禁、多标签主题、实体图谱与统一脱敏。当用户重提旧项目、要求「沿用上次/查一下以前」、或回溯既有决策与踩坑记录时使用。
description_zh: 零模型纯 CPU 的 Rust 本地对话档案与 SQLite FTS5 BM25 检索技能（CLI + MCP），支持 DeepSeek Harness / WorkBuddy / CodeBuddy / Antigravity / Claude Code / Codex / Cursor 等 15+ 客户端。
description_en: Zero-LLM Rust local conversation memory archive and SQLite FTS5 BM25 recall engine (CLI + MCP). Zero tokens to build, incremental refresh, 15+ AI clients including DeepSeek Harness, WorkBuddy, CodeBuddy, Antigravity, Claude Code, Codex, Gemini, Copilot, and Cline. Use when revisiting prior work, decisions, or pitfalls.
when_to_use: 当用户重提旧项目、历史对话、要求「沿用上次/查一下以前/上次怎么解决的」，或需要回溯既往技术决策、踩坑记录与历史命令时触发。
---

# Engram

本地历史对话 → SQLite FTS5 + 多标签 Markdown 档案。**纯 Rust 单文件，0 LLM、0 GPU、0 Python 依赖。**
详情见 `references/`，按需再读。

## 1. 先判断门禁

优先调用 `engram_status`。关注 `gate.status`、`has_unindexed_changes` 和 `build_incomplete`。状态查询本身不刷新。仅用 CLI 时可查 `engram stats` 或读 `<kb_root>/_system/gate.json`。

| 状态 | 动作 |
|---|---|
| 构建未完成、门禁缺失或损坏 | 先执行一次 `engram_refresh` 或 `engram build --quiet`，再查状态。修复失败则停止并说明原因 |
| `active` | 有待索引变化时先增量刷新，再按下方步骤检索 |
| `dormant` 且有待索引变化 | 直接执行一次检索，让工具自动刷新并重新判断门禁。不要再额外刷新 |
| `dormant` 且没有变化，或刷新后仍休眠 | 停止检索和展开。用户明确要求回溯时，说明休眠原因 |

仅用 CLI 时，`gate.json` 无法显示未索引变化。休眠时可执行一次普通 `engram search` 让工具判断是否需要刷新。若返回退出码 3，停止读取。仅当用户明确要求强制检索时，才使用 `force_gate=true` 或 `--force-gate`。门禁损坏时不能用该参数代替修复。

## 2. 三条红线

1. 每会话最多增量刷新一次，自动刷新也计入。不向用户播报整理过程。
2. 历史结论和命令仅作待核实线索。引用时附日期和会话 ID。执行命令、改配置或改代码前，先核对当前仓库和环境。
3. 已在当前上下文读过的内容不重复读取，除非用户要求再查。

## 3. 三级召回（MCP 优先，CLI 等价）

1. 用 `engram_search(query="关键词", limit=5)` 或 `engram search "关键词" --limit 5 --json` 检索。用户指定只查 DeepSeek Harness 时，加上 `agent="dsh"` 或 `--agent dsh`。记录命中片段和会话 ID。CLI JSON 有 `match_location` 时，可核对消息角色、角色内编号和字符偏移。翻页时只改 `offset`，不要在两页之间刷新。
2. 优先用 `engram_show(session_id="会话ID", mode="conclusions", max_tokens=1200)` 或 `engram_read_topic` 查看结论。需要核对上下文时，用 `engram_show(session_id="会话ID", mode="full", query="关键词", max_tokens=1200)` 或 `engram show "会话ID" --mode full --query "关键词" --max-tokens 1200` 优先展开命中段落。预算按字符估算，`full` 只覆盖已归档的脱敏内容。
3. 需要追查相关技术栈或跨主题决策时，再用 `engram_related` 或 `engram related "实体"`。

## 4. `read_hint` 规则

- `page` 允许按预算读取整页。
- `either` 优先带 `filter_query` 只读命中段。
- `grep` 禁止整页读。使用关键词过滤、检索或会话结论。

## 5. 禁止

- 让大模型读原始 JSONL/SQLite 转录做摘要
- `dormant` 状态下擅自绕过门禁读整页
- 把档案当自动记忆，或未经核实直接照搬历史命令/旧结论
- 覆盖修改工具自动生成的 `wiki/` 主题页（下次构建会重新生成；用户独立新建的自定义笔记文件会被自动保留）
- 检索为空时反复换词死循环（最多重试 1 次）

## 参考（按需读）

- `references/clients.md`：15+ 客户端路径、全平台发现与自定义来源
- `references/commands.md` — CLI 与 MCP 参数、预算、退出码和 `config.json` 说明
