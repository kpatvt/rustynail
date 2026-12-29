//! Single-pass cache of `RUSTYNAIL_*` environment variables.
//!
//! Scans the process environment once on first lookup and keeps only UTF-8 entries
//! whose key starts with `"RUSTYNAIL_"`, eliminating repeated linear scans of
//! `environ` during startup. Do NOT use this for variables mutated at runtime
//! via `std::env::set_var` (such as `RUSTYNAIL_JIT_TRACE` and `RUSTYNAIL_JIT_VERBOSE`).

use std::sync::OnceLock;

static CACHE: OnceLock<Box<[(String, String)]>> = OnceLock::new();

#[cfg(unix)]
fn init() -> Box<[(String, String)]> {
    extern "C" {
        static environ: *const *const std::ffi::c_char;
    }
    const PREFIX: &[u8] = b"RUSTYNAIL_";
    let mut entries = Vec::new();
    // SAFETY: `environ` is a null-terminated array of NUL-terminated C strings initialized by crt0;
    // read once at startup before any worker threads mutate the environment.
    unsafe {
        let mut p = environ;
        if !p.is_null() {
            while !(*p).is_null() {
                let s = std::ffi::CStr::from_ptr(*p).to_bytes();
                if s.starts_with(PREFIX) {
                    if let Some(eq) = s.iter().position(|&b| b == b'=') {
                        if let (Ok(ks), Ok(vs)) = (
                            std::str::from_utf8(&s[..eq]),
                            std::str::from_utf8(&s[eq + 1..]),
                        ) {
                            entries.push((ks.to_owned(), vs.to_owned()));
                        }
                    }
                }
                p = p.add(1);
            }
        }
    }
    entries.into_boxed_slice()
}

#[cfg(not(unix))]
fn init() -> Box<[(String, String)]> {
    let mut entries = Vec::new();
    for (k, v) in std::env::vars_os() {
        if let (Some(ks), Some(vs)) = (k.to_str(), v.to_str()) {
            if ks.starts_with("RUSTYNAIL_") {
                entries.push((ks.to_owned(), vs.to_owned()));
            }
        }
    }
    entries.into_boxed_slice()
}

/// Returns the cached UTF-8 value of a `RUSTYNAIL_*` environment variable, if set.
#[inline]
pub fn get(key: &str) -> Option<&'static str> {
    let entries = CACHE.get_or_init(init);
    entries
        .iter()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.as_str())
}
