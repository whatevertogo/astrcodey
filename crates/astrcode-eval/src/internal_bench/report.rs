//! Benchmark recorder, process CPU/RSS sampling, and interactive HTML report renderer.
//!
//! Adapted from DeepSeek Harness (`deepseek-ai/deepseek-harness`,
//! `benchmarks/support/scaling-report.ts`), licensed under the MIT License
//! (Copyright (c) 2026 DeepSeek).

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::machine_profiles::{MACHINE_PROFILES, match_machine_profile};
use crate::EvalError;

const RESULTS_FILE: &str = "results.jsonl";
const ENVIRONMENT_FILE: &str = "environment.json";
const REPORT_FILE: &str = "report.html";

/// Identity and reader-facing description of one benchmark case.
#[derive(Debug, Clone, Copy)]
pub struct BenchmarkCase {
    pub id: &'static str,
    pub measures: &'static str,
    pub affects: &'static str,
}

/// Timing sample: wall-clock ms plus either measured process CPU ms or declared storage I/O share.
#[derive(Debug, Clone, Copy)]
pub enum TimingSample {
    WithCpu { ms: f64, cpu_ms: f64 },
    WithIoShare { ms: f64, io_share: f64 },
}

impl TimingSample {
    pub fn ms(self) -> f64 {
        match self {
            Self::WithCpu { ms, .. } | Self::WithIoShare { ms, .. } => ms,
        }
    }
}

/// One recorded wall-clock endpoint (wire schema mirrors DSH `TimingRecord`).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TimingRecord {
    pub benchmark: String,
    pub measures: String,
    pub affects: String,
    pub metric: String,
    pub ms: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_ms: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub io_share: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget_ms: Option<u64>,
}

/// One recorded peak memory measurement (wire schema mirrors DSH `MemoryRecord`).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MemoryRecord {
    pub benchmark: String,
    pub measures: String,
    pub affects: String,
    pub metric: String,
    pub mb: f64,
}

/// Tagged union emitted to `results.jsonl` and embedded into `report.html`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum BenchRecord {
    Time(TimingRecord),
    Memory(MemoryRecord),
}

/// Host environment captured alongside benchmark results.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MeasuringEnvironment {
    pub cpu_model: String,
    pub platform: String,
    pub runtime: String,
    pub cores: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub measured_profile: Option<String>,
}

/// Complete report payload written to `report.html`.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BenchReportData {
    pub records: Vec<BenchRecord>,
    pub cpu_model: String,
    pub platform: String,
    pub runtime: String,
    pub cores: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub measured_profile: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub revision: Option<String>,
    pub generated_at: String,
}

/// Collected benchmark run with recorded timings, peak RSS, and budget check summary.
#[derive(Debug, Default)]
pub struct BenchRecorder {
    records: Vec<BenchRecord>,
}

impl BenchRecorder {
    pub fn record_timing(
        &mut self,
        case: BenchmarkCase,
        metric: &str,
        sample: TimingSample,
        budget_ms: Option<u64>,
    ) {
        let (ms, cpu_ms, io_share) = match sample {
            TimingSample::WithCpu { ms, cpu_ms } => (ms, Some(cpu_ms), None),
            TimingSample::WithIoShare { ms, io_share } => {
                (ms, None, Some(io_share.clamp(0.0, 1.0)))
            },
        };
        self.records.push(BenchRecord::Time(TimingRecord {
            benchmark: case.id.to_owned(),
            measures: case.measures.to_owned(),
            affects: case.affects.to_owned(),
            metric: metric.to_owned(),
            ms,
            cpu_ms,
            io_share,
            budget_ms,
        }));
    }

    pub fn record_peak_memory(&mut self, case: BenchmarkCase, metric: &str, mb: f64) {
        self.records.push(BenchRecord::Memory(MemoryRecord {
            benchmark: case.id.to_owned(),
            measures: case.measures.to_owned(),
            affects: case.affects.to_owned(),
            metric: metric.to_owned(),
            mb,
        }));
    }

    pub fn write_jsonl(&self, path: &Path) -> Result<(), EvalError> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|error| {
                EvalError::Setup(format!(
                    "create benchmark jsonl directory {}: {error}",
                    parent.display()
                ))
            })?;
        }
        let mut jsonl = String::new();
        for record in &self.records {
            let line = serde_json::to_string(record)
                .map_err(|error| EvalError::Other(format!("serialize bench record: {error}")))?;
            jsonl.push_str(&line);
            jsonl.push('\n');
        }
        std::fs::write(path, jsonl)?;
        Ok(())
    }

    pub fn extend_from_jsonl(&mut self, path: &Path) -> Result<(), EvalError> {
        let content = std::fs::read_to_string(path)?;
        for (line_idx, line) in content.lines().enumerate() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let record: BenchRecord = serde_json::from_str(trimmed).map_err(|error| {
                EvalError::Other(format!(
                    "parse bench record {}: line {}: {error}",
                    path.display(),
                    line_idx + 1
                ))
            })?;
            self.records.push(record);
        }
        Ok(())
    }

    pub fn records(&self) -> &[BenchRecord] {
        &self.records
    }

    /// Return all timing endpoints whose measured value exceeded their reviewed budget.
    pub fn budget_violations(&self) -> Vec<String> {
        let mut violations = Vec::new();
        for record in &self.records {
            if let BenchRecord::Time(timing) = record
                && let Some(budget_ms) = timing.budget_ms
                && timing.ms > budget_ms as f64
            {
                violations.push(format!(
                    "{} · {}: {:.1} ms exceeded budget {} ms",
                    timing.benchmark, timing.metric, timing.ms, budget_ms
                ));
            }
        }
        violations
    }

    /// Render a concise markdown/terminal table of measured endpoints and memory peaks.
    pub fn format_summary(&self, env: &MeasuringEnvironment) -> String {
        let mut out = String::new();
        out.push_str(&format!(
            "AstrCode Internal Benchmarks (adapted from DeepSeek Harness, MIT)\nEnvironment: {} \
             ({} cores, {}, {})\n\n",
            env.cpu_model, env.cores, env.platform, env.runtime
        ));
        out.push_str("| Benchmark | Metric | Measured | CPU ms | Budget | Status |\n");
        out.push_str("|---|---|---:|---:|---:|---|\n");
        for record in &self.records {
            if let BenchRecord::Time(t) = record {
                let cpu = t
                    .cpu_ms
                    .map(|v| format!("{v:.1} ms"))
                    .unwrap_or_else(|| "-".into());
                let (budget, status) = match t.budget_ms {
                    Some(limit) if t.ms <= limit as f64 => (format!("{limit} ms"), "PASS"),
                    Some(limit) => (format!("{limit} ms"), "OVER"),
                    None => ("-".into(), "INFO"),
                };
                out.push_str(&format!(
                    "| {} | {} | {:.1} ms | {} | {} | {} |\n",
                    t.benchmark, t.metric, t.ms, cpu, budget, status
                ));
            }
        }
        let memory_rows: Vec<&MemoryRecord> = self
            .records
            .iter()
            .filter_map(|r| match r {
                BenchRecord::Memory(m) => Some(m),
                BenchRecord::Time(_) => None,
            })
            .collect();
        if !memory_rows.is_empty() {
            out.push_str("\n| Memory Case | Metric | Peak RSS |\n");
            out.push_str("|---|---|---:|\n");
            for m in memory_rows {
                out.push_str(&format!(
                    "| {} | {} | {:.1} MB |\n",
                    m.benchmark, m.metric, m.mb
                ));
            }
        }
        out
    }

    /// Write `results.jsonl`, `environment.json`, and self-contained `report.html` into `dir`.
    pub fn write_artifacts(
        self,
        dir: &Path,
        env: MeasuringEnvironment,
    ) -> Result<BenchReportArtifacts, EvalError> {
        std::fs::create_dir_all(dir).map_err(|error| {
            EvalError::Setup(format!(
                "create benchmark report directory {}: {error}",
                dir.display()
            ))
        })?;

        let results_path = dir.join(RESULTS_FILE);
        self.write_jsonl(&results_path)?;

        let env_path = dir.join(ENVIRONMENT_FILE);
        let env_json = serde_json::to_string_pretty(&env)
            .map_err(|error| EvalError::Other(format!("serialize bench env: {error}")))?;
        std::fs::write(&env_path, format!("{env_json}\n"))?;

        let report_data = BenchReportData {
            records: self.records,
            cpu_model: env.cpu_model,
            platform: env.platform,
            runtime: env.runtime,
            cores: env.cores,
            measured_profile: env.measured_profile,
            revision: std::env::var("GITHUB_SHA").ok().filter(|s| !s.is_empty()),
            generated_at: jiff::Timestamp::now().to_string(),
        };
        let report_path = dir.join(REPORT_FILE);
        let html = render_html_report(&report_data)?;
        std::fs::write(&report_path, html)?;

        Ok(BenchReportArtifacts {
            results_path,
            env_path,
            report_path,
        })
    }
}

/// Written artifact paths for one benchmark run.
#[derive(Debug, Clone)]
pub struct BenchReportArtifacts {
    pub results_path: PathBuf,
    pub env_path: PathBuf,
    pub report_path: PathBuf,
}

/// Capture local CPU model, platform, core count, and matched DSH machine profile.
pub fn measuring_environment() -> MeasuringEnvironment {
    let cpu_model = detect_cpu_model();
    let cores = std::thread::available_parallelism()
        .map(usize::from)
        .unwrap_or(1);
    let measured_profile = match_machine_profile(&cpu_model).map(str::to_owned);
    MeasuringEnvironment {
        cpu_model,
        platform: format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH),
        runtime: format!("astrcode-eval {}", env!("CARGO_PKG_VERSION")),
        cores,
        measured_profile,
    }
}

fn detect_cpu_model() -> String {
    #[cfg(target_os = "linux")]
    if let Ok(cpuinfo) = std::fs::read_to_string("/proc/cpuinfo")
        && let Some(model) = cpuinfo
            .lines()
            .find_map(|line| line.strip_prefix("model name"))
            .and_then(|rest| rest.split_once(':'))
            .map(|(_, val)| val.trim())
            .filter(|val| !val.is_empty())
    {
        return model.to_owned();
    }

    #[cfg(target_os = "windows")]
    if let Ok(ident) = std::env::var("PROCESSOR_IDENTIFIER")
        && !ident.trim().is_empty()
    {
        return ident.trim().to_owned();
    }

    #[cfg(target_os = "macos")]
    if let Ok(output) = std::process::Command::new("sysctl")
        .args(["-n", "machdep.cpu.brand_string"])
        .output()
        && output.status.success()
    {
        let text = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        if !text.is_empty() {
            return text;
        }
    }

    format!("{} {}", std::env::consts::OS, std::env::consts::ARCH)
}

/// Return cumulative process CPU time (user + kernel) in milliseconds, when supported by the OS.
pub fn process_cpu_ms() -> Option<f64> {
    #[cfg(windows)]
    {
        use windows_sys::Win32::{
            Foundation::FILETIME,
            System::Threading::{GetCurrentProcess, GetProcessTimes},
        };

        let mut creation = FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        };
        let mut exit = creation;
        let mut kernel = creation;
        let mut user = creation;
        // SAFETY: `GetCurrentProcess` returns a pseudo-handle valid for the current process, and
        // all four out pointers reference initialized stack `FILETIME` structs.
        let ok = unsafe {
            GetProcessTimes(
                GetCurrentProcess(),
                &mut creation,
                &mut exit,
                &mut kernel,
                &mut user,
            )
        };
        if ok == 0 {
            return None;
        }
        let to_100ns = |ft: FILETIME| -> u64 {
            ((ft.dwHighDateTime as u64) << 32) | (ft.dwLowDateTime as u64)
        };
        let total_100ns = to_100ns(kernel).saturating_add(to_100ns(user));
        Some(total_100ns as f64 / 10_000.0)
    }

    #[cfg(unix)]
    {
        // SAFETY: `libc::rusage` is a C plain-old-data struct; zero initialization is valid.
        let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
        // SAFETY: `usage` is a valid aligned `libc::rusage` out pointer for `RUSAGE_SELF`.
        let rc = unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut usage) };
        if rc != 0 {
            return None;
        }
        let tv_ms = |tv: libc::timeval| -> f64 {
            (tv.tv_sec as f64) * 1_000.0 + (tv.tv_usec as f64) / 1_000.0
        };
        Some(tv_ms(usage.ru_utime) + tv_ms(usage.ru_stime))
    }

    #[cfg(not(any(windows, unix)))]
    {
        None
    }
}

/// Return whole-process peak resident set size in MiB, when supported by the OS.
pub fn process_peak_rss_mb() -> Option<f64> {
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::{
            ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS},
            Threading::GetCurrentProcess,
        };

        // SAFETY: `PROCESS_MEMORY_COUNTERS` is a C plain-old-data struct; zero initialization is
        // valid.
        let mut counters: PROCESS_MEMORY_COUNTERS = unsafe { std::mem::zeroed() };
        counters.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
        // SAFETY: `GetCurrentProcess` returns a valid pseudo-handle and `counters.cb` matches its
        // size.
        let ok =
            unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut counters, counters.cb) };
        if ok == 0 {
            return None;
        }
        Some(counters.PeakWorkingSetSize as f64 / (1024.0 * 1024.0))
    }

    #[cfg(target_os = "linux")]
    if let Ok(status) = std::fs::read_to_string("/proc/self/status")
        && let Some(mb) = parse_proc_status_vm_hwm_mb(&status)
    {
        // Prefer `VmHWM` over `getrusage(RUSAGE_SELF).ru_maxrss` on Linux: `ru_maxrss` retains the
        // pre-`execve` forked parent's high-water mark when a heavy coordinator spawns a worker,
        // whereas `VmHWM` reflects only the current post-`execve` address space.
        return Some(mb);
    }

    #[cfg(unix)]
    {
        // SAFETY: `libc::rusage` is a C plain-old-data struct; zero initialization is valid.
        let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
        // SAFETY: `usage` is a valid aligned `libc::rusage` out pointer for `RUSAGE_SELF`.
        let rc = unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut usage) };
        if rc != 0 {
            return None;
        }
        // Linux reports `ru_maxrss` in KiB; macOS reports bytes.
        let divisor = if cfg!(target_os = "macos") {
            1024.0 * 1024.0
        } else {
            1024.0
        };
        Some(usage.ru_maxrss as f64 / divisor)
    }

    #[cfg(not(any(windows, unix)))]
    {
        None
    }
}

#[cfg(any(target_os = "linux", test))]
fn parse_proc_status_vm_hwm_mb(status: &str) -> Option<f64> {
    let kb_str = status
        .lines()
        .find_map(|line| line.strip_prefix("VmHWM:"))?
        .split_whitespace()
        .next()?;
    let kb: f64 = kb_str.parse().ok()?;
    Some(kb / 1024.0)
}

/// Compute the median of a non-empty float slice (upper-middle element for even counts, matching
/// DSH).
pub fn median_f64(values: &[f64]) -> f64 {
    if values.is_empty() {
        return 0.0;
    }
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    sorted[sorted.len() / 2]
}

/// Render a self-contained interactive HTML scaling report (ported from DSH `scaling-report.ts`).
pub fn render_html_report(data: &BenchReportData) -> Result<String, EvalError> {
    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    struct EmbeddedPayload<'a> {
        #[serde(flatten)]
        data: &'a BenchReportData,
        profiles: &'static [super::machine_profiles::MachineProfile],
    }

    let payload = serde_json::to_string(&EmbeddedPayload {
        data,
        profiles: MACHINE_PROFILES,
    })
    .map_err(|error| EvalError::Other(format!("serialize HTML report payload: {error}")))?
    .replace('<', "\\u003c");

    Ok(REPORT_HTML_TEMPLATE.replace("__PAYLOAD__", &payload))
}

const REPORT_HTML_TEMPLATE: &str = r##"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>AstrCode internal benchmark scenarios</title>
<style>
body { font: 14px/1.45 system-ui, sans-serif; margin: 24px; color: #1f2328; }
h1 { font-size: 20px; margin: 0 0 4px; }
h2 { font-size: 16px; margin: 28px 0 4px; }
.meta, .note { color: #59636e; margin: 4px 0; }
.controls { display: flex; flex-wrap: wrap; gap: 16px; align-items: center; margin: 16px 0; }
select { font: inherit; max-width: 420px; }
svg text { font: 12px system-ui, sans-serif; fill: #1f2328; }
table { border-collapse: collapse; margin-top: 16px; font-variant-numeric: tabular-nums; }
th, td { border: 1px solid #d1d9e0; padding: 3px 6px; text-align: right; white-space: nowrap; }
th { background: #f6f8fa; font-weight: 600; }
td:first-child, th:first-child { text-align: left; position: sticky; left: 0; background: #fff; }
tr.selected td:first-child { font-weight: 700; }
tbody tr { cursor: pointer; }
.wrap { overflow-x: auto; }
.b0 { background: #dafbe1; } .b1 { background: #fff8c5; } .b2 { background: #ffebe9; } .b3 { background: #ffcecb; }
.legend span { display: inline-block; padding: 0 6px; margin-right: 6px; }
</style>
</head>
<body>
<h1>AstrCode internal benchmark scenarios</h1>
<p class="meta" id="meta"></p>
<p class="note">Benchmark methodology, machine-profile scaling model, and empirical session corpus distribution adapted from <a href="https://github.com/deepseek-ai/deepseek-harness">DeepSeek Harness (dsh)</a> (MIT License).</p>
<h2>Machines</h2>
<p class="note">Each measured endpoint is rescaled to other machines. Its CPU share scales by the PassMark single-thread rating ratio and slows further when the endpoint kept more CPUs busy than the target has. Its storage share scales by the typical 4 KiB queue-depth-1 latency ratio of the default disk. Endpoints that report process CPU time use their measured share of wall time not spent on CPU as the storage share; the others use a declared estimate. Profiles are estimates; memory size is not modelled.</p>
<div class="controls">
<label>Measured on <select id="measured"></select></label>
<label>Endpoint <select id="endpoint"></select></label>
<label>Storage-bound share <input id="io" type="range" min="0" max="1" step="0.01"> <output id="io-value"></output></label>
<button id="io-reset" type="button">Reset to default</button>
</div>
<p class="note" id="case"></p>
<svg id="chart" width="960" role="img" aria-label="Scaled endpoint per machine"></svg>
<p class="legend"><span class="b0">&lt; 100 ms</span><span class="b1">&lt; 1 s</span><span class="b2">&lt; 10 s</span><span class="b3">&ge; 10 s</span> Hover an endpoint for what it measures; click a row to chart it.</p>
<div class="wrap"><table id="table"></table></div>
<h2>Memory pressure</h2>
<p class="note">Measured peak memory of each suite against 4 GB and 8 GB of available memory. Peaks are not scaled.</p>
<svg id="memory-chart" width="960" role="img" aria-label="Peak memory against available memory"></svg>
<p class="legend"><span class="b0">&lt; 50%</span><span class="b1">&lt; 75%</span><span class="b2">&lt; 100%</span><span class="b3">&ge; 100%</span> of available memory</p>
<div class="wrap"><table id="memory-table"></table></div>
<script>
const data = __PAYLOAD__;
const $ = id => document.getElementById(id);
const profiles = data.profiles;
const times = data.records.filter(r => r.kind === 'time');
const memories = data.records.filter(r => r.kind === 'memory');
const AVAILABLE_MB = [4096, 8192];
const keyOf = r => r.benchmark + ' · ' + r.metric;
const describe = r => 'Measures: ' + r.measures + '\nAffects: ' + r.affects;
const defaultShare = r => r.cpuMs === undefined ? (r.ioShare ?? 0) : Math.min(1, Math.max(0, 1 - r.cpuMs / Math.max(r.ms, 0.001)));
const shareSource = r => r.cpuMs === undefined ? 'declared' : 'measured';
const parallelism = r => r.cpuMs === undefined ? 1 : Math.max(1, r.cpuMs / Math.max(r.ms, 0.001));
const pct = share => (share < 0.1 && share > 0 ? (share * 100).toFixed(1) : Math.round(share * 100)) + '%';
const ioShares = times.map(defaultShare);
let selected = 0;
const fmt = ms => ms >= 10000 ? (ms / 1000).toFixed(0) + ' s' : ms >= 1000 ? (ms / 1000).toFixed(1) + ' s' : ms >= 10 ? ms.toFixed(0) + ' ms' : ms.toFixed(1) + ' ms';
const fmtMb = mb => mb >= 1024 ? (mb / 1024).toFixed(1) + ' GB' : mb.toFixed(0) + ' MB';
const band = ms => ms < 100 ? 0 : ms < 1000 ? 1 : ms < 10000 ? 2 : 3;
const memoryBand = share => share < 0.5 ? 0 : share < 0.75 ? 1 : share < 1 ? 2 : 3;
const colors = ['#1a7f37', '#9a6700', '#cf222e', '#82071e'];
function scale(index, target) {
  const record = times[index];
  const base = profiles.find(p => p.id === $('measured').value);
  const io = ioShares[index];
  const busy = parallelism(record);
  const baseCores = base.id === data.measuredProfile ? data.cores : base.cores;
  const coreFactor = Math.max(1, busy / target.cores) / Math.max(1, busy / baseCores);
  return record.ms * ((1 - io) * base.cpuScore / target.cpuScore * coreFactor + io * target.ioLatencyUs / base.ioLatencyUs);
}
function esc(text) { const node = document.createElement('span'); node.textContent = text; return node.innerHTML.replaceAll('"', '&quot;'); }
function bars(svg, rows, ticks, format) {
  const left = 380, width = 500, rowH = 22, top = 24;
  const values = rows.map(r => Math.max(0.05, r.value)).concat(ticks.filter(t => t.marked).map(t => t.value));
  const min = Math.min(...values) / 2, max = Math.max(...values) * 2;
  const x = value => left + width * Math.log(Math.max(0.05, value) / min) / Math.log(max / min);
  let html = '';
  for (const t of ticks) {
    if (t.value < min || t.value > max) continue;
    html += '<line x1="' + x(t.value) + '" x2="' + x(t.value) + '" y1="' + (top - 6) + '" y2="' + (top + rows.length * rowH) + '" stroke="' + (t.marked ? '#59636e' : '#d1d9e0') + '"' + (t.marked ? ' stroke-dasharray="4 3"' : '') + '/><text x="' + x(t.value) + '" y="' + (top - 10) + '" text-anchor="middle">' + esc(t.label) + '</text>';
  }
  rows.forEach((r, i) => {
    const y = top + i * rowH;
    html += '<text x="' + (left - 8) + '" y="' + (y + 15) + '" text-anchor="end">' + esc(r.label) + '</text>';
    html += '<rect x="' + left + '" y="' + (y + 3) + '" width="' + Math.max(1, x(r.value) - left) + '" height="' + (rowH - 6) + '" fill="' + colors[r.band] + '"' + (r.current ? ' stroke="#1f2328" stroke-width="2"' : '') + '><title>' + esc(r.title) + '</title></rect>';
    html += '<text x="' + (x(r.value) + 6) + '" y="' + (y + 15) + '">' + format(r.value) + '</text>';
  });
  svg.setAttribute('height', String(top + rows.length * rowH + 8));
  svg.innerHTML = html;
}
$('meta').textContent = 'Measured on ' + data.cpuModel + ' with ' + data.cores + ' available CPUs (' + data.platform + ', ' + data.runtime + ')' + (data.revision ? ', revision ' + data.revision.slice(0, 12) : '') + ', ' + data.generatedAt + '.';
const machine = p => p.cpu + ', ' + p.cores + ' CPUs, ' + p.storage;
for (const p of profiles) $('measured').add(new Option(p.label + ' — ' + machine(p), p.id));
$('measured').value = data.measuredProfile ?? 'github-ubuntu-24.04';
if (!data.measuredProfile) $('meta').textContent += ' No profile matches this CPU; choose the closest one.';
times.forEach((r, i) => $('endpoint').add(new Option(keyOf(r), String(i))));
function table() {
  let html = '<thead><tr><th>Endpoint</th><th>Measured</th><th>CI budget</th><th title="Default storage-bound share and its source">Storage share</th><th title="Average CPUs kept busy, from process CPU time">CPUs busy</th>' + profiles.map(p => '<th title="' + esc(machine(p)) + '">' + esc(p.label) + '</th>').join('') + '</tr></thead><tbody>';
  times.forEach((r, i) => {
    html += '<tr data-index="' + i + '"' + (i === selected ? ' class="selected"' : '') + '><td title="' + esc(describe(r)) + '">' + esc(keyOf(r)) + '</td><td>' + fmt(r.ms) + '</td><td>' + (r.budgetMs === undefined ? '' : fmt(r.budgetMs)) + '</td><td>' + pct(ioShares[i]) + ' ' + (ioShares[i] === defaultShare(r) ? shareSource(r) : 'override') + '</td><td>' + (r.cpuMs === undefined ? '' : parallelism(r).toFixed(2)) + '</td>';
    for (const p of profiles) { const ms = scale(i, p); html += '<td class="b' + band(ms) + '">' + fmt(ms) + '</td>'; }
    html += '</tr>';
  });
  $('table').innerHTML = html + '</tbody>';
}
function render() {
  if (times.length === 0) return;
  $('endpoint').value = String(selected);
  $('io').value = String(ioShares[selected]);
  $('io-value').textContent = pct(ioShares[selected]) + ' (default ' + pct(defaultShare(times[selected])) + ' ' + shareSource(times[selected]) + ')';
  $('case').textContent = describe(times[selected]).replace('\n', ' ');
  bars($('chart'), profiles.map(p => {
    const ms = scale(selected, p);
    return { label: p.label + ' · ' + p.storage, title: machine(p), value: ms, band: band(ms), current: p.id === $('measured').value };
  }), [0.1, 1, 10, 100, 1000, 10000, 100000].map(value => ({ value, label: fmt(value), marked: value === 100 || value === 1000 })), fmt);
  table();
}
function renderMemory() {
  if (memories.length === 0) return;
  bars($('memory-chart'), memories.map(r => ({ label: keyOf(r), title: describe(r), value: r.mb, band: memoryBand(r.mb / AVAILABLE_MB[0]), current: false })),
    [16, 64, 256, 1024].map(value => ({ value, label: fmtMb(value), marked: false })).concat(AVAILABLE_MB.map(value => ({ value, label: fmtMb(value) + ' available', marked: true }))), fmtMb);
  let html = '<thead><tr><th>Case</th><th>Peak</th>' + AVAILABLE_MB.map(mb => '<th>' + fmtMb(mb) + ' available</th>').join('') + '</tr></thead><tbody>';
  for (const r of memories) {
    html += '<tr><td title="' + esc(describe(r)) + '">' + esc(keyOf(r)) + '</td><td>' + fmtMb(r.mb) + '</td>';
    for (const mb of AVAILABLE_MB) html += '<td class="b' + memoryBand(r.mb / mb) + '">' + Math.round(100 * r.mb / mb) + '%</td>';
    html += '</tr>';
  }
  $('memory-table').innerHTML = html + '</tbody>';
}
$('measured').onchange = render;
$('endpoint').onchange = () => { selected = Number($('endpoint').value); render(); };
$('io').oninput = () => { ioShares[selected] = Number($('io').value); render(); };
$('io-reset').onclick = () => { ioShares[selected] = defaultShare(times[selected]); render(); };
$('table').onclick = event => { const row = event.target.closest('tr[data-index]'); if (row) { selected = Number(row.dataset.index); render(); } };
render();
renderMemory();
</script>
</body>
</html>
"##;

#[cfg(test)]
mod tests {
    use super::parse_proc_status_vm_hwm_mb;

    #[test]
    fn parse_proc_status_extracts_vm_hwm_in_mib() {
        let sample = "Name:\tastrcode-eval\nVmPeak:\t  512000 kB\nVmHWM:\t   65536 kB\nVmRSS:\t   \
                      40960 kB\n";
        assert_eq!(parse_proc_status_vm_hwm_mb(sample), Some(64.0));
        assert_eq!(parse_proc_status_vm_hwm_mb("Name:\ttest\n"), None);
    }
}
