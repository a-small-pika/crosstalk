//! Compact local events for throughput analysis. No command text or environment.
use crate::repo::Repo;
use std::io::Write;
thread_local! {
    static START: std::cell::Cell<std::time::Instant> = std::cell::Cell::new(std::time::Instant::now());
}
pub fn begin_wire() {
    START.set(std::time::Instant::now());
}
pub fn elapsed() -> u64 {
    START.get().elapsed().as_millis() as u64
}

pub fn emit(repo: &Repo, event: &str, mut data: serde_json::Value) {
    data["event"] = event.into();
    data["time"] = crate::repo::now_unix().into();
    data["pid"] = std::process::id().into();
    let Ok(_lock) = crate::slots::acquire_quiet(repo, ".metrics") else { return };
    let path = repo.state.join("metrics.jsonl");
    if std::fs::metadata(&path).is_ok_and(|m| m.len() > 4 << 20) {
        let _ = std::fs::rename(&path, repo.state.join("metrics.previous.jsonl"));
    }
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(f, "{data}");
    }
}

// Jobs and phases are read independently so pre-upgrade rows remain usable.
fn percentile(mut data: Vec<u64>, p: usize) -> Option<u64> {
    data.sort_unstable();
    data.get((data.len() * p).div_ceil(100).saturating_sub(1)).copied()
}
pub fn report(repo: &Repo, replay: bool) -> serde_json::Value {
    use serde_json::json;
    let past = crate::slots::history(repo);
    let jobs: Vec<_> = past.iter().filter(|j| j.slot.is_some()).collect();
    let events: Vec<serde_json::Value> = ["metrics.previous.jsonl", "metrics.jsonl"]
        .into_iter()
        .filter_map(|n| std::fs::read_to_string(repo.state.join(n)).ok())
        .flat_map(|s| s.lines().filter_map(|l| serde_json::from_str(l).ok()).collect::<Vec<_>>())
        .collect();
    let mut groups = std::collections::BTreeMap::<String, Vec<u64>>::new();
    let mut stages = std::collections::BTreeMap::<String, Vec<u64>>::new();
    let mut estimated = 0;
    let mut close = 0;
    let mut clean = 0;
    let mut dirty = 0;
    let mut savings = 0u64;
    let mut cold = std::collections::HashMap::new();
    for j in &jobs {
        if let Some(wait) = j.waited {
            groups
                .entry(if j.exclusive { "exclusive".into() } else { format!("{:?}", j.class).to_lowercase() })
                .or_default()
                .push(wait);
        }
        if let Some(s) = j.said {
            estimated += 1;
            if s.abs_diff(j.seconds) <= 10.max(j.seconds / 4) {
                close += 1
            }
        }
        if let Some(key) = j.affinity.as_ref().filter(|_| j.code == 0) {
            if !j.reused {
                cold.insert(key, j.seconds);
            } else if let Some(t) = cold.get(key) {
                savings += t.saturating_sub(j.seconds);
            }
        }
    }
    let mut wait_errors = Vec::new();
    let mut sampled_idle = 0;
    let mut backfills = 0;
    let mut looks = std::collections::BTreeMap::<String, u64>::new();
    let mut last = std::collections::HashMap::new();
    for e in &events {
        match e["event"].as_str() {
            Some("wire") => {
                let now = e["elapsed_ms"].as_u64().unwrap_or_default();
                let id = (e["pid"].as_u64(), e["wire"].as_str());
                let stage = e["stage"].as_str().unwrap_or_default();
                if let Some((prev, t)) = last.insert(id, (stage, now)) {
                    stages.entry(String::from(prev)).or_default().push(now.saturating_sub(t));
                }
                if stage == "ready" {
                    stages.entry("total".into()).or_default().push(now);
                }
            }
            Some("exclusive") => match e["contaminated"].as_bool() {
                Some(true) => dirty += 1,
                Some(false) => clean += 1,
                None => {}
            },
            Some("look") => *looks.entry(e["at"].as_str().unwrap_or_default().to_string()).or_default() += 1,
            Some("decision") => {
                if let (Some(estimate), Some(wait)) = (e["eta"].as_u64(), e["wait"].as_u64()) {
                    wait_errors.push(estimate.abs_diff(wait));
                }
                sampled_idle += e["idle_slot_ms"].as_u64().unwrap_or_default();
                if e["backfill"] == true {
                    backfills += 1
                }
            }
            _ => {}
        }
    }
    let summary = |m: std::collections::BTreeMap<String, Vec<u64>>| {
        m.into_iter()
            .map(|(k, v)| (k, json!({"samples":v.len(),"median":percentile(v.clone(),50),"p95":percentile(v,95)})))
            .collect::<serde_json::Map<String, _>>()
    };
    let records = crate::checks::records(repo);
    let phases: Vec<_> = records.iter().filter_map(|r| r.phases).collect();
    let mut r = json!({
        "builds":jobs.len(),"exclusive":jobs.iter().filter(|j|j.exclusive).count(),"wait_seconds":summary(groups),
        "wire_ms":summary(stages),"backfills":backfills,"sampled_idle_slot_ms":sampled_idle,
        "queue_looks":looks,
        "benchmark_samples":{"clean":clean,"contaminated":dirty},
        "runtime_estimates":{"within_25_percent_or_10s":close,"samples":estimated},
        "wait_prediction":{"samples":wait_errors.len(),"median_absolute_error_seconds":percentile(wait_errors.clone(),50),"p95_absolute_error_seconds":percentile(wait_errors,95)},
        "resources":{"peak_job_bytes_p95":percentile(jobs.iter().map(|j|j.peak_bytes).filter(|n|*n>0).collect(),95),
            "job_cpu_ms_p95":percentile(jobs.iter().map(|j|j.cpu_ms).filter(|n|*n>0).collect(),95),
            "job_io_bytes_p95":percentile(jobs.iter().map(|j|j.io_bytes).filter(|n|*n>0).collect(),95)},
        "warm":{"predicted_reuse":jobs.iter().filter(|j|j.reused).count(),"estimated_seconds_saved":savings},
        "landed_last_hour":records.iter().filter(|r|r.state=="landed" && crate::repo::now_unix().saturating_sub(r.when_unix)<=3600).count(),
        "plug_phase_ms":{"samples":phases.len(),"queue":phases.iter().map(|p|p.queue_ms).sum::<u64>(),"prep":phases.iter().map(|p|p.preparation_ms).sum::<u64>(),"slots":phases.iter().map(|p|p.slot_wait_ms).sum::<u64>(),"checks":phases.iter().map(|p|p.checks_ms).sum::<u64>(),"save":phases.iter().map(|p|p.save_ms).sum::<u64>(),"median_save":percentile(phases.iter().filter(|p|p.saved_files+p.saved_unchanged>0).map(|p|p.save_ms).collect(),50),"landing":phases.iter().map(|p|p.landing_ms).sum::<u64>()}
    });
    if replay {
        r["replay"] = crate::slots::replay(&past);
    }
    r
}
