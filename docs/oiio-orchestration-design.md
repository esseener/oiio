# oiio 编排与成本分层设计（调研版）

> 目标：借鉴 T3 Code 的委派架构、OMO 的角色分工与权限隔离，以及 Anthropic/Cognition 的上下文工程经验，
> 把 oiio 从“提示词要求主管尽量派活”升级为“可落地、可验证、可控成本的贵/便宜模型混合编排”。
>
> 状态：已完成核心 6 角色开发+运维编排与内核级硬护栏落地；当前架构与已实现能力见第 5.1–5.2 节。

## 1. 一句话结论

**贵模型只做三件事：拆解、难决策、最终验收；读、写、跑、查、初审全部交给便宜模型。**
编排的收益不来自“多开 agent”，而来自：清晰的任务边界 + 独立上下文 + 便宜模型承担大头 token + 自动审计与回收。

## 2. 外部调研摘要

### 2.1 T3 Code Orchestrator V2

来源：`pingdotgg/t3code`（`orchestrationInstructions.ts`、`T3_CODE_ORCHESTRATION_INSTRUCTIONS`、internals/architecture、subagents 文档）

- **编排与执行分离**：Orchestrator 决定状态事件并持久化，EffectWorker 执行外部副作用；命令确认只代表“意图已落盘”，不代表 provider 已完成。
- **两类子代理**：
  1. **Provider-native 子代理**：同 provider、同模型、无需额外设置时，优先用原生前台子代理（Claude 的 `Agent`，Codex 的 `spawn_agent`），保留 provider 会话与 prompt cache。
  2. **T3-delegated 子线程**：`delegate_task` 创建 app-owned 子线程，可指定其他 provider/model、独立 worktree、后台运行；**子线程只收到任务 prompt，不复制父对话历史**，结束后只回传最终结果。
- **生命周期**：子任务异步运行，父线程等待完成通知而不是轮询；`task_cancel` 停止不再需要的子任务；子任务默认“自己完成工作，不再派生子代理”（除非明确要求）。
- **成本控制不是靠低并发，而是靠四个边界**：
  1. 同 provider 优先原生前台子代理，少开一层 host 会话；
  2. 跨 provider 只传 `task`，不复制父线程历史；
  3. 只回传最终 assistant 输出，父线程不拉完整事件流；
  4. 模型目录、工具 schema、prompt cache 按长期会话成本设计。
- **注意**：T3 原生并不要求“主线程不写代码”；普通编码任务不调用 T3 工具，主模型可以直接干，小问题也自己修。

### 2.2 T3 生态中的严格主管模式

- **`t3-orchestrator`**（`vit-cerny/t3-orchestrator`）：三角色——Manager（只规划、切片、派发、集成，不实现）、Owner（拥有互不重叠文件集，最多 2 个 helper）、Helper（只做有界机械任务，不再派生）。线程间用项目文件通信：`AGENTS.md`、`.t3/threads/<id>/BRIEF.md`、`.t3/STATUS.md`、`.t3/MAILBOX.md`；Manager 结束回合后由完成事件唤醒。模型映射也体现分层：Manager 用较便宜的 contributor，线程用 `deepseek-v4.1-flash`。
- **`oh-my-t3`**（`gabimoncha/oh-my-t3`）：给每个角色配置**有序模型链**（主选 + fallback）：`explore / research / plan-review / execute / reprove / review / oracle / qa / judge / writing / design / ui`；`review`、`oracle` 采用**跨模型家族审查**（谁写的就由另一家族审）；QA 只跑检查不改仓库；`maxDepth=1`、`maxReviewRounds=4`（prototype 档为 2）；review/oracle 可修小的局部问题、其余只报告。

### 2.3 OMO（oh-my-openagent）与 OMO-slim

来源：`code-yeongyu/oh-my-openagent`（agents/AGENTS.md）、`alvinunreal/oh-my-opencode-slim`

OMO 的角色分层不是“很多平级助手”，而是**类型 + 权限边界**：

| 层 | 角色 | 默认模型层级 | 权限/职责 |
|---|---|---|---|
| 核心编排 | Sisyphus | 旗舰 max | 主入口，计划+委派+推进；ultrawork |
| 规划 | Prometheus | 旗舰 xhigh | 只访谈和写 `.sisyphus/plans/*.md`，**不能实现**（hook 强制只写 md） |
| 计划执行 | Atlas | 中档（Sonnet 类） | 读批准计划，拆解并行；禁止再嵌套委派 |
| 深度实现 | Hephaestus | GPT/Codex 中高档 | 目标导向端到端实现，不参与编排 |
| 工作单元 | Sisyphus-Junior / Category Worker | 中/低档 | Category 路由的受控执行者 |
| 高难顾问 | Oracle | 旗舰 high/xhigh | 只读架构/调试/评审；**禁用 write/edit/task** |
| 计划前顾问 | Metis | 旗舰 max，temp 0.3 | 找隐含意图、范围膨胀、验收缺口 |
| 计划评审 | Momus | 强模型 high，temp 0.1 | 严格检查计划可行性与可验证性；只读 |
| 快速检索 | Explore / Librarian | 便宜快速 | 本地 grep/外部文档搜索，只读 |
| 视觉 | Multimodal-Looker | 便宜视觉 | 只看图/PDF；仅 read |
| 模型路由 | 每角色默认 + fallback 链 | 复合 | 按成本/能力路由；失败降级 |

**OMO-slim** 更精简，只有：`orchestrator`（主编排，可做小而清晰的任务）、`explorer`（只读搜索/文档）、`oracle`（只读架构与评审）、`designer`（UI 设计+实现）、`fixer`（有界实现，不再委派）、`observer`（可选只读视觉）、`council`（多模型共识，可选）。本机 OMO-slim 配置已经体现分层：`orchestrator/designer` 用 `gemini-4-neon xhigh`，`oracle` 用 `gemini-4-carbon high`，`explorer/observer` 用 `big-pickle`，`fixer` 用 `muse-ember-1.1 high`——但 **designer 也用 Neon xhigh 是主要成本优化点**（UI 方案可用 Neon，具体实现应下沉到便宜模型）。

### 2.4 GitHub/论文级理论

- **Anthropic《How we built our multi-agent research system》**：
  - Orchestrator-worker：主代理拆解并委派，子代理拥有独立上下文窗口，完成后压缩成 1–2k token 摘要返回。
  - Opus 主管 + Sonnet 子代理比单 Opus 在内部研究评测高 90.2%；token 使用解释 80% 性能方差（工具调用数、模型选择是另两项）。
  - 代价：agents 约 4× chat token，multi-agent 约 **15×** chat token；只适合高价值、可并行、上下文超大的任务（研究类强于大多数编码任务）。
  - 提示词要点：子任务必须有目标、输出格式、工具/来源指引、清晰边界；按复杂度缩放 effort（简单 1 agent 3–10 calls；比较 2–4 agents；复杂 >10）；子代理把大结果写文件，只回传轻量引用。
- **Anthropic《Building effective agents》**：先用最简单方案；模式包括 prompt chaining、routing（简单任务路由便宜模型、难任务路由强模型）、parallelization、orchestrator-workers、evaluator-optimizer；只有可测量收益时才加复杂度。
- **Anthropic《Effective context engineering for AI agents》**：上下文是有限注意力预算，会出现 context rot；目标是最小的高信号 token 集合；手段：compaction、结构化笔记/待办文件、JIT 检索、子代理隔离，子代理只返回压缩摘要。
- **Cognition《Don't Build Multi-Agents》**：两条原则——共享上下文/完整轨迹；行动携带隐含决策，冲突决策导致坏结果。默认推荐单线程线性代理；多代理只适合可隔离的读任务或边界极清晰的写任务。后续《Multi-Agents: What's Actually Working》补充：共享来源、同一份计划/待办文件，让并行代理保持同一页。
- **LangChain《How and when to build multi-agent systems》**：多代理的核心是 context engineering；“读型”并行比“写型”并行更容易做对。

## 3. 对 oiio/JCode 的设计原则

1. **交付结果的质量优先于“严格形式”**：主模型不读文件、不改代码、不跑命令；但主管可以读子任务摘要、diff 摘要与验收证据（不拉原文件/完整日志）。
2. **贵模型使用次数封顶**：一次任务中贵模型只用于：初始拆解/计划、难架构仲裁（可选）、最终验收（仅高风险/分歧时）。便宜模型承担 ≥70–80% token。
3. **读多写少可并行；写要分片**：只读侦察/审查最多 2–3 个并行；写任务每个文件只有一个 owner；不允许多个 worker 并发改同一文件。
4. **共享“计划/契约”而不是共享完整上下文**：任务 brief、接口、验收命令写入 `.oiio/`（或 JCode todo lane）；子代理看不到父对话历史，只拿 brief；大输出写文件，只回 ≤1–2k token 的结论。
5. **权限靠工具隔离，不只靠提示词**：主管禁用写文件/shell（除管理与验收工具）；Scout/Inspector 只读；QA 只能跑检查；Fixer 只能改自己 lane 的文件。参考 OMO 的 deny list 与 oh-my-t3 的只读 role。
6. **生命周期显式回收**：父代理验收后立刻 `communicate stop`；流水线状态机在所有 lane 终结或取消后清理；服务端 30 分钟空闲 reaper 只做兜底（可调短）。
7. **复杂度和预算挂钩**：小任务不起了大阵；大任务才开展开计划评审/跨家族审查/多 lane；设最大并发、最大审查轮次、最大子代理数上限。

## 4. 推荐架构：四层 + 可选顾问

```
用户请求
  │
  ▼
[Conductor 主管]  gemini-4-neon (high) —— 只拆解 / 派发 / 验收 / 对用户负责
  │      ├─(只读) Scout/Recon      big-pickle        便宜、快：找文件/调用链/文档/证据
  │      ├─(可选) Oracle/Architect  gemini-4-carbon/neon high  仅难架构、难 bug、2 次失败后升级
  │      ├─(写入) Builder/Fixer     muse-ember-1.1 high  有界实现 + 跑测试
  │      ├─(只读) Inspector/Review  deepseek-v4.1-flash xhigh  审计 diff + 运行验证（跨家族优先）
  │      └─(只读) Observer          big-pickle        截图/PDF/图像证据（UI 任务）
  │
  ▼
[验证与验收]  QA 证据 + Reviewer findings → Conductor 验收（高风险才升级 Judge）
```

### 4.1 角色定义与可选模型路由（模型全部配置化）

> 模型不在代码、提示词或 UI 中写死。角色名、模型、effort、访问权限、描述都来自
> `~/.jcode/config.toml` 的 `[agents.orchestration.roles.<name>]`；下表只是本机示例，可随时替换。

| 角色（配置键，示例名） | 示例模型 / effort | 权限 | 触发条件 | 成本定位 |
|---|---|---|---|---|
| **Conductor 主管** | `agy-cli/gemini-4-neon` high（少用 xhigh；短上下文） | 只读 brief/report；可派发/停止/验收 | 每个编码任务 1 次主管回合 | 贵但 token 少（目标 <20–25% 总 token） |
| **Scout 侦察** | `magpie:opencode-go/big-pickle` | 只读文件/grep/文档 | 中等以上任务先做；小任务可跳过 | 便宜、高频 |
| **Oracle 顾问** | `agy-cli/gemini-4-carbon` high 或 `gemini-4-neon` high | 只读、禁止 write/task | 架构取舍、疑难 bug、两次修复失败、安全/并发高风险 | 很贵、按次触发、必须给明确问题 |
| **Builder 执行** | `magpie:opencode-go/muse-ember-1.1` high | 写自己 lane 文件 + 跑测试，禁止再委派 | 所有实现修改 | 便宜、高 token 承载者 |
| **Inspector/Reviewer** | `magpie:opencode-go/deepseek-v4.1-flash` xhigh | 只读 diff + 跑检查；只报问题或仅修局部小问题 | 每个实现 lane 完成后；中高风险必须跨家族 | 便宜、中高 token |
| **Judge/验收** | 默认 `deepseek-v4.1-flash` xhigh；仅高风险/分歧时升级 `gemini-4-neon` high | 只读评审报告/验收证据 | 单次最终验收；常规不额外烧 Neon | 便宜优先、贵模型例外 |
| **Observer** | `big-pickle`（若视觉能力足够；否则便宜视觉模型） | 只读图像/PDF | UI/截图/图表任务 | 便宜 |
| **Designer** | 方案/评审可用 `gemini-4-neon` high；实现尽量 `muse-ember` | 设计规范/局部 UI 实现 | UI 需求；避免用 Neon xhigh 做长文件编辑 | 方案贵、实现便宜 |
| **Librarian/Research** | `big-pickle` / `deepseek-v4.1-flash` | 只读 web/docs | 查外部 API/文档/版本兼容 | 便宜 |

> 说明：当前 oiio 的 `muse-ember-1.1`、`deepseek-v4.1-flash`、`big-pickle` 来自同一个 subscription 池（便宜/额度大）；
> `agy-cli/gemini-4-neon/carbon` 是稀缺昂贵资源。**昂贵模型只负责思考、仲裁和最终把关，不承担长文件读写与重复工具循环。**

### 4.2 任务分级（Intent/Routing Gate）

在主管开始前，由主管（或更便宜的 `deepseek-v4.1-flash` 路由器）快速判定：

| 级别 | 例子 | 编排 |
|---|---|---|
| L0 问答 | 解释概念、查一个符号 | 主管直接回答，不 spawn |
| L1 小改 | 单文件、明确 bug、改文案/配置 | 1 个 Builder（便宜）→ 主管读摘要验收；Inspector 按需（改动涉及逻辑时跑检查） |
| L2 中等功能 | 多文件功能、模块内重构 | Scout（1–2 只读）→ 2–3 个 Builder 按文件分片 → Inspector/QA → 主管验收 |
| L3 高风险/大改 | 架构迁移、并发/security、跨子系统 | Scout + Oracle 难点评审（可选）→ 计划/brief 写盘 → 并行 Builder（≤3）→ Inspector（跨家族）→ QA → 主管验收；必要时 Judge 升级 Neon |

规则：**不值得并行的任务不要为了“严格编排”硬拆**（Anthropic：multi-agent 约 15× token；Cognition：避免碎片化隐含决策）。主管即使不自己写代码，也完全可以“只派给一个 Builder + 自己验收”，这仍然比主管亲自执行便宜。

### 4.3 标准工作流（状态机）

```
RECEIVED
  → ROUTE (L0..L3)
  → RECON (Scout 只读，可并行 1–2；大任务)
  → PLAN (主管写 brief/接口/文件所有权/验收命令)
  → DISPATCH (Builder 写；互斥文件 lane；max_parallel=3)
  → REVIEW (Inspector 只读；跨家族；结果→文件+摘要)
  → FIX (同一 Builder 或归属 lane 修复；最多 maxReviewRounds=2)
  → ACCEPT (主管核对证据；高风险再升级 Judge)
  → CLEANUP (stop 每个 worker → 确认无残留)
  → FINAL (主管给用户：结果/改动/验证/风险)
```

各阶段 token 责任：

- 主管只产出 brief / 读 ≤1–2k token 报告；**禁止**把文件全文、命令完整输出、原始日志拉回主上下文。
- Builder 可以消耗大量便宜 token（读文件、跑测试）；完整输出写 `.oiio/runs/<id>/...` 或 JCode 工具结果文件。
- Inspector 拿到 `diff --stat / git diff / 验收命令`，输出：findings（严重级别 + 文件 + 证据 + 建议），≤2k token。
- 每一轮 review 完成后 `communicate stop` Inspector/旧 Builder；后续修复复用同一 Builder（保持上下文）或新 Brief（按需）。

### 4.4 Brief 与 Report 模板

**Brief（主管 → worker，必须自包含，不复制父对话历史）**
```
目标: <可验证结果>
角色: builder|scout|reviewer|qa|oracle
上下文/引用: <路径、符号、plan/ledger 文件>
独占文件范围: <仅这些文件可写，其他只读>
接口/约束: <不能破坏的 API、风格、依赖限制>
验收命令: <exact commands + 期望 exit code>
禁止: <不改其他文件；不派生 subagent；不执行危险命令>
返回格式:
  - 改动文件: ...
  - 验证: 命令 + exit code（不贴完整日志）
  - 风险/未解决: ...
```

**Report（worker → 主管，限长）**
```
摘要: 1–5 行
改动文件: ...
验证证据: 命令 + 退出码 + 关键结果
遗留风险 / 需要决策: ...
产物路径: ...
```

## 5. 与当前 oiio/JCode 的差距（重要）

当前 JCode 原生 `swarm` / `communicate` 已具备：spawn worker、todo lane、`await_members`、`stop`、空闲 30 分钟 reaper、worker 模型 pin、并发上限、报告长度上限（`MAX_SWARM_COMPLETION_REPORT_CHARS=4000`）、todo lane 自动派发、worker 自己不可再选 effort。但还存在以下差距：

1. **单 worker 模型**：`agents.swarm_model` 只能设一个模型（现在是 `muse-ember-1.1`），不支持按角色给 Explorer=big-pickle / Reviewer=deepseek / Builder=muse 分别路由。`swarm_model_selection=false` 且 allowlist 为空时，主管也不能在 `spawn` 中指定模型。
2. **`autoreview` / `autojudge` 桌面端未接自动触发器**：截图中“审查模型/验收模型”写入 `[autoreview]` / `[autojudge]`，但只有 TUI 有回合结束自动启动逻辑；oiio 桌面端目前只能手动 `/review` `/judge`；且两项 `enabled=false`。
3. **严格主管是软约束**：`~/.jcode/swarm-prompt.md` 只是 `swarm` 工具描述的一部分；内核未禁止主管直接调用 write/bash。需要工具权限层才能真正做到“只拆解/派发/验收”。
4. **会话级模式**：`swarm` 是会话 effort 哨兵；新建会话默认可能是 `high` 而非 `swarm`，需要用户点击“开启集群编排”或修改默认值/自动开启策略。
5. **没有显式成本账本**：目前看不到每个角色的 token/cost 占比；无法验证“贵模型 <25% token”的目标，需要记录 role/usage。

## 5.1 已落地的配置化 6 角色开发+运维体系

- 配置新增 `[agents.orchestration]` 治理块，默认键名与内核契约严格对齐：
  ```toml
  [agents.orchestration]
  strict_coordinator = true
  auto_review = true
  auto_judge = false
  isolate_parallel_worktrees = true
  audit_ops_commands = true
  max_worker_budget_tokens = 2000000
  ```
- 配置新增 `[agents.orchestration.roles.<name>]`（`model`、`effort`、`access`、`description` 均可配置），内置 6 角色双闭环分工：
  1. `builder`（`access = "edit"`）：唯一开发实现角色，按互斥文件范围（`allowed_paths`）与并行 `worktree` 物理隔离修改代码并运行最小相关测试。
  2. `operator`（`access = "ops"`）：受控运维与环境执行角色，专职本地服务、容器、数据库、构建发布及 `ssh://` 远端运维；严格执行五步闭环：
     1. 预检与基线快照（Dry-run）
     2. 高危动作触发 `oiio-ask` 审批卡
     3. 受控执行与审计留痕
     4. 健康探针验收（进程 / 端口 / HTTP / 日志）
     5. 异常回滚
     严禁盲目重放非幂等变更，严禁派发其他 worker。
  3. `reviewer`（`access = "verify"`）：覆盖多文件代码 Diff 审查，以及运维变更后的健康探针与回滚预案只读核验（受内核只读 Shell 约束）。
  4. `scout`（`access = "read_only"`）：只读侦察代码区域、文档及运维环境拓扑基线。
  5. `oracle`（`access = "read_only"`）：架构决策、连续 2 次修复失败及生产运维/安全/性能高风险只读仲裁。
  6. `judge`（`access = "read_only"`）：L3 高风险开发、生产运维重大变更及结论冲突时的最终只读验收。
- `swarm` 工具描述与 schema 动态展示当前配置的角色（名称、access、model、effort、description）；默认内置角色块不写死特定模型名，避免破坏不同用户已有的 provider 路由。
- `communicate`/`swarm` 的 `spawn` 支持 `role="<name>"`：服务端按角色解析模型与 effort，并拒绝角色 + 显式 model/effort 混用；角色 worker 强制 inline/headless 以执行权限边界。
- 桌面编排中心动态列出已配置角色，可改模型/effort/access，模型选项来自当前可用路由。
- **老用户无损增量升级**：启动时 `ensure_config_roles` 在保留用户既有 `[agents]`、`[agents.orchestration]` 与自定义角色 `model`/`effort` 的前提下，仅补齐缺失的治理键与 `operator` 角色；`ensure_prompt_overlay` 在检测到未修改的 v1 内置 `prompt-overlay.md` 时自动平滑升级到 v2（含 Vibe Coding 开发与受控运维编排准则及最高优先级简体中文输出要求），若用户有自定义追加内容则完整保留。

## 5.2 已补齐的内核硬护栏与桌面端安全保护

针对上文历史差距，当前已完成以下关键工程护栏：

1. **内核级 `strict_coordinator` 硬禁写**：当 `[agents.orchestration].strict_coordinator = true` 时，主管会话在工具权限层被硬性禁止直接调用写文件与修改型 Shell 工具，从“软提示词约束”升级为内核强隔离。
2. **`verify` 只读 `bash` 拦截**：`reviewer` 等 `access = "verify"` 角色仅允许只读检查、Diff 与验证命令，拦截写入与破坏性 Shell 操作。
3. **`swarm_write_guard` 跨节点文件冲突硬锁 + `allowed_paths` + `isolate_worktree`**：对并行 `builder` 实施跨节点文件写冲突硬锁，限定每个 worker 的 `allowed_paths` 边界；当启用 `isolate_parallel_worktrees = true` 时自动创建独立 Git worktree 实现物理隔离。
4. **`bash_destructive_gate` 高危运维强制弹窗审批与审计留痕**：高危破坏性运维命令与 `ssh://` 远端风险动作强制触发 `oiio-ask` 审批卡片确认；当 `audit_ops_commands = true` 时，运维执行记录统一写入 `ops-audit.jsonl` 审计日志。
5. **桌面端一键急停集群与非幂等恢复保护**：桌面端提供一键急停集群能力，可立即终止所有在跑 worker；恢复流程对非幂等变更实施保护，严禁在未知状态下盲目重放写操作或运维变更。

## 6. 落地路线

### Phase 0（当前，已完成/可立即用）
- 全局 `~/.jcode/swarm-prompt.md` 严格主管提示词（已补：lane `label/tasks`、每次验收后 `communicate stop`、结束前检查无残留 worker）。
- 主模型 `gemini-4-neon` high；执行 `muse-ember-1.1` high；并发 `swarm_max_concurrent_agents=3`；`swarm_effort=high`；`swarm_root_effort=high`；`autoreview.model=deepseek-v4.1-flash`、`autoreview.effort=xhigh`、`autojudge.effort=xhigh`。
- 会话开启“集群编排”后按提示词执行；审计/验收靠主管提示词派 Inspector 或手动 `/review` `/judge`。

### Phase 1（JCode/oiio 内核/桌面改造，建议优先做）
1. **角色化模型路由**：新增 `agents.swarm_roles`（或保持 `swarm_model_selection=true` + 精确 allowlist + `communicate spawn` 增加 `role`），允许主管按角色指定：`scout=big-pickle`、`builder=muse-ember-1.1`、`reviewer/judge=deepseek-v4.1-flash`、`oracle=gemini-4-carbon`（只读）；默认 fallback 为 `swarm_model`。
2. **工具权限隔离**：会话处于 swarm 主管模式时，主管工具集限制为 `swarm/communicate`、todo/plan、只读摘要与 `/review` `/judge` 触发；对 Scout/Inspector/Judge 强制只读；Builder 仅可写所属 lane 文件。
3. **自动审查/验收阶段**：把 `autoreview`/`autojudge` 从 TUI 逻辑搬到 server/desktop 共用流程，或在 JCode 编排状态机里实现：Builder 完成 → 自动 Inspector/QA → 主管理接收报告 → 验收 → 自动 stop/cleanup。
4. **清理策略**：验收/失败/取消都触发 stop；把默认 30 分钟 reaper 作为兜底（可选把 `JCODE_SWARM_IDLE_WORKER_REAP_SECS` 调到 600 秒）。

### Phase 2（成本治理与评估）
- 记录每角色 token/费用（prompt/cache/read/write 分开）；目标贵模型 token 占比 <25%，Inspector/Builder 承担主要 token。
- 建立 20 条真实任务的评测集：比较单模型基线 vs 分层编排的完成率、返工率、总花费、延迟；只在数据证明收益时启用更复杂流程。
- 预算守门：每任务最多 N 次贵模型调用、最多 2 轮 review、最多 3 并发、任务超时/超出即暂停询问用户。

## 7. 反模式（不要做）

- 不要把“严格主管”理解成主管完全不读任何上下文；它应读 brief/报告/证据，但不能读源码全文和日志。
- 不要把所有 worker 都换成贵模型，也不要让主管和 worker 用同一昂贵模型。
- 不要读型/写型都开 10+ 并发；不要多个 worker 同时改同一文件。
- 不要在小任务上强行套 L3 流程（Anthropic：multi-agent 约 15× token）。
- 不要让 worker 拿到父对话完整历史却不给明确边界（Cognition：隐含决策冲突）。
- 不要让主管轮询等待或忘了 stop；不要复用旧 reviewer 的过期上下文做新一轮 review（T3：新一轮用新 task，带原 brief + 旧 findings）。
- 不要在未验证证据前接受“已完成”。

## 8. 参考来源

- T3 Code Orchestrator V2:
  - https://raw.githubusercontent.com/pingdotgg/t3code/main/packages/provider-core/src/server/orchestrationInstructions.ts
  - https://github.com/pingdotgg/t3code/blob/main/docs/internals/01_architecture.md
  - https://t3.codes/docs/subagents
- oh-my-t3（角色链、跨家族 review、profile/limits）:
  - https://github.com/gabimoncha/oh-my-t3
  - https://github.com/gabimoncha/oh-my-t3/blob/main/docs/configuration.md
- t3-orchestrator（Manager/Owner/Helper、共享 ledger）:
  - https://github.com/vit-cerny/t3-orchestrator
- OMO / OMO-slim:
  - https://github.com/code-yeongyu/oh-my-openagent
  - https://github.com/code-yeongyu/oh-my-openagent/blob/dev/packages/omo-opencode/src/agents/AGENTS.md
  - https://github.com/alvinunreal/oh-my-opencode-slim
- Anthropic:
  - https://www.anthropic.com/engineering/multi-agent-research-system
  - https://www.anthropic.com/engineering/building-effective-agents
  - https://www.anthropic.com/engineering/effective-context-engineering-for-ai-agents
- Cognition:
  - https://cognition.ai/blog/dont-build-multi-agents
- LangChain:
  - https://blog.langchain.com/how-and-when-to-build-multi-agent-systems/
