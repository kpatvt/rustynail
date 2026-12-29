//! Section 123F (docs/JIT_TRACE.md): the interpreter's own machine code on 2 MiB pages.
//!
//! The binary's text is about 5 MB; the hot part of it (interpreter loop, trace compiler, runtime helpers) spans hundreds of 4 KiB
//! pages, more than the 64 entries of the L1 instruction TLB. At start-up, before any other thread exists, every whole 2 MiB-aligned
//! stretch of the executable's text mapping is replaced by an anonymous copy that the kernel backs with transparent huge pages:
//! a fresh 2 MiB-aligned private mapping is filled with the same bytes, made read + execute and moved over the original range with
//! one `mremap` (`MREMAP_FIXED`), so the code at every address is the same before and after and nothing has to be relocated.
//! `RUSTYNAIL_HUGETEXT=0` keeps the file mapping. Profilers keep symbolising the range: `mremap` emits no new mapping record.

#[cfg(target_os = "linux")]
pub(crate) fn remap() {
    if rn_core::env_cache::get("RUSTYNAIL_HUGETEXT") == Some("0") {
        return;
    }
    const HUGE: usize = 2 << 20;
    let here = remap as fn() as usize;
    let Ok(maps) = std::fs::read_to_string("/proc/self/maps") else {
        return;
    };
    let Some((lo, hi)) = maps.lines().find_map(|l| {
        let mut f = l.split_whitespace();
        let range = f.next()?;
        let perms = f.next()?;
        let (a, b) = range.split_once('-')?;
        let (a, b) = (
            usize::from_str_radix(a, 16).ok()?,
            usize::from_str_radix(b, 16).ok()?,
        );
        (perms.starts_with("r-x") && a <= here && here < b).then_some((a, b))
    }) else {
        return;
    };
    let start = (lo + HUGE - 1) & !(HUGE - 1);
    let end = hi & !(HUGE - 1);
    if end <= start {
        return;
    }
    let len = end - start;
    // SAFETY: plain system calls on a fresh private mapping; the only write into the program's own address space is the final `mremap`,
    // which replaces `[start, end)` (read + execute text of this executable, page-aligned) by pages holding the same bytes with the same
    // protection. No other thread runs yet (this is the first statement of `main`), so no code is executed from the range while it moves;
    // the caller's return address stays valid because the bytes behind it are identical. Every failure before the `mremap` releases the
    // new mapping and leaves the text as it was.
    unsafe {
        let raw = libc::mmap(
            std::ptr::null_mut(),
            len + HUGE,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE,
            -1,
            0,
        );
        if raw == libc::MAP_FAILED {
            return;
        }
        let raw = raw as usize;
        let new = (raw + HUGE - 1) & !(HUGE - 1);
        if new > raw {
            libc::munmap(raw as *mut libc::c_void, new - raw);
        }
        let tail = raw + len + HUGE - (new + len);
        if tail > 0 {
            libc::munmap((new + len) as *mut libc::c_void, tail);
        }
        libc::madvise(new as *mut libc::c_void, len, libc::MADV_HUGEPAGE);
        std::ptr::copy_nonoverlapping(start as *const u8, new as *mut u8, len);
        if libc::mprotect(
            new as *mut libc::c_void,
            len,
            libc::PROT_READ | libc::PROT_EXEC,
        ) != 0
        {
            libc::munmap(new as *mut libc::c_void, len);
            return;
        }
        let r = libc::mremap(
            new as *mut libc::c_void,
            len,
            len,
            libc::MREMAP_MAYMOVE | libc::MREMAP_FIXED,
            start as *mut libc::c_void,
        );
        if r == libc::MAP_FAILED {
            libc::munmap(new as *mut libc::c_void, len);
        }
    }
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn remap() {}
