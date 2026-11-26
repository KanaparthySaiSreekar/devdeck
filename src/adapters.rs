//! The machine's GPUs as the graphics kernel lists them: name, discrete or integrated, how
//! much dedicated memory each has, and whether the device is powered right now.
//!
//! Everything here is answered from state the kernel and Plug and Play already hold (adapter
//! registry info, segment sizes, the device's last power transition), so none of it wakes a
//! sleeping dGPU. Live temperature, power and clock come from NVML instead (gpu.rs).

use std::ffi::c_void;
use std::mem::size_of;
use std::ptr::null_mut;
use windows_sys::Wdk::Graphics::Direct3D::*;
use windows_sys::Win32::Devices::DeviceAndDriverInstallation::{CM_Get_DevNode_PropertyW, CM_Locate_DevNodeW, CM_LOCATE_DEVNODE_NORMAL, CR_SUCCESS};
use windows_sys::Win32::Devices::Properties::{DEVPKEY_Device_PowerData, DEVPROPTYPE};
use windows_sys::Win32::Foundation::LUID;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Kind {
    Discrete,
    Integrated,
    Other,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Discrete => "discrete",
            Kind::Integrated => "integrated",
            Kind::Other => "gpu",
        }
    }
}

#[derive(Clone)]
pub struct Adapter {
    /// LUID as one number, the same one in the GPU performance counters' instance names.
    pub luid: u64,
    pub name: String,
    pub kind: Kind,
    /// Dedicated video memory (VRAM, or an iGPU's carve-out of system RAM).
    pub vram_total: u64,
    /// PnP device instance id (nul-terminated), for reading the power state.
    instance: Option<Vec<u16>>,
}

pub fn luid_key(l: LUID) -> u64 {
    ((l.HighPart as u32 as u64) << 32) | l.LowPart as u64
}

fn query<T>(adapter: u32, ty: KMTQUERYADAPTERINFOTYPE, out: &mut T) -> bool {
    let mut q = D3DKMT_QUERYADAPTERINFO {
        hAdapter: adapter,
        Type: ty,
        pPrivateDriverData: out as *mut T as *mut c_void,
        PrivateDriverDataSize: size_of::<T>() as u32,
    };
    unsafe { D3DKMTQueryAdapterInfo(&mut q) >= 0 }
}

fn from_wide(s: &[u16]) -> String {
    let n = s.iter().position(|&c| c == 0).unwrap_or(s.len());
    String::from_utf16_lossy(&s[..n]).trim().to_string()
}

/// The device instance id behind an adapter (`PCI\VEN_10DE&DEV_28A0&...\4&24464c64&0&0009`).
/// The kernel hands back a registry key under `...\Enum\` (its `Device Parameters` subkey);
/// the instance id is the three parts after `Enum`.
fn pnp_instance(adapter: u32) -> Option<Vec<u16>> {
    let mut buf = vec![0u16; 1024];
    let mut cch = buf.len() as u32;
    let mut k = D3DKMT_QUERY_PHYSICAL_ADAPTER_PNP_KEY {
        PhysicalAdapterIndex: 0,
        PnPKeyType: D3DKMT_PNP_KEY_HARDWARE,
        pDest: buf.as_mut_ptr(),
        pCchDest: &mut cch,
    };
    if !query(adapter, KMTQAITYPE_PHYSICALADAPTERPNPKEY, &mut k) {
        return None;
    }
    instance_from_key(&from_wide(&buf)).map(|id| id.encode_utf16().chain(Some(0)).collect())
}

fn instance_from_key(key: &str) -> Option<String> {
    let after = match key.to_ascii_lowercase().rfind("\\enum\\") {
        Some(i) => &key[i + 6..],
        None => key,
    };
    let parts: Vec<&str> = after.split('\\').take(3).collect();
    (parts.len() == 3 && parts.iter().all(|p| !p.is_empty())).then(|| parts.join("\\"))
}

/// Every GPU that renders, discrete ones first. Software adapters (Microsoft Basic Render
/// Driver) are left out.
pub fn enumerate() -> Vec<Adapter> {
    let mut out = Vec::new();
    unsafe {
        let mut e = D3DKMT_ENUMADAPTERS2 { NumAdapters: 0, pAdapters: null_mut() };
        if D3DKMTEnumAdapters2(&mut e) < 0 || e.NumAdapters == 0 {
            return out;
        }
        let mut list = vec![D3DKMT_ADAPTERINFO::default(); e.NumAdapters as usize + 4];
        e.NumAdapters = list.len() as u32;
        e.pAdapters = list.as_mut_ptr();
        if D3DKMTEnumAdapters2(&mut e) < 0 {
            return out;
        }
        list.truncate(e.NumAdapters as usize);
        for a in &list {
            let mut ty = D3DKMT_ADAPTERTYPE::default();
            let bits = if query(a.hAdapter, KMTQAITYPE_ADAPTERTYPE, &mut ty) { ty.Anonymous.Value } else { 0 };
            // D3DKMT_ADAPTERTYPE: RenderSupported, DisplaySupported, SoftwareDevice, PostDevice,
            // HybridDiscrete, HybridIntegrated, ...
            let (render, software) = (bits & 1 != 0, bits & 4 != 0);
            let kind = if bits & 0x10 != 0 {
                Kind::Discrete
            } else if bits & 0x20 != 0 {
                Kind::Integrated
            } else {
                Kind::Other
            };
            let mut reg = D3DKMT_ADAPTERREGISTRYINFO::default();
            let name = if query(a.hAdapter, KMTQAITYPE_ADAPTERREGISTRYINFO, &mut reg) { from_wide(&reg.AdapterString) } else { String::new() };
            let mut seg = D3DKMT_SEGMENTSIZEINFO::default();
            query(a.hAdapter, KMTQAITYPE_GETSEGMENTSIZE, &mut seg);
            let instance = pnp_instance(a.hAdapter);
            D3DKMTCloseAdapter(&D3DKMT_CLOSEADAPTER { hAdapter: a.hAdapter });
            if !render || software {
                continue;
            }
            out.push(Adapter {
                luid: luid_key(a.AdapterLuid),
                name: if name.is_empty() { "GPU".into() } else { name },
                kind,
                vram_total: seg.DedicatedVideoMemorySize,
                instance,
            });
        }
    }
    out.sort_by_key(|a| a.kind);
    out
}

impl Adapter {
    pub fn is_nvidia(&self) -> bool {
        self.name.to_ascii_lowercase().contains("nvidia")
    }

    /// The device's current power state from Plug and Play: 0 = D0 (on) ... 3 = D3 (off, e.g. an
    /// Optimus dGPU with nothing to do). Read from what Windows already recorded, so asking
    /// doesn't power the device up.
    pub fn power_state(&self) -> Option<u8> {
        let inst = self.instance.as_ref()?;
        unsafe {
            let mut node = 0u32;
            if CM_Locate_DevNodeW(&mut node, inst.as_ptr(), CM_LOCATE_DEVNODE_NORMAL) != CR_SUCCESS {
                return None;
            }
            // CM_POWER_DATA: PD_Size, then PD_MostRecentPowerState (1 = D0 ... 4 = D3)
            let mut buf = [0u32; 16];
            let mut size = (buf.len() * 4) as u32;
            let mut ty: DEVPROPTYPE = 0;
            let r = CM_Get_DevNode_PropertyW(node, &DEVPKEY_Device_PowerData, &mut ty, buf.as_mut_ptr() as *mut u8, &mut size, 0);
            if r != CR_SUCCESS || size < 8 {
                return None;
            }
            (1..=4).contains(&buf[1]).then(|| (buf[1] - 1) as u8)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn instance_id_from_the_kernels_registry_key() {
        let id = r"PCI\VEN_10DE&DEV_28A0&SUBSYS_8BCA103C&REV_A1\4&24464c64&0&0009";
        let key = format!(r"\Registry\Machine\SYSTEM\ControlSet001\Enum\{id}\Device Parameters");
        assert_eq!(instance_from_key(&key).as_deref(), Some(id));
        assert_eq!(instance_from_key(&format!(r"\REGISTRY\MACHINE\SYSTEM\CurrentControlSet\ENUM\{id}")).as_deref(), Some(id));
        assert_eq!(instance_from_key(id).as_deref(), Some(id));
        assert_eq!(instance_from_key(r"\Registry\Machine\SYSTEM\ControlSet001\Enum\PCI"), None);
        assert_eq!(instance_from_key(""), None);
    }

    #[test]
    fn luid_matches_the_counter_instance_names() {
        // the counters name this adapter luid_0x00000000_0x00011d32
        assert_eq!(luid_key(LUID { LowPart: 0x0001_1d32, HighPart: 0 }), 0x0001_1d32);
        assert_eq!(luid_key(LUID { LowPart: 0xabcd, HighPart: 1 }), 0x1_0000_abcd);
        assert_eq!(luid_key(LUID { LowPart: 0, HighPart: -1 }), 0xffff_ffff_0000_0000);
    }

    /// `cargo test probe_adapters -- --ignored --nocapture` prints what DevDeck sees.
    #[test]
    #[ignore]
    fn probe_adapters() {
        let mut counters = crate::gpuproc::GpuProcs::new().expect("GPU counters");
        counters.sample(); // utilization is a rate: the first collection has none
        std::thread::sleep(std::time::Duration::from_secs(1));
        let s = counters.sample();
        for a in super::enumerate() {
            let inst = a.instance.as_ref().map(|w| String::from_utf16_lossy(&w[..w.len() - 1]));
            println!("{:016x} {:?} {} vram={} D{:?} {:?}", a.luid, a.kind.as_str(), a.name, a.vram_total, a.power_state(), inst);
            println!(
                "    busiest {:?}, dedicated {} shared {}",
                s.busiest_engine(|e| e.luid == a.luid),
                s.adapter_dedicated.get(&a.luid).copied().unwrap_or(0),
                s.adapter_shared.get(&a.luid).copied().unwrap_or(0)
            );
        }
    }
}
