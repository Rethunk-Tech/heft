# Sampler

- `%core`: `100 * Δ(utime+stime) / (CLK_TCK * dt)` (can exceed 100)
- `%machine`: `%core / nproc`
- RSS: `/proc/pid/statm`
- PSS: `/proc/pid/smaps_rollup` — cadence in [HUMANS.md](../HUMANS.md#run)
- SWAP: `SwapPss:` from that rollup (`Metrics::swap_bytes`)
- Host swap: `SwapTotal` − `SwapFree` (`SwapCached` is neither)
- THR: `num_threads`, field 20 of the already-parsed `stat`
- FD: last fd scan (`Process::fd_count`); blank on kernel threads and until that scan, then held like PSS
- AGE: `now - (btime + starttime / CLK_TCK)`; field 22; aggregates in `Metrics::age_secs`
- Disk R/W: Δ `read_bytes` / `write_bytes` from `/proc/pid/io`
- GPU mem: first published of `gpu::MEM_PREFIXES`; `vram`/`gtt` (amdgpu), `local0`/`system0` (i915), `vram0`/`gtt` (xe). amdgpu `mem_info_*_used` minus that sum, once, on Host → Containers (`gpu::apply_unattributed`)
- NETNS RX/TX: Δ non-`lo` from `/proc/<pid>/net/dev`; container scope pid on container rows, one host-ns pid on other process rows; new pid or backward counter discards the interval
- CPU/IO/MEM ST: Δ `some ... total=` µs over wall clock; several cgroups: max of members' `some`. Backward counter discards the interval
- Host `psi`: `some avg10` from `/proc/pressure/{cpu,io,memory}`; `--once`/`--json` host line (`psi::header_tail`)
- gfx% / compute%: `drm-engine-gfx`/`-render` and `-compute` ns deltas. xe: `drm-cycles-rcs`/`-ccs` over `drm-total-cycles-*`, each / `drm-engine-capacity-*` (`cpu::cycles_pct`). Two formulas, not unified

- CPU bar: `/proc/stat` Δ user+nice / system+irq+softirq / iowait; idle+steal unfilled
- MEM bar: one MemTotal width when APU VRAM is unified; order `ui::mem_key`, clip `mem::clip_used` (reclaimable cache beyond `used`)
- Discrete VRAM: own tank against `mem_info_vram_total`; only `vram` leaves MEM; GTT stays
- Swap: own row against `SwapTotal` (`ui::header_rows`)
- Layout: unbordered CPU + MEMORY, SWAP where present; discrete VRAM shares MEMORY (`ui::tank_widths`); `ui::bar_prefix` + `mem_header_line` width so brackets stack
- Disk R/W: table columns only, after compute, before the stall trio
- THR / FD / AGE: beside `N`, before metric columns
- CPU/IO/MEM ST: max, not sum or average. Folder/User/Host blank (`user-<uid>.slice` is not the User row; `system.slice` is not System; root-cgroup pressure is the machine's)
- Ordering: one comparator in `once.rs`; `None` last in either direction; name breaks ties

TUI sampling is a background thread; the ratatui loop never blocks on `/proc`.
`proc::WalkPool` is why the walk is a pool.

`ui::alarming` marks a stall column ≥ `STALL_ALARM` with `ui::alarm_style`
(red, else `REVERSED`). Reverse rather than a marker: `CPU ST` is six columns
and `100.0` is five. A large `%CORE` is work, not trouble.

JSON (`types.rs` `HostTree`): `{ "schema": 1, "host": …, "interval_secs": … }` plus
`pss_interval_secs` on `--json --follow`, plus `warnings` when seen threads
are under 90% of the kernel count. `swap_*_bytes` omitted when total is 0,
kept (including used 0) when the host has swap. `kernel_threads` /
`walked_threads` are `#[serde(skip)]`.
