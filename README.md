# Engram

[![CI](https://github.com/Kimlon/engram/actions/workflows/ci.yml/badge.svg)](https://github.com/Kimlon/engram/actions/workflows/ci.yml)
[![macOS Apple Silicon](https://img.shields.io/badge/macOS-Apple%20Silicon-181818?logo=apple)](#安装)
[![Release](https://img.shields.io/github/v/release/Kimlon/engram)](https://github.com/Kimlon/engram/releases)
[![MIT](https://img.shields.io/badge/License-MIT-blue.svg)](./LICENSE)

**换了 AI 客户端，也能接着上次的项目往下做。**

Engram 把 Codex、Claude Code、Gemini CLI 等 15+ 种来源的对话整理成本地项目档案。你可以在终端查一句原话，也可以让接入 MCP 的助手找出上次的决定、后来的更正和还没验证的事项。

*Local conversation search and project memory for AI coding tools. One Rust binary, with a CLI and a stdio MCP server.*

[快速上手](#快速上手) · [安装](#安装) · [升级](./references/guide.md#从旧版升级) · [接入客户端](./references/guide.md#接入各-ai-客户端) · [命令速查](./references/commands.md) · [更新记录](./references/changes.md)

## 为什么用 Engram

| | 你能得到什么 |
| --- | --- |
| **轻量** | 一个约 **8.4 MiB** 的 ARM64 程序，内嵌 SQLite FTS5、中文词典和分词模型。首次运行无需下载模型、配置 API Key 或启动独立数据库。 |
| **高性能** | 增量建库复用未变化的日志。在 Apple M4 Pro 的 [1 万条合成会话测试](#性能实测)中，零变更刷新约 **34 ms**，进程内单次命中检索约 **1.74 ms**。 |
| **跨客户端接续** | 在 Codex 讨论过的方案，换到 Claude Code 也能查。按项目隔离，能识别同一仓库的 Git 工作树，可选择只查当前工作树。 |
| **能查到原话** | 同时支持中文、英文、代码标识符和错误码。按发言人区分你的要求与助手的答复，沿引用回到具体消息核对。 |
| **少占上下文** | 先给限长的证据片段，需要时再展开。客户端保留了上次结果时，可用指纹避免重复传回相同正文。 |
| **本地可控** | 解析、脱敏、索引和检索都在本机完成，无需调用大模型。能检查来源覆盖、备份和恢复知识库，记忆候选由你决定是否保存。 |

## 快速上手

[安装](#安装)后，在项目根目录运行。首次建库前先用 `probe` 查看能发现哪些日志，按需[限定归档范围](./references/guide.md#控制归档范围与遗忘)。

```bash
engram probe
engram init
engram recall
```

`init` 会创建本地配置、建立知识库并打印 MCP 接入示例。已有知识库请先按[升级指南](./references/guide.md#从旧版升级)检查副本。小型知识库可能显示 `dormant`，用 `engram stats` 查看原因。

### 上次说要打开，后来改过吗？

假设你在做一个叫 `CedarLaunch` 的功能。最初你决定默认开启自动启动，测试也通过了。几天后，你换了客户端，又要求改成默认关闭。

```bash
engram recall "CedarLaunch" --intent reflect
```

在这组[示例记录](https://github.com/Kimlon/engram/blob/main/tests/decision_status.rs)里，回顾会指出**用户已改为默认关闭**，并把更正前的决定单独列出。后续记录只验证了模拟器重启，真机仍待验证。用功能名查询，可以同时找回只提到 `CedarLaunch`、没写「自动启动」的验证记录。

### 只记得现象，忘了当时的用词？

```bash
engram recall "两台设备同时编辑一条笔记" --intent search --rewrite "笔记同步冲突"
```

2.9.0 支持由你或调用客户端提供最多两种同主题问法。首条证据不足或没有命中时才补查一轮，保留项目与发言人限制。Engram 不会自己调用模型生成改写。[查看补查和回顾规则](./references/commands.md#补查与任务回顾)

### 日常查询

| 想做什么 | 在项目根目录运行 |
| --- | --- |
| 接续当前工作树 | `engram recall --worktree-only` |
| 只看自己说过的话 | `engram search "自动重试" --cwd . --role prompt` |
| 找助手给出的排错方案 | `engram search "SQLITE_BUSY" --cwd . --role assistant` |
| 核对引用附近的原文 | `engram show <会话ID> --at '<引用>'` |
| 看还有哪些事待验证 | `engram inbox --summary` |
| 并排核对不同会话里的相关要求 | `engram memory suggest --related --since 30d` |
| 查看返回内容的估算 Token | `engram recall "登录态" --measure` |

**注意查询范围。** `recall` 默认为当前项目。`search` 省略 `--cwd` 会跨项目搜索。`memory suggest --related` 只展示相关原话，含义相反的要求也可能同时出现，不会自动写入长期记忆。

## 性能实测

在 Apple M4 Pro、macOS 27.3.1 上，用 Rust 1.101.0 构建 2.9.0 的 `aarch64-apple-darwin` release 程序。每种规模独立运行 5 轮，下表取中位数。

| 合成会话 | 全量建库 | 零变更刷新 | 单次命中检索 |
| ---: | ---: | ---: | ---: |
| 1,000 | 174 ms | 5.0 ms | 1.21 ms |
| 10,000 | 900 ms | 33.7 ms | 1.74 ms |

```bash
engram bench --sessions 1000
engram bench --sessions 10000
```

基准使用临时数据。建库不含样本生成，单次检索取每轮 5 次进程内命中查询的平均值，再取 5 轮中位数。日常查询还可能花时间启动 CLI、检查来源变化或传输 MCP 消息。用 `engram eval` 可测量自己知识库的 MCP 工具调用耗时。8.4 MiB 为可执行文件大小，知识库另占磁盘空间。

**检索质量也可以复测。** 在 100 道合成题中，2.9.0 直接提问通过 62 道，使用仅根据题目准备的补查词后通过 75 道。10 道无答案题仍有 3 道返回了相近内容，程序提示证据不足。请结合原文判断。[查看题库、对照结果和局限](./references/guide.md#性能与检索质量基准) · [用自己的问题离线复测](./references/commands.md#回放个人检索题库)

## 安装

本页对应 **2.9.0 源码**，验证和预编译目标为 **macOS Apple Silicon**。用 `engram --version` 核对正在使用的版本。2.8.0 不含本页的补查、任务回顾及跨会话原话对照功能。

### 下载预编译程序

前往 [GitHub Releases](https://github.com/Kimlon/engram/releases)，下载同一版本的 `aarch64-apple-darwin.tar.gz` 压缩包和 `SHA256SUMS.txt`。如果发布页还没有目标版本，可[从源码编译](#从源码编译)。

以下以 2.9.0 的文件名为例。请在下载目录执行，按实际版本替换文件名。核对显示 `OK` 后再解压安装。

```bash
archive=engram-v2.9.0-aarch64-apple-darwin.tar.gz
grep -F "  $archive" SHA256SUMS.txt | shasum -a 256 -c -
```

```bash
tar -xzf "$archive"
cd "${archive%.tar.gz}"
mkdir -p "$HOME/.local/bin"
install -m 755 ./engram "$HOME/.local/bin/engram"
```

### 从源码编译

需要 Rust 1.89 或更新版本。在仓库根目录运行。

```bash
cargo build --release --locked --target aarch64-apple-darwin
mkdir -p "$HOME/.local/bin"
install -m 755 target/aarch64-apple-darwin/release/engram "$HOME/.local/bin/engram"
```

把 `$HOME/.local/bin` 加入 `PATH`，运行 `engram --version`。如需更小的程序，可选用 `cargo build --profile compact --locked`，产物位于 `target/compact/engram`。

## 接入 AI 客户端

让支持 stdio MCP 的客户端启动 `engram mcp`。配置中使用程序的绝对路径，把下方示例替换为本机路径。

```json
{
  "mcpServers": {
    "engram": {
      "command": "/Users/yourname/.local/bin/engram",
      "args": ["mcp"]
    }
  }
}
```

项目工具的 `cwd` 需传绝对路径或已配置的别名。可配套安装 [Skill](./SKILL.md) 和 `references/`，让助手按需检索和核对证据。升级后重启 MCP，用 `engram clients` 检查 Skill 副本，用客户端的 `engram_status` 核对运行版本。

[各客户端接入步骤](./references/guide.md#接入各-ai-客户端) · [支持的日志与导出格式](./references/clients.md) · [MCP 工具参数](./references/commands.md#mcp-工具engram-mcp)

## 数据与隐私

默认配置位于 `~/.engram/config.json`，知识库位于 `~/engram-kb`。归档会遮盖常见凭据，`engram lint --json` 可检查结构和疑似泄漏。规则可能漏检，请妥善保管知识库与备份。MCP 返回的片段会进入调用客户端的上下文，请按客户端的数据处理方式选择归档范围。

[使用指南](./references/guide.md) · [工作原理](./references/guide.md#建库与检索原理) · [备份与升级](./references/guide.md#从旧版升级) · [MIT License](./LICENSE)
