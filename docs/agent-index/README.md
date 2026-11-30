# Agent 文档路由索引

> 文档角色：current-reference
> 生命周期状态：current
> 当前真源：docs/文档生命周期.md
> 摘要：按症状、入口和输出把 Agent 路由到完整调用链、核心文档、机制引用和验证入口

这里是机器可读路由的说明页。`routes.json` 是链路的手写注册表，`docs/生成索引/` 下的 Markdown 是生成结果，禁止手工编辑。注册表顶层的 `knowledge_commit` 固定外部知识库版本（`Closure-RIIC/RIIC-knowledge`）；所有 `knowledge_refs` 均相对于该仓库根目录。

## 路由记录格式

每条 route 必须给出：

- `id`：稳定链路 ID，例如 `CLI.PLAN`、`SOLVER.TRADE_ROOM`；
- `priority` 与 `when`：症状重叠时的优先级和判别规则；
- `symptoms`：用户或日志中可能出现的症状；
- `entrypoints`：CLI 命令分发入口函数（如 `debug_cmd`）、Worker 入口或 public Rust 入口；
- `chain_doc`：主调用链或实施参考文档；
- `module_docs`：相关核心文档 owner；
- `mechanics`：仓内机制桥接与防错章节；
- `knowledge_refs`：`RIIC-knowledge` 在固定 commit 下的相对路径；
- `verification`：可复现命令或最终状态 gate。

索引只帮助定位，不替代正文。行为变更仍需核查对应核心文档与源码。

## 查询顺序

```text
已知领域 → docs/INDEX.md 十篇核心文档入口 → 对应 canonical/current owner
症状/关键词 → docs/生成索引/Agent路由.md → chain_doc → module_docs
→ docs/机制防错与知识库引用.md + knowledge_refs 指向的 RIIC-knowledge 原文 → verification
```

源码位置由 `docs/生成索引/代码与文档地图.md` 提供快速入口；全量受检文档列表见 [`docs/生成索引/文档目录.md`](../生成索引/文档目录.md)。

## 知识导航卡片

`knowledge.json` 登记高频边界与防错条款的标题、检索别名、owner 与代码锚点，不裁决语义；`python3 scripts/codex/query_project_knowledge.py --check --no-cache` 强制核对卡片路径、标题与符号存在性，默认检索自动隔离 `docs/ARCHIVE/legacy-v2-docs/` 历史快照。
