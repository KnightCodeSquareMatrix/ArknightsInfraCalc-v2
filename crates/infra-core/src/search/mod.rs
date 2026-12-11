mod control;
mod enumerate;
pub(crate) mod exact_key;
mod manufacture;
pub(crate) mod memo;
mod power;
mod role_pick;
mod trade;
pub(crate) mod trade_allocation;
mod trade_pick;

pub use memo::{ensure_search_memo_scope, start_search_memo_scope, SearchMemoScopeGuard};

pub use control::{
    control_efficiency_fill_sort_weight, control_entry_core_inject_fill,
    control_entry_deferred_trade_tags, control_entry_dynamic_trade_tags,
    control_entry_layered_fill, control_entry_mood_cost_fill, control_entry_plugin_fill,
    search_control_combos, ControlFillPolicy, ControlPolicyBreakdown, ControlSearchHit,
    ControlSearchOptions, MATATABI_CONSUMER_NAME,
};
pub(crate) use control::{
    control_inject_policy_sort_key_for_assignment, control_inject_policy_sort_key_upper_bound,
    project_control_inject, search_control_combos_with_eligibility,
};
pub(crate) use manufacture::{
    compare_manufacture_hits, evaluate_manufacture_room_with_model, manufacture_peers_compatible,
};
pub use manufacture::{
    search_manufacture_triples, ManuEfficiencyBreakdown, ManuSearchHit, ManuSearchOptions,
    ManuSearchReport,
};
pub use power::{
    search_power_assignment, search_power_top, PowerEfficiencyBreakdown, PowerSearchHit,
    PowerSearchOptions, PowerSearchReport, PowerStationAssignment, VIRTUAL_POWER_MANU_EQUIV,
};
pub(crate) use role_pick::resolve_role_pick_step;
pub use role_pick::{
    hit_docus_syracusa_shortcut, pick_docus_trade_hit, pick_trade_role_hit,
    pick_trade_role_hit_requiring, TradeHitFilterId,
};
pub use trade::{
    hit_blackkey_closure_shortcut, hit_closure_shortcut, hit_docus_solo_shortcut,
    hit_witch_shortcut, search_trade_triples, search_trade_triples_filtered, SearchTripleFilter,
    TradeEfficiencyBreakdown, TradeSearchHit, TradeSearchOptions, TradeSearchReport,
};
pub(crate) use trade_pick::{query_trade_meta_then_plain_with_cancel, TradeMetaPickOptions};

pub(super) fn cancellable_merge_sort_by<T: Copy, F>(
    slice: &mut [T],
    cancel: &crate::cancel::CancelToken,
    cmp: &F,
) -> crate::error::Result<()>
where
    F: Fn(&T, &T) -> std::cmp::Ordering,
{
    cancel.check()?;
    let len = slice.len();
    if len <= 1 {
        return Ok(());
    }
    let mut scratch = slice.to_vec();
    cancellable_merge_sort_impl(slice, &mut scratch, cancel, cmp)
}

fn cancellable_merge_sort_impl<T: Copy, F>(
    slice: &mut [T],
    scratch: &mut [T],
    cancel: &crate::cancel::CancelToken,
    cmp: &F,
) -> crate::error::Result<()>
where
    F: Fn(&T, &T) -> std::cmp::Ordering,
{
    cancel.check()?;
    let len = slice.len();
    if len <= 32 {
        for i in 1..len {
            let val = slice[i];
            let mut j = i;
            while j > 0 && cmp(&slice[j - 1], &val).is_gt() {
                slice[j] = slice[j - 1];
                j -= 1;
            }
            slice[j] = val;
        }
        return Ok(());
    }
    let mid = len / 2;
    let (left_scratch, right_scratch) = scratch.split_at_mut(mid);
    cancellable_merge_sort_impl(&mut slice[..mid], left_scratch, cancel, cmp)?;
    cancellable_merge_sort_impl(&mut slice[mid..], right_scratch, cancel, cmp)?;
    let (left, right) = slice.split_at(mid);
    let mut i = 0;
    let mut j = 0;
    let mut k = 0;
    while i < left.len() && j < right.len() {
        if (k & 255) == 0 {
            cancel.check()?;
        }
        if cmp(&left[i], &right[j]).is_le() {
            scratch[k] = left[i];
            i += 1;
        } else {
            scratch[k] = right[j];
            j += 1;
        }
        k += 1;
    }
    if i < left.len() {
        scratch[k..len].copy_from_slice(&left[i..]);
    } else if j < right.len() {
        scratch[k..len].copy_from_slice(&right[j..]);
    }
    slice.copy_from_slice(&scratch[..len]);
    Ok(())
}

pub(super) fn cancellable_select_nth_by<T: Copy, F>(
    slice: &mut [T],
    index: usize,
    cancel: &crate::cancel::CancelToken,
    cmp: &F,
) -> crate::error::Result<()>
where
    F: Fn(&T, &T) -> std::cmp::Ordering,
{
    cancel.check()?;
    if index >= slice.len() {
        return Ok(());
    }
    let mut lo = 0;
    let mut hi = slice.len();
    while hi - lo > 32 {
        cancel.check()?;
        let mid = lo + (hi - lo) / 2;
        let last = hi - 1;
        if cmp(&slice[mid], &slice[lo]).is_lt() {
            slice.swap(lo, mid);
        }
        if cmp(&slice[last], &slice[lo]).is_lt() {
            slice.swap(lo, last);
        }
        if cmp(&slice[last], &slice[mid]).is_lt() {
            slice.swap(mid, last);
        }
        slice.swap(lo, mid);
        let pivot = slice[lo];

        let mut lt = lo;
        let mut i = lo + 1;
        let mut gt = hi - 1;
        let mut steps = 0usize;
        while i <= gt {
            if (steps & 255) == 0 {
                cancel.check()?;
            }
            steps += 1;
            match cmp(&slice[i], &pivot) {
                std::cmp::Ordering::Less => {
                    slice.swap(lt, i);
                    lt += 1;
                    i += 1;
                }
                std::cmp::Ordering::Greater => {
                    slice.swap(i, gt);
                    gt -= 1;
                }
                std::cmp::Ordering::Equal => {
                    i += 1;
                }
            }
        }
        if index < lt {
            hi = lt;
        } else if index <= gt {
            return Ok(());
        } else {
            lo = gt + 1;
        }
    }
    cancel.check()?;
    for i in (lo + 1)..hi {
        let val = slice[i];
        let mut j = i;
        while j > lo && cmp(&slice[j - 1], &val).is_gt() {
            slice[j] = slice[j - 1];
            j -= 1;
        }
        slice[j] = val;
    }
    Ok(())
}
