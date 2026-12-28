# heft — agent guide

Read-only Linux process monitor. Binary name `heft`.

## Start here

[HUMANS.md](HUMANS.md) — install, keys, XDG, cadence, rules file format, live
verify. Read it before touching a flag, column, key or rule.

## Layout

```text
src/cli.rs           clap Cli; the one --trend / --glyphs choice list; build.rs includes it for completions/man
src/main.rs          dispatch
src/lib.rs           modules
build.rs             clap_complete + clap_mangen → OUT_DIR/assets; HEFT_VERSION; rules.d → builtin_rules.rs
rules.d/             built-in rule files, one stage each
.git-sha             export-subst commit for tag tarballs (no .git for build.rs)
src/types.rs         Process, Metrics, HostTree, JSON shape
src/proc.rs          every visible PID; blank metrics on EACCES
src/cpu.rs           /proc/stat usr/sys/wait + per-pid utime/stime rates
src/mem.rs           meminfo used/Shmem/kernel/cache/Swap, zram, unified APU clip, host VRAM
src/io.rs            /proc/pid/io rates and smaps_rollup PSS + SwapPss
src/net.rs           per-netns rx/tx; container rows plus host-ns process rows
src/psi.rs           cgroup pressure; max of member `some` on multi-cgroup rows
src/gpu.rs           amdgpu/i915/xe fdinfo; dri/drm prefilter; oversized skip; drm-client-id dedupe; fd scan on PSS ticks; amdgpu remainder on Host → Containers
src/classify.rs      crash-helper owner, launcher payload hint, interactive shell
src/identity.rs      cgroup parse, merge key + display name
src/containers.rs    GET-only docker/podman; project vs per-container
src/group.rs         Host → User → Applications | User Services | Agent Sessions | Containers, System
src/bosun.rs         session names from `bosun api`, when bosun is installed
src/rules.rs         rules.d engine
src/config.rs        XDG view.json; strip_comments for it and rules.d
src/once.rs          columns, tree ordering, table and JSON
src/explain.rs       --explain PID
src/ui.rs            ratatui header + tree table
src/tty.rs           panic hook + signal handler; restores the terminal
src/num.rs           f64_of, sat_* — no silenced cast
src/glyph.rs         unicode, legacy or ascii; resolved once
src/keys.rs          the one TUI key list (man page too)
src/root.rs          --proc-root prefix; tests/live_proc.rs:a_proc_root_is_the_only_proc_heft_reads
src/caps.rs          --trend auto
src/kgp.rs           --trend kitty
src/sixel.rs         --trend sixel
tests/grouping.rs    tests/fixtures/; links the library
tests/live_proc.rs   real /proc; must hold in a bare container
tests/reconcile.rs   heft against /proc read independently
tests/tty_restore.rs SIGTERM/SIGHUP on a pty: terminal restored, exit 128+signal
tests/common/mod.rs  heft(), arr(), pids()
tests/fixtures/      gui/ desktop snapshot, zygote/ fallback, install-dir/ and appimage/ grouping by install location
packaging/aur/       three PKGBUILDs + release.sh
```

No `sysinfo` crate. No `nix` unless rustix cannot do it. `std` + `libc`, plus
`rustix` for dirfd-relative `/proc/<pid>` reads. Never `/proc/pid/mem`. Never
ptrace.

## Grouping invariants

Doc comments on the functions they constrain: `group::compute_place`,
`direct_place`, `container_place`, `system_place`, `user_place`, `spawned_app`,
`owning_app_ancestor`, `unique_descendant_ident`, `lying_scope_place`,
`worker_leaf_place`, `MAX_WALK`; `identity::app_scope_names`, `unit_line`,
`generic_fallback`; `classify::name_ref`, `crash_helper_app`; `rules.rs`
module doc.

## Surfaces, flags and columns

Each of these has one home; a second copy is the defect. Read [docs/surfaces.md](docs/surfaces.md) before touching a flag, column, key, overlay or TREND.

## Rules

Table-shaped decisions live in `rules.d/*.json`; procedures stay Rust
(ancestor walks, `crash_helper_app`, `launcher_payload_hint`,
`generic_fallback`, container/machine/System bucketing). `build.rs` embeds
the directory sorted (`read_dir` order is machine-dependent).

User-facing format: [HUMANS.md](HUMANS.md#rules). Engine contract a change
may extend but not alter:

- Stages `unit`, `class`, `session`, `app`, `placement`. First two union;
  the rest take the first. `session` before `classify::crash_helper_app`,
  `app` after, both in `group::direct_place` —
  `tests/grouping.rs:a_user_session_rule_runs_before_the_crash_helper_and_an_app_rule_after_it`.
- ASCII case folds on both sides at compile; haystacks are never lowercased.
- Source order (XDG, `/etc`, built-ins; `HEFT_RULES_PATH` in place of the
  first two) outranks file name.
- `disable` is collected from every compiled file before any rule is kept,
  applied to that file name in every source, never undone.
- Ids `[a-z0-9-]+`, unique per file. Empty list, `all`, `any` or string
  pattern fails the file; `script` outside a class rule whose classes are
  exactly `[anonymous_script]` is a silent miss (`judged` never sets
  `Facts::script`). Half a file loaded is a set nobody wrote.
- Placement is two lists (`Rules::deciding`): containers see `owner_uid`;
  identities see `fold_to`/`folder`. `override_place` only on Applications
  and User Services. `owner_uid` before workdir/bind-mount inference.

`group::Ctx::new` builds `judged` once per pid per tick; keyed on pid, valid
for one `Ctx` (one `build_tree`). Session and app rules allocate nothing
(`rules::tests::evaluation_allocates_nothing`, counted per thread).
`HEFT_BENCH_FIXTURE` / `HEFT_BENCH_ITERS` drive the `--ignored` timing
harnesses.

`tests/common::heft` points `HEFT_RULES_PATH` at a missing directory so a
developer `/etc/heft/rules.d` cannot reach a binary-driven test.

`--check-rules` never samples. `--explain` is `sample_placement` (one walk,
no rates); `locate` recurses `ProcNode::children` and offers no key for a
container or System row. `--fixture` dumps the `tests/grouping.rs` loader
shape; `a_fixture_dump_loads_as_a_fixture` holds it. Add a field there when
grouping starts reading one.

## Sampler

Read [docs/sampler.md](docs/sampler.md) before touching a metric formula, header bar, sampling thread, stall mark or the JSON shape.

## Packaging

[packaging/aur/README.md](packaging/aur/README.md).

## Gates

[CONTRIBUTING.md](CONTRIBUTING.md). Docker sock is optional in CI; grouping
uses `tests/fixtures/`.

`live_proc::heft_does_not_grow_while_it_follows` watches heft's own RSS
across a `--follow` window with several PSS ticks — not a ceiling, because
one tight enough to catch a leak in seconds is below a busy host. It guards
the walk pool: a fresh thread per walk leaves glibc arenas climbing.

Cast lints in `Cargo.toml` are denied and none are silenced: `From`/`try_from`
or `src/num.rs`.

## Git

Remote `Rethunk-Tech/heft`, public, Apache-2.0. `publish = false` is a
decision ([HUMANS.md](HUMANS.md#install)); do not drop it without asking.
