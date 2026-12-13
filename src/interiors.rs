//! GTA VI (`1.0.2.1`) `CInteriorProxy` pool scanner and uncapper.
//!
//! Walking through a newly unlocked exterior door only reveals a modeled interior if the
//! building's `CInteriorProxy` is neither capped (`flags & 0x2000`) nor disabled
//! (`flags & 0x8000`). Both bits block `CInteriorProxy_SetRequestedState` (`0x0548_3220`) via
//! `if ((proxy[0xB1] & 0xA0) == 0)`.
//!
//! When Auto-Uncap is enabled, we scan `g_InteriorProxyPool` (`0x09E5_76C8`) near the player,
//! uncap/enable any capped or disabled proxies while recording their original flags, and request
//! full streaming (`state = 4`) so the real interior loads as you approach. On Restore or unload,
//! every modified proxy is reverted to its original capped/disabled state.

use alloc::vec::Vec;
use core::ptr;

use viper::Vec3;
use viper_rt::link::game_addr;

/// Global pointer to `InteriorProxyPool`.
const RVA_INTERIOR_PROXY_POOL: u32 = 0x09E5_76C8;

/// `void CInteriorProxy_SetIsCapped(CInteriorProxy* proxy, u8 capped)`.
const RVA_PROXY_SET_IS_CAPPED: u32 = 0x0266_4870;
const PROLOGUE_PROXY_SET_IS_CAPPED: [u8; 4] = [0x56, 0x53, 0x48, 0x83];

/// `void CInteriorProxy_SetRequestedState(CInteriorProxy* proxy, u32 requester, u8 state, u8 immediate)`.
const RVA_PROXY_SET_REQUESTED_STATE: u32 = 0x0548_3220;
const PROLOGUE_PROXY_SET_REQUESTED_STATE: [u8; 4] = [0x41, 0x56, 0x56, 0x57];

/// `InteriorProxyPool` field offsets (verified from `InteriorProxy_GetLocationAndName`).
const POOL_BASE: usize = 0x00;
const POOL_STRIDE: usize = 0x08;
const POOL_COUNT: usize = 0x0C;
const POOL_SLOT_FLAGS: usize = 0x28;
const POOL_LIVE_MASK: usize = 0x30;

/// `CInteriorProxy` field offsets.
const PROXY_POS: usize = 0x20;
const PROXY_FLAGS_U16: usize = 0xB0;
const PROXY_LOAD_STATE: usize = 0xC1;
const PROXY_CAP_FLAGS: usize = 0xC4;
const PROXY_NAME_HASH: usize = 0x110;

/// Bit 13 of `flags` (`+0xB0`, byte `+0xB1` bit `0x20`): interior is capped.
pub const PROXY_FLAG_CAPPED: u16 = 0x2000;
/// Bit 15 of `flags` (`+0xB0`, byte `+0xB1` bit `0x80`): interior is disabled.
pub const PROXY_FLAG_DISABLED: u16 = 0x8000;
/// Bit 4 of `cap_flags` (`+0xC4`): cap requested.
pub const PROXY_CAP_REQ_BIT: u8 = 0x10;

/// Script requester index (`a2 = 4`) and FULL interior state (`a3 = 4`) used by `PIN_INTERIOR_IN_MEMORY`.
const REQUESTER_SCRIPT: u32 = 4;
const STATE_FULL: u8 = 4;
const LOAD_STATE_READY_MIN: u8 = 4;

/// Sanity bounds for the pool header.
const MAX_PROXY_SLOTS: u32 = 65_536;
const MIN_PROXY_STRIDE: u32 = 0x120;
const MAX_PROXY_STRIDE: u32 = 0x1000;
const MAX_TRACKED_PROXIES: usize = 1024;
/// Minimum radius for uncapping/streaming interiors so rooms load before reaching the doorway.
const MIN_UNCAP_RADIUS_M: f32 = 35.0;

/// Original cap/disable state of a `CInteriorProxy` we uncapped, for clean restoration.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TrackedProxy {
    pub slot: u32,
    pub name_hash: u64,
    pub orig_flags_b0: u16,
    pub orig_cap_c4: u8,
}

/// Summary of one nearby interior proxy scan/uncap pass.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct InteriorScanReport {
    /// Live `CInteriorProxy` entries within scan radius.
    pub nearby_total: u32,
    /// Nearby proxies currently loaded (`load_state >= 4`).
    pub nearby_ready: u32,
    /// Nearby proxies that were capped or disabled before this pass.
    pub nearby_blocked_before: u32,
    /// Proxies uncapped/enabled during this pass.
    pub uncapped_this_pass: u32,
    /// Total proxies currently tracked for restoration.
    pub total_tracked: usize,
}

#[inline]
pub const fn is_proxy_blocked(flags_b0: u16) -> bool {
    (flags_b0 & (PROXY_FLAG_CAPPED | PROXY_FLAG_DISABLED)) != 0
}

#[inline]
unsafe fn rd<T: Copy>(addr: usize) -> T {
    ptr::read_unaligned(addr as *const T)
}

#[inline]
unsafe fn wr<T>(addr: usize, val: T) {
    ptr::write_unaligned(addr as *mut T, val);
}

#[inline]
fn prologue_matches(rva: u32, expected: [u8; 4]) -> bool {
    let addr = game_addr(rva);
    if addr == 0 {
        return false;
    }
    let got: [u8; 4] = unsafe { rd(addr) };
    got == expected
}

/// Verifies the 4-byte function prologues of the interior proxy hooks.
pub fn verify_signatures() -> bool {
    prologue_matches(RVA_PROXY_SET_IS_CAPPED, PROLOGUE_PROXY_SET_IS_CAPPED)
        && prologue_matches(
            RVA_PROXY_SET_REQUESTED_STATE,
            PROLOGUE_PROXY_SET_REQUESTED_STATE,
        )
}

#[inline]
unsafe fn proxy_set_is_capped(proxy: usize, capped: bool) {
    let f: extern "C" fn(usize, u8) -> usize =
        core::mem::transmute(game_addr(RVA_PROXY_SET_IS_CAPPED));
    let _ = f(proxy, u8::from(capped));
}

#[inline]
unsafe fn proxy_set_requested_state(proxy: usize, requester: u32, state: u8, immediate: u8) {
    let f: extern "C" fn(usize, u32, u8, u8) =
        core::mem::transmute(game_addr(RVA_PROXY_SET_REQUESTED_STATE));
    f(proxy, requester, state, immediate);
}

struct PoolView {
    base: usize,
    stride: usize,
    count: u32,
    slot_flags: usize,
    live_mask: u32,
}

unsafe fn read_proxy_pool() -> Option<PoolView> {
    let pool_ptr_addr = game_addr(RVA_INTERIOR_PROXY_POOL);
    if pool_ptr_addr == 0 {
        return None;
    }
    let pool = rd::<usize>(pool_ptr_addr);
    if pool == 0 {
        return None;
    }
    let base = rd::<usize>(pool + POOL_BASE);
    let stride = rd::<u32>(pool + POOL_STRIDE);
    let count = rd::<u32>(pool + POOL_COUNT);
    let slot_flags = rd::<usize>(pool + POOL_SLOT_FLAGS);
    let live_mask = rd::<u32>(pool + POOL_LIVE_MASK);
    if base == 0
        || slot_flags == 0
        || count == 0
        || count > MAX_PROXY_SLOTS
        || !(MIN_PROXY_STRIDE..=MAX_PROXY_STRIDE).contains(&stride)
    {
        return None;
    }
    Some(PoolView {
        base,
        stride: stride as usize,
        count,
        slot_flags,
        live_mask,
    })
}

#[inline]
unsafe fn proxy_slot_live(pv: &PoolView, slot: u32) -> Option<usize> {
    if slot >= pv.count {
        return None;
    }
    let flags = rd::<u32>(pv.slot_flags + (slot as usize) * 4);
    if (pv.live_mask & !flags) != 0 {
        return None;
    }
    Some(pv.base + (slot as usize) * pv.stride)
}

/// Scans `g_InteriorProxyPool` around `player_pos`, counts nearby interiors, and when `do_uncap`
/// is `true`, uncaps/enables any blocked interiors and requests full streaming for nearby ones.
pub fn scan_nearby_interiors(
    player_pos: Vec3,
    radius: f32,
    do_uncap: bool,
    tracked: &mut Vec<TrackedProxy>,
) -> InteriorScanReport {
    let mut rep = InteriorScanReport {
        total_tracked: tracked.len(),
        ..InteriorScanReport::default()
    };
    if !verify_signatures() || !player_pos.is_finite() || radius <= 0.0 {
        return rep;
    }
    let Some(pv) = (unsafe { read_proxy_pool() }) else {
        return rep;
    };

    let scan_radius = radius.max(MIN_UNCAP_RADIUS_M);

    for slot in 0..pv.count {
        let Some(proxy) = (unsafe { proxy_slot_live(&pv, slot) }) else {
            continue;
        };
        let x = unsafe { rd::<f32>(proxy + PROXY_POS) };
        let y = unsafe { rd::<f32>(proxy + PROXY_POS + 4) };
        let z = unsafe { rd::<f32>(proxy + PROXY_POS + 8) };
        let pos = Vec3::new(x, y, z);
        if !pos.is_finite() {
            continue;
        }
        let dist = pos.distance(player_pos);
        if !dist.is_finite() || dist > scan_radius {
            continue;
        }

        rep.nearby_total += 1;
        let flags_b0 = unsafe { rd::<u16>(proxy + PROXY_FLAGS_U16) };
        let load_state = unsafe { rd::<u8>(proxy + PROXY_LOAD_STATE) };
        let cap_c4 = unsafe { rd::<u8>(proxy + PROXY_CAP_FLAGS) };
        let name_hash = unsafe { rd::<u64>(proxy + PROXY_NAME_HASH) };

        if load_state >= LOAD_STATE_READY_MIN {
            rep.nearby_ready += 1;
        }
        if is_proxy_blocked(flags_b0) {
            rep.nearby_blocked_before += 1;
            if do_uncap {
                if !tracked.iter().any(|t| t.slot == slot) && tracked.len() < MAX_TRACKED_PROXIES {
                    tracked.push(TrackedProxy {
                        slot,
                        name_hash,
                        orig_flags_b0: flags_b0,
                        orig_cap_c4: cap_c4,
                    });
                }
                if (cap_c4 & PROXY_CAP_REQ_BIT) != 0 {
                    unsafe { wr::<u8>(proxy + PROXY_CAP_FLAGS, cap_c4 & !PROXY_CAP_REQ_BIT) };
                }
                if (flags_b0 & PROXY_FLAG_CAPPED) != 0 {
                    unsafe { proxy_set_is_capped(proxy, false) };
                }
                if (flags_b0 & PROXY_FLAG_DISABLED) != 0 {
                    let cur = unsafe { rd::<u16>(proxy + PROXY_FLAGS_U16) };
                    unsafe { wr::<u16>(proxy + PROXY_FLAGS_U16, cur & !PROXY_FLAG_DISABLED) };
                }
                unsafe {
                    proxy_set_requested_state(proxy, REQUESTER_SCRIPT, STATE_FULL, 0);
                }
                rep.uncapped_this_pass += 1;
            }
        } else if do_uncap && dist <= 25.0 && load_state < LOAD_STATE_READY_MIN {
            // Ensure nearby uncapped interiors stream promptly as the player approaches the door.
            unsafe {
                proxy_set_requested_state(proxy, REQUESTER_SCRIPT, STATE_FULL, 0);
            }
        }
    }

    rep.total_tracked = tracked.len();
    rep
}

/// Restores all tracked `CInteriorProxy` entries back to their original capped/disabled flags.
pub fn restore_all_interiors(tracked: &mut Vec<TrackedProxy>) -> u32 {
    if tracked.is_empty() || !verify_signatures() {
        tracked.clear();
        return 0;
    }
    let Some(pv) = (unsafe { read_proxy_pool() }) else {
        tracked.clear();
        return 0;
    };

    let mut restored = 0u32;
    for entry in tracked.iter() {
        let Some(proxy) = (unsafe { proxy_slot_live(&pv, entry.slot) }) else {
            continue;
        };
        let cur_name = unsafe { rd::<u64>(proxy + PROXY_NAME_HASH) };
        if cur_name != entry.name_hash {
            continue;
        }
        let cur_c4 = unsafe { rd::<u8>(proxy + PROXY_CAP_FLAGS) };
        let restored_c4 = (cur_c4 & !PROXY_CAP_REQ_BIT) | (entry.orig_cap_c4 & PROXY_CAP_REQ_BIT);
        unsafe { wr::<u8>(proxy + PROXY_CAP_FLAGS, restored_c4) };

        if (entry.orig_flags_b0 & PROXY_FLAG_CAPPED) != 0 {
            unsafe { proxy_set_is_capped(proxy, true) };
        }
        if (entry.orig_flags_b0 & PROXY_FLAG_DISABLED) != 0 {
            let cur_b0 = unsafe { rd::<u16>(proxy + PROXY_FLAGS_U16) };
            unsafe { wr::<u16>(proxy + PROXY_FLAGS_U16, cur_b0 | PROXY_FLAG_DISABLED) };
        }
        restored += 1;
    }
    tracked.clear();
    restored
}
