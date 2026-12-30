//! Record and compare performance baselines.
//!
//! Criterion already saves results under `<target>/criterion/`, but `/target` is
//! gitignored: `cargo clean` deletes them, they cannot be reviewed in a pull
//! request, and they are not portable between checkouts. So the numbers worth
//! keeping are copied into a checked-in baseline that also records **what they
//! were measured on** — because a benchmark number without its machine, its
//! corpus revision and its dependency versions is not comparable to anything,
//! including a rerun of itself.
//!
//! Two modes:
//!
//! ```text
//! cargo run --release -p zpdf-benches --bin baseline -- --record [--since <unix>]
//! cargo run --release -p zpdf-benches --bin baseline -- --compare [--threshold 5.0] [--since <unix>] [--allow-missing]
//! ```
//!
//! `--record` reads criterion's estimates and writes
//! `crates/zpdf-benches/baseline/baseline.json`. `--compare` reads the current
//! results, prints a per-case delta table, and **exits non-zero** when a case
//! regresses by more than `--threshold` percent (default 5) or when baseline
//! cases were not measured (unless `--allow-missing` is passed).
//!
//! Deliberately not a CI gate on wall-clock: see `tests/perf_gate.rs` and
//! `.github/workflows/bench.yml` for what CI can honestly assert. Wall-clock on
//! a shared runner is noise, and a gate that cries wolf gets ignored — which is
//! worse than no gate.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::Value;
use zpdf_benches::manifest::sha256_file;

/// Bump when the baseline's meaning changes (a new field, a renamed case), so an
/// older file is rejected rather than silently misread.
const SCHEMA: u32 = 1;

const DEFAULT_THRESHOLD_PCT: f64 = 5.0;

/// Known `zpdf-benches` bench target names (matching `[[bench]]` in
/// `Cargo.toml`). Compiled binaries appear under
/// `<target>/release/deps/<target>-<hash>[.exe]`.
const BENCH_TARGETS: &[&str] = &[
    "stages",
    "backend",
    "batch",
    "fonts",
    "font_fallback",
    "font_gpu",
    "longform",
    "tiling_pattern",
    "shading_dpi",
    "jpx_decode",
    "jbig2_generic",
];

/// Mapping from Criterion top-level group prefix (after Criterion's `/` -> `_`
/// sanitisation) to the owning `[[bench]]` target name in `Cargo.toml`.
///
/// A case's top-level directory matches a prefix when it equals the prefix or
/// starts with `<prefix>_`.
const GROUP_TO_BENCH_TARGET: &[(&str, &str)] = &[
    ("stages", "stages"),
    ("backend", "backend"),
    ("batch", "batch"),
    ("fonts", "fonts"),
    ("font_cmaps", "fonts"),
    ("font_coverage", "fonts"),
    ("font_provider", "fonts"),
    ("font_fallback", "font_fallback"),
    ("font_packs", "font_fallback"),
    ("font_writer_fallback", "font_fallback"),
    ("font_gpu", "font_gpu"),
    ("longform", "longform"),
    ("tiling_pattern", "tiling_pattern"),
    ("shading_dpi", "shading_dpi"),
    ("jpx_decode", "jpx_decode"),
    ("jbig2_generic", "jbig2_generic"),
];

#[derive(Debug, Clone, PartialEq)]
enum Mode {
    Help,
    Record,
    Compare,
}

#[derive(Debug, Clone, PartialEq)]
struct CliOptions {
    mode: Mode,
    threshold_pct: f64,
    since_unix: Option<u64>,
    allow_missing: bool,
}

fn parse_args(args: &[String]) -> Result<CliOptions, String> {
    let mut help = false;
    let mut do_record = false;
    let mut do_compare = false;
    let mut threshold_pct = DEFAULT_THRESHOLD_PCT;
    let mut since_unix: Option<u64> = None;
    let mut allow_missing = false;

    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        if arg == "--help" || arg == "-h" {
            help = true;
        } else if arg == "--record" {
            do_record = true;
        } else if arg == "--compare" {
            do_compare = true;
        } else if arg == "--allow-missing" {
            allow_missing = true;
        } else if arg == "--threshold" {
            let raw = args
                .get(i + 1)
                .ok_or_else(|| "--threshold requires a numeric percentage value".to_string())?;
            threshold_pct = parse_threshold(raw)?;
            i += 1;
        } else if let Some(raw) = arg.strip_prefix("--threshold=") {
            threshold_pct = parse_threshold(raw)?;
        } else if arg == "--since" {
            let raw = args
                .get(i + 1)
                .ok_or_else(|| "--since requires a Unix timestamp in seconds".to_string())?;
            since_unix = Some(parse_since(raw)?);
            i += 1;
        } else if let Some(raw) = arg.strip_prefix("--since=") {
            since_unix = Some(parse_since(raw)?);
        } else {
            return Err(format!("unknown argument {arg:?} (pass --help for usage)"));
        }
        i += 1;
    }

    if help {
        return Ok(CliOptions {
            mode: Mode::Help,
            threshold_pct,
            since_unix,
            allow_missing,
        });
    }
    if do_record && do_compare {
        return Err("cannot pass both --record and --compare".to_string());
    }
    let mode = if do_record {
        Mode::Record
    } else if do_compare {
        Mode::Compare
    } else {
        Mode::Help
    };

    Ok(CliOptions {
        mode,
        threshold_pct,
        since_unix,
        allow_missing,
    })
}

fn parse_threshold(raw: &str) -> Result<f64, String> {
    let val = raw.parse::<f64>().map_err(|_| {
        format!("invalid --threshold {raw:?}: expected a finite non-negative percentage (e.g. 5.0)")
    })?;
    if !val.is_finite() || val < 0.0 {
        return Err(format!(
            "invalid --threshold {raw:?}: expected a finite non-negative percentage (e.g. 5.0)"
        ));
    }
    Ok(val)
}

fn parse_since(raw: &str) -> Result<u64, String> {
    raw.parse::<u64>()
        .map_err(|_| format!("invalid --since {raw:?}: expected a Unix timestamp in seconds"))
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let opts = match parse_args(&args) {
        Ok(opts) => opts,
        Err(e) => {
            eprintln!("baseline: {e}");
            std::process::exit(2);
        }
    };

    if opts.mode == Mode::Help {
        println!(
            "baseline — record or compare zpdf performance baselines\n\n\
             USAGE:\n  \
             baseline --record [--since <unix_secs>]\n  \
             baseline --compare [--threshold 5.0] [--since <unix_secs>] [--allow-missing]\n\n\
             Options:\n  \
             --threshold <pct>   regression threshold percent (default 5.0)\n  \
             --since <unix>      reject/skip estimates older than this Unix timestamp\n  \
             --allow-missing     do not fail --compare when baseline cases were not measured\n\n\
             Run the benches first (release profile, so the numbers exist):\n  \
             cargo bench -p zpdf-benches --features gpu-render \\\n    \
             --bench stages --bench backend --bench batch\n\n\
             Environment:\n  \
             CARGO_TARGET_DIR    honoured when locating <target>/criterion/ and bench binaries\n\n\
             Files:\n  \
             <target>/criterion/...            criterion's raw results (gitignored)\n  \
             crates/zpdf-benches/baseline/     the checked-in baseline (reviewable)\n"
        );
        return;
    }

    let root = workspace_root();
    let target_dir = resolve_target_dir(&root, std::env::var_os("CARGO_TARGET_DIR").as_deref());
    let result = match opts.mode {
        Mode::Record => record(&root, &target_dir, opts.since_unix),
        Mode::Compare => compare(
            &root,
            &target_dir,
            opts.threshold_pct,
            opts.since_unix,
            opts.allow_missing,
        ),
        Mode::Help => Ok(()),
    };
    if let Err(e) = result {
        eprintln!("baseline: {e}");
        std::process::exit(1);
    }
}

fn resolve_target_dir(root: &Path, cargo_target_dir: Option<&OsStr>) -> PathBuf {
    match cargo_target_dir {
        Some(raw) if !raw.is_empty() => {
            let p = PathBuf::from(raw);
            if p.is_absolute() {
                p
            } else {
                root.join(p)
            }
        }
        _ => root.join("target"),
    }
}

#[derive(Debug, Clone)]
struct Case {
    median_ns: f64,
    mean_ns: f64,
}

#[derive(Debug, Clone, Default)]
struct CollectedCases {
    fresh: BTreeMap<String, Case>,
    stale: Vec<String>,
}

/// Where a measurement came from. Compared between runs, and *reported* rather
/// than enforced: a different machine legitimately produces different numbers,
/// and a hard failure would only train people to skip the check.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Environment {
    cpu: String,
    cores: usize,
    os: String,
    arch: String,
    git_commit: String,
    dirty_tree: Option<bool>,
    corpus_manifest_sha256: String,
    corpus_entries: usize,
}

fn capture_environment(root: &Path) -> Environment {
    let manifest = root.join("crates/zpdf-benches/corpus-manifest.tsv");
    let (sha, entries) = match std::fs::read_to_string(&manifest) {
        Ok(text) => (
            sha256_file(&manifest).unwrap_or_else(|_| "unreadable".into()),
            text.lines()
                .filter(|l| !l.trim_start().starts_with('#') && !l.trim().is_empty())
                .count(),
        ),
        Err(_) => ("missing".into(), 0),
    };
    Environment {
        cpu: cpu_name(),
        cores: std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(0),
        os: std::env::consts::OS.to_string(),
        arch: std::env::consts::ARCH.to_string(),
        git_commit: git_commit(root),
        dirty_tree: git_dirty_tree(root),
        corpus_manifest_sha256: sha,
        corpus_entries: entries,
    }
}

/// CPU identity without pulling in a platform crate: `PROCESSOR_IDENTIFIER` on
/// Windows, the `model name` line on Linux, `unknown` elsewhere.
fn cpu_name() -> String {
    if let Ok(id) = std::env::var("PROCESSOR_IDENTIFIER") {
        if !id.trim().is_empty() {
            return id.trim().to_string();
        }
    }
    if let Ok(text) = std::fs::read_to_string("/proc/cpuinfo") {
        for line in text.lines() {
            if let Some(rest) = line.strip_prefix("model name") {
                if let Some((_, value)) = rest.split_once(':') {
                    return value.trim().to_string();
                }
            }
        }
    }
    "unknown".to_string()
}

fn git_commit(root: &Path) -> String {
    std::process::Command::new("git")
        .arg("-C")
        .arg(root)
        .arg("rev-parse")
        .arg("HEAD")
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_else(|| "unknown".into())
}

fn git_dirty_tree(root: &Path) -> Option<bool> {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(root)
        .arg("status")
        .arg("--porcelain")
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    Some(!output.stdout.is_empty())
}

/// Map a Criterion case id (relative to `<target>/criterion/`, e.g.
/// `stages_interpret/test8-text@96` or `font_cmaps_lookup_...`) to its owning
/// `[[bench]]` target name, or `None` if the group is not recognised.
fn bench_target_for_case(case_id: &str) -> Option<&'static str> {
    let group = case_id.split('/').next().unwrap_or(case_id);
    for &(prefix, target) in GROUP_TO_BENCH_TARGET {
        if group == prefix
            || group
                .strip_prefix(prefix)
                .is_some_and(|rest| rest.starts_with('_'))
        {
            return Some(target);
        }
    }
    None
}

/// Find the newest modification time per compiled `zpdf-benches` target in
/// `<target>/release/deps/`. Estimates written earlier than their own rebuilt
/// bench binary are stale, while sequential single-bench runs (e.g.
/// `cargo bench --bench stages && cargo bench --bench backend`) do not
/// invalidate each other.
fn bench_binary_mtimes(target_dir: &Path) -> BTreeMap<&'static str, SystemTime> {
    let mut mtimes: BTreeMap<&'static str, SystemTime> = BTreeMap::new();
    let deps_dir = target_dir.join("release/deps");
    let Ok(rd) = std::fs::read_dir(&deps_dir) else {
        return mtimes;
    };
    for entry in rd.flatten() {
        let path = entry.path();
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let ext = path.extension().and_then(|e| e.to_str());
        if ext.is_some() && ext != Some("exe") {
            continue;
        }
        let Some(&target) = BENCH_TARGETS.iter().find(|&&t| {
            name.strip_prefix(t)
                .is_some_and(|rest| rest.starts_with('-'))
        }) else {
            continue;
        };
        if let Ok(mtime) = meta.modified() {
            mtimes
                .entry(target)
                .and_modify(|prev| *prev = (*prev).max(mtime))
                .or_insert(mtime);
        }
    }
    mtimes
}

#[derive(Debug, Clone, Default)]
struct FreshnessCutoffs {
    since: Option<SystemTime>,
    per_target: BTreeMap<&'static str, SystemTime>,
    fallback_newest: Option<SystemTime>,
}

impl FreshnessCutoffs {
    fn from_target_dir(target_dir: &Path, since_unix: Option<u64>) -> Self {
        let since = since_unix.map(|secs| UNIX_EPOCH + Duration::from_secs(secs));
        let per_target = bench_binary_mtimes(target_dir);
        let fallback_newest = per_target.values().copied().max();
        Self {
            since,
            per_target,
            fallback_newest,
        }
    }

    /// Effective minimum mtime for `case_id`:
    /// - For a known bench target, `max(--since, owning_bench_binary_mtime)`.
    /// - For an unrecognised group, fall back to `max(--since, newest_bench_binary_mtime)`
    ///   so future unmapped benches still get staleness protection.
    fn cutoff_for(&self, case_id: &str) -> Option<SystemTime> {
        let bench_mtime = match bench_target_for_case(case_id) {
            Some(target) => self.per_target.get(target).copied(),
            None => self.fallback_newest,
        };
        match (self.since, bench_mtime) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (a, b) => a.or(b),
        }
    }
}

/// Collect every `*/new/estimates.json` under criterion's output directory,
/// skipping estimates whose mtime precedes their effective freshness cutoff.
fn collect_cases(target_dir: &Path, cutoffs: &FreshnessCutoffs) -> Result<CollectedCases, String> {
    let dir = target_dir.join("criterion");
    if !dir.is_dir() {
        return Err(format!(
            "{} not found — run the benches first:\n  cargo bench -p zpdf-benches \
             --features gpu-render --bench stages --bench backend --bench batch",
            dir.display()
        ));
    }
    let mut out = CollectedCases::default();
    walk_estimates(&dir, &dir, cutoffs, &mut out)?;
    out.stale.sort();
    if out.fresh.is_empty() && !out.stale.is_empty() {
        return Err(format!(
            "all {} criterion result(s) under {} are stale (older than cutoff) — re-run the benches",
            out.stale.len(),
            dir.display()
        ));
    }
    if out.fresh.is_empty() {
        return Err(format!(
            "no criterion results under {} — run the benches first",
            dir.display()
        ));
    }
    Ok(out)
}

fn walk_estimates(
    dir: &Path,
    base: &Path,
    cutoffs: &FreshnessCutoffs,
    out: &mut CollectedCases,
) -> Result<(), String> {
    let rd = std::fs::read_dir(dir).map_err(|e| format!("read_dir {}: {e}", dir.display()))?;
    for item in rd {
        let item = item.map_err(|e| format!("read_dir {}: {e}", dir.display()))?;
        let path = item.path();
        if path.is_dir() {
            walk_estimates(&path, base, cutoffs, out)?;
            continue;
        }
        if path.file_name().and_then(|n| n.to_str()) != Some("estimates.json") {
            continue;
        }
        // `.../<case>/new/estimates.json` — only the `new` (latest) run.
        if path
            .parent()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
            != Some("new")
        {
            continue;
        }
        let Some(case_dir) = path.parent().and_then(|p| p.parent()) else {
            continue;
        };
        let Ok(rel) = case_dir.strip_prefix(base) else {
            continue;
        };
        // Criterion sanitises `/` in a benchmark id to `_` when it builds the
        // result directory names, so an id reads `stages_interpret/test8-text@96`
        // here where the report shows `stages/interpret/test8-text@96`. Stable
        // either way — comparisons match on the same spelling — but do not be
        // surprised by the leading underscore form.
        let id = rel.to_string_lossy().replace('\\', "/");

        if let Some(cutoff) = cutoffs.cutoff_for(&id) {
            let mtime = std::fs::metadata(&path)
                .and_then(|m| m.modified())
                .map_err(|e| format!("stat {}: {e}", path.display()))?;
            if mtime < cutoff {
                out.stale.push(id);
                continue;
            }
        }

        let text =
            std::fs::read_to_string(&path).map_err(|e| format!("read {}: {e}", path.display()))?;
        let v: Value =
            serde_json::from_str(&text).map_err(|e| format!("parse {}: {e}", path.display()))?;
        let Some(median) = v["median"]["point_estimate"].as_f64() else {
            continue;
        };
        let mean = v["mean"]["point_estimate"].as_f64().unwrap_or(f64::NAN);
        out.fresh.insert(
            id,
            Case {
                median_ns: median,
                mean_ns: mean,
            },
        );
    }
    Ok(())
}

fn record(root: &Path, target_dir: &Path, since_unix: Option<u64>) -> Result<(), String> {
    let cutoffs = FreshnessCutoffs::from_target_dir(target_dir, since_unix);
    let collected = collect_cases(target_dir, &cutoffs)?;
    if !collected.stale.is_empty() {
        return Err(format!(
            "refusing to record baseline: {} stale criterion result(s) are older than cutoff (first: {}) — re-run benches or remove stale results",
            collected.stale.len(),
            collected.stale[0]
        ));
    }
    let cases = collected.fresh;
    let env = capture_environment(root);
    let out_dir = root.join("crates/zpdf-benches/baseline");
    std::fs::create_dir_all(&out_dir).map_err(|e| format!("create {}: {e}", out_dir.display()))?;
    let out = out_dir.join("baseline.json");

    let mut cases_json = serde_json::Map::new();
    for (id, case) in &cases {
        cases_json.insert(
            id.clone(),
            serde_json::json!({
                "median_ns": case.median_ns,
                "mean_ns": case.mean_ns,
            }),
        );
    }
    let doc = serde_json::json!({
        "schema": SCHEMA,
        "recorded_unix": zpdf_core::time::unix_seconds(),
        "environment": {
            "cpu": env.cpu,
            "cores": env.cores,
            "os": env.os,
            "arch": env.arch,
            "git_commit": env.git_commit,
            "dirty_tree": env.dirty_tree,
            "corpus_manifest_sha256": env.corpus_manifest_sha256,
            "corpus_entries": env.corpus_entries,
        },
        "cases": Value::Object(cases_json),
    });
    std::fs::write(
        &out,
        serde_json::to_string_pretty(&doc).map_err(|e| format!("serialize: {e}"))? + "\n",
    )
    .map_err(|e| format!("write {}: {e}", out.display()))?;

    let dirty_label = match env.dirty_tree {
        Some(true) => " (dirty)",
        Some(false) => " (clean)",
        None => "",
    };
    println!(
        "baseline: recorded {} cases to {}\n  cpu: {} ({} cores)\n  git: {}{}\n  corpus: {} entries, manifest {}\n  \
         NOTE: review this diff — it is the record of what counts as 'not a regression'.",
        cases.len(),
        out.display(),
        env.cpu,
        env.cores,
        env.git_commit,
        dirty_label,
        env.corpus_entries,
        &env.corpus_manifest_sha256[..12.min(env.corpus_manifest_sha256.len())],
    );
    Ok(())
}

fn compare(
    root: &Path,
    target_dir: &Path,
    threshold_pct: f64,
    since_unix: Option<u64>,
    allow_missing: bool,
) -> Result<(), String> {
    let baseline_path = root.join("crates/zpdf-benches/baseline/baseline.json");
    let text = std::fs::read_to_string(&baseline_path)
        .map_err(|e| format!("read {}: {e}", baseline_path.display()))?;
    let doc: Value = serde_json::from_str(&text)
        .map_err(|e| format!("parse {}: {e}", baseline_path.display()))?;

    let schema = doc["schema"].as_u64().unwrap_or(0);
    if schema != SCHEMA as u64 {
        return Err(format!(
            "baseline schema {schema} != expected {SCHEMA} — re-record it"
        ));
    }

    let cutoffs = FreshnessCutoffs::from_target_dir(target_dir, since_unix);
    let collected = collect_cases(target_dir, &cutoffs)?;
    let current = collected.fresh;
    let mut baseline_cases: BTreeMap<String, f64> = BTreeMap::new();
    if let Some(map) = doc["cases"].as_object() {
        for (id, case) in map {
            if let Some(median) = case["median_ns"].as_f64() {
                baseline_cases.insert(id.clone(), median);
            }
        }
    }

    // Environment: report differences loudly, but do not fail on them. Comparing
    // across machines is meaningless, so the numbers are shown with the mismatch
    // stated rather than silently believable.
    let base_env = &doc["environment"];
    let cur_env = capture_environment(root);
    let mut mismatches: Vec<String> = Vec::new();
    let mut note_if_diff = |name: &str, base: &str, cur: &str| {
        if base != cur {
            mismatches.push(format!("{name}: baseline {base:?} vs current {cur:?}"));
        }
    };
    note_if_diff("cpu", base_env["cpu"].as_str().unwrap_or("?"), &cur_env.cpu);
    note_if_diff("os", base_env["os"].as_str().unwrap_or("?"), &cur_env.os);
    note_if_diff(
        "arch",
        base_env["arch"].as_str().unwrap_or("?"),
        &cur_env.arch,
    );
    note_if_diff(
        "corpus manifest sha256",
        base_env["corpus_manifest_sha256"].as_str().unwrap_or("?"),
        &cur_env.corpus_manifest_sha256,
    );
    if base_env["cores"].as_u64().unwrap_or(0) as usize != cur_env.cores {
        mismatches.push(format!(
            "cores: baseline {} vs current {}",
            base_env["cores"], cur_env.cores
        ));
    }

    println!(
        "baseline: {} ({})\n  recorded at unix {} on {} ({} cores)\n",
        baseline_path.display(),
        base_env["git_commit"].as_str().unwrap_or("?"),
        doc["recorded_unix"].as_u64().unwrap_or(0),
        base_env["cpu"].as_str().unwrap_or("?"),
        base_env["cores"].as_u64().unwrap_or(0),
    );
    if base_env["dirty_tree"].as_bool() == Some(true) {
        println!("  NOTE: baseline was recorded from a dirty working tree.");
    }
    if cur_env.dirty_tree == Some(true) {
        println!("  NOTE: current working tree is dirty.");
    }
    if !collected.stale.is_empty() {
        println!(
            "  NOTE: skipped {} stale criterion result(s) older than cutoff.",
            collected.stale.len()
        );
    }
    if !mismatches.is_empty() {
        println!("  !! ENVIRONMENT MISMATCH — deltas below are not comparable:");
        for m in &mismatches {
            println!("     {m}");
        }
        println!();
    }

    struct Row {
        id: String,
        base: f64,
        cur: f64,
        delta_pct: f64,
    }
    let mut rows: Vec<Row> = Vec::new();
    let mut missing: Vec<&String> = Vec::new();
    for (id, base) in &baseline_cases {
        match current.get(id) {
            Some(case) if *base > 0.0 => rows.push(Row {
                id: id.clone(),
                base: *base,
                cur: case.median_ns,
                delta_pct: (case.median_ns - base) / base * 100.0,
            }),
            Some(_) => {}
            None => missing.push(id),
        }
    }
    let new_cases: Vec<&String> = current
        .keys()
        .filter(|id| !baseline_cases.contains_key(*id))
        .collect();

    rows.sort_by(|a, b| b.delta_pct.partial_cmp(&a.delta_pct).unwrap());

    println!(
        "{:<44} {:>12} {:>12} {:>9}",
        "case (median)", "baseline", "current", "delta"
    );
    for r in &rows {
        let mark = if r.delta_pct > threshold_pct {
            "  REGRESSION"
        } else if r.delta_pct < -threshold_pct {
            "  faster"
        } else {
            ""
        };
        println!(
            "{:<44} {:>10.2}ms {:>10.2}ms {:>8.1}%{}",
            truncate(&r.id, 44),
            r.base / 1e6,
            r.cur / 1e6,
            r.delta_pct,
            mark
        );
    }

    if !missing.is_empty() {
        println!(
            "\n{} case(s) in the baseline were not measured this run:",
            missing.len()
        );
        for id in &missing {
            println!("  {id}");
        }
    }
    if !new_cases.is_empty() {
        println!("\n{} new case(s) not in the baseline:", new_cases.len());
        for id in &new_cases {
            println!("  {id}");
        }
    }

    let regressions: Vec<&Row> = rows
        .iter()
        .filter(|r| r.delta_pct > threshold_pct)
        .collect();
    if !regressions.is_empty() {
        println!(
            "\n{} case(s) regressed by more than {threshold_pct:.1}%:",
            regressions.len()
        );
        for r in &regressions {
            println!(
                "  {} +{:.1}% ({:.2}ms -> {:.2}ms)",
                r.id,
                r.delta_pct,
                r.base / 1e6,
                r.cur / 1e6
            );
        }
        if !mismatches.is_empty() {
            println!(
                "\nNOTE: the environment differs from the baseline, so these may be machine \
                 differences rather than code changes. Re-record on this machine to set a new \
                 reference."
            );
        }
        if !missing.is_empty() && !allow_missing {
            return Err(format!(
                "{} case(s) regressed and {} baseline case(s) were not measured (pass --allow-missing to compare a subset)",
                regressions.len(),
                missing.len()
            ));
        }
        return Err(format!("{} case(s) regressed", regressions.len()));
    }

    if !missing.is_empty() && !allow_missing {
        return Err(format!(
            "{} baseline case(s) were not measured this run (pass --allow-missing to compare a subset)",
            missing.len()
        ));
    }

    println!(
        "\nno case regressed by more than {threshold_pct:.1}% ({} compared)",
        rows.len()
    );
    Ok(())
}

/// Truncate to `max` **characters** (not bytes).
///
/// Case ids contain non-ASCII (`testpdf-科幻电影中的AI伦理冲突-image`), so byte
/// slicing panics on a char boundary — which it did, in the first version of this
/// tool.
fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let tail: String = s.chars().skip(s.chars().count() - (max - 3)).collect();
    format!("...{tail}")
}

fn workspace_root() -> PathBuf {
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    manifest
        .parent()
        .and_then(|p| p.parent())
        .map(|p| p.to_path_buf())
        .unwrap_or(manifest)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temp_workspace(name: &str) -> PathBuf {
        let id = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "zpdf-baseline-test-{name}-{}-{id}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp workspace");
        dir
    }

    fn write_estimate(target_dir: &Path, case_id: &str, median_ns: f64, mtime: SystemTime) {
        let est_path = target_dir
            .join("criterion")
            .join(case_id)
            .join("new")
            .join("estimates.json");
        std::fs::create_dir_all(est_path.parent().unwrap()).expect("create estimate dir");
        let payload = serde_json::json!({
            "median": { "point_estimate": median_ns },
            "mean": { "point_estimate": median_ns },
        });
        std::fs::write(&est_path, payload.to_string()).expect("write estimate");
        std::fs::File::options()
            .write(true)
            .open(&est_path)
            .expect("open estimate")
            .set_modified(mtime)
            .expect("set estimate mtime");
    }

    fn write_baseline(root: &Path, cases: &[(&str, f64)]) {
        let path = root.join("crates/zpdf-benches/baseline/baseline.json");
        std::fs::create_dir_all(path.parent().unwrap()).expect("create baseline dir");
        let mut map = serde_json::Map::new();
        for (id, ns) in cases {
            map.insert(
                (*id).to_string(),
                serde_json::json!({ "median_ns": ns, "mean_ns": ns }),
            );
        }
        let doc = serde_json::json!({
            "schema": SCHEMA,
            "recorded_unix": 1_700_000_000u64,
            "environment": {
                "cpu": "test-cpu",
                "cores": 4,
                "os": std::env::consts::OS,
                "arch": std::env::consts::ARCH,
                "git_commit": "0000000",
                "dirty_tree": false,
                "corpus_manifest_sha256": "missing",
                "corpus_entries": 0,
            },
            "cases": Value::Object(map),
        });
        std::fs::write(path, doc.to_string()).expect("write baseline");
    }

    fn s(items: &[&str]) -> Vec<String> {
        items.iter().map(|v| (*v).to_string()).collect()
    }

    #[test]
    fn parse_args_rejects_invalid_threshold_and_since() {
        assert!(parse_args(&s(&["--compare", "--threshold", "1%"])).is_err());
        assert!(parse_args(&s(&["--compare", "--threshold=abc"])).is_err());
        assert!(parse_args(&s(&["--compare", "--threshold", "-1"])).is_err());
        assert!(parse_args(&s(&["--compare", "--threshold", "NaN"])).is_err());
        assert!(parse_args(&s(&["--compare", "--threshold"])).is_err());
        assert!(parse_args(&s(&["--compare", "--since", "yesterday"])).is_err());
        assert!(parse_args(&s(&["--compare", "--since"])).is_err());
        assert!(parse_args(&s(&["--record", "--compare"])).is_err());
        assert!(parse_args(&s(&["--compare", "--unknown"])).is_err());

        let parsed = parse_args(&s(&[
            "--compare",
            "--threshold=2.5",
            "--since",
            "1700000000",
            "--allow-missing",
        ]))
        .expect("valid flags");
        assert_eq!(parsed.mode, Mode::Compare);
        assert_eq!(parsed.threshold_pct, 2.5);
        assert_eq!(parsed.since_unix, Some(1_700_000_000));
        assert!(parsed.allow_missing);
    }

    #[test]
    fn resolve_target_dir_honours_cargo_target_dir() {
        let root = Path::new("/tmp/fake-workspace");
        assert_eq!(resolve_target_dir(root, None), root.join("target"));
        assert_eq!(
            resolve_target_dir(root, Some(OsStr::new(""))),
            root.join("target")
        );
        assert_eq!(
            resolve_target_dir(root, Some(OsStr::new("custom-target"))),
            root.join("custom-target")
        );
        assert_eq!(
            resolve_target_dir(root, Some(OsStr::new("/var/cache/cargo-target"))),
            PathBuf::from("/var/cache/cargo-target")
        );
    }

    #[test]
    fn stale_estimates_rejected_by_since_and_bench_binary_mtime() {
        let root = temp_workspace("stale");
        let target_dir = root.join("custom-target");
        let old_ts = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let newer_ts = UNIX_EPOCH + Duration::from_secs(1_700_001_000);

        write_baseline(&root, &[("stages_parse/case1", 10_000_000.0)]);
        write_estimate(&target_dir, "stages_parse/case1", 10_000_000.0, old_ts);

        // Older than --since fails both record and compare.
        let rec_err = record(&root, &target_dir, Some(1_700_000_500)).unwrap_err();
        assert!(rec_err.contains("stale"), "unexpected error: {rec_err}");
        let cmp_err = compare(&root, &target_dir, 5.0, Some(1_700_000_500), false).unwrap_err();
        assert!(cmp_err.contains("stale"), "unexpected error: {cmp_err}");

        // Older than a newer bench binary under <target>/release/deps/ also fails.
        let bench_bin = target_dir.join("release/deps/stages-deadbeef");
        std::fs::create_dir_all(bench_bin.parent().unwrap()).unwrap();
        std::fs::write(&bench_bin, b"binary").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&bench_bin)
            .unwrap()
            .set_modified(newer_ts)
            .unwrap();
        let bin_err = compare(&root, &target_dir, 5.0, None, false).unwrap_err();
        assert!(bin_err.contains("stale"), "unexpected error: {bin_err}");

        // Fresh estimate newer than the bench binary succeeds.
        write_estimate(
            &target_dir,
            "stages_parse/case1",
            10_100_000.0,
            newer_ts + Duration::from_secs(10),
        );
        compare(&root, &target_dir, 5.0, Some(1_700_000_500), false).expect("fresh compare");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn missing_baseline_cases_fail_unless_allow_missing_is_set() {
        let root = temp_workspace("missing");
        let target_dir = root.join("target");
        let ts = UNIX_EPOCH + Duration::from_secs(1_800_000_000);

        write_baseline(
            &root,
            &[
                ("stages_parse/case1", 10_000_000.0),
                ("stages_parse/case2", 20_000_000.0),
            ],
        );
        // Only case1 measured; case2 is missing.
        write_estimate(&target_dir, "stages_parse/case1", 10_000_000.0, ts);

        let err = compare(&root, &target_dir, 5.0, None, false).unwrap_err();
        assert!(
            err.contains("not measured") && err.contains("--allow-missing"),
            "unexpected error: {err}"
        );

        // Explicit --allow-missing succeeds when measured cases did not regress.
        compare(&root, &target_dir, 5.0, None, true).expect("allow-missing compare");

        // Regression still fails even when --allow-missing is set.
        write_estimate(&target_dir, "stages_parse/case1", 12_000_000.0, ts);
        let reg_err = compare(&root, &target_dir, 5.0, None, true).unwrap_err();
        assert!(reg_err.contains("regressed"), "unexpected error: {reg_err}");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn record_writes_dirty_tree_metadata_and_respects_custom_target_dir() {
        let root = temp_workspace("record");
        let target_dir = root.join("alt-target");
        let ts = UNIX_EPOCH + Duration::from_secs(1_800_000_000);

        write_estimate(&target_dir, "stages_parse/case1", 10_000_000.0, ts);
        record(&root, &target_dir, Some(1_799_999_999)).expect("record baseline");

        let written =
            std::fs::read_to_string(root.join("crates/zpdf-benches/baseline/baseline.json"))
                .expect("read recorded baseline");
        let doc: Value = serde_json::from_str(&written).expect("parse recorded baseline");
        assert!(
            doc["environment"].get("dirty_tree").is_some(),
            "dirty_tree field must be recorded in baseline environment"
        );
        assert!(doc["cases"].get("stages_parse/case1").is_some());

        let _ = std::fs::remove_dir_all(&root);
    }

    fn write_bench_binary(target_dir: &Path, filename: &str, mtime: SystemTime) {
        let bench_bin = target_dir.join("release/deps").join(filename);
        std::fs::create_dir_all(bench_bin.parent().unwrap()).expect("create deps dir");
        std::fs::write(&bench_bin, b"binary").expect("write bench binary");
        std::fs::File::options()
            .write(true)
            .open(&bench_bin)
            .expect("open bench binary")
            .set_modified(mtime)
            .expect("set bench binary mtime");
    }

    #[test]
    fn bench_target_for_case_maps_all_known_groups_and_rejects_unknown() {
        for &(_, target) in GROUP_TO_BENCH_TARGET {
            assert!(
                BENCH_TARGETS.contains(&target),
                "mapped target {target:?} missing from BENCH_TARGETS"
            );
        }

        let expected = [
            ("stages_parse/test1-text@96", Some("stages")),
            ("stages_total/test1-text@150", Some("stages")),
            ("backend_cpu_fresh/test1-text", Some("backend")),
            ("backend_gpu_submit_only/test1-text", Some("backend")),
            ("batch_sequential/10_pages", Some("batch")),
            ("batch_parallel/4", Some("batch")),
            ("fonts_load/truetype", Some("fonts")),
            ("fonts_pipeline/extract/latin", Some("fonts")),
            ("font_cmaps_lookup_identity", Some("fonts")),
            ("font_coverage_resolve/cold_hit", Some("fonts")),
            ("font_provider_registration/cold", Some("fonts")),
            (
                "font_fallback_pipeline/document_cold",
                Some("font_fallback"),
            ),
            ("font_packs_decode/zlib_cold", Some("font_fallback")),
            ("font_writer_fallback/mixed_64", Some("font_fallback")),
            ("font_gpu_render_readback/latin", Some("font_gpu")),
            ("tiling_pattern_30k_tiles/interpret", Some("tiling_pattern")),
            ("shading_dpi/thumbnail_18dpi_dpi_aware", Some("shading_dpi")),
            ("jpx_decode_72dpi/full_resolution", Some("jpx_decode")),
            ("jbig2_generic/sparse_2550x3300_t0", Some("jbig2_generic")),
            ("unknown_bench_group/case1", None),
        ];
        for (case_id, target) in expected {
            assert_eq!(
                bench_target_for_case(case_id),
                target,
                "case_id={case_id:?}"
            );
        }
    }

    #[test]
    fn per_bench_binary_freshness_allows_sequential_single_bench_runs() {
        let root = temp_workspace("per-bench-freshness");
        let target_dir = root.join("target");
        let t_stages_bin = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let t_stages_est = t_stages_bin + Duration::from_secs(10);
        // `backend` is compiled and run *after* `stages` finished.
        let t_backend_bin = t_stages_bin + Duration::from_secs(100);
        let t_backend_est = t_backend_bin + Duration::from_secs(10);

        write_bench_binary(&target_dir, "stages-deadbeef", t_stages_bin);
        write_estimate(
            &target_dir,
            "stages_parse/case1",
            10_000_000.0,
            t_stages_est,
        );
        write_bench_binary(&target_dir, "backend-cafebabe", t_backend_bin);
        write_estimate(
            &target_dir,
            "backend_cpu_fresh/case1",
            20_000_000.0,
            t_backend_est,
        );
        write_baseline(
            &root,
            &[
                ("stages_parse/case1", 10_000_000.0),
                ("backend_cpu_fresh/case1", 20_000_000.0),
            ],
        );

        // Both estimates are fresh relative to their own bench binaries.
        compare(&root, &target_dir, 5.0, None, false)
            .expect("sequential runs should both be fresh");
        record(&root, &target_dir, None).expect("record should accept sequential fresh runs");

        // An estimate older than its *own* bench binary is still rejected as stale,
        // while the other bench's fresh estimate remains fresh.
        write_estimate(
            &target_dir,
            "stages_parse/case1",
            10_000_000.0,
            t_stages_bin - Duration::from_secs(5),
        );
        let cutoffs = FreshnessCutoffs::from_target_dir(&target_dir, None);
        let collected = collect_cases(&target_dir, &cutoffs).expect("backend case still fresh");
        assert_eq!(collected.stale, vec!["stages_parse/case1".to_string()]);
        assert!(collected.fresh.contains_key("backend_cpu_fresh/case1"));
        assert!(!collected.fresh.contains_key("stages_parse/case1"));

        let rec_err = record(&root, &target_dir, None).unwrap_err();
        assert!(rec_err.contains("stale"), "unexpected error: {rec_err}");
        let cmp_err = compare(&root, &target_dir, 5.0, None, false).unwrap_err();
        assert!(
            cmp_err.contains("not measured"),
            "stale baseline case should be omitted and fail compare: {cmp_err}"
        );

        // Restore fresh `stages` estimate and verify --since still applies on top
        // of per-bench binary mtimes.
        write_estimate(
            &target_dir,
            "stages_parse/case1",
            10_000_000.0,
            t_stages_est,
        );
        let since_after_stages = 1_700_000_050;
        let since_err = record(&root, &target_dir, Some(since_after_stages)).unwrap_err();
        assert!(
            since_err.contains("stale") && since_err.contains("stages_parse/case1"),
            "unexpected --since error: {since_err}"
        );

        // Unmapped group falls back to the newest bench binary mtime (`backend`).
        write_estimate(
            &target_dir,
            "custom_experiment/case1",
            5_000_000.0,
            t_stages_bin + Duration::from_secs(50),
        );
        let cutoffs = FreshnessCutoffs::from_target_dir(&target_dir, None);
        let collected = collect_cases(&target_dir, &cutoffs).expect("known cases fresh");
        assert_eq!(collected.stale, vec!["custom_experiment/case1".to_string()]);

        write_estimate(
            &target_dir,
            "custom_experiment/case1",
            5_000_000.0,
            t_backend_est,
        );
        let collected = collect_cases(&target_dir, &cutoffs).expect("all cases fresh");
        assert!(collected.stale.is_empty());
        assert!(collected.fresh.contains_key("custom_experiment/case1"));

        let _ = std::fs::remove_dir_all(&root);
    }
}
