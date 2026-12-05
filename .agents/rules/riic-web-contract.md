---
trigger: glob
globs: "**/contracts/**, **/crates/infra-cli/src/commands/http_serve.rs, **/crates/infra-cli/src/commands/plan_compute.rs, **/crates/infra-cli/src/commands/export_contracts.rs, **/crates/infra-core/src/contracts.rs, **/crates/infra-core/src/export/**, **/docs/接口与导出契约.md"
description: "ArkInfraCalc 与下游 RIIC-Web 的 HTTP v1 跨仓契约、单一真源导出与双仓防串台约束"
---

# `ArkInfraCalc` ↔ `RIIC-Web` 跨仓 HTTP v1 契约约束

本规则在修改契约结构体、`http-serve` 服务端、MAA/Mower 边缘导出、`export-contracts` 或接口契约文档时自动激活。

## 1. 上下游路径与职责边界
- **上游求解器（本仓）**：`infra-core` 为自动求解、手排评估、心情模拟、MAA/Mower 规范化导入导出及协议契约的唯一真源。
- **下游薄 Web 壳（`RIIC-Web`）**：仅做 UI、账号/云同步、森空岛接入与计费；严禁把基建力学、效率公式或正则解析器下推回 Web 仓。
- **严禁触碰历史同级旧副本**（如同级旧命名目录），仅在当前活跃仓库工作。

## 2. 单一契约真源与强类型生成流水线
1. **唯一契约定义**：在 `crates/infra-core/src/contracts.rs` 中定义强类型结构体并标 `schemars::JsonSchema`、`BTreeMap` 及请求体递归 `#[serde(deny_unknown_fields)]`，严禁 `serde_json::Value` 逃逸至公开契约。
2. **机器同步**：运行 `infra-cli export-contracts` 生成 `contracts/http-v1.schema.json`、`contracts/http-v1.openapi.json` 与 `contracts/solver-http.ts`，再逐字节同步到下游 `RIIC-Web/packages/contracts/solver-http.ts`；严禁在下游手改生成类型。
3. **同构模型（`contract_version = 2` / `isomorphic_shifts_v1`）**：单班（`single_24`）、多班定时、自动轮换（`auto_rotation`）与手排统一输出 `schedule.shifts[]`（含 `training_room`、`dorm_locks`、`autofill: Option<bool>` 四分支）；禁止恢复 `maa`/`rotation` 双轨或 `room_lines` 重复真源。
4. **Fast/Slow 车道与显式诊断**：重 CPU 计算必须通过有界并发/工作池卸载而不阻塞事件循环；`warnings`、`lossy_notes` 与非法入参 4xx 拒绝必须保留，禁止静默降级回退默认排班。
5. **缓存键因子**：凡影响求解/评估结果的开关与参数变更，必须在契约文档标明并同步更新下游 `plan-cache-key.ts`。

## 3. 双仓验证隔离与发布顺序
- **测试规则严禁串台**：本仓严格维持**无源码单测禁令**（禁止 `#[test]`/`tests/`/`unittest`/`pytest`），改动后跑 `cargo fmt --all -- --check`、`cargo build --release -p infra-cli`、`infra-cli verify --all`、`--assert-invariants`、真实 `http-serve` 探针与 4 项 `scripts/codex/*` 检查；下游 `RIIC-Web` 则必须编写行为级 `node:test` 与 E2E。
- **发布顺序**：先升级并核验上游 `infra-cli`（`/healthz` + `/v1/capabilities`），再同步发布下游 `RIIC-Web`；回滚严格逆序。
