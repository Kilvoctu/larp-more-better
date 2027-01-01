//! Startup-only in-memory copy of `shaders.rpf`.
//!
//! Ported from Zlizz3R/faster-startup (MIT, Copyright (c) 2026 Zlizz3R),
//! part `shaders-from-memory`: during startup the title reads `shaders.rpf`
//! in ~105,000 pieces of about 5 KiB, waiting on the disk each time. Mapping
//! the file once and serving those synchronous reads from the map saves about
//! 5 seconds. Every other file, and `shaders.rpf` after startup, is read as
//! always. Nothing is written to disk.
//!
//! `LARP_SHADERS_FROM_MEMORY=0` disables it;
//! `LARP_SHADERS_FROM_MEMORY_VERIFY=1` leaves every read on the normal disk
//! path for an A/B comparison.

use std::ffi::c_void;
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{OnceLock, RwLock};
use std::time::Duration;

use windows_sys::Win32::Foundation::{
    CloseHandle, DUPLICATE_SAME_ACCESS, DuplicateHandle, HANDLE, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_SEQUENTIAL_SCAN, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    GetFileSizeEx, GetFinalPathNameByHandleW, OPEN_EXISTING,
};
use windows_sys::Win32::System::IO::OVERLAPPED;
use windows_sys::Win32::System::Memory::{
    CreateFileMappingW, FILE_MAP_READ, MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile, PAGE_READONLY,
    UnmapViewOfFile,
};
use windows_sys::Win32::System::Threading::GetCurrentProcess;

const GENERIC_READ: u32 = 0x8000_0000;
const MAX_PIECE: u32 = 1 << 20;
const RELEASE_AFTER: Duration = Duration::from_secs(20);
const SUFFIX: &[u16] = &[
    b'\\' as u16, b's' as u16, b'h' as u16, b'a' as u16, b'd' as u16, b'e' as u16,
    b'r' as u16, b's' as u16, b'.' as u16, b'r' as u16, b'p' as u16, b'f' as u16,
];

struct Map {
    base: *const u8,
    len: u64,
    keep: HANDLE,
}

// SAFETY: `base` and `keep` stay valid while the `RwLock` read guard that
// handed out a pointer is alive; only `let_go` takes the write guard to unmap.
unsafe impl Send for Map {}
unsafe impl Sync for Map {}

struct State {
    enabled: bool,
    attempted: bool,
    over: bool,
    others: [usize; 64],
    map: Option<Map>,
    served: u64,
}

impl State {
    fn new() -> Self {
        let verify = std::env::var("LARP_SHADERS_FROM_MEMORY_VERIFY")
            .ok()
            .is_some_and(|v| v.trim() == "1");
        // In verify mode leave every read to the normal guarded host ReadFile.
        let enabled = !verify
            && std::env::var("LARP_SHADERS_FROM_MEMORY")
                .ok()
                .is_none_or(|v| v.trim() != "0");
        if enabled {
            tracing::info!(verify, "faster startup: shaders.rpf from memory enabled");
        }
        Self {
            enabled,
            attempted: false,
            over: false,
            others: [0; 64],
            map: None,
            served: 0,
        }
    }
}

static STATE: OnceLock<RwLock<State>> = OnceLock::new();
static PREFETCHING: AtomicBool = AtomicBool::new(false);

fn state() -> &'static RwLock<State> {
    STATE.get_or_init(|| RwLock::new(State::new()))
}

unsafe fn same_object(a: HANDLE, b: HANDLE) -> bool {
    static ADDR: OnceLock<usize> = OnceLock::new();
    let addr = *ADDR.get_or_init(|| {
        crate::host::function("kernelbase.dll", "CompareObjectHandles").unwrap_or(0)
    });
    if addr == 0 {
        return false;
    }
    // SAFETY: kernelbase!CompareObjectHandles takes two handle values.
    let same: unsafe extern "system" fn(HANDLE, HANDLE) -> i32 = unsafe { std::mem::transmute(addr) };
    unsafe { same(a, b) != 0 }
}

/// True once the handle is the `shaders.rpf` the title opened. Maps the file on
/// first sight; never called while `state()`'s lock is held.
fn is_shaders(handle: usize) -> bool {
    let h = handle as HANDLE;
    {
        let s = state().read().unwrap_or_else(|e| e.into_inner());
        if !s.enabled || s.over {
            return false;
        }
        if let Some(map) = &s.map {
            // SAFETY: comparing handle values only.
            return unsafe { same_object(h, map.keep) };
        }
        let slot = (handle >> 2) & 63;
        if s.others[slot] == handle {
            return false;
        }
    }
    let mut path = [0u16; 600];
    // SAFETY: caller passes a live Win32 handle and a writable buffer.
    let len = unsafe { GetFinalPathNameByHandleW(h, path.as_mut_ptr(), (path.len() - 1) as u32, 0) };
    let slot = (handle >> 2) & 63;
    if len as usize >= SUFFIX.len()
        && len < (path.len() - 1) as u32
        && path[len as usize - SUFFIX.len()..len as usize]
            .iter()
            .zip(SUFFIX)
            .all(|(&a, &b)| (a as u8).eq_ignore_ascii_case(&(b as u8)))
    {
        let mut s = state().write().unwrap_or_else(|e| e.into_inner());
        if s.attempted {
            // SAFETY: `same_object` compares handle values only.
            let matched = s.map.as_ref().is_some_and(|m| unsafe { same_object(h, m.keep) });
            return matched;
        }
        s.attempted = true;
        let mut keep: HANDLE = ptr::null_mut();
        // SAFETY: duplicating a live handle in this process.
        let dup = unsafe {
            DuplicateHandle(
                GetCurrentProcess(), h, GetCurrentProcess(), &mut keep, 0, 0, DUPLICATE_SAME_ACCESS,
            )
        };
        if dup == 0 {
            tracing::warn!("faster startup: could not duplicate shaders.rpf handle; reading from disk");
            return false;
        }
        match unsafe { map_file(path.as_ptr(), keep) } {
            Some(map) => {
                s.map = Some(map);
                drop(s);
                spawn_prefetch();
                spawn_release();
                true
            }
            None => {
                unsafe { CloseHandle(keep) };
                false
            }
        }
    } else {
        let mut s = state().write().unwrap_or_else(|e| e.into_inner());
        s.others[slot] = handle;
        false
    }
}

/// # Safety
/// `path` is a NUL-terminated wide path and `keep` is an owned duplicate of
/// the title's `shaders.rpf` handle.
unsafe fn map_file(path: *const u16, keep: HANDLE) -> Option<Map> {
    // SAFETY: opening an existing read-only file with the path from
    // GetFinalPathNameByHandleW.
    let file = unsafe {
        CreateFileW(
            path,
            GENERIC_READ,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_SEQUENTIAL_SCAN,
            ptr::null_mut(),
        )
    };
    if file == INVALID_HANDLE_VALUE {
        return None;
    }
    let mut size = 0i64;
    // SAFETY: `file` is a live handle.
    let ok = unsafe { GetFileSizeEx(file, &mut size) } != 0 && size > 0;
    // SAFETY: `file` is a live handle.
    let mapping = if ok {
        unsafe { CreateFileMappingW(file, ptr::null(), PAGE_READONLY, 0, 0, ptr::null()) }
    } else {
        ptr::null_mut()
    };
    // SAFETY: `mapping` is a live mapping when non-null.
    let base = if !mapping.is_null() {
        unsafe { MapViewOfFile(mapping, FILE_MAP_READ, 0, 0, 0) }
    } else {
        MEMORY_MAPPED_VIEW_ADDRESS { Value: ptr::null_mut() }
    };
    // SAFETY: closing handles we created.
    unsafe {
        if !mapping.is_null() { let _ = CloseHandle(mapping); }
        let _ = CloseHandle(file);
    }
    if base.Value.is_null() {
        return None;
    }
    Some(Map { base: base.Value.cast(), len: size as u64, keep })
}

fn spawn_prefetch() {
    if PREFETCHING.swap(true, Ordering::AcqRel) {
        return;
    }
    std::thread::Builder::new()
        .name("larp-shaders-prefetch".into())
        .spawn(|| {
            let s = state().read().unwrap_or_else(|e| e.into_inner());
            if let Some(map) = &s.map {
                let mut sink = 0u8;
                let mut at = 0usize;
                while at < map.len as usize {
                    // SAFETY: the mapping covers `[0, map.len)` and the read
                    // guard keeps it alive.
                    sink ^= unsafe { map.base.add(at).read_volatile() };
                    at += 0x1000;
                }
                std::hint::black_box(sink);
                tracing::info!(mib = map.len >> 20, "faster startup: shaders.rpf mapped and prefetched");
            }
        })
        .ok();
}

fn spawn_release() {
    std::thread::Builder::new()
        .name("larp-shaders-release".into())
        .spawn(|| {
            std::thread::sleep(RELEASE_AFTER);
            let_go();
        })
        .ok();
}

/// Drops the map and reports how many reads were served.
pub(super) fn let_go() {
    let mut s = state().write().unwrap_or_else(|e| e.into_inner());
    s.over = true;
    let Some(map) = s.map.take() else { return };
    // SAFETY: no reader holds the write guard, so no pointer into `map` is live.
    unsafe {
        let _ = UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS { Value: map.base.cast_mut().cast() });
        let _ = CloseHandle(map.keep);
    }
    tracing::info!(served = s.served, "faster startup: shaders.rpf memory copy released");
}

/// Serves a synchronous `shaders.rpf` read from the map. `copy` runs while the
/// mapping's read guard is held so the title-memory write keeps all of larp's
/// guarded-page bookkeeping. Returns `None` to fall through to host `ReadFile`.
pub(super) fn serve(
    file: *mut c_void,
    buffer: *mut u8,
    len: u32,
    read: *mut u32,
    overlapped: *mut c_void,
    copy: impl FnOnce(*const u8, usize),
) -> Option<i32> {
    if len == 0 || len > MAX_PIECE || buffer.is_null() || read.is_null() || overlapped.is_null() {
        return None;
    }
    // SAFETY: `overlapped` is the caller's valid OVERLAPPED.
    let over = unsafe { &mut *(overlapped as *mut OVERLAPPED) };
    if !over.hEvent.is_null() {
        return None;
    }
    if !is_shaders(file as usize) {
        return None;
    }
    // SAFETY: `hEvent == null` means this overlapped carries the file offset
    // in its anonymous struct, as Windows specifies for synchronous reads.
    let from = unsafe {
        let off = over.Anonymous.Anonymous;
        (u64::from(off.OffsetHigh) << 32) | u64::from(off.Offset)
    };
    let s = state();
    {
        let guard = s.read().unwrap_or_else(|e| e.into_inner());
        let Some(map) = &guard.map else { return None };
        if from.saturating_add(u64::from(len)) > map.len {
            return None;
        }
        // SAFETY: `from + len <= map.len` and `copy` writes into the title's
        // destination under larp's guarded-page protocol in `files::ReadFile`.
        copy(unsafe { map.base.add(from as usize) }, len as usize);
    }
    let mut s = s.write().unwrap_or_else(|e| e.into_inner());
    s.served += 1;
    // SAFETY: `read` was checked non-null above and is the caller's `LPDWORD`.
    unsafe { *read = len };
    over.Internal = 0;
    over.InternalHigh = len as usize;
    Some(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn suffix_matches_only_shaders_rpf() {
        let yes: Vec<u16> = r"C:\Games\GTA6\shaders.rpf".encode_utf16().collect();
        let no: Vec<u16> = r"C:\Games\GTA6\shaders_backup.rpf".encode_utf16().collect();
        let matches = |p: &[u16]| {
            p.len() >= SUFFIX.len()
                && p[p.len() - SUFFIX.len()..]
                    .iter()
                    .zip(SUFFIX)
                    .all(|(&a, &b)| (a as u8).eq_ignore_ascii_case(&(b as u8)))
        };
        assert!(matches(&yes));
        assert!(!matches(&no));
    }
}
