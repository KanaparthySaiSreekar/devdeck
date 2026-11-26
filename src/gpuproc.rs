//! GPU use from the kernel's GPU performance counters, per process and per adapter: the same
//! source as Task Manager's "GPU" and "Dedicated GPU memory" columns and its GPU graphs. The
//! graphics kernel keeps these figures itself, so reading them never touches the hardware and
//! doesn't wake a sleeping dGPU (unlike NVML, which also can't report per-process VRAM under
//! WDDM).

use crate::win::wide;
use std::collections::HashMap;
use std::ptr::{null, null_mut};
use windows_sys::Win32::System::Performance::*;

pub struct GpuProcs {
    query: PDH_HQUERY,
    dedicated: PDH_HCOUNTER,
    shared: PDH_HCOUNTER,
    util: PDH_HCOUNTER,
    adapter_dedicated: PDH_HCOUNTER,
    adapter_shared: PDH_HCOUNTER,
}
unsafe impl Send for GpuProcs {}

pub struct Engine {
    pub pid: u32,
    /// The adapter it belongs to (see adapters::luid_key).
    pub luid: u64,
    /// adapter + engine index, e.g. "luid_0x00000000_0x00011d03_phys_0_eng_3"
    pub key: String,
    /// "3D", "Compute_0", "Copy", "VideoDecode", ...
    pub kind: String,
    pub util: f64,
}

#[derive(Default)]
pub struct GpuSample {
    pub dedicated: HashMap<u32, u64>,
    pub shared: HashMap<u32, u64>,
    pub engines: Vec<Engine>,
    /// Per adapter (by LUID): dedicated and shared GPU memory in use, all processes.
    pub adapter_dedicated: HashMap<u64, u64>,
    pub adapter_shared: HashMap<u64, u64>,
}

impl GpuSample {
    /// Task Manager's GPU figure for a set of engines: each engine's utilization added up across
    /// processes, then the busiest engine, as (percent, engine type).
    pub fn busiest_engine(&self, mut keep: impl FnMut(&Engine) -> bool) -> Option<(f64, &str)> {
        let mut per_engine: HashMap<&str, (f64, &str)> = HashMap::new();
        for e in self.engines.iter().filter(|e| keep(e)) {
            per_engine.entry(e.key.as_str()).or_insert((0.0, e.kind.as_str())).0 += e.util;
        }
        per_engine.into_values().max_by(|a, b| a.0.total_cmp(&b.0)).map(|(u, k)| (u.min(100.0), k))
    }
}

impl GpuProcs {
    pub fn new() -> Option<GpuProcs> {
        unsafe {
            let mut q: PDH_HQUERY = null_mut();
            if PdhOpenQueryW(null(), 0, &mut q) != 0 {
                return None;
            }
            let add = |path: &str| {
                let mut c: PDH_HCOUNTER = null_mut();
                (PdhAddEnglishCounterW(q, wide(path).as_ptr(), 0, &mut c) == 0).then_some(c)
            };
            match (
                add(r"\GPU Process Memory(*)\Dedicated Usage"),
                add(r"\GPU Process Memory(*)\Shared Usage"),
                add(r"\GPU Engine(*)\Utilization Percentage"),
                add(r"\GPU Adapter Memory(*)\Dedicated Usage"),
                add(r"\GPU Adapter Memory(*)\Shared Usage"),
            ) {
                (Some(dedicated), Some(shared), Some(util), Some(adapter_dedicated), Some(adapter_shared)) => {
                    Some(GpuProcs { query: q, dedicated, shared, util, adapter_dedicated, adapter_shared })
                }
                _ => {
                    PdhCloseQuery(q);
                    None
                }
            }
        }
    }

    pub fn sample(&mut self) -> GpuSample {
        let mut out = GpuSample::default();
        if unsafe { PdhCollectQueryData(self.query) } != 0 {
            return out;
        }
        for (name, v) in read(self.dedicated, PDH_FMT_LARGE) {
            if let Some(pid) = pid_of(&name) {
                *out.dedicated.entry(pid).or_default() += v.max(0.0) as u64;
            }
        }
        for (name, v) in read(self.shared, PDH_FMT_LARGE) {
            if let Some(pid) = pid_of(&name) {
                *out.shared.entry(pid).or_default() += v.max(0.0) as u64;
            }
        }
        for (name, v) in read(self.util, PDH_FMT_DOUBLE) {
            let (Some(pid), Some(luid)) = (pid_of(&name), luid_of(&name)) else { continue };
            // pid_1234_luid_0x0_0x11d03_phys_0_eng_3_engtype_Compute_0
            let rest = name.splitn(3, '_').nth(2).unwrap_or("");
            let (key, kind) = rest.split_once("_engtype_").unwrap_or((rest, ""));
            out.engines.push(Engine { pid, luid, key: key.to_string(), kind: kind.to_string(), util: v });
        }
        // luid_0x00000000_0x00011d32_phys_0
        for (name, v) in read(self.adapter_dedicated, PDH_FMT_LARGE) {
            if let Some(luid) = luid_of(&name) {
                *out.adapter_dedicated.entry(luid).or_default() += v.max(0.0) as u64;
            }
        }
        for (name, v) in read(self.adapter_shared, PDH_FMT_LARGE) {
            if let Some(luid) = luid_of(&name) {
                *out.adapter_shared.entry(luid).or_default() += v.max(0.0) as u64;
            }
        }
        out
    }
}

impl Drop for GpuProcs {
    fn drop(&mut self) {
        unsafe { PdhCloseQuery(self.query) };
    }
}

fn pid_of(name: &str) -> Option<u32> {
    name.strip_prefix("pid_")?.split('_').next()?.parse().ok()
}

/// "..._luid_0x00000000_0x00011D32_..." -> 0x00000000_00011d32
fn luid_of(name: &str) -> Option<u64> {
    let i = name.find("luid_0x")?;
    let mut parts = name[i + 7..].splitn(3, '_');
    let high = u32::from_str_radix(parts.next()?, 16).ok()?;
    let low = u32::from_str_radix(parts.next()?.strip_prefix("0x")?, 16).ok()?;
    Some(((high as u64) << 32) | low as u64)
}

/// Every instance of a wildcard counter as (instance name, value). Rate counters such as
/// utilization have no value on the first collection; those items are skipped.
pub fn read(counter: PDH_HCOUNTER, fmt: u32) -> Vec<(String, f64)> {
    let mut out = Vec::new();
    unsafe {
        for _ in 0..3 {
            let (mut size, mut count) = (0u32, 0u32);
            if PdhGetFormattedCounterArrayW(counter, fmt, &mut size, &mut count, null_mut()) != PDH_MORE_DATA {
                return out;
            }
            let mut buf = vec![0u64; size as usize / 8 + 1];
            let items = buf.as_mut_ptr() as *mut PDH_FMT_COUNTERVALUE_ITEM_W;
            let r = PdhGetFormattedCounterArrayW(counter, fmt, &mut size, &mut count, items);
            if r == PDH_MORE_DATA {
                continue; // a process appeared between the two calls
            }
            if r != 0 {
                return out;
            }
            for i in 0..count as usize {
                let it = &*items.add(i);
                if it.FmtValue.CStatus != PDH_CSTATUS_VALID_DATA && it.FmtValue.CStatus != PDH_CSTATUS_NEW_DATA {
                    continue;
                }
                let mut len = 0usize;
                while *it.szName.add(len) != 0 {
                    len += 1;
                }
                let name = String::from_utf16_lossy(std::slice::from_raw_parts(it.szName, len));
                let v = if fmt == PDH_FMT_LARGE { it.FmtValue.Anonymous.largeValue as f64 } else { it.FmtValue.Anonymous.doubleValue };
                out.push((name, v));
            }
            return out;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn instance_names() {
        let engine = "pid_1234_luid_0x00000000_0x00011D32_phys_0_eng_3_engtype_Compute_0";
        assert_eq!(pid_of(engine), Some(1234));
        assert_eq!(luid_of(engine), Some(0x0001_1d32));
        assert_eq!(pid_of("luid_0x00000000_0x00011d32_phys_0"), None);
        assert_eq!(luid_of("luid_0x00000000_0x00011d32_phys_0"), Some(0x0001_1d32));
        assert_eq!(luid_of("luid_0x00000001_0x0000abcd_phys_0_part_0"), Some(0x1_0000_abcd));
        assert_eq!(luid_of("_Total"), None);
        assert_eq!(luid_of("luid_0xzz_0x1"), None);
    }

    fn eng(pid: u32, luid: u64, idx: u32, kind: &str, util: f64) -> Engine {
        Engine { pid, luid, key: format!("luid_{luid:x}_phys_0_eng_{idx}"), kind: kind.into(), util }
    }

    #[test]
    fn busiest_engine_adds_processes_up_per_engine() {
        let s = GpuSample {
            engines: vec![
                eng(1, 0xa, 0, "3D", 30.0),
                eng(2, 0xa, 0, "3D", 50.0),
                eng(1, 0xa, 3, "Compute_0", 60.0),
                eng(3, 0xb, 0, "3D", 90.0),
            ],
            ..GpuSample::default()
        };
        // adapter a: 3D is 30 + 50 = 80, beats Compute_0 at 60
        assert_eq!(s.busiest_engine(|e| e.luid == 0xa), Some((80.0, "3D")));
        // only process 1 on adapter a: its compute work is the busiest
        assert_eq!(s.busiest_engine(|e| e.luid == 0xa && e.pid == 1), Some((60.0, "Compute_0")));
        // every adapter: b's 3D engine is a different engine from a's, not added to it
        assert_eq!(s.busiest_engine(|_| true), Some((90.0, "3D")));
        assert_eq!(s.busiest_engine(|e| e.luid == 0xc), None);
    }

    #[test]
    fn busiest_engine_tops_out_at_100() {
        let s = GpuSample { engines: vec![eng(1, 0xa, 0, "3D", 70.0), eng(2, 0xa, 0, "3D", 45.0)], ..GpuSample::default() };
        assert_eq!(s.busiest_engine(|_| true), Some((100.0, "3D")));
    }
}
