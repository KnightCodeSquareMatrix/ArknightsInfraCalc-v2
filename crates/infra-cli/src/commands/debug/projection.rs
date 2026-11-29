use infra_core::schedule::TeamRotationReport;
use infra_core::Error;
use serde_json::{json, Value};

use super::bundle::optional_value;
use super::fingerprint::canonical_sha256;
use super::types::{BehaviorProjection, ProjectionComparison, RoomProjection, ShiftProjection};

pub(super) fn projection_from_report(
    report: &TeamRotationReport,
) -> Result<BehaviorProjection, Error> {
    let rotation = serde_json::to_value(report.profile)?
        .as_str()
        .ok_or_else(|| Error::msg("rotation profile did not serialize as string"))?
        .to_string();
    let mut shifts = report
        .shifts
        .iter()
        .map(|shift| {
            let transition = serde_json::to_value(shift.transition)?
                .as_str()
                .ok_or_else(|| Error::msg("shift transition did not serialize as string"))?
                .to_string();
            let mut rooms = shift
                .assignment
                .iter_rooms()
                .map(|room| RoomProjection {
                    room_id: room.room_id.0.clone(),
                    operators: room
                        .operators
                        .iter()
                        .map(|operator| operator.name.clone())
                        .collect(),
                })
                .collect::<Vec<_>>();
            rooms.sort_by(|left, right| left.room_id.cmp(&right.room_id));
            Ok(ShiftProjection {
                index: shift.index,
                duration_hours: shift.duration_hours,
                transition,
                rooms,
            })
        })
        .collect::<Result<Vec<_>, Error>>()?;
    shifts.sort_by_key(|shift| shift.index);
    Ok(BehaviorProjection {
        rotation,
        daily_trade: report.daily.trade.as_f64(),
        daily_manufacture: report.daily.manufacture.as_f64(),
        daily_power: report.daily.power.as_f64(),
        shifts,
    })
}

pub(super) fn projection_from_recorded_result(result: &Value) -> Result<BehaviorProjection, Error> {
    if result.get("rotation").and_then(Value::as_object).is_some() {
        return projection_from_plan_compute_result(result);
    }
    let (rotation, shifts_value, daily_trade, daily_manufacture, daily_power) = (
        required_str(result, "rotation")?.to_string(),
        result
            .get("shifts")
            .and_then(Value::as_array)
            .ok_or_else(|| Error::msg("recorded result missing shifts array"))?,
        required_f64(result, "daily_trade_efficiency")?,
        required_f64(result, "daily_manufacture_efficiency")?,
        required_f64(result, "daily_power_efficiency")?,
    );
    let mut shifts = Vec::with_capacity(shifts_value.len());
    for shift in shifts_value {
        let index = required_u64(shift, "index")? as usize;
        let duration_hours = required_f64(shift, "duration_hours")?;
        let transition = required_str(shift, "transition")?.to_string();
        let room_values = shift
            .get("assignment")
            .and_then(|assignment| assignment.get("rooms"))
            .and_then(Value::as_array)
            .ok_or_else(|| {
                Error::msg(format!("recorded shift {index} missing assignment.rooms"))
            })?;
        let mut rooms = Vec::with_capacity(room_values.len());
        for room in room_values {
            let room_id = required_str(room, "room_id")?.to_string();
            let operators = room
                .get("operators")
                .and_then(Value::as_array)
                .ok_or_else(|| Error::msg(format!("recorded room {room_id} missing operators")))?
                .iter()
                .map(|operator| required_str(operator, "name").map(str::to_string))
                .collect::<Result<Vec<_>, Error>>()?;
            rooms.push(RoomProjection { room_id, operators });
        }
        rooms.sort_by(|left, right| left.room_id.cmp(&right.room_id));
        shifts.push(ShiftProjection {
            index,
            duration_hours,
            transition,
            rooms,
        });
    }
    shifts.sort_by_key(|shift| shift.index);
    Ok(BehaviorProjection {
        rotation,
        daily_trade,
        daily_manufacture,
        daily_power,
        shifts,
    })
}

fn projection_from_plan_compute_result(result: &Value) -> Result<BehaviorProjection, Error> {
    let rotation_result = result
        .get("rotation")
        .ok_or_else(|| Error::msg("recorded result missing rotation"))?;
    let rotation = required_str(rotation_result, "profile")?.to_string();
    let shifts_value = rotation_result
        .get("shifts")
        .and_then(Value::as_array)
        .ok_or_else(|| Error::msg("recorded rotation missing shifts array"))?;
    let plans = result
        .get("maa")
        .and_then(|maa| maa.get("plans"))
        .and_then(Value::as_array)
        .ok_or_else(|| Error::msg("recorded plan.compute result missing maa.plans"))?;
    let daily = rotation_result
        .get("daily")
        .ok_or_else(|| Error::msg("recorded rotation missing daily"))?;
    let mut shifts = Vec::with_capacity(shifts_value.len());
    for shift in shifts_value {
        let index = required_u64(shift, "index")? as usize;
        let plan = plans
            .get(index)
            .ok_or_else(|| Error::msg(format!("recorded MAA result missing plan {index}")))?;
        shifts.push(ShiftProjection {
            index,
            duration_hours: required_f64(shift, "duration_hours")?,
            // plan.compute exposes the stable MAA assignment but not this internal transition enum.
            transition: "replace_rooms".to_string(),
            rooms: maa_rooms(plan)?,
        });
    }
    shifts.sort_by_key(|shift| shift.index);
    Ok(BehaviorProjection {
        rotation,
        daily_trade: required_f64(daily, "trade")?,
        daily_manufacture: required_f64(daily, "manufacture")?,
        daily_power: required_f64(daily, "power")?,
        shifts,
    })
}

fn maa_rooms(plan: &Value) -> Result<Vec<RoomProjection>, Error> {
    let rooms = plan
        .get("rooms")
        .and_then(Value::as_object)
        .ok_or_else(|| Error::msg("recorded MAA plan missing rooms"))?;
    let mut projections = Vec::new();
    for (category, values) in rooms {
        let values = values
            .as_array()
            .ok_or_else(|| Error::msg(format!("recorded MAA room {category} is not an array")))?;
        for (index, value) in values.iter().enumerate() {
            let operators = value
                .get("operators")
                .and_then(Value::as_array)
                .ok_or_else(|| {
                    Error::msg(format!("recorded MAA room {category} missing operators"))
                })?
                .iter()
                .map(|operator| {
                    operator
                        .as_str()
                        .map(str::to_string)
                        .or_else(|| {
                            operator
                                .get("name")
                                .and_then(Value::as_str)
                                .map(str::to_string)
                        })
                        .ok_or_else(|| Error::msg("recorded MAA operator is not a name"))
                })
                .collect::<Result<Vec<_>, Error>>()?;
            projections.push(RoomProjection {
                room_id: maa_room_id(category, index),
                operators,
            });
        }
    }
    projections.sort_by(|left, right| left.room_id.cmp(&right.room_id));
    Ok(projections)
}

fn maa_room_id(category: &str, index: usize) -> String {
    match category {
        "control" => "control".to_string(),
        "trading" => format!("trade_{}", index + 1),
        "manufacture" => format!("manu_{}", index + 1),
        "power" => format!("power_{}", index + 1),
        "dormitory" => format!("dorm_{}", index + 1),
        "meeting" => "meeting".to_string(),
        "hire" => "office".to_string(),
        "training" => "training_room".to_string(),
        other => format!("{other}_{}", index + 1),
    }
}

pub(super) fn compare_projection(
    local: &BehaviorProjection,
    expected: Option<Result<BehaviorProjection, Error>>,
    inputs_overridden: bool,
) -> ProjectionComparison {
    let local_sha256 = canonical_sha256(&serde_json::to_value(local).unwrap_or(Value::Null))
        .unwrap_or_else(|_| "unavailable".to_string());
    match expected {
        None => ProjectionComparison {
            status: "not_available",
            reason: Some("recorded serveResponse.result is absent".to_string()),
            local_sha256,
            expected_sha256: None,
            expected: None,
        },
        Some(Err(error)) => ProjectionComparison {
            status: "not_comparable",
            reason: Some(error.to_string()),
            local_sha256,
            expected_sha256: None,
            expected: None,
        },
        Some(Ok(expected)) => {
            let expected_sha256 =
                canonical_sha256(&serde_json::to_value(&expected).unwrap_or(Value::Null)).ok();
            if inputs_overridden {
                return ProjectionComparison {
                    status: "not_comparable",
                    reason: Some("--top or --rotation overrides the recorded request".to_string()),
                    local_sha256,
                    expected_sha256,
                    expected: Some(expected),
                };
            }
            ProjectionComparison {
                status: if local == &expected {
                    "match"
                } else {
                    "different"
                },
                reason: (local != &expected)
                    .then(|| "stable rotation/assignment projection differs".to_string()),
                local_sha256,
                expected_sha256,
                expected: Some(expected),
            }
        }
    }
}

pub(super) fn focused_projection(
    args: &[String],
    report: &TeamRotationReport,
) -> Result<Option<Value>, Error> {
    let room = optional_value(args, "--room");
    let operator = optional_value(args, "--operator");
    if room.is_some() && operator.is_some() {
        return Err(Error::msg("--room and --operator are mutually exclusive"));
    }
    let shift_filter = optional_value(args, "--shift")
        .map(|value| {
            let one_based: usize = value
                .parse()
                .map_err(|_| Error::msg(format!("invalid --shift {value:?}")))?;
            if one_based == 0 {
                return Err(Error::msg("--shift is 1-based"));
            }
            Ok(one_based - 1)
        })
        .transpose()?;
    if shift_filter.is_some() && room.is_none() && operator.is_none() {
        return Err(Error::msg("--shift requires --room or --operator"));
    }
    if let Some(room_id) = room {
        let shifts = report
            .shifts
            .iter()
            .filter(|shift| shift_filter.is_none_or(|index| shift.index == index))
            .map(|shift| {
                let room = shift
                    .assignment
                    .iter_rooms()
                    .find(|room| room.room_id.0 == room_id);
                let anchors = report
                    .assignment_plans
                    .get(shift.plan_index)
                    .map(|plan| {
                        plan.anchors
                            .iter()
                            .filter(|anchor| {
                                anchor
                                    .room_id
                                    .as_ref()
                                    .is_some_and(|resolved| resolved.0 == room_id)
                            })
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                json!({
                    "shift": shift.index + 1,
                    "plan_index": shift.plan_index,
                    "room": room,
                    "plan_anchors": anchors,
                })
            })
            .collect::<Vec<_>>();
        let matched = shifts.iter().any(|shift| !shift["room"].is_null());
        return Ok(Some(json!({
            "kind": "room",
            "room_id": room_id,
            "matched": matched,
            "shifts": shifts,
        })));
    }
    if let Some(name) = operator {
        let team = report
            .teams
            .iter()
            .find(|team| team.operators.iter().any(|operator| operator == &name));
        let shifts = report
            .shifts
            .iter()
            .filter(|shift| shift_filter.is_none_or(|index| shift.index == index))
            .map(|shift| {
                let room = shift.assignment.room_of_operator(&name);
                json!({
                    "shift": shift.index + 1,
                    "plan_index": shift.plan_index,
                    "working_room": room.map(|room| &room.room_id),
                    "resting_team": shift.resting_team,
                })
            })
            .collect::<Vec<_>>();
        let selected_rules = report
            .peak_plan
            .selected_rules
            .iter()
            .filter(|rule| rule.operators.iter().any(|operator| operator == &name))
            .collect::<Vec<_>>();
        let anchors = report
            .peak_plan
            .anchors
            .iter()
            .filter(|anchor| anchor.operator == name)
            .collect::<Vec<_>>();
        let producer_dependencies = report
            .peak_plan
            .resolved_producer_dependencies
            .iter()
            .filter(|dependency| {
                dependency
                    .producers
                    .iter()
                    .any(|operator| operator == &name)
                    || dependency
                        .consumers
                        .iter()
                        .any(|operator| operator == &name)
            })
            .collect::<Vec<_>>();
        return Ok(Some(json!({
            "kind": "operator",
            "operator": name,
            "matched": team.is_some() || shifts.iter().any(|shift| !shift["working_room"].is_null()),
            "team": team,
            "peak_plan": {
                "selected_rules": selected_rules,
                "anchors": anchors,
                "excluded": report.peak_plan.excluded_operators.iter().any(|operator| operator == &name),
                "producer_dependencies": producer_dependencies,
            },
            "shifts": shifts,
        })));
    }
    Ok(None)
}

fn required_str<'a>(value: &'a Value, key: &str) -> Result<&'a str, Error> {
    value
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| Error::msg(format!("missing string field {key}")))
}

fn required_u64(value: &Value, key: &str) -> Result<u64, Error> {
    value
        .get(key)
        .and_then(Value::as_u64)
        .ok_or_else(|| Error::msg(format!("missing integer field {key}")))
}

fn required_f64(value: &Value, key: &str) -> Result<f64, Error> {
    value
        .get(key)
        .and_then(Value::as_f64)
        .ok_or_else(|| Error::msg(format!("missing numeric field {key}")))
}
