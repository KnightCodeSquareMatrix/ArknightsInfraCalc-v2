//! 会客室静态求值；概率倾向、线索事件不在本域计算；线索交流按默认开启 policy 结算。

use crate::error::{Error, Result};
use crate::support_facility::{
    evaluate_support_room, evaluate_support_room_view, SupportFacility, SupportRegistry,
    SupportRoomInput, SupportRoomResult, SupportRoomView,
};

pub fn evaluate_meeting(
    input: &SupportRoomInput,
    registry: &SupportRegistry,
) -> Result<SupportRoomResult> {
    if input.facility != SupportFacility::Meeting {
        return Err(Error::msg("meeting evaluator requires meeting input"));
    }
    evaluate_support_room(input, registry)
}

pub(crate) fn evaluate_meeting_view(
    input: &SupportRoomView<'_>,
    registry: &SupportRegistry,
) -> Result<SupportRoomResult> {
    if input.facility != SupportFacility::Meeting {
        return Err(Error::msg("meeting evaluator requires meeting input"));
    }
    evaluate_support_room_view(input, registry)
}
