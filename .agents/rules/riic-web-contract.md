---
trigger: glob
globs: "**/contracts/**, **/crates/infra-cli/src/main.rs, **/crates/infra-cli/src/commands/http_serve.rs, **/crates/infra-cli/src/commands/plan_compute.rs, **/crates/infra-cli/src/commands/export_contracts.rs, **/crates/infra-core/src/contracts.rs, **/crates/infra-core/src/export/**, **/docs/接口与导出契约.md"
description: "ArkInfraCalc 与下游 RIIC-Web、ArknightsInfraCalc-check 的跨仓契约、历史 bundle 共存与防串台约束"
---

# `ArkInfraCalc` ↔ 下游消费端跨仓契约约束

本规则在修改 CLI 命令分发（`main.rs`）、契约结构体、`http-serve` 服务端、MAA/Mower 边缘导出、`export-contracts` 或接口契约文档时自动激活。

## 1. 上下游职责边界
- **上游求解器（本仓）**：`infra-core` 为自动求解、手排评估、心情模拟、MAA/Mower 规范化导入导出及协议契约的唯一真源。
- **下游薄 Web 壳（`RIIC-Web`）与质检站（`ArknightsInfraCalc-check`）**：仅做 UI、账号/云同步、森空岛、计费与质检调度/对拍；严禁把基建力学、效率公式或正则解析器下推回下游仓。

## 2. 单一契约真源与强类型生成流水线
1. **唯一契约定义**：在 `crates/infra-core/src/contracts.rs` 中定义强类型结构体并标 `schemars::JsonSchema`、`BTreeMap` 及请求体递归 `#[serde(deny_unknown_fields)]`，严禁 `serde_json::Value` 逃逸至公开契约。
2. **机器同步**：运行 `infra-cli export-contracts` 生成 `contracts/http-v1.schema.json`、`contracts/http-v1.openapi.json` 与 `contracts/solver-http.ts`，再逐字节同步到下游 `packages/contracts/solver-http.ts`；严禁在下游手改生成类型，同时核验 `http_serve.rs` 实际注册路由与 OpenAPI method/path 一致。
3. **同构模型（`contract_version = 2` / `isomorphic_shifts_v1`）**：单班（`single_24`）、多班定时、自动轮换（`auto_rotation`）与手排统一输出 `schedule.shifts[]`；保留 `warnings`、`lossy_notes` 与非法入参 4xx 拒绝，禁止静默降级回退默认排班。
4. **缓存键因子**：凡影响求解/评估结果的开关与参数变更，必须在契约文档标明并同步更新下游 `plan-cache-key.ts`。

## 3. 历史质检 bundle 平滑共存与禁止单边硬切
- **禁止单边硬切**：修改或退役任何 CLI 子命令、传输协议或响应字段前，必须先核对全部真实消费端（Web 路由与 Worker、Check `solver-probe.ts`、`runner-core.ts` / `http-solver-worker.ts` 及历史持久化 bundle）。
- **历史质检 bundle 平滑共存**：Check 站必须保持旧 `stdio-serve` 历史 bundle 与新 `http-v1` bundle 同仓共存与跨版本 `diff.ts` 对拍能力；发布顺序由兼容与回滚矩阵决定，先使新旧消费者在目标环境兼容并实测通过，再切流，最后才允许退役旧入口。

## 4. 双仓验证隔离
- 本仓维持无 `#[test]`/`unittest`/`pytest` 政策，改动后跑 `cargo fmt --all -- --check`、`cargo build --release -p infra-cli`、`infra-cli verify --all`、`--assert-invariants`、真实 `http-serve` 正反探针与 `scripts/codex/*` 检查；下游 Web/Check 仓继续运行行为级 `node:test`、真实消费端冒烟与 E2E，严禁跨仓串台。
