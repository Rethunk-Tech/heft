//! Agent session names from `bosun api GET /api/board`, where a `bosun`
//! binary is on `PATH`. The first call waits for the board; later calls read
//! the last answer and start a refresh in the background once it is stale, so
//! a sample never blocks on bosun. Skipped under `--proc-root`: the board
//! describes this machine, not the root being read.

use serde::Deserialize;
use std::collections::HashMap;
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

const REFRESH: Duration = Duration::from_secs(15);
const NAME_CHARS: usize = 40;

#[derive(Default)]
struct Cache {
    at: Option<Instant>,
    refreshing: bool,
    by_pid: HashMap<u32, String>,
}

#[derive(Deserialize)]
struct Board {
    instances: Vec<Instance>,
}

#[derive(Deserialize)]
struct Instance {
    #[serde(default)]
    pid: u32,
    #[serde(default)]
    name: String,
    #[serde(default)]
    state: String,
}

fn cache() -> &'static Mutex<Cache> {
    static CACHE: OnceLock<Mutex<Cache>> = OnceLock::new();
    CACHE.get_or_init(Mutex::default)
}

/// `name, state` of the board session whose `claude` process is `pid`.
pub(crate) fn session_label(pid: u32) -> Option<String> {
    if !crate::root::prefix().is_empty() {
        return None;
    }
    let mut c = cache().lock().ok()?;
    match c.at {
        None => {
            c.by_pid = fetch().unwrap_or_default();
            c.at = Some(Instant::now());
        }
        Some(t) if t.elapsed() > REFRESH && !c.refreshing => {
            c.refreshing = true;
            std::thread::spawn(|| {
                let fresh = fetch();
                if let Ok(mut c) = cache().lock() {
                    if let Some(fresh) = fresh {
                        c.by_pid = fresh;
                    }
                    c.at = Some(Instant::now());
                    c.refreshing = false;
                }
            });
        }
        Some(_) => {}
    }
    c.by_pid.get(&pid).cloned()
}

fn fetch() -> Option<HashMap<u32, String>> {
    let out = Command::new("bosun")
        .args(["api", "--timeout", "2000", "GET", "/api/board"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    parse(&out.stdout)
}

fn parse(body: &[u8]) -> Option<HashMap<u32, String>> {
    let board: Board = serde_json::from_slice(body).ok()?;
    Some(
        board
            .instances
            .into_iter()
            .filter(|i| i.pid != 0)
            .map(|i| {
                let name: String = i.name.chars().take(NAME_CHARS).collect();
                (i.pid, format!("{name}, {}", i.state))
            })
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_board_names_each_running_session_by_pid() {
        let board = br#"{"instances":[
            {"pid":42,"name":"fix the build","state":"working","cwd":"/x"},
            {"pid":0,"name":"finished","state":"done"}]}"#;
        let got = super::parse(board).unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(got[&42], "fix the build, working");
    }
}
