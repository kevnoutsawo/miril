//! Hardware profiler: CPU (hybrid P/E cores, SIMD), RAM, GPUs, battery,
//! the T0–T4 tier, and a stable fingerprint for per-machine caches.
//!
//! GPU probes shell out to vendor tools only when they are installed
//! (`nvidia-smi`, `vulkaninfo`) and read amdgpu's sysfs VRAM counter (the
//! same source `rocm-smi` reports), so no GPU SDK is linked.

use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};
use sysinfo::System;
use tracing::debug;

use crate::types::{BatteryState, GpuInfo, HardwareProfile, HardwareTier};

/// Detects the current system's hardware and returns a [`HardwareProfile`].
pub struct HardwareProfiler;

impl HardwareProfiler {
    /// Detect hardware. Spawns GPU probe tools (bounded by a timeout), so
    /// call once at startup rather than per request.
    pub fn detect() -> HardwareProfile {
        let mut sys = System::new();
        sys.refresh_memory();
        sys.refresh_cpu_all();

        let cpus = sys.cpus();
        let mut hw = HardwareProfile {
            total_ram_mb: sys.total_memory() / (1024 * 1024),
            available_ram_mb: sys.available_memory() / (1024 * 1024),
            cpu_model: cpus
                .first()
                .map(|cpu| cpu.brand().trim().to_string())
                .filter(|b| !b.is_empty())
                .unwrap_or_else(|| "Unknown CPU".to_string()),
            cpu_cores: cpus.len() as u32,
            cpu_arch: std::env::consts::ARCH.to_string(),
            physical_cores: System::physical_core_count().unwrap_or(0) as u32,
            isa: detect_isa(),
            unified_memory: cfg!(all(target_os = "macos", target_arch = "aarch64")),
            battery: detect_battery(),
            ..Default::default()
        };
        (hw.p_cores, hw.e_cores) = detect_hybrid_cores();
        hw.gpus = detect_gpus();
        if let Some(primary) = hw
            .gpus
            .iter()
            .max_by_key(|g| (g.discrete, g.vram_mb.unwrap_or(0)))
        {
            hw.gpu_name = Some(primary.name.clone());
            hw.gpu_vram_mb = primary.vram_mb.filter(|_| primary.discrete);
        }
        debug!(?hw, tier = %hw.tier(), "hardware profile");
        hw
    }

    /// Current available RAM in MB (cheap; for memory-fit checks before a load).
    pub fn available_ram_mb() -> u64 {
        let mut sys = System::new();
        sys.refresh_memory();
        sys.available_memory() / (1024 * 1024)
    }
}

impl HardwareProfile {
    /// Hardware tier, per `docs/ROADMAP.md`:
    ///
    /// - T0: below T1 (under 8 GB RAM, under 4 physical cores, or no AVX2/NEON)
    /// - T1: CPU-class machine — 8 GB+, 4+ cores, AVX2 or NEON
    /// - T2: T1 + 4 GB+ dedicated VRAM, or 16 GB+ unified memory
    /// - T3: 8 GB+ VRAM, or 32 GB+ unified
    /// - T4: 16 GB+ VRAM, or 64 GB+ unified
    ///
    /// Thresholds sit a little under the nominal sizes: an "8 GB" machine
    /// reports ~7.6 GiB after firmware/iGPU reservations.
    pub fn tier(&self) -> HardwareTier {
        let cores = if self.physical_cores > 0 {
            self.physical_cores
        } else {
            self.cpu_cores / 2
        };
        let simd = self.isa.iter().any(|f| f == "avx2" || f == "neon");
        if self.total_ram_mb < 7_000 || cores < 4 || !simd {
            return HardwareTier::T0;
        }
        // Accelerator memory: dedicated VRAM, or a share of unified memory
        // scaled so that 16/32/64 GB map onto the 4/8/16 GB VRAM steps.
        let accel_mb = if self.unified_memory {
            self.total_ram_mb / 4
        } else {
            self.gpu_vram_mb.unwrap_or(0)
        };
        match accel_mb {
            m if m >= 15_000 => HardwareTier::T4,
            m if m >= 7_500 => HardwareTier::T3,
            m if m >= 3_700 => HardwareTier::T2,
            _ => HardwareTier::T1,
        }
    }

    /// Stable 16-hex-char fingerprint of the hardware (not of its current
    /// load or battery level), keying auto-tune results per machine.
    pub fn fingerprint(&self) -> String {
        let gpus: Vec<String> = self
            .gpus
            .iter()
            .map(|g| format!("{}:{}", g.name, g.vram_mb.unwrap_or(0)))
            .collect();
        let key = format!(
            "{}|{}|{}|{}|{}|{}|{}",
            self.cpu_model,
            self.cpu_arch,
            self.cpu_cores,
            self.physical_cores,
            self.isa.join(","),
            // Round so a firmware/iGPU carve-out change doesn't change identity.
            (self.total_ram_mb + 512) / 1024,
            gpus.join(","),
        );
        hex::encode(Sha256::digest(key.as_bytes()))[..16].to_string()
    }
}

/// SIMD features that inference engines select kernels on.
fn detect_isa() -> Vec<String> {
    #[allow(unused_mut)]
    let mut isa: Vec<&str> = Vec::new();
    #[cfg(target_arch = "x86_64")]
    {
        macro_rules! probe {
            ($($f:tt),*) => { $( if std::arch::is_x86_feature_detected!($f) { isa.push($f); } )* };
        }
        probe!(
            "sse4.2", "avx", "avx2", "fma", "f16c", "avx512f", "avx512bw", "avx512vl"
        );
    }
    #[cfg(target_arch = "aarch64")]
    {
        macro_rules! probe {
            ($($f:tt),*) => { $( if std::arch::is_aarch64_feature_detected!($f) { isa.push($f); } )* };
        }
        probe!("neon", "fp16", "dotprod", "i8mm", "sve");
    }
    isa.into_iter().map(String::from).collect()
}

/// Physical P-/E-core counts on hybrid Intel CPUs (Linux exposes the two
/// PMUs as `cpu_core` / `cpu_atom`). `(None, None)` elsewhere.
fn detect_hybrid_cores() -> (Option<u32>, Option<u32>) {
    #[cfg(target_os = "linux")]
    {
        let count = |pmu: &str| {
            let list = std::fs::read_to_string(format!("/sys/devices/{pmu}/cpus")).ok()?;
            Some(physical_cores_in(&parse_cpu_list(&list)))
        };
        (count("cpu_core"), count("cpu_atom"))
    }
    #[cfg(not(target_os = "linux"))]
    {
        (None, None)
    }
}

/// Count distinct physical cores among `cpus` (SMT siblings share one).
#[cfg(target_os = "linux")]
fn physical_cores_in(cpus: &[u32]) -> u32 {
    let mut cores = std::collections::HashSet::new();
    for cpu in cpus {
        let siblings = std::fs::read_to_string(format!(
            "/sys/devices/system/cpu/cpu{cpu}/topology/thread_siblings_list"
        ))
        .unwrap_or_else(|_| cpu.to_string());
        cores.insert(siblings.trim().to_string());
    }
    cores.len() as u32
}

/// Parse a kernel CPU list like "0-3,8,10-11".
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn parse_cpu_list(s: &str) -> Vec<u32> {
    s.trim()
        .split(',')
        .filter_map(|part| match part.split_once('-') {
            Some((a, b)) => Some((a.parse().ok()?..=b.parse().ok()?).collect::<Vec<u32>>()),
            None => part.parse().ok().map(|n| vec![n]),
        })
        .flatten()
        .collect()
}

fn detect_battery() -> Option<BatteryState> {
    #[cfg(target_os = "linux")]
    {
        let entries = std::fs::read_dir("/sys/class/power_supply").ok()?;
        for e in entries.flatten() {
            let p = e.path();
            let read = |f: &str| std::fs::read_to_string(p.join(f)).ok();
            if read("type").as_deref().map(str::trim) != Some("Battery") {
                continue;
            }
            return Some(BatteryState {
                percent: read("capacity").and_then(|c| c.trim().parse().ok()),
                discharging: read("status").as_deref().map(str::trim) == Some("Discharging"),
            });
        }
        None
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

fn detect_gpus() -> Vec<GpuInfo> {
    let mut gpus = Vec::new();
    if let Some(out) = probe(
        "nvidia-smi",
        &[
            "--query-gpu=name,memory.total",
            "--format=csv,noheader,nounits",
        ],
    ) {
        gpus.extend(parse_nvidia_smi(&out));
    }
    #[cfg(target_os = "linux")]
    gpus.extend(amdgpu_sysfs());

    // Vulkan names everything else (Intel/AMD iGPUs, Apple via MoltenVK);
    // vendors already covered by the probes above are skipped.
    let (has_nvidia, has_amd) = (
        gpus.iter().any(|g| g.source == "cuda"),
        gpus.iter().any(|g| g.source == "amdgpu"),
    );
    if let Some(out) = probe("vulkaninfo", &["--summary"]) {
        for (vendor, g) in parse_vulkan_summary(&out) {
            let covered = (vendor == 0x10de && has_nvidia) || (vendor == 0x1002 && has_amd);
            if !covered && !gpus.iter().any(|x| x.name == g.name) {
                gpus.push(g);
            }
        }
    }
    gpus
}

fn parse_nvidia_smi(out: &str) -> Vec<GpuInfo> {
    out.lines()
        .filter_map(|l| {
            let (name, mem) = l.rsplit_once(',')?;
            Some(GpuInfo {
                name: name.trim().to_string(),
                vram_mb: mem.trim().parse().ok(),
                source: "cuda".into(),
                discrete: true,
            })
        })
        .collect()
}

/// AMD GPUs via the amdgpu driver's VRAM counter (what `rocm-smi` reads).
/// Cards with < 1 GB dedicated VRAM are APUs carving out system RAM.
#[cfg(target_os = "linux")]
fn amdgpu_sysfs() -> Vec<GpuInfo> {
    let Ok(entries) = std::fs::read_dir("/sys/class/drm") else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if !name.starts_with("card") || name.contains('-') {
            continue;
        }
        let dev = e.path().join("device");
        let Some(vram) = std::fs::read_to_string(dev.join("mem_info_vram_total"))
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
        else {
            continue;
        };
        let vram_mb = vram / (1024 * 1024);
        let pci = std::fs::read_to_string(dev.join("device")).unwrap_or_default();
        out.push(GpuInfo {
            name: format!("AMD GPU {}", pci.trim()),
            vram_mb: Some(vram_mb),
            source: "amdgpu".into(),
            discrete: vram_mb >= 1024,
        });
    }
    out
}

/// `(vendorID, gpu)` per physical device in `vulkaninfo --summary`; software
/// rasterizers (llvmpipe, `PHYSICAL_DEVICE_TYPE_CPU`) are dropped.
fn parse_vulkan_summary(out: &str) -> Vec<(u32, GpuInfo)> {
    let mut devices = Vec::new();
    let (mut vendor, mut kind, mut name) = (None, None, None);
    let mut flush =
        |vendor: &mut Option<u32>, kind: &mut Option<String>, name: &mut Option<String>| {
            if let (Some(v), Some(k), Some(n)) = (vendor.take(), kind.take(), name.take())
                && k != "PHYSICAL_DEVICE_TYPE_CPU"
            {
                devices.push((
                    v,
                    GpuInfo {
                        name: n,
                        vram_mb: None,
                        source: "vulkan".into(),
                        discrete: k == "PHYSICAL_DEVICE_TYPE_DISCRETE_GPU",
                    },
                ));
            }
        };
    for line in out.lines() {
        let line = line.trim();
        if line.starts_with("GPU") && line.ends_with(':') {
            flush(&mut vendor, &mut kind, &mut name);
        }
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let v = v.trim();
        match k.trim() {
            "vendorID" => vendor = u32::from_str_radix(v.trim_start_matches("0x"), 16).ok(),
            "deviceType" => kind = Some(v.to_string()),
            "deviceName" => name = Some(v.to_string()),
            _ => {}
        }
    }
    flush(&mut vendor, &mut kind, &mut name);
    devices
}

/// Run a probe tool if installed; `None` on absence, failure or a 3 s timeout
/// (a wedged GPU driver can hang `nvidia-smi`).
fn probe(cmd: &str, args: &[&str]) -> Option<String> {
    let mut child = Command::new(cmd)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    // Drain stdout on a thread so a chatty tool can't block on a full pipe.
    let mut stdout = child.stdout.take()?;
    let reader = std::thread::spawn(move || {
        let mut s = String::new();
        std::io::Read::read_to_string(&mut stdout, &mut s)
            .ok()
            .map(|_| s)
    });
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => return reader.join().ok()?,
            Ok(Some(_)) | Err(_) => return None,
            Ok(None) if Instant::now() > deadline => {
                let _ = child.kill();
                let _ = child.wait();
                debug!(cmd, "hardware probe timed out");
                return None;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn profile(ram_gb: u64, cores: u32, isa: &[&str], vram_mb: Option<u64>) -> HardwareProfile {
        HardwareProfile {
            total_ram_mb: ram_gb * 1024 - 400,
            cpu_cores: cores * 2,
            physical_cores: cores,
            isa: isa.iter().map(|s| s.to_string()).collect(),
            gpu_vram_mb: vram_mb,
            ..Default::default()
        }
    }

    #[test]
    fn tiers() {
        use HardwareTier::*;
        assert_eq!(profile(4, 4, &["avx2"], None).tier(), T0); // RAM
        assert_eq!(profile(16, 2, &["avx2"], None).tier(), T0); // cores
        assert_eq!(profile(16, 8, &["avx"], None).tier(), T0); // no AVX2
        assert_eq!(profile(8, 4, &["avx2"], None).tier(), T1);
        assert_eq!(profile(16, 10, &["avx2"], Some(2048)).tier(), T1); // small dGPU
        assert_eq!(profile(16, 8, &["avx2"], Some(4096)).tier(), T2);
        assert_eq!(profile(32, 8, &["avx2"], Some(8192)).tier(), T3);
        assert_eq!(profile(64, 16, &["avx2"], Some(24576)).tier(), T4);
        let mac = |gb| HardwareProfile {
            unified_memory: true,
            ..profile(gb, 8, &["neon"], None)
        };
        assert_eq!(
            (
                mac(8).tier(),
                mac(16).tier(),
                mac(32).tier(),
                mac(64).tier()
            ),
            (T1, T2, T3, T4)
        );
    }

    #[test]
    fn fingerprint_is_stable_and_ignores_load() {
        let a = profile(16, 8, &["avx2"], None);
        let b = HardwareProfile {
            available_ram_mb: 1234,
            battery: Some(BatteryState {
                percent: Some(5),
                discharging: true,
            }),
            ..a.clone()
        };
        assert_eq!(a.fingerprint(), b.fingerprint());
        assert_eq!(a.fingerprint().len(), 16);
        assert_ne!(
            a.fingerprint(),
            profile(32, 8, &["avx2"], None).fingerprint()
        );
    }

    #[test]
    fn parsers() {
        assert_eq!(parse_cpu_list("0-3,8,10-11\n"), vec![0, 1, 2, 3, 8, 10, 11]);
        let n = parse_nvidia_smi("NVIDIA GeForce RTX 3060, 12288\n");
        assert_eq!(
            (n[0].name.as_str(), n[0].vram_mb),
            ("NVIDIA GeForce RTX 3060", Some(12288))
        );

        let vk = "Devices:\n========\nGPU0:\n\tvendorID           = 0x8086\n\tdeviceType         = PHYSICAL_DEVICE_TYPE_INTEGRATED_GPU\n\tdeviceName         = Intel(R) Iris(R) Xe Graphics\nGPU1:\n\tvendorID           = 0x10005\n\tdeviceType         = PHYSICAL_DEVICE_TYPE_CPU\n\tdeviceName         = llvmpipe\n";
        let gpus = parse_vulkan_summary(vk);
        assert_eq!(gpus.len(), 1);
        assert_eq!(gpus[0].0, 0x8086);
        assert_eq!(gpus[0].1.name, "Intel(R) Iris(R) Xe Graphics");
        assert!(!gpus[0].1.discrete);
    }

    #[test]
    fn detect_returns_reasonable_values() {
        let hw = HardwareProfiler::detect();
        assert!(hw.total_ram_mb > 0 && hw.available_ram_mb <= hw.total_ram_mb);
        assert!(hw.cpu_cores >= 1 && !hw.cpu_model.is_empty() && !hw.cpu_arch.is_empty());
    }
}
