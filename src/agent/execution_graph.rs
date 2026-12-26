//! Critical-Path WorkUnit DAG scheduler and authorized VerificationRecipe runner.
//!
//! Pure, general-purpose runtime scheduling primitives:
//! - Validates arbitrary sibling `depends_on` graphs (rejects unknown deps & cycles)
//! - Computes critical-path remaining depth `L(u) = weight(u) + max_{v downstream} L(v)`
//!   so bottleneck upstream units always execute first under bounded concurrency
//! - Runs optional post-merge authorized `VerificationRecipe` commands using the exact
//!   same shell runner as foreground `bash`, returning structured `VerificationOutcome`
//!   objects for `GapGate` and `EvidenceTracker` ingestion.

use crate::agent::channels::VerificationOutcome;
use crate::agent::shell;
use crate::agent::tools::resolve_path;
use anyhow::{Result, bail, ensure};
use serde_json::Value;
use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::time::Instant;
use tokio::sync::watch;

/// Empirically tuned from Official Codex 1..6 stream concurrency scaling probe
/// (`gpt-6.2-sol`: 170 TPS @ n=6; `gpt-6.1-terra`: 223 TPS @ n=6; 0% 429).
pub const DEFAULT_MAX_CONCURRENT_UNITS: usize = 6;
pub const MAX_GRAPH_UNITS: usize = 12;
const MAX_VERIFY_OUTPUT_CHARS: usize = 12_000;

#[derive(Debug, Clone)]
pub struct VerificationRecipe {
    pub command: String,
    pub cwd: Option<String>,
    pub timeout_secs: u64,
}

#[derive(Debug, Clone)]
pub struct GraphUnit {
    pub index: usize,
    pub name: String,
    pub depends_on: Vec<String>,
    pub weight: u32,
}

#[derive(Debug, Clone)]
pub struct ExecutionPlan {
    /// Critical-path remaining depth `L(i)` indexed by unit `index`.
    pub priorities: Vec<u32>,
    /// Resolved upstream dependency indices for each unit `index`.
    pub dep_indices: Vec<Vec<usize>>,
    /// Downstream dependent indices for each unit `index`.
    pub dependents: Vec<Vec<usize>>,
    pub has_dependencies: bool,
}

pub fn max_concurrent_units() -> usize {
    if let Ok(raw) = std::env::var("GAP_MAX_CONCURRENT_SUBAGENTS")
        && let Ok(n) = raw.trim().parse::<usize>()
        && n > 0
    {
        return n.clamp(1, 8);
    }
    DEFAULT_MAX_CONCURRENT_UNITS
}

/// Parse an optional `verify` field (accepts either a shell command string or
/// `{ "command": "...", "cwd": "...", "timeout": 120 }`).
pub fn parse_verify_recipe(v: Option<&Value>) -> Result<Option<VerificationRecipe>> {
    let Some(v) = v.filter(|x| !x.is_null()) else {
        return Ok(None);
    };
    match v {
        Value::String(s) => {
            let cmd = s.trim();
            if cmd.is_empty() {
                return Ok(None);
            }
            Ok(Some(VerificationRecipe {
                command: cmd.to_owned(),
                cwd: None,
                timeout_secs: shell::DEFAULT_TIMEOUT_SECS,
            }))
        }
        Value::Object(obj) => {
            let cmd = obj
                .get("command")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    anyhow::anyhow!("verify object requires a non-empty 'command' string")
                })?;
            let cwd = obj
                .get("cwd")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned);
            let timeout_secs = obj
                .get("timeout")
                .and_then(Value::as_u64)
                .filter(|&n| n > 0)
                .unwrap_or(shell::DEFAULT_TIMEOUT_SECS)
                .clamp(1, shell::MAX_TIMEOUT_SECS);
            Ok(Some(VerificationRecipe {
                command: cmd.to_owned(),
                cwd,
                timeout_secs,
            }))
        }
        _ => bail!("'verify' must be a command string or object {{command, cwd?, timeout?}}"),
    }
}

/// Validate a WorkUnit DAG (unique names when dependencies are used, all deps exist,
/// no cycles) and compute critical-path remaining depth `L(i)` for priority scheduling.
pub fn validate_and_score(units: &[GraphUnit]) -> Result<ExecutionPlan> {
    let n = units.len();
    ensure!(n > 0, "Execution graph cannot be empty");
    ensure!(
        n <= MAX_GRAPH_UNITS,
        "Execution graph accepts at most {MAX_GRAPH_UNITS} units per call"
    );

    let has_dependencies = units.iter().any(|u| !u.depends_on.is_empty());
    let mut name_to_idx: HashMap<&str, usize> = HashMap::with_capacity(n);
    for u in units {
        if let Some(prev) = name_to_idx.insert(u.name.as_str(), u.index)
            && has_dependencies
        {
            bail!(
                "Duplicate subagent unit name '{}' (indices {} and {}) is not allowed when using depends_on",
                u.name,
                prev + 1,
                u.index + 1
            );
        }
    }

    let mut dep_indices: Vec<Vec<usize>> = vec![Vec::new(); n];
    let mut dependents: Vec<Vec<usize>> = vec![Vec::new(); n];
    let mut in_degree: Vec<usize> = vec![0; n];

    for u in units {
        for dep_name in &u.depends_on {
            let Some(&dep_idx) = name_to_idx.get(dep_name.as_str()) else {
                bail!(
                    "Subagent unit '{}' depends_on unknown sibling '{}'",
                    u.name,
                    dep_name
                );
            };
            ensure!(
                dep_idx != u.index,
                "Subagent unit '{}' cannot depend on itself",
                u.name
            );
            if !dep_indices[u.index].contains(&dep_idx) {
                dep_indices[u.index].push(dep_idx);
                dependents[dep_idx].push(u.index);
                in_degree[u.index] += 1;
            }
        }
    }

    // Kahn's topological sort for cycle detection.
    let mut queue: VecDeque<usize> = (0..n).filter(|&i| in_degree[i] == 0).collect();
    let mut topo_order = Vec::with_capacity(n);
    let mut rem_in = in_degree;
    while let Some(u) = queue.pop_front() {
        topo_order.push(u);
        for &v in &dependents[u] {
            rem_in[v] -= 1;
            if rem_in[v] == 0 {
                queue.push_back(v);
            }
        }
    }
    ensure!(
        topo_order.len() == n,
        "Circular dependency detected in subagent depends_on graph"
    );

    // Critical-path remaining depth L(u) = weight(u) + max_{v in dependents(u)} L(v).
    let mut priorities = vec![0u32; n];
    for &u in topo_order.iter().rev() {
        let max_child = dependents[u]
            .iter()
            .map(|&v| priorities[v])
            .max()
            .unwrap_or(0);
        priorities[u] = units[u].weight.max(1).saturating_add(max_child);
    }

    Ok(ExecutionPlan {
        priorities,
        dep_indices,
        dependents,
        has_dependencies,
    })
}

/// Execute an authorized post-merge `VerificationRecipe` via the standard harness shell.
pub async fn run_verification_recipe(
    recipe: &VerificationRecipe,
    base_cwd: &Path,
    session_path: &Path,
    turn_id: uuid::Uuid,
    cancel_rx: &mut watch::Receiver<bool>,
) -> VerificationOutcome {
    let started = Instant::now();
    let dir = match recipe.cwd.as_deref() {
        Some(raw) => resolve_path(base_cwd, raw),
        None => base_cwd.to_path_buf(),
    };
    let cwd_display = recipe.cwd.clone().unwrap_or_else(|| ".".into());
    let marker = shell::call_marker(
        session_path,
        &format!("auto-verify-{}", uuid::Uuid::new_v4().simple()),
    );
    let res = shell::run_for_session(
        &recipe.command,
        &dir,
        recipe.timeout_secs,
        &marker,
        session_path,
        turn_id,
        cancel_rx,
        None,
    )
    .await;
    let elapsed_s = (started.elapsed().as_secs_f64() * 10.0).round() / 10.0;
    match res {
        Ok(output) => VerificationOutcome {
            command: recipe.command.clone(),
            cwd: cwd_display,
            is_error: false,
            output: shell::truncate_middle(&output, MAX_VERIFY_OUTPUT_CHARS),
            elapsed_s,
        },
        Err(err) => VerificationOutcome {
            command: recipe.command.clone(),
            cwd: cwd_display,
            is_error: true,
            output: shell::truncate_middle(&format!("Error: {err:#}"), MAX_VERIFY_OUTPUT_CHARS),
            elapsed_s,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn scores_critical_path_and_rejects_cycles_and_unknown_deps() {
        // Chain: core -> query -> integration; independent: cli
        let units = vec![
            GraphUnit {
                index: 0,
                name: "cli".into(),
                depends_on: vec![],
                weight: 1,
            },
            GraphUnit {
                index: 1,
                name: "core".into(),
                depends_on: vec![],
                weight: 1,
            },
            GraphUnit {
                index: 2,
                name: "query".into(),
                depends_on: vec!["core".into()],
                weight: 1,
            },
            GraphUnit {
                index: 3,
                name: "integration".into(),
                depends_on: vec!["query".into(), "cli".into()],
                weight: 1,
            },
        ];
        let plan = validate_and_score(&units).unwrap();
        assert!(plan.has_dependencies);
        // core has remaining path length 3 (core -> query -> integration)
        // cli has remaining path length 2 (cli -> integration)
        assert_eq!(plan.priorities[1], 3);
        assert_eq!(plan.priorities[0], 2);
        assert_eq!(plan.priorities[2], 2);
        assert_eq!(plan.priorities[3], 1);

        // Cycle rejected
        let cyclic = vec![
            GraphUnit {
                index: 0,
                name: "a".into(),
                depends_on: vec!["b".into()],
                weight: 1,
            },
            GraphUnit {
                index: 1,
                name: "b".into(),
                depends_on: vec!["a".into()],
                weight: 1,
            },
        ];
        assert!(
            validate_and_score(&cyclic)
                .unwrap_err()
                .to_string()
                .contains("Circular dependency")
        );

        // Unknown dep rejected
        let missing = vec![GraphUnit {
            index: 0,
            name: "a".into(),
            depends_on: vec!["ghost".into()],
            weight: 1,
        }];
        assert!(
            validate_and_score(&missing)
                .unwrap_err()
                .to_string()
                .contains("unknown sibling")
        );
    }

    #[test]
    fn parses_string_and_object_verify_recipes() {
        let s = parse_verify_recipe(Some(&json!("pytest -q")))
            .unwrap()
            .unwrap();
        assert_eq!(s.command, "pytest -q");
        assert_eq!(s.cwd, None);

        let o = parse_verify_recipe(Some(&json!({
            "command": "cargo test",
            "cwd": "subpkg",
            "timeout": 90
        })))
        .unwrap()
        .unwrap();
        assert_eq!(o.command, "cargo test");
        assert_eq!(o.cwd.as_deref(), Some("subpkg"));
        assert_eq!(o.timeout_secs, 90);
    }
}
