# PROJECT_MAP

> 文档角色：current-reference
> 生命周期状态：current
> 当前真源：docs/架构与核心调用链.md；docs/接口与导出契约.md
> 摘要：Workspace 代码、CLI 命令、运行时数据、脚本与常见症状首个 Owner 的精确索引

## Workspace 概览

| 路径 | 职责 | 说明 |
|---|---|---|
| `crates/infra-core/` | 机制解释、搜索、编排、排班、导出、练卡建议 | 38 个 `pub mod`；M2 已移除 `candidate.rs`、`bake*`、`layout/system.rs`，新增契约（`contracts`）、取消（`cancel`）、运行态（`runtime`）、手排评估（`manual_eval`）、心情模拟（`mood_sim`）模块 |
| `crates/infra-cli/` | CLI 分发、HTTP 服务 `http-serve`、契约导出、格式化输出、验证回归 | 12 个顶层命令，`crates/infra-cli/src/` 下 23 个 `.rs` 源码文件（含 `crates/infra-cli/build.rs` 共 24 个 `.rs`） |
| `data/` | 技能、干员实例、声明式编排规则、shortcut、心情模拟模型、夹具 | 不裁决业务语义；`orchestration_rules.json`（10 条）承载声明式编排规则（`4gold` 局部准入与高感知延迟资格由 Rust 逻辑裁决） |
| `contracts/` | `http-v1` JSON Schema / OpenAPI 3.0.3 / TS 契约（`contract_version = 2`）、`training_advice.narrative` v1 | 协议字段以强类型机器 schema 为准（禁止 `SolverJsonValue` / `Any`）；旧 `plan-compute-v1..v8` 已退役删除 |
| `scripts/` | 批量不变量验证、发布部署、反馈同步、`scripts/codex/` 门禁 | 禁止源码测试文件 |
| `docs/` | 10 篇精简核心文档 + `agent-index/` + `生成索引/` + `ARCHIVE/` | 历史全量快照冻结在 `docs/ARCHIVE/legacy-v2-docs/` |

## `infra-core` 模块索引

以下表格覆盖 `crates/infra-core/src/lib.rs` 全部 38 个 `pub mod`（由 `check_repository_facts.py` 强制核对）：

| 模块 | 源码入口 | 核心职责与 M2 子模块结构 |
|---|---|---|
| `box_profile` | `crates/infra-core/src/box_profile/mod.rs` | 账号练度画像与基准盒对比（`probe.rs` / `build.rs`） |
| `cancel` | `crates/infra-core/src/cancel.rs` | 跨搜索与评估的协作式取消令牌 `CancelToken` |
| `contracts` | `crates/infra-core/src/contracts.rs` | HTTP v1 协议 DTO 单一真源（`Serialize`/`Deserialize`/`JsonSchema`） |
| `control` | `crates/infra-core/src/control/mod.rs` | 控制中枢机制解释与 `ControlEffectLedger` 效果账本 |
| `cross_facility` | `crates/infra-core/src/cross_facility/mod.rs` | 跨设施全局资源汇总、producer/consumer 与条件求值 |
| `eff_ramp` | `crates/infra-core/src/eff_ramp.rs` | 随时间暖机效率曲线积分与均值结算 |
| `efficiency` | `crates/infra-core/src/efficiency.rs` | `Efficiency` 千分整数与时间加权平均 |
| `error` | `crates/infra-core/src/error.rs` | 统一 `Error` / `Result` 定义 |
| `export` | `crates/infra-core/src/export/mod.rs` | MAA（`maa.rs`）与 Mower（`mower.rs`）导入解析、规范化与只读投影导出 |
| `global_resource` | `crates/infra-core/src/global_resource/mod.rs` | 全局资源注册表 `REGISTRY`、转化边与注入族常量 |
| `instances` | `crates/infra-core/src/instances.rs` | `OperatorInstances` 加载、干员技能绑定与回收站真实精英检查 |
| `layout` | `crates/infra-core/src/layout/mod.rs` | 布局上下文、`resolve_layout_snapshot`/`resolve_base`、`orchestrate/`（含 `rules.rs` + 7 子模块）、`assign/pipeline.rs`（+ 6 子模块） |
| `manual_eval` | `crates/infra-core/src/manual_eval/mod.rs` | 手动排班评估器入口（按排班/按效率双模式、宿舍锁多周期展开与 MAA 导出） |
| `manufacture` | `crates/infra-core/src/manufacture/mod.rs` | 制造站 L1/L2 结算、基础仓容/暖机与轻量无分配求解 |
| `meeting` | `crates/infra-core/src/meeting/mod.rs` | 会客室线索速度静态求值与选位 |
| `mood` | `crates/infra-core/src/mood/mod.rs` | 心情模型、宿舍恢复率、ETA 试算与净耗计算 |
| `mood_sim` | `crates/infra-core/src/mood_sim/mod.rs` | 完整心情轨迹模拟器（`catalog` / `engine` / `expansion`）与静态速率快照探针入口 |
| `notes` | `crates/infra-core/src/notes.rs` | 解释说明与提示文本载体 |
| `office` | `crates/infra-core/src/office/mod.rs` | 办公室（人力）静态求值与候选排序 |
| `operbox` | `crates/infra-core/src/operbox/mod.rs` | `OperBox` JSON/CSV/一图流 xlsx 解析与练度合法性校验 |
| `plan_app` | `crates/infra-core/src/plan_app.rs` | `http-serve` 使用的应用层强类型求解入口（输出同构 `shifts[]` 模型） |
| `pool` | `crates/infra-core/src/pool/mod.rs` | 各设施合法候选池构建与过滤（`trade`/`manufacture`/`power`/`control`/`standalone`） |
| `power` | `crates/infra-core/src/power/mod.rs` | 发电站 L1/L2 效率、暖机与无人机充能结算 |
| `profile` | `crates/infra-core/src/profile.rs` | 门面（19 行）+ `profile/` 3 子模块（`counters`, `json`, `trace`）：热点计数器与性能埋点 |
| `recycle` | `crates/infra-core/src/recycle.rs` | 回收站静态技能效率计算与双人选型支持 |
| `resolved_shift` | `crates/infra-core/src/resolved_shift.rs` | 固定槽位物理世界投影与 `dorm_slot_locks` 规范化 |
| `response_dependency` | `crates/infra-core/src/response_dependency.rs` | 门面（13 行）+ `response_dependency/` 2 子模块（`runtime`, `types`）：加载与解析 `producer_rules.json` |
| `roster` | `crates/infra-core/src/roster.rs` | 干员花名册与基础练度结构 |
| `runtime` | `crates/infra-core/src/runtime.rs` | `SolverCoreData` 只读数据集载体与全库 `OnceLock` 启动预热 |
| `schedule` | `crates/infra-core/src/schedule/mod.rs` | `team_rotation.rs`（+ 19 子模块）、`auto_rotation.rs`（+ 1 子模块 `invariants`）、`rotation_types.rs`、`fiammetta_events.rs`、`cycle_mood.rs` |
| `scoring` | `crates/infra-core/src/scoring/mod.rs` | 跨域具名目标策略 `ScoringPolicyId` 与评价指标 |
| `search` | `crates/infra-core/src/search/mod.rs` | 各域组合搜索、`search/control.rs`（+ 3 子模块）、`search/memo.rs` 与 `trade_allocation.rs` |
| `skill_table` | `crates/infra-core/src/skill_table.rs` | `SkillTable` 与 `EffectAtom` 注册表加载及数据路径解析 |
| `support_facility` | `crates/infra-core/src/support_facility.rs` | 辅助设施（办公室/会客室）公共评价接口 |
| `tier` | `crates/infra-core/src/tier.rs` | `PromotionTier`（`tier_0`/`tier_up` 两档模型）与 `OperatorTier` |
| `training_advice` | `crates/infra-core/src/training_advice/mod.rs` | 玩家级练卡建议（`player`/`knowledge`/`rag`）与旧 v2 规则引擎（`rules`/`evaluate`） |
| `trade` | `crates/infra-core/src/trade/mod.rs` | 贸易站 L1/L2 结算、`trade/shortcut.rs`（+ 3 子模块）与单位产出倍率 |
| `types` | `crates/infra-core/src/types.rs` | 设施枚举、配方/订单枚举及核心公共类型 |

### M2 拆分的 10 门面 + 51 子模块分布

- `schedule/team_rotation.rs` + `team_rotation/`（19）：`abc`, `abc_candidates`, `abc_shifts`, `abc_teams`, `abyssal`, `abyssal_profile`, `control_teams`, `fiammetta_24`, `fiammetta_core`, `finalize`, `halves`, `invariants`, `invariants_profile`, `invariants_rules`, `invariants_trade_pair`, `originium_pair`, `profiles`, `support_fill`, `support_mood`
- `layout/assign/pipeline.rs` + `pipeline/`（6）：`cache`, `meeting_fill`, `monster_deferred`, `peak_control`, `peak_prefix`, `shadow_branch`
- `layout/orchestrate/rules.rs` + `rules/`（7）：`catalog`, `compile`, `domain_fill`, `explain`, `gates`, `placement`, `schema`
- `response_dependency.rs` + `response_dependency/`（2）：`runtime`, `types`
- `search/control.rs` + `control/`（3）：`classify`, `policy`, `sequential`
- `profile.rs` + `profile/`（3）：`counters`, `json`, `trace`
- `trade/shortcut.rs` + `shortcut/`（3）：`cache`, `exclusivity`, `matchers`
- `schedule/auto_rotation.rs` + `auto_rotation/`（1）：`invariants`
- `infra-cli/src/output.rs` + `output/`（3）：`bench`, `rotation`, `search`
- `infra-cli/src/commands/debug.rs` + `debug/`（4）：`bundle`, `fingerprint`, `projection`, `types`

## `infra-cli` 命令

以下表格覆盖 `crates/infra-cli/src/main.rs` 全部 12 个顶层命令、`layout.rs` 4 个子命令与 `profile.rs` 2 个子命令（由 `check_cli_help_map` 与 `check_project_map_owner_contract` 强制核对）：

| 命令 | 源码入口 | 职责说明 |
|---|---|---|
| `plan` | `crates/infra-cli/src/commands/plan.rs` | 调度主入口：定时轮换经 `plan_compute.rs` 协同计算账号画像、轮换与 MAA 导出；自动轮换（`auto@H1/H2`）经 `plan.rs::auto_rotation_cmd` 直连 `schedule::auto_rotation` |
| `advice` | `crates/infra-cli/src/commands/advice.rs` | 练卡建议（`--player` 玩家层或 `--rules`/`--answer`/`--explain` v2 规则层） |
| `verify` | `crates/infra-cli/src/commands/verify.rs` | 运行内置 CSV 回归锚点（`--case <id>` / `--all`） |
| `pool` | `crates/infra-cli/src/main.rs` | 导出贸易/制造候选池明细 |
| `search` (`search trade`) | `crates/infra-cli/src/main.rs` | 单站贸易组合 Top-K 枚举与输出 |
| `trade` (`trade yield`) | `crates/infra-cli/src/main.rs` | 贸易站单房组合单位产出与等效效率测算 |
| `bench` | `crates/infra-cli/src/main.rs` | 单站贸易/制造搜索性能基准测试 |
| `debug` (`debug rerun`) | `crates/infra-cli/src/commands/debug.rs` | 安全重放线上/反馈 `debug-bundle.json`（只读 `bundle`/`fingerprint`/`projection`，历史 `plan.compute` 返回退役错误） |
| `http-serve` | `crates/infra-cli/src/main.rs` | Tokio HTTP 常驻服务后端入口（由 `commands/http_serve.rs` 承接，快慢车道隔离、`contract_version=2`、`/v1/solve`、`/v1/jobs`、`/v1/manual/evaluate`、`/v1/mood/simulate`、`/v1/schedule/import` 与 `/v1/schedule/export`） |
| `export-contracts` | `crates/infra-cli/src/main.rs` | 确定性导出 `http-v1.schema.json`、`http-v1.openapi.json` 与 `solver-http.ts`（由 `commands/export_contracts.rs` 实现） |
| `layout test` | `crates/infra-cli/src/commands/layout.rs` | 单班布局分配、候选 Top-K 与 `--explain-systems` |
| `layout analyze` | `crates/infra-cli/src/commands/layout.rs` | 单布局账号画像对比 |
| `layout eval` | `crates/infra-cli/src/commands/layout.rs` | 对给定 `--assignment` 执行 `resolve_base` 并输出文本或 `--explain-json` |
| `layout team-rotation` | `crates/infra-cli/src/commands/layout.rs` | 仅定时轮换与 MAA 导出（不含账号画像） |
| `profile layout-full` | `crates/infra-cli/src/commands/profile.rs` | 243 全程热点阶段耗时与计数器分析 |
| `profile analyze-compare` | `crates/infra-cli/src/commands/profile.rs` | 画像分析与基准对比耗时分析 |

### 关键 `infra-cli` 编排文件

- `crates/infra-cli/src/commands/plan_compute.rs`：`plan` 与 `debug` 共用的单次 `compute_plan` 编排入口。
- `crates/infra-cli/src/commands/prefix_shadow.rs`：prefix shadow 调试与输出。
- `crates/infra-cli/src/output.rs` + `output/{bench,rotation,search}.rs`：统一文本、CSV、JSON 输出格式化。
- `crates/infra-cli/src/verify/{mod,cases,fixtures}.rs`：机制回归夹具与执行。

## 运行时数据与脚本

| 路径 | 职责 |
|---|---|
| `data/skill_table.json` | 声明式 `EffectAtom` 注册表（`id == buff_id`） |
| `data/operator_instances.json` | 逻辑干员与设施 `buff_ids`、两档技能模型载体 |
| `data/orchestration_rules.json` | 10 条声明式跨设施/单站体系编排规则（`4gold` 局部准入与高感知延迟资格由 Rust 逻辑裁决） |
| `data/producer_rules.json` | 5 条动态 producer 依赖规则 |
| `data/trade_shortcuts.json` / `data/trade_segments.json` | L3 贸易 shortcut 与订单分段锚点 |
| `data/mood_model.json` | 心情消耗/回复模型及 `simulation_catalog` 模拟规则库 |
| `data/training_advice_knowledge.json` / `data/training_recommendations.json` | 玩家级练卡知识库与 v2 规则库 |
| `data/REGRESSION_CASES.csv` / `data/UNIT_OUTPUT_ANCHORS.csv` | 机制回归与单位产出锚点 |
| `scripts/assert_rotation_invariants.py` | 批量 Box 终态不变量验证与 `--compare-to` 严格等价差分 |
| `scripts/codex/*.py` | 文档生命周期、索引生成、仓库事实、知识检索与无源码测试门禁 |

## 常见症状首个代码 Owner

| 症状 | 首个检查位置 | 详情文档 |
|---|---|---|
| 外部入口、时长拓扑或 `4gold` 归属误解 | `schedule/rotation_types.rs`、`layout/assign.rs` | [产品裁决总纲](产品裁决总纲.md) |
| 干员未进池、精英档位或技能未触发 | `instances.rs`、`skill_table.rs`、`pool/` | [机制防错与知识库引用](机制防错与知识库引用.md) |
| 体系未激活、中枢冲突或三段编排异常 | `layout/orchestrate/select.rs`、`rules/compile.rs`、`search/control/` | [架构与核心调用链](架构与核心调用链.md) |
| 班次互斥、菲亚动作、泡泡火神或终态不变量报错 | `schedule/team_rotation.rs`、`team_rotation/invariants.rs`、`schedule/auto_rotation.rs` | [排班与轮换实现](排班与轮换实现.md) |
| CLI 参数、HTTP 契约、`http-serve` 报错或导入导出不一致 | `crates/infra-cli/src/commands/http_serve.rs`、`export/maa.rs`、`export/mower.rs` | [接口与导出契约](接口与导出契约.md) |
