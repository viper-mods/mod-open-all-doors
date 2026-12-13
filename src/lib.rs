//! Open All Doors: unlocks locked world and interior doors near the player in GTA VI (`1.0.2.1`)
//! and uncaps nearby interior proxies so real modeled interiors load cleanly as you approach.
//!
//! - **Auto-Unlock Nearby Doors** (ON by default): every 350 ms scans nearby live `CObject`s,
//!   verifies `CObjectDoorComponent` (Object ECS component 5) so non-door props are never touched,
//!   and clears locked/sealed/barricaded/frozen-shut flags in `CDoorSystemData` priority slot 12
//!   without altering vanilla layers 0-11.
//! - **Auto-Uncap Nearby Interiors** (ON by default): detects nearby capped (`0x2000`) or disabled
//!   (`0x8000`) `CInteriorProxy` entries, uncaps/enables them, and requests full streaming.
//! - **Swing Open / Auto-Nudge**: push nearby unlocked doors open from the menu, or optionally
//!   nudge doors slightly ajar as you walk within 3 m.
//! - **Restore Vanilla Door States**: clears slot 12 and restores all tracked door and interior
//!   states on demand, when Auto-Unlock is toggled off, or on mod unload.
//! - **Console commands** (with the console mod): `doors_status`, `doors_unlock`, `doors_swing`,
//!   `doors_restore`.

#![cfg_attr(not(test), no_std)]

extern crate alloc;

mod config;
mod doors;
mod interiors;

use alloc::format;
use alloc::rc::Rc;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::cell::RefCell;

use viper::menu::{Event, Menu, MenuHandler, Page, Row};
use viper::{Args, Flow, Game, Mod, Result};

use crate::config::Config;
use crate::doors::{DoorScanReport, MANUAL_SWING_RATIO};
use crate::interiors::{InteriorScanReport, TrackedProxy};

#[cfg(not(test))]
viper::register!(register);

const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Throttle interval (ms) for background proximity door unlocking and interior uncapping.
const SCAN_INTERVAL_MS: u64 = 350;

const PAGE_MAIN: u32 = 1;

const ROW_STATUS_DOORS: usize = 0;
const ROW_STATUS_TRACKED: usize = 1;
const ROW_STATUS_INTERIORS: usize = 2;
const ROW_STATUS_CURRENT_INT: usize = 3;
const ROW_AUTO_UNLOCK: usize = 4;
const ROW_RADIUS: usize = 5;
const ROW_AUTO_UNCAP: usize = 6;
const ROW_AUTO_PUSH: usize = 7;
const ROW_IGNORE_MISSION: usize = 8;
const ROW_SWING_NOW: usize = 9;
const ROW_UNLOCK_NOW: usize = 10;
const ROW_RESTORE_ALL: usize = 11;

/// Shared mutable mod state kept on the hook thread.
struct State {
    cfg: Config,
    tracked_doors: Vec<u64>,
    tracked_proxies: Vec<TrackedProxy>,
    last_doors: DoorScanReport,
    last_interiors: InteriorScanReport,
    current_interior: Option<u32>,
    signatures_ok: bool,
    last_logged_sig: (u32, u32, usize, u32, usize),
}

impl State {
    fn new() -> Self {
        Self {
            cfg: Config::default(),
            tracked_doors: Vec::new(),
            tracked_proxies: Vec::new(),
            last_doors: DoorScanReport::default(),
            last_interiors: InteriorScanReport::default(),
            current_interior: None,
            signatures_ok: false,
            last_logged_sig: (u32::MAX, u32::MAX, usize::MAX, u32::MAX, usize::MAX),
        }
    }
}

fn run_scan_pass(state: &Rc<RefCell<State>>, g: &Game<'_>, force_unlock: bool) -> Result<()> {
    let player = g.player()?;
    let pos = player.position()?;
    let cur_int = player.entity().interior().ok().flatten();

    let mut st = state.borrow_mut();
    st.current_interior = cur_int;

    let do_unlock = force_unlock || st.cfg.auto_unlock;
    let radius = st.cfg.radius_m();
    let ignore_mission = st.cfg.ignore_mission_doors;
    let auto_push = st.cfg.auto_push_open;
    let do_uncap = st.cfg.auto_uncap;

    let State {
        ref mut tracked_doors,
        ref mut tracked_proxies,
        ..
    } = *st;

    let drep = doors::scan_nearby_doors(
        pos,
        radius,
        do_unlock,
        ignore_mission,
        auto_push,
        tracked_doors,
    );
    let irep = interiors::scan_nearby_interiors(pos, radius, do_uncap, tracked_proxies);

    st.last_doors = drep;
    st.last_interiors = irep;

    let sig = (
        drep.nearby_total,
        drep.nearby_unlocked_now,
        drep.total_tracked,
        irep.nearby_total,
        irep.total_tracked,
    );
    if drep.unlocked_this_pass > 0 || irep.uncapped_this_pass > 0 || sig != st.last_logged_sig {
        st.last_logged_sig = sig;
        viper::log!(
            "open-all-doors: pos=({:.1},{:.1},{:.1}) r={:.0}m doors={}/{} unlocked (locked_before={}, newly_unlocked={}, tracked={}, skipped_mission={}) interiors={}/{} ready (uncapped={}, tracked={}) cur_int={:?}",
            pos.x,
            pos.y,
            pos.z,
            radius,
            drep.nearby_unlocked_now,
            drep.nearby_total,
            drep.nearby_locked_before,
            drep.unlocked_this_pass,
            drep.total_tracked,
            drep.skipped_mission,
            irep.nearby_ready,
            irep.nearby_total,
            irep.uncapped_this_pass,
            irep.total_tracked,
            cur_int,
        );
    }

    Ok(())
}

fn restore_everything(state: &Rc<RefCell<State>>) -> (u32, u32) {
    let mut st = state.borrow_mut();
    let doors_restored = doors::restore_all_doors(&mut st.tracked_doors);
    let proxies_restored = interiors::restore_all_interiors(&mut st.tracked_proxies);
    st.last_doors.total_tracked = st.tracked_doors.len();
    st.last_interiors.total_tracked = st.tracked_proxies.len();
    st.last_logged_sig = (u32::MAX, u32::MAX, usize::MAX, u32::MAX, usize::MAX);
    viper::log!(
        "open-all-doors: restored {} doors and {} interior proxies to vanilla state",
        doors_restored,
        proxies_restored
    );
    (doors_restored, proxies_restored)
}

fn status_summary(st: &State) -> String {
    format!(
        "auto_unlock={} r={:.0}m doors={}/{} tracked={} interiors={}/{} uncapped={} cur_int={:?}",
        st.cfg.auto_unlock,
        st.cfg.radius_m(),
        st.last_doors.nearby_unlocked_now,
        st.last_doors.nearby_total,
        st.last_doors.total_tracked,
        st.last_interiors.nearby_ready,
        st.last_interiors.nearby_total,
        st.last_interiors.total_tracked,
        st.current_interior,
    )
}

fn build_main_page(st: &State) -> Page {
    let cur_int_text = match st.current_interior {
        Some(id) => format!("Inside (0x{id:08X})"),
        None => String::from("Outside"),
    };
    let door_detail = if !st.signatures_ok {
        String::from("Build mismatch (disabled)")
    } else if st.last_doors.nearby_total == 0 {
        String::from("0 in range")
    } else {
        format!(
            "{} unlocked / {} total",
            st.last_doors.nearby_unlocked_now, st.last_doors.nearby_total
        )
    };
    let tracked_detail = format!(
        "{} doors, {} interiors",
        st.last_doors.total_tracked, st.last_interiors.total_tracked
    );
    let int_detail = if st.last_interiors.nearby_total == 0 {
        String::from("0 in range")
    } else {
        format!(
            "{} ready / {} nearby",
            st.last_interiors.nearby_ready, st.last_interiors.nearby_total
        )
    };

    let rows = alloc::vec![
        Row::action("Nearby Doors")
            .detail(door_detail)
            .description("Live count of verified world door objects within the active radius. Select to refresh."),
        Row::action("Modified by Mod")
            .detail(tracked_detail)
            .description("Total unique doors and interior proxies currently unlocked or uncapped (restorable)."),
        Row::action("Nearby Interiors")
            .detail(int_detail)
            .description("Nearby interior proxies and how many are currently streamed and ready."),
        Row::action("Current Interior")
            .detail(cur_int_text)
            .description("Whether the player is standing outside or inside a loaded interior."),
        Row::toggle("Auto-Unlock Nearby Doors", st.cfg.auto_unlock)
            .description("Continuously unlocks locked doors within radius. Turning OFF restores vanilla door locks."),
        Row::action("Unlock Radius")
            .detail(st.cfg.radius_label())
            .description("Proximity radius around the player (select to cycle: 15 m / 25 m / 40 m / 60 m)."),
        Row::toggle("Auto-Uncap Nearby Interiors", st.cfg.auto_uncap)
            .description("Uncaps/enables nearby interior proxies so real modeled interiors stream in cleanly."),
        Row::toggle("Auto-Nudge Doors Open (3 m)", st.cfg.auto_push_open)
            .description("Gently swings unlocked doors ajar when you walk within 3 m of stubborn doors."),
        Row::toggle("Respect Mission Locks", st.cfg.ignore_mission_doors)
            .description("When ON, skips doors currently locked by an active script/mission owner."),
        Row::action("Swing Open Nearby Doors")
            .description("Immediately pushes all unlocked doors within radius wide open."),
        Row::action("Unlock Nearby Now")
            .description("Runs an immediate door unlock and interior uncap scan around your position."),
        Row::action("Restore Vanilla Door States")
            .description("Clears all mod door/interior overrides and restores every original game lock state."),
    ];

    Page::new(PAGE_MAIN, format!("Open All Doors v{VERSION}"), rows)
}

struct DoorsMenu {
    state: Rc<RefCell<State>>,
}

impl DoorsMenu {
    fn refresh(&self, menu: &mut Menu) {
        let selected = menu.page().map_or(0, |p| p.selected());
        let mut page = build_main_page(&self.state.borrow());
        page.select(selected);
        menu.open(page);
    }
}

impl MenuHandler for DoorsMenu {
    fn open(&mut self, g: &Game<'_>) -> Result<Page> {
        let _ = run_scan_pass(&self.state, g, false);
        Ok(build_main_page(&self.state.borrow()))
    }

    fn event(&mut self, g: &Game<'_>, menu: &mut Menu, event: Event) -> Result<()> {
        match event {
            Event::Selected {
                page: PAGE_MAIN,
                row,
            } => match row {
                ROW_STATUS_DOORS
                | ROW_STATUS_TRACKED
                | ROW_STATUS_INTERIORS
                | ROW_STATUS_CURRENT_INT => {
                    let _ = run_scan_pass(&self.state, g, false);
                    self.refresh(menu);
                }
                ROW_RADIUS => {
                    let label = {
                        let mut st = self.state.borrow_mut();
                        st.cfg.cycle_radius();
                        let _ = st.cfg.save(g);
                        st.cfg.radius_label()
                    };
                    let _ = run_scan_pass(&self.state, g, false);
                    self.refresh(menu);
                    let _ = g.notify(&format!("Unlock radius set to {label}."));
                }
                ROW_SWING_NOW => {
                    let pos = g.player()?.position()?;
                    let radius = self.state.borrow().cfg.radius_m();
                    let swung = doors::swing_open_nearby_doors(pos, radius, MANUAL_SWING_RATIO);
                    viper::log!(
                        "open-all-doors: swung open {} nearby door(s) (r={:.0}m, ratio={:.2})",
                        swung,
                        radius,
                        MANUAL_SWING_RATIO
                    );
                    let _ = run_scan_pass(&self.state, g, false);
                    self.refresh(menu);
                    g.notify(&format!("Swung open {swung} nearby door(s)."))?;
                }
                ROW_UNLOCK_NOW => {
                    run_scan_pass(&self.state, g, true)?;
                    let st = self.state.borrow();
                    let unlocked = st.last_doors.unlocked_this_pass;
                    let total = st.last_doors.nearby_total;
                    drop(st);
                    self.refresh(menu);
                    g.notify(&format!(
                        "Unlocked {unlocked} locked door(s) ({total} doors nearby)."
                    ))?;
                }
                ROW_RESTORE_ALL => {
                    let (d_cnt, i_cnt) = restore_everything(&self.state);
                    {
                        let mut st = self.state.borrow_mut();
                        st.cfg.auto_unlock = false;
                        let _ = st.cfg.save(g);
                    }
                    let _ = run_scan_pass(&self.state, g, false);
                    self.refresh(menu);
                    g.notify(&format!(
                        "Restored {d_cnt} door(s) and {i_cnt} interior(s) to vanilla state (Auto-Unlock OFF)."
                    ))?;
                }
                _ => {}
            },
            Event::Toggled {
                page: PAGE_MAIN,
                row,
                on,
            } => {
                let mut need_restore_doors = false;
                let mut need_restore_interiors = false;
                {
                    let mut st = self.state.borrow_mut();
                    match row {
                        ROW_AUTO_UNLOCK => {
                            st.cfg.auto_unlock = on;
                            if !on {
                                need_restore_doors = true;
                            }
                        }
                        ROW_AUTO_UNCAP => {
                            st.cfg.auto_uncap = on;
                            if !on {
                                need_restore_interiors = true;
                            }
                        }
                        ROW_AUTO_PUSH => {
                            st.cfg.auto_push_open = on;
                        }
                        ROW_IGNORE_MISSION => {
                            st.cfg.ignore_mission_doors = on;
                        }
                        _ => {}
                    }
                    let _ = st.cfg.save(g);
                }
                if need_restore_doors {
                    let mut st = self.state.borrow_mut();
                    let restored = doors::restore_all_doors(&mut st.tracked_doors);
                    st.last_doors.total_tracked = 0;
                    st.last_logged_sig = (u32::MAX, u32::MAX, usize::MAX, u32::MAX, usize::MAX);
                    drop(st);
                    viper::log!(
                        "open-all-doors: auto_unlock=false, restored {} door(s) to vanilla state",
                        restored
                    );
                    let _ = g.notify(&format!(
                        "Auto-Unlock OFF. Restored {restored} door(s) to vanilla state."
                    ));
                }
                if need_restore_interiors {
                    let mut st = self.state.borrow_mut();
                    let restored = interiors::restore_all_interiors(&mut st.tracked_proxies);
                    st.last_interiors.total_tracked = 0;
                    st.last_logged_sig = (u32::MAX, u32::MAX, usize::MAX, u32::MAX, usize::MAX);
                    drop(st);
                    viper::log!(
                        "open-all-doors: auto_uncap=false, restored {} interior(s) to vanilla state",
                        restored
                    );
                    let _ = g.notify(&format!(
                        "Auto-Uncap OFF. Restored {restored} interior(s) to vanilla state."
                    ));
                }
                let _ = run_scan_pass(&self.state, g, false);
                self.refresh(menu);
            }
            _ => {}
        }
        Ok(())
    }
}

fn register(m: &mut Mod) {
    m.description("Unlocks locked world and interior doors near the player and uncaps nearby interiors.");

    let state = Rc::new(RefCell::new(State::new()));
    let menu_key: String = m
        .key_setting("menu")
        .unwrap_or("Key Bindings")
        .to_string();

    // Standardized launcher-assigned mod menu (F5-F12 in Key Bindings, View + D-pad Down on pad).
    m.mod_menu(DoorsMenu {
        state: state.clone(),
    });

    // Optional rebindable actions (unbound by default so zero hotkey conflicts).
    {
        let st_ref = state.clone();
        m.unbound_action("toggle_unlock", move |g| {
            let now_on = {
                let mut st = st_ref.borrow_mut();
                st.cfg.auto_unlock = !st.cfg.auto_unlock;
                let on = st.cfg.auto_unlock;
                let _ = st.cfg.save(g);
                on
            };
            if now_on {
                let _ = run_scan_pass(&st_ref, g, true);
                let unlocked = st_ref.borrow().last_doors.unlocked_this_pass;
                g.notify(&format!("Open All Doors: ON ({unlocked} newly unlocked)."))
            } else {
                let (d_cnt, i_cnt) = restore_everything(&st_ref);
                g.notify(&format!(
                    "Open All Doors: OFF (restored {d_cnt} door(s), {i_cnt} interior(s))."
                ))
            }
        });
    }

    {
        let st_ref = state.clone();
        m.unbound_action("swing_doors", move |g| {
            let pos = g.player()?.position()?;
            let radius = st_ref.borrow().cfg.radius_m();
            let swung = doors::swing_open_nearby_doors(pos, radius, MANUAL_SWING_RATIO);
            viper::log!(
                "open-all-doors: swung open {} nearby door(s) (r={:.0}m, ratio={:.2})",
                swung,
                radius,
                MANUAL_SWING_RATIO
            );
            g.notify(&format!("Swung open {swung} nearby door(s)."))
        });
    }

    {
        let st_ref = state.clone();
        m.unbound_action("restore_doors", move |g| {
            let (d_cnt, i_cnt) = restore_everything(&st_ref);
            {
                let mut st = st_ref.borrow_mut();
                st.cfg.auto_unlock = false;
                let _ = st.cfg.save(g);
            }
            g.notify(&format!(
                "Restored {d_cnt} door(s) and {i_cnt} interior(s) to vanilla state."
            ))
        });
    }

    // Console commands (available when the console mod is installed).
    {
        let st_ref = state.clone();
        m.command("doors_status", "show nearby door and interior status", move |g, _| {
            let _ = run_scan_pass(&st_ref, g, false);
            Ok(Args::new().with(status_summary(&st_ref.borrow())))
        });
    }
    {
        let st_ref = state.clone();
        m.command("doors_unlock", "unlock all nearby doors now", move |g, _| {
            run_scan_pass(&st_ref, g, true)?;
            Ok(Args::new().with(status_summary(&st_ref.borrow())))
        });
    }
    {
        let st_ref = state.clone();
        m.command("doors_swing", "swing open nearby unlocked doors", move |g, _| {
            let pos = g.player()?.position()?;
            let radius = st_ref.borrow().cfg.radius_m();
            let swung = doors::swing_open_nearby_doors(pos, radius, MANUAL_SWING_RATIO);
            Ok(Args::new().with(format!("swung={swung}")))
        });
    }
    {
        let st_ref = state.clone();
        m.command(
            "doors_restore",
            "restore all modified doors and interiors to vanilla state",
            move |g, _| {
                let (d_cnt, i_cnt) = restore_everything(&st_ref);
                {
                    let mut st = st_ref.borrow_mut();
                    st.cfg.auto_unlock = false;
                    let _ = st.cfg.save(g);
                }
                Ok(Args::new().with(format!("restored doors={d_cnt} interiors={i_cnt}")))
            },
        );
    }

    // Start periodic throttled scan once the player enters the world.
    {
        let st_ref = state.clone();
        m.on_start(move |g| {
            let cfg = Config::load(g);
            let doors_ok = doors::verify_signatures();
            let ints_ok = interiors::verify_signatures();
            {
                let mut st = st_ref.borrow_mut();
                st.cfg = cfg;
                st.signatures_ok = doors_ok && ints_ok;
            }
            viper::log!(
                "open-all-doors v{VERSION} started (menu={menu_key}, doors_sig={doors_ok}, interiors_sig={ints_ok}, auto_unlock={}, radius={:.0}m, auto_uncap={})",
                cfg.auto_unlock,
                cfg.radius_m(),
                cfg.auto_uncap,
            );
            if !doors_ok {
                viper::log!("open-all-doors: WARNING door engine signature mismatch — mod inactive");
                return Ok(());
            }

            let _ = run_scan_pass(&st_ref, g, false);

            let tick_state = st_ref.clone();
            g.every(SCAN_INTERVAL_MS, move |g| {
                let _ = run_scan_pass(&tick_state, g, false);
                Ok(Flow::Continue)
            });
            Ok(())
        });
    }

    // Cleanly restore every door and interior on hot reload / unload.
    {
        let st_ref = state.clone();
        m.on_unload(move |_g| {
            let _ = restore_everything(&st_ref);
            Ok(())
        });
    }
}

#[cfg(test)]
mod tests {
    use super::config::{Config, DEFAULT_RADIUS_INDEX, RADIUS_OPTIONS};
    use super::doors::{
        f16_to_f32, is_locked_flags, track_door_hash, DoorFlagRequest, FLAG_BARRICADED,
        FLAG_FROZEN_SHUT, FLAG_LOCKED, FLAG_SEALED, LOCK_CLEAR_MASK,
    };
    use super::interiors::{is_proxy_blocked, PROXY_FLAG_CAPPED, PROXY_FLAG_DISABLED};
    use alloc::vec::Vec;
    use core::mem::{offset_of, size_of};

    #[test]
    fn door_flag_request_layout_matches_engine() {
        assert_eq!(size_of::<DoorFlagRequest>(), 12);
        assert_eq!(offset_of!(DoorFlagRequest, mask), 0);
        assert_eq!(offset_of!(DoorFlagRequest, value), 4);
        assert_eq!(offset_of!(DoorFlagRequest, clear), 8);

        let req = DoorFlagRequest::unlock_all();
        assert_eq!(req.mask, 0x0038_0001);
        assert_eq!(req.value, 0);
        assert_eq!(req.clear, 0);
    }

    #[test]
    fn lock_flag_detection_matches_can_open_from_flags() {
        // Unlocked: none of bits 0, 19, 20, 21 set.
        assert!(!is_locked_flags(0));
        assert!(!is_locked_flags(0x0000_0440)); // unrelated door flags (bits 6, 10)
        // Each individual lock bit triggers locked.
        assert!(is_locked_flags(FLAG_LOCKED));
        assert!(is_locked_flags(FLAG_SEALED));
        assert!(is_locked_flags(FLAG_BARRICADED));
        assert!(is_locked_flags(FLAG_FROZEN_SHUT));
        assert!(is_locked_flags(LOCK_CLEAR_MASK));
        // Applying unlock mask clears all lock bits while preserving unrelated flags.
        let vanilla = 0x0000_0440 | LOCK_CLEAR_MASK;
        let after = vanilla & !LOCK_CLEAR_MASK;
        assert!(!is_locked_flags(after));
        assert_eq!(after, 0x0000_0440);
    }

    #[test]
    fn ieee_f16_conversion_matches_expected_open_ratios() {
        // 0.0
        assert_eq!(f16_to_f32(0x0000), 0.0);
        // -0.0
        assert_eq!(f16_to_f32(0x8000), 0.0);
        // 1.0 -> 0x3C00
        assert!((f16_to_f32(0x3C00) - 1.0).abs() < 1e-6);
        // -1.0 -> 0xBC00
        assert!((f16_to_f32(0xBC00) + 1.0).abs() < 1e-6);
        // 0.5 -> 0x3800
        assert!((f16_to_f32(0x3800) - 0.5).abs() < 1e-6);
        // 0.25 -> 0x3400
        assert!((f16_to_f32(0x3400) - 0.25).abs() < 1e-6);
        // Smallest positive subnormal: 2^-24
        assert!((f16_to_f32(0x0001) - 5.960_464_5e-8).abs() < 1e-12);
    }

    #[test]
    fn track_door_hash_deduplicates_and_ignores_zero() {
        let mut tracked = Vec::new();
        assert!(!track_door_hash(&mut tracked, 0));
        assert!(track_door_hash(&mut tracked, 0x1122_3344_5566_7788));
        assert!(!track_door_hash(&mut tracked, 0x1122_3344_5566_7788));
        assert!(track_door_hash(&mut tracked, 0xAABB_CCDD_EEFF_0011));
        assert_eq!(tracked.len(), 2);
    }

    #[test]
    fn interior_proxy_block_flags_match_engine() {
        assert!(!is_proxy_blocked(0x0000));
        assert!(!is_proxy_blocked(0x1FFF));
        assert!(is_proxy_blocked(PROXY_FLAG_CAPPED));
        assert!(is_proxy_blocked(PROXY_FLAG_DISABLED));
        assert!(is_proxy_blocked(PROXY_FLAG_CAPPED | PROXY_FLAG_DISABLED));
    }

    #[test]
    fn config_defaults_and_radius_clamping() {
        let mut cfg = Config::default();
        assert!(cfg.auto_unlock);
        assert!(cfg.auto_uncap);
        assert!(!cfg.auto_push_open);
        assert!(!cfg.ignore_mission_doors);
        assert_eq!(cfg.radius_index, DEFAULT_RADIUS_INDEX);
        assert_eq!(cfg.radius_m(), 25.0);
        assert_eq!(cfg.radius_label(), "25 m");
        cfg.cycle_radius();
        assert_eq!(cfg.radius_m(), 40.0);
        assert_eq!(cfg.radius_label(), "40 m");
        cfg.cycle_radius();
        assert_eq!(cfg.radius_m(), 60.0);
        cfg.cycle_radius();
        assert_eq!(cfg.radius_m(), 15.0);
        assert_eq!(Config::clamp_radius_index(99), RADIUS_OPTIONS.len() - 1);
    }
}
