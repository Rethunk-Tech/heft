use std::collections::{HashMap, HashSet};
use std::hash::{BuildHasherDefault, Hasher};
use std::sync::Arc;

use serde::{Deserialize, Serialize};

/// A map keyed on pid. Pids are small integers the kernel hands out, so
/// `SipHash`'s resistance to chosen keys buys nothing here; it was 3.1% of
/// heft's user time before these maps took `PidHasher`.
pub type PidMap<V> = HashMap<u32, V, BuildHasherDefault<PidHasher>>;
pub type PidSet = HashSet<u32, BuildHasherDefault<PidHasher>>;

/// One multiply by the 64-bit golden ratio: hashbrown indexes by the low
/// bits and tags by the top seven, and the multiply spreads a run of
/// consecutive pids across both.
#[derive(Default)]
pub struct PidHasher(u64);

const GOLDEN: u64 = 0x9E37_79B9_7F4A_7C15;

impl Hasher for PidHasher {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 = (self.0.rotate_left(8) ^ u64::from(b)).wrapping_mul(GOLDEN);
        }
    }

    fn write_u32(&mut self, n: u32) {
        self.0 = u64::from(n).wrapping_mul(GOLDEN);
    }
}

#[derive(Clone, Debug, Default)]
pub struct Process {
    pub pid: u32,
    pub ppid: u32,
    pub pgrp: i32,
    pub uid: u32,
    /// `PF_KTHREAD` from `/proc/pid/stat` flags. Also gates the io/fdinfo/PSS
    /// reads a kernel thread has no files for.
    pub kthread: bool,
    pub comm: String,
    /// Field 3 of `/proc/pid/stat`. The file is already parsed for
    /// utime/stime, so this costs no extra read. Blank on aggregate rows.
    pub state: Option<char>,
    pub exe: Option<String>,
    /// Shared, so a tick that carries the identity copies no strings.
    pub cmdline: Arc<[String]>,
    /// `/proc/<pid>/cwd`, reread with argv. Empty for a kernel thread and
    /// when the link cannot be read. A `chdir` shows up on that same cadence.
    pub cwd: Arc<str>,
    pub cgroup: Arc<str>,
    pub utime: u64,
    pub stime: u64,
    /// `num_threads` and `starttime`, fields 20 and 22 of `/proc/pid/stat` —
    /// the file already parsed for utime/stime, so neither costs a read.
    pub threads: Option<u64>,
    pub starttime_ticks: Option<u64>,
    pub rss_pages: Option<u64>,
    pub pss_kb: Option<u64>,
    /// `SwapPss:` from the same `smaps_rollup` read as `pss_kb`, so it costs no
    /// extra file and arrives on the same `--pss-interval` cadence.
    pub swap_pss_kb: Option<u64>,
    /// `rss_pages` when `smaps_rollup` was last actually read, and how many PSS
    /// periods ago that was: what `proc::rollup_holds` weighs to skip a read.
    pub rollup_rss_pages: Option<u64>,
    pub rollup_periods: u32,
    /// Ticks this process has been walked, which staggers when
    /// `proc::read_pid` rereads the identity files it otherwise carries.
    pub walks: u32,
    /// The v2 cgroup id `cgroup` was read at, when `PIDFD_GET_INFO` gave one.
    pub cgroup_id: Option<u64>,
    /// fds in the table at the last fd scan.
    pub fd_count: Option<u32>,
    /// `start_code`, `end_code`, `start_stack` from `stat`: new on every exec.
    pub exec_mark: (u64, u64, u64),
    pub read_bytes: Option<u64>,
    pub write_bytes: Option<u64>,
    pub gpu: GpuCounters,
    /// fd numbers whose `/proc/pid/fd` link names a drm device, as of the last
    /// fd table scan; `gpu::read_pid` carries it between PSS ticks.
    pub drm_fds: Vec<u32>,
}

#[derive(Clone, Debug, Default)]
pub struct GpuCounters {
    pub(crate) vram_bytes: Option<u64>,
    pub(crate) gtt_bytes: Option<u64>,
    pub(crate) gfx_ns: Option<u64>,
    pub(crate) compute_ns: Option<u64>,
    /// xe reports engine busy in GPU cycles instead of nanoseconds. Already
    /// divided by the class capacity; `total_cycles` is the divisor.
    pub(crate) gfx_cycles: Option<u64>,
    pub(crate) compute_cycles: Option<u64>,
    /// The GPU timestamp both cycle counters are measured against. One clock
    /// per device, so it is carried, never summed.
    pub(crate) total_cycles: Option<u64>,
}

/// Kernel constants every per-PID rate divides by. Read once at startup;
/// they never change while heft runs.
#[derive(Clone, Copy, Debug, Default)]
pub struct HostHeader {
    pub nproc: u32,
    pub clk_tck: u64,
    pub page_size: u64,
}

#[derive(Clone, Debug, Default, Serialize)]
pub(crate) struct Metrics {
    pub(crate) cpu_core_pct: f64,
    pub(crate) cpu_machine_pct: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) rss_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) pss_bytes: Option<u64>,
    /// `SwapPss`, not `Swap`: a swapped-out page shared by four processes is
    /// one page of swap, and `Swap` bills it to each of them, so a summed tree
    /// would report four. PSS is apportioned for the same reason, and the
    /// summed-PSS-fits-in-RAM invariant depends on that apportionment holding
    /// for swap too. Blank when the host has no swap configured.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) swap_bytes: Option<u64>,
    /// Threads sum the way `nproc` does: heft's `N` is a process count, so a
    /// process that spawned 4000 threads was indistinguishable from one that
    /// spawned none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) threads: Option<u64>,
    /// Open file descriptors, from the last scan of the fd table. A kernel
    /// thread has no table, and a process stays blank until the first scan;
    /// between scans `proc` holds the last count the way it holds PSS. Summed
    /// like `threads`: `N` is a process count, so a row that opened thousands
    /// of fds was indistinguishable from one that opened none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) fds: Option<u64>,
    /// Seconds since the process started. On a row covering several processes
    /// this is the OLDEST of them — when the thing on this row first appeared
    /// — never a sum, which for a duration would be meaningless. `accumulate`
    /// takes the max for that reason, and a max is why no roll-up assertion
    /// can read it as a total.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) age_secs: Option<u64>,
    /// Kernel state letter, only on a process row. `accumulate` leaves it
    /// out: a folder has no single letter.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) state: Option<char>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) disk_r_bps: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) disk_w_bps: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) vram_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) gtt_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) gfx_pct: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) compute_pct: Option<f64>,
    /// `/proc/<pid>/net/dev` is per network namespace, not per process.
    /// Container rows carry that container's netns; other process rows carry
    /// the host namespace. `accumulate` leaves them out: summing a namespace
    /// total into a folder, User or Host row would present it as that row's own.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) net_rx_bps: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) net_tx_bps: Option<f64>,
    /// Percent of the interval this row's cgroup had at least one task stalled
    /// on the resource. Like the netns pair, `accumulate` leaves these out: a
    /// percentage of an interval is not a quantity, so summing two cgroups'
    /// stall would produce a number the kernel never measured. A row only
    /// carries them when it *is* one non-root cgroup; see `psi`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) cpu_stall_pct: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) io_stall_pct: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) mem_stall_pct: Option<f64>,
    /// Cgroup v2 `memory.current`. Identity and container rows only; `psi`
    /// fills them from the same directory it already opens for pressure.
    /// `accumulate` leaves them out: a folder, User or Host row is not one
    /// cgroup. Several cgroups on a row are summed at apply, not here.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) cgroup_mem_current_bytes: Option<u64>,
    /// Cgroup v2 `memory.max`. Absent when the file reads `max` (unlimited)
    /// or is unreadable. Several cgroups: the smallest finite limit.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) cgroup_mem_max_bytes: Option<u64>,
}

impl Metrics {
    pub(crate) fn accumulate(&mut self, other: &Self) {
        self.cpu_core_pct += other.cpu_core_pct;
        self.cpu_machine_pct += other.cpu_machine_pct;
        self.rss_bytes = sum_opt(self.rss_bytes, other.rss_bytes);
        self.pss_bytes = sum_opt(self.pss_bytes, other.pss_bytes);
        self.swap_bytes = sum_opt(self.swap_bytes, other.swap_bytes);
        self.threads = sum_opt(self.threads, other.threads);
        self.fds = sum_opt(self.fds, other.fds);
        self.age_secs = self.age_secs.max(other.age_secs);
        // state is not summed; see its field comment.
        self.disk_r_bps = sum_opt(self.disk_r_bps, other.disk_r_bps);
        self.disk_w_bps = sum_opt(self.disk_w_bps, other.disk_w_bps);
        self.vram_bytes = sum_opt(self.vram_bytes, other.vram_bytes);
        self.gtt_bytes = sum_opt(self.gtt_bytes, other.gtt_bytes);
        self.gfx_pct = sum_opt(self.gfx_pct, other.gfx_pct);
        self.compute_pct = sum_opt(self.compute_pct, other.compute_pct);
        // net_rx_bps / net_tx_bps, the three *_stall_pct, and the cgroup
        // memory pair are not summed; see their field comments.
    }
}

/// What `sum_opt` adds. Integers saturate: a wrapped byte or count sum prints
/// garbage, a saturated one stays monotonic. Floats just add.
pub(crate) trait Addend: Copy + Default {
    fn plus(self, other: Self) -> Self;
}

impl Addend for u64 {
    fn plus(self, other: Self) -> Self {
        self.saturating_add(other)
    }
}

impl Addend for f64 {
    fn plus(self, other: Self) -> Self {
        self + other
    }
}

/// Blank plus a number is that number; the sum is blank only when both are.
pub(crate) fn sum_opt<T: Addend>(a: Option<T>, b: Option<T>) -> Option<T> {
    match (a, b) {
        (None, None) => None,
        (x, y) => Some(x.unwrap_or_default().plus(y.unwrap_or_default())),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Folder {
    Applications,
    UserServices,
    AgentSessions,
    Containers,
    System,
}

impl Folder {
    /// The heading every surface draws for this folder.
    #[must_use]
    pub const fn title(self) -> &'static str {
        match self {
            Self::Applications => "Applications",
            Self::UserServices => "User Services",
            Self::AgentSessions => "Agent Sessions",
            Self::Containers => "Containers",
            Self::System => "System",
        }
    }
}

/// Flattened onto the host as `swap_used_bytes` and `swap_total_bytes`.
#[derive(Clone, Copy, Debug, Default, Serialize)]
pub(crate) struct HostSwap {
    pub(crate) swap_used_bytes: u64,
    pub(crate) swap_total_bytes: u64,
}

const fn host_swap_absent(swap: &HostSwap) -> bool {
    swap.swap_total_bytes == 0
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct HostTree {
    /// When this sample was taken, unix seconds. A `--json --follow` stream is
    /// one document per line with no other clock in it, so a reader holding two
    /// lines has nothing else to tell how far apart they were sampled.
    pub sampled_at: u64,
    /// The kernel's own thread count, from `/proc/loadavg`. A global counter
    /// rather than a walk, so it survives what hides pids from `/proc`, which
    /// is what makes it a check on how much of the machine heft can see.
    ///
    /// Not serialized: it exists to qualify what the tree reports, and a
    /// consumer of the JSON is reading the tree itself.
    #[serde(skip)]
    pub(crate) kernel_threads: Option<u64>,
    /// The threads the walk saw, set by `once::keep_users` before `--user`
    /// cuts any User out, so that comparison with `kernel_threads` still
    /// measures what `/proc` hid rather than what the user asked to leave out.
    /// `None` on an uncut tree, where the tree's own sum is that figure.
    #[serde(skip)]
    pub(crate) walked_threads: Option<u64>,
    pub(crate) nproc: u32,
    pub(crate) cpu_pct: f64,
    pub(crate) cpu_user_pct: f64,
    pub(crate) cpu_system_pct: f64,
    pub(crate) cpu_wait_pct: f64,
    pub(crate) mem_used_bytes: u64,
    pub(crate) mem_total_bytes: u64,
    pub(crate) mem_buffers_bytes: u64,
    pub(crate) mem_cached_bytes: u64,
    /// `Shmem:`, the part of `mem_cached_bytes` that is inside
    /// `mem_used_bytes` because the kernel cannot reclaim it.
    pub(crate) mem_shmem_bytes: u64,
    /// RAM held by zram's compressed store, summed over devices: inside
    /// `mem_used_bytes` and in no process's PSS.
    pub(crate) zram_used_bytes: u64,
    /// `SUnreclaim` + `PageTables` + `KernelStack`, inside `mem_used_bytes`.
    pub(crate) mem_kernel_bytes: u64,
    /// Reclaimable slab, outside `mem_used_bytes` like reclaimable cache.
    pub(crate) mem_sreclaimable_bytes: u64,
    /// `AnonPages`, inside `mem_used_bytes`.
    pub(crate) mem_anon_bytes: u64,
    /// Both keys, or neither. `SwapTotal: 0` is a machine with no swap, and
    /// the text host line prints nothing then. A used count of zero on a host
    /// that does have swap is a reading, so it stays.
    #[serde(flatten, skip_serializing_if = "host_swap_absent")]
    pub(crate) swap: HostSwap,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) vram_used_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) vram_total_bytes: Option<u64>,
    /// The kernel's `mem_info_gtt_used`, where the driver publishes one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) gtt_used_bytes: Option<u64>,
    pub(crate) unified_memory: bool,
    /// The kernel's own machine-wide `some avg10`, for the header only. The
    /// table's stall columns are interval deltas instead; the two time bases
    /// are deliberate, the way gfx%/compute% already use two formulas.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) psi_cpu_avg10: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) psi_io_avg10: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) psi_mem_avg10: Option<f64>,
    pub users: Vec<UserNode>,
    pub containers: Vec<IdentNode>,
    pub system: Vec<IdentNode>,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct UserNode {
    pub uid: u32,
    pub(crate) name: String,
    pub applications: Vec<IdentNode>,
    pub user_services: Vec<IdentNode>,
    pub agent_sessions: Vec<IdentNode>,
    pub containers: Vec<IdentNode>,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct IdentNode {
    pub id: String,
    pub(crate) nproc: u32,
    #[serde(flatten)]
    pub(crate) metrics: Metrics,
    pub instances: Vec<InstanceNode>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub containers: Vec<MemberContainer>,
    /// Agent Sessions rows only.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) scope: Option<ScopeInfo>,
}

/// What an Agent Sessions row knows about its systemd scope beyond the
/// processes in it.
#[derive(Clone, Debug, Default, Serialize)]
pub struct ScopeInfo {
    /// The anchor process's `comm` (`claude`, a freehand `python3.12`), or
    /// `gate` / `repo-ops` for a tool-run scope.
    pub(crate) kind: String,
    /// `bosun-cap-<pid>` names its anchor process; false means the scope
    /// outlived it. `None` where the number is not a pid heft can see.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) anchor_alive: Option<bool>,
    /// The transient unit's `Description=` when it says more than the unit
    /// name, so a launcher that sets one names the row.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) label: Option<String>,
    /// Packages of the `npm exec` servers running in the scope, never their
    /// arguments (an API key rides there).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) mcp: Vec<String>,
    /// The `mcp` entries another of this user's scopes runs as well.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) mcp_shared: Vec<String>,
}

impl IdentNode {
    /// One instance whose key is this row's id plus its unit suffix, which
    /// says nothing the row does not. A key that adds something (an app's
    /// scope, a `pgid:`) or a second instance still gets its own row.
    pub(crate) fn lone_instance_repeats_id(&self) -> bool {
        let [inst] = self.instances.as_slice() else {
            return false;
        };
        inst.key
            .strip_prefix(&self.id)
            .is_some_and(|rest| matches!(rest, "" | ".scope" | ".service"))
    }

    /// The row name every surface draws: an agent scope says what it is and
    /// whether it was left behind.
    pub(crate) fn title(&self) -> String {
        let Some(s) = &self.scope else {
            return self.id.clone();
        };
        let note = if s.anchor_alive == Some(false) {
            "orphaned"
        } else {
            s.label.as_deref().unwrap_or(&s.kind)
        };
        format!("{} ({note})", self.id)
    }
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct MemberContainer {
    pub(crate) id: String,
    pub(crate) nproc: u32,
    #[serde(flatten)]
    pub(crate) metrics: Metrics,
    pub(crate) processes: Vec<ProcNode>,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct InstanceNode {
    pub(crate) key: String,
    pub(crate) nproc: u32,
    #[serde(flatten)]
    pub(crate) metrics: Metrics,
    pub processes: Vec<ProcNode>,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct ProcNode {
    pub(crate) pid: u32,
    pub name: String,
    /// The argv this process was started with, space-joined. `name` is the exe
    /// basename, so nothing else on the node answers which of four identical
    /// workers holds `--port 8080`.
    ///
    /// Serialized, so a `--follow` reader can identify a process from the
    /// record alone. Going back to `/proc` is not equivalent: by the time a
    /// line is read the pid may be gone, or worse, reused.
    pub cmdline: String,
    /// Working directory. The exe basename and argv can both omit the repo a
    /// process is in; `/` still matches this. Empty when it could not be read.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub cwd: String,
    #[serde(flatten)]
    pub(crate) metrics: Metrics,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub children: Vec<Self>,
}

pub(crate) fn folder_nproc(idents: &[IdentNode]) -> u32 {
    idents.iter().map(|i| i.nproc).sum()
}

pub(crate) fn sum_idents(idents: &[IdentNode]) -> Metrics {
    let mut m = Metrics::default();
    for i in idents {
        m.accumulate(&i.metrics);
    }
    m
}

pub(crate) fn user_metrics(user: &UserNode) -> Metrics {
    let mut m = sum_idents(&user.applications);
    m.accumulate(&sum_idents(&user.user_services));
    m.accumulate(&sum_idents(&user.agent_sessions));
    m.accumulate(&sum_idents(&user.containers));
    m
}

pub(crate) fn user_nproc(user: &UserNode) -> u32 {
    folder_nproc(&user.applications)
        + folder_nproc(&user.user_services)
        + folder_nproc(&user.agent_sessions)
        + folder_nproc(&user.containers)
}

pub(crate) fn tree_host_nproc(tree: &HostTree) -> u32 {
    tree.users.iter().map(user_nproc).sum::<u32>()
        + folder_nproc(&tree.containers)
        + folder_nproc(&tree.system)
}

pub(crate) fn host_metrics(tree: &HostTree) -> Metrics {
    let mut m = sum_idents(&tree.containers);
    m.accumulate(&sum_idents(&tree.system));
    for u in &tree.users {
        m.accumulate(&user_metrics(u));
    }
    m
}

/// Errors here only ever reach `main`, which prints them and exits, so nothing
/// matches on a variant. `Box<dyn Error>` gets the `?` conversions from std;
/// it need not be `Send` because the sampler thread returns `io::Result`.
pub type Error = Box<dyn std::error::Error>;

#[cfg(test)]
mod tests {
    use super::Metrics;

    /// The rule both the netns pair and the stall trio depend on. Every other
    /// column here is a quantity that adds up; these are a namespace's traffic
    /// and a percentage of an interval, and a folder, User or Host row that
    /// summed them would present one cgroup's stall as its own. Guarding it on
    /// `accumulate` catches it at the only place it could go wrong, rather
    /// than on whichever row happened to be checked.
    #[test]
    fn a_rate_that_belongs_to_one_namespace_or_cgroup_is_never_summed() {
        let with = |v: f64| Metrics {
            pss_bytes: Some(4),
            net_rx_bps: Some(v),
            net_tx_bps: Some(v),
            cpu_stall_pct: Some(v),
            io_stall_pct: Some(v),
            mem_stall_pct: Some(v),
            cgroup_mem_current_bytes: Some(10),
            cgroup_mem_max_bytes: Some(20),
            ..Metrics::default()
        };
        let mut folder = with(10.0);
        folder.accumulate(&with(20.0));

        assert_eq!(folder.pss_bytes, Some(8), "quantities still add up");
        assert_eq!(folder.fds, None, "a blank fd count is not a zero");
        for (name, got) in [
            ("net_rx_bps", folder.net_rx_bps),
            ("net_tx_bps", folder.net_tx_bps),
            ("cpu_stall_pct", folder.cpu_stall_pct),
            ("io_stall_pct", folder.io_stall_pct),
            ("mem_stall_pct", folder.mem_stall_pct),
        ] {
            assert_eq!(got, Some(10.0), "{name} was summed into its parent");
        }
        assert_eq!(folder.cgroup_mem_current_bytes, Some(10));
        assert_eq!(folder.cgroup_mem_max_bytes, Some(20));
    }

    /// `N` counts processes. Open fds add the way threads do, and a count
    /// heft has not scanned yet is absent from `--json` rather than `0`.
    #[test]
    fn open_fds_sum_and_a_blank_is_left_out_of_json() {
        let row = |n| Metrics {
            fds: Some(n),
            ..Metrics::default()
        };
        let mut summed = row(4);
        summed.accumulate(&row(6));
        assert_eq!(summed.fds, Some(10));
        let mut blank = Metrics::default();
        blank.accumulate(&row(3));
        assert_eq!(blank.fds, Some(3));

        let omitted = serde_json::to_value(Metrics::default()).unwrap();
        assert!(omitted.get("fds").is_none(), "{omitted}");
        let present = serde_json::to_value(row(3)).unwrap();
        assert_eq!(present["fds"], 3);
    }

    /// A host with no swap drops both host keys, matching the text host line.
    /// A host that has swap keeps both, including a used count of zero.
    #[test]
    fn a_host_with_no_swap_omits_both_swap_keys() {
        use super::{HostSwap, HostTree};

        let none = serde_json::to_value(HostTree::default()).unwrap();
        assert!(none.get("swap_used_bytes").is_none(), "{none}");
        assert!(none.get("swap_total_bytes").is_none(), "{none}");
        assert!(none.get("kernel_threads").is_none(), "{none}");
        assert!(none.get("walked_threads").is_none(), "{none}");

        let idle = HostTree {
            swap: HostSwap {
                swap_used_bytes: 0,
                swap_total_bytes: 8 * 1024,
            },
            ..HostTree::default()
        };
        let idle = serde_json::to_value(&idle).unwrap();
        assert_eq!(idle["swap_used_bytes"], 0);
        assert_eq!(idle["swap_total_bytes"], 8 * 1024);

        let used = HostTree {
            swap: HostSwap {
                swap_used_bytes: 2 * 1024,
                swap_total_bytes: 8 * 1024,
            },
            ..HostTree::default()
        };
        let used = serde_json::to_value(&used).unwrap();
        assert_eq!(used["swap_used_bytes"], 2 * 1024);
        assert_eq!(used["swap_total_bytes"], 8 * 1024);
        assert!(used.get("kernel_threads").is_none());
        assert!(used.get("walked_threads").is_none());
    }
}
