---
name: arknights-prod-replay-compare
description: 在生产机 114.66.55.78 隔离目录回放 1000 个去重真实生产请求，对线上当前基线与候选 infra-cli/data 执行新旧求解器对照与 Pass 3 同口径复评。涉及 crates/infra-core/、crates/infra-cli/ 或运行时 data/ 改动在本地编译与探针通过后、提交或发布前使用；触发词包括"千盒对照""线上回放对照""prod replay compare""新旧求解器对比"。
---

# Arknights 线上千盒新旧求解器对照

在 `root@114.66.55.78` 隔离临时目录运行 [prod_replay_compare.mjs](scripts/prod_replay_compare.mjs)，读取线上 `/var/lib/arknights-infra/cli-runs` 的去重真实 `serve-request.jsonl` 请求（默认最多 1000 盒），以 `contract_version: 2` 且 `options.assert_invariants: true` 依次对照线上当前基线（`BEFORE`）与候选构建（`AFTER`），并用 `AFTER` 的 `/v1/manual/evaluate` 对收益/产值下降案例执行 Pass 3 同口径复评。

## 适用范围与强制时机

- **必跑时机**：改动 `crates/infra-core/`、`crates/infra-cli/` 或运行时 `data/` 后，在本地编译与探针通过、提交或发布前必跑（仅改文档、注释或技能文件不触发）。
- **与既有工具的分工差异**：本地 `scripts/assert_rotation_invariants.py`（38 盒）负责快检终态不变量与等价性，`arknights-batch-quality-api` 负责远程 Quality 服务对已登记 bundle 的批量质量评估；本 Skill 直接对线上真实生产请求流量做新旧二进制热对照与 Pass 3 同口径复评，专抓真实复杂 Box 下的不变量退化、真实收益下滑与长尾超时。

## 环境与安全红线

- **线上来源**：`root@114.66.55.78`，请求目录 `/var/lib/arknights-infra/cli-runs`（只读遍历）。
- **绝对隔离**：工作目录必须建在 `/tmp/riic-prod-compare-<ts>/`，脚本以 `nice -n 15` 启动 `http-serve` 并绑定随机回环空闲端口 `127.0.0.1:<port>`（`--slow-concurrency 4 --slow-threads 4 --fast-concurrency 4`）；**严禁**修改、重启或写入 `/opt/arknights-infra` 线上服务与 `shared/bin*`。
- **隐私与清理红线**：拉回本地的 `report.json` 与单盒 `.jsonl` 含真实玩家 Box，只放本地 `/tmp/` 或会话 `scratch/`，**严禁提交进 Git 仓库**；跑完务必确认远端无残留测试 `http-serve` 进程，并清理远端 `/tmp/riic-prod-compare-*` 与 WSL 临时打包目录。
- **防踩坑清单**：
  1. **编译指纹规范**：WSL 编译前必须注入纯 7..=64 位十六进制 `SOLVER_GIT_COMMIT`（`git rev-parse HEAD`，**严禁**带 `-dirty` 后缀）及 UTC `SOLVER_BUILT_AT`（`date -u +%Y-%m-%dT%H:%M:%SZ`）。
  2. **打包数据瘦身**：打包 `data-after` 时排除 `data/baked` 与 `data/fixtures/box-bundles`，仅保留运行时必需数据。
  3. **跨 WSL 多变量命令**：Windows Git Bash 下通过 `MSYS_NO_PATHCONV=1 wsl ...` 传含多个 `$VAR` 的长命令时，先写入临时 `.sh` 脚本再执行，避免 Hook 或外层 shell 提前展开 `$VAR`。

## 标准四步执行模板

### 1. WSL 编译与打包上传

在本地写入临时 `.sh` 并通过 WSL 执行编译、打包与 `scp` 上传（示例变量按实际时间戳替换）：

```bash
cat <<'EOF' > /tmp/prep_prod_compare.sh
set -euo pipefail
cd /mnt/d/Project/ArkInfraCalc
export CARGO_TARGET_DIR="$HOME/.cache/arkinfra-v2/target"
export SOLVER_GIT_COMMIT="$(git rev-parse HEAD)"
export SOLVER_BUILT_AT="$(date -u +%Y-%m-%dT%H:%M:%SZ)"
cargo build --release -p infra-cli

TS="$(date -u +%Y%m%d%H%M%S)"
STAGE="/tmp/riic-stage-${TS}"
REMOTE_DIR="/tmp/riic-prod-compare-${TS}"
rm -rf "$STAGE" && mkdir -p "$STAGE/data-after"
cp "$CARGO_TARGET_DIR/release/infra-cli" "$STAGE/infra-cli-after"
tar -C data --exclude='baked' --exclude='fixtures/box-bundles' -cf - . | tar -C "$STAGE/data-after" -xf -
cp .agents/skills/arknights-prod-replay-compare/scripts/prod_replay_compare.mjs "$STAGE/"

ssh root@114.66.55.78 "mkdir -p '$REMOTE_DIR'"
scp -r "$STAGE/infra-cli-after" "$STAGE/data-after" "$STAGE/prod_replay_compare.mjs" "root@114.66.55.78:$REMOTE_DIR/"
rm -rf "$STAGE"
echo "REMOTE_DIR=$REMOTE_DIR"
EOF
MSYS_NO_PATHCONV=1 wsl bash /tmp/prep_prod_compare.sh
```

### 2. 20 盒冒烟

先在远端跑 20 盒确认二进制启动、健康检查、新旧对照与 Pass 3 链路通畅（按需加 `--focus-ops op1,op2`）：

```bash
ssh root@114.66.55.78 "node '$REMOTE_DIR/prod_replay_compare.mjs' \
  --work-dir '$REMOTE_DIR' \
  --limit 20 --concurrency 4 \
  --report-out '$REMOTE_DIR/smoke-report.json'"
```

### 3. 1000 盒对照与清理

冒烟通过后跑全量 1000 盒，拉回报告到本地 `/tmp/` 或会话 `scratch/`，检查远端进程与临时目录清理：

```bash
ssh root@114.66.55.78 "node '$REMOTE_DIR/prod_replay_compare.mjs' \
  --work-dir '$REMOTE_DIR' \
  --limit 1000 --concurrency 4 \
  --report-out '$REMOTE_DIR/report.json'"

scp "root@114.66.55.78:$REMOTE_DIR/report.json" "/tmp/prod-compare-report.json"
ssh root@114.66.55.78 "pgrep -af 'riic-prod-compare.*http-serve' || true; rm -rf '$REMOTE_DIR'"
rm -f /tmp/prep_prod_compare.sh
```

### 4. 新增 408 / `>= 10s` 慢盒单并发本地复测排抖

若报告中 `after.errors` 出现新增 `408`（`SOLVE_TIMEOUT`）或 `slowBoxes` 存在候选 `>= 10s` 且明显慢于基线的用例，按 `dirName` 拉取对应单盒 `serve-request.jsonl` 到本地 `/tmp/` 或 `scratch/`（**用完不入库**），在 WSL 本地以单并发模式起 `http-serve` 复测，区分并发调度抖动与真实算法退化：

```bash
scp "root@114.66.55.78:/var/lib/arknights-infra/cli-runs/<dirName>/serve-request.jsonl" "/tmp/slow-<dirName>.jsonl"
# 在 WSL 中启动候选 ELF：
# "$CARGO_TARGET_DIR/release/infra-cli" http-serve --bind 127.0.0.1:18080 --data-dir data --slow-concurrency 1 --slow-threads 1 --fast-concurrency 1
# 提取该 jsonl 首行 params（补充 contract_version: 2 与 options.assert_invariants: true）POST http://127.0.0.1:18080/v1/solve
```

## 放行判定与必报字段

### 阻断放行红线

1. **零新增不变量或非超时报错**：`before` 成功而 `after` 失败（尤其是 `assert_invariants` 断言失败、500 或非预期 4xx）直接阻断。
2. **新增 408 / `>= 10s` 慢盒未排抖**：未经 `--slow-concurrency 1` 单并发复测确认属于并发抖动的超时或显著退化直接阻断。
3. **Pass 3 真实下降未归因**：所有 `KB_GENUINE_DROP`、`GENUINE_TM_DROP` 与 `EVAL_UNAVAILABLE` 必须逐盒查看 `before_detail`/`after_detail` 归因；属于非预期机制或选人退化的立即阻断。

### 汇报必含 4 项结构

1. **样本与成功率对照**：`scanned` / `validPlan` / `uniqueCases`，`before.ok` vs `after.ok` 及失败状态码分布。
2. **延迟与慢盒复测结论**：`before` vs `after` 的 P50 / P95 / P99 / Max、`>= 10s` 与新增 `408` 盒清单及单并发 `--slow-concurrency 1` 复测结果。
3. **设施变动与关键干员覆盖统计**：7 大设施（`trade_post`、`factory`、`power_plant`、`control_center`、`office`、`meeting_room`、`dormitory`）变动数，核心及 `--focus-ops` 干员覆盖增减，办公室/会客室支援速度变化。
4. **Pass 3 复评归因与放行判定**：`PURE_BUBBLE_SQUEEZE` / `TRADEOFF_NEUTRAL_OR_GAIN` / `GENUINE_TM_DROP` / `KB_GENUINE_DROP` / `EVAL_UNAVAILABLE` 分类计数、每例真实下降的班次归因摘要及最终放行/阻断判定。
