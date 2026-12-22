//! Structural alignment of Spark stages and SQL executions across runs.
//!
//! Stage and job IDs shift whenever AQE rewrites a plan, a stage retries, or a query changes.
//! Alignment uses ID-independent structural fingerprints first, then falls back to weighted
//! multi-signal bipartite matching so `diff(A, B)` is invariant to stage-ID renumbering.

use std::collections::{BTreeMap, HashMap, HashSet};

use serde::{Deserialize, Serialize};

use crate::metric::MetricId;
use crate::model::{SqlExecutionRecord, StageRecord};

pub const MIN_FUZZY_SCORE: f32 = 0.55;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MatchBasis {
    StructuralExact,
    FuzzyMultiSignal,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct MatchedIndices {
    pub baseline_idx: usize,
    pub candidate_idx: usize,
    pub confidence: f32,
    pub basis: MatchBasis,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Alignment {
    pub matched: Vec<MatchedIndices>,
    pub only_baseline: Vec<usize>,
    pub only_candidate: Vec<usize>,
}

/// Normalize a stage name or call-site by stripping volatile numeric suffixes/line numbers.
pub fn normalize_signature(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut prev_sep = true;
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() {
            if ch.is_ascii_digit() {
                if !out.ends_with('#') {
                    out.push('#');
                }
            } else {
                out.push(ch.to_ascii_lowercase());
            }
            prev_sep = false;
        } else if !prev_sep {
            out.push(' ');
            prev_sep = true;
        }
    }
    out.trim().to_string()
}

/// Compute DAG topological depth for each stage (root stages have depth 0; cycle-safe).
fn compute_dag_depths(stages: &[StageRecord]) -> HashMap<u64, u32> {
    let by_id: HashMap<u64, &StageRecord> = stages.iter().map(|s| (s.stage_id, s)).collect();
    let mut memo: HashMap<u64, u32> = HashMap::new();
    let mut active: HashSet<u64> = HashSet::new();
    for s in stages {
        if memo.contains_key(&s.stage_id) {
            continue;
        }
        let mut stack: Vec<(u64, bool)> = vec![(s.stage_id, false)];
        while let Some((id, expanded)) = stack.pop() {
            if memo.contains_key(&id) {
                continue;
            }
            let Some(st) = by_id.get(&id) else { continue };
            if expanded {
                active.remove(&id);
                let depth = st
                    .parent_ids
                    .iter()
                    .filter_map(|pid| memo.get(pid).copied())
                    .max()
                    .map(|d| d + 1)
                    .unwrap_or(0);
                memo.insert(id, depth);
            } else if active.insert(id) {
                stack.push((id, true));
                for &pid in &st.parent_ids {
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
    memo
}

/// Compute an ID-independent structural fingerprint for a stage (including DAG depth for disambiguation).
pub fn stage_fingerprint_with_depth(stage: &StageRecord, depth: u32) -> String {
    let norm_name = normalize_signature(&stage.name);
    let mut rdds: Vec<String> = stage
        .rdd_names
        .iter()
        .map(|r| normalize_signature(r))
        .filter(|r| !r.is_empty())
        .collect();
    rdds.sort();
    rdds.dedup();
    format!(
        "{norm_name}|{}|d{depth}|p{}",
        rdds.join(","),
        stage.parent_ids.len()
    )
}

/// Compute an ID-independent structural fingerprint for a stage.
pub fn stage_fingerprint(stage: &StageRecord) -> String {
    stage_fingerprint_with_depth(stage, 0)
}

fn token_set(s: &str) -> HashSet<String> {
    normalize_signature(s)
        .split_whitespace()
        .filter(|t| t.len() > 1 && *t != "#")
        .map(String::from)
        .collect()
}

fn jaccard(a: &HashSet<String>, b: &HashSet<String>) -> f32 {
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    let inter = a.intersection(b).count() as f32;
    let union = a.union(b).count() as f32;
    inter / union
}

fn size_similarity(a: f64, b: f64) -> f32 {
    if a <= 0.0 && b <= 0.0 {
        return 1.0;
    }
    let hi = a.max(b);
    let lo = a.min(b);
    if hi <= 0.0 {
        1.0
    } else {
        (lo / hi).clamp(0.0, 1.0) as f32
    }
}

struct StageFeatures {
    name_tokens: HashSet<String>,
    rdd_tokens: HashSet<String>,
    dag_depth: u32,
    num_tasks: f64,
    io_bytes: f64,
}

impl StageFeatures {
    fn from_stage(s: &StageRecord, dag_depth: u32) -> Self {
        Self {
            name_tokens: token_set(&s.name),
            rdd_tokens: s.rdd_names.iter().flat_map(|r| token_set(r)).collect(),
            dag_depth,
            num_tasks: s.num_tasks as f64,
            io_bytes: s.metric_sum(MetricId::InputBytes) + s.metric_sum(MetricId::ShuffleReadBytes),
        }
    }

    fn similarity(&self, other: &Self) -> f32 {
        let name_sim = jaccard(&self.name_tokens, &other.name_tokens);
        let rdd_sim = jaccard(&self.rdd_tokens, &other.rdd_tokens);
        if name_sim == 0.0 && rdd_sim == 0.0 {
            return 0.0;
        }
        let depth_diff = self.dag_depth.abs_diff(other.dag_depth) as f32;
        let depth_sim = 1.0 / (1.0 + depth_diff);
        let tasks_sim = size_similarity(self.num_tasks, other.num_tasks);
        let input_sim = size_similarity(self.io_bytes, other.io_bytes);
        (0.40 * name_sim + 0.30 * rdd_sim + 0.15 * depth_sim + 0.08 * tasks_sim + 0.07 * input_sim)
            .clamp(0.0, 1.0)
    }
}

/// Multi-signal similarity in `[0.0, 1.0]` between two stages (independent of `stage_id`).
pub fn stage_similarity(a: &StageRecord, b: &StageRecord) -> f32 {
    StageFeatures::from_stage(a, 0).similarity(&StageFeatures::from_stage(b, 0))
}

/// Align stages between baseline `a` and candidate `b` without relying on `stage_id`.
pub fn align_stages(a: &[StageRecord], b: &[StageRecord]) -> Alignment {
    let mut matched = Vec::new();
    let mut used_a = vec![false; a.len()];
    let mut used_b = vec![false; b.len()];
    let depths_a = compute_dag_depths(a);
    let depths_b = compute_dag_depths(b);

    // Pass 1: exact structural fingerprint + DAG depth match (disambiguates identical-name stages).
    let mut groups_a: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    let mut groups_b: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    for (i, s) in a.iter().enumerate() {
        let d = depths_a.get(&s.stage_id).copied().unwrap_or(0);
        if !normalize_signature(&s.name).is_empty() || !s.rdd_names.is_empty() {
            let fp = stage_fingerprint_with_depth(s, d);
            groups_a.entry(fp).or_default().push(i);
        }
    }
    for (j, s) in b.iter().enumerate() {
        let d = depths_b.get(&s.stage_id).copied().unwrap_or(0);
        if !normalize_signature(&s.name).is_empty() || !s.rdd_names.is_empty() {
            let fp = stage_fingerprint_with_depth(s, d);
            groups_b.entry(fp).or_default().push(j);
        }
    }

    for (fp, idxs_a) in &groups_a {
        if let Some(idxs_b) = groups_b.get(fp) {
            for (&ia, &ib) in idxs_a.iter().zip(idxs_b.iter()) {
                used_a[ia] = true;
                used_b[ib] = true;
                matched.push(MatchedIndices {
                    baseline_idx: ia,
                    candidate_idx: ib,
                    confidence: 1.0,
                    basis: MatchBasis::StructuralExact,
                });
            }
        }
    }

    // Pass 2: greedy bipartite matching on remaining stages (precomputing features once per stage).
    let feats_a: Vec<Option<StageFeatures>> = a
        .iter()
        .enumerate()
        .map(|(i, s)| {
            (!used_a[i]).then(|| {
                StageFeatures::from_stage(s, depths_a.get(&s.stage_id).copied().unwrap_or(0))
            })
        })
        .collect();
    let feats_b: Vec<Option<StageFeatures>> = b
        .iter()
        .enumerate()
        .map(|(j, s)| {
            (!used_b[j]).then(|| {
                StageFeatures::from_stage(s, depths_b.get(&s.stage_id).copied().unwrap_or(0))
            })
        })
        .collect();

    let mut candidates: Vec<(f32, usize, usize)> = Vec::new();
    for (ia, fa) in feats_a.iter().enumerate() {
        let Some(fa) = fa else { continue };
        for (ib, fb) in feats_b.iter().enumerate() {
            let Some(fb) = fb else { continue };
            let sim = fa.similarity(fb);
            if sim >= MIN_FUZZY_SCORE {
                candidates.push((sim, ia, ib));
            }
        }
    }
    // Sort descending by similarity, with deterministic tie-breaking on (ia, ib).
    candidates.sort_by(|x, y| {
        y.0.total_cmp(&x.0)
            .then_with(|| x.1.cmp(&y.1))
            .then_with(|| x.2.cmp(&y.2))
    });

    for (sim, ia, ib) in candidates {
        if used_a[ia] || used_b[ib] {
            continue;
        }
        used_a[ia] = true;
        used_b[ib] = true;
        matched.push(MatchedIndices {
            baseline_idx: ia,
            candidate_idx: ib,
            confidence: sim,
            basis: MatchBasis::FuzzyMultiSignal,
        });
    }

    matched.sort_by_key(|m| (m.baseline_idx, m.candidate_idx));
    let only_baseline = (0..a.len()).filter(|&i| !used_a[i]).collect();
    let only_candidate = (0..b.len()).filter(|&j| !used_b[j]).collect();

    Alignment {
        matched,
        only_baseline,
        only_candidate,
    }
}

/// Align SQL executions between baseline and candidate by normalized description + operators.
pub fn align_sql_executions(a: &[SqlExecutionRecord], b: &[SqlExecutionRecord]) -> Alignment {
    let mut matched = Vec::new();
    let mut used_a = vec![false; a.len()];
    let mut used_b = vec![false; b.len()];

    // Pass 1: exact normalized description match (when non-empty).
    let mut groups_a: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    let mut groups_b: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    for (i, s) in a.iter().enumerate() {
        let sig = normalize_signature(&s.description);
        if !sig.is_empty() {
            groups_a.entry(sig).or_default().push(i);
        }
    }
    for (j, s) in b.iter().enumerate() {
        let sig = normalize_signature(&s.description);
        if !sig.is_empty() {
            groups_b.entry(sig).or_default().push(j);
        }
    }

    for (sig, idxs_a) in &groups_a {
        if let Some(idxs_b) = groups_b.get(sig) {
            for (&ia, &ib) in idxs_a.iter().zip(idxs_b.iter()) {
                used_a[ia] = true;
                used_b[ib] = true;
                matched.push(MatchedIndices {
                    baseline_idx: ia,
                    candidate_idx: ib,
                    confidence: 1.0,
                    basis: MatchBasis::StructuralExact,
                });
            }
        }
    }

    // Pass 2: fuzzy operator-sequence Jaccard matching.
    let mut candidates: Vec<(f32, usize, usize)> = Vec::new();
    for (ia, sa) in a.iter().enumerate() {
        if used_a[ia] {
            continue;
        }
        let ops_a: HashSet<String> = sa.operators.iter().cloned().collect();
        for (ib, sb) in b.iter().enumerate() {
            if used_b[ib] {
                continue;
            }
            let ops_b: HashSet<String> = sb.operators.iter().cloned().collect();
            let sim = jaccard(&ops_a, &ops_b);
            if sim >= MIN_FUZZY_SCORE {
                candidates.push((sim, ia, ib));
            }
        }
    }
    candidates.sort_by(|x, y| {
        y.0.total_cmp(&x.0)
            .then_with(|| x.1.cmp(&y.1))
            .then_with(|| x.2.cmp(&y.2))
    });
    for (sim, ia, ib) in candidates {
        if used_a[ia] || used_b[ib] {
            continue;
        }
        used_a[ia] = true;
        used_b[ib] = true;
        matched.push(MatchedIndices {
            baseline_idx: ia,
            candidate_idx: ib,
            confidence: sim,
            basis: MatchBasis::FuzzyMultiSignal,
        });
    }

    matched.sort_by_key(|m| (m.baseline_idx, m.candidate_idx));
    let only_baseline = (0..a.len()).filter(|&i| !used_a[i]).collect();
    let only_candidate = (0..b.len()).filter(|&j| !used_b[j]).collect();

    Alignment {
        matched,
        only_baseline,
        only_candidate,
    }
}
