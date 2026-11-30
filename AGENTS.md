# Agent 协作指南

所有 agent 工具（Codex、Claude Code、opencode）共用本文件；`CLAUDE.md` 通过 `@AGENTS.md` 导入。根 `AGENTS.md` 是任务分类、真源顺序和项目硬门禁的唯一入口；这里只放跨任务的硬约束、工作偏好和入口，领域事实放在领域文档，这里只链接。

## 1. 项目

明日方舟基建机制、编制与排班求解器（Rust），也是未来一站式网站的核心引擎。bug、文档、新功能和质量建设会同时推进，不预设任务一定是小改，也不预设项目处于维护期或重构期。

- `infra-core`：机制解释、搜索、编排、排班和导出数据结构。
- `infra-cli`：命令入口、文件加载、输出格式化和回归壳；不写机制，不重新选型。
- `data/`：运行时载体，不裁决业务语义。
- `docs/`：十篇精简核心文档、路由索引与冻结历史归档。

领域语义来自用户裁决、公孙长乐资料和 `Closure-RIIC/RIIC-knowledge` 知识库（固定核验提交 `99048696e8a8abc249c8fc3d858962383ddb5c77`）。

## 2. 协作方式

规则分三层。第一层不自行变通；第二层是用户的习惯，按任务裁剪；第三层先问再做。

### 2.1 硬约束

觉得某条不合理时，提出修改建议，不要自行绕过。

1. 用户和其他 writer 的既有改动不覆盖、不清理、不 stash、不混入本任务提交。开始和结束都看 `git status --short`。
2. 不做 destructive git：`reset --hard`、force push、amend、rebase、丢弃改动的 checkout、`clean`。只 stage 本任务的显式路径，不用 `git add .`。
3. 项目按单人线性方式维护。除非用户在当前指令中明确要求创建或切换分支/worktree，任何 agent 不得使用 `git branch`、`git switch -c`、`git checkout -b`、`git worktree add` 或其他方式新建分支/worktree。所有写入都在用户指定的当前分支和当前工作树串行完成；子代理默认只读，不并行写共享工作区，也不得为了调查、隔离、交接或并行收益自行创建分支/worktree。按用户 2026-11-22 的裁决，在 Windows `D:\Project\ArkInfraCalc` 开发；在 WSL `Ubuntu-24.04` 的 `/mnt/d/Project/ArkInfraCalc` 直接构建、验证同一份源码。不在 Docker 卷或 Ubuntu 的旧 checkout 继续开发。
4. 分层边界：L1 interpreter 只认 `buff_id`，不认干员名；L3 shortcut 只结算实际组合，不负责选型或进编；CLI / export 只编排调用和忠实输出，不写机制、公式，也不重新决策。生产搜索使用各域具名目标，多目标优先显式词典序，中枢或 global heuristic 必须具名。
5. Layout 主路径是 `build_plan -> execute_plan -> fill -> resolve`，排班不绕过 Plan 修 admission。`shift_bind`、tag、priority、shortcut 只消费各自语义，不能代替 required admission。外部排班入口只看轮换方式（时间、几班）与是否用菲亚梅塔；`4gold`（`pozyomka_durin`）不是额外入口。
6. 不为单一 operbox、room id、Shift 下标、fixture 或当前 top hit 写补偿特判。
7. 改候选集合、剪枝、分解、目标、top-K 或 cache 时，声明改动属于 hard constraint、safe reduction、heuristic、policy 还是 approximation；无法证明完整时，不声称全局最优。
8. 真源顺序：用户当前裁决 > 领域 canonical 文档 > 代码和生成 help（证明实现事实）> JSON、CSV、fixture 和旧输出。两份 canonical 冲突时，停止该处语义实现，请用户裁决；不要从代码或 top hit 猜。
9. 改 solver/search、Plan admission、Team/Shift、rotation、MAA/export、跨设施机制或大规模运行时数据时，完成前用 `arknights-invariant-gate` 做整体自检：在 Rust 最终 assignment 上跑 `--assert-invariants`，再用 `data/fixtures/box-bundles/` 里有代表性的集合和 high-owned 集合批量跑。
10. 一切选人以真实效率竞争自然上岗为原则，禁止脱离效率比较强行塞人或用硬编码干员姓名黑名单掩盖选人/结算错误；不支持跨设施协同的模式（如自动轮换）通过在结算侧关闭跨站加成计算让依赖跨站的干员自然落选（2026-11-30 用户裁决，详见 [产品裁决总纲](docs/产品裁决总纲.md)）。

### 2.2 默认工作方式

这些是用户的习惯，按任务规模裁剪。偏离时在报告里写一行“通常 X，这次 Y，因为 Z”，然后继续。明显该变通的，直接做，事后报告。

- **先摸底再派**：派子代理之前，主代理先用几条命令摸清答案在哪、长什么样；计数、取字段、查是否存在这类事，几条命令能做完的，主代理直接用脚本跑，不派。子问题切到每个子代理只回答一个具体事实，交付原始输出或带精确文件行号的事实，不把“想办法查”交出去。
- **调查与核对**：主 agent 不独自长时间调查，对有并行收益的独立问题主动委派（人数按任务与收益自定）。子代理报告只是线索；会改变决定的结论及否定结论一律回原文或原始数据核对；两份报告冲突回原始数据裁决。
- **沟通与问答**：讲行为和逻辑，必要时展开具体例子；需要用户裁决时直接给出 2–3 个选项与推荐。回答机制/结果问题时先分清四层：游戏技能能触发什么、产品决定支持什么、当前求解器如何实现、本次输入实际得到什么。
- **写之前与修在哪**：非平凡改动先明确可观察的完成条件、关键边界例子与责任边界；改最早放行错误状态的那个 owner，不在下游补偿。体系级改写完成时一并删掉旧过渡路径和兼容分支。
- **范围与验证**：一个写入单元只有一个主要意图。项目**不新增、保留或运行源码单元/集成测试**（含 Rust `#[test]`/`tests/` 及 Python `unittest`/`pytest`）。选人、排班、导出类大改动靠终态断言 `--assert-invariants` 加批量 Box；局部修复用最小反例、相邻反例和真实入口检查（如 `infra-cli verify --all`）；执行定时 `plan` 探针必传 `--profile-out /tmp/...`（或 `--output-dir /tmp/...`）防污染仓库 fixture，自动轮换探针（`--rotation auto@H1/H2`）改传 `--rotation-out /tmp/...` 或 `--output-dir /tmp/...`。复现入口见 [质量与验证规范](docs/质量与验证规范.md)。
- **复审与提交**：中高风险的选人、排班、导出或跨模块改动完成后走 `arknights-intent-review`（只查是否照用户想法改、实现是否干净、耦合前提是否成立，以用户原话和改动前裁决为准绳）。验证通过后以简体中文标题做显式路径原子提交。
- **文档与长任务**：改动涉及入口、状态写入、分支、错误、输出、机制映射或保证等级时，同步更新对应核心文档并跑文档检查。长任务严格按既定完成条件推进，阻塞与无人值守规则见 [质量与验证规范](docs/质量与验证规范.md)。

### 2.3 先问再做

- 改变产品或机制语义，或改变用户可见的输出口径。
- 降低保证等级，或把 heuristic 当成完整搜索。
- 外部或不可逆的副作用：push、部署、发布、删数据、动其他 writer 的工作区。
- 两份 canonical 冲突，或证据指向的方案要推翻用户已有的裁决。

## 3. 环境与命令

- 在 WSL 设置 `export CARGO_TARGET_DIR="$HOME/.cache/arkinfra-v2/target"`，编译缓存留在 Linux 文件系统；示例见 [README](README.md#本机开发与验证)。
- 生产构建、批量 Box 求解和 `--assert-invariants` 验收一律用 release 构建：`cargo build --release -p infra-cli`、`$CARGO_TARGET_DIR/release/infra-cli`。修改 Rust 后运行 `cargo fmt --all`。
- 文档与索引检查：`python3 scripts/codex/docs_inventory.py --check`、`python3 scripts/codex/generate_agent_index.py --check`、`python3 scripts/codex/check_repository_facts.py`、`python3 scripts/codex/query_project_knowledge.py --check --no-cache`。
- `target/codex-runs/`、兼容日志和 `out/` 里的证据保留到交付，但不提交。

### 定向查询与上下文节省

优先使用下列定向入口（默认上限 6000 字符，完整回取加 `--full` 或 `--output`，详细说明见 [工具说明](scripts/codex/README.md#定向查询与上下文预算)）：

| 需要查什么 | 入口 |
|---|---|
| 排班人员、班次、房间、产出及变更对比 | `python3 scripts/codex/query_rotation_report.py --report <rotation.json>`（`--shift N` / `--room` / `--operator` / `--compare`） |
| 干员、buff、Rule、shortcut 原始记录 | `python3 scripts/codex/query_runtime_data.py`（`--operator` / `--buff-id` / `--rule` / `--shortcut`） |
| 模糊关键词查当前文档与代码声明 | `python3 scripts/codex/query_project_knowledge.py --query <问题>` |
| 批量验收进度 | `python3 scripts/assert_rotation_invariants.py --status <运行目录>` |

## 4. 从哪里读

- **总入口与目录**：[`docs/INDEX.md`](docs/INDEX.md)、[`docs/生成索引/文档目录.md`](docs/生成索引/文档目录.md)
- **按症状定位**：[`docs/生成索引/Agent路由.md`](docs/生成索引/Agent路由.md)
- **模块、CLI 与 Owner**：[`docs/PROJECT_MAP.md`](docs/PROJECT_MAP.md)、[`docs/生成索引/代码与文档地图.md`](docs/生成索引/代码与文档地图.md)
- **产品裁决与入口边界**：[`docs/产品裁决总纲.md`](docs/产品裁决总纲.md)
- **机制防错与外部知识库**：[`docs/机制防错与知识库引用.md`](docs/机制防错与知识库引用.md)（唯一外部真源：`Closure-RIIC/RIIC-knowledge@99048696e8a8abc249c8fc3d858962383ddb5c77`）
- **架构与调用链**：[`docs/架构与核心调用链.md`](docs/架构与核心调用链.md)
- **排班与轮换实现**：[`docs/排班与轮换实现.md`](docs/排班与轮换实现.md)
- **CLI / Worker / MAA 导出契约**：[`docs/接口与导出契约.md`](docs/接口与导出契约.md)
- **质量门禁与验证规范**：[`docs/质量与验证规范.md`](docs/质量与验证规范.md)
- **练卡建议与体系清单**：[`docs/练卡与体系清单.md`](docs/练卡与体系清单.md)
- **文档治理与生命周期**：[`docs/文档生命周期.md`](docs/文档生命周期.md)

## 5. Skills

| 碰到 | 用 |
|---|---|
| 技能、效率、无人机、电力、心情、订单、单位产出或运行时数据映射 | `arknights-mechanics-contract` |
| 体系、跨设施、required anchor、scope、Team/Shift 绑定、排班或导出 | `arknights-system-audit` |
| 大型 solver/search、Plan、rotation、MAA/export、跨设施或机制变更的整体自检 | `arknights-invariant-gate` |
| 中高风险改动完成后的复审 | `arknights-intent-review` |
| 拉取线上反馈 / 求解失败证据、按 CLI 指纹查失败 | `arknights-feedback-sync` |
| 部署求解器 / 批量质检 API | `arknights-solver-deploy`、`arknights-batch-quality-api` |
| 建筑技能解锁阶段、`operator_instances` 设施绑定审计 | `arknights-building-skill-audit` |

## 6. 这份文件怎么改

- 每条规则须满足“删掉它 agent 会不会犯错”，新增硬约束须附用户裁决或事故提交。
- 验证方式来源：用户 2026-10-31 裁决“本项目不需要添加测试，以前的也要删掉。我们有其他方法去检查他的错误。”
- 线性维护与工作方式来源：用户 2026-10-29、2026-10-30 裁决（禁止擅自新建分支/worktree）；用户 2026-10-31 裁决（固定在 v2 当前目录修改）。
- 效率竞争与禁用跨站加成原则来源：用户 2026-11-30 裁决（“本项目一切都是按效率竞争自然上岗的……只把这种跨站加成的计算在自动轮换里面ban掉”）。
<!-- 线性维护约束来源：用户 2026-10-30 明确纠正，不得为了调查、隔离或并行收益自行创建分支/worktree。 -->
<!-- 固定目录来源：用户2026-10-31要求“以后直接在v2目录里改，不需要隔离worktree”，删除隔离工作树建议。 -->
