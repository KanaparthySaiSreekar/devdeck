//! Thin Win32 layer: job objects (one per server, so the whole process tree starts,
//! is measured and dies together), the process/thread/TCP tables, and shell helpers.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::c_void;
use std::io;
use std::mem::{size_of, zeroed};
use std::os::windows::io::AsRawHandle;
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::NetworkManagement::IpHelper::*;
use windows_sys::Win32::Networking::WinSock::{AF_INET, AF_INET6};
use windows_sys::Win32::System::Diagnostics::ToolHelp::*;
use windows_sys::Win32::System::JobObjects::*;
use windows_sys::Win32::System::SystemInformation::*;
use windows_sys::Win32::System::Threading::*;
use windows_sys::Win32::UI::Shell::ShellExecuteW;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

pub const CREATE_NO_WINDOW_FLAG: u32 = CREATE_NO_WINDOW;

pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

fn ft(f: FILETIME) -> u64 {
    ((f.dwHighDateTime as u64) << 32) | f.dwLowDateTime as u64
}

/// Owned kernel handle.
struct Handle(HANDLE);
impl Drop for Handle {
    fn drop(&mut self) {
        if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
            unsafe { CloseHandle(self.0) };
        }
    }
}
fn open_process(pid: u32, access: u32) -> Option<Handle> {
    let h = unsafe { OpenProcess(access, 0, pid) };
    if h.is_null() {
        None
    } else {
        Some(Handle(h))
    }
}

// ---------------------------------------------------------------- jobs

/// A job object with KILL_ON_JOB_CLOSE: dropping it (or DevDeck exiting, even by a
/// crash) ends every process in it, so a server can never outlive the widget.
pub struct Job(HANDLE);
unsafe impl Send for Job {}

#[derive(Default, Clone, Copy)]
pub struct JobAcct {
    pub cpu_100ns: u64,
    pub active: u32,
    pub total: u32,
    pub faults: u32,
    pub io_read: u64,
    pub io_write: u64,
}

impl Job {
    pub fn new() -> io::Result<Job> {
        unsafe {
            let h = CreateJobObjectW(null(), null());
            if h.is_null() {
                return Err(io::Error::last_os_error());
            }
            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = zeroed();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let ok = SetInformationJobObject(
                h,
                JobObjectExtendedLimitInformation,
                &info as *const _ as *const c_void,
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            );
            if ok == 0 {
                let e = io::Error::last_os_error();
                CloseHandle(h);
                return Err(e);
            }
            Ok(Job(h))
        }
    }

    pub fn terminate(&self) {
        unsafe { TerminateJobObject(self.0, 1) };
    }

    pub fn accounting(&self) -> Option<JobAcct> {
        unsafe {
            let mut a: JOBOBJECT_BASIC_AND_IO_ACCOUNTING_INFORMATION = zeroed();
            let ok = QueryInformationJobObject(
                self.0,
                JobObjectBasicAndIoAccountingInformation,
                &mut a as *mut _ as *mut c_void,
                size_of::<JOBOBJECT_BASIC_AND_IO_ACCOUNTING_INFORMATION>() as u32,
                null_mut(),
            );
            if ok == 0 {
                return None;
            }
            Some(JobAcct {
                cpu_100ns: (a.BasicInfo.TotalUserTime + a.BasicInfo.TotalKernelTime) as u64,
                active: a.BasicInfo.ActiveProcesses,
                total: a.BasicInfo.TotalProcesses,
                faults: a.BasicInfo.TotalPageFaultCount,
                io_read: a.IoInfo.ReadTransferCount,
                io_write: a.IoInfo.WriteTransferCount,
            })
        }
    }

    /// Highest committed memory the job has had at once.
    pub fn peak_commit(&self) -> u64 {
        unsafe {
            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = zeroed();
            let ok = QueryInformationJobObject(
                self.0,
                JobObjectExtendedLimitInformation,
                &mut info as *mut _ as *mut c_void,
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                null_mut(),
            );
            if ok == 0 {
                0
            } else {
                info.PeakJobMemoryUsed as u64
            }
        }
    }

    /// Every live process in the job: the exact process tree, no parent-pid guessing.
    pub fn pids(&self) -> Vec<u32> {
        // JOBOBJECT_BASIC_PROCESS_ID_LIST: two u32 counts, then a usize array.
        let mut buf = vec![0usize; 1 + 1024];
        let ok = unsafe {
            QueryInformationJobObject(
                self.0,
                JobObjectBasicProcessIdList,
                buf.as_mut_ptr() as *mut c_void,
                (buf.len() * size_of::<usize>()) as u32,
                null_mut(),
            )
        };
        if ok == 0 {
            return Vec::new();
        }
        let in_list = ((buf[0] >> 32) as usize).min(buf.len() - 1);
        buf[1..1 + in_list].iter().map(|&p| p as u32).collect()
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.0) };
    }
}

/// Starts `cmdline` through cmd.exe with no console window, stdout+stderr into `log`,
/// suspended until it is inside a fresh job (so not even its first child can escape).
pub fn spawn(cmdline: &str, dir: &Path, env: &BTreeMap<String, String>, log: &Path) -> io::Result<(Job, Child)> {
    let job = Job::new()?;
    let out = std::fs::File::create(log)?;
    let err = out.try_clone()?;
    let comspec = std::env::var("ComSpec").unwrap_or_else(|_| "cmd.exe".into());
    let mut cmd = Command::new(comspec);
    cmd.raw_arg(format!("/d /s /c \"{cmdline}\""))
        .current_dir(dir)
        .stdin(Stdio::null())
        .stdout(out)
        .stderr(err)
        .creation_flags(CREATE_NO_WINDOW | CREATE_SUSPENDED | CREATE_NEW_PROCESS_GROUP);
    for (k, v) in env {
        cmd.env(k, v);
    }
    let mut child = cmd.spawn()?;
    let ok = unsafe { AssignProcessToJobObject(job.0, child.as_raw_handle() as HANDLE) };
    if ok == 0 {
        let e = io::Error::last_os_error();
        let _ = child.kill();
        return Err(e);
    }
    resume_threads(child.id());
    Ok((job, child))
}

fn resume_threads(pid: u32) {
    unsafe {
        let snap = Handle(CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0));
        if snap.0 == INVALID_HANDLE_VALUE {
            return;
        }
        let mut te: THREADENTRY32 = zeroed();
        te.dwSize = size_of::<THREADENTRY32>() as u32;
        let mut ok = Thread32First(snap.0, &mut te);
        while ok != 0 {
            if te.th32OwnerProcessID == pid {
                let t = OpenThread(THREAD_SUSPEND_RESUME, 0, te.th32ThreadID);
                if !t.is_null() {
                    ResumeThread(t);
                    CloseHandle(t);
                }
            }
            ok = Thread32Next(snap.0, &mut te);
        }
    }
}

// ---------------------------------------------------------------- process table

/// One row of the kernel's process list. `mem` is the private working set, the number
/// Task Manager shows as "Memory"; `ws` also counts pages shared with other processes.
#[derive(Clone, Default)]
pub struct ProcInfo {
    pub ppid: u32,
    pub threads: u32,
    pub handles: u32,
    pub name: String,
    pub mem: u64,
    pub ws: u64,
    pub private: u64,
    pub created: u64,
    /// user + kernel CPU time, 100 ns units
    pub cpu: u64,
    pub io_read: u64,
    pub io_write: u64,
}

const STATUS_INFO_LENGTH_MISMATCH: i32 = 0xC000_0004u32 as i32;

/// Every process on the machine in one NtQuerySystemInformation call (what Task Manager
/// reads): no per-process OpenProcess, so it also covers processes we may not open.
pub fn process_snapshot() -> HashMap<u32, ProcInfo> {
    use windows_sys::Wdk::System::SystemInformation::{NtQuerySystemInformation, SystemProcessInformation};
    let mut map = HashMap::new();
    let mut size: u32 = 768 * 1024;
    for _ in 0..6 {
        let mut buf = vec![0u64; size as usize / 8];
        let mut needed = 0u32;
        let st = unsafe { NtQuerySystemInformation(SystemProcessInformation, buf.as_mut_ptr() as *mut c_void, (buf.len() * 8) as u32, &mut needed) };
        if st == STATUS_INFO_LENGTH_MISMATCH {
            size = needed.max(size) + 128 * 1024;
            continue;
        }
        if st < 0 {
            return map;
        }
        // SYSTEM_PROCESS_INFORMATION, x64 offsets
        let base = buf.as_ptr() as *const u8;
        let mut off = 0usize;
        unsafe {
            loop {
                let p = base.add(off);
                let r32 = |o: usize| (p.add(o) as *const u32).read_unaligned();
                let r64 = |o: usize| (p.add(o) as *const u64).read_unaligned();
                let next = r32(0);
                let pid = r64(80) as u32;
                let name_len = (p.add(56) as *const u16).read_unaligned() as usize / 2;
                let name_ptr = (p.add(64) as *const *const u16).read_unaligned();
                let name = if name_ptr.is_null() {
                    if pid == 0 { "Idle".to_string() } else { "System".to_string() }
                } else {
                    String::from_utf16_lossy(std::slice::from_raw_parts(name_ptr, name_len))
                };
                map.insert(
                    pid,
                    ProcInfo {
                        ppid: r64(88) as u32,
                        threads: r32(4),
                        handles: r32(96),
                        name,
                        mem: r64(8),
                        ws: r64(144),
                        private: r64(184),
                        created: r64(32),
                        cpu: r64(40) + r64(48),
                        io_read: r64(232),
                        io_write: r64(240),
                    },
                );
                if next == 0 {
                    break;
                }
                off += next as usize;
            }
        }
        return map;
    }
    map
}

/// `root` and everything it started, children before parents. A child only counts when it
/// was created after its parent, so a recycled parent pid can't pull in a stranger.
pub fn descendants(root: u32, procs: &HashMap<u32, ProcInfo>) -> Vec<u32> {
    let mut out = vec![root];
    let mut seen: HashSet<u32> = HashSet::from([root]);
    let mut i = 0;
    while i < out.len() {
        let parent = out[i];
        let parent_born = procs.get(&parent).map(|p| p.created);
        for (&pid, p) in procs {
            if p.ppid == parent && pid != 0 && !seen.contains(&pid) {
                let born_after = parent_born.is_some_and(|a| p.created >= a);
                if born_after {
                    seen.insert(pid);
                    out.push(pid);
                }
            }
        }
        i += 1;
    }
    out.reverse();
    out
}

pub fn kill_tree(root: u32) {
    let procs = process_snapshot();
    for pid in descendants(root, &procs) {
        if let Some(h) = open_process(pid, PROCESS_TERMINATE) {
            unsafe { TerminateProcess(h.0, 1) };
        }
    }
}

pub fn current_pid() -> u32 {
    unsafe { GetCurrentProcessId() }
}

// ---------------------------------------------------------------- TCP listeners

#[derive(Clone)]
pub struct Listener {
    pub pid: u32,
    pub port: u16,
    pub addr: String,
}

fn tcp_table(af: u16) -> Vec<u32> {
    let mut size = 0u32;
    unsafe {
        GetExtendedTcpTable(null_mut(), &mut size, 0, af as u32, TCP_TABLE_OWNER_PID_LISTENER, 0);
        for _ in 0..3 {
            let mut buf = vec![0u32; size as usize / 4 + 64];
            let mut sz = (buf.len() * 4) as u32;
            let r = GetExtendedTcpTable(buf.as_mut_ptr() as *mut c_void, &mut sz, 0, af as u32, TCP_TABLE_OWNER_PID_LISTENER, 0);
            if r == 0 {
                return buf;
            }
            if r != ERROR_INSUFFICIENT_BUFFER {
                break;
            }
            size = sz;
        }
    }
    Vec::new()
}

fn net_port(raw: u32) -> u16 {
    (((raw & 0xff) << 8) | ((raw >> 8) & 0xff)) as u16
}

/// Every listening TCP socket on the machine with its owning pid.
pub fn listeners() -> Vec<Listener> {
    let mut out: Vec<Listener> = Vec::new();
    // IPv4 rows: state, local addr, local port, remote addr, remote port, pid
    let t4 = tcp_table(AF_INET);
    if let Some(&n) = t4.first() {
        for i in 0..n as usize {
            let r = 1 + i * 6;
            if r + 6 > t4.len() {
                break;
            }
            let b = t4[r + 1].to_le_bytes();
            let addr = if b == [0, 0, 0, 0] { "0.0.0.0".to_string() } else { format!("{}.{}.{}.{}", b[0], b[1], b[2], b[3]) };
            out.push(Listener { pid: t4[r + 5], port: net_port(t4[r + 2]), addr });
        }
    }
    // IPv6 rows: local addr[16], scope, port, remote addr[16], scope, port, state, pid
    let t6 = tcp_table(AF_INET6);
    if let Some(&n) = t6.first() {
        for i in 0..n as usize {
            let r = 1 + i * 14;
            if r + 14 > t6.len() {
                break;
            }
            let mut bytes = [0u8; 16];
            for k in 0..4 {
                bytes[k * 4..k * 4 + 4].copy_from_slice(&t6[r + k].to_le_bytes());
            }
            let ip = std::net::Ipv6Addr::from(bytes);
            let addr = format!("[{ip}]");
            out.push(Listener { pid: t6[r + 13], port: net_port(t6[r + 5]), addr });
        }
    }
    out.sort_by(|a, b| (a.port, a.pid, &a.addr).cmp(&(b.port, b.pid, &b.addr)));
    out.dedup_by(|a, b| a.port == b.port && a.pid == b.pid && a.addr == b.addr);
    out
}

// ---------------------------------------------------------------- system

/// (idle, kernel, user) in 100ns units; kernel includes idle.
pub fn system_times() -> (u64, u64, u64) {
    unsafe {
        let (mut i, mut k, mut u): (FILETIME, FILETIME, FILETIME) = (zeroed(), zeroed(), zeroed());
        GetSystemTimes(&mut i, &mut k, &mut u);
        (ft(i), ft(k), ft(u))
    }
}

/// (total, available) physical memory in bytes.
pub fn memory_status() -> (u64, u64) {
    unsafe {
        let mut m: MEMORYSTATUSEX = zeroed();
        m.dwLength = size_of::<MEMORYSTATUSEX>() as u32;
        GlobalMemoryStatusEx(&mut m);
        (m.ullTotalPhys, m.ullAvailPhys)
    }
}

pub fn uptime_secs() -> u64 {
    unsafe { GetTickCount64() / 1000 }
}

// ---------------------------------------------------------------- shell

/// ShellExecute "open": URLs go to the default browser, folders to Explorer, files to
/// their associated app. Returns false when Windows has nothing to open it with.
pub fn shell_open(target: &str) -> bool {
    let op = wide("open");
    let file = wide(target);
    let r = unsafe { ShellExecuteW(null_mut(), op.as_ptr(), file.as_ptr(), null(), null(), SW_SHOWNORMAL) };
    r as isize > 32
}

const SUMMON_EVENT: &str = "Local\\DevDeck.Summon";
const QUIT_EVENT: &str = "Local\\DevDeck.Quit";

/// The first instance's two "doorbells": come forward, and quit cleanly.
pub struct Doorbells {
    pub summon: usize,
    pub quit: usize,
}

/// Only one DevDeck at a time. A later launch rings the running one and returns None so it
/// exits: plain launches (search, Start menu, desktop shortcut) ring "summon" and lend it the
/// right to take focus; `devdeck.exe --quit` rings "quit" (used by install.ps1, so an update
/// stops servers the clean way, including any that escaped the job).
pub fn single_instance(quit: bool) -> Option<Doorbells> {
    let name = wide("Local\\DevDeck.SingleInstance");
    let summon = wide(SUMMON_EVENT);
    let quit_ev = wide(QUIT_EVENT);
    unsafe {
        let h = CreateMutexW(null(), 0, name.as_ptr());
        if h.is_null() || GetLastError() == ERROR_ALREADY_EXISTS {
            let ev = OpenEventW(EVENT_MODIFY_STATE, 0, if quit { quit_ev.as_ptr() } else { summon.as_ptr() });
            if !ev.is_null() {
                AllowSetForegroundWindow(ASFW_ANY);
                SetEvent(ev);
                CloseHandle(ev);
            }
            return None;
        }
        if quit {
            return None; // nothing running to quit
        }
        // the mutex and the events stay open for the life of the process
        Some(Doorbells {
            summon: CreateEventW(null(), 0, 0, summon.as_ptr()) as usize,
            quit: CreateEventW(null(), 0, 0, quit_ev.as_ptr()) as usize,
        })
    }
}

/// Does DevDeck own the window you're using right now? (The widget, or its tray menu.)
/// Asked of Windows directly: with WebView2 holding focus in a child window, the outer
/// window's own focus events don't fire when you click away to another app.
pub fn foreground_is_ours() -> bool {
    unsafe {
        let h = GetForegroundWindow();
        if h.is_null() {
            return false;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(h, &mut pid);
        pid == GetCurrentProcessId()
    }
}

/// Runs `f` each time the event is signalled (from another DevDeck launch).
pub fn on_event(event: usize, f: impl Fn() + Send + 'static) {
    if event == 0 {
        return;
    }
    let _ = std::thread::Builder::new().name("summon".into()).spawn(move || loop {
        if unsafe { WaitForSingleObject(event as HANDLE, INFINITE) } != WAIT_OBJECT_0 {
            break;
        }
        f();
    });
}

/// Ctrl+Alt+D from anywhere in Windows runs `f`. Returns false when another app already
/// owns that combination.
pub fn on_hotkey(f: impl Fn() + Send + 'static) -> bool {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{RegisterHotKey, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT};
    let (tx, rx) = std::sync::mpsc::channel();
    let _ = std::thread::Builder::new().name("hotkey".into()).spawn(move || unsafe {
        // a hotkey registered without a window posts WM_HOTKEY to this thread's queue
        let ok = RegisterHotKey(null_mut(), 1, MOD_CONTROL | MOD_ALT | MOD_NOREPEAT, b'D' as u32) != 0;
        let _ = tx.send(ok);
        if !ok {
            return;
        }
        let mut msg: MSG = zeroed();
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            if msg.message == WM_HOTKEY {
                f();
            }
        }
    });
    rx.recv().unwrap_or(false)
}
