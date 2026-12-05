---
name: riic-cross-repo-sync
description: >-
  协调 ArkInfraCalc（Rust 求解器）与 RIIC-Web（公开薄 Web 壳）之间的 HTTP v1 接口契约同步、
  export-contracts 类型生成、跨仓联调验收与上线/回滚顺序。当改动涉及 contracts.rs、
  http-serve 端点、export/{maa,mower}.rs、solver-http.ts 同步或双仓联动时使用。
---

# 双仓契约同步与联动交付（ArkInfraCalc ↔ RIIC-Web，HTTP v1）

## 1. 开工前三条防呆红线
1. **单向真源与活跃仓**：基建力学、手排评估、心情模拟、MAA/Mower 导入导出与 `contract_version = 2` 契约的唯一真源在上游 `ArkInfraCalc`；严禁读写历史同级旧副本，严禁在下游 `RIIC-Web` 补写公式或正则解析器。
2. **两仓测试规矩严格隔离**：
   - `ArkInfraCalc`（Rust/Python）：**严禁**新增、保留或运行源码单元/集成测试（`#[test]` / `tests/` / `unittest` / `pytest`），改靠 `infra-cli verify --all`、`--assert-invariants`、真实 `http-serve` 探针与 `scripts/codex/check_repository_facts.py`。
   - `RIIC-Web`（TypeScript/Node）：**必须**编写行为级 `node:test` 与 E2E，严禁带入 Rust 禁单测习惯或写 `readFileSync + includes` 伪测试。
3. **脱敏边界**：严禁向 `RIIC-Web` 公开分支提交本机绝对路径、服务器 IP、`.ts.net` 主机名或私有部署/盲审扩展。

## 2. HTTP v1 契约流水线核对清单
1. **上游定义与导出**：修改 `crates/infra-core/src/contracts.rs`（强类型 + `#[serde(deny_unknown_fields)]`，0 `SolverJsonValue`）后，运行 `infra-cli export-contracts` 更新 `contracts/{http-v1.schema.json, http-v1.openapi.json, solver-http.ts}` 并同步更新 `docs/接口与导出契约.md`。
2. **下游逐字节同步与 4 处联动核查**：
   - 将 `contracts/solver-http.ts` 原样复制至 `RIIC-Web/packages/contracts/solver-http.ts`（禁止手改）；
   - 核查 TS 可选 `?:` 与 Rust `#[serde(default)]` 是否产生漏传或行为漂移，确认 Web `api-contract.ts` 未比 Rust OpenAPI 多加拒收规则；
   - 同步更新 `public-plan.ts` 白名单投影与脱敏、`plan-cache-key.ts` 缓存键因子，以及 UI 对 `warnings` / `lossy_notes` 的展示。

## 3. 分仓验证与联动上线顺序
1. **先验上游**：`cargo fmt --all -- --check` → `cargo build --release -p infra-cli` → `infra-cli verify --all` → `export-contracts` 零差异核对 → 真实 `http-serve --bind 127.0.0.1:0` 正反探针（`/healthz`、`/v1/capabilities`、`/v1/solve`、`/v1/schedule/{import,export}` 及 4xx 负例）→ 4 项 `scripts/codex/*` 校验；涉及排班/求解/导出核心加跑 `arknights-invariant-gate` 与 `arknights-intent-review`。
2. **再验下游**：`npm run check:public-repository && npm run check:types && npm run test:platform && npm run test:api-contract && npm run build:all`，跨端改动须附真实 `http-serve` 往返验证并走独立盲审。
3. **上线与回滚顺序**：**上线恒为先上游后下游**（升级求解器并确认 `/healthz` + `/v1/capabilities` 指纹与 `contract_version = 2` 就绪 → 再发下游 Web）；**回滚严格逆序**。
