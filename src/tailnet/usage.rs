//! A snapshot of this host's specs and current usage (`__host-info`), for
//! `babysit hosts --usage`: enough to choose a host for a job, no history.

use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::time::Duration;

/// Longest wait for `nvidia-smi`; without persistence mode it can take a
/// second or more to start.
const NVIDIA_SMI_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HostUsage {
    /// e.g. "macOS 15.1.1 Sequoia", "Linux (Ubuntu 22.04)".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub os: Option<String>,
    /// e.g. "aarch64", "x86_64".
    pub arch: String,
    pub cpu: CpuUsage,
    pub memory: MemoryUsage,
    /// The volume that holds the home directory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk: Option<DiskUsage>,
    /// NVIDIA GPUs (`nvidia-smi`); empty without it. Apple GPUs are not reported.
    #[serde(default)]
    pub gpus: Vec<GpuUsage>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CpuUsage {
    /// Logical CPUs.
    pub count: usize,
    /// Busy share of all CPUs over a short sample, 0-100.
    pub usage_percent: f64,
    /// 1, 5 and 15 minute load averages.
    pub load_average: [f64; 3],
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MemoryUsage {
    pub total_bytes: u64,
    pub used_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DiskUsage {
    pub path: String,
    pub total_bytes: u64,
    pub available_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GpuUsage {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub utilization_percent: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_used_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_total_bytes: Option<u64>,
}

/// Take the snapshot: CPU usage is sampled over sysinfo's minimum interval
/// (about 200 ms) while `nvidia-smi` runs.
pub async fn collect(home: &Path) -> HostUsage {
    let (cpu_memory, gpus) = tokio::join!(cpu_and_memory(), nvidia_gpus());
    let (cpu, memory) = cpu_and_memory_or_default(cpu_memory);
    HostUsage {
        os: sysinfo::System::long_os_version(),
        arch: std::env::consts::ARCH.to_string(),
        cpu,
        memory,
        disk: disk_usage(home),
        gpus,
    }
}

async fn cpu_and_memory() -> Option<(CpuUsage, MemoryUsage)> {
    tokio::task::spawn_blocking(|| {
        use sysinfo::{CpuRefreshKind, MemoryRefreshKind, RefreshKind, System};
        let mut system = System::new_with_specifics(
            RefreshKind::nothing()
                .with_cpu(CpuRefreshKind::nothing().with_cpu_usage())
                .with_memory(MemoryRefreshKind::nothing().with_ram()),
        );
        std::thread::sleep(sysinfo::MINIMUM_CPU_UPDATE_INTERVAL);
        system.refresh_cpu_usage();
        let load = System::load_average();
        (
            CpuUsage {
                count: system.cpus().len(),
                usage_percent: round1(f64::from(system.global_cpu_usage())),
                load_average: [round2(load.one), round2(load.five), round2(load.fifteen)],
            },
            MemoryUsage {
                total_bytes: system.total_memory(),
                used_bytes: system.used_memory(),
            },
        )
    })
    .await
    .ok()
}

fn cpu_and_memory_or_default(sample: Option<(CpuUsage, MemoryUsage)>) -> (CpuUsage, MemoryUsage) {
    sample.unwrap_or((
        CpuUsage {
            count: std::thread::available_parallelism().map_or(0, |n| n.get()),
            usage_percent: 0.0,
            load_average: [0.0; 3],
        },
        MemoryUsage {
            total_bytes: 0,
            used_bytes: 0,
        },
    ))
}

// The statvfs field types differ by platform (u32 block counts on macOS, u64
// on Linux), so a cast that widens on one is a no-op on the other.
#[allow(clippy::unnecessary_cast)]
fn disk_usage(path: &Path) -> Option<DiskUsage> {
    let stat = nix::sys::statvfs::statvfs(path).ok()?;
    let block = stat.fragment_size() as u64;
    Some(DiskUsage {
        path: path.display().to_string(),
        total_bytes: (stat.blocks() as u64).saturating_mul(block),
        available_bytes: (stat.blocks_available() as u64).saturating_mul(block),
    })
}

async fn nvidia_gpus() -> Vec<GpuUsage> {
    let mut command = tokio::process::Command::new("nvidia-smi");
    command
        .args([
            "--query-gpu=name,utilization.gpu,memory.used,memory.total",
            "--format=csv,noheader,nounits",
        ])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    match tokio::time::timeout(NVIDIA_SMI_TIMEOUT, command.output()).await {
        Ok(Ok(output)) if output.status.success() => {
            parse_nvidia_smi(&String::from_utf8_lossy(&output.stdout))
        }
        _ => Vec::new(),
    }
}

/// Parse `nvidia-smi --query-gpu=name,utilization.gpu,memory.used,memory.total
/// --format=csv,noheader,nounits` (memory in MiB; `[N/A]` for unknown values).
fn parse_nvidia_smi(text: &str) -> Vec<GpuUsage> {
    const MIB: f64 = 1024.0 * 1024.0;
    text.lines()
        .filter_map(|line| {
            let fields: Vec<&str> = line.rsplitn(4, ',').map(str::trim).collect();
            // rsplitn yields the fields last first; the name may contain commas.
            let [total, used, utilization, name] = fields.as_slice() else {
                return None;
            };
            if name.is_empty() {
                return None;
            }
            let number = |text: &str| {
                text.parse::<f64>()
                    .ok()
                    .filter(|n| n.is_finite() && *n >= 0.0)
            };
            Some(GpuUsage {
                name: (*name).to_string(),
                utilization_percent: number(utilization),
                memory_used_bytes: number(used).map(|mib| (mib * MIB) as u64),
                memory_total_bytes: number(total).map(|mib| (mib * MIB) as u64),
            })
        })
        .collect()
}

fn round1(value: f64) -> f64 {
    (value * 10.0).round() / 10.0
}

fn round2(value: f64) -> f64 {
    (value * 100.0).round() / 100.0
}

/// `__host-info`: print this host's snapshot as JSON.
pub async fn print() -> Result<()> {
    let home = directories::BaseDirs::new()
        .map(|base| base.home_dir().to_path_buf())
        .unwrap_or_else(|| "/".into());
    println!("{}", serde_json::to_string(&collect(&home).await)?);
    Ok(())
}

/// One line for `babysit hosts --usage`, e.g. `macOS 15.1 aarch64 · cpu 12%
/// of 10 (load 2.10) · mem 21.3/32.0 GiB · disk 120.4 GiB free of 994.7 GiB ·
/// gpu Tesla T4 0% 0.4/15.0 GiB`.
pub fn summary(usage: &HostUsage) -> String {
    let mut parts = vec![match &usage.os {
        Some(os) => format!("{os} {}", usage.arch),
        None => usage.arch.clone(),
    }];
    parts.push(format!(
        "cpu {}% of {} (load {:.2})",
        usage.cpu.usage_percent, usage.cpu.count, usage.cpu.load_average[0]
    ));
    parts.push(format!(
        "mem {}/{} GiB",
        gib(usage.memory.used_bytes),
        gib(usage.memory.total_bytes)
    ));
    if let Some(disk) = &usage.disk {
        parts.push(format!(
            "disk {} GiB free of {} GiB",
            gib(disk.available_bytes),
            gib(disk.total_bytes)
        ));
    }
    for gpu in &usage.gpus {
        let mut text = format!("gpu {}", gpu.name);
        if let Some(percent) = gpu.utilization_percent {
            text.push_str(&format!(" {percent}%"));
        }
        if let (Some(used), Some(total)) = (gpu.memory_used_bytes, gpu.memory_total_bytes) {
            text.push_str(&format!(" {}/{} GiB", gib(used), gib(total)));
        }
        parts.push(text);
    }
    parts.join(" · ")
}

fn gib(bytes: u64) -> String {
    format!("{:.1}", bytes as f64 / (1024.0 * 1024.0 * 1024.0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nvidia_smi_rows_are_parsed() {
        let gpus = parse_nvidia_smi(
            "Tesla T4, 37, 1024, 15360\nNVIDIA A100-SXM4-40GB, [N/A], [N/A], 40960\nbad line\n",
        );
        assert_eq!(
            gpus,
            [
                GpuUsage {
                    name: "Tesla T4".into(),
                    utilization_percent: Some(37.0),
                    memory_used_bytes: Some(1024 * 1024 * 1024),
                    memory_total_bytes: Some(15 * 1024 * 1024 * 1024),
                },
                GpuUsage {
                    name: "NVIDIA A100-SXM4-40GB".into(),
                    utilization_percent: None,
                    memory_used_bytes: None,
                    memory_total_bytes: Some(40 * 1024 * 1024 * 1024),
                },
            ]
        );
        assert_eq!(parse_nvidia_smi("A, B, 1, 2, 3")[0].name, "A, B");
    }

    #[test]
    fn summary_names_every_resource() {
        let usage = HostUsage {
            os: Some("Linux (Ubuntu 22.04)".into()),
            arch: "x86_64".into(),
            cpu: CpuUsage {
                count: 8,
                usage_percent: 12.5,
                load_average: [1.0, 0.5, 0.25],
            },
            memory: MemoryUsage {
                total_bytes: 32 << 30,
                used_bytes: 8 << 30,
            },
            disk: Some(DiskUsage {
                path: "/home/u".into(),
                total_bytes: 200 << 30,
                available_bytes: 50 << 30,
            }),
            gpus: vec![GpuUsage {
                name: "Tesla T4".into(),
                utilization_percent: Some(0.0),
                memory_used_bytes: Some(1 << 29),
                memory_total_bytes: Some(15 << 30),
            }],
        };
        assert_eq!(
            summary(&usage),
            "Linux (Ubuntu 22.04) x86_64 · cpu 12.5% of 8 (load 1.00) · mem 8.0/32.0 GiB · disk 50.0 GiB free of 200.0 GiB · gpu Tesla T4 0% 0.5/15.0 GiB"
        );
    }

    #[tokio::test]
    async fn a_snapshot_of_this_host_has_cpus_memory_and_disk() {
        let usage = collect(&std::env::temp_dir()).await;
        assert!(usage.cpu.count > 0);
        assert!(usage.memory.total_bytes > 0);
        assert!(usage.disk.is_some_and(|disk| disk.total_bytes > 0));
        assert!((0.0..=100.0).contains(&usage.cpu.usage_percent));
    }
}
