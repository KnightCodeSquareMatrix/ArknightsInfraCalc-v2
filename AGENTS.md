# ArkInfraCalc Agent 协作指南

所有 agent 工具共用本文件（`CLAUDE.md` 通过 `@AGENTS.md` 导入）。根 `AGENTS.md` 是任务分类、真源顺序和项目硬门禁的唯一入口。

## 1. 授权、四态与保存

- 默认用简体中文；以当前授权的任务、工作树和写入范围为准，每条产线单一 writer，保留他人改动，禁止未授权 destructive git 或擅自新建分支/worktree。
- 开工前先拆清四态：**用户可见的完成条件、失败时的业务后果、实际运行入口、本轮写入范围**；只暂存本任务显式路径，保持可恢复检查点，验证通过后再合并或发布。
- 产品语义、保证等级或两份核心文档冲突需裁决时，保存进度并暂停依赖部分；已授权的独立工作继续推进。

## 2. 求解器边界与真源

- `infra-core` 独占基建机制、选型、排班、心情模拟与 MAA/Mower 导出语义（L1 仅认 `buff_id`，L3 仅结算实际组合，主路径 `build_plan -> execute_plan -> fill -> resolve`）；`infra-cli` / HTTP 仅做编排与忠实输出；`data/` 仅作数据载体不裁决语义。
- 真源顺序：用户当前裁决 > 领域核心文档 > 源码与生成 help > JSON/fixture/旧输出（外部知识库：`Closure-RIIC/RIIC-knowledge@99048696e8a8abc249c8fc3d858962383ddb5c77`）。[产品裁决总纲](docs/产品裁决总纲.md) · [质量与验证规范](docs/质量与验证规范.md)
- 选人按真实效率竞争自然上岗，禁止按 Box、房间、班次或干员姓名写补偿特判；改候选、剪枝、目标或缓存时须声明保证等级。

## 3. 验收、跨仓与发布

- 本仓 Rust/Python 源码遵循既有无 `#[test]`/`unittest`/`pytest` 政策（选人/排班/导出改动靠 `--assert-invariants` + 批量 Box，局部修复靠 `infra-cli verify --all` 与外部探针脚本），但**严禁将该政策带入下游 Web/Check 仓**；`plan` 探针输出传 `--output-dir /tmp/...`。
- 跨边界改动须用待发布制品经真实 `http-serve` 入口验证合法结果与最小非法反例（4xx 拒绝且无副作用）；启用能力缺必要依赖时须显式失败，禁止静默降级或掩盖失败。
- 变更接口、CLI 命令、传输协议或运行时数据时，遵循 [`.agents/rules/riic-web-contract.md`](.agents/rules/riic-web-contract.md) 与 `riic-cross-repo-sync`，核对 Web、Check（`solver-probe` / `runner-core`）、历史 bundle 共存与回滚组合；发布以干净树 + 可验证 provenance 及真实冒烟为准。
- 表结构、计费/鉴权、提示词/模型、公共契约与发布门禁按高风险处理：先审受影响契约，候选完成后走 `arknights-intent-review` 独立复审，两轮内收口，未解阻断项继续阻断合入与发布。
- 严禁在输出、提交或证据中暴露凭据；疑似凭据仅报告位置与类型。

## 4. 常用命令与按需入口

- 构建与文档门禁：`cargo fmt --all && cargo build --release -p infra-cli`；`python3 scripts/codex/{docs_inventory,generate_agent_index,query_project_knowledge}.py --check` 与 `python3 scripts/codex/check_repository_facts.py`；制品门禁自检：`python3 scripts/verify_solver_provenance_gates.py`。
- 核心文档：[文档总索引](docs/INDEX.md) · [项目地图](docs/PROJECT_MAP.md) · [接口与导出契约](docs/接口与导出契约.md) · [排班与轮换实现](docs/排班与轮换实现.md) · [机制防错](docs/机制防错与知识库引用.md) · [定向查询工具](scripts/codex/README.md)。
- 按需 Skills：机制/解锁 `arknights-mechanics-contract`、`arknights-building-skill-audit`｜体系/终态 `arknights-system-audit`、`arknights-invariant-gate`｜跨仓/审查/运维 `riic-cross-repo-sync`、`arknights-intent-review`、`arknights-solver-deploy`、`arknights-batch-quality-api`、`arknights-feedback-sync`。
