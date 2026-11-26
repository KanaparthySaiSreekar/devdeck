# DevDeck

A desktop widget for starting and stopping the dev servers in `C:\Users\Kasasree\Projects`.
It lives on the desktop layer, under your windows. **Opening it brings it to the front**: from
search, the Start menu, the desktop shortcut, the tray icon, or **Ctrl+Alt+D** from anywhere.
When you click into another app it sinks back to the desktop. The pin button (or the tray
menu's "Keep on top of windows") keeps it above everything instead. Ctrl+Alt+D or a tray click
while you're using it hides it. The strip at the top is the machine itself: CPU, RAM, every GPU,
disk, network and uptime. Each server
is one rack unit: an LED, a power button, and a readout with uptime, CPU and memory. Click a
server's name for the full panel: CPU and memory charts, process tree, live log, git state,
ports and run-time history.

Nothing runs until you press its power button, and nothing outlives DevDeck. Every server
runs inside its own Windows job object, so **Stop** (or quitting DevDeck, or DevDeck
crashing) ends the whole tree: `cmd → npm → node → next` and any workers.

## Install / update

```powershell
pwsh -File install.ps1             # build, copy to %LOCALAPPDATA%\Programs\DevDeck, shortcuts, start
pwsh -File install.ps1 -NoStartup  # same, without starting at sign-in
pwsh -File install.ps1 -Uninstall
```

## Adding a server

Edit `projects.json` (the widget's footer has **Edit projects**). DevDeck reloads it as soon
as you save. A broken edit shows a red banner and keeps the last good list.

```json
{
  "name": "My App",          // shown in the widget, sorted by this
  "dir": "my-app",           // relative to "root" (the Projects folder), or absolute
  "cmd": "npm run dev",      // run through cmd.exe in that folder
  "url": "http://127.0.0.1:5173",  // the Open button; its port means "ready"
  "ports": [5173, 5174],     // every port it should listen on (used for clash checks)
  "env": { "PORT": "5173" }, // optional extra environment
  "gpu": true                // optional: keep NVIDIA temperature, power and clock live while it runs, even when the GPU idles
}
```

Two servers can't share a port. Portfolio is on `:3001` because Trading Terminal has `:3000`.

## What the numbers mean

The strip at the top (hover any meter for the details):

| Shown as | What it is |
|---|---|
| CPU | Load across all logical cores, average clock (Task Manager's "Speed"), and the firmware's hottest ACPI thermal zone. The firmware smooths that zone, so it runs a few degrees under the CPU sensor's own spikes. Amber from 95 °C until it drops below 92 |
| RAM | Share in use, then used of total |
| GPU | The discrete GPU, always: busiest engine (Task Manager's GPU figure) and VRAM used of total, from the kernel's GPU counters, which never wake it. Temperature, power and clock come from NVIDIA's driver, and only while the GPU is busy anyway or a `"gpu": true` server runs, because asking the driver keeps an Optimus dGPU from powering down. "idle" means DevDeck has stopped asking; "asleep" means the GPU is powered off |
| iGPU | The integrated GPU: busiest engine, and GPU memory in use (its dedicated carve-out plus shared system memory) |
| Disk | Read (R) and write (W) per second across all disks. Hover for Active time |
| Net | Received (↓) and sent (↑) per second on the physical adapters (Wi-Fi, Ethernet). VPN tunnels such as Tailscale aren't added on top: their traffic already crosses those adapters |
| Up | Time since Windows started |

Each server:

| Shown as | What it is |
|---|---|
| LED green / amber / red / blue | live / booting or stopping / crashed (exited on its own) / its port is held by something started outside DevDeck |
| Readout memory, Memory chart | Private working set of the whole tree. This is Task Manager's "Memory" column |
| CPU | Share of the whole machine (all 16 threads), from the job's CPU time |
| Working set | Resident memory including pages shared with other processes |
| Private bytes, Peak commit | Committed memory now, and the most the tree ever had committed at once |
| Processes | Alive in the job now, and every process it has spawned since start |
| Disk read / write | I/O through the job's handles per second (hover for totals) |
| Boot | Seconds from pressing start to the URL's port accepting connections. Hover for best and average |
| Run time, all | Total time this server has run from DevDeck, across restarts |
| VRAM, GPU chart | Per server, once it has touched the GPU: dedicated GPU memory of the whole tree, and its busiest GPU engine (Task Manager's "Dedicated GPU memory" and "GPU" columns). Read from the kernel's GPU counters, which never wake the dGPU |

Windows starts Microsoft Store apps (the Store build of `pwsh`, Store `python`, ...) in a job of
their own, outside the server's. DevDeck follows those by parent process instead. They count
toward the server's numbers, and Stop, Restart and Quit end them too.

Quitting from the tray, or `devdeck.exe --quit` (which `install.ps1` uses), stops everything. A
hard kill or crash of DevDeck still ends everything inside the job, but not those Store-app
processes.

When a port is busy, start is refused and the readout names the process holding it. If you
started a server in a terminal, its unit turns blue ("outside"), and the expanded panel has
**End outside process**.

## Files

| Path | What |
|---|---|
| `projects.json` | the server list (the installed exe reads this file; `DEVDECK_CONFIG` overrides) |
| `%LOCALAPPDATA%\DevDeck\logs\<id>.log` | each server's output; the previous run is kept as `<id>.prev.log` |
| `%LOCALAPPDATA%\DevDeck\state.json` | window position, pin state, starts, run time, boot times |

## Building

Tauri 2 with a plain HTML/CSS/JS page in `ui/` (no bundler). The Rust side is `src/`:

- `deck.rs` covers start/stop, sampling and the snapshot.
- `win.rs` covers job objects, the process table, TCP listeners and shell helpers.
- `sysmon.rs` reads the machine meters: CPU clock and temperature, disk and network.
- `adapters.rs` lists the GPUs and their power state, `gpuproc.rs` reads the kernel's GPU counters (per server and per GPU), and `gpu.rs` asks NVIDIA's driver for temperature, power and clock.
- `gitinfo.rs`, `config.rs` and `persist.rs` handle git, the server list and saved state.

`cargo test` runs the unit tests (counter-name parsing, GPU load math, thermal zones). The
ignored tests are probes against the real hardware, run with
`cargo test <name> -- --ignored --nocapture`: `probe_adapters` (GPUs, power state, load),
`probe_sysmon` and `probe_cost` (meters and what a tick costs), `probe_deck` (the whole sampler;
`DEVDECK_PROBE_SECS`, `DEVDECK_PROBE_OUT`), and `probe_server_gpu` (starts the first project of
`DEVDECK_CONFIG`, which should use the GPU, and checks its GPU work is attributed to it). The
probes keep their saved state in `%TEMP%\devdeck-probe`, away from the installed widget's.

`cargo build --release` works on this machine's gnullvm toolchain. That toolchain has no
resource compiler (`rc.exe`/`windres`), which Tauri's build script needs for the exe icon and
manifest. So `vendor/tauri-winres` is a patched copy that writes the `.res` file itself;
`rust-lld` links that directly. `icons/make-icon.ps1` redraws the icon.
