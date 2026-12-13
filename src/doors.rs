//! GTA VI (`1.0.2.1`) native `CDoorSystem` and `CObjectDoorComponent` interface.
//!
//! Every world door object in GTA VI owns Object ECS Component 5 (`CObjectDoorComponent`), which
//! holds a pointer to its `CDoorSystemData` at `+0x40`. `CDoorSystemData` computes its effective
//! lock/state bitmask (`+0x34`) from 13 priority layers (`lock_slots[0..13]` at `+0x40..+0xA8`,
//! slot 12 highest).
//!
//! Writing our unlock mask (`LOCK_CLEAR_MASK = 0x0038_0001`, value `0`) into slot 12 with
//! `clear_lower = 0` via `CDoorSystemData_SetLockSlot`:
//! - leaves every vanilla/script/mission lock layer (`0..11`) completely untouched;
//! - recomputes effective flags (`CDoorSystemData_RecomputeFlags`) and triggers the game's own
//!   lock-state transition (`CObjectDoorComp_OnLockStateChanged`), which automatically unfreezes
//!   the door's physics body, unseals barred doors, and synchronizes double-door partners;
//! - lets us restore every door back to its exact vanilla lock state in a single call
//!   (`CDoorSystemData_ClearLockSlot(data, 12)`).

use alloc::vec::Vec;
use core::ptr;

use viper::Vec3;
use viper_rt::command::{self as raw_cmd, Args};
use viper_rt::engine::{self, Pool};
use viper_rt::link::game_addr;

/// `CObjectDoorComponent* ObjectEcs_GetComp5(u32 entity_id)`.
const RVA_OBJECT_ECS_GET_COMP5: u32 = 0x04FB_BE70;
const PROLOGUE_OBJECT_ECS_GET_COMP5: [u8; 4] = [0x89, 0xC8, 0x25, 0x00];

/// `CDoorSystemData* CDoorSystem_FindDoorByHash(u64 door_hash)` (RW-locked SwissTable lookup).
const RVA_DOOR_SYSTEM_FIND_BY_HASH: u32 = 0x0068_6700;
const PROLOGUE_DOOR_SYSTEM_FIND_BY_HASH: [u8; 4] = [0x41, 0x57, 0x41, 0x56];

/// `void CDoorSystemData_SetLockSlot(CDoorSystemData*, u16 slot, const DoorFlagRequest*, u8 clear_lower)`.
const RVA_DOOR_SET_LOCK_SLOT: u32 = 0x0136_0120;
const PROLOGUE_DOOR_SET_LOCK_SLOT: [u8; 4] = [0x41, 0x57, 0x41, 0x56];

/// `void CDoorSystemData_ClearLockSlot(CDoorSystemData*, u16 slot)`.
const RVA_DOOR_CLEAR_LOCK_SLOT: u32 = 0x0121_9100;
const PROLOGUE_DOOR_CLEAR_LOCK_SLOT: [u8; 4] = [0x56, 0x57, 0x53, 0x48];

/// Script command handler `Native_DoorSystemSetOpenRatio(u64 door_hash, f32 ratio, bool force, bool hold_open)`.
const RVA_NATIVE_SET_OPEN_RATIO: u32 = 0x03CD_6E50;
const PROLOGUE_NATIVE_SET_OPEN_RATIO: [u8; 4] = [0x56, 0x57, 0x48, 0x83];

/// `CObjectDoorComponent` offset to `CDoorSystemData*`.
const COMP5_DOOR_DATA: usize = 0x40;

/// `CDoorSystemData` field offsets (verified in `game_scarlett_master.exe` 1.0.2.1).
const DATA_DOOR_HASH: usize = 0x10;
const DATA_FLAGS: usize = 0x34;
const DATA_LOCK_SLOT_12_MASK: usize = 0xA0;
const DATA_SCRIPT_OWNER_SLOT8: usize = 0xD4;
const DATA_SCRIPT_OWNER_SLOT7: usize = 0xD8;
const DATA_SCRIPT_OWNER_SLOT4: usize = 0xDC;
const DATA_CURRENT_OPEN_RATIO_F16: usize = 0xEA;

/// Highest-priority lock layer (`0..13`), unused by game scripts and missions.
pub const MOD_LOCK_SLOT: u16 = 12;

/// `CDoorSystemData::flags` bit 0: standard lock.
pub const FLAG_LOCKED: u32 = 0x0000_0001;
/// `CDoorSystemData::flags` bit 19: sealed / permanent lock (blocks open when bit 21 is 0).
pub const FLAG_SEALED: u32 = 0x0008_0000;
/// `CDoorSystemData::flags` bit 20: barricaded / key-locked.
pub const FLAG_BARRICADED: u32 = 0x0010_0000;
/// `CDoorSystemData::flags` bit 21: frozen shut (locks physics body via `PhysicsComponent::SetFrozen`).
pub const FLAG_FROZEN_SHUT: u32 = 0x0020_0000;

/// Complete lock-clearing bitmask matching `CDoorSystemData_CanOpenFromFlags` (`0x02C17F30`).
pub const LOCK_CLEAR_MASK: u32 = FLAG_LOCKED | FLAG_SEALED | FLAG_BARRICADED | FLAG_FROZEN_SHUT;

/// Maximum number of unique unlocked door hashes retained for restoration.
const MAX_TRACKED_DOORS: usize = 4096;

/// Proximity threshold (metres) for the optional Auto-Nudge feature.
pub const AUTO_NUDGE_DISTANCE_M: f32 = 3.0;
/// Target open ratio for Auto-Nudge (ajar enough to walk straight through).
pub const AUTO_NUDGE_RATIO: f32 = 0.55;
/// Target open ratio for manual "Swing Open Nearby Doors".
pub const MANUAL_SWING_RATIO: f32 = 0.85;

/// 12-byte lock-flag mutation request passed to `CDoorSystemData_SetLockSlot`.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DoorFlagRequest {
    /// Bits to write into `lock_slots[slot].mask`.
    pub mask: u32,
    /// Bit values to write into `lock_slots[slot].value`.
    pub value: u32,
    /// Bits to clear from `lock_slots[slot].mask`.
    pub clear: u32,
}

impl DoorFlagRequest {
    /// Request that forces all lock/seal/barricade/freeze bits to 0 on our priority slot.
    pub const fn unlock_all() -> Self {
        Self {
            mask: LOCK_CLEAR_MASK,
            value: 0,
            clear: 0,
        }
    }
}

/// Summary of one proximity door scan/unlock pass.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DoorScanReport {
    /// Total real door objects (`CObjectDoorComponent != null`) within radius.
    pub nearby_total: u32,
    /// Doors within radius that were locked before this pass.
    pub nearby_locked_before: u32,
    /// Doors unlocked during this pass.
    pub unlocked_this_pass: u32,
    /// Doors within radius that are unlocked after this pass.
    pub nearby_unlocked_now: u32,
    /// Doors skipped because `ignore_mission_doors` was on and a script owned the lock.
    pub skipped_mission: u32,
    /// Doors nudged open during this pass (when `auto_push_open` is on).
    pub nudged_this_pass: u32,
    /// Total unique door hashes currently overridden in slot 12.
    pub total_tracked: usize,
}

/// Exact inverse of `CDoorSystemData_CanOpenFromFlags` (`0x02C17F30`):
/// a door is freely openable iff `(flags & 0x28_0000) != 0x08_0000 && (flags & 0x30_0001) == 0`.
#[inline]
pub const fn is_locked_flags(flags: u32) -> bool {
    (flags & (FLAG_SEALED | FLAG_FROZEN_SHUT)) == FLAG_SEALED
        || (flags & (FLAG_LOCKED | FLAG_BARRICADED | FLAG_FROZEN_SHUT)) != 0
}

/// Pure `no_std` IEEE-754 binary16 (half-precision) to `f32` converter for reading
/// `CDoorSystemData::current_open_ratio_f16` (`+0xEA`).
pub fn f16_to_f32(bits: u16) -> f32 {
    let sign = ((bits & 0x8000) as u32) << 16;
    let exp = ((bits >> 10) & 0x1F) as u32;
    let frac = (bits & 0x03FF) as u32;

    let f32_bits = if exp == 0 {
        if frac == 0 {
            sign
        } else {
            // Subnormal half-precision value.
            let mut m = frac;
            let mut e: i32 = -14;
            while (m & 0x0400) == 0 {
                m <<= 1;
                e -= 1;
            }
            m &= 0x03FF;
            sign | (((e + 127) as u32) << 23) | (m << 13)
        }
    } else if exp == 0x1F {
        // Inf or NaN.
        sign | 0x7F80_0000 | (frac << 13)
    } else {
        sign | ((exp + (127 - 15)) << 23) | (frac << 13)
    };
    f32::from_bits(f32_bits)
}

/// Records `hash` in `tracked` without duplicates, respecting `MAX_TRACKED_DOORS`.
pub fn track_door_hash(tracked: &mut Vec<u64>, hash: u64) -> bool {
    if hash == 0 || tracked.contains(&hash) {
        return false;
    }
    if tracked.len() >= MAX_TRACKED_DOORS {
        return false;
    }
    tracked.push(hash);
    true
}

#[inline]
unsafe fn rd<T: Copy>(addr: usize) -> T {
    ptr::read_unaligned(addr as *const T)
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

/// Verifies the 4-byte function prologues of all required door engine entry points so an
/// unexpected game binary never executes an invalid jump.
pub fn verify_signatures() -> bool {
    prologue_matches(RVA_OBJECT_ECS_GET_COMP5, PROLOGUE_OBJECT_ECS_GET_COMP5)
        && prologue_matches(RVA_DOOR_SYSTEM_FIND_BY_HASH, PROLOGUE_DOOR_SYSTEM_FIND_BY_HASH)
        && prologue_matches(RVA_DOOR_SET_LOCK_SLOT, PROLOGUE_DOOR_SET_LOCK_SLOT)
        && prologue_matches(RVA_DOOR_CLEAR_LOCK_SLOT, PROLOGUE_DOOR_CLEAR_LOCK_SLOT)
        && prologue_matches(RVA_NATIVE_SET_OPEN_RATIO, PROLOGUE_NATIVE_SET_OPEN_RATIO)
}

#[inline]
unsafe fn get_door_comp(entity_id: u32) -> usize {
    let f: extern "C" fn(u32) -> usize = core::mem::transmute(game_addr(RVA_OBJECT_ECS_GET_COMP5));
    f(entity_id)
}

#[inline]
unsafe fn find_door_by_hash(door_hash: u64) -> usize {
    let f: extern "C" fn(u64) -> usize =
        core::mem::transmute(game_addr(RVA_DOOR_SYSTEM_FIND_BY_HASH));
    f(door_hash)
}

#[inline]
unsafe fn set_lock_slot(data: usize, slot: u16, req: &DoorFlagRequest, clear_lower: u8) {
    let f: extern "C" fn(usize, u16, *const DoorFlagRequest, u8) -> usize =
        core::mem::transmute(game_addr(RVA_DOOR_SET_LOCK_SLOT));
    let _ = f(data, slot, req as *const DoorFlagRequest, clear_lower);
}

#[inline]
unsafe fn clear_lock_slot(data: usize, slot: u16) {
    let f: extern "C" fn(usize, u16) -> usize =
        core::mem::transmute(game_addr(RVA_DOOR_CLEAR_LOCK_SLOT));
    let _ = f(data, slot);
}

#[inline]
unsafe fn set_door_open_ratio(door_hash: u64, ratio: f32, force: bool, hold_open: bool) {
    let mut args = Args::new();
    args.u64(door_hash)
        .f32(ratio.clamp(-1.0, 1.0))
        .bool(force)
        .bool(hold_open);
    let _ = raw_cmd::invoke(game_addr(RVA_NATIVE_SET_OPEN_RATIO), &args, 0);
}

/// Checks whether a door currently has an active script owner on slot 4, 7, or 8.
#[inline]
unsafe fn has_script_lock_owner(data: usize) -> bool {
    rd::<u32>(data + DATA_SCRIPT_OWNER_SLOT8) != 0
        || rd::<u32>(data + DATA_SCRIPT_OWNER_SLOT7) != 0
        || rd::<u32>(data + DATA_SCRIPT_OWNER_SLOT4) != 0
}

/// Scans live `CObject`s within `radius` of `player_pos`, counts real doors (`Comp5 != 0`),
/// optionally unlocks locked doors via slot 12, and optionally nudges very close doors open.
///
/// When `do_unlock` is `false`, performs a read-only status scan without modifying any door.
pub fn scan_nearby_doors(
    player_pos: Vec3,
    radius: f32,
    do_unlock: bool,
    ignore_mission_doors: bool,
    auto_push_open: bool,
    tracked: &mut Vec<u64>,
) -> DoorScanReport {
    let mut rep = DoorScanReport {
        total_tracked: tracked.len(),
        ..DoorScanReport::default()
    };
    if !verify_signatures() || !player_pos.is_finite() || radius <= 0.0 {
        return rep;
    }

    let unlock_req = DoorFlagRequest::unlock_all();

    for obj in Pool::Objects.live() {
        // SAFETY: `Pool::Objects.live()` yields only live object pointers.
        let pos = unsafe { engine::position(obj) };
        let dist = pos.distance(player_pos);
        if !dist.is_finite() || dist > radius {
            continue;
        }

        let eid = unsafe { engine::entity_id(obj) };
        let comp5 = unsafe { get_door_comp(eid) };
        if comp5 == 0 {
            // Non-door prop (table, wall, crate, pickup, etc.) — never touch!
            continue;
        }

        let data = unsafe { rd::<usize>(comp5 + COMP5_DOOR_DATA) };
        if data == 0 {
            continue;
        }

        rep.nearby_total += 1;
        let door_hash = unsafe { rd::<u64>(data + DATA_DOOR_HASH) };
        let flags_before = unsafe { rd::<u32>(data + DATA_FLAGS) };
        let locked_before = is_locked_flags(flags_before);
        if locked_before {
            rep.nearby_locked_before += 1;
        }

        let mut locked_now = locked_before;
        if do_unlock && locked_before {
            if ignore_mission_doors && unsafe { has_script_lock_owner(data) } {
                rep.skipped_mission += 1;
            } else {
                unsafe {
                    set_lock_slot(data, MOD_LOCK_SLOT, &unlock_req, 0);
                }
                track_door_hash(tracked, door_hash);
                let flags_after = unsafe { rd::<u32>(data + DATA_FLAGS) };
                locked_now = is_locked_flags(flags_after);
                if !locked_now {
                    rep.unlocked_this_pass += 1;
                }
            }
        }

        if !locked_now {
            rep.nearby_unlocked_now += 1;
            if do_unlock && auto_push_open && dist <= AUTO_NUDGE_DISTANCE_M && door_hash != 0 {
                let ratio = f16_to_f32(unsafe { rd::<u16>(data + DATA_CURRENT_OPEN_RATIO_F16) });
                if ratio.is_finite() && ratio.abs() < 0.25 {
                    unsafe {
                        set_door_open_ratio(door_hash, AUTO_NUDGE_RATIO, false, false);
                    }
                    rep.nudged_this_pass += 1;
                }
            }
        }
    }

    rep.total_tracked = tracked.len();
    rep
}

/// Pushes all unlocked real doors within `radius` open to `ratio` (e.g. `0.85`).
pub fn swing_open_nearby_doors(player_pos: Vec3, radius: f32, ratio: f32) -> u32 {
    if !verify_signatures() || !player_pos.is_finite() || radius <= 0.0 {
        return 0;
    }

    let mut swung = 0u32;
    for obj in Pool::Objects.live() {
        let pos = unsafe { engine::position(obj) };
        let dist = pos.distance(player_pos);
        if !dist.is_finite() || dist > radius {
            continue;
        }
        let eid = unsafe { engine::entity_id(obj) };
        let comp5 = unsafe { get_door_comp(eid) };
        if comp5 == 0 {
            continue;
        }
        let data = unsafe { rd::<usize>(comp5 + COMP5_DOOR_DATA) };
        if data == 0 {
            continue;
        }
        let flags = unsafe { rd::<u32>(data + DATA_FLAGS) };
        let door_hash = unsafe { rd::<u64>(data + DATA_DOOR_HASH) };
        if !is_locked_flags(flags) && door_hash != 0 {
            unsafe {
                set_door_open_ratio(door_hash, ratio, false, false);
            }
            swung += 1;
        }
    }
    swung
}

/// Restores every door we previously unlocked back to its exact vanilla lock state by clearing
/// priority slot 12 (`CDoorSystemData_ClearLockSlot`). Returns how many doors were restored.
pub fn restore_all_doors(tracked: &mut Vec<u64>) -> u32 {
    if tracked.is_empty() || !verify_signatures() {
        tracked.clear();
        return 0;
    }

    let mut restored = 0u32;
    for &hash in tracked.iter() {
        if hash == 0 {
            continue;
        }
        let data = unsafe { find_door_by_hash(hash) };
        if data == 0 {
            continue;
        }
        let slot_mask = unsafe { rd::<u32>(data + DATA_LOCK_SLOT_12_MASK) };
        if slot_mask != 0 {
            unsafe {
                clear_lock_slot(data, MOD_LOCK_SLOT);
            }
            restored += 1;
        }
    }
    tracked.clear();
    restored
}
