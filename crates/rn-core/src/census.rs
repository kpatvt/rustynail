//! Section 157K stage 1: the short-string census (cargo feature `str_census`, off by default; nothing of this exists in other builds).
//!
//! Counts, per process: strings created (by origin: the interpreter's `intern_short` / the JIT's `short_core` probe+commit),
//! strings found already interned, bytes hashed, bucket probe steps, and -- per created string, at its free or at exit -- whether
//! its PUC hash was ever computed (`extra != 0`: it was used as a table-node key: inserted) or whether it was ever looked up as a
//! key by the Rust table paths (`key_get`: `hgetshortstr`). The report goes to stderr when the heap is dropped
//! (`STRCENSUS` lines). Slow by design (a global map of live strings): never for timing.

use crate::string::LuaString;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::Mutex;

pub const INTERP: u8 = 1;
pub const JIT: u8 = 2;
const GOT: u8 = 4; // looked up as a key by the Rust table paths

const Z: AtomicU64 = AtomicU64::new(0);
static CREATED: [AtomicU64; 3] = [Z; 3];
static FOUND: [AtomicU64; 3] = [Z; 3];
static BYTES: [AtomicU64; 3] = [Z; 3];
static STEPS: [AtomicU64; 3] = [Z; 3];
static PROBES: [AtomicU64; 3] = [Z; 3];
static PROMOTE_BYTES: AtomicU64 = Z;
static PROMOTES: AtomicU64 = Z;
// finished strings by [origin][promoted][got]
const Z2: [AtomicU64; 2] = [Z; 2];
const Z22: [[AtomicU64; 2]; 2] = [Z2; 2];
static DONE: [[[AtomicU64; 2]; 2]; 3] = [Z22; 3];
static LIVE: Mutex<Option<HashMap<usize, u8>>> = Mutex::new(None);

/// A probe of the string table: `origin`, the bytes hashed, the chain steps walked, whether found.
pub fn probe(origin: u8, len: usize, steps: u64, found: bool) {
    let o = origin as usize;
    PROBES[o].fetch_add(1, Relaxed);
    BYTES[o].fetch_add(len as u64, Relaxed);
    STEPS[o].fetch_add(steps, Relaxed);
    if found {
        FOUND[o].fetch_add(1, Relaxed);
    }
}

pub fn created(origin: u8, p: *const LuaString) {
    CREATED[origin as usize].fetch_add(1, Relaxed);
    LIVE.lock()
        .unwrap()
        .get_or_insert_with(HashMap::new)
        .insert(p as usize, origin);
}

pub fn key_get(p: *const LuaString) {
    if let Some(m) = LIVE.lock().unwrap().as_mut() {
        if let Some(v) = m.get_mut(&(p as usize)) {
            *v |= GOT;
        }
    }
}

pub fn promoted(len: usize) {
    PROMOTES.fetch_add(1, Relaxed);
    PROMOTE_BYTES.fetch_add(len as u64, Relaxed);
}

/// A short string is freed (or the heap is dropped): tally it.
///
/// # Safety
/// `p` a live short string.
pub unsafe fn freed(p: *const LuaString) {
    let v = LIVE
        .lock()
        .unwrap()
        .as_mut()
        .and_then(|m| m.remove(&(p as usize)));
    if let Some(v) = v {
        // SAFETY: per the contract.
        let prom = unsafe { (*p).hdr.extra.get() != 0 } as usize;
        DONE[(v & 3) as usize][prom][(v >> 2 & 1) as usize].fetch_add(1, Relaxed);
    }
}

pub fn report() {
    let l = |a: &AtomicU64| a.load(Relaxed);
    for (name, o) in [("interp", 1usize), ("jit", 2)] {
        eprintln!(
            "STRCENSUS {name}: probes={} found={} created={} bytes_hashed={} chain_steps={} steps/probe={:.2}",
            l(&PROBES[o]),
            l(&FOUND[o]),
            l(&CREATED[o]),
            l(&BYTES[o]),
            l(&STEPS[o]),
            l(&STEPS[o]) as f64 / l(&PROBES[o]).max(1) as f64
        );
        let tot: u64 = (0..2)
            .flat_map(|p| (0..2).map(move |g| (p, g)))
            .map(|(p, g)| l(&DONE[o][p][g]))
            .sum();
        let prom: u64 = (0..2).map(|g| l(&DONE[o][1][g])).sum();
        let got_only = l(&DONE[o][0][1]);
        eprintln!(
            "STRCENSUS {name}: finished={tot} promoted(PUC hash computed)={prom} ({:.1}%) looked-up-only(never promoted)={got_only} never-key={}",
            100.0 * prom as f64 / tot.max(1) as f64,
            l(&DONE[o][0][0])
        );
    }
    eprintln!(
        "STRCENSUS promote_hash calls={} bytes={}",
        l(&PROMOTES),
        l(&PROMOTE_BYTES)
    );
}
