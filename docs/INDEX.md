# ArknightsInfraCalc 文档总入口

> 文档角色：current-reference
> 生命周期状态：current
> 当前真源：docs/文档生命周期.md
> 摘要：十篇核心文档、生成导航索引与历史归档的唯一总导航入口

本文只负责定位与路由；**本文不维护第二份分类表**，任务分类、真源顺序与全局硬门禁以根 [AGENTS.md](../AGENTS.md) 为唯一入口。

## 1. 检索入口速查

| 你需要查什么 | 去哪里 |
|---|---|
| 症状定位、报错阶段、验证入口 | [Agent 路由](生成索引/Agent路由.md)（源注册表：`docs/agent-index/routes.json`） |
| Rust 模块、CLI 命令、数据与脚本 Owner | [PROJECT_MAP](PROJECT_MAP.md) 与 [代码与文档地图](生成索引/代码与文档地图.md) |
| 产品入口边界、`4gold` 定位、历史用户裁决 | [产品裁决总纲](产品裁决总纲.md) |
| `RIIC-knowledge` 真源契约与高频机制防错 | [机制防错与知识库引用](机制防错与知识库引用.md) |
| 编排单轨、单班流水线、中枢账本与评分保证 | [架构与核心调用链](架构与核心调用链.md) |
| 定时/自动轮换流程、菲亚/深海与终态不变量 | [排班与轮换实现](排班与轮换实现.md) |
| CLI 参数、HTTP v1 (`contract_version=2`)、MAA/Mower 与 Debug | [接口与导出契约](接口与导出契约.md) |
| 无源码测试禁令、批量不变量验收与文档门禁 | [质量与验证规范](质量与验证规范.md) |
| 玩家练卡建议口径与核心跨设施体系清单 | [练卡与体系清单](练卡与体系清单.md) |
| 历史完成记录、旧版 v2 文档快照、ADR | [归档入口](ARCHIVE/README.md)（冻结快照：`ARCHIVE/legacy-v2-docs/`） |
| 模糊关键词检索当前文档与 Rust 符号 | `python3 scripts/codex/query_project_knowledge.py --query <关键词>` |
| 全量受检文档清单 | [文档目录](生成索引/文档目录.md) |

## 2. 权威领域文档（Canonical Owners）

<!-- BEGIN GENERATED CANONICAL -->
| 领域键 | 权威入口 |
|---|---|
| `advice.training` | [练卡与体系清单](练卡与体系清单.md) |
| `architecture.core` | [架构与核心调用链](架构与核心调用链.md) |
| `docs.lifecycle` | [文档生命周期与治理规范](文档生命周期.md) |
| `interface.contracts` | [接口与导出契约](接口与导出契约.md) |
| `mechanics.bridge` | [机制防错与知识库引用](机制防错与知识库引用.md) |
| `product.decisions` | [产品裁决总纲](产品裁决总纲.md) |
| `workflow.quality` | [质量与验证规范](质量与验证规范.md) |
<!-- END GENERATED CANONICAL -->

## 3. 索引与文档检查

```bash
python3 scripts/codex/docs_inventory.py --write-indexes
python3 scripts/codex/generate_agent_index.py
python3 scripts/codex/docs_inventory.py --check
python3 scripts/codex/generate_agent_index.py --check
python3 scripts/codex/check_repository_facts.py
python3 scripts/codex/query_project_knowledge.py --check --no-cache
```

文档角色、元数据规范与代码同步触点见 [文档生命周期](文档生命周期.md)；路由表维护说明见 [Agent 路由索引说明](agent-index/README.md)。
