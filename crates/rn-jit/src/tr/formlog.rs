//! Section 218CA: the formation log and its replay (a prototype of the formation-pinned A/B harness, docs/COMPILE_CORE.md section 11).
//!
//! Exists only in a build with the `jit-knobs` feature; the shipped build has the stub half (constant admissions the optimiser folds).
//!
//! * `RUSTYNAIL_JIT_FORMLOG=<path>`: one line per recording the cache starts, in start order, with its outcome: `R <line> <pc> <o>` (a root
//!   recording at the head `pc` of the prototype defined at `line`) or `S <line> <pc> <exit_pc> <frames> <o>` (a side recording at an exit of a
//!   family whose root head is `<line>:<pc>`; the exit re-executes `exit_pc` inside `frames` inlined frames); `<o>` is `i` (the recording was
//!   installed) or `f` (it aborted, failed in the pipeline or was dropped). The key names source positions only, so a log of one binary can
//!   be read by another.
//! * `RUSTYNAIL_JIT_FORMREPLAY=<path>`: reads such a log and replays, per key, the logged sequence of outcomes: the n-th start at a key RECORDS
//!   if the n-th logged start there was installed, is REFUSED as a transient failure (the head / exit fires again later) if it failed, and is
//!   VETOED for good (head parked, exit blacklisted) when the log has no n-th start. It cannot force a start the run does not reach (heat comes
//!   from the program's execution) nor the outcome of a recording it lets run. With `RUSTYNAIL_JIT_FORMREPLAY_MODE=count` it only caps the number
//!   of starts per key (no outcome forcing). At exit a line `# formreplay record=A refused=F vetoed_root=R vetoed_side=S` goes to stderr.
//!
//! With neither variable set every admission is `Record` after one `OnceLock` read.

/// What the replay says about a recording start.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Admit {
    /// Record (no replay, or the logged start at this key was installed).
    Record,
    /// The logged start at this key failed: refuse it as a transient failure.
    Refuse,
    /// The logged run made no more starts at this key: never start here.
    Veto,
}

#[cfg(feature = "jit-knobs")]
pub use imp::*;
#[cfg(not(feature = "jit-knobs"))]
pub use stub::*;

#[cfg(not(feature = "jit-knobs"))]
mod stub {
    use super::Admit;
    #[inline(always)]
    pub fn admit_root(_line: i32, _pc: u32) -> Admit {
        Admit::Record
    }
    #[inline(always)]
    pub fn admit_side(_line: i32, _pc: u32, _exit_pc: u32, _frames: usize) -> Admit {
        Admit::Record
    }
    #[inline(always)]
    pub fn installed() {}
}

#[cfg(feature = "jit-knobs")]
mod imp {
    use super::Admit;
    use std::collections::{HashMap, VecDeque};
    use std::io::Write as _;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Mutex, OnceLock};

    struct Log {
        f: std::fs::File,
        /// The key of the running recording, written with its outcome at the next start or at exit.
        pending: Option<String>,
    }

    struct St {
        log: Option<Mutex<Log>>,
        replay: Option<Mutex<HashMap<String, VecDeque<bool>>>>,
        count_only: bool,
    }

    static RECORD: AtomicU64 = AtomicU64::new(0);
    static REFUSE: AtomicU64 = AtomicU64::new(0);
    static VETO_ROOT: AtomicU64 = AtomicU64::new(0);
    static VETO_SIDE: AtomicU64 = AtomicU64::new(0);

    fn flush(l: &mut Log, o: char) {
        if let Some(k) = l.pending.take() {
            let _ = writeln!(l.f, "{k} {o}");
        }
    }

    fn st() -> &'static St {
        static S: OnceLock<St> = OnceLock::new();
        S.get_or_init(|| {
            let log = std::env::var_os("RUSTYNAIL_JIT_FORMLOG")
                .filter(|p| !p.is_empty())
                .and_then(|p| {
                    std::fs::OpenOptions::new()
                        .create(true)
                        .append(true)
                        .open(p)
                        .ok()
                        .map(|f| Mutex::new(Log { f, pending: None }))
                });
            let replay = std::env::var_os("RUSTYNAIL_JIT_FORMREPLAY")
                .filter(|p| !p.is_empty())
                .map(|p| {
                    let mut m: HashMap<String, VecDeque<bool>> = HashMap::new();
                    if let Ok(s) = std::fs::read_to_string(p) {
                        for l in s.lines().filter(|l| !l.starts_with('#') && !l.is_empty()) {
                            if let Some((k, o)) = l.trim().rsplit_once(' ') {
                                m.entry(k.to_string()).or_default().push_back(o == "i");
                            }
                        }
                    }
                    Mutex::new(m)
                });
            let count_only =
                std::env::var_os("RUSTYNAIL_JIT_FORMREPLAY_MODE").is_some_and(|v| v == "count");
            if replay.is_some() || log.is_some() {
                extern "C" fn at_exit() {
                    let s = st();
                    if let Some(l) = &s.log {
                        flush(&mut l.lock().unwrap_or_else(|e| e.into_inner()), 'f');
                    }
                    if s.replay.is_some() {
                        eprintln!(
                            "# formreplay record={} refused={} vetoed_root={} vetoed_side={}",
                            RECORD.load(Ordering::Relaxed),
                            REFUSE.load(Ordering::Relaxed),
                            VETO_ROOT.load(Ordering::Relaxed),
                            VETO_SIDE.load(Ordering::Relaxed)
                        );
                    }
                }
                // SAFETY: registers a plain `extern "C"` function without captured state.
                unsafe { libc::atexit(at_exit) };
            }
            St {
                log,
                replay,
                count_only,
            }
        })
    }

    fn on() -> bool {
        let s = st();
        s.log.is_some() || s.replay.is_some()
    }

    fn admit(key: String, side: bool) -> Admit {
        let s = st();
        let a = match &s.replay {
            None => Admit::Record,
            Some(r) => {
                let mut m = r.lock().unwrap_or_else(|e| e.into_inner());
                match m.get_mut(&key).and_then(VecDeque::pop_front) {
                    None => Admit::Veto,
                    Some(ok) if ok || s.count_only => Admit::Record,
                    Some(_) => Admit::Refuse,
                }
            }
        };
        match a {
            Admit::Record => &RECORD,
            Admit::Refuse => &REFUSE,
            Admit::Veto if side => &VETO_SIDE,
            Admit::Veto => &VETO_ROOT,
        }
        .fetch_add(1, Ordering::Relaxed);
        if a == Admit::Record {
            if let Some(l) = &s.log {
                let mut l = l.lock().unwrap_or_else(|e| e.into_inner());
                flush(&mut l, 'f');
                l.pending = Some(key);
            }
        }
        a
    }

    /// May a root recording start at the head `pc` of the prototype defined at `line`? (Logs the start when the log is on.)
    pub fn admit_root(line: i32, pc: u32) -> Admit {
        if !on() {
            return Admit::Record;
        }
        admit(format!("R {line} {pc}"), false)
    }

    /// May a side recording start at an exit (re-executing `exit_pc` inside `frames` inlined frames) of the family rooted at `line:pc`?
    pub fn admit_side(line: i32, pc: u32, exit_pc: u32, frames: usize) -> Admit {
        if !on() {
            return Admit::Record;
        }
        admit(format!("S {line} {pc} {exit_pc} {frames}"), true)
    }

    /// The running recording was installed (`cache::install`).
    pub fn installed() {
        if let Some(l) = &st().log {
            flush(&mut l.lock().unwrap_or_else(|e| e.into_inner()), 'i');
        }
    }
}
