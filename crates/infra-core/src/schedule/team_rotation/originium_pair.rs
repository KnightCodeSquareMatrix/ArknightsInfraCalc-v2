use std::collections::HashSet;

use crate::error::{Error, Result};
use crate::instances::OperatorInstances;
use crate::layout::{
    AnchorFillPolicy, AssignBaseOptions, AssignShiftMode, AssignedOperator, AssignmentPlan,
    BaseAssignment, BaseBlueprint, FacilityKind, RoomId, RoomProduct, ShiftBind, SystemAnchor,
};
use crate::operbox::OperBox;
use crate::skill_table::SkillTable;

use super::*;

#[derive(Debug, Clone)]
pub(super) enum OriginiumPairPreclaim {
    Inactive,
    Active(RoomId),
}

pub(super) struct OriginiumPairContext {
    pub(super) preclaim: OriginiumPairPreclaim,
    pub(super) warning: Option<String>,
}

impl OriginiumPairContext {
    /// The selected preclaim room is the scheduling fact.  Consumers must not
    /// rediscover it from "both operators happen to be in this room" after a
    /// later stage has moved one of them.
    pub(super) fn from_peak_plan(plan: &AssignmentPlan) -> Result<Self> {
        let rooms: Vec<_> = plan
            .anchors
            .iter()
            .filter(|anchor| anchor.system_id == ORIGINIUM_PAIR_SYSTEM_ID)
            .filter_map(|anchor| anchor.room_id.clone())
            .collect();
        let mut unique = rooms.clone();
        unique.sort_by(|left, right| left.0.cmp(&right.0));
        unique.dedup();
        match unique.as_slice() {
            [] => Ok(Self {
                preclaim: OriginiumPairPreclaim::Inactive,
                warning: None,
            }),
            [room_id]
                if rooms.len() == ORIGINIUM_PAIR_OPERATORS.len()
                    && ORIGINIUM_PAIR_OPERATORS.iter().all(|name| {
                        plan.anchors.iter().any(|anchor| {
                            anchor.system_id == ORIGINIUM_PAIR_SYSTEM_ID
                                && anchor.operator == *name
                                && anchor.room_id.as_ref() == Some(room_id)
                        })
                    }) =>
            {
                Ok(Self {
                    preclaim: OriginiumPairPreclaim::Active(room_id.clone()),
                    warning: None,
                })
            }
            _ => Err(Error::msg(format!(
                "{ORIGINIUM_PAIR_SYSTEM_ID}: preclaim Plan has inconsistent room anchors"
            ))),
        }
    }

    pub(super) fn for_ordinary_rotation(
        blueprint: &BaseBlueprint,
        operbox: &OperBox,
    ) -> Result<Self> {
        let eligible = operbox.elite_of("泡泡").is_some_and(|elite| elite >= 1)
            && operbox.elite_of("火神").is_some_and(|elite| elite >= 2);
        if !eligible {
            return Ok(Self {
                preclaim: OriginiumPairPreclaim::Inactive,
                warning: None,
            });
        }
        // A layout without a legal room is not a failed preference: the composition
        // cannot apply, so ordinary scheduling remains the normal result and stays silent.
        let Some(room_id) = Self::legal_room(blueprint) else {
            return Ok(Self {
                preclaim: OriginiumPairPreclaim::Inactive,
                warning: None,
            });
        };
        Ok(Self {
            preclaim: OriginiumPairPreclaim::Active(room_id),
            warning: None,
        })
    }

    pub(super) fn room_id(&self) -> Option<&RoomId> {
        match &self.preclaim {
            OriginiumPairPreclaim::Inactive => None,
            OriginiumPairPreclaim::Active(room_id) => Some(room_id),
        }
    }

    pub(super) fn matches_room(&self, room_id: &RoomId) -> bool {
        self.room_id() == Some(room_id)
    }

    pub(super) fn legal_room(blueprint: &BaseBlueprint) -> Option<RoomId> {
        blueprint
            .rooms
            .iter()
            .find(|room| {
                room.kind == FacilityKind::Factory
                    && room.level == 3
                    && room.operator_capacity() >= 3
                    && matches!(
                        room.product.as_ref(),
                        Some(RoomProduct::Factory {
                            recipe: crate::types::RecipeKind::Originium
                        })
                    )
            })
            .map(|room| room.id.clone())
    }

    pub(super) fn warning(&self) -> Option<String> {
        self.warning.clone()
    }
}

pub(super) fn originium_pair_operator(
    operbox: &OperBox,
    name: &str,
    room_id: &RoomId,
) -> Result<AssignedOperator> {
    if !operbox.admits_facility(name, FacilityKind::Factory) {
        return Err(Error::OptionalRotationPlacementInfeasible {
            message: format!(
                "{ORIGINIUM_PAIR_SYSTEM_ID}: {name} did not pass the initial factory roster"
            ),
        });
    }
    let progress = operbox.progress_of(name).ok_or_else(|| {
        Error::msg(format!(
            "{ORIGINIUM_PAIR_SYSTEM_ID}: {name} is not owned for room {}",
            room_id.0
        ))
    })?;
    Ok(AssignedOperator::from_progress(name, progress))
}

pub(super) fn originium_pair_preclaim_failure_allows_fallback(error: &Error) -> bool {
    match error {
        // The pair preclaim is a preference layered on the ordinary peak plan.
        // Its hardware is retained in the failed assignment, so only the
        // manufacture completion errors of that anchored room are optional.
        Error::OptionalRotationPlacementInfeasible { .. } => true,
        _ => false,
    }
}

pub(super) fn assign_originium_pair_peak(
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    instances: &OperatorInstances,
    table: &SkillTable,
    options: &AssignBaseOptions,
    skip_systems: &HashSet<String>,
    room_id: &RoomId,
    on_shifts: u8,
    off_shifts: u8,
) -> Result<crate::layout::AssignShiftResult> {
    let admitted = operbox.with_roster_eta_with_model(
        blueprint,
        instances,
        options.shift_hours,
        options.mood_model.as_deref(),
    )?;
    let operbox = &admitted;
    let mut stage_perf = crate::profile::start_solver_stage("rotation_abc", "originium_pair");
    let result = (|| {
        let mut planning_seed = BaseAssignment::default();
        planning_seed.set_room(
            room_id.clone(),
            ORIGINIUM_PAIR_OPERATORS
                .iter()
                .map(|name| originium_pair_operator(operbox, name, room_id))
                .collect::<Result<Vec<_>>>()?,
        );
        let execution_seed = BaseAssignment::default();
        let room = blueprint.room(room_id).ok_or_else(|| {
            Error::msg(format!(
                "{ORIGINIUM_PAIR_SYSTEM_ID}: target room {} disappeared",
                room_id.0
            ))
        })?;
        if room.kind != FacilityKind::Factory
            || room.level != 3
            || !matches!(
                room.product.as_ref(),
                Some(RoomProduct::Factory {
                    recipe: crate::types::RecipeKind::Originium
                })
            )
            || room.operator_capacity() < 3
        {
            return Err(Error::msg(format!(
                "{ORIGINIUM_PAIR_SYSTEM_ID}: target room {} is not a legal originium factory",
                room_id.0
            )));
        }
        let result = crate::layout::assign::assign_shift_with_preclaimed_four_gold_comparison(
        blueprint,
        operbox,
        instances,
        table,
        options,
        AssignShiftMode::Peak,
        &planning_seed,
        &execution_seed,
        skip_systems,
        |plan| {
            for name in ORIGINIUM_PAIR_OPERATORS {
                let elite = operbox.elite_of(name).ok_or_else(|| {
                    Error::msg(format!(
                        "{ORIGINIUM_PAIR_SYSTEM_ID}: missing elite for {name}"
                    ))
                })?;
                if plan.anchors.iter().any(|anchor| {
                    anchor.system_id == ORIGINIUM_PAIR_SYSTEM_ID && anchor.operator == name
                }) {
                    continue;
                }
                plan.anchors.push(SystemAnchor {
                    system_id: ORIGINIUM_PAIR_SYSTEM_ID.to_string(),
                    operator: name.to_string(),
                    proactive_support: false,
                    optional_trade_role: None,
                    elite,
                    facility: FacilityKind::Factory,
                    room_id: Some(room_id.clone()),
                    recipe: Some(crate::types::RecipeKind::Originium),
                    trade_order: None,
                    work_mood: None,
                    rest_facility: None,
                    fill_policy: AnchorFillPolicy::ManufactureRecipe,
                });
            }
            if !plan.shift_binds.iter().any(|bind| {
                bind.operators.len() == ORIGINIUM_PAIR_OPERATORS.len()
                    && ORIGINIUM_PAIR_OPERATORS
                        .iter()
                        .all(|name| bind.operators.iter().any(|member| member == name))
            }) {
                plan.shift_binds.push(ShiftBind {
                    operators: ORIGINIUM_PAIR_OPERATORS
                        .iter()
                        .map(|name| (*name).to_string())
                        .collect(),
                    on_shifts,
                    off_shifts,
                });
            }
            Ok(())
        },
    )
    .map_err(|error| match error {
        Error::ManufactureAnchoredCompletionInfeasible {
            room_id: failed_room,
            anchor_count: 2,
        } if failed_room == room_id.0 => Error::OptionalRotationPlacementInfeasible {
            message: format!(
                "{ORIGINIUM_PAIR_SYSTEM_ID}: target room {} could not be completed with its two preclaimed anchors",
                room_id.0
            ),
        },
        error => error,
    })?;
        let room = result.assignment.operators_in(room_id);
        let missing: Vec<_> = ORIGINIUM_PAIR_OPERATORS
            .iter()
            .filter(|name| !room.iter().any(|operator| operator.name == **name))
            .copied()
            .collect();
        if !missing.is_empty() {
            return Err(Error::OptionalRotationPlacementInfeasible {
            message: format!(
                "{ORIGINIUM_PAIR_SYSTEM_ID}: assignment pipeline displaced preclaimed pair in room {}: missing {missing:?}",
                room_id.0
            ),
        });
        }
        Ok(result)
    })();
    stage_perf.record_result(&result);
    result
}
