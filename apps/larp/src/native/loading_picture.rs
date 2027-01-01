//! Startup-race guard for the loading picture's value handover at
//! `0x4E310F0`.
//!
//! Ported from Zlizz3R/faster-startup (MIT, Copyright (c) 2026 Zlizz3R),
//! part `loading-picture-values`. The loading picture is drawn by its own
//! thread; when a faster startup outruns the allocation of the picture's
//! value room (`0x77AE264`), that thread can try to hand changed values
//! (`0x8FCF880`, bit 3) over before the room exists and stop the game.
//! Until the room exists there is nothing to hand over, so return early.

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

const HAND_OVER_RVA: usize = 0x04E3_10F0;
/// First whole instructions of `0x4E310F0`: five pushes and `sub rsp, 0x70`.
/// No RIP-relative operand, so the trampoline needs no displacement fixups.
const HAND_OVER_DISPLACED: [u8; 10] = [0x41, 0x56, 0x56, 0x57, 0x55, 0x53, 0x48, 0x83, 0xEC, 0x70];
const ROOM_RVA: usize = 0x077A_E264;
const CHANGED_RVA: usize = 0x08FC_F880;
const CHANGED_PENDING: u32 = 8;

static TITLE_BASE: AtomicUsize = AtomicUsize::new(0);
static ORIGINAL: AtomicUsize = AtomicUsize::new(0);
static LEFT_OUT: AtomicU64 = AtomicU64::new(0);
static LOGGED: AtomicBool = AtomicBool::new(false);

#[inline]
fn should_skip(rdx: usize, r8: usize, room: u32, changed: u32) -> bool {
    rdx != 0 && r8 == 0 && room == 0
}

extern "system" fn guarded_hand_over(rcx: usize, rdx: usize, r8: usize, r9: usize) {
    let base = TITLE_BASE.load(Ordering::Relaxed);
    // SAFETY: `base` is the mapped title image installed before title code runs.
    let (room, changed) = unsafe {
        (
            ((base + ROOM_RVA) as *const u32).read_volatile(),
            ((base + CHANGED_RVA) as *const u32).read_volatile(),
        )
    };
    if should_skip(rdx, r8, room, changed) {
        if (changed & CHANGED_PENDING) != 0 && !LOGGED.swap(true, Ordering::Relaxed) {
            tracing::info!(
                "loading picture guard: skipped value handover before its room was allocated"
            );
        }
        LEFT_OUT.fetch_add(1, Ordering::Relaxed);
        return;
    }
    // SAFETY: `ORIGINAL` is the detour trampoline executing `HAND_OVER_DISPLACED`
    // and jumping to `0x4E310F0 + HAND_OVER_DISPLACED.len()`.
    let original: extern "system" fn(usize, usize, usize, usize) =
        unsafe { std::mem::transmute(ORIGINAL.load(Ordering::Acquire)) };
    original(rcx, rdx, r8, r9);
}

/// Installs the detour at `0x4E310F0` if the expected prologue is present.
pub(crate) fn install(base: usize) {
    // SAFETY: runs once after `v2.initialize` and before title code starts.
    let found = unsafe { ((base + HAND_OVER_RVA) as *const [u8; HAND_OVER_DISPLACED.len()]).read_unaligned() };
    if found != HAND_OVER_DISPLACED {
        tracing::warn!(
            "loading picture guard: unexpected prologue at {HAND_OVER_RVA:#x} ({found:02x?}), skipped"
        );
        return;
    }
    TITLE_BASE.store(base, Ordering::Release);
    // SAFETY: verified prologue, detour installed before any title thread runs.
    match unsafe {
        larp_loader::detour(
            base + HAND_OVER_RVA,
            &HAND_OVER_DISPLACED,
            &[],
            guarded_hand_over as *const () as usize,
            &ORIGINAL,
        )
    } {
        Ok(()) => tracing::info!("loading picture guard: installed at {HAND_OVER_RVA:#x}"),
        Err(err) => tracing::warn!("loading picture guard: detour skipped: {err}"),
    }
}

pub(crate) fn log_exit_summary() {
    let left = LEFT_OUT.load(Ordering::Relaxed);
    if left != 0 {
        tracing::info!(left, "loading picture guard: exit summary");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skips_only_pending_handover_with_no_room() {
        assert!(should_skip(0x1000, 0, 0, CHANGED_PENDING));
        assert!(!should_skip(0, 0, 0, CHANGED_PENDING));
        assert!(!should_skip(0x1000, 0x2000, 0, CHANGED_PENDING));
        assert!(!should_skip(0x1000, 0, 0x4000, CHANGED_PENDING));
        assert!(should_skip(0x1000, 0, 0, 0));
    }

    #[test]
    fn displaced_prologue_matches_retail() {
        assert_eq!(
            HAND_OVER_DISPLACED,
            [0x41, 0x56, 0x56, 0x57, 0x55, 0x53, 0x48, 0x83, 0xEC, 0x70]
        );
    }
}
