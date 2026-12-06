---
name: riic-cross-repo-sync
description: >-
  唯一版本化跨仓契约交付流程。当改动涉及 CLI 命令分发、传输协议、contracts.rs、
  http-serve 端点、export/{maa,mower}.rs、运行时数据协议或共享数据库迁移时，
  核对候选制品与当前在用组合（Web、Check、历史 bundle 及迁移账本）。
---

# 跨仓契约交付与兼容回滚（唯一版本化入口）

1. **锁定候选与全部真实消费者（禁止同级目录盲抓最新）**
   - 动工前写清用户可见变化、失败后果、负责入口与精确候选 SHA（禁止默认从同级 checkout 抓“最新”状态充当基线）。
   - 逐项列出并核对全部真实消费者：
     - **Web 消费端**：服务端路由、Worker、`packages/contracts/solver-http.ts`、`solver-http-client.ts`、`public-plan.ts`、`plan-cache-key.ts`、`api-contract.ts`；
     - **Check 消费端**：`quality/lib/solver-probe.ts`（协议探测）、`quality/lib/runner-core.ts` 与 `quality/lib/http-solver-worker.ts`（执行与归一化）、`quality/lib/diff.ts`；
     - **历史质检 bundle**：确认已持久化且可能无 `protocol` 字段的旧 `stdio-serve` bundle 仍可读、可执行并与新 `http-v1` bundle 对拍。

2. **单一契约生成与下游核对**
   - 由上游求解器 `infra-cli export-contracts` 生成 `http-v1.schema.json`、`http-v1.openapi.json`、`solver-http.ts`（0 `SolverJsonValue`，请求体 `deny_unknown_fields`），校验实际注册的 HTTP method/path 与 OpenAPI 集合一致，并逐字节同步至 Web `packages/contracts/solver-http.ts`。
   - 核对 TS 可选字段 `?:` 与 Rust `#[serde(default)]` 无漏传/误拒，同步更新白名单投影（`public-plan.ts`）、缓存键因子（`plan-cache-key.ts`）以及 `warnings`/`lossy_notes` 透传。

3. **真实入口实测与迁移账本预检**
   - 用待发布候选制品在真实入口跑通「合法请求 + 最小非法 4xx 反例（无副作用）」：
     - 上游：干净树 + provenance 校验 + `http-serve` 实测 + `verify --all` + `scripts/codex/*`；
     - Web：开启 `REQUIRE_HTTP_CONTRACT_SMOKE=1` 跑 `http-contract-smoke.mjs`（含 `SolverHttpClient` 消费端）与 `check-required-results.mjs` 必跑核对，同时通过 `check:public-repository`、`check:frozen-legacy`、`check:types`；
     - Check：验证 `solver-probe` 双协议探测、`http-v1` 执行归一化与 `stdio-serve` 历史路径不回归。
   - **数据库迁移账本预检**：涉及 `drizzle/` 变更时，先用 `scripts/migrate-db.mts` 的只读账本预检核对目标库 `(created_at, hash)` 与候选 `drizzle/meta/_journal.json` 前缀，拦截 `when` 倒挂静默跳过与未知 hash 孤儿漂移；如跨分支已分叉，须用经核验的新增前向迁移协调，禁止改写已应用历史。

4. **兼容与回滚矩阵（由兼容结果决定顺序）**
   - | 阶段 | 要求 |
     |---|---|
     | 兼容准备 | 新旧消费者均能在目标环境运行（如 Check 同时支持 `http-v1` 与 `stdio-serve`，Web 经能力协商校验 `contract_version=2`） |
     | 切流激活 | 通过受信发布入口核验候选 SHA、provenance 与运行时数据摘要，切流后核对 `/healthz`、`/v1/capabilities` 与关键业务终态 |
     | 退役旧入口 | 仅当全部消费端和历史回滚目标完成切换且验证通过后，才移除旧 CLI/协议入口 |
     | 回滚 | 按当前在用与候选的兼容矩阵严格逆序回退，确保回滚目标不依赖已被删除的表、字段或旧协议 |

5. **Fail-Closed 阻断条件**
   - 出现以下任一情况时，保存检查点并阻止集成或切流：消费者未覆盖、候选/基线配对未知、脏树或缺少可验证 provenance、必测报告缺失/跳过、迁移账本分叉未解、或回滚组合不成立。
