# 编排层

> 文档角色：current-reference
> 生命周期状态：current
> 当前真源：docs/架构/SYSTEM_CHAINS.md；docs/排班/定时换班.md；docs/排班/自动轮换.md
> 摘要：说明声明式规则如何编译为 AssignmentPlan 并交给 executor
> 代码范围：crates/infra-core/src/layout/orchestrate/、layout/assign/、data/orchestration_rules.json
> 知识库桥接：docs/机制/知识库引用.md（机制正文与版本由隔壁知识库裁决）
> 代码锚点：build_plan、execute_plan、SystemAnchor、AssignmentPlan
> 关联链路：docs/架构/BASE_ASSIGNMENT.md、docs/架构/SYSTEM_CHAINS.md、docs/模块/排班与轮换.md
> 核验基线：Plan owner、resolved dependency、execute 后 BaseAssignment

编排层把声明式 system/alternative 编译成有限 Plan，再由 executor 执行；负责 required admission、scope、anchor、dependency 和 Plan owner。设施 solver 负责房间效率，schedule 负责跨班轮换。

    rules / knowledge refs
      → build_plan（有限 alternatives）
      → execute_plan（anchor/dependency）
      → assign_shift / fill
      → AssignmentPlan + BaseAssignment

build_plan 解析 PickOne、OptionalFixed、required count、scope 和 alternatives，不写最终房间。execute_plan 消费 resolved facts，提交 cross-station/same-station claims 和 dependency。shift_bind 只能消费 Plan 实际 bind；tag、priority、shortcut 不能替代 required admission。

当前策略是跨站体系先于同站候选、producer/consumer 以实际 presence 形成 dependency、制造逐房重算 resolve_base、fallback 只限声明式 role/alternative。旧路线图、删除 helper 和历史审计仅在 ARCHIVE 追溯。

制造体系试排按每个临时 assignment 逐房 `resolve_base`，直接调用实时制造搜索；请求级完整精确键 memo 保留。额外条件响应表已删除，不能恢复不同上下文共享的静态 top-K；取舍与范围见 [搜索性能与 Bake 边界](../质量与维护/PERFORMANCE_ENGINEERING.md#制造体系试排的缓存取舍2026-10-31)。

## 变更时的调用链定位

回收 `recycle_skilled` 在普通设施填充前进入 Plan，`recycle_objective` 按实际解锁回收技能效率排序并保留最多两席，同房成员通过 Plan 绑定轮换。ABC 中没有生产或中枢成员可继承的独立绑定组，按实际累计工作窗口最大的 Team 归属，平局保留首标签；归属由共同绑定 helper 生成，不能静默漏掉 anchors。该规则属于“回收技能优先于普通发电补位”的 policy，不换算两个设施的产出，也不承诺全基建最优。莱茵支持角色允许使用同一宿舍的多个空床；容量、回收技能预留、实际 receiver 赢家与整条 alternative 的提交/回退继续由原编译执行 owner 负责。

- 组合未进入岗位：先查 build_plan 是否有 required admission/alternative，再查 execute_plan 是否提交 anchor；不要先调 facility solver。
- 组合进入但收益为零：查 runtime capability、scope 和实际同房/同班 presence，再查 resolve_base；不要按名字增加 shortcut。
- 跨房 consumer 缺 producer：查 resolved_producer_dependencies 是否产生 exact_presence/requires_presence；没有 dependency 时 schedule 不应生成 shift_bind。
- 制造后房间受前房影响：查制造房提交顺序和每房 resolve_base，不能恢复共享静态 top_k。
- 多班成员拆开：查 AssignmentPlan bind → shift_binds_from_plan → align_shift_binds_in_halves → schedule invariant。

## 选人方法与提交边界（2026-11-10）

用户要求选人收敛为少量高效方法、避免过多中途结算，局部未选中不能阻断结果。新增体系应复用以下现有执行入口；这不是跨设施通用评分器，也不改变原有有序 policy。

| 方法 | 实现入口与责任 | 结算及失败边界 |
|---|---|---|
| 固定准入 | `rules.rs::admit_roles` 取得声明角色的实际落位；原静态、动态 gate 和中枢前缀检查仍决定 alternative 能否提交 | 保留必要的真实环境检查；未满足时丢弃该局部状态，继续既有 alternative 顺序 |
| 顺序补位 | `search/control.rs::search_control_in_order` 按效果区域和心情政策补位，前序成员不被后序替换 | 无对应设施或不支持的效果区跳过候选试算；候选耗尽仍走原缺额／普通完成路径 |
| 环境试选 | `rules.rs::select_in_environment` 在真实临时支持岗位下调用原设施搜索，由完整赢家确认受益者 | 每个 pending role/room 沿原顺序搜索，不新增无支持基线或整域比较；落选回退整个 role 试案 |

`RolePlacementState` 拥有局部 assignment、used、anchors 和 `SelectedRoles`。角色归属在初次选择或自动宿舍继承时记录；补满房间的普通队友只作为 anchors，不因为出现在某个角色候选表里就取得该角色身份。成功赢家必须覆盖初次选择的必需成员，角色到真实工位仍由实际 anchor/assignment 表达。active dependency、具名 bind_roles/bind_role_groups 和具名连续岗位消费真实角色选择；`bind_all` 继续包含完整已选 anchors，包括补满房间的队友，不借本次清理缩窄已裁决绑定。

通过容量、gate、中枢前缀以及自动宿舍归属检查的结果才成为 `AdmittedRule`；其 `commit` 是规则选入写入正式编译结果的唯一边界，直接移动已选 assignment、anchors、关系和来源，不调用 resolve、设施搜索或收益比较。失败试案没有写入正式 Plan 的权限。角色准入直接取得局部状态的所有权，删除旧的输出参数回写及多余初始状态复制。

动态中枢流水线 `ShiftRun::try_candidate` 复用原分支需要的单次复制，在局部副本上尝试，`Ok(false)` 丢弃副本，成功直接复用结果。普通自动中枢无合法补位原本就由下层保留此前岗位和 construction warning，本次删除外层不可达报错分支，直接继续原 `finish_peak_prefix`，不为此增加试案复制；真实数据或求解执行错误仍向上返回，不能用陈旧数值伪造成功。显式 invariant gate 继续拒绝终态违规，不以局部回退为由放宽门禁。

显式体系绑定保留在 `shift_binds`；实际来源生成的关系每次重建 `resolved_producer_dependencies`，不再反向追加动态 ExactPresence 到显式列表。`shift_binds_from_plan` 仍统一投影两类关系并合并重叠组，同班语义不变。Plan 诊断中的重复派生副本会减少，岗位、队伍与导出消费者继续使用统一投影。

本次不改变候选、priority、top-K、效果顺序、动态中枢分支数量或同班政策；跳过恒零效果区属于固定上下文内的 `safe_reduction`，不提升全局最优保证。没有新增第二套机制解释或跨请求缓存。运行时验收及收益边界见[选人方法收敛记录](../ARCHIVE/done/选人方法与事务边界收敛-20261110.md)。
