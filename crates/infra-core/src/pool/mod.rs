mod base;
mod control;
mod manufacture;
mod power;
mod standalone;
mod trade;

pub(crate) use control::admit_control_roster_with_model;
pub(crate) use standalone::{
    ensure_standalone_roster_loaded, is_standalone_roster_initialized,
    log_standalone_roster_loaded, parse_standalone_roster_from_bytes,
    publish_standalone_roster_locked,
};

pub use base::{filter_pool, HasName, HasProgress, PoolCore, TierTagged};
pub use control::{
    build_control_pool, build_control_pool_with_fillers, filter_control_pool, ControlPool,
    ControlPoolEntry,
};
pub use manufacture::{
    build_manufacture_pool, filter_general_manufacture_search_pool, filter_manufacture_pool,
    ManuPool, ManuPoolEntry,
};
pub use power::{
    build_power_pool, build_power_pool_with_fillers, filter_power_pool, PowerPool, PowerPoolEntry,
};
pub use standalone::{
    filter_standalone_exact, filter_standalone_exact_with, standalone_names_for,
    try_filter_standalone, try_filter_standalone_with, StandaloneFilter,
};
pub use trade::{
    add_jie_market_to_trade_pool, add_owned_jie_market_to_trade_pool, build_trade_combo_operators,
    build_trade_combo_operators_vec, build_trade_pool, combinations_indices,
    combinations_indices_with_anchor, combinations_triples, combinations_triples_with_anchor,
    compile_operator_atoms, filter_trade_pool, jie_e0_trade_operator, jie_market_trade_operator,
    jie_market_trade_pool_entry, karlan_precision_active, n_choose_k_u64, PoolSkip, PoolStats,
    TradePool, TradePoolEntry, JIE_TRADE_NAME,
};
pub(crate) use trade::{
    build_trade_combo_operator_refs_with_masks, compute_trade_pool_static_predicates,
    trade_operator_refs_require_candidate_projection,
};
