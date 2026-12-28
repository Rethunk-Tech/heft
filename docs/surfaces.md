# Surfaces, flags and columns

What, where it lives, and the rule. Each of these has one home; a second copy is the defect.

- `--follow` loop (`proc::sample_stream`): honours `--pss-interval`; `once::follow_table` / `follow_json` share `render_table` and `json_text` with the one-shot pair
- flag over `view.json` (`main::resolve_view`): `--hide` adds; every other flag overwrites. Only `sort`, `desc`, `filter`, `hide_columns`, `column_order` are read back (`users`, `top` are `#[serde(skip)]`). `--once` from `config::load_view()`; `--json` from `View::default()`. `--top`/`--hide`/`--order` `conflicts_with = "json"`. `--filter` is not: `once::keep_filtered`
- unknown `--sort` (clap `InvalidValue` via `once::sort_labels`): not `Sort::from_label`'s fallback (stale `view.json` must not stop the monitor). `src/cli.rs` cannot reach `COLUMNS`: `build.rs` includes it standalone
- bad regex (`once::Filter::new` → `None`): clap `InvalidValue`, a `view.json` warning, or the TUI `?` footer
- escaping process text (`once::printable`): tree and `--json` keep raw strings; TUI relies on ratatui dropping controls
- `--filter` / `/` haystack (`TableRow::search` / `Flat::search` (`once::haystack`)): `ProcNode::cmdline` is argv; `cwd` when non-empty. `cmdline` always serialized; `cwd` when non-empty
- `Set::Legacy` vs `Set::Unicode` (`glyph::spark_ramp` only): `glyph.rs` says why `detect` never returns Legacy
- `--trend kitty` / `sixel` / `auto` (`kgp.rs` / `sixel.rs` / `caps.rs`): module docs; `ui::resolve_trend`; `tty::hold_shm`
- `i` and `?` (`ui::popup`, `ui::Overlay`): one overlay at a time
- TREND scale (`ui::trend_scale`, one per frame): `ui::spark` and `kgp::paint` both draw against it
- `spark` column (`Column::fmt` empty; `ui::draw` substitutes): only `Columns::for_tui` includes it; `Sort::step` skips it (`key: None`); `--order` validates `column_labels()` not `sort_labels()`
- column model (`once::COLUMNS` via `once::Columns`): rebuilt on `H`/`u`; `config::default_hidden` hides `rss` and the stall trio when `hide_columns` is absent. `--json` ignores visibility
