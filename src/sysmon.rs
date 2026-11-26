//! Machine-wide meters for the strip at the top of the widget, besides CPU load and RAM
//! (deck.rs) and the GPUs (adapters.rs, gpuproc.rs, gpu.rs): CPU speed and temperature, disk
//! and network throughput.

use crate::gpuproc::read as counter_array;
use crate::win::wide;
use std::collections::HashMap;
use std::ffi::c_void;
use std::mem::zeroed;
use std::ptr::{null, null_mut};
use std::time::{Duration, Instant};
use windows_sys::Win32::NetworkManagement::IpHelper::{FreeMibTable, GetIfEntry2, GetIfTable2, MIB_IF_ROW2, MIB_IF_TABLE2};
use windows_sys::Win32::NetworkManagement::Ndis::IfOperStatusUp;
use windows_sys::Win32::System::Performance::*;

/// "% Processor Performance" goes past 100 while the CPU boosts; PDH caps it unless asked not to.
const PDH_FMT_NOCAP100: u32 = 0x8000;

#[derive(Default)]
pub struct Reading {
    /// Effective clock across all cores, Task Manager's "Speed".
    pub cpu_mhz: Option<u32>,
    /// The hottest ACPI thermal zone, and which zone that was.
    pub temp_c: Option<f32>,
    pub temp_zone: String,
    pub disk_r: f64,
    pub disk_w: f64,
    /// Share of the time the disks were busy (Task Manager's "Active time").
    pub disk_active: f32,
    pub net_rx: f64,
    pub net_tx: f64,
}

pub struct SysMon {
    query: PDH_HQUERY,
    perf: Option<PDH_HCOUNTER>,
    freq: Option<PDH_HCOUNTER>,
    disk_r: Option<PDH_HCOUNTER>,
    disk_w: Option<PDH_HCOUNTER>,
    disk_idle: Option<PDH_HCOUNTER>,
    thermal: Option<PDH_HCOUNTER>,
    /// Physical network adapters (interface LUIDs). Listing every interface costs ~8 ms, so
    /// that happens once a minute (to notice a USB adapter); each tick reads just these.
    nics: Vec<u64>,
    nics_listed: Option<Instant>,
    net_prev: Option<(Instant, HashMap<u64, (u64, u64)>)>,
}
unsafe impl Send for SysMon {}

impl SysMon {
    /// Any counter this Windows doesn't have just leaves its meter empty.
    pub fn new() -> SysMon {
        let mut q: PDH_HQUERY = null_mut();
        if unsafe { PdhOpenQueryW(null(), 0, &mut q) } != 0 {
            q = null_mut();
        }
        let add = |path: &str| -> Option<PDH_HCOUNTER> {
            if q.is_null() {
                return None;
            }
            let mut c: PDH_HCOUNTER = null_mut();
            (unsafe { PdhAddEnglishCounterW(q, wide(path).as_ptr(), 0, &mut c) } == 0).then_some(c)
        };
        SysMon {
            perf: add(r"\Processor Information(_Total)\% Processor Performance"),
            freq: add(r"\Processor Information(_Total)\Processor Frequency"),
            disk_r: add(r"\PhysicalDisk(_Total)\Disk Read Bytes/sec"),
            disk_w: add(r"\PhysicalDisk(_Total)\Disk Write Bytes/sec"),
            disk_idle: add(r"\PhysicalDisk(_Total)\% Idle Time"),
            thermal: add(r"\Thermal Zone Information(*)\High Precision Temperature"),
            query: q,
            nics: Vec::new(),
            nics_listed: None,
            net_prev: None,
        }
    }

    /// Rates are per second since the last call; the first call has none yet.
    pub fn sample(&mut self) -> Reading {
        let mut r = Reading::default();
        if !self.query.is_null() && unsafe { PdhCollectQueryData(self.query) } == 0 {
            if let (Some(perf), Some(base)) = (value(self.perf), value(self.freq)) {
                if perf > 0.0 && base > 0.0 {
                    r.cpu_mhz = Some((perf * base / 100.0).round() as u32);
                }
            }
            r.disk_r = value(self.disk_r).unwrap_or(0.0).max(0.0);
            r.disk_w = value(self.disk_w).unwrap_or(0.0).max(0.0);
            r.disk_active = value(self.disk_idle).map_or(0.0, |idle| (100.0 - idle).clamp(0.0, 100.0) as f32);
            if let Some((c, zone)) = self.thermal.and_then(|c| hottest(counter_array(c, PDH_FMT_DOUBLE))) {
                r.temp_c = Some(c);
                r.temp_zone = zone;
            }
        }

        if self.nics_listed.is_none_or(|t| t.elapsed() > Duration::from_secs(60)) {
            self.nics = physical_nics();
            self.nics_listed = Some(Instant::now());
        }
        let now = Instant::now();
        let cur = octets(&self.nics);
        if let Some((then, prev)) = &self.net_prev {
            let dt = now.duration_since(*then).as_secs_f64().max(0.05);
            for (luid, (rx, tx)) in &cur {
                if let Some((prx, ptx)) = prev.get(luid) {
                    r.net_rx += rx.saturating_sub(*prx) as f64 / dt;
                    r.net_tx += tx.saturating_sub(*ptx) as f64 / dt;
                }
            }
        }
        self.net_prev = Some((now, cur));
        r
    }
}

impl Drop for SysMon {
    fn drop(&mut self) {
        if !self.query.is_null() {
            unsafe { PdhCloseQuery(self.query) };
        }
    }
}

/// The hottest thermal zone as (°C, zone name) from ("\_TZ.TSZ0", tenths of a kelvin) pairs.
/// A zone with no sensor behind it reads 0, and anything outside 5..150 °C is no reading.
fn hottest(zones: Vec<(String, f64)>) -> Option<(f32, String)> {
    zones
        .into_iter()
        .map(|(name, v)| ((v / 10.0 - 273.15) as f32, name))
        .filter(|(c, _)| (5.0..150.0).contains(c))
        .max_by(|a, b| a.0.total_cmp(&b.0))
        .map(|(c, name)| (c, name.rsplit('.').next().unwrap_or(&name).to_uppercase()))
}

fn value(c: Option<PDH_HCOUNTER>) -> Option<f64> {
    unsafe {
        let mut v: PDH_FMT_COUNTERVALUE = zeroed();
        if PdhGetFormattedCounterValue(c?, PDH_FMT_DOUBLE | PDH_FMT_NOCAP100, null_mut(), &mut v) != 0 {
            return None;
        }
        (v.CStatus == PDH_CSTATUS_VALID_DATA || v.CStatus == PDH_CSTATUS_NEW_DATA).then(|| v.Anonymous.doubleValue)
    }
}

/// The physical network adapters, connected or not. Only hardware interfaces count, and not
/// the NDIS filters stacked on them, so every byte is counted once: a VPN tunnel such as
/// Tailscale carries traffic that also crosses Wi-Fi.
fn physical_nics() -> Vec<u64> {
    let mut out = Vec::new();
    unsafe {
        let mut t: *mut MIB_IF_TABLE2 = null_mut();
        if GetIfTable2(&mut t) != 0 || t.is_null() {
            return out;
        }
        let rows = std::ptr::addr_of!((*t).Table) as *const MIB_IF_ROW2;
        for i in 0..(*t).NumEntries as usize {
            let row = &*rows.add(i);
            // InterfaceAndOperStatusFlags: bit 0 HardwareInterface, bit 1 FilterInterface
            let flags = row.InterfaceAndOperStatusFlags._bitfield;
            if flags & 1 != 0 && flags & 2 == 0 {
                out.push(row.InterfaceLuid.Value);
            }
        }
        FreeMibTable(t as *const c_void);
    }
    out
}

/// Bytes in and out so far on each of `nics` that is up.
fn octets(nics: &[u64]) -> HashMap<u64, (u64, u64)> {
    let mut out = HashMap::new();
    for &luid in nics {
        unsafe {
            let mut row: MIB_IF_ROW2 = zeroed();
            row.InterfaceLuid.Value = luid;
            if GetIfEntry2(&mut row) == 0 && row.OperStatus == IfOperStatusUp {
                out.insert(luid, (row.InOctets, row.OutOctets));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    #[test]
    fn hottest_zone_in_celsius() {
        let z = |n: &str, v: f64| (n.to_string(), v);
        // what this laptop reports: TSZ0 tracks the CPU, TZ01 has no sensor
        let (c, zone) = super::hottest(vec![z(r"\_TZ.TSZ0", 3612.0), z(r"\_TZ.TSZ2", 2932.0), z(r"\_TZ.TZ01", 0.0)]).unwrap();
        assert!((c - 88.05).abs() < 0.01, "{c}");
        assert_eq!(zone, "TSZ0");
        assert_eq!(super::hottest(vec![z(r"\_tz.cpuz", 3532.0)]).unwrap().1, "CPUZ");
        assert!(super::hottest(vec![z(r"\_TZ.TZ01", 0.0)]).is_none());
        assert!(super::hottest(vec![z(r"\_TZ.BAD", 9999.0)]).is_none(), "727 °C is not a reading");
        assert!(super::hottest(Vec::new()).is_none());
    }

    /// `cargo test probe_cost -- --ignored --nocapture`: CPU time of each part of a tick.
    #[test]
    #[ignore]
    fn probe_cost() {
        use std::time::Instant;
        let mut sys = super::SysMon::new();
        let mut gpu = crate::gpuproc::GpuProcs::new().unwrap();
        let adapters = crate::adapters::enumerate();
        let (mut a, mut b, mut c, mut d) = (0f64, 0f64, 0f64, 0f64);
        for _ in 0..10 {
            let t = Instant::now();
            sys.sample();
            a += t.elapsed().as_secs_f64();
            let t = Instant::now();
            gpu.sample();
            b += t.elapsed().as_secs_f64();
            let t = Instant::now();
            for ad in &adapters {
                ad.power_state();
            }
            c += t.elapsed().as_secs_f64();
            let t = Instant::now();
            crate::win::process_snapshot();
            crate::win::listeners();
            d += t.elapsed().as_secs_f64();
            std::thread::sleep(std::time::Duration::from_millis(500));
        }
        println!("per tick: sysmon {:.2} ms, gpu counters {:.2} ms, power states {:.2} ms, processes+listeners {:.2} ms", a * 100.0, b * 100.0, c * 100.0, d * 100.0);
        let t = Instant::now();
        for _ in 0..10 {
            super::octets(&sys.nics);
        }
        println!("  of which network ({} adapters) {:.2} ms", sys.nics.len(), t.elapsed().as_secs_f64() * 100.0);
        let t = Instant::now();
        for _ in 0..10 {
            unsafe { windows_sys::Win32::System::Performance::PdhCollectQueryData(sys.query) };
        }
        println!("  of which counters {:.2} ms", t.elapsed().as_secs_f64() * 100.0);
    }

    /// `cargo test probe_sysmon -- --ignored --nocapture` prints two seconds of readings.
    #[test]
    #[ignore]
    fn probe_sysmon() {
        let mut m = super::SysMon::new();
        for _ in 0..3 {
            let r = m.sample();
            println!(
                "cpu {:?} MHz, {:?} °C ({}), disk r {:.0} w {:.0} B/s active {:.1}%, net rx {:.0} tx {:.0} B/s, {} adapters",
                r.cpu_mhz,
                r.temp_c,
                r.temp_zone,
                r.disk_r,
                r.disk_w,
                r.disk_active,
                r.net_rx,
                r.net_tx,
                m.nics.len()
            );
            std::thread::sleep(std::time::Duration::from_secs(1));
        }
    }
}
