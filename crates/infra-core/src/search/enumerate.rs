use std::sync::Arc;

use rayon::prelude::*;

use crate::cancel::CancelToken;
use crate::error::Result;
use crate::profile::{start_hot_path_batch, HotPathCounters};

/// 与 `combinations_indices` 同序；只收集包含全部必选下标的组合。
/// 一次分配平铺结果，`k` 个下标一组，房间人数限制为 1..=3。
pub(super) fn flat_combinations(
    n: usize,
    k: usize,
    must_indices: &[usize],
    cancel: &CancelToken,
) -> Result<Vec<usize>> {
    cancel.check()?;
    if k == 0 || k > n || k > 3 {
        return Ok(Vec::new());
    }
    let mut required = must_indices.to_vec();
    required.sort_unstable();
    required.dedup();
    if required.len() > k || required.iter().any(|index| *index >= n) {
        return Ok(Vec::new());
    }
    let count = crate::pool::n_choose_k_u64(n - required.len(), k - required.len());
    let capacity = usize::try_from(count)
        .ok()
        .and_then(|count| count.checked_mul(k))
        .expect("flat combination capacity overflow");
    cancel.check()?;
    let mut out = Vec::with_capacity(capacity);
    let mut combo = [0usize; 3];
    if !required.is_empty() {
        #[allow(clippy::too_many_arguments)]
        fn visit(
            n: usize,
            k: usize,
            required: &[usize],
            combo: &mut [usize; 3],
            depth: usize,
            next: usize,
            cancel: &CancelToken,
            ticks: &mut usize,
            out: &mut Vec<usize>,
        ) -> Result<()> {
            let remaining = k - depth;
            if required.len() > remaining {
                return Ok(());
            }
            if depth == k {
                *ticks += 1;
                if (*ticks & 255) == 0 {
                    cancel.check()?;
                }
                out.extend_from_slice(&combo[..k]);
                return Ok(());
            }
            let upper = (n - remaining).min(required.first().copied().unwrap_or(n - 1));
            for index in next..=upper {
                combo[depth] = index;
                let remaining_required = if required.first() == Some(&index) {
                    &required[1..]
                } else {
                    required
                };
                visit(
                    n,
                    k,
                    remaining_required,
                    combo,
                    depth + 1,
                    index + 1,
                    cancel,
                    ticks,
                    out,
                )?;
            }
            Ok(())
        }
        let mut ticks = 0usize;
        visit(
            n, k, &required, &mut combo, 0, 0, cancel, &mut ticks, &mut out,
        )?;
        return Ok(out);
    }
    for (i, slot) in combo.iter_mut().enumerate().take(k) {
        *slot = i;
    }
    let mut ticks = 0usize;
    loop {
        ticks += 1;
        if (ticks & 255) == 0 {
            cancel.check()?;
        }
        out.extend_from_slice(&combo[..k]);
        let mut i = k;
        let mut advanced = false;
        while i > 0 {
            i -= 1;
            if combo[i] != i + n - k {
                combo[i] += 1;
                for j in i + 1..k {
                    combo[j] = combo[j - 1] + 1;
                }
                advanced = true;
                break;
            }
        }
        if !advanced {
            break;
        }
    }
    Ok(out)
}

/// 域内闭包求值与过滤，保留平铺组合的 indexed 顺序及任务计数 batch；支持取消即时短路。
pub(super) fn evaluate_flat_combinations<T, Eval, Accept>(
    flat: &[usize],
    k: usize,
    cancel: &CancelToken,
    batch_counters: &Arc<HotPathCounters>,
    evaluate: Eval,
    accept: Accept,
) -> Result<Vec<T>>
where
    T: Send,
    Eval: Fn(usize, &[usize]) -> Option<T> + Sync + Send,
    Accept: Fn(&T) -> bool + Sync + Send,
{
    evaluate_flat_combinations_result(
        flat,
        k,
        cancel,
        batch_counters,
        |index, combo| Ok(evaluate(index, combo)),
        accept,
    )
}

/// 同 [`evaluate_flat_combinations`]，但允许单组合求值向调用方传播非取消错误。
pub(super) fn evaluate_flat_combinations_result<T, Eval, Accept>(
    flat: &[usize],
    k: usize,
    cancel: &CancelToken,
    batch_counters: &Arc<HotPathCounters>,
    evaluate: Eval,
    accept: Accept,
) -> Result<Vec<T>>
where
    T: Send,
    Eval: Fn(usize, &[usize]) -> Result<Option<T>> + Sync + Send,
    Accept: Fn(&T) -> bool + Sync + Send,
{
    cancel.check()?;
    if k == 0 || k > 3 {
        return Ok(Vec::new());
    }
    flat.par_chunks(k)
        .enumerate()
        .map_init(
            || start_hot_path_batch(Arc::clone(batch_counters)),
            |_, (index, combo)| {
                cancel.check()?;
                Ok(evaluate(index, combo)?.filter(|hit| accept(hit)))
            },
        )
        .try_fold(Vec::new, |mut acc, item: Result<Option<T>>| {
            if let Some(hit) = item? {
                acc.push(hit);
            }
            Ok(acc)
        })
        .try_reduce(Vec::new, |mut left, mut right| {
            cancel.check()?;
            left.append(&mut right);
            Ok(left)
        })
}
