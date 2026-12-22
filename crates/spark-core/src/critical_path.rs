//! Critical-path analysis over Spark's intra-job Stage DAG.
//!
//! Because Spark executes independent stages concurrently, summing stage wall times overcounts
//! parallel work. Computing the longest weighted path over `parent_ids` identifies the stages
//! on the longest intra-job dependency chain. Uses an iterative explicit-stack DFS so arbitrarily
//! deep stage chains (thousands of stages) never overflow the call stack.

use std::collections::{HashMap, HashSet};

use crate::model::StageRecord;

#[derive(Debug, Clone, Default)]
pub struct CriticalPath {
    /// Set of `stage_id`s lying on the longest weighted stage chain.
    pub stage_ids: HashSet<u64>,
    /// Sum of `wall_time_ms` along the critical path.
    pub total_wall_ms: u64,
}

/// Compute the longest weighted intra-job stage chain iteratively (cycle-safe, no recursion).
pub fn compute_critical_path(stages: &[StageRecord]) -> CriticalPath {
    if stages.is_empty() {
        return CriticalPath::default();
    }
    // Keep the latest attempt per `stage_id`.
    let mut by_id: HashMap<u64, &StageRecord> = HashMap::new();
    for s in stages {
        by_id
            .entry(s.stage_id)
            .and_modify(|cur| {
                if s.attempt_id >= cur.attempt_id {
                    *cur = s;
                }
            })
            .or_insert(s);
    }

    // Memo: stage_id -> (best_total_ms_ending_at_stage, best_parent_id)
    let mut memo: HashMap<u64, (u64, Option<u64>)> = HashMap::new();
    let mut active: HashSet<u64> = HashSet::new();

    let mut all_ids: Vec<u64> = by_id.keys().copied().collect();
    all_ids.sort_unstable();

    for start_id in all_ids {
        if memo.contains_key(&start_id) {
            continue;
        }
        // Explicit stack of (stage_id, expanded)
        let mut stack: Vec<(u64, bool)> = vec![(start_id, false)];
        while let Some((id, expanded)) = stack.pop() {
            if memo.contains_key(&id) {
                continue;
            }
            let Some(stage) = by_id.get(&id) else {
                continue;
            };
            if expanded {
                active.remove(&id);
                let mut best_parent: Option<u64> = None;
                let mut best_parent_cost: u64 = 0;
                for &pid in &stage.parent_ids {
                    if pid == id {
                        continue;
                    }
                    if let Some(&(cost, _)) = memo.get(&pid) {
                        if cost > best_parent_cost
                            || (cost == best_parent_cost && best_parent.is_none())
                        {
                            best_parent_cost = cost;
                            best_parent = Some(pid);
                        }
                    }
                }
                memo.insert(
                    id,
                    (
                        stage.wall_time_ms.saturating_add(best_parent_cost),
                        best_parent,
                    ),
                );
            } else if active.insert(id) {
                stack.push((id, true));
                for &pid in &stage.parent_ids {
                    if pid != id
                        && by_id.contains_key(&pid)
                        && !memo.contains_key(&pid)
                        && !active.contains(&pid)
                    {
                        stack.push((pid, false));
                    }
                }
            }
        }
    }

    let mut best_end: Option<u64> = None;
    let mut best_cost: u64 = 0;
    let mut sorted_memo: Vec<(u64, u64)> = memo.iter().map(|(&id, &(c, _))| (id, c)).collect();
    sorted_memo.sort_unstable_by_key(|&(id, _)| id);
    for (id, cost) in sorted_memo {
        if cost > best_cost || best_end.is_none() {
            best_cost = cost;
            best_end = Some(id);
        }
    }

    let mut stage_ids = HashSet::new();
    let mut cur = best_end;
    while let Some(id) = cur {
        if !stage_ids.insert(id) {
            break;
        }
        cur = memo.get(&id).and_then(|&(_, p)| p);
    }

    CriticalPath {
        stage_ids,
        total_wall_ms: best_cost,
    }
}
