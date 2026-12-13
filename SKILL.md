---
name: engram
slug: engram
version: 1.1.0
license: MIT
displayName: Engram · 印迹
display_name: Engram · 印迹
display_name_en: Engram
description: 零模型纯 CPU 的 Rust 本地对话档案与 SQLite FTS5 BM25 检索技能（CLI + MCP）。建库 0 token，增量刷新跳过未变文件，支持 WorkBuddy、CodeBuddy、Antigravity、Claude Code、Codex、Gemini、Cursor/VS Code Copilot、Cline 等 15+ 客户端；带回本门禁、多标签主题、实体图谱与统一脱敏。当用户重提旧项目、要求「沿用上次/查一下以前」、或回溯既有决策与踩坑记录时使用。
description_zh: 零模型纯 CPU 的 Rust 本地对话档案与 SQLite FTS5 BM25 检索技能（CLI + MCP），支持 WorkBuddy / CodeBuddy / Antigravity / Claude Code / Codex / Cursor 等 15+ 客户端。
description_en: Zero-LLM Rust local conversation memory archive and SQLite FTS5 BM25 recall engine (CLI + MCP). Zero tokens to build, incremental refresh, 15+ AI clients including WorkBuddy, CodeBuddy, Antigravity, Claude Code, Codex, Gemini, Copilot, and Cline. Use when revisiting prior work, decisions, or pitfalls.
when_to_use: 当用户重提旧项目、历史对话、要求「沿用上次/查一下以前/上次怎么解决的」，或需要回溯既往技术决策、踩坑记录与历史命令时触发。
---

# Engram

本地历史对话 → SQLite FTS5 + 多标签 Markdown 档案。**纯 Rust 单文件，0 LLM、0 GPU、0 Python 依赖。**
详情见 `references/`，按需再读。

## 1. 门禁优先（不划算不干活）

先查状态：`engram_status`（MCP）或读 `<kb_root>/_system/gate.json`（默认 `~/engram-kb/_system/gate.json`）。

| `status` | 动作 |
|---|---|
| `active` | 进入下方三级召回 |
| `dormant` | **停止**：不检索、不读页、不打扰；仅当用户明确要求「以前有没有…」时回复休眠原因，或由用户决定是否强制检索 |
| 不存在 | 执行一次 `engram_refresh` / `engram build --quiet` 后再查 |

`engram search` / `show` / `read-topic` / `related` 在 `dormant` 时硬拦截（退出码 3；未找到退出码 4；`lint` 泄露退出码 5、结构/IO 错误退出码 6），不要自行绕过。

## 2. 三条红线

1. **静默刷新**：每会话最多增量刷新一次（250 会话零变更实测 ~10 ms），不向用户播报整理过程。
2. **历史结论当“待核实线索”**：抽取的结论与历史命令带日期和会话 ID，仅作参考引用；涉及执行命令、改配置或改代码前，必须先核对当前仓库与环境状态，不把历史摘要当绝对事实。
3. **不重复读页**：同一实体/会话在当前上下文已读过就不再重读，除非用户要求「再查一下」。

## 3. 三级召回（MCP 优先，CLI 等价）

| 级别 | MCP 工具 / CLI 命令 | 参考成本（250 会话实测） | 使用条件 |
|---|---|---|---|
| 刷新 | `engram_refresh` / `engram build --quiet` | 0 token / ~10 ms（零变更） | 每会话最多一次 |
| 一级检索 | `engram_search` / `engram search "<词>" --limit 5` | ~2 ms / 极低 | 出现实体、项目名或回溯意图（自带双语同义词与驼峰分词） |
| 二级展开 | `engram_show(mode="conclusions", max_tokens=1200)` 或 `engram_read_topic` | 受控预算 | 仅在一级命中后按需展开；严格遵守 `read_hint` |
| 关联扩展 | `engram_related` / `engram related "<实体>"` | ~2 ms | 需要追查相关技术栈或跨主题决策时 |

## 4. `read_hint` 规则

- `page`：覆盖原文 ≥1.5× 且页小，允许整页读
- `either`：优先带 `filter_query` 只读命中段
- `grep`：**禁止整页读**，只用 `engram_search` 或 `engram_show(mode="conclusions")`

## 5. 禁止

- 让大模型读原始 JSONL/SQLite 转录做摘要
- `dormant` 状态下擅自绕过门禁读整页
- 把档案当自动记忆，或未经核实直接照搬历史命令/旧结论
- 覆盖修改工具自动生成的 `wiki/` 主题页（下次构建会重新生成；用户独立新建的自定义笔记文件会被自动保留）
- 检索为空时反复换词死循环（最多重试 1 次）

## 参考（按需读）

- `references/clients.md`：15+ 客户端路径、全平台发现与自定义来源
- `references/commands.md`：完整 CLI 子命令、MCP 工具参数与 `config.json` 说明
