# CLI 命令、MCP 工具与配置速查

## CLI 命令

用 `engram probe --json` 查看实际解析的 `coverage`。它与 `engram report --json`、MCP `engram_status` 都提供未支持压缩日志的 `unsupported_logs` 汇总，详见[日志覆盖](./clients.md#日志覆盖)。

本页适用于 Engram 2.9.0。本版预编译目标仅为 macOS Apple Silicon（`aarch64-apple-darwin`）。用 `engram --version` 核对当前 CLI，用 [`engram clients`](./clients.md#核对客户端版本) 比较 Skill 副本与运行中的 MCP。

全局参数为 `--config <配置文件>` 和 `--kb <知识库目录>`。从旧版本升级时先确认[原始来源](./clients.md)可用，执行备份和升级预检。核对结果后，沿用原配置运行 `engram build` 和 `engram lint`。数据库升级到 schema 5 时先在临时目录建库，成功后备份旧库并切换。遇到来源离线、解析失败或删除保护时，先排查原因再重试。

```bash
engram backup ~/engram-backup                # 整库备份到新目录
engram restore ~/engram-backup --to ~/engram-restored  # 校验后恢复到新目录
engram --kb ~/engram-restored upgrade-check  # 临时副本预演，核对 ready 和差异
engram --kb ~/engram-restored build --json   # 预检通过后更新测试库
engram --kb ~/engram-restored lint --json    # 核对测试库中的归档和疑似凭据
engram probe --json                          # 查看来源、会话数和超限跳过的文件
engram init                                  # 初始化配置、首次建库并打印 MCP 接入片段
engram install workbuddy --dry-run           # 预览安装，也可选 codebuddy
engram install dsh --dry-run                 # 预览 DeepSeek Harness 的 Skill 和 MCP 安装
engram build --json                          # 增量更新并查看统计与警告
engram stats --json                          # 统计与门禁详情
engram report --json                         # 按客户端查看归档质量和读取建议
engram lint --json                           # 扫描疑似凭据、检查结构并列出需复核的记忆
engram mcp                                   # 启动 stdio MCP 服务
engram bench --sessions 250                  # 合成数据性能与检索质量评测
engram eval ~/engram-eval.json --json        # 在当前索引上回放个人检索题库
engram eval ~/engram-decisions.json --decisions --json  # 回放独立的决策追溯题库
```

- `install dsh` 也可写作 `install deepseek-harness`。去掉 `--dry-run` 执行安装。`install all` 只包含 WorkBuddy 和 CodeBuddy。
- `install workbuddy` 和 `install codebuddy` 修改已有 `mcp.json` 前先写 `mcp.json.bak`。保留既有备份，后续按 `.bak.1`、`.bak.2` 递增。配置未变化时不重复备份，备份失败时不覆盖原配置。
- `init` 和 `install` 支持 `--no-build` 跳过初次建库。`install` 还可用 `--no-skill` 或 `--no-mcp` 跳过对应的客户端配置。
- `build --quiet` 减少输出，`build --force` 强制全量重建。`--allow-prune` 允许清理受保护的历史会话。遇到离线来源或批量删除警告时先核对来源，避免把该选项当作日常刷新参数。
- 从 2.8.0 升级到 2.9.0 沿用 SQLite 结构版本 5 和原记忆格式。脱敏规则已修正，首次 `build` 会重新扫描来源，用原始会话恢复被 shell 目录比较误遮盖的项目归属。保留原始日志，先用旧版备份，再用新版在副本上预检、建库和检查。正常升级无需 `--force`。同步更新 CLI、各客户端的 `SKILL.md` 和 `references/`。重启 MCP，确认目标客户端的 `engram_status` 返回 `server_version="2.9.0"` 后再使用[补查与任务回顾](#补查与任务回顾)。[跨会话原话对照](#并排核对不同表述)仅由 CLI 提供。
- 从 2.7.3 升级到 2.8.0 无需重建索引。更新 CLI 和各客户端 Skill 与参考文档后，重启 MCP 并核对版本。在 Git 工作树根目录查询时，默认包含同仓库其他有效工作树的会话，详见[工作树范围](#git-工作树范围)。
- 从 2.7.2 升级到 2.7.3 沿用 SQLite 结构版本 5。确认原始日志完整且在线，用旧版备份，用新版恢复到测试库。`upgrade-check` 在临时副本上运行，不更新指定的库。核对 `ready`、会话差异和警告后，再对测试库执行 `build` 和 `lint --json`。首次构建会按新规则重新扫描相邻凭据和手机号。旧备份不会随构建更新，离线来源和无标签引用中的明文也可能保留。验证通过后再更新正式库，同步各客户端 Skill 和 references，重启 MCP。
- 从 2.0.x 升到 2.1.0 沿用 SQLite 结构版本 5。运行普通的 `engram build` 即可补解析旧版收录的 Antigravity 记录。首次标记[通用对话](#手工指定会话所属项目)前，请保留升级前的备份。
- 从 2.3.0 升到 2.6.0 仍沿用 SQLite 结构版本 5。更新分词器后，首次 `build` 会刷新全文索引和聚类缓存。先用旧版备份，再用新版预检，确认 `ready` 为真且会话差异符合预期后再切换。
- 从 2.1.0 升到 2.3.0 可以沿用已有索引和记忆，SQLite 结构版本仍为 5。脚本读取 `memory suggest` 时请留意新增字段和排序变化。使用 2.2.0 开发版的用户也可直接升级。
- 读取旧记忆不会改写文件。只要当前或历史记录中有非 `unknown` 的衰减类型或已绑定的约束，`_system/memory.json` 就使用格式 2，旧版会拒读。启用前先备份，更新共用此库的 CLI 和各客户端的 `SKILL.md` 和 `references/`，并重启 MCP 服务。
- `init`、`install` 和 `report` 也支持 `--json`。用 `engram <子命令> --help` 查看完整参数。
- `bench` 单列合成数据生成、全量建库、零变更刷新、命中检索和未命中检索的耗时。检索合计只计入各次查询，输出标明次数。另用固定合成样本核对首条结果的原话、改述、发言人和修正问题的旧值误召回，并检查能否凭引用在 240 Token 内恢复关键证据。

`build --json` 的 `files_appended` 统计通过追加校验的未压缩 Codex 和 Claude Code 日志，计入 `files_parsed`。`jsonl_bytes_reused` 统计跳过重复解码的原始字节数。为了校验文件和脱敏，这部分字节仍需读取。`.jsonl.zst` 变化时整份重读，不计入追加复用。

`secret_scan_bytes_reused` 是已读回并校验、无需重复匹配脱敏规则的 Codex 和 Claude Code JSONL 字节数。它与跳过解码的字节数可能重叠。首次建库、强制重建、首次处理旧版来源或校验缓存不可用时，会重新扫描相应日志。无变化直接返回时该值为零。

`source_record_changes` 统计这次构建对 `source_records` 实际执行的插入、更新、删除行数，包含因跨文件脱敏而重新清洗的行。一条会话可同时有 JSONL 和 SQLite 两份来源，因此这个数可以大于 `sessions_upserted`。强制重建时统计新建索引中的写入。

`timings_ms` 只列出本次构建实际执行的阶段，单位为毫秒。依次是来源盘点 `inventory`、初始化 `setup`、全局脱敏扫描 `scan`、其余来源解码 `parse`、补充脱敏上下文 `collect`、会话清洗 `sanitize`、多源合并与提取 `resolve`、索引写入 `index`、页面生成 `views` 和收尾 `publish`。数据库等来源在扫描阶段完成解码，未变化的知识库通常只显示 `inventory`。各阶段互不重叠，耗时包括等待。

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

### 项目长期记忆

```bash
engram memory suggest --cwd .
engram memory add storage "本项目继续使用 SQLite" --kind decision
engram memory list
engram recall --intent memory
```

`suggest` 仅列出候选。核对用户原话并获得确认后，用 `add` 保存。可同时传 `--session "$session_id" --at "$reference"` 关联有校验码的项目内原话。类别支持 `preference`、`rule`、`decision`、`pitfall`、`workflow`、`background`。同主题沿用同一键，按项目隔离。

`memory` 各命令输出 JSON。写入限定单个根目录，可用 `--cwd` 指定，默认当前目录。用 `memory replace "$mid" storage "修订后的决定" --kind decision` 明确替代，`memory revoke "$mid"` 停用并保留历史，`memory forget "$mid" --apply` 从记忆库永久删除这一条，原始会话仍在。读写记录使用完整记忆 ID。所有个人修改都只通过 CLI 执行。

`memory list` 用于核对全部记录和来源。统一查询的 `memory` 只显示有效记忆，主题按键或正文的连续子串匹配。接续预算充足时也会留出不超过约三分之一的篇幅给相关记忆。建议和历史原话不能自行成为规则。

#### 只读检查记忆

`engram memory health --cwd /work/reader` 按 `memory list` 的范围和当前状态检查，返回 JSON。`reviewed` 含历史记录，`active` 仅计有效记录。`findings[]` 按实际目录 `cwd` 列出 `issue`、复核建议 `advice` 和 `records[]`。每条含 `id`、`key`、`kind`、`status`，有来源时可用 `source.session_id` 和 `source.reference` 回查原文。

- `conflict` 表示同键多个值，`expired` 表示超过期限，`pending` 表示来源或本地条件待核实。
- 有效记录的 `review` 提醒复核约束目标或依赖，`temporary` 提醒检查无期限的临时措辞。两者都不会自动停用记忆。
- 同一实际目录内的有效记录才比较不同键。`duplicate` 为正文相同，`similar` 为礼貌前缀、空白或句尾标点等差异，`possible_opposite` 为上下文相同但动词相反。可识别“开启／启用”和“关闭／禁用”的交叉组合，也可识别 `enable/disable` 和 `allow/forbid`。英文反义比较仅忽略动词大小写以及普通词或独立整数后的句号，保留标识符大小写、数值和版本号。仅作复核线索，不推断任意语义冲突。一条记录可见于多组。

命令不刷新索引、不改写记忆。用 `memory list` 按 ID 核对完整内容及条件，经用户确认后再决定是否调整。

#### 核对记忆候选和复现次数

```bash
engram memory suggest --cwd . --since 30d
# 从同一条 evidence 取出 session_id 和 reference 后回查
engram show "$session_id" --at "$reference"
```

`memory suggest` 仅 CLI 提供，默认输出 JSON 数组。每次检查项目最近 24 个会话中各自最近 16 条用户消息，每条消息最多取 64 个不同的候选短句，聚合排序后返回前 20 条。统计只覆盖本次扫描，同一条消息反复提及同一句只计一次。助手答复、引用行和包含围栏代码块的消息不参与统计。

普通模式跳过已保存的正文。即使保存时改写了原话，只要关联的引用仍能在项目内核对到原句开头，也会跳过该短句的其他副本。只说过一次的明确约定可以入选，缺少长期措辞的纠正至少要出现在两个会话才会入选。

| 字段 | 含义 |
| --- | --- |
| `kind`、`text`、`session_id`、`reference` | 候选类别、代表原话和对应的回查位置，沿用原字段。代表原话取自第一条证据，优先选时间最近的消息 |
| `pattern_key` | 聚合短句的稳定标识。归并空白、句末标点等差异，保留否定词、版本号、路径和参数。改写的同义句可能分开显示 |
| `recurrence_count`、`session_count` | 提及该短句的用户消息数、不同会话数。一个任务可能跨多个会话 |
| `first_seen`、`last_seen` | 已知时间中最早和最晚的本地日期，格式为 `YYYY-MM-DD`。都没有时间时为 `null` |
| `evidence[]` | 每次提及的 `text`、`session_id`、`reference` 和 `ts`（Unix 秒或 `null`）。回查时从同一条证据取 ID 和引用 |

普通模式按以下 `level` 排序，同级依次优先展示会话更多、复现更多、原话更新的候选。等级只反映复现情况，仍须核对后续更正和适用范围。

1. `recommended` 在最近 30 天至少出现于 3 条用户消息，且这些消息分属至少 2 个会话。
2. `repeated` 出现在至少 2 个会话，未达到上面的条件。
3. `single` 只出现在 1 个会话，包括在该会话中反复提及的情况。

`--since` 按用户消息的时间筛选，支持 `30d`、`2w` 或本地日期等。缺失、无效或晚于当前时间的时间戳视为未知。这些消息只在省略 `--since` 时计入总数，不能用于满足最近 30 天的条件。计数和日期由归档消息计算。检索、复核和 `memory confirm` 均不会增加复现次数或刷新 `last_seen`。显式确认仍会更新记忆的 `updated_at`。

#### 并排核对不同表述

```bash
engram memory suggest --related --cwd . --since 30d
```

`--related` 只读当前索引快照，不刷新休眠库。它与 `--rules` 互斥，不能搭配 `--target`。它沿用普通候选的目录、时间和已保存原话过滤，在前 20 条中比较不同会话的不同表述。至少两个独立主题词相同或有直接同义关系时，列出两侧原话供核对。版本号和识别出的代码标识符不同会阻止配对。

返回 JSON 对象。`reviewed` 是参与比较的候选数，`pairs` 最多 20 对，`omitted_pairs` 是其余配对数。每对的 `shared_terms` 依次列出左右两侧命中的词，`evidence` 含两条可用 `show --at` 回查的原话。主题相同的要求可能互相矛盾。此命令不合并原话，不增加复现次数或推荐级别，也不写入记忆。

如需**复盘对照验证**，可用已有测试框架或 Harness² Lite。例如排查「测试命令成功，但没有执行用例」时，在同一输入下对比只看退出码与同时检查执行数量的结果。使用 RTK 时，若终端摘要省略了执行数，需回看该次运行的完整测试报告。程序读取的 JSON、MCP 应答及带校验码的引用保持原样。

把适用条件、验证结果、原文引用和失效条件整理成待确认的建议。助手的验证记录与用户原话分开保留，经用户确认后才可保存。查看候选无需这些工具，Engram 也不会自动导入测试结果。

#### 只读审查项目规则和 Skill

```bash
engram memory suggest --rules --cwd .
engram memory suggest --rules --since 30d --target .agents/skills/example/SKILL.md
```

`--rules` 只列出至少跨 2 个会话的规则、流程、踩坑经验和用户纠正。已保存为有效规则的原话也可参与核对，跳过[已落实且仍折叠的规则](#折叠已落实的规则)。项目必须是单个根目录。默认对照根目录的 `AGENTS.md`，工具不会从历史消息中选择目标。

`--target` 只能与 `--rules` 一起使用。填写项目内的相对路径，用 `/` 分隔，文件名须为 `AGENTS.md` 或 `SKILL.md`。路径不能包含 `..` 或经过符号链接。只读取不超过 256 KiB 的 UTF-8 普通文件。

每条候选增加 `rule.target`、`rule.status` 和 `rule.diff`。比对时跳过围栏代码块，可忽略无序列表标记。整行匹配时状态为 `matched`，未找到直接匹配为 `not_found`，无法核对为 `unavailable`。优先列出 `not_found`，再按复现情况排序。

只有未直接匹配且能明确追加位置时才提供零上下文的 unified diff。每份差异都基于当前文件，单独展示一条原话的追加位置，不含原文件正文。若末行没有换行符、代码围栏未闭合或无法确认插入位置，`diff` 为 `null`。目录存在但文件缺失时，可建议新建 `AGENTS.md`，不会建议新建仅有一条规则的 `SKILL.md`。

未匹配也可能是同义改写。先核对原话，检查已有代码、测试或 CI 是否覆盖该要求，再请用户确认是否修改规则。`--rules` 不写文件，没有 `--apply`，也不会自动唤醒休眠库。`--force-gate` 的适用条件见[预算与门禁](#预算与门禁)。

#### 核实长期记忆

同一项目同一键有多个当前值时全部列为冲突。用 `engram memory confirm "$mid"` 选择其中一个或重新启用已撤销的记录，同键其他当前值转为已替代。已过期记忆须用 `replace` 明确修订。替代和确认保留历史，撤销不会让旧值自动复活。

`memory add` 和 `memory replace` 可用 `--decay-type` 说明记忆可能因何失效。JSON 字段 `decay_type` 只说明原因，不改变排序或状态，也不推算到期日。

| 取值 | 何时复核 |
| --- | --- |
| `reality` | 环境、目录或实际情况改变 |
| `decision` | 新决策可能取代旧约定 |
| `dependency` | 工具、模型或 API 版本改变 |
| `relevance` | 原陈述仍然成立，但可能已无用 |
| `unknown` | 原因不明。省略参数或读取旧记忆时默认使用 |

```bash
engram memory add export "此版本导出时需要指定编码" --kind pitfall --decay-type dependency --version-is 2.0.0
```

可加 `--expires 2027-06-30`，有效至本地当天结束。还可以选择一个本地核实条件，`--file src/lib.rs` 要求项目内文件存在，`--commit 479612d` 要求该提交在当前 HEAD 的历史中，`--version-is 2.0.0` 核对项目清单版本。再次读取时重新检查。来源失效、条件不符或无法核实时显示 `pending`，不会作为有效记忆返回。`replace` 保留旧记录，新记录需重新指定引用、衰减类型、到期日和核实条件，并单独绑定所需的约束。

#### 折叠已落实的规则

反复出错时优先改进代码或 API，其次增加测试、lint 或 CI 检查，最后再考虑补充文字规则。人工确认约束已生效后，才用 `memory enforce` 绑定项目文件。仅限当前有效的 `rule` 或 `pitfall`，一次指定一个项目根目录。

以下以 Engram 的文件核实测试为例。用 `memory list` 找到对应记忆，将完整 ID 赋给 `mid`，再绑定实际覆盖这条规则的目标。

```bash
engram memory enforce "$mid" --kind test --target tests/memory.rs --symbol expiration_and_file_checks_are_derived_at_read_time
engram memory list
engram recall --intent memory
engram lint --json
```

- `--kind` 选 `code`、`test`、`lint` 或 `ci`。`--target` 填写用 `/` 分隔的项目相对路径，最多 512 字节，不可含 `..` 路径段或经过符号链接。目标须为非空的 UTF-8 普通文件，最大 256 KiB。
- `--symbol` 可选。指定时，文件中须有同名标识符，按字面区分大小写。标识符长 1 至 128 字节，可用字母、数字和下划线，中间还可用 `-`、`.`、`:`、`/`。Engram 只核对文件内容，不运行项目脚本，也无法据此判断测试是否通过。
- 绑定保留 ID、正文和来源。`memory list` 仍可读完整记录。`status=active` 表示记忆有效，`disposition=enforced` 表示人工标记已落实。`enforcement` 保存 `kind`、`target`、可选的 `symbol` 和整个文件的 `sha256` 指纹，不保存文件正文。

仅当记忆有效且 `enforcement_state=unchanged` 时，CLI 和 MCP 的 `memory`、`resume` 查询折叠正文。`context --brief` 也会跳过匹配的用户原话，`show`、`search` 和 `decisions` 仍可回查历史。`--brief` 和 `memory suggest --rules` 按会话当前归属的目录判断，子目录中的约束不会折叠父目录或其他项目里的同一句话。

文件任何部分改变（`changed`）、文件丢失（`missing`）或无法核对（`unavailable`）时，仍有效的规则恢复展示并提示复核。冲突、过期、待核实、已撤销或已替代的记录仍不会作为有效记忆返回。`memory confirm` 不更新文件指纹。核对后可再次执行 `enforce` 重新绑定，或用 `engram memory unenforce "$mid"` 解除绑定。

`engram lint --json` 在 `issues` 中以 `severity=review` 提醒复核已过期的记忆、既无期限也无核实条件的 `dependency` 记忆，以及已变化、丢失或无法核对的目标。提示含记忆 ID 和衰减类型，不含正文，不影响退出码。检索和 `lint` 不会改写记忆或增加复现次数。

### 一次查询接续项目或查找历史

```bash
engram recall
engram recall "还有什么没做"
engram recall "为什么选择 SQLite"
engram recall "SQLite WAL" --intent search --cwd . --json
engram recall "SQLite WAL" --role assistant --cwd .
```

在 MCP 中使用 `engram_recall`，传入项目绝对路径或别名 `cwd`。默认 `intent=auto` 按中英文关键词选一种查询。也可以指定 `resume`（接续）、`decisions`（决策）、`reflect`（任务回顾）、`inbox`（待办）、`search`（检索）或 `memory`（长期记忆），此时 `query` 只填主题。待办按连续短语检索。结果标出实际选择，未命中不跨项目、也不改变匹配模式。需要日期、分页和类型筛选时用对应专用工具。CLI 的 `--json` 含 `intent` 和 `text`，决策默认预算 2,000 Token，其他模式 1,200。CLI 和 MCP 分别上限 12,000 和 6,000。

2.1.0 起，`--role prompt` 只查用户消息，`--role assistant` 只查助手消息。必须给出非空查询，`auto` 会选择 `search`。也可显式指定 `--intent search`，其他意图不能与 `--role` 同用。MCP 的 `role` 遵循同样规则。后续翻页用[关键词检索](#跨客户端检索与展开)，保留发言人和项目范围。

#### 补查与任务回顾

```bash
engram recall "两台设备同时编辑一条笔记" --intent search \
  --rewrite "笔记同步冲突" --rewrite "多端同时编辑"
engram recall "自动重试" --intent reflect
```

**补查** 仅适用于 `search`，包括 `auto` 选中检索的情况。调用方可传 1–2 个 `--rewrite`，MCP 用非空数组 `rewrites`，每项为 1–512 个字符且不能全是空白。保留原问题和项目、工作树、发言人限制。改写时只提取同一对象的关键词或换一种描述，保留标识符和版本号，勿加入猜测的结论或直接套用示例答案。

首条证据充分时沿用原结果。未命中或首条证据不足时，程序才按给定问法补查一轮，不调用模型。与原问题或前一问法重复的内容会跳过。每种问法最多选一条有引用的证据，按会话去重，标明传入时的序号。若显示「证据不足，补查未果」，下方可能保留原问题的相关片段，请核对原意和出处。要展开某种补充问法，用该问法和原筛选条件从 `search` 首页查起。

**任务回顾** 须显式传 `--intent reflect` 和非空主题，不能与 `--role` 或 `--rewrite` 同用。默认预算 1,200 Token，从最多 8 个候选会话中按事项整理历史状态及引用，保留更正前的决定、用户修正和相关实施、验证或待核实记录。达到候选上限时可用 `decisions "主题" --status --deep` 扩大范围。顺序不明时不推定先后。用户更正或报告新实施后，不沿用早先的验证结果。

预算允许时还会列出相关项目记忆。仅当同一目录、同一对象的有效记忆与用户修正明确写了相反的默认开关值，才提示取值不一致。未提示仍须核对原文和当前状态。预算放不下某项证据时，会省略该事项和项目记忆，可增加 `max_tokens` 或用 `decisions --status` 追查。历史内容不产生执行授权。

对应的 `engram_recall` 参数示例

```json
{"cwd":"/work/reader","intent":"search","query":"两台设备同时编辑一条笔记","rewrites":["笔记同步冲突","多端同时编辑"]}
```

```json
{"cwd":"/work/reader","intent":"reflect","query":"自动重试"}
```

#### Git 工作树范围

`recall`、`context`、`decisions`、`inbox` 和带 `--cwd` 的 `search` 按会话的有效归属目录检索。普通目录匹配自身及子目录。选中本机 Git 主工作树或关联工作树的根目录时，查询还会包含同一仓库的其他有效工作树及其子目录。

```bash
engram context --cwd /work/reader                # 包含关联工作树
engram context --cwd /work/reader --worktree-only
engram search "SQLite" --cwd . --worktree-only
```

- Engram 在查询时核对主工作树的 `.git` 公共目录、工作树登记信息和各工作树的反向指向，无需重建索引。自动识别需要本机 Git 读取配置，裸仓库、指定了 `core.worktree` 的仓库或无法核实的配置沿用原目录范围。只凭目录同名或远端地址相同不会合并。已删除的工作树或损坏的关联无法自动补入。需要查旧会话时可明确指定旧目录，或用 `workspace_aliases` 列出这些路径。
- 使用软链接路径，或在不区分大小写的文件系统上使用大小写不同的路径时，Engram 同时匹配指定根目录的传入路径和真实路径。单工作树查询在两种路径下都排除已核实的嵌套工作树。不会从真实路径反查未知的软链接。
- 同一条 CLI 命令复用 Git 登记信息。常驻 MCP 每次工具调用都会重新核对，增删工作树后无需重启。
- 指定子目录时不向上查找仓库。别名仍按配置的目录及其子目录匹配，路径片段仍按原规则匹配。
- 只查一个工作树时，请用其根目录和 `--worktree-only`，这也会排除嵌套在其中的其他有效工作树。单次限定时须使用目录路径，不能用别名或片段。`search` 要同时指定 `--cwd`，普通 `search` 省略目录会跨项目搜索。翻页时保留原目录和工作树选项。待办检查点按解析出的目录集合区分，增加或移除工作树后可能需要重新保存检查点。
- 自动识别不改写会话归属。手工记忆、`memory suggest`、`workspace` 和隐私过滤沿用原目录范围。`context --brief` 的 Git 和清单检查仍针对选定的本地目录。

#### 判断是否需要检索

`engram recall "翻译以下内容" --plan` 仅按问法和参数给出 JSON 建议，不打开知识库、不刷新索引。返回 `intent`、`max_tokens`、`reason` 和 `action`。遇到明确的历史问题、指定非自动意图或发言人时建议 `lookup`。仅处理本轮材料时可建议 `skip`，`check_context` 表示先判断已有证据是否足够。工具无法看到客户端的完整上下文。去掉 `--plan` 才会执行查询。此选项仅限 CLI，不能与 `--force-gate`、`--measure` 或 `--if-known` 同用。

#### 估算单次开销与省略重复正文

```bash
engram recall "上次做到哪了" --cwd /work/reader --measure
engram context "登录态" --cwd /work/reader --brief --measure
# 保留上一条正文，将对应的 usage.fingerprint 赋给 fingerprint
engram context "登录态" --cwd /work/reader --brief --if-known "$fingerprint"
```

- `recall` 和 `context` 加 `--measure` 后返回 JSON，含预算内的 `text` 和 `usage`，`recall` 另含 `intent`。需要 `sessions` 或 `items` 明细时用普通 `context --json`。
- `--if-known` 自动启用计量，接受 32 位小写十六进制指纹。仅当调用方仍持有原文时传入。查询仍按正常门禁执行。知识库、项目范围及渲染正文均匹配，未检测到待索引变化且提示更短时，`unchanged=true` 并只返回未变提示。否则返回当前正文。同一知识库的软链接和等价路径按解析后的实际目录计算指纹。指纹不能证明索引最新。
- MCP 的 `engram_recall` 和 `engram_context` 可传 `measure=true` 或 `if_known`。正文仍在 `content[0].text`，计量数据在工具结果的 `_meta.engram`，字段与 CLI 的 `usage` 一致。客户端未提供元数据时，按普通正文处理。

#### 离线回放与计量口径

```bash
engram savings --cwd /work/reader --query "登录态" --query "登录态" --query "升级"
```

`savings` 仅在 `active` 的同一只读索引快照上回放普通 `context`，不唤醒、不刷新、不保存查询。省略 `--query` 时查一次近期上下文，最多传 64 次，每条最多 512 个字符。共用 `--cwd`、`--agent`、`--since`、`--limit` 和 `--max-tokens`。JSON 中的 `has_unindexed_changes` 提示是否有未索引变化。`calls` 含未命中，`repeats` 和 `repeated_tokens` 统计首次之后完全相同的返回正文及其估算开销，回放仍计入每次输出。

单次计量和回放都以完整读取相关归档会话为比较基准。内部用原始会话 ID 查账和去重，输出只展示脱敏后的 ID。即使多个原始 ID 脱敏后只剩相同的掩码，仍按实际贡献证据的会话分别计量。估算值无法代表模型账单、缓存收益或实际避免的探索成本。

| 字段 | 含义 |
|---|---|
| `sessions`、`archive_tokens`、`archive_by_agent` | 对贡献证据的会话按完整 ID 去重，汇总索引中的 `sessions.tokens` 及来源客户端小计。回放跨查询去重。仅记忆、待办摘要、未命中或只返回未变提示时不计归档量 |
| `returned_tokens` | 估算实际返回的正文，含提示，不含 JSON 外层和计量字段 |
| `overhead_tokens` | 每次调用扣除配置中的 `gate.overhead_tokens`，含未命中和重复调用 |
| `net_tokens` | `archive_tokens - returned_tokens - overhead_tokens`，允许负值 |
| `full_tokens` | 仅单次计量。省略重复文本前的预算内正文估算量 |

### 接续项目

`engram context --brief --cwd . --json` 或 `engram_context(brief=true, cwd="/work/reader")` 聚合多条会话。用 `items[].session_id` 和 `reference` 回查原文，`truncated` 表示预算未展示完整内容。仅显式选择该模式或统一入口的项目接续时核对本机目录。单目录下的 `Cargo.toml`、`package.json` 或 `pyproject.toml` 只读简单版本字段。Git 指标对应根目录的短提交号与 porcelain 变更条目数，未跟踪目录合计一条，忽略子模块。未读到的字段不作推断。

```bash
engram context                                      # 当前项目最近的工作
engram context "登录态 崩溃" --cwd /work/reader --max-tokens 1200
engram context --cwd /work/reader --limit 3 --since 30d --agent codex --json
```

- `engram context [query]` 默认用当前目录（`--cwd .`），遵循 [Git 工作树范围](#git-工作树范围)。省略查询词时查看近期会话。指定查询后，只从该项目中找相关记录。没有命中时不会扩大到其他项目。
- `--limit` 默认 3，范围 1–8。`--since` 接受 `30d`、`2w`、`6m` 或日期。`--agent` 限定来源客户端。可选 `--max-tokens`、`--json` 和 `--force-gate`，见下方预算与门禁说明。
- 优先核对用户修正、决策、待验证事项和产物。用会话 ID 追溯原文，避免将助手进度误当成最终结果。
- 预算紧时给相关修正和结论留出更多篇幅，长回复按估算 token 预算优先摘取命中处。对于能识别出原请求和字段的连续更正，优先展示该字段的最新更正。单独询问字段或显式限定用户消息时也会追踪更正。遇到 `timeout/retry` 这样的多字段列表，单说“改为 8s”时不推断所指字段。明确说“将 timeout 改为 8s”后，紧接着的“改为 9s”沿用 timeout。用 `ThetaRead timeout` 或 `ThetaRead 的 timeout` 查询时，优先显示 timeout 的最新更正，并过滤只确认其他字段改值的答复。英文标识符按完整名称匹配，忽略大小写，`timeout` 和 `timeout_ms` 分开处理。决策查询按时间列出相关更正。若预算连完整命中词都放不下，则跳过该匹配摘录。同一目录内可合并同一发言角色的重复证据，保留展示条目的来源。普通 `context --json` 在预算内用 `folded_sources` 列出证据全部折叠的会话 ID，这些会话不计入 `archive_tokens`。若后续会话有不同摘录却因预算不足整条未显示，返回 `partial: true`，正文在空间足够时也会提示。需要逐条核对时用 `search` 和 `show`。

`context --json` 返回 `sessions[].session_id`、`ended_at`、`ordered` 和 `evidence[]`。每条证据的 `kind` 表示用户修正、历史决定、助手报告或待核实事项等类别。`origin` 的 `role`、`index`、`phase`、`ts` 对应原消息的角色、同角色内从零起算的序号、阶段和时间戳（秒）。来源缺少时序时 `ordered` 为假，`origin` 可为空。文本预算限制证据内容，JSON 结构和字段名另计。

`context --json` 和 `search --json` 都有 `checked_at` 和 `has_unindexed_changes`。若索引仍有待处理的变化，CLI 和 MCP 文本也会显示检查时间与刷新提示。

### 盘点项目待办

用 `context` 接续最近的工作，用 `inbox` 盘点近期对话中还有哪些事需要跟进。已知主题时，可用 `decisions` 追溯相关决定和验证过程。

```bash
engram inbox
engram inbox --cwd /work/reader --since 30d --agent codex --state pending --json
engram inbox --cwd /work/reader --view review --json
engram inbox --cwd /work/reader --view marked --state changed
engram inbox --cwd /work/reader --deep --limit 40 --max-tokens 3000
```

- CLI 默认使用当前目录 `--cwd .`。MCP 用 `engram_inbox(cwd="/work/reader", state="pending")`，必填 `cwd`。用 `state` 选择历史状态，不传 `status`。可按客户端、时间或[关键词](#按关键词查找待办)筛选。
- `--limit` 控制扫描的近期会话数（1–64）。默认从最近的 24 个会话提取明确事项，文本预算 2,000 Token。`--deep` 将默认值提高到 64 个会话和 6,000 Token。显式指定的 `--limit` 和 `--max-tokens` 各自优先。[补查窗口外的变化](#补查窗口外的变化)时，`--limit` 还控制每批读取的会话数。`--force-gate` 的适用条件见[预算与门禁](#预算与门禁)。
- [个人标记](#管理个人标记)可以指向更早的会话。Engram 只补回能核对原文的标记事项，不带出同一会话的其他待办。有效目录、`--agent` 和 `--since` 筛选仍然生效，每页预算不变。
- 每个会话从最近的完整消息向前检查，最多 96 条、合计 128 KiB。跳过进度消息、引用块和代码围栏。遇到放不下的整条消息即停止检查该会话的更早内容。
- 需要复查的事项排在前面。普通清单优先展示每类有时间记录的最新一项，其余按时间从近到远排列。变化清单优先展示再次失败、用户更正和到期提醒。用 `--view` 选择视图，可配合 `--state` 单选一种[历史状态](#按事项查看历史状态)。例如 `engram_inbox(cwd="/work/reader", view="all", state="verified")`。
- 同一有效工作目录内，清单会归并只在列表标记、加粗或常见待验证措辞上有差别的同一事项，保留各次引用。自由改写的描述可能仍分开显示。不同设备、版本和目录分开处理。实施声明仍需验证，历史记录无法证明当前状态。
- 内容在本机提取，MCP 会将摘录返回调用客户端。分享输出前请检查路径、会话 ID 和原文。

| `--view` | 当前查询显示的事项 |
|---|---|
| `active`（未指定关键词时的清单默认值） | 默认列出 `pending`、`changed`、`reported_done` 和 `uncertain`，隐藏个人标记仍有效的事项 |
| `marked` | 已标记的事项，包括其中需要复查的事项 |
| `review` | 到期或出现新证据后需要复查的事项 |
| `changes` | [上次保存以来有变化的待办](#查看待办变化)，无检查点时返回当前活动待办 |
| `all`（关键词搜索和单项历史默认） | 全部事项，包括被隐藏的事项以及 `verified` 和 `decided` |

`--json` 中的 `coverage.scanned_sessions` 是实际扫描的会话数。`coverage.more_sessions=true` 表示还有符合筛选条件的会话未扫描。`coverage.limited_sessions` 统计因消息窗口、归档缺失或截断而覆盖不全的会话。`coverage.multiple_directories=true` 时文本同时列出各事项的有效目录。`coverage.total_items` 和 `coverage.by_status` 是筛选后、分页前的总项数和各状态数量。

`coverage.cross_session_items` 是当前筛选结果中由多个会话共同支持的事项数。`marked_items`、`hidden_items`、`review_items` 在视图和状态筛选前计数，分别表示已标记、因个人标记而隐藏、需要复查的数量。

用 `items[].evidence` 的序号从本页 `events` 取出 `session_id` 和 `reference`，可[精确回查](#精确回查)。

完整清单或精简清单若有 `truncated=true`，请检查 `next_cursor` 和 `min_tokens`，按[分页规则](#逐页查看证据)续查或提高预算重试。扩大扫描范围或更改筛选条件时，从首页重新查。即使读完所有页，仍可能有更早的会话未扫描。空结果不能证明项目没有待办。

### 按关键词查找待办

用 `engram inbox --query "开机启动"` 或 `engram_inbox(cwd="/work/reader", query="开机启动")` 查找证据中包含该片段的事项。默认在同一范围内搜索全部事项，包括已隐藏和已验证的事项。用 `--view active` 限定活动待办。`--view`、`--state`、`--reason`、`--since-last` 和 `--catch-up` 仍按原规则筛选。

```bash
engram inbox --cwd /work/reader --query "开机启动" --summary --json
engram inbox --cwd /work/reader --query "开机启动" --compact
# 从精简清单复制完整 ID 赋给 id
engram inbox --cwd /work/reader --query "开机启动" --item "$id" --json
# 从单项历史选择续查游标，赋给 cursor
engram inbox --cwd /work/reader --query "开机启动" --item "$id" --cursor "$cursor" --json
```

- `query` 可省略。去掉两端空白后须为 1–128 个字符的单行文本，不能含控制字符。默认按连续短语匹配，保留内部空格和标点。三种模式都按字面匹配，忽略大小写，不解析正则表达式，不扩展同义词。
- 同一条证据须包含所有词时，用 `engram inbox --query "真机 验证" --all-terms` 或 `engram_inbox(cwd="/work/reader", query="真机 验证", all_terms=true)`。不能跨句或跨消息拼接命中。
- **任一词匹配需每次手动开启。** 用 `engram inbox --query "构建 编译" --any-term` 或 `engram_inbox(cwd="/work/reader", query="构建 编译", any_term=true)`。一条证据中出现“构建”或“编译”即可。命中多个词也不会重复列出同一事项或同一条证据。连续短语和全部词搜索即使没有结果，也不会自动放宽条件。
- `--all-terms` 和 `--any-term` 互斥，开启任一项都必须提供 `--query`。MCP 的 `all_terms` 和 `any_term` 同样不能同时为 `true`，启用时必填 `query`。两者均按空白分词，包括全角空格，忽略大小写并去重，词序不限。重复输入的词只需出现一次。
- 搜索本次扫描中归入事项的已脱敏陈述，包括长句中未显示的部分。不搜索目录、标签、个人标记等元数据或未归入事项的消息。窗口和证据提取上限仍然有效。
- 先用整组证据确定历史状态和 ID，再按是否命中筛选事项。普通搜索清单显示 ID、整组证据和命中位置。精简清单与摘要从匹配的原文中选取预览或引用。可用 `--show-ids` 或 CLI 的 `--profile --json`。搜索不推进检查点，不能与写操作同用。

| 搜索时的 JSON 字段 | 含义 |
|---|---|
| `coverage.all_terms`、`coverage.any_term` | 仅开启相应模式时返回对应字段，值为 `true` |
| `events[].query_match.term_positions` | 仅任一词模式提供。按输入顺序列出本条证据命中的各词在原查询中首次出现的位置，从 1 起算，忽略大小写去重 |
| `coverage.matching_evidence`、`items[].matching_evidence` | 筛选结果和单个事项各自命中的证据条数。每条命中证据只计一次，即使含多个关键词或多个命中片段 |
| `events[].query_match.text`、`events[].query_match.reference` | 仅命中时提供，含命中处的上下文和可[精确回查](#精确回查)的引用。原事件的 `text` 和 `reference` 保持不变 |
| `events[].query_match.additional` | 词相距较远时，额外片段以 `{text, reference}` 数组返回。每段的 `reference` 均可配合同一事件的 `session_id` 回查。没有额外片段时省略 |
| `detail.next_match_cursor` | 单项历史中如有此值，可传给 `--cursor` 或 MCP 的 `cursor` 直接跳到后续命中处。用普通 `next_cursor` 按时间续查，保留中间的所有证据 |

例如，使用 `--query "iOS ios 构建 编译" --any-term` 时，若一条证据只出现“编译”和“iOS”，其 `term_positions` 为 `[1,4]`。

搜索“验证失败”只命中一条旧记录，后续该事项已验证通过，JSON 中仍可看到以下结果节选。

```json
{"coverage":{"matching_evidence":1},"items":[{"status":"verified","matching_evidence":1}]}
```

展开与续查时保留原查询、视图和筛选条件。同时保留原先启用的 `--all-terms` 或 `--any-term`，MCP 对应 `all_terms=true` 或 `any_term=true`。切换匹配模式后从首页重查。MCP 可用 `engram_inbox(cwd="/work/reader", query="开机启动", item="i1-…")`，将示例 ID 换为完整 ID。要核对命中原文，用 `engram_show(session_id=event.session_id, at=event.query_match.reference)`。

#### 查看任一词匹配的逐词统计

仅手动开启 `--any-term` 或 `any_term=true` 时返回 `coverage.term_counts`。CLI 和 MCP 的统计按词在输入中的位置列出本次展示量和总量，不回显查询词。查看[项目待办摘要](#查看项目待办摘要)时，可结合 `summary.added_for_terms` 核对补充的事项数。

| `coverage.term_counts[]` 字段 | 含义 |
|---|---|
| `position` | 忽略大小写去重后，该词在原输入中首次出现的位置，从 1 起算。数组按位置排序，未命中的词也保留，计数为 0 |
| `items`、`evidence` | 经过状态、变化原因、视图等筛选后，命中该词的事项总数和证据总数。用 `--item` 展开时只统计当前事项 |
| `shown_items`、`shown_evidence` | 本次输出保留的证据中，命中该词的事项数和证据数。摘要和精简清单每项只算入选的那条证据，预览文字可能截短 |

例如，运行 `engram inbox --query "iOS ios 构建 编译" --any-term --summary --json`。假设只有一个事项，两条证据都提到“编译”，其中一条还提到“iOS”。若摘要选中只提到“编译”的证据，`coverage.term_counts` 如下。

```json
[
  {"position":1,"items":1,"evidence":1,"shown_items":0,"shown_evidence":0},
  {"position":3,"items":0,"evidence":0,"shown_items":0,"shown_evidence":0},
  {"position":4,"items":1,"evidence":2,"shown_items":1,"shown_evidence":1}
]
```

对每个词，同一事项、同一条证据各只计一次。不同词的命中可能重叠，不能将各词计数相加。上例合计仍是一个事项、两条命中证据。由于“iOS”只出现在已选事项的另一条证据里，摘要不会再列一次该事项，`summary.added_for_terms` 为 0。`summary.unshown_terms` 为 `[{"position":1,"reason":"other_evidence","item_id":"i1-…"}]`（示例中的 ID 已简写）。第 3 个词“构建”没有命中，不列入该数组。

#### 检查待办搜索的空结果

指定 `--query` 且筛选后的事项总数为 0 时，CLI 和 MCP 会说明原因并提示如何重查。精简清单和摘要同样适用。诊断只使用本次扫描结果，不重复扫描、不自动扩大范围、不展示隐藏事项的内容，也不推进检查点。

| `coverage.empty.reason` | 含义和重查方式 |
|---|---|
| `filtered` | 有事项命中关键词，但全部被筛掉。核对下方排除计数，按需调整对应筛选后从首页重查 |
| `partial_scan` | 未命中，且扫描受限、窗口外仍有会话或检查点有缺口。核对 `coverage.limited_sessions`、`coverage.more_sessions` 和 `coverage.checkpoint_gap`。有检查点缺口时，可沿用原范围[补查窗口外的变化](#补查窗口外的变化) |
| `no_match` | 本次扫描范围内没有匹配事项，也没有已知的覆盖缺口。可改用更短的原文片段，或核对项目、客户端和时间范围 |

`coverage.empty.matched_items` 是按关键词命中的事项数，在状态、变化原因和视图筛选之前统计。程序依次用 `excluded_by_state`、`excluded_by_reason` 和 `excluded_by_view` 统计这三步排除的事项，每项只计入最先排除它的一步。视图可能排除已隐藏、已关闭或检查点以来没有变化的事项。

即使扫描覆盖不全，只要命中事项全部被筛掉，仍优先报告 `filtered`，同时保留 `coverage.empty.partial=true`。调整 `--limit` 或使用 `--deep` 可能改变会话窗口，进而切换[检查点范围](#保存与撤销检查点)。

没有指定关键词、仅因本页预算不足而未显示事项或 `--item` 失效时，不返回 `coverage.empty`。预算不足时按 `min_tokens` 提高预算，沿用本页原游标重试。ID 失效时重新列清单。

#### 检查多词搜索的空结果

`coverage.empty.terms` 仅适用于全部词匹配。用 `--all-terms` 或 `all_terms=true` 搜索至少两个不同的词且没有一条证据同时命中全部词时，才会返回该字段。统计范围仅限当前状态、变化原因和视图允许显示的事项。有完整命中但全部被筛掉时，仍返回 `coverage.empty.reason="filtered"`，省略 `terms`。

| `coverage.empty.terms.reason` | 当前可见证据中的情况 |
|---|---|
| `none_found` | 所有查询词都未出现 |
| `some_missing` | 只出现了部分查询词 |
| `split_evidence` | 同一事项的多条证据合起来才包含全部词 |
| `split_items` | 需要合并不同事项的证据才能找到全部词 |

`total` 和 `matched` 分别统计查询词数和已找到的词数，均忽略大小写并去重。`missing_positions` 列出每个缺词在原输入中首次出现的位置，从 1 起算。所有词都出现过时，该数组为 `[]`。

例如，运行 `engram inbox --query "iOS ios 真机 验证" --all-terms --json`。若只缺“真机”，`coverage.empty.terms` 如下。

```json
{"reason":"some_missing","total":3,"matched":2,"missing_positions":[3]}
```

诊断不回显查询词或来源，不会放宽匹配条件。扫描受限时仍需结合 `coverage.empty.reason="partial_scan"` 和 `coverage.empty.partial=true` 判断覆盖范围。

### 逐页浏览精简清单

用 `engram inbox --compact` 或 `engram_inbox(cwd="/work/reader", compact=true)` 逐页查看所有匹配事项。筛选条件、总数和排列顺序与完整清单一致，每页能显示的项数取决于文本预算。只想看各类代表项时，可用[待办摘要](#查看项目待办摘要)。

```bash
engram inbox --cwd /work/reader --compact --json
# 若返回 next_cursor，把它的值赋给 cursor
engram inbox --cwd /work/reader --compact --cursor "$cursor" --json
# 复制所选事项的完整 ID 赋给 id，去掉精简模式和清单游标
engram inbox --cwd /work/reader --item "$id" --json
```

每项显示历史状态、变化原因、个人标记和复查提示，并列出证据条数、完整 ID 和一条短预览。未指定关键词时，预览优先选取触发提醒的证据。预览最多保留 64 个原文字符。省略号可能表示截短或命中片段之间有间隔。遇到相同预览时，结合时间或会话信息区分。状态依据本次扫描中该事项的全部证据判断。

| JSON 字段 | 含义 |
|---|---|
| `coverage.compact` | 为 `true` 表示当前是精简清单 |
| `items[].preview` | 用于浏览的短预览 |
| `items[].evidence_stats` | 与[摘要](#查看项目待办摘要)相同的证据统计。每项仅附一条引用，`omitted` 是其余证据数 |
| `items[].evidence[0]` | 本页 `events` 中对应原文的下标。核对这条引用可用该事件的 `session_id` 和 `reference` [精确回查](#精确回查) |

精简清单支持 `--show-ids`、CLI 的 `--profile --json` 及各项只读筛选，包括 `--catch-up`。翻页时保留 `--compact` 和原筛选参数。切换模式或范围后，从首页重新查。要[展开单个事项](#展开单个事项)，保留补查和筛选参数，改用 `--item`。`--compact` 不能与 `--summary`、`--item` 或写操作同用。

### 查看项目待办摘要

用 `engram inbox --summary` 或 `engram_inbox(cwd="/work/reader", summary=true)` 查看总数、优先事项和有原文出处的代表项。摘要沿用完整清单的项目范围、门禁、会话和消息上限。先按视图、历史状态和变化原因筛选，再从全部匹配事项中选取代表项。

```bash
engram inbox --cwd /work/reader --summary
engram inbox --cwd /work/reader --view review --summary --json
# 已有支持补查的检查点时，先看变化摘要，再展开同一范围的清单
engram inbox --cwd /work/reader --catch-up --summary --json
engram inbox --cwd /work/reader --catch-up --json
```

摘要优先列出到期提醒、新的待核实记录、用户更正和需复查事项，最多选取 8 个优先代表项。预算允许时，每种匹配的历史状态至少有一个代表项，优先项也可代表所属状态。每项只附一条原文引用。历史状态来自该事项的整组证据，仍需另行确认当前情况。

仅在手动开启任一词匹配并查看摘要时，例如 `engram inbox --query "构建 编译" --any-term --summary` 或 `engram_inbox(cwd="/work/reader", query="构建 编译", any_term=true, summary=true)`，程序会先保留按上述规则选出的代表项和引用。若还有查询词未展示，就用剩余预算从尚未列出的普通事项中补选，优先考虑命中事项较少的词。每个事项仍只列一次，附一条可回查的原文。其他匹配模式不会自动切换到任一词匹配。

| JSON 字段 | 含义 |
|---|---|
| `coverage.total_items`、`coverage.by_status` | 筛选后的全部事项数及各历史状态的数量 |
| `summary.shown_items`、`summary.omitted_items` | 实际列出及未列出的事项数，两者之和为 `coverage.total_items` |
| `summary.added_for_terms` | 为展示尚未列出的词而补选的事项数，已计入 `summary.shown_items`。仅在任一词模式的摘要中返回，没有补选时为 0 |
| `summary.unshown_terms` | 仅在任一词模式的摘要中列出筛选后有命中、但入选引用未展示的词。数组元素为 `{position, reason, item_id}`，含可展开的完整事项 ID，按各词在原输入中首次出现的位置从小到大排列，从 1 起算。没有此类词时省略整个字段 |
| `summary.suggested_max_tokens` | 仅供任一词摘要手动重试。当前预算放不下补充示例，且在同一快照中按原规则重试能保留已展示词并展示更多命中词时，才提供此建议 |
| `summary.attention_items` | 匹配的优先事项总数，同一事项只计一次 |
| `summary.review_items` | 筛选后需复查的事项数。`coverage.review_items` 在筛选前计数 |
| `summary.new_pending`、`summary.user_update`、`summary.due` | 按 `review_reason` 或 `change_reason` 统计新的待核实记录、用户更正和到期提醒。各类可能重叠 |

摘要的 `items[].evidence_stats` 只统计本次扫描并保留的同一事项的证据。用 `evidence[0]` 找到对应的 `events` 记录，从中取出 `session_id` 和 `reference`，执行 `engram show "$session_id" --at "$reference"` [回查原文](#精确回查)。

| `evidence_stats` 字段 | 含义 |
|---|---|
| `total`、`omitted` | 证据总数、摘要未展示的证据数。摘要列出一条，故 `omitted = total - 1` |
| `sessions` | 这些证据来自多少个不同会话 |
| `first_ts`、`last_ts` | 已知的最早和最晚原消息时间（Unix 秒）。全部时间未知时两者均为 `null` |
| `unknown_time` | 缺少原消息时间的证据数，计入总数，不参与时间比较 |
| `backfilled` | 补录的证据数。仅当 `since_checkpoint=true` 且原消息时间早于同一事项中已知的最晚旧证据时间时计入 |
| `repeat_failures` | 明确报告失败且原消息时间晚于同一事项中至少一条明确失败记录的证据数。仅待验证、时间未知或内容被截断的记录不计入 |

判断本次变化或复查的原因时，仍看 `change_reason` 和 `review_reason`。用户更正为 `user_update`，只有提醒到期时为 `due`。`new_pending` 也可能只表示新增待核实记录。即使 `repeat_failures` 大于零，失败也可能早已发生。核对补录时按原消息日期判断先后，不能用导入时间推断失败日期。

摘要可配合 `--view`、`--state`、`--since-last`、`--catch-up`、`--reason` 和 CLI 的 `--profile --json`，遵循原参数的组合限制。MCP 可用 `engram_inbox(cwd="/work/reader", catch_up=true, summary=true)` 查看补查摘要。

手动使用 `--any-term --summary` 或 `any_term=true, summary=true` 时，若[逐词统计](#查看任一词匹配的逐词统计)中某个词的 `evidence` 大于 0 且 `shown_evidence` 为 0，可按词位核对下列原因。一个词有多个候选时，按表中顺序只报告首个适用原因。

| `summary.unshown_terms[].reason` | 原因和核对方法 |
|---|---|
| `budget` | 文本预算不足以容纳代表项或补充示例。可直接展开事项，或查看下方预算提示 |
| `other_evidence` | 同一事项已选另一条引用。可[展开单个事项](#展开单个事项)核对其他证据 |
| `attention_limit` | 已选满 8 个优先代表项。可直接展开对应事项 |

**直接核对原文**时，上述三种情况都可用 `summary.unshown_terms[].item_id`。保留原查询、任一词开关、项目范围和筛选参数，将 `--summary` 换成 `--item "$id"`。MCP 去掉 `summary` 并传 `item`。

```bash
engram inbox --query "构建 编译" --any-term --summary --json
# 将目标词位对应的完整 item_id 赋给 id
engram inbox --query "构建 编译" --any-term --item "$id" --json
```

在单项历史中核对 `events[].query_match.term_positions` 是否包含该条目的 `position`。若本页未找到，沿 `next_cursor` 逐页续查。其他词也可能命中该事项。

**手动调整摘要预算**时，`min_tokens` 用于恢复基础代表项。`summary.suggested_max_tokens` 是可选的预算建议，不保证是最低值。两者可以同时出现，程序不会自动重试。CLI 用 `--max-tokens N`，上限 12,000。MCP 用 `max_tokens=N`，上限 6,000。超过 6,000 的建议仅适用于 CLI。同一事项已选另一条引用或优先代表项已满时，单靠增加预算无法解除这些限制。

文本空间允许时，CLI 和 MCP 会按词位给出提示，不回显查询词。预算极小时，可用 CLI 加 `--json` 查看。补充示例未能覆盖所有命中词时，系统不会仅因此设置 `truncated=true` 或返回 `min_tokens`。

摘要不分页，不接受 `--cursor`、`--compact` 或 `--item`，也不返回 `next_cursor`。即使 `truncated=false`，仍可能有事项未列出，数量见 `summary.omitted_items`。需要所有事项及其完整证据时，去掉 `--summary` 或 MCP 的 `summary`，保留其余参数从首页查起。

查看摘要不会推进检查点。个人标记、保存和撤销均需单独执行。**即使只读了摘要，保存检查点也会覆盖未列出的事项。**

### 展开单个事项

从[关键词搜索](#按关键词查找待办)、摘要或[精简清单](#逐页浏览精简清单)复制完整 ID，或从 JSON 取 `items[].item_id`。未指定关键词的普通文本清单默认省略 ID，加 `--show-ids` 或 MCP 的 `show_ids=true` 即可显示。用 `--item` 或 `engram_inbox(cwd="/work/reader", item="i1-…")` 逐页核对该事项的证据，调用时填入完整 ID。

```bash
engram inbox --cwd /work/reader --summary
# 把所选事项的完整 ID 赋给 id
engram inbox --cwd /work/reader --item "$id" --json
# 若返回 next_cursor，把它的值赋给 cursor
engram inbox --cwd /work/reader --item "$id" --cursor "$cursor" --json
```

沿用取 ID 时的 `--cwd`、`--limit`、`--agent`、`--since`、`--deep`、`--query` 和补查参数。保留原先启用的 `--all-terms` 或 `--any-term`。默认在同一窗口的全部事项中查找，包括已标记、已隐藏或已验证的事项。显式指定 `--view`、`--state`、`--reason`、`--since-last` 或 `--catch-up` 时，仍遵循原筛选和检查点规则。查询不会自动扩大范围。ID 不存在、证据版本变化、有效项目目录改绑或事项被筛掉时，按原条件重新列清单。

证据按原消息时间从早到晚分页。时间未知的记录保留在末尾，跨会话同一时间的记录无法判断先后。历史状态依据本次扫描保留的全部证据判断。每页都保留该状态和当前个人标记。查询不提供标记操作日志，也不会推进检查点。

| JSON 字段 | 含义 |
|---|---|
| `detail.offset`、`detail.shown`、`detail.remaining` | 从 0 起算的本页起点、本页展示条数、本页之后剩余条数 |
| `items[0].evidence_stats` | 与[摘要](#查看项目待办摘要)统计范围相同。`omitted` 是本页未展示的条数，包括前面各页已读的证据 |
| `items[0].evidence` | 本页 `events` 数组的下标。用对应事件的 `session_id` 和 `reference` 执行 `engram show "$session_id" --at "$reference"` [回查原文](#精确回查) |

CLI 可加 `--profile --json`。预算不足时按 `min_tokens` 提高预算，用本页原游标重试。换 ID 或范围后从首页重新查。`--item` 不能与 `--summary` 或 `--compact` 同用，`--item` 和 `--show-ids` 都不能用于写操作。

### 查看待办查询耗时

`engram inbox --profile --json` 在顶层返回 `timings_us`，单位为微秒。仅 CLI 的只读待办查询支持 `--profile`，需配合 `--json`。例如用 `engram inbox --view marked --profile --json` 查看旧标记回查耗时。

| 字段 | 计时范围 |
|---|---|
| `discovery` | 查找来源目录和文件 |
| `cache_read` | 检查索引版本并读取文件签名缓存 |
| `signatures` | 核对来源文件及其依赖的签名 |
| `checkpoint_read` | 查看变化时读取、核对检查点并选择当前范围 |
| `session_query` | 解析项目范围、筛选会话，查看变化时还包括比对会话指纹 |
| `read_evidence` | 读取所选会话并提取待办证据 |
| `mark_lookup` | 按个人标记回查缺少的证据 |
| `total` | 查询总耗时，含整理事项和分页，不含进程启动和 CLI 输出 |

各分项只计量部分工作，直接看 `total` 即可取得查询总耗时，无需累加。

自 1.15.1 起，首次运行 `engram build` 会为已有索引补建 `inbox_spans` 表，后续随变化的会话更新。表中只关联会话标识、校验值和语句分类与位置，不复制消息正文。每次查询仍读取归档消息，核对角色和内容，重新判断项目归属、个人标记与到期时间。没有位置表、记录缺失、校验失败或时间筛选改变消息范围时，按原文重新提取。查询不会写入位置表。

常驻进程可复用最近一次读取的检查点，限一个范围且文件不超过 8 MiB。每次都重新读取文件并逐字节核对，任一字节改变都会重新校验所有范围和撤销记录。大文件仍可用。CLI 各进程独立读取，检查点格式保持兼容。

### 管理个人标记

个人标记只影响待办清单，保留原有的历史状态和引用。MCP 不能修改标记。由用户明确选定事项和操作后，用 CLI 写入标记。完整 ID 也可从[单项历史](#展开单个事项)或操作回执中取得。先执行 `engram inbox --cwd /work/reader --view all --json`，核对证据并把目标事项的 `item_id` 赋给 `id`。

| 操作 | CLI 示例 |
|---|---|
| 个人已核实 | `engram inbox --cwd /work/reader --check "$id"` |
| 一周后再看 | `engram inbox --cwd /work/reader --later "$id" --until 7d` |
| 忽略 | `engram inbox --cwd /work/reader --ignore "$id"` |
| 清除个人标记 | `engram inbox --cwd /work/reader --clear "$id"` |
| 撤销该事项上一次操作 | `engram inbox --cwd /work/reader --undo "$id"` |

每次只选一项操作。沿用查询时的 `--cwd`、`--limit`、`--deep`、`--since` 和 `--agent` 范围，写入时省略 `--query`、`--all-terms`、`--any-term`、`--summary`、`--compact`、`--item`、`--show-ids`、`--view`、`--since-last`、`--reason`、`--state`、`--cursor`、`--max-tokens` 和 `--profile`。证据变化后重新查询并取新的 `item_id`。修改后从首页重新查看，旧游标不再适用。

若从 `engram inbox --cwd /work/reader --catch-up --json` 取得 `item_id`，标记、清除或撤销个人标记时也要带 `--catch-up`。例如 `engram inbox --cwd /work/reader --catch-up --check "$id"` 会按补查范围核对证据。个人标记不会推进检查点。

`--later` 需配合 `--until`，接受正整数与单位 `s`、`m`、`h`、`d`、`w`（秒、分钟、小时、天、周），也可指定带时区的未来 RFC 3339 时间。到期与否在查询时判断。期限到达、出现新的失败或待核实记录、用户再次更正时，事项会重新出现在 `active` 和 `review` 中，原标记仍可在 `marked` 中查看。扩大时间范围时，早于标记时最新证据的旧失败不会触发提醒。同一时刻或缺失时间的记录按原文引用区分。

`inbox --json` 的 `items[]` 保留 `status` 和 `evidence`，另有以下字段。写入个人标记时加 `--json` 返回标记信息，省略历史状态和证据。

| 字段 | 含义 |
|---|---|
| `item_id` | 展开或操作当前事项时使用的完整 ID |
| `personal` | 可选。个人标记 `state` 为 `checked`、`later` 或 `ignored`。可选的 `until` 为 Unix 时间戳，单位为秒 |
| `hidden`、`needs_review` | 是否因标记而隐藏，是否需要复查 |
| `review_reason` | 可选。新失败或待核实记录为 `new_pending`，用户更正为 `user_update`，到期为 `due` |
| `can_undo` | 能否撤销该事项上一次标记操作 |

个人标记独立保存在 `<kb_root>/_system/inbox.json`。从 1.13.1 起，新标记会保存会话和消息的哈希定位信息，不保存对话原文。即使原会话已排在最近 64 个会话之外，仍可用 `--view marked` 回查，期限到达后用 `--view review` 查看。原文无法核对时会有提示。

`coverage.recovered_items` 统计通过标记补回证据的事项数，`coverage.unavailable_marks` 统计在原项目和筛选条件下无法完整核对原文的标记数。窗口外的定向回查不计入 `scanned_sessions`。

从 1.14.1 起，新标记还可保存 SQLite 行号 `doc_id`，用于加快定位。程序会先核对会话哈希。行号缺失、失效或指向其他会话时，仍会在原筛选条件下按哈希查找。1.13.1 之前的标记缺少哈希定位信息，若需在窗口外继续跟进，可在事项仍可见时核对原文并重新标记。自动建库会保留标记。

### 查看待办变化

`engram inbox --since-last` 等同于 `engram inbox --view changes`，两种写法任选一种。MCP 用 `engram_inbox(cwd="/work/reader", view="changes")`。可配合 `--state` 筛选历史状态，例如用 `--state verified` 查看新增的验证通过记录。按[分页规则](#逐页查看证据)续查。查询、翻页和切换视图都不会保存进度。

```bash
engram inbox --cwd /work/reader --since-last --json
engram inbox --cwd /work/reader --view changes --state pending
```

当前范围还没有检查点时，Engram 会提示并显示当前活动待办。保存检查点后，程序比较本批事项的原文引用，列出新增事项、新的待核实记录或失败、用户更正及其他新增证据。推迟处理的事项到期也会列出。个人标记仍然生效，需要复查的事项会重新出现。仅有旧记录移出会话窗口时，不单独算作变化。结果只反映本次查询覆盖的范围。

`--json` 的 `coverage.has_checkpoint` 表示当前范围是否已有检查点，`coverage.checkpoint_at` 为可选的保存时间（Unix 秒）。有检查点时，按 `items[].change_reason` 查看变化原因。完整清单会保留同一事项在本批的新旧证据。“新增”（`events[].since_checkpoint=true`）表示本次查到的引用未记录在检查点中。1.15.0 新保存的检查点还会记录窗口外各会话最近至多 96 条可用消息的指纹。追加回复时，未改动的旧消息会按位置和内容核对。只在首次保存、升级旧检查点或会话变化时补算缺少的指纹，不保存消息正文。使用 1.14.1 保存的检查点补查时，未曾记录的旧消息也可能标为“新增”，请核对日期。若只有期限到达，原有证据仍为 `false`。无检查点时省略变化原因和原文变化标记。

普通变化清单默认查最近 24 个会话，深查为 64 个。保存进度前，可用以下字段判断是否可能漏项。

- `coverage.more_sessions=true` 表示还有更早的会话，单凭此项无法判断它们是否有变化。
- `coverage.checkpoint_gap=true` 表示窗口外可能还有待办变化。`coverage.pending_sessions` 统计上次保存以来，窗口外新增或更新的会话数。有变化的会话可能没有待办。
- 1.14.0 的检查点没有会话指纹，因此省略 `pending_sessions`。若还有更早的会话，`checkpoint_gap` 为真，文本也会提示无法确认窗口外是否有变化。首次查询没有检查点时，不提示漏项。

#### 按原因筛选

在已有检查点的范围中，用 `--reason` 或 MCP 的 `reason` 选择一种变化原因。可与历史状态 `--state` 或 `state` 同时筛选。例如 `engram inbox --reason new_pending --state pending` 查看已有事项中新增了待核实或失败记录、当前仍待处理的事项。JSON 的 `coverage.reason` 记录所选原因。

每项只列一个原因。首次出现的事项归为 `new_item`。已有事项按最新一条新增证据分类，仅在没有新增证据时才按到期提醒分类。原因筛选仅供查询，不能与写操作同用。

| `--reason` | 含义 |
|---|---|
| `new_item` | 检查点中没有的事项 |
| `new_pending` | 新增待核实记录或失败 |
| `user_update` | 用户再次更正 |
| `due` | 推迟处理的期限已到 |
| `updated` | 其他新增证据 |

#### 补查窗口外的变化

如果两次查看之间新增了很多会话，沿用原来的筛选条件和会话数上限，执行 `engram inbox --catch-up`。MCP 用 `engram_inbox(cwd="/work/reader", catch_up=true)`。补查需要 1.14.1 或更新版本保存的检查点。1.14.0 的检查点仍可用 `--since-last`，无法据此补查窗口外的会话。

```bash
engram inbox --cwd /work/reader --catch-up --json
# 若有 next_cursor，把它的值赋给 cursor，保留原有参数
engram inbox --cwd /work/reader --catch-up --cursor "$cursor" --json
# 改为只看用户更正时，从第一页开始
engram inbox --cwd /work/reader --catch-up --reason user_update --json
```

查询时，`--catch-up` 和 `--reason` 都会自动选择变化视图。可显式加 `--since-last` 或 `--view changes`，不能与其他视图同用。MCP 中的 `catch_up=true` 和 `reason` 遵循相同规则，例如 `engram_inbox(cwd="/work/reader", catch_up=true, reason="user_update")`。`engram_inbox` 不会修改检查点。

Engram 保留近期窗口，只补查同一范围内指纹新增或变化的较早会话。按 `--limit` 分批读取会话，合并各批证据并判断状态。完整清单按事项分页，同一事项的证据不会拆开。[展开单个事项](#展开单个事项)后按证据分页。例如检查点的 `--limit` 为 3 时，补查会保留最近 3 个会话，再每批读取至多 3 个发生变化的较早会话。完整清单每页可以显示多个事项。翻页时按[分页规则](#逐页查看证据)继续使用原参数。

| 补查时的 JSON 字段 | 含义 |
|---|---|
| `coverage.catch_up` | 为 `true` 表示已开启补查 |
| `coverage.extra_sessions` | 窗口外额外补查的会话数 |
| `coverage.pending_sessions` | 补查后为 0，表示没有等待补查的会话 |
| `coverage.remaining_items` | 完整清单或精简清单本页之后还有多少事项未展示。[摘要](#查看项目待办摘要)中看 `summary.omitted_items`，单项历史的剩余证据数看 `detail.remaining` |
| `coverage.limited_sessions` | 只能核对部分消息的会话数。补查不会解除单个会话的消息和字节限制 |

#### 保存与撤销检查点

**只有用户明确要求时才保存或撤销检查点。** 保存会记录近期窗口内全部事项的指纹，包括尚未翻到的页、已标记和已关闭的事项。即使刚才只看了 `pending` 或按关键词、原因筛选，保存时也会覆盖本批其他事项。个人标记、历史状态和原文保持不变。

从 1.14.1 起，保存还会记录同一筛选范围内全部会话的修订哈希，不复制原文。保存前留意漏项提示。即使还没看过窗口外的变化，保存后也会以这些会话的当前版本为下次比较的起点。若误保存，可单步撤销。

| 操作 | CLI 示例 |
|---|---|
| 保存当前进度 | `engram inbox --cwd /work/reader --checkpoint --json` |
| 单步撤销上一次保存 | `engram inbox --cwd /work/reader --undo-checkpoint --json` |

- 保存、查看和撤销时，沿用相同的 `--cwd`、`--agent`、`--since` 和实际会话数上限。默认上限为 24，`--deep` 改为 64，显式 `--limit` 优先。不同范围的检查点相互独立。
- 保存或撤销检查点要单独执行，不能同时修改个人标记或使用 `--catch-up`。省略 `--query`、`--all-terms`、`--any-term`、`--summary`、`--compact`、`--item`、`--show-ids`、`--view`、`--since-last`、`--reason`、`--state`、`--cursor`、`--max-tokens` 和 `--profile`。同一范围内重复保存相同内容不会消耗撤销机会。
- 写操作加 `--json` 返回 `has_checkpoint`、事项数 `item_count`、本次是否更改 `changed` 和能否撤销 `can_undo`。有检查点时，`saved_at` 为保存时间（Unix 秒）。撤销后若没有检查点，下一次查询会再次提示。
- 检查点的哈希和时间保存在 `<kb_root>/_system/inbox-checkpoints.json`。建议升级前将该文件与个人标记文件 `_system/inbox.json` 一并备份。新版可读取旧文件，旧程序可能无法识别新增字段。

### 追溯项目决策

```bash
engram decisions "开机启动"
engram decisions "开机启动" --deep --limit 8
engram decisions "开机启动" --cwd /work/reader --agent codex --since 90d --limit 6 --max-tokens 2000 --json
# 从同一条事件复制 session_id 和完整 reference，分别赋给下面两个变量
engram show "$session_id" --at "$reference"
```

- `engram decisions <query>` 必须指定非空主题。`--cwd` 默认取当前目录 `.`，可指定项目根目录或别名。只查所选项目，不会转为全局检索。`--agent` 可限定来源客户端。
- `--since` 只保留有时间且在范围内的消息，支持 `30d`、`2w`、`6m` 或日期。决策追溯会比较筛选后排名前 24 的候选，利用已索引的结论和回复摘录优先选择含相关修正、待验证事项、验证结果和实施记录的会话。最终最多选取 `--limit` 个会话，每个会话可贡献多条事件。普通 `search` 排序不变。
- 问“某功能后来做了哪些修改？”时，程序按主题筛选候选，再用完整问句辅助排序。若候选过多且摘要不足，还会从已筛选的候选中选取一部分，核对归档答复中同一主题的实施记录。会话数上限和文本预算不变。
- 单主题查询命中大量会话时，程序还会从已筛选的候选中核对长会话中段的简短验证答复。
- 默认最多查 6 个会话，预算 2,000 Token。`--deep` 将默认值提高到 12 个会话和 6,000 Token。显式指定的 `--limit`（1–12）和 `--max-tokens` 分别优先。例如上面的 `--deep --limit 8` 最多查 8 个会话，预算仍为 6,000 Token。深度追溯沿用原有的项目筛选、[预算上限和门禁](#预算与门禁)。
- 每页事件按实际消息时间跨会话排列。缺少时间或可靠顺序的记录单独标明。用 `show` 核对原文，顺序未知时可改用 `--mode full`。先后顺序不能证明因果，历史记录也不能确认当前状态。

`--json` 的 `checked_at`、`has_unindexed_changes` 表示索引检查时间和是否有待索引变化。`uncertain_order` 提示存在时间缺失或不同会话时间相同的记录。结果未显示完时见[逐页查看证据](#逐页查看证据)。JSON 字段名和结构不计入文本预算。

时间线可从一条回复中摘录多个直接关联主题的事项，同一类别最多保留 4 条，优先保留直接命中或带提交号的片段。带主题的提问可关联同轮答复和紧接的简短更正。

用户先明确更正要求、再追问原因时，前半句的更正可保留为 `user_update`。单纯询问或提出假设仍按问题处理。分类由本地规则识别，可能遗漏含蓄的决定。没有记录时不能据此判断某件事未曾发生。

| 事件字段 | 含义 |
|---|---|
| `session_id`、`cwd` | 来源会话 ID 和有效项目目录 |
| `origin`、`ordered` | 原消息的 `role`、同角色内从零起算的 `index`、时间戳 `ts`（秒）和阶段 `phase`。`ordered` 表示来源是否有可靠的消息顺序 |
| `location`、`text`、`clipped` | 消息位置和脱敏摘录。字符偏移从原消息的第 0 个 Unicode 字符开始计算。`clipped` 为真表示单条摘录有所省略 |
| `reference` | 带校验码的位置，可连同本条事件的 `session_id` 用于[精确回查](#精确回查) |
| `kind` | `request` 请求、`decision` 决定、`user_update` 用户修正、`implementation` 实施记录、`verification` 验证记录、`pending` 未决事项、`artifact` 提交等产物 |

Engram 在本机追溯，不主动向外部服务发送归档。通过 MCP 调用时，结果会返回调用方。

#### 限定决策证据的日期范围

只查 2026 年 11 月 30 日的消息时，把次日设为截止日。可以先看分类概览，再看当天的验证记录。

```bash
engram decisions "开机启动" --cwd /work/reader --since 2026-11-30 --before 2026-12-01 --overview
engram decisions "开机启动" --cwd /work/reader --since 2026-11-30 --before 2026-12-01 --kind verification
```

MCP 用 `engram_decisions(cwd="/work/reader", query="开机启动", since="2026-11-30", before="2026-12-01", overview=true)`。回查验证记录时，将 `overview=true` 换成 `kind="verification"`，保留两个日期。

- 默认不设截止日。`--before` 可单独使用，须严格按 `YYYY-MM-DD` 填写有效公历日期。按本地时区计算，只保留截止日零点之前的消息，不含当天。如果时区调整跳过了当天零点，程序会提示日期无效。与 `--since` 同用时，包含起点，起点须早于截止日。单用 `--since` 的规则不变。
- 先选取会话时间与查询范围相交的候选，再按消息时间筛选。跨日会话中，11 月 30 日深夜的消息可以入选，12 月 1 日零点起的消息会被排除。按日期筛选时，缺少时间或时间无效的消息也会被排除。
- 指定起止日期时，文本按本地时间标明包含起始日、不含截止日。上例的两个日期相邻，简写为“本地 2026-11-30 当天”。`--since 1d` 的起点是查询时刻往前推 24 小时，按相对时间显示。
- 查时间线、按类型回查或看分类概览时，可用 `--json` 核对顶层字段。`since` 保留去掉首尾空白后的原始输入，空值省略。指定截止日时，`before` 显示该日期。未指定日期条件时，两个字段均省略。
- 候选会话数仍受 `--limit` 限制。证据总数、类型缺失提示、分类概览和续读预算都按本次范围计算。
- 时间线可同时按类型筛选。翻页或从概览按类型回查时保留 `since`、`before` 和其他查询条件。更改或撤销日期条件后，从首页重查。
- `--before` 仅用于决策时间线和概览，不能与 `--status` 同用。MCP 仅 `engram_decisions` 接受 `before`，不能搭配 `status=true`。待办和其他工具不支持该参数。

#### 查看决策证据分类概览

先看一个主题下有哪些记录，再按需展开原文。

```bash
engram decisions "开机启动" --cwd /work/reader --since 90d --overview
engram decisions "开机启动" --cwd /work/reader --since 90d --kind pending --kind verification
```

MCP 先用 `engram_decisions(cwd="/work/reader", query="开机启动", since="90d", overview=true)`。要看原文，去掉 `overview`，保留同一主题和范围，传 `kind="verification"` 或 `kinds=["pending","verification"]`。概览不会自动展开原文。

概览默认关闭，沿用时间线的候选会话、主题、项目和筛选条件，也可使用 `--deep`。CLI 的 `--overview` 不能与 `--kind`、`--status` 或 `--cursor` 同用。MCP 的 `overview=true` 不能与 `kind`、`kinds`、`status=true` 或 `cursor` 同传。

完整概览为有记录的类型逐一列出对应的 `--kind`。只有预算放不下完整概览时，CLI 和 MCP 才会自动尝试紧凑格式，无需额外开关。单日查询会缩短日期提示。紧凑格式仍列出总数和七类计数，注明当前状态未经核实，保留来源不完整和未索引变化的提示。回查时只给通用的 `--kind` 用法。所需预算按本次计数和提示文字计算。

用 `--overview --json` 查看分页前的统计。概览不包含原文、会话信息或事项状态，`events` 固定为 `[]`，不返回 `items`、`page` 或 `next_cursor`。

| JSON 字段 | 含义 |
|---|---|
| `overview.total_evidence` | 当前范围内提取到的证据总条数 |
| `overview.total_by_kind` | 上表七类证据各有多少条，包含零值，合计等于 `overview.total_evidence` |
| `overview.source_partial` | 为 `true` 时，部分来源未能完整处理。另看 `has_unindexed_changes` 判断是否有待索引的变化 |
| `overview.full_tokens` | 始终返回。显示完整格式及各命中类型的回查命令所需的总预算 |
| `min_tokens` | 显示全部分类计数所需的最低预算。只有紧凑格式也放不下时才返回 |

若连紧凑格式也放不下，文本不会列出残缺的分类计数。JSON 仍返回完整计数，并给出 `truncated=true` 和 `min_tokens`。要看全部计数，用 `min_tokens` 设置 `--max-tokens` 或 `max_tokens`，沿用原查询重试。要看逐类回查命令，改用 `overview.full_tokens`。来源不完整也可使 `truncated=true`，提高预算无法补齐来源缺失或尚未索引的记录。

#### 按日查看决策证据

想先看看哪几天讨论过某个主题，可手动开启按日概览，再选一天读原文。

```bash
engram decisions "开机启动" --cwd /work/reader --overview --by-day
engram decisions "开机启动" --cwd /work/reader --since 2026-11-30 --before 2026-12-01
```

MCP 用 `engram_decisions(cwd="/work/reader", query="开机启动", overview=true, by_day=true)`。要读 11 月 30 日的原文，去掉两个概览参数，把起点设为当天，截止日设为次日。对应调用为 `engram_decisions(cwd="/work/reader", query="开机启动", since="2026-11-30", before="2026-12-01")`。

- `--by-day` 必须与 `--overview` 同用。MCP 仅 `engram_decisions` 支持 `by_day=true`，且须传 `overview=true`。沿用概览的日期、项目、客户端、候选会话数、深度和预算设置，不能同时筛类型、查状态或传游标。
- 按消息的本地日期从新到旧统计证据条数，时间不详的记录单列。只显示统计，不返回摘录或引用，也不推断事项状态。
- 统计仅覆盖本次选中的候选会话。改查某一天时，程序会重新选择候选，条数可能变化。概览中未列出的日期也可能有相关证据。

加 `--json` 仍可查看 `overview.total_evidence`、七类计数 `overview.total_by_kind`、`overview.source_partial` 和完整格式预算 `overview.full_tokens`。以下两个字段仅在按日概览中返回。

| JSON 字段 | 含义 |
|---|---|
| `overview.by_day` | 按日期降序排列的数组，例如 `[{"date":"2026-11-30","count":3}]`。日期格式为 `YYYY-MM-DD`，`count` 是当天的证据条数 |
| `overview.undated` | 时间不详的证据条数，最少为 0。加上各日条数后等于 `overview.total_evidence` |

预算不足时先尝试紧凑格式。若仍放不下所有日期，文本不会显示残缺的日期表。CLI 的 JSON 保留全部日期行，并给出 `min_tokens`。可直接读取 JSON，或按提示提高预算重试。也可缩小日期范围后重新查询。

#### 按类型回查决策证据

```bash
engram decisions "开机启动" --kind pending --json
engram decisions "开机启动" --kind pending --kind verification --since 90d --json
```

只有决策时间线支持类型筛选。按[事件表](#追溯项目决策)中的 `kind` 原样填写类型名，省略时保留全部类型。CLI 每选一类加一次 `--kind`。MCP 可传单个字符串 `kind="pending"`，也可用 `engram_decisions(cwd="/work/reader", query="开机启动", kinds=["pending","verification"], since="90d")`。数组 `kinds` 不能为空，也不能与 `kind` 同传。筛选类型时不能用 `--status` 或 `status=true`。

Engram 从原查询选出的候选会话中提取时间线证据，保留属于任一所选类型的记录。重复类型只算一次。所有命中沿用原时间线的排序和分页规则，计数和预算建议按合并后的结果计算。`pending` 表示当时待核实，判断后续进展需结合其他记录。待办查询的任一关键词匹配仍须手动开启。

续查时可调整类型顺序、重复同一类型，或在 `kind="pending"` 和 `kinds=["pending"]` 之间切换。若选中的类型集合发生变化或撤销筛选，省略游标从首页重查。

若只有部分类型命中，CLI 和 MCP 会照常展示命中的记录，并提示当前范围内未提取到哪些类型。上面的双类型查询若返回 `page.total_by_kind={"verification":0,"pending":3}`，表示近 90 天的候选会话里提取到了 3 条待核实记录、0 条验证记录。若来源不完整，不能据此断定没有做过验证。

若分页前所选类型均无命中，CLI 和 MCP 只提示同一主题和范围内其他证据的类型与条数，不展示原文或自动改查。用 `--json` 查看 `page.available_by_kind`。例如筛选 `pending` 后得到 `{"verification":2}`，表示当前范围内提取到 2 条验证记录。若有 `page.source_partial=true`，仍需核对来源。

### 逐页查看证据

项目待办清单、[单项历史](#展开单个事项)、决策时间线和事项状态都支持续查。文本输出如有 `--cursor <token>`，将它加到原命令末尾。MCP 调用 `engram_inbox` 或 `engram_decisions` 时把其中的游标字符串传给原工具的 `cursor`。CLI 也可从 JSON 取 `next_cursor`。

```bash
engram decisions "开机启动" --status --max-tokens 1000 --json
# 以下两种读法任选其一。先将返回的相应字段值赋给变量
# 1. 从首页重读，budget 取 page.suggested_max_tokens
engram decisions "开机启动" --status --max-tokens "$budget" --json
# 2. 从下一页续读，cursor 取 next_cursor，rest 取 page.next_page_tokens
engram decisions "开机启动" --status --cursor "$cursor" --max-tokens "$rest" --json
```

- 续查须沿用同一程序版本、索引、查询、项目、筛选条件、候选会话数和视图。待办搜索要保留原 `--query` 和已启用的 `--all-terms` 或 `--any-term`，补查要保留 `--catch-up`，按原因筛选要保留 `--reason`，精简清单要保留 `--compact`，单项历史要保留原 `--item`。无效、过期或条件不符的游标会被拒绝，请从首页重查。要用 `--deep` 扩大候选范围，也从首页开始。
- 单项历史按原文时间从早到晚续查。
- 清单和决策查询优先展示关键更新和未决事项。决策时间线首页在各类代表事件之后，优先补入最早一条带时间的用户更正，便于和最新更正对照。其余证据从新到旧选入各页。每页内按时间排列，跨页核对先后时请看消息时间，不能按页码推断。
- `truncated=true` 表示本页之后仍有证据，或部分证据无法完整处理。有 `next_cursor` 时可继续查。末页的 `truncated=false` 只说明当前请求已到末尾，判断整体情况需结合前面的页。
- 若本页连一条事件或一个完整事项都放不下，JSON 会给出 `min_tokens`。本次请求没有前进。按提示提高 `--max-tokens` 或 `max_tokens`，沿用本页请求的原游标重试。首页重试时仍省略游标。

#### 核对决策分页进度

`engram decisions` 和 MCP 的 `engram_decisions` 在时间线和状态视图中都提供分页提示。若文本预算过小，可用 CLI 加 `--json` 查看 `page`。

| 决策查询的 JSON 字段 | 含义 |
|---|---|
| `page.kind` | 仅输入的类型名去重后只有一种时返回，值为该类型名 |
| `page.kinds` | 仅选中多种不同类型时返回，按上方事件表中七种类型的顺序排列。例如上面的双类型查询返回 `["verification","pending"]`。未筛选时 `page.kind` 和 `page.kinds` 均省略 |
| `page.total_by_kind` | 仅类型去重后至少有两种时返回。逐一列出所选类型在分页前的总条数，包括零条。续页时保持不变，合计等于 `page.total_evidence` |
| `page.available_by_kind` | 仅时间线指定的类型均无命中时返回。只列条数为正的其他类型，`{}` 表示当前范围未提取到相关证据。仅因预算不足而未显示证据时省略 |
| `page.total_evidence` | 当前范围内已提取的证据总条数 |
| `page.shown_evidence` | 本页实际返回的证据条数 |
| `page.remaining_evidence` | 本页之后还有多少条已提取的证据 |
| `page.remaining_by_kind` | 仅决策时间线提供。按 `events[].kind` 统计剩余条数，只列正数，合计等于 `page.remaining_evidence`。末页和空结果均为 `{}` |
| `page.remaining_items` | 仅状态视图提供。本页之后还有多少个完整事项，单个事项可能包含多条证据 |
| `page.source_partial` | 布尔值。为 `true` 表示已选来源未能完整处理，例如消息被截断、格式不受支持、来源缺失或状态证据提取达到上限 |

例如 `page.remaining_by_kind` 为 `{"pending":2,"verification":1}` 时，后面还有 2 条待核实记录和 1 条验证记录。分类反映原消息当时的内容，当前状态仍需核实。若本页一条也放不下，统计从本次请求的起点算起，包含所有尚未显示的证据。

`page.source_partial` 与分页进度相互独立，可同时出现 `next_cursor` 或 `min_tokens`。读到末页只说明已读完本次提取的结果。翻页或增加预算都无法补齐来源缺失的内容。另看 `events[].clipped` 判断单条摘录是否有省略，用 `has_unindexed_changes` 判断是否有待索引的变化。

#### 选择决策查询的文本预算

决策时间线和 `--status` 都可手动调整预算。CLI 用 `--max-tokens N`，MCP 用 `max_tokens=N`。下表给出的都是一次请求的总预算，无需加上原预算。程序不会自动提高预算或扩大候选会话范围。

| JSON 字段 | 读取目标 | 本次传给 `--cursor` 或 `cursor` 的值 |
|---|---|---|
| `page.suggested_max_tokens` | 从本页开始，一次读完当前范围已提取的证据，包含本页内容 | 本页请求的原游标，首页不传 |
| `page.next_page_tokens` | 已读完本页，一次读完本页之后的证据 | 本页返回的 `next_cursor` |
| `min_tokens` | 本页未能放下一条事件或一个完整事项时，至少读出一条或一项 | 本页请求的原游标，首页不传 |

两个 `page` 预算建议独立计算，读完后都省略。任一建议超过 CLI 上限 12,000 时省略相应字段。`page.next_page_tokens` 可能小于本次预算，若原预算已够续读，直接沿用即可。

CLI 和 MCP 的文本优先保留证据、游标和续读预算，有余量时才显示剩余分类。预算紧张时续读提示可能简写或省略。CLI 加 `--json` 可查看所有适用字段。

超过 6,000 的建议仅适用于 CLI。使用 MCP 时，保持查询条件和视图不变，把每页返回的 `next_cursor` 传给 `cursor` 分页续读。如果一个完整事项就超过可用上限，可改查时间线或缩小时间范围，从首页重查。

### 按事项查看历史状态

```bash
engram decisions "开机启动" --status --cwd /work/reader
# 可选用 jq 展开每个事项的证据
engram decisions "开机启动" --status --cwd /work/reader --deep --json |
  jq '. as $r | .items[]? | {status, evidence: [.evidence[] as $i | $r.events[$i] | {text, session_id, reference}]}'
# 从同一条证据复制 session_id 和 reference，分别赋给下面两个变量
engram show "$session_id" --at "$reference"
```

MCP 用 `engram_decisions(cwd="/work/reader", query="开机启动", status=true)`。CLI 和 MCP 默认都按时间线显示。两种视图使用相同的项目筛选、预算和门禁。

`--status --json` 增加 `items[]`。同一事项的证据不会拆到不同页。`evidence` 按先后列出本页 `events` 数组中的序号，每页从 0 重新起算。例如 `[0, 2]` 指向本页第一条和第三条事件。回查时从同一条事件复制 `session_id` 和 `reference`。

| `items[].status` | 历史证据所示的状态 |
|---|---|
| `decided` | 有明确决定 |
| `changed` | 用户已更正要求，旧验证结果不能直接沿用 |
| `reported_done` | 有实施或完成声明，仍需核实验证结果 |
| `verified` | 有相应的验证通过记录 |
| `pending` | 仍待处理、尚未验证或验证失败 |
| `uncertain` | 证据冲突或先后顺序无法确认 |

只在同一有效项目目录内关联能明确对应的事项。模拟器和真机验证分开判断。

状态视图先整理事项，再按预算保留能完整展示的事项。若某条消息的候选证据超过 64 条，报告会标记 `page.source_partial=true` 和 `truncated=true`，本次状态保守标为 `uncertain`。状态仅反映查到的历史记录，仍需核对当前项目。事项为空或 `truncated` 为真时，不能推断所有工作已经完成。

### 手工指定会话所属项目

```bash
engram workspace list --missing --agent codex --json
engram workspace list --json
engram workspace bind 'codex:example' --cwd /work/reader --json
```

将示例 ID 换成列表中的 `session_id` 或检索结果的 `canonical_id`。建议保留客户端前缀。只有完整的原始 ID 在库中唯一时，才可省略前缀。修改绑定时不能缩写 ID。

| 命令 | 作用 |
|---|---|
| `engram workspace list [--missing] [--agent <agent>]` | 默认列出手工绑定和通用对话。加 `--missing` 只列出仍未归属的会话。两种列表都可用 `--agent` 限定客户端 |
| `engram workspace bind <session_id> --cwd <path>` | 指定一个目录。再次绑定可纠正归属，重复绑定到同一目录不会覆盖撤销记录 |
| `engram workspace general <session_id>` | 标为通用对话。即使来源有目录，也不会再归入项目或列入待核对清单。跨项目检索仍可找到该会话 |
| `engram workspace unbind <session_id>` | 清除手工绑定或通用标记，恢复来源记录的目录。若来源没有目录，会话重新列入 `--missing` |
| `engram workspace undo <session_id>` | 撤销这条会话最近一次实际变更。各会话独立保留一步，不能连续撤销 |

建议使用绝对路径。也可传 `.`、`./reader`、`~/work/reader` 或只指向一个目录的别名。多目录别名和未配置的短名称不能用于绑定。绑定时保存解析后的路径，之后改动别名不会移动已有绑定。

上表的命令都支持 `--json`。`list` 返回 `total` 和 `sessions[]`，其余命令返回变更后的单条记录。每条记录包含 `session_id`、`title`、来源目录 `original_cwd`、有效目录 `cwd`、手工标记 `bound`、是否通用 `general`、是否可撤销 `can_undo` 和当前索引中是否有该会话 `available`。通用对话的 `bound`、`general` 都为 `true`，有效目录为空字符串。

绑定单独保存在 `<kb_root>/_system/workspaces.json`，不修改来源或数据库中的原始目录，强制重建也会保留。若会话已从索引移除，`list` 仍会显示离线绑定，`available` 为假。此时可用带客户端前缀的完整 ID 解绑或撤销。索引恢复同一会话后，保留的绑定会再次生效。

**与旧版共用知识库时请注意**，只要现有标记或任一撤销记录包含通用对话，`workspaces.json` 就使用格式 2，旧版会拒绝读取。执行 `unbind` 后，通用标记可能仍保留在撤销记录里。所有当前标记与撤销记录都不含通用对话时，保存仍用格式 1。

#### 核对项目目录迁移

```bash
engram workspace related --cwd /work/reader
engram workspace related --cwd /work/reader --agent codex --json
engram workspace related --cwd /work/reader --copies --json
```

`--cwd` 使用明确的项目目录或已配置的别名，可为多目录别名。命令只读，列出直接关联的目录，不根据同名推断，不更改项目范围。确认后可配置 `workspace_aliases` 合并查询范围，或用 `workspace bind` 纠正单条会话。与查询主题和实体的 `engram related` 分开使用。

`--json` 返回 `total` 和 `candidates[]`。每条包括目录 `cwd`、连接这些目录的别名 `aliases`、来源目录与当前手工绑定分别位于两地的会话数 `rebindings`、有异目录副本的会话数 `source_copies`，以及该目录及子目录下当前有效会话数 `sessions`。`--agent` 只限定会话证据及计数，配置中的别名仍会显示。

`--copies` 另查不同客户端、不同原始目录间的副本线索，不能与 `--agent` 同用。要求正文至少 128 个字符，同时有用户和助手消息，归档文本、角色及顺序完全相同。跳过手工归属、通用对话、已截断、存在未支持消息或缺失可靠时序的记录。命中时 `candidates[].cross_client_copies` 按目录统计线索，相同对话在每个候选目录只计一次。命令不修改绑定或合并会话。

### 批量核对

```bash
engram workspace review --agent codex --json
engram workspace review --cwd /work/reader --export reader-review.json
engram workspace review --export review.json
engram workspace apply review.json --json
engram workspace apply review.json --confirm
```

1. `review` 列出未归属会话的 ID、标题、结束时间、首条请求摘要和目录依据。可按客户端过滤。`--export` 新建可编辑的 JSON 文件，已有文件不会被覆盖。清单含本地项目路径和已脱敏的历史片段，不宜提交到代码库。
2. 目录证据来自 Codex 命令记录或 JSONL 轮次元数据、Gemini 项目标记、Antigravity 会话声明及已完成的工具调用参数。详见[目录核对依据](./clients.md#目录核对依据)。不根据标题、对话或命令文本猜测。工具工作目录只供核对。
3. 核对 `sessions` 中每条记录。归入项目时填写绝对路径 `cwd`，保持 `general=false`。标为通用对话时将 `cwd` 设为 JSON 的 `null`，同时将 `general` 设为 `true`。仅将同意的记录改为 `"approved": true`，其余字段保留。旧清单省略 `general` 时按 `false` 处理。
4. `apply` 默认只预览勾选的变更。加上 `--confirm` 后再次校验，一次写入本地绑定文件。遇到重复 ID，或勾选的会话已改动、已归属、已离线、目录无效时整批不写入。请重新核对。可用 `workspace undo <session_id>` 逐条撤销。

`observations` 是有效目录记录次数，`distinct` 是归一化后的不同目录数。唯一且具体的目录标为 `candidate`，多个目录为 `conflict`，通用目录或临时目录为 `generic`，无证据为 `none`，来源不可用或字段异常为 `unavailable`。只有候选项会预填目录。`generic` 不会自动将会话标为通用。

`review --cwd` 可按项目根目录、名称片段或别名显示候选和冲突，能与 `--agent`、`--export` 一起使用。每条的 `directories` 列出筛选范围内的具体目录和次数，隐藏通用目录、临时目录及不可靠证据。顶层的 `observations` 和 `distinct` 仍统计该条会话的全部有效目录记录。跨目录冲突不会因筛选消失。导入旧清单仍有效，目录明细不参与写入决定。

### 跨客户端检索与展开

```bash
engram search "登录态" --since 90d --limit 5 --offset 0 --json
engram search "登录态" --since 90d --limit 5 --offset 5 --json
engram search "WAL" --agent codex --cwd /work/reader --tag rust
engram search "升级后保留原有文件" --cwd /work/reader --role prompt
engram search "升级后保留原有文件" --cwd /work/reader --role assistant --json
engram search "SQLite" --agent dsh --json
engram show 'codex:example' --mode conclusions
engram show 'codex:example' --mode timeline --query "登录态" --max-tokens 1200
engram show 'codex:example' --mode full --query "登录态" --max-tokens 1200
engram topics --archives --json
engram read-topic rust --filter "WAL SQLite"
engram related sqlite --limit 10 --json
```

- `search` 默认跨项目和客户端检索。有关键词时，文本输出先预览 1 条，保留日期、会话 ID、可用的引用和原文片段。有其他候选时会提示下一页。显式传 `--limit` 可看详细列表，最多 100 条。`search --json` 和省略关键词时的最近会话列表仍默认返回 6 条。
- `--offset` 从 0 开始计数。翻页时保持查询条件、过滤项和知识库版本一致。从 `engram recall` 的普通首条预览续查时，改用 `engram search`，保留原项目 `--cwd`、关键词和已指定的 `--role`，加 `--offset 1 --limit 4` 查看后四条。[补查](#补查与任务回顾)结果不沿用此偏移量。检索为空时不自动跨项目或改用任一词匹配。
- `--role prompt` 和 `--role assistant` 要求非空关键词。只返回能在所选角色的消息中定位到匹配的会话，不用另一方的消息补足条数。省略 `--role` 时，部分中文问法会影响排序。例如“我之前说过……”优先查用户原话及修正，“你上次怎么解决……”优先查助手答复，仍可能出现另一方的相关消息。
- 询问具体对象的用途、能力、处理结果或版本状态时，尽量写清对象名和版本号。例如 `engram recall "Maple 4.12.3 最后发布了吗？"`。对能识别的中文问法，搜索会在前 8 个全文索引候选中核对同一条消息里的对象和答复，按证据时间优先展示较新的明确结论，包括撤回和失败。找不到直接证据时仍可能返回相关片段，请核对版本、发言人和引用。要看变更过程可显式指定 `--intent decisions`。
- 搜索连续原话时，程序会从全文索引中选取有限的候选，利用长回复的分块位置回到单条消息核对原文。中英文相连的查询片段即使截断标识符，也会尝试补查提问采样。过短、过于常见的片段仍可能遗漏。
- 若同一会话双方都提到匹配的原文，检索结果可提示这一点，`search --json` 对应 `hits[].also_in_other_role=true`。该提示不判断谁先提出，需结合 `reference` 和时间线核对。
- 首页未命中时，`empty_hint` 可提示该项目没有已归属会话、筛选范围内没有会话或指定角色未匹配。若提示有未归属会话，可用 `workspace review` 查看。提示只说明归属情况，不会到其他项目查正文。用 `has_unindexed_changes` 核对索引是否有待更新的来源。翻到空页时先核对偏移量。
- `search` 和 `context` 按有效目录过滤。`search --json` 的 `hits[].cwd` 是有效目录，手工绑定后还会返回 `original_cwd` 供核对。
- 多个概念同时命中会提高排序。例如搜索“登录态 崩溃”可找到同时提到 `auth` 和 `crash` 的英文记录。`--no-synonyms` 可关闭同义词扩展。
- 将示例 ID 换为 `search --json` 返回的 `hits[].canonical_id`。若结果有 `match_location`，如 `assistant #0 @ char 1780`，编号按角色从 0 开始，偏移按该消息的字符数计算。
- 检索摘要 `snippet` 优先显示同一条回复中与问题相关的结论或验证信息。省略号可能连接同一条消息内的不同片段，核对连续原文时可用 `show --at`。
- FTS5 结果不足一页时，补查标题、提问、结论、产物和回复尾部。全文索引完全未命中时，才同时检查选中来源的完整归档正文。一次检查最多六个词，仍遵循项目、客户端、时间和标签筛选。可用 `engram bench --sessions 10000` 测量合成数据的常规检索和无命中检索。
- 未传 `--at` 时，`show` 默认使用 `summary`。用 `conclusions` 看结论与产物，用 `timeline` 按来源顺序核对相邻消息及可用的回复阶段。顺序未知时无法据此判断先后。`full` 仍按角色分组展示已归档的脱敏正文。`timeline` 和 `full` 都支持 `--query`，可在较短预算内优先查看命中处。
- 三个及以上查询概念会额外考虑标题和单条结论的覆盖程度，标识符精确匹配优先。长问题中的“哪些”“那个”等词通常不会单独带来命中。打包、安装包和 installer 可相互扩展，`search --no-synonyms` 可关闭同义词。
- 检索 `NightlyBundle8080` 时，标识符中的数字片段不会单独召回只写了端口号的会话。需要查端口时，可直接输入 `8080`。
- `timeline --query` 在至少 400 Token 的预算下补充同轮答复和相关摘录。按来源顺序标注角色、消息编号和可用时间，省略号表示中间有跳过的内容。带问题的 `context` 在同一范围内从最多 8 条候选中优先选择相关用户修正，再按 `--limit` 截取。修正是待核实的历史线索。
- 询问具体产物时，把主题和目标写在一起，例如 `engram search "登录态修复的提交哈希" --cwd .` 或 `engram context "登录态改了哪个文件" --cwd .`。检索会在候选会话的脱敏正文中查找提交号、文件路径或版本。有 `reference` 时可直接回查原消息。工具不会读取历史路径或执行历史命令。
- `read-topic` 按 `read_hint` 控制展开。对 `either` 或 `grep` 页，`--filter` 接受空格分隔的词，先找同时包含全部词的行，无匹配时再找包含任一词的行。

### 精确回查

用 `engram show "$session_id" --at "$reference"` 回到指定位置。两个变量必须取自同一条记录。文本输出中可直接复制带校验码的完整位置。

| 来源 | 会话 ID | 传给 `--at` 的值 |
|---|---|---|
| `search --json` | `hits[].canonical_id` | `hits[].reference`，仅在能定位到正文时提供 |
| `memory suggest` 的每条证据 | `[].evidence[].session_id` | `[].evidence[].reference` |
| `inbox --json`、`decisions --json` | `events[].session_id` | `events[].reference` |
| `inbox --query "开机启动" --json` 的命中处 | `events[].session_id` | `events[].query_match.reference` |

- MCP 等价调用为 `engram_show(session_id=hit.canonical_id, at=hit.reference)`。传入 `at` 时默认使用 `timeline`，显式指定模式也只能选 `timeline`。`at` 与 `query` 互斥，CLI 同样适用。
- 检索、接续和决策摘录中的会话 ID 需要脱敏时，会显示 `@engram-` 开头的稳定代号。用完整代号调用 `show` 或 `engram_show`，与同一条摘录的引用配对。代号不支持前缀匹配。旧结果若只显示星号掩码，请重新检索。普通 ID 的用法不变。
- `reference` 在原位置后附加 `~` 和 16 位小写十六进制摘要。校验会话 ID、位置和该条完整的已归档脱敏消息。任一项变化都会拒绝回查，请重新检索获取新引用。只在末尾追加消息不影响原引用。
- `match_location` 和 `location` 保留旧格式，例如 `prompt #0 @ char 2` 或 `assistant #1 @ char 5`。同角色内的消息编号和消息内的 Unicode 字符偏移均从 0 开始。用旧位置回查会提示未校验。
- 只能回查已归档的用户或助手消息。来源未保留可靠顺序时，按角色定位该条消息，不推断相邻对话。

### 手动记录使用效果

没有自动采集。只在你确认一次查询结果后运行 `engram feedback --outcome useful --calls 1`。可选结果有 `useful`（有效）、`miss`（未找到）、`irrelevant`（无关）、`stale`（过期）。`--calls` 是本次查找实际用了几次查询，默认 1。若用户需要重新交代背景，加 `--repeated`。

`engram feedback` 只读本库汇总。一次命中数为 `first_try`，记录总数为 `total`，总查询次数为 `calls`，重复解释次数为 `repeated`。只保存计数，不记录问题、答案、路径、时间或会话 ID。整库备份会包含这些计数。用 `engram feedback --clear` 清空本库计数。

### 回放个人检索题库

`engram eval` 仅在门禁为 `active` 时读取当前索引。有待索引变化时会提示，不自动刷新。做版本对比时，两个版本应使用同一份索引和题库。

先按自己的回忆写出问题，再核对已归档的原文，独立确定目标会话和证据。避免用被测搜索的排名反推答案。题库含个人路径和历史片段，请保存在本机代码仓库之外。可将下列合成示例保存为 `~/engram-eval.json`，再替换为自己的样本。

```json
{
  "version": 1,
  "cases": [
    {
      "id": "p1",
      "query": "离线队列多久重试一次",
      "cwd": "/work/reader",
      "agent": "codex",
      "expected": ["codex:retry-policy"],
      "evidence": "每 30 秒重试一次"
    },
    {
      "id": "n1",
      "query": "FictionalOrchardQueue",
      "no_answer": true
    }
  ]
}
```

```bash
engram eval ~/engram-eval.json
engram eval ~/engram-eval.json --rounds 3 --json --strict
```

- 每题用唯一的非敏感 `id`，限 1–64 个 ASCII 字母、数字、下划线或连字符。`query` 为检索问题，可用 `cwd` 和 `agent` 限定项目和客户端。
- 有答案的题用 `expected` 列出一个或多个带客户端前缀的完整会话 ID。前五条中出现任一目标即计命中，取最靠前的名次。
- 可用 `evidence` 指定一段连续的脱敏原文，匹配时区分大小写。要通过这道题，前五条中的目标会话还须在命中片段或按问题展开的时间线（1,200 token）里给出这段原文。同时指定 `cwd` 时另查项目接续证据，结果不影响是否通过。
- 无答案的题用 `"no_answer": true` 代替 `expected`，不填 `evidence`，仅在检索结果为空时通过。
- 评测完成默认返回 0。加 `--strict` 后，若有题未通过，则输出报告后返回 1。

`--json` 返回 `version`、`rounds`、`summary` 和 `cases`。报告保留题号，不输出问题正文、目标会话 ID、目录或原文。

| 报告字段 | 读法 |
|---|---|
| `summary` | `positives`、`negatives` 分别为有答案和无答案的题数。`hit_at_1`、`hit_at_5` 为首位和前五命中题数，`mrr_at_5` 为有答案题的平均倒数排名，未进前五按 0 计。`false_positives` 为无答案却返回结果的题数，`passed` 为通过的总题数 |
| `summary.mcp_search_ms` | `samples` 为计时样本数，`p50`、`p95` 为进程内调用 MCP 工具 `engram_search` 的耗时分位数，单位为毫秒，不含预热、网络和标准输入输出。`--rounds` 只控制计时轮数，默认 1，范围 1–20 |
| `cases[]` | `id` 为题号，`rank` 为排名 1–5 或 `null`。`snippet`、`timeline`、`context` 分别表示片段、时间线和项目接续是否找到证据，未检查时为 `null` |
| `cases[].outcome` | `ok` 通过，`missing_target` 目标未收录，`out_of_scope` 目标不在筛选范围内，`not_top5` 未进前五，`evidence_miss` 缺少指定证据，`false_positive` 无答案却返回结果 |

### 回放决策追溯题库

`engram eval <file> --decisions` 评测指定项目中的事件和引用。请在仓库外单独保存决策题库。以下合成示例演示如何核对用户修正，并防止把待验证事项归为验证结果。实际使用时换成已核实的项目、会话和脱敏原文。

```json
{
  "version": 1,
  "cases": [
    {
      "id": "p1",
      "query": "CedarLaunch",
      "cwd": "/work/cedar",
      "agent": "codex",
      "since": "2026-01-01",
      "limit": 3,
      "max_tokens": 1200,
      "ordered": true,
      "required": [
        {"session_id": "codex:plan", "kind": "decision", "text": "默认开启"},
        {"session_id": "codex:plan", "kind": "user_update", "text": "默认关闭", "role": "prompt", "index": 1},
        {"session_id": "codex:plan", "kind": "pending", "text": "真机重启尚未验证"}
      ],
      "forbidden": [
        {"session_id": "codex:outside"},
        {"kind": "verification", "text": "真机重启"}
      ]
    },
    {
      "id": "p2",
      "query": "CedarLaunch",
      "cwd": "/work/cedar",
      "expected_status": "pending",
      "required": [
        {"session_id": "codex:plan", "kind": "pending", "text": "真机重启尚未验证"}
      ]
    },
    {"id": "n1", "query": "SableFence", "cwd": "/work/cedar", "no_answer": true}
  ]
}
```

```bash
engram eval ~/engram-decisions.json --decisions
engram eval ~/engram-decisions.json --decisions --strict --rounds 3 --json
engram eval ~/engram-decisions.json --decisions --all-pages --strict --json
```

默认只评每题首页。加 `--all-pages` 可在同一索引快照内核对所有结果页，候选会话范围不变。JSON 顶层的 `all_pages` 标明是否启用此模式，`cases[].pages` 记录每题核对的页数。

- 每题必填唯一的非敏感题号 `id`、主题 `query` 和项目 `cwd`。可选 `agent`、`since`、`deep`、`limit`（候选会话数 1–12）和 `max_tokens`（1–6,000），范围与 MCP 一致。
- 在单道题中设置 `"deep": true` 时，未指定的 `limit` 和 `max_tokens` 分别取 12 和 6,000。普通题默认取 6 和 2,000。显式设置的参数各自优先。
- `expected_status` 可填六种[历史状态](#按事项查看历史状态)之一，仅限 `required` 非空的题目。设置后自动按事项评测，所有必需证据须同属一个符合预期状态的事项。证据虽已找到，但分属不同事项或状态不符时，结果为 `status_mismatch`。
- `required` 的每一项都要找到对应事件。完整会话 ID `session_id`、[类别](#追溯项目决策) `kind` 和非空的连续原文片段 `text` 须在同一条事件中同时匹配，区分大小写。可再限定 `role`（`prompt` 或 `assistant`）及同角色内从 0 起算的 `index`。
- 设 `"ordered": true` 时，所需事件还须有明确的消息时间，并按 `required` 中的顺序出现。缺少时间时，找到原文也不能通过顺序检查。
- 可选的 `forbidden` 每项可用上述五个字段的任意非空组合。某条事件满足任一项的全部条件，该题即失败。无答案题用 `"no_answer": true` 代替 `required`，仅在没有事件时通过。
- 只评首页时，若结果截断，无法确认无答案或禁止事件缺席，报告会标为 `incomplete`。启用 `--all-pages` 后，任何仍未能完整核对的题目均不能通过。跨会话时间相同也无法证明顺序。引用检查按原消息位置核对校验码、角色、序号、时间和摘录。
- 评测只读固定的 `active` 索引，不自动唤醒或刷新。`--rounds` 控制计时轮数，默认 1，范围 1–20。评测完成默认返回 0，使用 `--strict` 且有题未通过时，输出报告后返回 1。

`--json` 的 `cases[]` 仅列题号、诊断结果和计数。报告不含问题、路径、会话 ID 或原文。

| `summary` 字段 | 含义 |
|---|---|
| `passed`、`required`、`matched` | 通过的题数、要求的证据条数、匹配的证据条数 |
| `not_selected`、`wrong_kind`、`not_shown` | 未找到的证据按原因分组。目标会话未入选、原文位置符合但类别不符、会话已入选但没有显示指定原文。最后一项也可能受筛选、摘录长度或预算影响 |
| `forbidden_hits`、`by_kind` | 禁止出现的事件命中数、按事件类别汇总的证据统计 |
| `references`、`verified` | 检查的引用数、校验通过的引用数 |
| `pages` | 所有题目核对的总页数 |
| `mcp_decisions_ms`、`mcp_decisions_scope` | 进程内调用 `engram_decisions` 的耗时统计，单位为毫秒。计时范围固定为 `first_page`，仅覆盖首页 |

## MCP 工具（`engram mcp`）

`engram_recall`、`engram_context`（含 `brief=false`）、`engram_decisions` 和 `engram_inbox` 必须用项目根目录绝对路径或已配置的别名作为 `cwd`。传 `.`、相对目录或未配置的短名称会在自动刷新前返回 `-32602`。`engram_search` 仍允许路径片段，省略 `cwd` 时跨项目检索。

这五个工具都支持可选布尔参数 `worktree_only`。例如 `engram_search(query="SQLite", cwd="/work/reader", worktree_only=true)` 只查指定工作树。详见 [Git 工作树范围](#git-工作树范围)。

| 工具名 | 参数与返回内容 |
|---|---|
| `engram_status` | 无参数。返回 `server_version`、`skill_bundle`、`gate`、`has_unindexed_changes`、`health`、统计与客户端来源 |
| `engram_refresh` | 默认增量刷新，`force=true` 强制重建。每批 JSON-RPC 请求最多刷新一次，含休眠时的自动刷新 |
| `engram_recall` | 必填 `cwd`，可选 `query`、`intent`、`role`、`rewrites`、`max_tokens`、`force_gate`、`measure`、`if_known`。省略问题时接续项目。带 `role` 时须提供 `query`，意图限 `auto` 或 `search`。仅检索接受 `rewrites` 数组。`intent="reflect"` 要求具体主题，不接受 `role` 或 `rewrites`。详见[补查与任务回顾](#补查与任务回顾) |
| `engram_context` | 必填 `cwd`。可选 `brief`、`query`、`limit`（默认 3，1–8）、`since`、`agent`、`max_tokens`、`force_gate`、`measure`、`if_known` |
| `engram_inbox` | 必填 `cwd`。可选 [`query`](#按关键词查找待办)、`all_terms`、`any_term`、`summary`、`compact`、`show_ids`、`item`、`view`（含 [`changes`](#查看待办变化)）、`catch_up`、`reason`、`state`、`deep`、`cursor`、`limit`（近期会话数，1–64，补查时也控制每批读取的会话数）、`since`、`agent`、`max_tokens`、`force_gate`。返回[项目待办](#盘点项目待办)文本。用 `compact=true` [逐页浏览精简清单](#逐页浏览精简清单)，用 `item` [展开单个事项](#展开单个事项)，用 `summary=true` 查看[摘要](#查看项目待办摘要)。三种模式互斥，摘要不传 `cursor` |
| `engram_decisions` | 必填 `cwd` 和 `query`。可选 `overview`、`by_day`、`kind`、`kinds`、`status`、`deep`、`cursor`、`limit`（候选会话数，1–12）、`since`、`before`、`agent`、`max_tokens`、`force_gate`。传 `overview=true` [查看分类概览](#查看决策证据分类概览)，再加 `by_day=true` 可[按日统计](#按日查看决策证据)。传 `kind` 或 `kinds` [按类型回查](#按类型回查决策证据)，或传 `status=true` [按事项查看历史状态](#按事项查看历史状态)。均可配合 `deep=true` [深度追溯](#追溯项目决策)。仅时间线和概览接受 [截止日期](#限定决策证据的日期范围) `before`。仅时间线和状态视图用 `cursor` [续查](#逐页查看证据)。返回文本 |
| `engram_search` | 必填 `query`。支持 `role`（`prompt` 或 `assistant`）、`since`、`agent`、`cwd`、`tag`、`limit`（1–20，默认 1 条预览，多条用详细列表）、`offset`（0–500，超出范围返回参数错误）、`use_synonyms` 和 `force_gate` |
| `engram_show` | 必填 `session_id`。支持 `mode`、`max_tokens`、`force_gate`。用 `at` 精确回查，或在 `timeline` 和 `full` 模式下用 `query` 查找关键词 |
| `engram_read_topic` | 必填 `topic`。支持 `filter_query`、`max_tokens`、`force_full` 和 `force_gate` |
| `engram_related` | 必填 `entity`。可传 `limit`（1–50，默认 10）控制关联数，也支持 `force_gate` |

接续项目时用 `engram_context(cwd="/work/reader", query="登录态 崩溃")`。若只知道来源客户端，可用 `engram_search(query="SQLite", agent="dsh")` 检索 DeepSeek Harness 会话。需要更多结果且有下一页提示时，用 `engram_search(query="SQLite", agent="dsh", offset=1, limit=4)` 续查。需要上下文时，把命中的会话 ID 传给 `engram_show(session_id="dsh:example", mode="timeline", query="SQLite", max_tokens=1200)`。

同一知识库中，`engram_search`、`engram_context`、`engram_inbox` 和 `engram_decisions` 按有效目录检索，`engram_show` 的摘要显示有效目录，`engram_status` 返回归属统计。CLI 变更绑定后，下次调用即可读取，无需刷新索引或重启服务。MCP 不提供修改绑定的工具。

### 归档质量

`engram report --json` 和 `engram_status` 的 `health` 按客户端统计以下字段。若 MCP 状态因预算省略统计（`health_omitted`），用 CLI 查看完整报告。

| 字段 | 统计口径 |
|---|---|
| `sessions`、`prompt_only`、`timeline_unknown` | 可检索会话数，以及其中只有用户提问、顺序未知的会话数 |
| `missing_cwd`、`unassigned` | 原始目录缺失数、仍未归属的会话数。手工指定目录或标为通用后，`missing_cwd` 不变，该会话不再计入 `unassigned` |
| `workspace_overrides`、`general` | 当前索引中手工指定归属的会话总数，以及其中标为通用的会话数 |
| `truncated_messages`、`unsupported_messages` | 截断和未支持的消息数 |
| `excluded_sessions`、`empty_files`、`oversized_files` | 排除的会话数、没有会话记录的文件数、探测时超限的文件数 |

### 预算与门禁

预算按字符估算。CLI 使用 `--max-tokens`，MCP 使用 `max_tokens`，最小值为 1。预算过小时可能只返回部分文字。CLI 的 `search --json` 按结果条数返回结构化数据，文本预算不裁剪 JSON。

| 文本输出 | 默认估算 Token | CLI 上限 | MCP 上限 |
|---|---:|---:|---:|
| 统一查询 | 决策 2,000，其他 1,200 | 12,000 | 6,000 |
| 项目接续 | 1,200 | 12,000 | 6,000 |
| 项目待办、决策追溯 | 普通 2,000，深度 6,000 | 12,000 | 6,000 |
| 检索报告 | 4,000 | 16,000 | 固定 4,000 |
| 会话展开 | 1,500 | 12,000 | 6,000 |
| 主题阅读 | 3,000 | 12,000 | 5,000 |

CLI 的 `show` 和 `read-topic` 支持人工检查时用 `--unlimited` 解除输出预算。该参数无法恢复归档时裁掉的内容。

成功刷新或查到关联时，MCP 返回的 `content[0].text` 保持完整 JSON。超预算时按以下规则省略内容。

- `engram_refresh` 返回对象，预算 2,000 Token，最多保留前 10 条完整警告。省略时 `warnings_omitted` 表示未显示的警告条数。若去掉所有警告仍超预算，`gate` 只保留 `status`，并设置 `gate_details_omitted=true`。
- `engram_related` 按排名返回数组，预算 2,500 Token，每条关联最多显示 8 个会话 ID。发生省略时，工具结果的 `_meta.engram.edges_omitted` 统计本次 `limit` 范围内未显示的关联条数，`_meta.engram.sessions_omitted` 统计未显示的会话引用次数，含整条关联被省略的情况。不同关联中重复的 ID 分别计数。

`engram_status` 不刷新索引。`has_unindexed_changes` 为真时，已启用的库可用 `engram_refresh` 更新。休眠中的库若出现 `wake_hint`，下一次项目接续、待办盘点、决策追溯、检索、展开会话、读取主题或查询关联会尝试刷新并重算门禁。仍休眠时停止读取。

自动刷新会写入本地知识库。`engram_recall`、`engram_decisions` 和 `engram_inbox` 的 `annotations.readOnlyHint` 均为 `false`。服务端每批 JSON-RPC 请求最多刷新一次。按 Skill 使用时，助手每次会话最多刷新一次。两项限制均计入自动刷新。

仅在用户明确要求时用 `--force-gate` 或 `force_gate=true` 跳过本次休眠判断。调用 MCP 时建议省略未使用的可选参数。`force_gate` 传 `null` 时按 `false` 处理。门禁缺失或损坏时，先执行 `engram build` 或 `engram_refresh`。

### CLI 常见退出码

| 退出码 | 含义 |
|---|---|
| 0 | 命令完成。检索成功但没有命中时，`hits` 为空 |
| 1 | 执行失败，例如 `upgrade-check` 的 `ready` 为假，`probe` 或 `build` 中有显式来源因超限被全部跳过，显式配置不存在，基准质量检查未通过或 `eval --strict` 有题未通过 |
| 2 | 命令行参数解析错误 |
| 3 | 门禁仍在休眠 |
| 4 | `show` 未找到唯一会话，或 `read-topic` 未找到主题 |
| 5 | `lint` 或 `bench` 检出疑似凭据 |
| 6 | 门禁未初始化或损坏，或 `lint`、`bench` 报告结构或 I/O 错误 |

`probe` 返回 0 时仍可能有解析失败或跳过的文件。检查 `probe --json` 的 `coverage.failed`、`skipped_files` 和 `unsupported_logs`，再判断来源是否完整。

## `config.json` 完整配置项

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

`codex_archived_sessions` 默认关闭，开启后将 `~/.codex/archived_sessions/` 加入默认来源。`sources_only` 为 `true` 时仅使用显式来源。普通会话目录中的压缩日志无需开启此选项，详见 [Codex 来源说明](./clients.md#codex)。

设 `"worktree_only": true` 可关闭[工作树自动合并](#git-工作树范围)。MCP 单次传 `worktree_only=false` 不能解除此限制。无需重建索引，修改后重启常驻 MCP 服务。

CLI 的 `context` 和 `search` 共用 `workspace_aliases`。上例中，`--cwd reader` 只匹配列出的两个目录及其子目录，不自动加入其他工作树。未配置别名的短名称按路径片段匹配，可能包含同名项目。在 MCP 中，只有 `engram_search` 支持这种片段匹配。

别名不能含路径分隔符，英文字母不区分大小写。每个别名至少配置一个绝对路径或 `~/` 开头的路径。上例中的 `reader` 有两个根目录，手工绑定时需选定其中一个具体路径。修改别名无需重建索引，重启常驻 MCP 服务以加载新配置。
