//! NVIDIA GPU readings through nvml.dll (shipped with the driver), loaded at runtime.
//!
//! Only polled while the dGPU is busy anyway or a project marked `"gpu": true` is running
//! (deck.rs decides): on an Optimus laptop, asking the dGPU anything wakes it, and a widget
//! must not keep it out of its sleep state. Load and memory come from the kernel's counters
//! instead (gpuproc.rs), which are always safe to read.

use serde::Serialize;
use std::ffi::c_void;
use std::time::{Duration, Instant};

use crate::win::wide;
use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};

#[derive(Serialize, Clone, Default)]
#[serde(rename_all = "camelCase")]
pub struct GpuSnap {
    pub util: u32,
    pub mem_used: u64,
    pub mem_total: u64,
    pub temp: u32,
    pub power_w: f32,
    pub clock_mhz: u32,
}

type FnVoid = unsafe extern "C" fn() -> i32;
type FnHandle = unsafe extern "C" fn(u32, *mut *mut c_void) -> i32;
type FnUtil = unsafe extern "C" fn(*mut c_void, *mut [u32; 2]) -> i32;
type FnMem = unsafe extern "C" fn(*mut c_void, *mut [u64; 3]) -> i32;
type FnU32Arg = unsafe extern "C" fn(*mut c_void, i32, *mut u32) -> i32;
type FnU32 = unsafe extern "C" fn(*mut c_void, *mut u32) -> i32;

struct Api {
    init: FnVoid,
    shutdown: FnVoid,
    handle: FnHandle,
    util: FnUtil,
    mem: FnMem,
    temp: FnU32Arg,
    power: FnU32,
    clock: FnU32Arg,
}

pub struct Gpu {
    api: Option<Api>,
    load_failed: bool,
    dev: *mut c_void,
    active: bool,
    last_wanted: Option<Instant>,
}
unsafe impl Send for Gpu {}

fn load() -> Option<Api> {
    unsafe {
        let mut lib = LoadLibraryW(wide("nvml.dll").as_ptr());
        if lib.is_null() {
            lib = LoadLibraryW(wide(r"C:\Program Files\NVIDIA Corporation\NVSMI\nvml.dll").as_ptr());
        }
        if lib.is_null() {
            return None;
        }
        macro_rules! sym {
            ($name:literal) => {
                std::mem::transmute(GetProcAddress(lib, concat!($name, "\0").as_ptr())?)
            };
        }
        Some(Api {
            init: sym!("nvmlInit_v2"),
            shutdown: sym!("nvmlShutdown"),
            handle: sym!("nvmlDeviceGetHandleByIndex_v2"),
            util: sym!("nvmlDeviceGetUtilizationRates"),
            mem: sym!("nvmlDeviceGetMemoryInfo"),
            temp: sym!("nvmlDeviceGetTemperature"),
            power: sym!("nvmlDeviceGetPowerUsage"),
            clock: sym!("nvmlDeviceGetClockInfo"),
        })
    }
}

impl Gpu {
    pub fn new() -> Gpu {
        Gpu { api: None, load_failed: false, dev: std::ptr::null_mut(), active: false, last_wanted: None }
    }

    /// Read the GPU if `wanted`; let NVML go 15 s after the last GPU project stops.
    pub fn sample(&mut self, wanted: bool) -> Option<GpuSnap> {
        if wanted {
            self.last_wanted = Some(Instant::now());
        } else {
            if self.active && self.last_wanted.map_or(true, |t| t.elapsed() > Duration::from_secs(15)) {
                if let Some(api) = &self.api {
                    unsafe { (api.shutdown)() };
                }
                self.active = false;
            }
            return None;
        }
        if self.api.is_none() && !self.load_failed {
            self.api = load();
            self.load_failed = self.api.is_none();
        }
        let api = self.api.as_ref()?;
        unsafe {
            if !self.active {
                if (api.init)() != 0 || (api.handle)(0, &mut self.dev) != 0 {
                    return None;
                }
                self.active = true;
            }
            let mut s = GpuSnap::default();
            let mut u = [0u32; 2];
            if (api.util)(self.dev, &mut u) == 0 {
                s.util = u[0];
            }
            let mut m = [0u64; 3]; // total, free, used
            if (api.mem)(self.dev, &mut m) == 0 {
                s.mem_total = m[0];
                s.mem_used = m[2];
            }
            (api.temp)(self.dev, 0, &mut s.temp);
            let mut mw = 0u32;
            if (api.power)(self.dev, &mut mw) == 0 {
                s.power_w = mw as f32 / 1000.0;
            }
            (api.clock)(self.dev, 0, &mut s.clock_mhz);
            Some(s)
        }
    }
}
