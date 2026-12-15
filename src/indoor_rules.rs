//! GTA VI (`1.0.2.1`) indoor / safehouse weapon & sprint restriction overrides.
//!
//! GTA VI enforces safehouse and interior restrictions through the player's
//! `CPlayerRestrictionCache` (`*(usize*)(PED_COMPONENT_51 + 0x1080)`), which stores a 96-bit
//! restriction bitmask at `+0x18`, `+0x1C`, and `+0x20` that the engine refreshes each frame from
//! active restriction volumes and queries via:
//!
//! - **`CheckZoneFlags_Pos` (`0x0057_78D0`):** called from `CheckZoneFlag_Ped` (`0x0057_78AC`) and
//!   the player weapon tick (`0x00D5_249C`). Gates `CanEquipForPed` (`0x0253_2380`),
//!   `IsWeaponAllowedInZone` (`0x0057_7710`), and combat/equip zone checks using block bits
//!   `0x16`/`0x17`/`0x1B` (`w0`), `0x2F`/`0x3B` (`w1`), `0x49` (`w2`), and positive-polarity allow
//!   bit `0x51` (`w2`).
//! - **`Cache_IsItemWhitelisted` (`0x0057_7A60`):** tail-jumped from `IsItemWhitelistedInZone`
//!   (`0x0057_7816`), consulted by `Equip_Request`, `CanEquipForPed`, and safehouse auto-holster
//!   checks.
//! - **`IsSprintBlocked` (`0x009F_5140`):** called from `ApplyMotionRestrictions` (`0x009F_4FA1`).
//!   When non-zero, `ApplyMotionRestrictions` copies indoor/safehouse locomotion restriction bits
//!   from `[cache + 0x1C]` into `CPedMotionData + 0x16C` (`0x0001_0CE0`, forcing walk-only indoors).
//! - **`PED_COMPONENT_51` (`0x04DA_6540`):** direct restriction-cache readers in the weapon
//!   holster tick (`0x00D5_20F2`), direct equip gate (`0x00D2_DFA6`), and weapon wheel update
//!   (`0x00D5_2E8E`).
//!
//! We install seven verified `viper_rt::hooks` redirects (six `CallSite`s and one `TailJumpSite`,
//! with full stock 5-byte restoration on `on_unload`) gated by lock-free atomics for the local
//! player only, paired with lightweight tick-level control/weapon-manager upkeep.

use core::ffi::c_void;
use core::ptr;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};

use viper::controls::{self, Control};
use viper::{Game, Ped};
use viper_rt::hooks::{self, CallSite, HookStatus, TailJumpSite};
use viper_rt::link::game_addr;

/// `PedComponent51* (u32 ecs_id)` — player component holding `CPlayerRestrictionCache*` at `+0x1080`.
const RVA_PED_COMP_51: u32 = 0x04DA_6540;
const PROLOGUE_PED_COMP_51: [u8; 4] = [0x89, 0xC8, 0x25, 0x00];

/// `CPedMotionData* (u32 ecs_id)` — ped locomotion component holding restriction flags at `+0x16C`.
const RVA_PED_MOTION: u32 = 0x04D9_F7C0;
const PROLOGUE_PED_MOTION: [u8; 4] = [0x89, 0xC8, 0x25, 0x00];

/// `CWeaponManager* (u32 ecs_id)` — weapon manager holding `WEAPON_MGR_ENABLED` at `+0x1454`.
const RVA_PED_WEAPON_MGR: u32 = 0x04F3_A1D0;
const PROLOGUE_PED_WEAPON_MGR: [u8; 4] = [0x89, 0xC8, 0x25, 0x00];

/// Engine's runtime 96-bit sprint-block bitmask read by `IsSprintBlocked` (`0x009F_5194`).
const RVA_GLOBAL_SPRINT_MASK: u32 = 0x099A_A0D4;

/// Verified direct `call rel32` sites and their stock targets.
const CALL_CHECK_ZONE_PED: u32 = 0x0057_78AC;
const CALL_CHECK_ZONE_WEAPON_TICK: u32 = 0x00D5_249C;
const RVA_CHECK_ZONE_FLAGS_POS: u32 = 0x0057_78D0;

const CALL_APPLY_MOTION_IS_SPRINT_BLOCKED: u32 = 0x009F_4FA1;
const RVA_IS_SPRINT_BLOCKED: u32 = 0x009F_5140;

const CALL_WEAPON_HOLSTER_COMP51: u32 = 0x00D5_20F2;
const CALL_WEAPON_EQUIP_COMP51: u32 = 0x00D2_DFA6;
const CALL_WEAPON_WHEEL_COMP51: u32 = 0x00D5_2E8E;

const JMP_IS_ITEM_WHITELISTED: u32 = 0x0057_7816;
const RVA_CACHE_IS_ITEM_WHITELISTED: u32 = 0x0057_7A60;

const ORIG_CALL_CHECK_ZONE_PED: [u8; 5] = [0xE8, 0x1F, 0x00, 0x00, 0x00];
const ORIG_CALL_CHECK_ZONE_WEAPON_TICK: [u8; 5] = [0xE8, 0x2F, 0x54, 0x82, 0xFF];
const ORIG_CALL_IS_SPRINT_BLOCKED: [u8; 5] = [0xE8, 0x9A, 0x01, 0x00, 0x00];
const ORIG_CALL_WEAPON_HOLSTER_COMP51: [u8; 5] = [0xE8, 0x49, 0x44, 0x05, 0x04];
const ORIG_CALL_WEAPON_EQUIP_COMP51: [u8; 5] = [0xE8, 0x95, 0x85, 0x07, 0x04];
const ORIG_CALL_WEAPON_WHEEL_COMP51: [u8; 5] = [0xE8, 0xAD, 0x36, 0x05, 0x04];
const ORIG_JMP_IS_ITEM_WHITELISTED: [u8; 5] = [0xE9, 0x45, 0x02, 0x00, 0x00];

/// Offsets inside `CPed`, `PedComponent51`, `CPlayerRestrictionCache`, `CPedMotionData`, `CWeaponManager`.
const PED_ECS_ID_OFF: usize = 0x9C;
const MOTION_CTX_PED_OFF: usize = 0x450;
const COMP51_RESTRICTION_CACHE_OFF: usize = 0x1080;
const CACHE_FLAGS_W0_OFF: usize = 0x18;
const CACHE_FLAGS_W1_OFF: usize = 0x1C;
const CACHE_FLAGS_W2_OFF: usize = 0x20;
const MOTION_RESTRICT_FLAGS_OFF: usize = 0x16C;
const MOTION_SCRIPT_CAP_ACTIVE_OFF: usize = 0x1628;
const MOTION_SCRIPT_CAP_VALUE_OFF: usize = 0x162C;
const WEAPON_MGR_ENABLED_OFF: usize = 0x1454;
const WEAPON_MGR_ENABLED_BIT: u8 = 0x20;

/// Verified 96-bit mask of weapon-equip / weapon-use BLOCK bits in `CPlayerRestrictionCache`
/// (bit = 1 means restricted -> cleared / returned 0 when Allow Weapons Indoors is ON).
/// - `w0`: bit `0x16` (`0x0040_0000`), bit `0x17` (`0x0080_0000`), bit `0x1B` (`0x0800_0000`)
/// - `w1`: bit `0x2F` (`0x0000_8000`), bit `0x3B` (`0x0800_0000`)
/// - `w2`: bit `0x49` (`0x0000_0200`)
pub const WEAPON_RESTRICT_MASK: [u32; 3] = [0x08C0_0000, 0x0800_8000, 0x0000_0200];

/// Verified positive-polarity weapon-allow bit in `CPlayerRestrictionCache` (`w2`, bit `0x51`).
/// `CanUseWeapon` (`0x04AB_C010`) queries bit `0x51` and returns its result directly (`1` = allow,
/// `0` = block), so when Allow Weapons Indoors is ON we return `1` / set this bit.
pub const WEAPON_ALLOW_BIT_W2: u32 = 0x0002_0000;

/// Verified baseline 96-bit mask of sprint / walk-cap restriction bits in `CPlayerRestrictionCache`.
/// Matches the engine's `0x099A_A0D4` mask (`[0x0, 0x0021_1846, 0x0020_0080]`) plus the extra
/// locomotion bits (`0x08`, `0x20`) mirrored into `CPedMotionData + 0x16C` by `0x009F_4FB9`.
pub const SPRINT_RESTRICT_MASK_BASE: [u32; 3] = [0x0000_0000, 0x0021_186E, 0x0020_0080];

/// Bits in `CPedMotionData + 0x16C` written from `CPlayerRestrictionCache + 0x1C` (`0x009F_4FB9`).
/// Bits 5 (`0x20`), 6 (`0x40`), 7 (`0x80`), 10 (`0x400`), 11 (`0x800`), 16 (`0x10000`).
pub const MOTION_LOCO_CAP_MASK: u32 = 0x0001_0CE0;

/// Extra weapon/combat controls that safehouse scripts may disable while indoors.
const CTRL_ATTACK2: Control = Control::named("INPUT_ATTACK2");
const CTRL_SELECT_WEAPON: Control = Control::named("INPUT_SELECT_WEAPON");
const CTRL_MELEE_LIGHT: Control = Control::named("INPUT_MELEE_ATTACK_LIGHT");
const CTRL_MELEE_HEAVY: Control = Control::named("INPUT_MELEE_ATTACK_HEAVY");
const CTRL_MELEE_ALT: Control = Control::named("INPUT_MELEE_ATTACK_ALTERNATE");
const CTRL_WHEEL_NEXT: Control = Control::named("INPUT_WEAPON_WHEEL_NEXT");
const CTRL_WHEEL_PREV: Control = Control::named("INPUT_WEAPON_WHEEL_PREV");

/// Lock-free state shared with the engine call-site hooks.
static ALLOW_WEAPONS_ON: AtomicBool = AtomicBool::new(false);
static SPRINT_INDOORS_ON: AtomicBool = AtomicBool::new(false);
static LOCAL_PLAYER_ECS_ID: AtomicU32 = AtomicU32::new(0);
static LOCAL_PLAYER_CACHE: AtomicUsize = AtomicUsize::new(0);
static HOOKS_INSTALLED: AtomicBool = AtomicBool::new(false);
static WEAPON_BYPASS_HITS: AtomicU32 = AtomicU32::new(0);
static SPRINT_BYPASS_HITS: AtomicU32 = AtomicU32::new(0);

/// Saved patched 5-byte instructions so `uninstall_hooks` can cleanly restore stock bytes.
static mut PATCHED_CALL_CHECK_ZONE_PED: [u8; 5] = [0; 5];
static mut PATCHED_CALL_CHECK_ZONE_WEAPON_TICK: [u8; 5] = [0; 5];
static mut PATCHED_CALL_IS_SPRINT_BLOCKED: [u8; 5] = [0; 5];
static mut PATCHED_CALL_WEAPON_HOLSTER_COMP51: [u8; 5] = [0; 5];
static mut PATCHED_CALL_WEAPON_EQUIP_COMP51: [u8; 5] = [0; 5];
static mut PATCHED_CALL_WEAPON_WHEEL_COMP51: [u8; 5] = [0; 5];
static mut PATCHED_JMP_IS_ITEM_WHITELISTED: [u8; 5] = [0; 5];

/// Tracks live indoor-rule override activity and reversible state for clean restoration.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct IndoorRulesState {
    /// True if we set `WEAPON_MGR_ENABLED_BIT` while indoors and should restore it if disabled.
    pub forced_weapon_mgr_enable: bool,
    /// True if weapon restriction bits were actively cleared or bypassed.
    pub weapons_override_active: bool,
    /// True if sprint/locomotion restriction bits were actively cleared or bypassed.
    pub sprint_override_active: bool,
    /// True if the three engine call-site hooks were installed.
    pub hooks_active: bool,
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

/// Verifies the 4-byte function prologues required by indoor weapon & sprint overrides.
pub fn verify_signatures() -> bool {
    prologue_matches(RVA_PED_COMP_51, PROLOGUE_PED_COMP_51)
        && prologue_matches(RVA_PED_MOTION, PROLOGUE_PED_MOTION)
        && prologue_matches(RVA_PED_WEAPON_MGR, PROLOGUE_PED_WEAPON_MGR)
}

/// Decision for a intercepted `CheckZoneFlags_Pos` query when Allow Weapons Indoors is enabled.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ZoneQueryAction {
    /// Bypass the engine call and immediately return `0` (not restricted) or `1` (explicitly allowed).
    Return(u8),
    /// Forward to the engine with the given (possibly filtered) 96-bit query mask.
    Forward([u32; 3]),
}

/// Evaluates a 96-bit zone query mask when Allow Weapons Indoors is enabled.
/// - Queries asking for the positive-polarity allow bit `0x51` (`WEAPON_ALLOW_BIT_W2`) return `1`.
/// - Queries asking exclusively for weapon-block bits (`WEAPON_RESTRICT_MASK`) return `0`.
/// - Mixed or unrelated queries forward with weapon-block bits stripped.
#[inline]
pub const fn filter_weapon_zone_query(query: [u32; 3], allow_weapons: bool) -> ZoneQueryAction {
    if !allow_weapons {
        return ZoneQueryAction::Forward(query);
    }
    if (query[2] & WEAPON_ALLOW_BIT_W2) != 0 {
        return ZoneQueryAction::Return(1);
    }
    let filtered = [
        query[0] & !WEAPON_RESTRICT_MASK[0],
        query[1] & !WEAPON_RESTRICT_MASK[1],
        query[2] & !WEAPON_RESTRICT_MASK[2],
    ];
    if filtered[0] == 0 && filtered[1] == 0 && filtered[2] == 0 {
        ZoneQueryAction::Return(0)
    } else {
        ZoneQueryAction::Forward(filtered)
    }
}

/// Combines the engine's runtime sprint-block mask with the verified baseline locomotion mask,
/// ignoring bogus all-ones words if the global has not yet been initialized.
#[inline]
pub const fn effective_sprint_mask(engine_global: [u32; 3]) -> [u32; 3] {
    let w0 = if engine_global[0] == u32::MAX {
        SPRINT_RESTRICT_MASK_BASE[0]
    } else {
        engine_global[0] | SPRINT_RESTRICT_MASK_BASE[0]
    };
    let w1 = if engine_global[1] == u32::MAX {
        SPRINT_RESTRICT_MASK_BASE[1]
    } else {
        engine_global[1] | SPRINT_RESTRICT_MASK_BASE[1]
    };
    let w2 = if engine_global[2] == u32::MAX {
        SPRINT_RESTRICT_MASK_BASE[2]
    } else {
        engine_global[2] | SPRINT_RESTRICT_MASK_BASE[2]
    };
    [w0, w1, w2]
}

/// Computes the updated 96-bit restriction cache words after clearing weapon and/or sprint masks.
/// Returns `(new_words, modified_weapon_bits, modified_sprint_bits)`.
#[inline]
pub const fn apply_restriction_masks(
    cur: [u32; 3],
    allow_weapons: bool,
    sprint_indoors: bool,
    sprint_mask: [u32; 3],
) -> ([u32; 3], bool, bool) {
    let mut clear = [0u32; 3];
    let mut set_w2 = 0u32;
    let mut cleared_weapons = false;
    let mut cleared_sprint = false;

    if allow_weapons {
        if (cur[0] & WEAPON_RESTRICT_MASK[0]) != 0
            || (cur[1] & WEAPON_RESTRICT_MASK[1]) != 0
            || (cur[2] & WEAPON_RESTRICT_MASK[2]) != 0
            || (cur[2] & WEAPON_ALLOW_BIT_W2) == 0
        {
            cleared_weapons = true;
        }
        clear[0] |= WEAPON_RESTRICT_MASK[0];
        clear[1] |= WEAPON_RESTRICT_MASK[1];
        clear[2] |= WEAPON_RESTRICT_MASK[2];
        set_w2 |= WEAPON_ALLOW_BIT_W2;
    }

    if sprint_indoors {
        if (cur[0] & sprint_mask[0]) != 0
            || (cur[1] & sprint_mask[1]) != 0
            || (cur[2] & sprint_mask[2]) != 0
        {
            cleared_sprint = true;
        }
        clear[0] |= sprint_mask[0];
        clear[1] |= sprint_mask[1];
        clear[2] |= sprint_mask[2];
    }

    (
        [
            cur[0] & !clear[0],
            cur[1] & !clear[1],
            (cur[2] & !clear[2]) | set_w2,
        ],
        cleared_weapons,
        cleared_sprint,
    )
}

/// Clears only the indoor locomotion-cap bits in `CPedMotionData + 0x16C`, preserving all other
/// motion flags (such as bits 21-22 used outdoors).
#[inline]
pub const fn clear_motion_cap_bits(cur_mot16c: u32) -> (u32, bool) {
    let cleared = (cur_mot16c & MOTION_LOCO_CAP_MASK) != 0;
    (cur_mot16c & !MOTION_LOCO_CAP_MASK, cleared)
}

/// Hook for `CheckZoneFlags_Pos` (`0x0057_78D0`) at call sites `0x0057_78AC` and `0x00D5_249C`.
unsafe extern "C" fn hooked_check_zone_flags_pos(
    pos: *const [f32; 4],
    ped_ecs_id: u32,
    query_mask: *const [u32; 3],
    item_info: usize,
) -> u8 {
    let orig: unsafe extern "C" fn(*const [f32; 4], u32, *const [u32; 3], usize) -> u8 =
        core::mem::transmute(game_addr(RVA_CHECK_ZONE_FLAGS_POS));

    if ALLOW_WEAPONS_ON.load(Ordering::Relaxed) && !query_mask.is_null() {
        let local_id = LOCAL_PLAYER_ECS_ID.load(Ordering::Relaxed);
        if local_id != 0 && ped_ecs_id == local_id {
            let q = ptr::read_unaligned(query_mask);
            match filter_weapon_zone_query(q, true) {
                ZoneQueryAction::Return(val) => {
                    WEAPON_BYPASS_HITS.fetch_add(1, Ordering::Relaxed);
                    return val;
                }
                ZoneQueryAction::Forward(filtered) if filtered != q => {
                    WEAPON_BYPASS_HITS.fetch_add(1, Ordering::Relaxed);
                    return orig(pos, ped_ecs_id, &filtered as *const [u32; 3], item_info);
                }
                ZoneQueryAction::Forward(_) => {}
            }
        }
    }

    orig(pos, ped_ecs_id, query_mask, item_info)
}

/// Hook for `IsSprintBlocked` (`0x009F_5140`) at call site `0x009F_4FA1`.
unsafe extern "C" fn hooked_is_sprint_blocked(ctx: usize) -> u8 {
    let orig: unsafe extern "C" fn(usize) -> u8 =
        core::mem::transmute(game_addr(RVA_IS_SPRINT_BLOCKED));

    if SPRINT_INDOORS_ON.load(Ordering::Relaxed) && ctx >= 0x10000 {
        let local_id = LOCAL_PLAYER_ECS_ID.load(Ordering::Relaxed);
        if local_id != 0 {
            let ped = rd::<usize>(ctx + MOTION_CTX_PED_OFF);
            if ped >= 0x10000 && rd::<u32>(ped + PED_ECS_ID_OFF) == local_id {
                let get_mot: extern "C" fn(u32) -> usize =
                    core::mem::transmute(game_addr(RVA_PED_MOTION));
                let mot = get_mot(local_id);
                if mot >= 0x10000 {
                    let cur_16c = rd::<u32>(mot + MOTION_RESTRICT_FLAGS_OFF);
                    let (next_16c, _) = clear_motion_cap_bits(cur_16c);
                    if next_16c != cur_16c {
                        wr(mot + MOTION_RESTRICT_FLAGS_OFF, next_16c);
                    }
                }
                SPRINT_BYPASS_HITS.fetch_add(1, Ordering::Relaxed);
                return 0;
            }
        }
    }

    orig(ctx)
}

/// Hook for `PED_COMPONENT_51` (`0x04DA_6540`) at direct weapon-restriction read sites
/// (`0x00D5_20F2`, `0x00D2_DFA6`, `0x00D5_2E8E`). Clears weapon-restriction bits in
/// `CPlayerRestrictionCache` right before the caller reads `[cache + 0x1A] & 0x40` or
/// `[cache + 0x1C] & 0x8000` so auto-holster and direct equip rejection never race with our tick.
unsafe extern "C" fn hooked_ped_comp51_clear_weapon_cache(ecs_id: u32) -> usize {
    let orig: extern "C" fn(u32) -> usize = core::mem::transmute(game_addr(RVA_PED_COMP_51));
    let c51 = orig(ecs_id);
    if c51 >= 0x10000 && ALLOW_WEAPONS_ON.load(Ordering::Relaxed) {
        let local_id = LOCAL_PLAYER_ECS_ID.load(Ordering::Relaxed);
        if local_id != 0 && ecs_id == local_id {
            let cache = rd::<usize>(c51 + COMP51_RESTRICTION_CACHE_OFF);
            if cache >= 0x10000 {
                let cur = [
                    rd::<u32>(cache + CACHE_FLAGS_W0_OFF),
                    rd::<u32>(cache + CACHE_FLAGS_W1_OFF),
                    rd::<u32>(cache + CACHE_FLAGS_W2_OFF),
                ];
                let (next, cleared, _) =
                    apply_restriction_masks(cur, true, false, SPRINT_RESTRICT_MASK_BASE);
                if cleared {
                    wr(cache + CACHE_FLAGS_W0_OFF, next[0]);
                    wr(cache + CACHE_FLAGS_W1_OFF, next[1]);
                    wr(cache + CACHE_FLAGS_W2_OFF, next[2]);
                    WEAPON_BYPASS_HITS.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
    }
    c51
}

/// Hook for `Cache_IsItemWhitelisted` (`0x0057_7A60`) at tail-jump `0x0057_7816` inside
/// `IsItemWhitelistedInZone` (`0x0057_77F0`). When Allow Weapons Indoors is ON for the local
/// player, reports every weapon/item as whitelisted in the current zone so `CanEquipForPed`,
/// `Equip_Request`, and indoor holster checks allow drawing & holding weapons indoors.
unsafe extern "C" fn hooked_cache_is_item_whitelisted(cache: usize, item_info: usize) -> u8 {
    if ALLOW_WEAPONS_ON.load(Ordering::Relaxed) && cache >= 0x10000 {
        let local_cache = LOCAL_PLAYER_CACHE.load(Ordering::Relaxed);
        if local_cache != 0 && cache == local_cache {
            WEAPON_BYPASS_HITS.fetch_add(1, Ordering::Relaxed);
            return 1;
        }
    }
    let orig: unsafe extern "C" fn(usize, usize) -> u8 =
        core::mem::transmute(game_addr(RVA_CACHE_IS_ITEM_WHITELISTED));
    orig(cache, item_info)
}

/// Installs the verified indoor-rule engine call-site hooks (idempotent).
pub fn install_hooks(st: &mut IndoorRulesState) -> bool {
    if HOOKS_INSTALLED.load(Ordering::Acquire) {
        st.hooks_active = true;
        return true;
    }
    if !verify_signatures() {
        return false;
    }
    let base = hooks::game_base();
    let size = hooks::game_size();
    if base == 0 {
        return false;
    }
    let calls = [
        CallSite {
            call_rva: CALL_CHECK_ZONE_PED,
            original_rva: RVA_CHECK_ZONE_FLAGS_POS,
            replacement: hooked_check_zone_flags_pos as *const c_void,
        },
        CallSite {
            call_rva: CALL_CHECK_ZONE_WEAPON_TICK,
            original_rva: RVA_CHECK_ZONE_FLAGS_POS,
            replacement: hooked_check_zone_flags_pos as *const c_void,
        },
        CallSite {
            call_rva: CALL_APPLY_MOTION_IS_SPRINT_BLOCKED,
            original_rva: RVA_IS_SPRINT_BLOCKED,
            replacement: hooked_is_sprint_blocked as *const c_void,
        },
        CallSite {
            call_rva: CALL_WEAPON_HOLSTER_COMP51,
            original_rva: RVA_PED_COMP_51,
            replacement: hooked_ped_comp51_clear_weapon_cache as *const c_void,
        },
        CallSite {
            call_rva: CALL_WEAPON_EQUIP_COMP51,
            original_rva: RVA_PED_COMP_51,
            replacement: hooked_ped_comp51_clear_weapon_cache as *const c_void,
        },
        CallSite {
            call_rva: CALL_WEAPON_WHEEL_COMP51,
            original_rva: RVA_PED_COMP_51,
            replacement: hooked_ped_comp51_clear_weapon_cache as *const c_void,
        },
    ];
    let jumps = [TailJumpSite {
        jump_rva: JMP_IS_ITEM_WHITELISTED,
        original_rva: RVA_CACHE_IS_ITEM_WHITELISTED,
        replacement: hooked_cache_is_item_whitelisted as *const c_void,
    }];
    match unsafe { hooks::redirect_with_tail_jumps(base, size, &calls, &jumps) } {
        Ok(HookStatus::Installed) => {
            unsafe {
                PATCHED_CALL_CHECK_ZONE_PED = rd(base + CALL_CHECK_ZONE_PED as usize);
                PATCHED_CALL_CHECK_ZONE_WEAPON_TICK =
                    rd(base + CALL_CHECK_ZONE_WEAPON_TICK as usize);
                PATCHED_CALL_IS_SPRINT_BLOCKED =
                    rd(base + CALL_APPLY_MOTION_IS_SPRINT_BLOCKED as usize);
                PATCHED_CALL_WEAPON_HOLSTER_COMP51 =
                    rd(base + CALL_WEAPON_HOLSTER_COMP51 as usize);
                PATCHED_CALL_WEAPON_EQUIP_COMP51 = rd(base + CALL_WEAPON_EQUIP_COMP51 as usize);
                PATCHED_CALL_WEAPON_WHEEL_COMP51 = rd(base + CALL_WEAPON_WHEEL_COMP51 as usize);
                PATCHED_JMP_IS_ITEM_WHITELISTED = rd(base + JMP_IS_ITEM_WHITELISTED as usize);
            }
            HOOKS_INSTALLED.store(true, Ordering::Release);
            st.hooks_active = true;
            true
        }
        Ok(HookStatus::AlreadyPatched) => {
            st.hooks_active = false;
            false
        }
        Err(_) => {
            st.hooks_active = false;
            false
        }
    }
}

/// Restores the stock 5-byte instructions at all seven hook sites on mod unload.
pub fn uninstall_hooks(st: &mut IndoorRulesState) {
    ALLOW_WEAPONS_ON.store(false, Ordering::Release);
    SPRINT_INDOORS_ON.store(false, Ordering::Release);
    LOCAL_PLAYER_ECS_ID.store(0, Ordering::Release);
    LOCAL_PLAYER_CACHE.store(0, Ordering::Release);

    if HOOKS_INSTALLED.swap(false, Ordering::AcqRel) {
        let base = hooks::game_base();
        let size = hooks::game_size();
        if base != 0 {
            unsafe {
                let p1 = PATCHED_CALL_CHECK_ZONE_PED;
                let p2 = PATCHED_CALL_CHECK_ZONE_WEAPON_TICK;
                let p3 = PATCHED_CALL_IS_SPRINT_BLOCKED;
                let p4 = PATCHED_CALL_WEAPON_HOLSTER_COMP51;
                let p5 = PATCHED_CALL_WEAPON_EQUIP_COMP51;
                let p6 = PATCHED_CALL_WEAPON_WHEEL_COMP51;
                let p7 = PATCHED_JMP_IS_ITEM_WHITELISTED;
                let _ = hooks::patch_bytes(
                    base,
                    size,
                    CALL_CHECK_ZONE_PED,
                    &ORIG_CALL_CHECK_ZONE_PED,
                    &p1,
                    false,
                );
                let _ = hooks::patch_bytes(
                    base,
                    size,
                    CALL_CHECK_ZONE_WEAPON_TICK,
                    &ORIG_CALL_CHECK_ZONE_WEAPON_TICK,
                    &p2,
                    false,
                );
                let _ = hooks::patch_bytes(
                    base,
                    size,
                    CALL_APPLY_MOTION_IS_SPRINT_BLOCKED,
                    &ORIG_CALL_IS_SPRINT_BLOCKED,
                    &p3,
                    false,
                );
                let _ = hooks::patch_bytes(
                    base,
                    size,
                    CALL_WEAPON_HOLSTER_COMP51,
                    &ORIG_CALL_WEAPON_HOLSTER_COMP51,
                    &p4,
                    false,
                );
                let _ = hooks::patch_bytes(
                    base,
                    size,
                    CALL_WEAPON_EQUIP_COMP51,
                    &ORIG_CALL_WEAPON_EQUIP_COMP51,
                    &p5,
                    false,
                );
                let _ = hooks::patch_bytes(
                    base,
                    size,
                    CALL_WEAPON_WHEEL_COMP51,
                    &ORIG_CALL_WEAPON_WHEEL_COMP51,
                    &p6,
                    false,
                );
                let _ = hooks::patch_bytes(
                    base,
                    size,
                    JMP_IS_ITEM_WHITELISTED,
                    &ORIG_JMP_IS_ITEM_WHITELISTED,
                    &p7,
                    false,
                );
            }
        }
    }
    st.hooks_active = false;
}

/// Returns cumulative `(weapon_bypasses, sprint_bypasses)` intercepted by the hooks.
pub fn hook_bypass_counts() -> (u32, u32) {
    (
        WEAPON_BYPASS_HITS.load(Ordering::Relaxed),
        SPRINT_BYPASS_HITS.load(Ordering::Relaxed),
    )
}

unsafe fn get_ped_ecs_id(ped: &Ped<'_>) -> Option<u32> {
    let addr = ped.entity().address();
    if addr < 0x10000 {
        return None;
    }
    Some(rd::<u32>(addr + PED_ECS_ID_OFF))
}

unsafe fn get_restriction_cache(ecs_id: u32) -> usize {
    let get_c51: extern "C" fn(u32) -> usize = core::mem::transmute(game_addr(RVA_PED_COMP_51));
    let c51 = get_c51(ecs_id);
    if c51 < 0x10000 {
        return 0;
    }
    let cache = rd::<usize>(c51 + COMP51_RESTRICTION_CACHE_OFF);
    if cache < 0x10000 {
        0
    } else {
        cache
    }
}

unsafe fn read_engine_sprint_mask() -> [u32; 3] {
    let addr = game_addr(RVA_GLOBAL_SPRINT_MASK);
    if addr < 0x10000 {
        return SPRINT_RESTRICT_MASK_BASE;
    }
    effective_sprint_mask([rd::<u32>(addr), rd::<u32>(addr + 4), rd::<u32>(addr + 8)])
}

/// Applies indoor weapon and/or sprint overrides for the local player on the active tick.
pub fn tick_indoor_rules(
    g: &Game<'_>,
    ped: &Ped<'_>,
    allow_weapons: bool,
    sprint_indoors: bool,
    in_interior: bool,
    st: &mut IndoorRulesState,
) {
    ALLOW_WEAPONS_ON.store(allow_weapons, Ordering::Relaxed);
    SPRINT_INDOORS_ON.store(sprint_indoors, Ordering::Relaxed);

    if !allow_weapons && !sprint_indoors {
        st.weapons_override_active = false;
        st.sprint_override_active = false;
        return;
    }
    if !verify_signatures() {
        return;
    }
    let Some(ecs_id) = (unsafe { get_ped_ecs_id(ped) }) else {
        return;
    };
    LOCAL_PLAYER_ECS_ID.store(ecs_id, Ordering::Relaxed);

    let mut weapons_active = false;
    let mut sprint_active = false;

    // 1. Clear matching weapon and/or sprint bits in `CPlayerRestrictionCache` so direct readers
    //    (like HUD/weapon wheel & `0x00D5_20F8`) also see the lifted restriction.
    let cache = unsafe { get_restriction_cache(ecs_id) };
    if cache != 0 {
        LOCAL_PLAYER_CACHE.store(cache, Ordering::Relaxed);
        let cur = unsafe {
            [
                rd::<u32>(cache + CACHE_FLAGS_W0_OFF),
                rd::<u32>(cache + CACHE_FLAGS_W1_OFF),
                rd::<u32>(cache + CACHE_FLAGS_W2_OFF),
            ]
        };
        let sprint_mask = unsafe { read_engine_sprint_mask() };
        let (next, cw, cs) =
            apply_restriction_masks(cur, allow_weapons, sprint_indoors, sprint_mask);
        if next != cur {
            unsafe {
                wr(cache + CACHE_FLAGS_W0_OFF, next[0]);
                wr(cache + CACHE_FLAGS_W1_OFF, next[1]);
                wr(cache + CACHE_FLAGS_W2_OFF, next[2]);
            }
        }
        weapons_active |= cw;
        sprint_active |= cs;
    }

    // 2. Clear mirrored locomotion-cap bits in `CPedMotionData` and scripted walk caps indoors.
    if sprint_indoors {
        let get_mot: extern "C" fn(u32) -> usize =
            unsafe { core::mem::transmute(game_addr(RVA_PED_MOTION)) };
        let mot = get_mot(ecs_id);
        if mot >= 0x10000 {
            let cur_16c = unsafe { rd::<u32>(mot + MOTION_RESTRICT_FLAGS_OFF) };
            let (next_16c, cleared_mot) = clear_motion_cap_bits(cur_16c);
            if next_16c != cur_16c {
                unsafe { wr(mot + MOTION_RESTRICT_FLAGS_OFF, next_16c) };
            }
            sprint_active |= cleared_mot;

            if in_interior {
                let cap_on = unsafe { rd::<u8>(mot + MOTION_SCRIPT_CAP_ACTIVE_OFF) };
                let cap_val = unsafe { rd::<f32>(mot + MOTION_SCRIPT_CAP_VALUE_OFF) };
                if cap_on != 0 && cap_val.is_finite() && cap_val < 3.0 {
                    unsafe { wr::<u8>(mot + MOTION_SCRIPT_CAP_ACTIVE_OFF, 0) };
                    sprint_active = true;
                }
            }
        }
        if in_interior {
            controls::enable(g, controls::SPRINT);
        }
    }

    // 3. When Allow Weapons Indoors is ON (inside an interior or safehouse restriction zone),
    //    ensure the weapon manager enable bit is set and weapon/combat controls stay enabled.
    if allow_weapons && (in_interior || weapons_active) {
        let get_wmgr: extern "C" fn(u32) -> usize =
            unsafe { core::mem::transmute(game_addr(RVA_PED_WEAPON_MGR)) };
        let wmgr = get_wmgr(ecs_id);
        if wmgr >= 0x10000 {
            let en = unsafe { rd::<u8>(wmgr + WEAPON_MGR_ENABLED_OFF) };
            if (en & WEAPON_MGR_ENABLED_BIT) == 0 {
                unsafe { wr::<u8>(wmgr + WEAPON_MGR_ENABLED_OFF, en | WEAPON_MGR_ENABLED_BIT) };
                st.forced_weapon_mgr_enable = true;
            }
            weapons_active = true;
        }
        controls::enable(g, controls::AIM);
        controls::enable(g, controls::ATTACK);
        controls::enable(g, controls::RELOAD);
        controls::enable(g, CTRL_ATTACK2);
        controls::enable(g, CTRL_SELECT_WEAPON);
        controls::enable(g, CTRL_MELEE_LIGHT);
        controls::enable(g, CTRL_MELEE_HEAVY);
        controls::enable(g, CTRL_MELEE_ALT);
        controls::enable(g, CTRL_WHEEL_NEXT);
        controls::enable(g, CTRL_WHEEL_PREV);
    }

    st.weapons_override_active = weapons_active;
    st.sprint_override_active = sprint_active;
}

/// Reverts any persistent indoor-rule override state (e.g., `WEAPON_MGR_ENABLED_BIT` if flipped
/// by us while indoors) and disables the hook gates immediately.
pub fn restore_indoor_rules(ped: Option<&Ped<'_>>, st: &mut IndoorRulesState) {
    ALLOW_WEAPONS_ON.store(false, Ordering::Relaxed);
    SPRINT_INDOORS_ON.store(false, Ordering::Relaxed);
    if st.forced_weapon_mgr_enable && verify_signatures() {
        if let Some(p) = ped {
            if let Some(ecs_id) = unsafe { get_ped_ecs_id(p) } {
                let get_wmgr: extern "C" fn(u32) -> usize =
                    unsafe { core::mem::transmute(game_addr(RVA_PED_WEAPON_MGR)) };
                let wmgr = get_wmgr(ecs_id);
                if wmgr >= 0x10000 {
                    let en = unsafe { rd::<u8>(wmgr + WEAPON_MGR_ENABLED_OFF) };
                    unsafe { wr::<u8>(wmgr + WEAPON_MGR_ENABLED_OFF, en & !WEAPON_MGR_ENABLED_BIT) };
                }
            }
        }
    }
    st.forced_weapon_mgr_enable = false;
    st.weapons_override_active = false;
    st.sprint_override_active = false;
}
