//! The deck: running servers, their measurements, and the snapshot the widget draws.

use crate::adapters::{self, Adapter};
use crate::config::{self, Project};
use crate::gitinfo::{self, GitInfo};
use crate::gpu::Gpu;
use crate::gpuproc::{GpuProcs, GpuSample};
use crate::sysmon::SysMon;
use crate::persist::{self, Persist};
use crate::win;
use serde::Serialize;
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{Read, Seek, SeekFrom};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const HIST: usize = 120;
/// A server that listens on some port but not the URL's port counts as up after this long
/// (e.g. Next.js moved to :3001 because :3000 was taken).
const READY_FALLBACK: Duration = Duration::from_secs(30);
/// NVML (temperature, power, clock) is read while the dGPU has had work in this long, so the
/// readings don't flicker off between frames. After that DevDeck lets it go back to sleep.
const NVML_LINGER: Duration = Duration::from_secs(5);

pub fn unix_now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

struct Run {
    project: Project,
    job: win::Job,
    child: std::process::Child,
    started: Instant,
    /// Run time is credited to the persisted total every tick, so a crash of DevDeck
    /// itself loses at most a second of history.
    credited: Instant,
    ready_after: Option<f64>,
    stopping: bool,
    restart_after: bool,
    prev: Option<(Instant, win::JobAcct)>,
    cpu_hist: VecDeque<f32>,
    mem_hist: VecDeque<f32>,
    gpu_hist: VecDeque<f32>,
    vram_peak: u64,
    /// Has this run touched the GPU at all? (decides whether the widget shows GPU readings)
    gpu_seen: bool,
    /// Processes it started that Windows put outside its job (pid -> creation time).
    escaped: HashMap<u32, u64>,
    escaped_total: u32,
    /// Last CPU time and I/O of each escapee, for per-second rates.
    esc_prev: HashMap<u32, (u64, u64, u64)>,
    /// Highest private bytes seen across the whole tree (the job's own peak misses escapees).
    private_peak: u64,
}

impl Run {
    /// End the whole server: everything in its job, plus anything that escaped the job.
    fn kill(&mut self) {
        self.job.terminate();
        for &pid in self.escaped.keys() {
            win::kill_tree(pid);
        }
    }
}

/// Microsoft Store apps (the Store builds of pwsh, python, ...) are started by Windows in a job
/// of their own, outside the server's. Find them by parent pid instead: a process whose parent
/// belongs to the server and that was born after that parent (so a recycled pid can't pull in a
/// stranger). Dead or recycled entries are dropped first.
fn adopt_escapees(escaped: &mut HashMap<u32, u64>, total: &mut u32, job_pids: &[u32], procs: &HashMap<u32, win::ProcInfo>) {
    escaped.retain(|pid, created| procs.get(pid).is_some_and(|p| p.created == *created));
    let job: HashSet<u32> = job_pids.iter().copied().collect();
    loop {
        let mut found = Vec::new();
        for (&pid, info) in procs {
            if pid == 0 || job.contains(&pid) || escaped.contains_key(&pid) {
                continue;
            }
            let parent_ours = job.contains(&info.ppid) || escaped.contains_key(&info.ppid);
            if parent_ours && procs.get(&info.ppid).is_some_and(|pp| info.created >= pp.created) {
                found.push((pid, info.created));
            }
        }
        if found.is_empty() {
            break;
        }
        for (pid, created) in found {
            escaped.insert(pid, created);
            *total += 1;
        }
    }
}

/// How a run ended when nobody asked it to.
struct Ended {
    code: Option<i32>,
    crashed: bool,
    at: i64,
}

#[derive(Serialize, Clone, Default)]
#[serde(rename_all = "camelCase")]
pub struct Port {
    pub port: u16,
    pub addr: String,
}

#[derive(Serialize, Clone, Default)]
#[serde(rename_all = "camelCase")]
pub struct TreeProc {
    pub pid: u32,
    pub name: String,
    pub mem: u64,
}

#[derive(Serialize, Clone, Default)]
#[serde(rename_all = "camelCase")]
pub struct External {
    pub pid: u32,
    pub name: String,
    pub port: u16,
}

#[derive(Serialize, Clone, Default)]
#[serde(rename_all = "camelCase")]
pub struct Stats {
    pub starts: u32,
    pub lifetime: f64,
    pub best_boot: Option<f32>,
    pub avg_boot: Option<f32>,
    pub last_start: i64,
    pub last_end: i64,
}

#[derive(Serialize, Clone, Default)]
#[serde(rename_all = "camelCase")]
pub struct ProjSnap {
    pub id: String,
    pub name: String,
    pub dir: String,
    pub cmd: String,
    pub url: Option<String>,
    /// off | booting | live | stopping | crashed | external
    pub status: &'static str,
    pub pid: Option<u32>,
    pub uptime: f64,
    pub boot: Option<f64>,
    pub cpu: f32,
    pub cpu_hist: Vec<f32>,
    pub mem_hist: Vec<f32>,
    /// Private working set (Task Manager's "Memory").
    pub mem: u64,
    pub ws: u64,
    pub private: u64,
    pub peak_commit: u64,
    pub procs: u32,
    pub procs_total: u32,
    /// How many of `procs` run outside the job (Store apps); DevDeck still stops them.
    pub escaped: u32,
    pub threads: u32,
    pub handles: u32,
    pub io_r: f64,
    pub io_w: f64,
    pub io_r_total: u64,
    pub io_w_total: u64,
    pub faults: f64,
    /// Dedicated GPU memory of the whole tree, now and the most this run has used.
    pub vram: u64,
    pub vram_peak: u64,
    pub gpu_shared: u64,
    /// Busiest GPU engine across the tree (Task Manager's "GPU" column) and its type.
    pub gpu_util: f32,
    pub gpu_engine: String,
    pub gpu_hist: Vec<f32>,
    pub gpu_seen: bool,
    pub listening: Vec<Port>,
    pub cfg_ports: Vec<u16>,
    pub primary: Option<u16>,
    pub tree: Vec<TreeProc>,
    pub external: Option<External>,
    pub exit_code: Option<i32>,
    pub ended_at: Option<i64>,
    pub git: Option<GitInfo>,
    pub stats: Stats,
    pub gpu: bool,
    pub missing: bool,
}

/// One GPU in the strip at the top. Load and memory come from the kernel's counters and are
/// always there; temperature, power and clock come from NVML (NVIDIA only) and are there only
/// while the GPU is busy anyway, so DevDeck never keeps a dGPU awake.
#[derive(Serialize, Clone, Default)]
#[serde(rename_all = "camelCase")]
pub struct GpuMeter {
    pub name: String,
    /// discrete | integrated | gpu
    pub kind: &'static str,
    /// Busiest engine across all processes (Task Manager's GPU figure) and its type.
    pub util: f32,
    pub engine: String,
    pub dedicated: u64,
    pub dedicated_total: u64,
    pub shared: u64,
    /// 0 = D0 (on) ... 3 = D3 (powered off); None when Windows doesn't say.
    pub power_state: Option<u8>,
    pub temp: Option<u32>,
    pub power_w: Option<f32>,
    pub clock_mhz: Option<u32>,
}

#[derive(Serialize, Clone, Default)]
#[serde(rename_all = "camelCase")]
pub struct SysSnap {
    pub cpu: f32,
    pub cpu_hist: Vec<f32>,
    pub cpu_mhz: Option<u32>,
    pub cpu_temp: Option<f32>,
    pub temp_zone: String,
    pub mem_used: u64,
    pub mem_total: u64,
    pub uptime: u64,
    pub cores: u32,
    pub disk_r: f64,
    pub disk_w: f64,
    pub disk_active: f32,
    pub net_rx: f64,
    pub net_tx: f64,
    pub gpus: Vec<GpuMeter>,
}

#[derive(Serialize, Clone, Default)]
#[serde(rename_all = "camelCase")]
pub struct Snapshot {
    pub projects: Vec<ProjSnap>,
    pub sys: SysSnap,
    pub config_path: String,
    pub config_error: Option<String>,
    pub pinned: bool,
    pub deck_mem: u64,
    pub now: i64,
}

pub struct Deck {
    cfg: config::Loaded,
    runs: HashMap<String, Run>,
    ended: HashMap<String, Ended>,
    pub persist: Persist,
    persist_dirty: bool,
    persist_saved: Instant,
    git: gitinfo::Results,
    git_targets: gitinfo::Targets,
    git_kick: Arc<AtomicBool>,
    gpu: Gpu,
    gpu_procs: Option<GpuProcs>,
    gpu_procs_failed: bool,
    adapters: Vec<Adapter>,
    adapters_listed: Option<Instant>,
    /// Every LUID the GPU counters named at the last listing, including adapters left out of
    /// `adapters` (Basic Render Driver, NPUs), so those don't trigger a new listing each time.
    luids_seen: HashSet<u64>,
    /// Last time something other than DevDeck had work on the NVIDIA GPU.
    nvidia_busy_at: Option<Instant>,
    sysmon: SysMon,
    sys_prev: Option<(u64, u64, u64)>,
    sys_cpu_hist: VecDeque<f32>,
    ncpu: f64,
    pub last: Option<Snapshot>,
}

fn push<T>(q: &mut VecDeque<T>, v: T) {
    if q.len() >= HIST {
        q.pop_front();
    }
    q.push_back(v);
}

pub fn logs_dir() -> PathBuf {
    persist::data_dir().join("logs")
}

pub fn log_path(id: &str) -> PathBuf {
    logs_dir().join(format!("{id}.log"))
}

impl Deck {
    pub fn new() -> Deck {
        let cfg = config::Loaded::load(config::locate());
        let git_targets: gitinfo::Targets = Arc::new(Mutex::new(Vec::new()));
        let git: gitinfo::Results = Arc::new(Mutex::new(HashMap::new()));
        let git_kick = Arc::new(AtomicBool::new(true));
        gitinfo::spawn_poller(git_targets.clone(), git.clone(), git_kick.clone());
        let mut d = Deck {
            cfg,
            runs: HashMap::new(),
            ended: HashMap::new(),
            persist: Persist::load(),
            persist_dirty: false,
            persist_saved: Instant::now(),
            git,
            git_targets,
            git_kick,
            gpu: Gpu::new(),
            gpu_procs: None,
            gpu_procs_failed: false,
            adapters: Vec::new(),
            adapters_listed: None,
            luids_seen: HashSet::new(),
            nvidia_busy_at: None,
            sysmon: SysMon::new(),
            sys_prev: None,
            sys_cpu_hist: VecDeque::new(),
            ncpu: std::thread::available_parallelism().map(|n| n.get() as f64).unwrap_or(1.0),
            last: None,
        };
        d.sync_git_targets();
        d
    }

    fn sync_git_targets(&mut self) {
        let list = self.cfg.projects.iter().map(|p| (p.id.clone(), p.dir.clone())).collect();
        *self.git_targets.lock().unwrap_or_else(|e| e.into_inner()) = list;
        self.git_kick.store(true, Ordering::Relaxed);
    }

    pub fn config_path(&self) -> PathBuf {
        self.cfg.path.clone()
    }

    pub fn project(&self, id: &str) -> Option<Project> {
        self.runs.get(id).map(|r| r.project.clone()).or_else(|| self.cfg.projects.iter().find(|p| p.id == id).cloned())
    }

    pub fn mark_dirty(&mut self) {
        self.persist_dirty = true;
    }

    // ------------------------------------------------------------ control

    pub fn start(&mut self, id: &str) -> Result<(), String> {
        if self.runs.contains_key(id) {
            return Err("It's already running.".into());
        }
        let p = self.cfg.projects.iter().find(|p| p.id == id).cloned().ok_or("That project is no longer in projects.json.")?;
        if !p.dir.is_dir() {
            return Err(format!("{}: folder not found ({}).", p.name, p.dir.display()));
        }
        let listeners = win::listeners();
        let ports = p.all_ports();
        if let Some(l) = listeners.iter().find(|l| ports.contains(&l.port)) {
            let procs = win::process_snapshot();
            let who = procs.get(&l.pid).map(|i| i.name.clone()).unwrap_or_else(|| "another process".into());
            return Err(format!("{}: port {} is taken by {} (pid {}). Stop that first.", p.name, l.port, who, l.pid));
        }
        std::fs::create_dir_all(logs_dir()).map_err(|e| e.to_string())?;
        let log = log_path(id);
        if log.exists() {
            let prev = logs_dir().join(format!("{id}.prev.log"));
            let _ = std::fs::remove_file(&prev);
            let _ = std::fs::rename(&log, &prev);
        }
        let (job, child) = win::spawn(&p.cmd, &p.dir, &p.env, &log).map_err(|e| format!("{}: couldn't start ({e}).", p.name))?;
        let st = self.persist.stats.entry(id.to_string()).or_default();
        st.starts += 1;
        st.last_start = unix_now();
        self.persist_dirty = true;
        self.ended.remove(id);
        self.runs.insert(
            id.to_string(),
            Run {
                project: p,
                job,
                child,
                started: Instant::now(),
                credited: Instant::now(),
                ready_after: None,
                stopping: false,
                restart_after: false,
                prev: None,
                cpu_hist: VecDeque::new(),
                mem_hist: VecDeque::new(),
                gpu_hist: VecDeque::new(),
                vram_peak: 0,
                gpu_seen: false,
                escaped: HashMap::new(),
                escaped_total: 0,
                esc_prev: HashMap::new(),
                private_peak: 0,
            },
        );
        Ok(())
    }

    pub fn stop(&mut self, id: &str) -> Result<(), String> {
        let run = self.runs.get_mut(id).ok_or("It isn't running.")?;
        run.stopping = true;
        run.kill();
        Ok(())
    }

    pub fn restart(&mut self, id: &str) -> Result<(), String> {
        match self.runs.get_mut(id) {
            Some(run) => {
                run.stopping = true;
                run.restart_after = true;
                run.kill();
                Ok(())
            }
            None => self.start(id),
        }
    }

    pub fn stop_all(&mut self) {
        for run in self.runs.values_mut() {
            run.stopping = true;
            run.restart_after = false;
            run.kill();
        }
    }

    /// Ends the process holding this project's port when it was started outside DevDeck.
    pub fn kill_external(&mut self, id: &str) -> Result<(), String> {
        let ext = self
            .last
            .as_ref()
            .and_then(|s| s.projects.iter().find(|p| p.id == id))
            .and_then(|p| p.external.clone())
            .ok_or("Nothing outside DevDeck is holding its port.")?;
        win::kill_tree(ext.pid);
        Ok(())
    }

    /// On quit: count the running time, then let the jobs close (which ends the servers).
    pub fn shutdown(&mut self) {
        let now = unix_now();
        for (id, mut run) in self.runs.drain() {
            run.kill();
            let st = self.persist.stats.entry(id).or_default();
            st.lifetime_s += run.credited.elapsed().as_secs_f64();
            st.last_end = now;
        }
        self.persist.save();
    }

    fn finish(&mut self, id: &str, now: i64) {
        let Some(mut run) = self.runs.remove(id) else { return };
        let code = run.child.try_wait().ok().flatten().and_then(|s| s.code());
        let st = self.persist.stats.entry(id.to_string()).or_default();
        st.lifetime_s += run.credited.elapsed().as_secs_f64();
        st.last_end = now;
        self.persist_dirty = true;
        if run.stopping {
            self.ended.remove(id);
        } else {
            self.ended.insert(id.to_string(), Ended { code, crashed: code != Some(0), at: now });
        }
        let restart = run.restart_after;
        drop(run);
        if restart {
            if let Err(e) = self.start(id) {
                self.ended.insert(id.to_string(), Ended { code: None, crashed: true, at: now });
                eprintln!("restart {id}: {e}");
            }
        }
    }

    // ------------------------------------------------------------ sampling

    pub fn tick(&mut self) -> Snapshot {
        if self.cfg.reload_if_changed() {
            self.sync_git_targets();
        }
        let now = unix_now();
        let procs = win::process_snapshot();
        let listeners = win::listeners();

        // the kernel's GPU counters: per server, and per adapter for the strip at the top
        if self.gpu_procs.is_none() && !self.gpu_procs_failed {
            self.gpu_procs = GpuProcs::new();
            self.gpu_procs_failed = self.gpu_procs.is_none();
        }
        let gpu_sample: GpuSample = self.gpu_procs.as_mut().map(|g| g.sample()).unwrap_or_default();

        let mut done: Vec<String> = Vec::new();
        let mut live: HashMap<String, ProjSnap> = HashMap::new();
        let mut ours: HashSet<u32> = HashSet::new();

        for (id, run) in self.runs.iter_mut() {
            let Some(acct) = run.job.accounting() else {
                done.push(id.clone());
                continue;
            };
            let mut pids = run.job.pids();
            adopt_escapees(&mut run.escaped, &mut run.escaped_total, &pids, &procs);
            if acct.active == 0 && run.escaped.is_empty() {
                done.push(id.clone());
                continue;
            }
            pids.extend(run.escaped.keys().copied());
            ours.extend(pids.iter().copied());
            let t = Instant::now();
            let (mut cpu, mut io_r, mut io_w, mut faults) = (0f32, 0f64, 0f64, 0f64);
            if let Some((pt, pa)) = run.prev {
                let dt = t.duration_since(pt).as_secs_f64().max(0.05);
                cpu = ((acct.cpu_100ns.saturating_sub(pa.cpu_100ns)) as f64 / 1e7 / dt / self.ncpu * 100.0) as f32;
                io_r = acct.io_read.saturating_sub(pa.io_read) as f64 / dt;
                io_w = acct.io_write.saturating_sub(pa.io_write) as f64 / dt;
                faults = acct.faults.saturating_sub(pa.faults) as f64 / dt;
            }
            // escapees aren't in the job's accounting: add their CPU and I/O per process
            if !run.escaped.is_empty() || !run.esc_prev.is_empty() {
                let dt = run.prev.map(|(pt, _)| t.duration_since(pt).as_secs_f64().max(0.05));
                let mut seen = HashMap::new();
                for &pid in run.escaped.keys() {
                    let Some(i) = procs.get(&pid) else { continue };
                    if let (Some(dt), Some(&(c0, r0, w0))) = (dt, run.esc_prev.get(&pid)) {
                        cpu += (i.cpu.saturating_sub(c0) as f64 / 1e7 / dt / self.ncpu * 100.0) as f32;
                        io_r += i.io_read.saturating_sub(r0) as f64 / dt;
                        io_w += i.io_write.saturating_sub(w0) as f64 / dt;
                    }
                    seen.insert(pid, (i.cpu, i.io_read, i.io_write));
                }
                run.esc_prev = seen;
            }
            run.prev = Some((t, acct));
            {
                let st = self.persist.stats.entry(id.clone()).or_default();
                st.lifetime_s += t.duration_since(run.credited).as_secs_f64();
                st.last_end = now;
                run.credited = t;
            }

            let mut ps = ProjSnap::default();
            let mut tree: Vec<TreeProc> = Vec::new();
            for &pid in &pids {
                let Some(i) = procs.get(&pid) else { continue };
                ps.mem += i.mem;
                ps.ws += i.ws;
                ps.private += i.private;
                ps.handles += i.handles;
                ps.threads += i.threads;
                tree.push(TreeProc { pid, name: i.name.clone(), mem: i.mem });
            }
            tree.sort_by(|a, b| b.mem.cmp(&a.mem));
            for &pid in &pids {
                ps.vram += gpu_sample.dedicated.get(&pid).copied().unwrap_or(0);
                ps.gpu_shared += gpu_sample.shared.get(&pid).copied().unwrap_or(0);
            }
            if let Some((u, kind)) = gpu_sample.busiest_engine(|e| pids.contains(&e.pid)) {
                ps.gpu_util = u as f32;
                ps.gpu_engine = kind.to_string();
            }
            run.vram_peak = run.vram_peak.max(ps.vram);
            run.gpu_seen |= ps.vram > 0 || ps.gpu_util >= 0.5;
            ps.tree = tree;
            ps.listening = listeners
                .iter()
                .filter(|l| ours_has(&pids, l.pid))
                .map(|l| Port { port: l.port, addr: l.addr.clone() })
                .collect();

            if !run.stopping && run.ready_after.is_none() {
                let up = run.started.elapsed();
                let ready = match run.project.primary {
                    Some(p) => ps.listening.iter().any(|l| l.port == p) || (!ps.listening.is_empty() && up > READY_FALLBACK),
                    None => !ps.listening.is_empty() || up > Duration::from_secs(5),
                };
                if ready {
                    let secs = up.as_secs_f64();
                    run.ready_after = Some(secs);
                    let st = self.persist.stats.entry(id.clone()).or_default();
                    st.boots.push(secs as f32);
                    if st.boots.len() > 20 {
                        st.boots.remove(0);
                    }
                    self.persist_dirty = true;
                }
            }

            push(&mut run.cpu_hist, cpu);
            push(&mut run.mem_hist, (ps.mem as f64 / 1048576.0) as f32);
            push(&mut run.gpu_hist, ps.gpu_util);
            ps.status = if run.stopping {
                "stopping"
            } else if run.ready_after.is_some() {
                "live"
            } else {
                "booting"
            };
            ps.pid = Some(run.child.id());
            ps.uptime = run.started.elapsed().as_secs_f64();
            ps.boot = run.ready_after;
            ps.cpu = cpu;
            ps.cpu_hist = run.cpu_hist.iter().copied().collect();
            ps.mem_hist = run.mem_hist.iter().copied().collect();
            ps.gpu_hist = run.gpu_hist.iter().copied().collect();
            ps.vram_peak = run.vram_peak;
            ps.gpu_seen = run.gpu_seen;
            run.private_peak = run.private_peak.max(ps.private);
            ps.peak_commit = run.job.peak_commit().max(run.private_peak);
            ps.procs = acct.active + run.escaped.len() as u32;
            ps.procs_total = acct.total + run.escaped_total;
            ps.escaped = run.escaped.len() as u32;
            let (esc_r, esc_w) = run.escaped.keys().filter_map(|p| procs.get(p)).fold((0, 0), |a, i| (a.0 + i.io_read, a.1 + i.io_write));
            ps.io_r = io_r;
            ps.io_w = io_w;
            ps.io_r_total = acct.io_read + esc_r;
            ps.io_w_total = acct.io_write + esc_w;
            ps.faults = faults;
            live.insert(id.clone(), ps);
        }
        for id in done {
            self.finish(&id, now);
        }

        // system
        let (idle, kern, user) = win::system_times();
        let mut sys_cpu = 0f32;
        if let Some((pi, pk, pu)) = self.sys_prev {
            let total = (kern - pk) + (user - pu);
            if total > 0 {
                sys_cpu = ((total - (idle - pi)) as f64 / total as f64 * 100.0) as f32;
            }
        }
        self.sys_prev = Some((idle, kern, user));
        push(&mut self.sys_cpu_hist, sys_cpu);
        let (mem_total, mem_avail) = win::memory_status();
        let meters = self.sysmon.sample();

        // DevDeck itself (WebView2 included) = its own process tree minus the servers it started
        // (those are children too, but they're counted on their own rows)
        let deck_pids: HashSet<u32> = win::descendants(win::current_pid(), &procs).into_iter().filter(|p| !ours.contains(p)).collect();
        let deck_mem: u64 = deck_pids.iter().filter_map(|p| procs.get(p)).map(|i| i.mem).sum();
        let gpus = self.gpu_meters(&gpu_sample, &deck_pids);

        let git = self.git.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let mut projects: Vec<ProjSnap> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        let cfg_list: Vec<Project> = self.cfg.projects.clone();
        let orphan_list: Vec<Project> = self.runs.values().map(|r| r.project.clone()).filter(|p| !cfg_list.iter().any(|c| c.id == p.id)).collect();
        for (p, missing) in cfg_list.iter().map(|p| (p, false)).chain(orphan_list.iter().map(|p| (p, true))) {
            if !seen.insert(p.id.clone()) {
                continue;
            }
            let mut ps = live.remove(&p.id).unwrap_or_default();
            let run_project = self.runs.get(&p.id).map(|r| r.project.clone());
            let p = run_project.as_ref().unwrap_or(p);
            ps.id = p.id.clone();
            ps.name = p.name.clone();
            ps.dir = p.dir.display().to_string();
            ps.cmd = p.cmd.clone();
            ps.cfg_ports = p.all_ports();
            ps.primary = p.primary;
            ps.gpu = p.gpu;
            ps.missing = missing;
            ps.git = git.get(&p.id).cloned();
            if ps.status.is_empty() {
                // not running: is someone else on its port?
                let ports = p.all_ports();
                if let Some(l) = listeners.iter().find(|l| ports.contains(&l.port) && !ours.contains(&l.pid)) {
                    ps.status = "external";
                    ps.external = Some(External {
                        pid: l.pid,
                        name: procs.get(&l.pid).map_or_else(|| "?".into(), |i| i.name.clone()),
                        port: l.port,
                    });
                } else if let Some(e) = self.ended.get(&p.id) {
                    ps.status = if e.crashed { "crashed" } else { "off" };
                    ps.exit_code = e.code;
                    ps.ended_at = Some(e.at);
                } else {
                    ps.status = "off";
                }
            }
            ps.url = effective_url(p, &ps.listening);
            let st = self.persist.stats.get(&p.id).cloned().unwrap_or_default();
            ps.stats = Stats {
                starts: st.starts,
                lifetime: st.lifetime_s,
                best_boot: st.boots.iter().copied().reduce(f32::min),
                avg_boot: if st.boots.is_empty() { None } else { Some(st.boots.iter().sum::<f32>() / st.boots.len() as f32) },
                last_start: st.last_start,
                last_end: st.last_end,
            };
            projects.push(ps);
        }
        projects.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));

        // events save within 3 s; the ticking run time alone every 30 s
        let due = if self.persist_dirty { Duration::from_secs(3) } else { Duration::from_secs(30) };
        if (self.persist_dirty || !self.runs.is_empty()) && self.persist_saved.elapsed() > due {
            self.persist.save();
            self.persist_dirty = false;
            self.persist_saved = Instant::now();
        }

        let snap = Snapshot {
            projects,
            sys: SysSnap {
                cpu: sys_cpu,
                cpu_hist: self.sys_cpu_hist.iter().copied().collect(),
                mem_used: mem_total - mem_avail,
                mem_total,
                uptime: win::uptime_secs(),
                cores: self.ncpu as u32,
                cpu_mhz: meters.cpu_mhz,
                cpu_temp: meters.temp_c,
                temp_zone: meters.temp_zone,
                disk_r: meters.disk_r,
                disk_w: meters.disk_w,
                disk_active: meters.disk_active,
                net_rx: meters.net_rx,
                net_tx: meters.net_tx,
                gpus,
            },
            config_path: self.cfg.path.display().to_string(),
            config_error: self.cfg.error.clone(),
            pinned: self.persist.pinned,
            deck_mem,
            now,
        };
        self.last = Some(snap.clone());
        snap
    }

    /// Every GPU, discrete first. NVML extras for the NVIDIA one only while it is busy anyway
    /// (work from anything but DevDeck in the last few seconds), or while a `"gpu": true` server
    /// runs: asking NVML anything keeps an Optimus dGPU from powering down.
    fn gpu_meters(&mut self, sample: &GpuSample, deck_pids: &HashSet<u32>) -> Vec<GpuMeter> {
        // LUIDs change when a driver restarts or is reinstalled: list the adapters again when
        // the counters name one that wasn't there last time (at most every 30 s)
        let new_luid = sample.adapter_dedicated.keys().any(|l| !self.luids_seen.contains(l));
        if self.adapters_listed.is_none_or(|t| new_luid && t.elapsed() > Duration::from_secs(30)) {
            self.adapters = adapters::enumerate();
            self.adapters_listed = Some(Instant::now());
            self.luids_seen = sample.adapter_dedicated.keys().copied().chain(self.adapters.iter().map(|a| a.luid)).collect();
        }
        let mut nvidia_wanted = self.runs.values().any(|r| r.project.gpu && !r.stopping);
        let mut out = Vec::new();
        let mut nvidia_slot = None;
        for a in &self.adapters {
            let (util, engine) = sample.busiest_engine(|e| e.luid == a.luid).unwrap_or((0.0, ""));
            let m = GpuMeter {
                name: a.name.clone(),
                kind: a.kind.as_str(),
                util: util as f32,
                engine: engine.to_string(),
                dedicated: sample.adapter_dedicated.get(&a.luid).copied().unwrap_or(0),
                dedicated_total: a.vram_total,
                shared: sample.adapter_shared.get(&a.luid).copied().unwrap_or(0),
                power_state: a.power_state(),
                ..GpuMeter::default()
            };
            if a.is_nvidia() && nvidia_slot.is_none() {
                let others = sample.busiest_engine(|e| e.luid == a.luid && !deck_pids.contains(&e.pid)).map_or(0.0, |b| b.0);
                if others > 0.0 && m.power_state != Some(3) {
                    self.nvidia_busy_at = Some(Instant::now());
                }
                nvidia_wanted |= self.nvidia_busy_at.is_some_and(|t| t.elapsed() < NVML_LINGER);
                nvidia_slot = Some(out.len());
            }
            out.push(m);
        }
        let live = self.gpu.sample(nvidia_wanted && nvidia_slot.is_some());
        if let (Some(i), Some(g)) = (nvidia_slot, live) {
            let m = &mut out[i];
            m.temp = Some(g.temp).filter(|&t| t > 0);
            m.power_w = Some(g.power_w).filter(|&w| w > 0.0);
            m.clock_mhz = Some(g.clock_mhz).filter(|&c| c > 0);
            if m.dedicated_total == 0 {
                m.dedicated_total = g.mem_total;
            }
        }
        out
    }
}

fn ours_has(pids: &[u32], pid: u32) -> bool {
    pids.contains(&pid)
}

/// The configured URL, moved to the port the server really took if the expected one
/// isn't listening and exactly one other is.
fn effective_url(p: &Project, listening: &[Port]) -> Option<String> {
    let url = p.url.clone()?;
    let Some(primary) = p.primary else { return Some(url) };
    if listening.is_empty() || listening.iter().any(|l| l.port == primary) {
        return Some(url);
    }
    let mut others: Vec<u16> = listening.iter().map(|l| l.port).collect();
    others.dedup();
    if others.len() == 1 {
        return Some(url.replacen(&format!(":{primary}"), &format!(":{}", others[0]), 1));
    }
    Some(url)
}

/// Last `n` lines of a project's log, ANSI colour codes removed, carriage-return
/// progress lines collapsed to their final state.
pub fn tail_log(id: &str, n: usize) -> Vec<String> {
    let Ok(mut f) = std::fs::File::open(log_path(id)) else { return Vec::new() };
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    let from = len.saturating_sub(48 * 1024);
    if f.seek(SeekFrom::Start(from)).is_err() {
        return Vec::new();
    }
    let mut bytes = Vec::new();
    let _ = f.read_to_end(&mut bytes);
    let text = strip_ansi(&String::from_utf8_lossy(&bytes));
    let mut lines: Vec<String> = text
        .split('\n')
        .map(|l| l.rsplit('\r').find(|s| !s.trim().is_empty()).unwrap_or("").trim_end().to_string())
        .filter(|l| !l.trim().is_empty())
        .collect();
    if from > 0 && !lines.is_empty() {
        lines.remove(0); // probably cut mid-line
    }
    let skip = lines.len().saturating_sub(n);
    lines.split_off(skip)
}

fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        if c == '\u{1b}' {
            match it.peek() {
                Some('[') => {
                    it.next();
                    for d in it.by_ref() {
                        if ('@'..='~').contains(&d) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    it.next();
                    while let Some(d) = it.next() {
                        if d == '\u{7}' {
                            break;
                        }
                        if d == '\u{1b}' {
                            it.next();
                            break;
                        }
                    }
                }
                _ => {
                    it.next();
                }
            }
        } else if c != '\u{7}' {
            out.push(c);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    /// `cargo test probe_deck -- --ignored --nocapture`: runs the real sampler for
    /// DEVDECK_PROBE_SECS (default 10) seconds and writes one line per tick, `unix_ms` + the
    /// system strip as JSON, to DEVDECK_PROBE_OUT (default stdout). Saved state goes to a
    /// scratch folder, not the installed widget's.
    #[test]
    #[ignore]
    fn probe_deck() {
        let scratch = std::env::temp_dir().join("devdeck-probe");
        std::env::set_var("LOCALAPPDATA", &scratch);
        let secs: u64 = std::env::var("DEVDECK_PROBE_SECS").ok().and_then(|s| s.parse().ok()).unwrap_or(10);
        let mut out: Box<dyn std::io::Write> = match std::env::var("DEVDECK_PROBE_OUT") {
            Ok(p) => Box::new(std::fs::File::create(p).unwrap()),
            Err(_) => Box::new(std::io::stdout()),
        };
        let mut d = Deck::new();
        let mut listings = Vec::new();
        for _ in 0..secs {
            let t = Instant::now();
            let snap = d.tick();
            let ms = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis();
            writeln!(out, "{ms} {}", serde_json::to_string(&snap.sys).unwrap()).unwrap();
            if listings.last() != d.adapters_listed.as_ref() {
                listings.push(d.adapters_listed.unwrap());
            }
            std::thread::sleep(Duration::from_secs(1).saturating_sub(t.elapsed()));
        }
        println!("adapter listings: {} (luids seen {:x?})", listings.len(), d.luids_seen);
        assert_eq!(listings.len(), 1, "GPUs were listed again although no new adapter appeared");
    }
}

#[cfg(test)]
mod e2e {
    use super::*;

    /// `cargo test probe_server_gpu -- --ignored --nocapture`, with DEVDECK_CONFIG naming a
    /// config whose first project uses the GPU for a few seconds: starts it through the real
    /// deck, checks its GPU readings are attributed to it, then stops it.
    #[test]
    #[ignore]
    fn probe_server_gpu() {
        std::env::set_var("LOCALAPPDATA", std::env::temp_dir().join("devdeck-probe"));
        let mut d = Deck::new();
        let id = d.cfg.projects.first().unwrap_or_else(|| panic!("no project in {}: {:?}", d.cfg.path.display(), d.cfg.error)).id.clone();
        d.start(&id).unwrap();
        let (mut best_util, mut best_vram, mut nvml_ticks, mut ticks) = (0f32, 0u64, 0, 0);
        for _ in 0..14 {
            std::thread::sleep(Duration::from_secs(1));
            let s = d.tick();
            let p = s.projects.iter().find(|p| p.id == id).unwrap();
            let g = s.sys.gpus.iter().find(|g| g.name.contains("NVIDIA"));
            ticks += 1;
            nvml_ticks += g.is_some_and(|g| g.temp.is_some()) as u32;
            println!(
                "{:>8} procs {} cpu {:>5.1}% mem {:>5} MB | server GPU {:>5.1}% {:<10} vram {:>4} MB seen {} | dGPU {:?}",
                p.status, p.procs, p.cpu, p.mem / 1048576, p.gpu_util, p.gpu_engine, p.vram / 1048576, p.gpu_seen,
                g.map(|g| (g.util.round(), g.temp, g.power_w.map(|w| w.round()), g.clock_mhz))
            );
            best_util = best_util.max(p.gpu_util);
            best_vram = best_vram.max(p.vram);
            if p.status == "off" || p.status == "crashed" {
                break;
            }
        }
        d.stop(&id).ok();
        let mut status = "";
        for _ in 0..10 {
            std::thread::sleep(Duration::from_millis(500));
            let s = d.tick();
            status = s.projects.iter().find(|p| p.id == id).unwrap().status;
            if status == "off" {
                break;
            }
        }
        println!("after stop: {status}; busiest {best_util:.0}%, vram {} MB; NVML in {nvml_ticks}/{ticks} ticks", best_vram / 1048576);
        assert!(best_util > 10.0 && best_vram > 0, "the server's GPU work wasn't attributed to it");
        assert_eq!(status, "off");
    }
}
