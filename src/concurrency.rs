//! Shared resource limits and ordered parallel helpers for one agent task.

/// Fixed fan-out bound for per-turn planning, tool scheduling groups, and hook
/// subprocesses. Eight preserves the largest ordinary batch observed in local
/// Cake sessions while bounding pathological batches without adding a user
/// setting or changing model-visible ordering.
pub const MAX_CONCURRENT_AGENT_OPERATIONS: usize = 8;

/// Apply `map` to every item while preserving input order.
///
/// Inputs smaller than 64 items run sequentially. Larger inputs are split into
/// contiguous chunks across available workers, and each result stays in its
/// original input position.
pub fn map_ordered<T, R, F>(items: &[T], map: F) -> Vec<R>
where
    T: Sync,
    R: Send,
    F: Fn(&T) -> R + Sync,
{
    let workers = std::thread::available_parallelism()
        .map_or(1, std::num::NonZeroUsize::get)
        .min(items.len().div_ceil(64));
    if items.len() < 64 || workers < 2 {
        return items.iter().map(map).collect();
    }
    let chunk_size = items.len().div_ceil(workers);
    std::thread::scope(|scope| {
        let handles: Vec<_> = items
            .chunks(chunk_size)
            .map(|chunk| {
                let map = &map;
                scope.spawn(move || chunk.iter().map(map).collect::<Vec<R>>())
            })
            .collect();
        let mut results = Vec::with_capacity(items.len());
        for handle in handles {
            match handle.join() {
                Ok(chunk) => results.extend(chunk),
                Err(payload) => std::panic::resume_unwind(payload),
            }
        }
        results
    })
}
