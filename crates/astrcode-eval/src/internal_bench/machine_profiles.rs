//! Reviewed machine profiles and CI budget calibration.
//!
//! Adapted from DeepSeek Harness (`deepseek-ai/deepseek-harness`,
//! `benchmarks/support/machine-profiles.ts` and `benchmarks/support/calibration.ts`),
//! licensed under the MIT License (Copyright (c) 2026 DeepSeek).

use serde::Serialize;

/// Measured wall-time ratio between a shared x64 CI runner and the arm64 reference machine.
pub const CI_TIME_SCALE: f64 = 2.0;

/// Allowed variance headroom above a calibrated expectation.
pub const PERFORMANCE_BUDGET_HEADROOM: f64 = 1.25;

/// Convert a reference-machine expectation (ms) into a CI wall-time budget (ms).
pub fn ci_time_budget(expected_ms: f64) -> u64 {
    (expected_ms * CI_TIME_SCALE * PERFORMANCE_BUDGET_HEADROOM).ceil() as u64
}

/// One modelled machine with its CPU single-thread score and default-storage latency.
#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MachineProfile {
    pub id: &'static str,
    pub label: &'static str,
    pub cpu: &'static str,
    pub cpu_score: u32,
    pub cores: u32,
    pub storage: &'static str,
    pub io_latency_us: u32,
    #[serde(skip_serializing)]
    pub cpu_model_matches: &'static [&'static str],
}

/// Reviewed machine profiles in report display order (PassMark single-thread ratings
/// and typical 4 KiB QD1 random-access latencies from DSH's 2026-10-07 calibration table).
pub const MACHINE_PROFILES: &[MachineProfile] = &[
    MachineProfile {
        id: "laptop-2015-win",
        label: "2015 Windows laptop",
        cpu: "Intel Core i5-5200U",
        cpu_score: 1486,
        cores: 4,
        storage: "SATA SSD",
        io_latency_us: 90,
        cpu_model_matches: &[],
    },
    MachineProfile {
        id: "laptop-2015-mac",
        label: "2015 MacBook Pro 13\"",
        cpu: "Intel Core i5-5257U",
        cpu_score: 1737,
        cores: 4,
        storage: "PCIe AHCI SSD",
        io_latency_us: 90,
        cpu_model_matches: &[],
    },
    MachineProfile {
        id: "laptop-2019-win",
        label: "2019 Windows laptop",
        cpu: "Intel Core i5-8265U",
        cpu_score: 2003,
        cores: 8,
        storage: "NVMe PCIe 3.0 SSD",
        io_latency_us: 70,
        cpu_model_matches: &[],
    },
    MachineProfile {
        id: "laptop-2023-win",
        label: "2023 Windows laptop",
        cpu: "Intel Core i5-1335U",
        cpu_score: 3241,
        cores: 12,
        storage: "NVMe PCIe 4.0 SSD",
        io_latency_us: 55,
        cpu_model_matches: &[],
    },
    MachineProfile {
        id: "laptop-2023-mac",
        label: "2023 MacBook Air",
        cpu: "Apple M2",
        cpu_score: 4208,
        cores: 8,
        storage: "Apple SSD",
        io_latency_us: 55,
        cpu_model_matches: &["apple m2"],
    },
    MachineProfile {
        id: "laptop-2026-win",
        label: "2026 Windows laptop",
        cpu: "Intel Core Ultra 5 225H",
        cpu_score: 4247,
        cores: 14,
        storage: "NVMe PCIe 4.0 SSD",
        io_latency_us: 50,
        cpu_model_matches: &[],
    },
    MachineProfile {
        id: "laptop-2026-mac",
        label: "2026 MacBook",
        cpu: "Apple M5",
        cpu_score: 6341,
        cores: 10,
        storage: "Apple SSD",
        io_latency_us: 50,
        cpu_model_matches: &["apple m5"],
    },
    MachineProfile {
        id: "aws-t3",
        label: "AWS t3.medium",
        cpu: "Intel Xeon Platinum 8259CL",
        cpu_score: 1948,
        cores: 2,
        storage: "EBS gp3",
        io_latency_us: 500,
        cpu_model_matches: &[],
    },
    MachineProfile {
        id: "aws-m6i",
        label: "AWS m6i.large",
        cpu: "Intel Xeon Platinum 8375C",
        cpu_score: 2474,
        cores: 2,
        storage: "EBS gp3",
        io_latency_us: 500,
        cpu_model_matches: &[],
    },
    MachineProfile {
        id: "aws-m7i",
        label: "AWS m7i.large",
        cpu: "Intel Xeon Platinum 8488C",
        cpu_score: 3113,
        cores: 2,
        storage: "EBS gp3",
        io_latency_us: 500,
        cpu_model_matches: &[],
    },
    MachineProfile {
        id: "aws-m7g",
        label: "AWS m7g.large",
        cpu: "AWS Graviton3 (Neoverse V1)",
        cpu_score: 1554,
        cores: 2,
        storage: "EBS gp3",
        io_latency_us: 500,
        cpu_model_matches: &[],
    },
    MachineProfile {
        id: "gcp-n2",
        label: "GCP n2-standard-4",
        cpu: "Intel Xeon Platinum 8273CL",
        cpu_score: 2200,
        cores: 4,
        storage: "pd-balanced",
        io_latency_us: 800,
        cpu_model_matches: &[],
    },
    MachineProfile {
        id: "azure-d4s-v5",
        label: "Azure D4s v5",
        cpu: "Intel Xeon Ice Lake (8375C rating)",
        cpu_score: 2474,
        cores: 4,
        storage: "Premium SSD P10",
        io_latency_us: 1000,
        cpu_model_matches: &[],
    },
    MachineProfile {
        id: "aliyun-g7",
        label: "Alibaba Cloud ecs.g7.xlarge",
        cpu: "Intel Xeon Ice Lake (8375C rating)",
        cpu_score: 2474,
        cores: 4,
        storage: "ESSD PL0",
        io_latency_us: 400,
        cpu_model_matches: &[],
    },
    MachineProfile {
        id: "github-ubuntu-24.04",
        label: "GitHub ubuntu-24.04 runner",
        cpu: "AMD EPYC 7763",
        cpu_score: 2517,
        cores: 2,
        storage: "Azure managed disk",
        io_latency_us: 300,
        cpu_model_matches: &["epyc 7763"],
    },
    MachineProfile {
        id: "github-ubuntu-24.04-genoa",
        label: "GitHub ubuntu-24.04 runner (Genoa)",
        cpu: "AMD EPYC 9V74",
        cpu_score: 2888,
        cores: 2,
        storage: "Azure managed disk",
        io_latency_us: 300,
        cpu_model_matches: &["epyc 9v74"],
    },
    MachineProfile {
        id: "reference-m4-pro",
        label: "Calibration reference",
        cpu: "Apple M4 Pro",
        cpu_score: 4547,
        cores: 14,
        storage: "Apple SSD",
        io_latency_us: 55,
        cpu_model_matches: &["apple m4"],
    },
];

/// Identify the measuring machine among the reviewed profiles by CPU model substring.
pub fn match_machine_profile(cpu_model: &str) -> Option<&'static str> {
    let lower = cpu_model.to_ascii_lowercase();
    MACHINE_PROFILES
        .iter()
        .find(|profile| {
            profile
                .cpu_model_matches
                .iter()
                .any(|needle| lower.contains(needle))
        })
        .map(|profile| profile.id)
}
