//! Open All Doors: unlocks locked world and interior doors near the player in GTA VI (`1.0.2.1`),
//! uncaps nearby interior proxies, unlocks unavailable interiors across the map, and optionally
//! lifts indoor/safehouse sprint and weapon restrictions.
//!
//! - **Auto-Unlock Nearby Doors** (ON by default): every 350 ms scans nearby live `CObject`s,
//!   verifies `CObjectDoorComponent` (Object ECS component 5) so non-door props are never touched,
//!   and clears locked/sealed/barricaded/frozen-shut flags in `CDoorSystemData` priority slot 12
//!   without altering vanilla layers 0-11.
//! - **Auto-Uncap Nearby Interiors** (ON by default): detects nearby capped (`0x2000`) or disabled
//!   (`0x8000`) `CInteriorProxy` entries, uncaps/enables them, and requests full streaming.
//! - **Unlock Unavailable Interiors** (ON by default): clears `g_MapDataStore` unavailable flags
//!   and `CInteriorProxy` unavailable bits across game interiors so locked interiors can load and
//!   be entered seamlessly, with full vanilla restoration.
//! - **Sprint Indoors** (ON by default): clears indoor/safehouse locomotion restriction flags in
//!   `CPlayerRestrictionCache` and `CPedMotionData` so you can jog and sprint inside safehouses
//!   and interiors.
//! - **Allow Weapons Indoors** (OFF by default): clears indoor/safehouse weapon restriction bits
//!   in `CPlayerRestrictionCache` and keeps weapon controls enabled inside interiors.
//! - **Swing Open / Auto-Nudge**: push nearby unlocked doors open from the menu, or optionally
//!   nudge doors slightly ajar as you walk within 3 m.
//! - **Restore Vanilla States**: clears slot 12 and restores all tracked door, interior,
//!   unavailable-interior, and indoor-rule states on demand or on mod unload.
//! - **Console commands** (with the console mod): `doors_status`, `doors_unlock`, `doors_swing`,
//!   `doors_restore`, `doors_unavail`, `doors_sprint`, `doors_weapons`.

#![cfg_attr(not(test), no_std)]

extern crate alloc;

mod config;
mod doors;
mod indoor_rules;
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
use crate::indoor_rules::IndoorRulesState;
use crate::interiors::{
    InteriorScanReport, TrackedProxy, TrackedUnavailable, UnavailableScanReport,
};

#[cfg(not(test))]
viper::register!(register);

const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Throttle interval (ms) for background proximity door unlocking and interior uncapping.
const SCAN_INTERVAL_MS: u64 = 350;
/// Fast interval (ms) for indoor weapon/sprint restriction overrides (runs each hook tick when ON).
const INDOOR_RULES_INTERVAL_MS: u64 = 1;
/// Re-check map-wide unavailable interiors every N proximity scans (~3.5 s).
const UNAVAILABLE_RESCAN_STRIDE: u32 = 10;

const PAGE_MAIN: u32 = 1;

const ROW_STATUS_DOORS: usize = 0;
const ROW_STATUS_TRACKED: usize = 1;
const ROW_STATUS_INTERIORS: usize = 2;
const ROW_STATUS_CURRENT_INT: usize = 3;
const ROW_AUTO_UNLOCK: usize = 4;
const ROW_RADIUS: usize = 5;
const ROW_AUTO_UNCAP: usize = 6;
const ROW_UNLOCK_UNAVAILABLE: usize = 7;
const ROW_SPRINT_INDOORS: usize = 8;
const ROW_ALLOW_WEAPONS_INDOORS: usize = 9;
const ROW_AUTO_PUSH: usize = 10;
const ROW_IGNORE_MISSION: usize = 11;
const ROW_SWING_NOW: usize = 12;
const ROW_UNLOCK_NOW: usize = 13;
const ROW_RESTORE_ALL: usize = 14;

/// Shared mutable mod state kept on the hook thread.
struct State {
    cfg: Config,
    tracked_doors: Vec<u64>,
    tracked_proxies: Vec<TrackedProxy>,
    tracked_unavailable: Vec<TrackedUnavailable>,
    indoor_rules: IndoorRulesState,
    last_doors: DoorScanReport,
    last_interiors: InteriorScanReport,
    last_unavailable: UnavailableScanReport,
    current_interior: Option<u32>,
    signatures_ok: bool,
    unavailable_sig_ok: bool,
    indoor_rules_sig_ok: bool,
    scan_counter: u32,
    last_logged_sig: (u32, u32, usize, u32, usize, usize),
}

impl State {
    fn new() -> Self {
        Self {
            cfg: Config::default(),
            tracked_doors: Vec::new(),
            tracked_proxies: Vec::new(),
            tracked_unavailable: Vec::new(),
            indoor_rules: IndoorRulesState::default(),
            last_doors: DoorScanReport::default(),
            last_interiors: InteriorScanReport::default(),
            last_unavailable: UnavailableScanReport::default(),
            current_interior: None,
            signatures_ok: false,
            unavailable_sig_ok: false,
            indoor_rules_sig_ok: false,
            scan_counter: 0,
            last_logged_sig: (
                u32::MAX,
                u32::MAX,
                usize::MAX,
                u32::MAX,
                usize::MAX,
                usize::MAX,
            ),
        }
    }
}

fn run_unavailable_pass(state: &Rc<RefCell<State>>, force_unlock: bool) {
    let mut st = state.borrow_mut();
    if !st.unavailable_sig_ok {
        return;
    }
    let do_unlock = force_unlock || st.cfg.unlock_unavailable_interiors;
    let rep = interiors::scan_unavailable_interiors(do_unlock, &mut st.tracked_unavailable);
    if rep.unlocked_this_pass > 0 {
        viper::log!(
            "open-all-doors: unavailable interiors unlocked={} (before={}, live={}, tracked={})",
            rep.unlocked_this_pass,
            rep.unavailable_before,
            rep.total_live,
            rep.total_tracked,
        );
    }
    st.last_unavailable = rep;
}

fn run_scan_pass(state: &Rc<RefCell<State>>, g: &Game<'_>, force_unlock: bool) -> Result<()> {
    let player = g.player()?;
    let pos = player.position()?;
    let cur_int = player.entity().interior().ok().flatten();
    let armed = player.is_armed().unwrap_or(false);

    let mut st = state.borrow_mut();
    st.current_interior = cur_int;
    st.scan_counter = st.scan_counter.wrapping_add(1);

    let do_unlock = force_unlock || st.cfg.auto_unlock;
    let radius = st.cfg.radius_m();
    let ignore_mission = st.cfg.ignore_mission_doors;
    let auto_push = st.cfg.auto_push_open;
    let do_uncap = st.cfg.auto_uncap;
    let do_unavail = force_unlock || st.cfg.unlock_unavailable_interiors;
    let should_scan_unavail = st.unavailable_sig_ok
        && (force_unlock
            || st.scan_counter == 1
            || (do_unavail && st.scan_counter % UNAVAILABLE_RESCAN_STRIDE == 0));

    let State {
        ref mut tracked_doors,
        ref mut tracked_proxies,
        ref mut tracked_unavailable,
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
    let urep = if should_scan_unavail {
        Some(interiors::scan_unavailable_interiors(
            do_unavail,
            tracked_unavailable,
        ))
    } else {
        None
    };

    st.last_doors = drep;
    st.last_interiors = irep;
    if let Some(u) = urep {
        st.last_unavailable = u;
    }

    let sig = (
        drep.nearby_total,
        drep.nearby_unlocked_now,
        drep.total_tracked,
        irep.nearby_total,
        irep.total_tracked,
        st.last_unavailable.total_tracked
            ^ (usize::from(armed) << 24)
            ^ (usize::from(st.cfg.allow_weapons_indoors) << 25)
            ^ (usize::from(st.cfg.sprint_indoors) << 26)
            ^ (usize::from(cur_int.is_some()) << 27),
    );
    let unavail_unlocked = urep.map_or(0, |u| u.unlocked_this_pass);
    let (wep_hits, spr_hits) = indoor_rules::hook_bypass_counts();
    if drep.unlocked_this_pass > 0
        || irep.uncapped_this_pass > 0
        || unavail_unlocked > 0
        || sig != st.last_logged_sig
    {
        st.last_logged_sig = sig;
        viper::log!(
            "open-all-doors: pos=({:.1},{:.1},{:.1}) r={:.0}m doors={}/{} unlocked (locked_before={}, newly_unlocked={}, tracked={}, skipped_mission={}) interiors={}/{} ready (uncapped={}, tracked={}) unavail_tracked={} (newly_unlocked={}) indoor=(sprint={}/{}[{}], weapons={}/{}[{}], armed={}) cur_int={:?}",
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
            st.last_unavailable.total_tracked,
            unavail_unlocked,
            st.cfg.sprint_indoors,
            st.indoor_rules.sprint_override_active,
            spr_hits,
            st.cfg.allow_weapons_indoors,
            st.indoor_rules.weapons_override_active,
            wep_hits,
            armed,
            cur_int,
        );
    }

    Ok(())
}

fn run_indoor_rules_tick(state: &Rc<RefCell<State>>, g: &Game<'_>) {
    let (allow_weapons, sprint_indoors, sig_ok) = {
        let st = state.borrow();
        (
            st.cfg.allow_weapons_indoors,
            st.cfg.sprint_indoors,
            st.indoor_rules_sig_ok,
        )
    };
    if !sig_ok {
        return;
    }
    let Ok(ped) = g.player() else {
        return;
    };
    let cur_int = ped.entity().interior().ok().flatten();
    let mut st = state.borrow_mut();
    st.current_interior = cur_int;
    indoor_rules::tick_indoor_rules(
        g,
        &ped,
        allow_weapons,
        sprint_indoors,
        cur_int.is_some(),
        &mut st.indoor_rules,
    );
}

fn restore_everything(state: &Rc<RefCell<State>>, g: Option<&Game<'_>>) -> (u32, u32, u32) {
    let ped = g.and_then(|game| game.player().ok());
    let mut st = state.borrow_mut();
    let doors_restored = doors::restore_all_doors(&mut st.tracked_doors);
    let proxies_restored = interiors::restore_all_interiors(&mut st.tracked_proxies);
    let unavail_restored = interiors::restore_unavailable_interiors(&mut st.tracked_unavailable);
    indoor_rules::restore_indoor_rules(ped.as_deref(), &mut st.indoor_rules);
    st.last_doors.total_tracked = st.tracked_doors.len();
    st.last_interiors.total_tracked = st.tracked_proxies.len();
    st.last_unavailable.total_tracked = st.tracked_unavailable.len();
    st.last_logged_sig = (
        u32::MAX,
        u32::MAX,
        usize::MAX,
        u32::MAX,
        usize::MAX,
        usize::MAX,
    );
    viper::log!(
        "open-all-doors: restored {} doors, {} interior proxies, and {} unavailable interiors to vanilla state",
        doors_restored,
        proxies_restored,
        unavail_restored
    );
    (doors_restored, proxies_restored, unavail_restored)
}

fn status_summary(st: &State) -> String {
    format!(
        "auto_unlock={} r={:.0}m doors={}/{} tracked={} interiors={}/{} uncapped={} unavail_on={} unavail_tracked={} sprint_indoors={} (active={}) weapons_indoors={} (active={}) cur_int={:?}",
        st.cfg.auto_unlock,
        st.cfg.radius_m(),
        st.last_doors.nearby_unlocked_now,
        st.last_doors.nearby_total,
        st.last_doors.total_tracked,
        st.last_interiors.nearby_ready,
        st.last_interiors.nearby_total,
        st.last_interiors.total_tracked,
        st.cfg.unlock_unavailable_interiors,
        st.last_unavailable.total_tracked,
        st.cfg.sprint_indoors,
        st.indoor_rules.sprint_override_active,
        st.cfg.allow_weapons_indoors,
        st.indoor_rules.weapons_override_active,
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
        "{} doors, {} uncapped, {} unavail",
        st.last_doors.total_tracked,
        st.last_interiors.total_tracked,
        st.last_unavailable.total_tracked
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
            .description("Total unique doors, uncapped proxies, and unlocked unavailable interiors (all restorable)."),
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
        Row::toggle("Unlock Unavailable Interiors", st.cfg.unlock_unavailable_interiors)
            .description("Clears unavailable-interior locks across the map so locked interiors can stream and be explored."),
        Row::toggle("Sprint Indoors", st.cfg.sprint_indoors)
            .description("Removes indoor and safehouse slow-walk caps so you can jog and sprint inside buildings."),
        Row::toggle("Allow Weapons Indoors", st.cfg.allow_weapons_indoors)
            .description("Lifts safehouse and interior weapon-equip restrictions so you can draw and use weapons inside."),
        Row::toggle("Auto-Nudge Doors Open (3 m)", st.cfg.auto_push_open)
            .description("Gently swings unlocked doors ajar when you walk within 3 m of stubborn doors."),
        Row::toggle("Respect Mission Locks", st.cfg.ignore_mission_doors)
            .description("When ON, skips doors currently locked by an active script/mission owner."),
        Row::action("Swing Open Nearby Doors")
            .description("Immediately pushes all unlocked doors within radius wide open."),
        Row::action("Unlock Nearby Now")
            .description("Runs an immediate door unlock and interior uncap scan around your position."),
        Row::action("Restore Vanilla States")
            .description("Clears all door, interior, unavailable-interior, and indoor-rule overrides back to vanilla."),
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
                    let (d_cnt, i_cnt, u_cnt) = restore_everything(&self.state, Some(g));
                    {
                        let mut st = self.state.borrow_mut();
                        st.cfg.auto_unlock = false;
                        st.cfg.unlock_unavailable_interiors = false;
                        st.cfg.allow_weapons_indoors = false;
                        st.cfg.sprint_indoors = false;
                        let _ = st.cfg.save(g);
                    }
                    let _ = run_scan_pass(&self.state, g, false);
                    self.refresh(menu);
                    g.notify(&format!(
                        "Restored {d_cnt} door(s), {i_cnt} interior(s), {u_cnt} unavailable interior(s)."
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
                let mut need_restore_unavailable = false;
                let mut need_unlock_unavailable = false;
                let mut need_restore_indoor_rules = false;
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
                        ROW_UNLOCK_UNAVAILABLE => {
                            st.cfg.unlock_unavailable_interiors = on;
                            if on {
                                need_unlock_unavailable = true;
                            } else {
                                need_restore_unavailable = true;
                            }
                        }
                        ROW_SPRINT_INDOORS => {
                            st.cfg.sprint_indoors = on;
                            if !on && !st.cfg.allow_weapons_indoors {
                                need_restore_indoor_rules = true;
                            }
                        }
                        ROW_ALLOW_WEAPONS_INDOORS => {
                            st.cfg.allow_weapons_indoors = on;
                            if !on {
                                need_restore_indoor_rules = true;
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
                    st.last_logged_sig = (
                        u32::MAX,
                        u32::MAX,
                        usize::MAX,
                        u32::MAX,
                        usize::MAX,
                        usize::MAX,
                    );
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
                    st.last_logged_sig = (
                        u32::MAX,
                        u32::MAX,
                        usize::MAX,
                        u32::MAX,
                        usize::MAX,
                        usize::MAX,
                    );
                    drop(st);
                    viper::log!(
                        "open-all-doors: auto_uncap=false, restored {} interior(s) to vanilla state",
                        restored
                    );
                    let _ = g.notify(&format!(
                        "Auto-Uncap OFF. Restored {restored} interior(s) to vanilla state."
                    ));
                }
                if need_unlock_unavailable {
                    run_unavailable_pass(&self.state, true);
                    let unlocked = self.state.borrow().last_unavailable.total_tracked;
                    let _ = g.notify(&format!(
                        "Unlock Unavailable Interiors ON ({unlocked} unlocked)."
                    ));
                }
                if need_restore_unavailable {
                    let mut st = self.state.borrow_mut();
                    let restored =
                        interiors::restore_unavailable_interiors(&mut st.tracked_unavailable);
                    st.last_unavailable.total_tracked = 0;
                    drop(st);
                    viper::log!(
                        "open-all-doors: unlock_unavailable_interiors=false, restored {} unavailable interior(s)",
                        restored
                    );
                    let _ = g.notify(&format!(
                        "Unlock Unavailable Interiors OFF. Restored {restored} interior(s)."
                    ));
                }
                if need_restore_indoor_rules {
                    let ped = g.player().ok();
                    let mut st = self.state.borrow_mut();
                    indoor_rules::restore_indoor_rules(ped.as_deref(), &mut st.indoor_rules);
                }
                let _ = run_scan_pass(&self.state, g, false);
                run_indoor_rules_tick(&self.state, g);
                self.refresh(menu);
            }
            _ => {}
        }
        Ok(())
    }
}

fn parse_bool_arg(s: &str) -> Option<bool> {
    match s.trim() {
        "1" | "on" | "ON" | "true" | "TRUE" | "yes" => Some(true),
        "0" | "off" | "OFF" | "false" | "FALSE" | "no" => Some(false),
        _ => None,
    }
}

fn register(m: &mut Mod) {
    m.description("Unlocks locked doors and unavailable interiors, uncaps nearby interiors, and optionally lifts indoor sprint and weapon restrictions.");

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
                let (d_cnt, i_cnt, u_cnt) = restore_everything(&st_ref, Some(g));
                g.notify(&format!(
                    "Open All Doors: OFF (restored {d_cnt} door(s), {i_cnt} interior(s), {u_cnt} unavailable)."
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
            let (d_cnt, i_cnt, u_cnt) = restore_everything(&st_ref, Some(g));
            {
                let mut st = st_ref.borrow_mut();
                st.cfg.auto_unlock = false;
                st.cfg.unlock_unavailable_interiors = false;
                st.cfg.allow_weapons_indoors = false;
                st.cfg.sprint_indoors = false;
                let _ = st.cfg.save(g);
            }
            g.notify(&format!(
                "Restored {d_cnt} door(s), {i_cnt} interior(s), {u_cnt} unavailable interior(s)."
            ))
        });
    }

    {
        let st_ref = state.clone();
        m.unbound_action("toggle_weapons_indoors", move |g| {
            let now_on = {
                let mut st = st_ref.borrow_mut();
                st.cfg.allow_weapons_indoors = !st.cfg.allow_weapons_indoors;
                let on = st.cfg.allow_weapons_indoors;
                let _ = st.cfg.save(g);
                on
            };
            if now_on {
                run_indoor_rules_tick(&st_ref, g);
                viper::log!("open-all-doors: allow_weapons_indoors=true");
                g.notify("Allow Weapons Indoors: ON.")
            } else {
                let ped = g.player().ok();
                indoor_rules::restore_indoor_rules(ped.as_deref(), &mut st_ref.borrow_mut().indoor_rules);
                viper::log!("open-all-doors: allow_weapons_indoors=false");
                g.notify("Allow Weapons Indoors: OFF.")
            }
        });
    }

    {
        let st_ref = state.clone();
        m.unbound_action("toggle_sprint_indoors", move |g| {
            let now_on = {
                let mut st = st_ref.borrow_mut();
                st.cfg.sprint_indoors = !st.cfg.sprint_indoors;
                let on = st.cfg.sprint_indoors;
                let _ = st.cfg.save(g);
                on
            };
            if now_on {
                run_indoor_rules_tick(&st_ref, g);
                viper::log!("open-all-doors: sprint_indoors=true");
                g.notify("Sprint Indoors: ON.")
            } else {
                run_indoor_rules_tick(&st_ref, g);
                viper::log!("open-all-doors: sprint_indoors=false");
                g.notify("Sprint Indoors: OFF.")
            }
        });
    }

    {
        let st_ref = state.clone();
        m.unbound_action("toggle_unavailable_interiors", move |g| {
            let now_on = {
                let mut st = st_ref.borrow_mut();
                st.cfg.unlock_unavailable_interiors = !st.cfg.unlock_unavailable_interiors;
                let on = st.cfg.unlock_unavailable_interiors;
                let _ = st.cfg.save(g);
                on
            };
            if now_on {
                run_unavailable_pass(&st_ref, true);
                let tracked = st_ref.borrow().last_unavailable.total_tracked;
                g.notify(&format!("Unlock Unavailable Interiors: ON ({tracked} unlocked)."))
            } else {
                let restored = {
                    let mut st = st_ref.borrow_mut();
                    let n = interiors::restore_unavailable_interiors(&mut st.tracked_unavailable);
                    st.last_unavailable.total_tracked = 0;
                    n
                };
                viper::log!(
                    "open-all-doors: unlock_unavailable_interiors=false, restored {}",
                    restored
                );
                g.notify(&format!(
                    "Unlock Unavailable Interiors: OFF (restored {restored})."
                ))
            }
        });
    }

    // Console commands (available when the console mod is installed).
    {
        let st_ref = state.clone();
        m.command("doors_status", "show nearby door, interior, and indoor-rule status", move |g, _| {
            let _ = run_scan_pass(&st_ref, g, false);
            Ok(Args::new().with(status_summary(&st_ref.borrow())))
        });
    }
    {
        let st_ref = state.clone();
        m.command("doors_unlock", "unlock all nearby doors and unavailable interiors now", move |g, _| {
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
            "restore all modified doors, interiors, and indoor rules to vanilla state",
            move |g, _| {
                let (d_cnt, i_cnt, u_cnt) = restore_everything(&st_ref, Some(g));
                {
                    let mut st = st_ref.borrow_mut();
                    st.cfg.auto_unlock = false;
                    st.cfg.unlock_unavailable_interiors = false;
                    st.cfg.allow_weapons_indoors = false;
                    st.cfg.sprint_indoors = false;
                    let _ = st.cfg.save(g);
                }
                Ok(Args::new().with(format!(
                    "restored doors={d_cnt} interiors={i_cnt} unavailable={u_cnt}"
                )))
            },
        );
    }
    {
        let st_ref = state.clone();
        m.command(
            "doors_unavail",
            "toggle or set Unlock Unavailable Interiors (on|off)",
            move |g, args| {
                let next = args
                    .str(0)
                    .and_then(parse_bool_arg)
                    .unwrap_or_else(|| !st_ref.borrow().cfg.unlock_unavailable_interiors);
                {
                    let mut st = st_ref.borrow_mut();
                    st.cfg.unlock_unavailable_interiors = next;
                    let _ = st.cfg.save(g);
                }
                if next {
                    run_unavailable_pass(&st_ref, true);
                } else {
                    let mut st = st_ref.borrow_mut();
                    let _ = interiors::restore_unavailable_interiors(&mut st.tracked_unavailable);
                    st.last_unavailable.total_tracked = 0;
                }
                Ok(Args::new().with(status_summary(&st_ref.borrow())))
            },
        );
    }
    {
        let st_ref = state.clone();
        m.command(
            "doors_sprint",
            "toggle or set Sprint Indoors (on|off)",
            move |g, args| {
                let next = args
                    .str(0)
                    .and_then(parse_bool_arg)
                    .unwrap_or_else(|| !st_ref.borrow().cfg.sprint_indoors);
                {
                    let mut st = st_ref.borrow_mut();
                    st.cfg.sprint_indoors = next;
                    let _ = st.cfg.save(g);
                }
                run_indoor_rules_tick(&st_ref, g);
                Ok(Args::new().with(status_summary(&st_ref.borrow())))
            },
        );
    }
    {
        let st_ref = state.clone();
        m.command(
            "doors_weapons",
            "toggle or set Allow Weapons Indoors (on|off)",
            move |g, args| {
                let next = args
                    .str(0)
                    .and_then(parse_bool_arg)
                    .unwrap_or_else(|| !st_ref.borrow().cfg.allow_weapons_indoors);
                {
                    let mut st = st_ref.borrow_mut();
                    st.cfg.allow_weapons_indoors = next;
                    let _ = st.cfg.save(g);
                }
                if next {
                    run_indoor_rules_tick(&st_ref, g);
                } else {
                    let ped = g.player().ok();
                    indoor_rules::restore_indoor_rules(
                        ped.as_deref(),
                        &mut st_ref.borrow_mut().indoor_rules,
                    );
                }
                Ok(Args::new().with(status_summary(&st_ref.borrow())))
            },
        );
    }

    // Start periodic throttled scan + indoor rules override once the player enters the world.
    {
        let st_ref = state.clone();
        m.on_start(move |g| {
            let cfg = Config::load(g);
            let doors_ok = doors::verify_signatures();
            let ints_ok = interiors::verify_signatures();
            let unavail_ok = interiors::verify_unavailable_signatures();
            let indoor_ok = indoor_rules::verify_signatures();
            let hooks_ok = {
                let mut st = st_ref.borrow_mut();
                st.cfg = cfg;
                st.signatures_ok = doors_ok && ints_ok;
                st.unavailable_sig_ok = unavail_ok;
                st.indoor_rules_sig_ok = indoor_ok;
                if indoor_ok {
                    indoor_rules::install_hooks(&mut st.indoor_rules)
                } else {
                    false
                }
            };
            viper::log!(
                "open-all-doors v{VERSION} started (menu={menu_key}, doors_sig={doors_ok}, interiors_sig={ints_ok}, unavail_sig={unavail_ok}, indoor_sig={indoor_ok}, indoor_hooks={hooks_ok}, auto_unlock={}, radius={:.0}m, auto_uncap={}, unavail={}, sprint_indoors={}, weapons_indoors={})",
                cfg.auto_unlock,
                cfg.radius_m(),
                cfg.auto_uncap,
                cfg.unlock_unavailable_interiors,
                cfg.sprint_indoors,
                cfg.allow_weapons_indoors,
            );
            if !doors_ok {
                viper::log!("open-all-doors: WARNING door engine signature mismatch — door unlock inactive");
            }

            let _ = run_scan_pass(&st_ref, g, false);
            run_indoor_rules_tick(&st_ref, g);

            let scan_state = st_ref.clone();
            g.every(SCAN_INTERVAL_MS, move |g| {
                let _ = run_scan_pass(&scan_state, g, false);
                Ok(Flow::Continue)
            });

            let indoor_state = st_ref.clone();
            g.every(INDOOR_RULES_INTERVAL_MS, move |g| {
                run_indoor_rules_tick(&indoor_state, g);
                Ok(Flow::Continue)
            });
            Ok(())
        });
    }

    // Cleanly restore every door, interior, unavailable lock, and indoor rule on unload.
    {
        let st_ref = state.clone();
        m.on_unload(move |g| {
            let _ = restore_everything(&st_ref, Some(g));
            indoor_rules::uninstall_hooks(&mut st_ref.borrow_mut().indoor_rules);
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
    use super::indoor_rules::{
        apply_restriction_masks, clear_motion_cap_bits, effective_sprint_mask,
        filter_weapon_zone_query, ZoneQueryAction, MOTION_LOCO_CAP_MASK,
        SPRINT_RESTRICT_MASK_BASE, WEAPON_ALLOW_BIT_W2, WEAPON_RESTRICT_MASK,
    };
    use super::interiors::{
        is_map_data_unavailable, is_proxy_blocked, is_proxy_unavailable, MAP_DATA_UNAVAIL_VALUE,
        PROXY_CAP_UNAVAILABLE_BIT, PROXY_FLAG_CAPPED, PROXY_FLAG_DISABLED,
    };
    use super::parse_bool_arg;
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
        assert!(!is_locked_flags(0));
        assert!(!is_locked_flags(0x0000_0440));
        assert!(is_locked_flags(FLAG_LOCKED));
        assert!(is_locked_flags(FLAG_SEALED));
        assert!(is_locked_flags(FLAG_BARRICADED));
        assert!(is_locked_flags(FLAG_FROZEN_SHUT));
        assert!(is_locked_flags(LOCK_CLEAR_MASK));
        let vanilla = 0x0000_0440 | LOCK_CLEAR_MASK;
        let after = vanilla & !LOCK_CLEAR_MASK;
        assert!(!is_locked_flags(after));
        assert_eq!(after, 0x0000_0440);
    }

    #[test]
    fn ieee_f16_conversion_matches_expected_open_ratios() {
        assert_eq!(f16_to_f32(0x0000), 0.0);
        assert_eq!(f16_to_f32(0x8000), 0.0);
        assert!((f16_to_f32(0x3C00) - 1.0).abs() < 1e-6);
        assert!((f16_to_f32(0xBC00) + 1.0).abs() < 1e-6);
        assert!((f16_to_f32(0x3800) - 0.5).abs() < 1e-6);
        assert!((f16_to_f32(0x3400) - 0.25).abs() < 1e-6);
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
    fn unavailable_interior_predicate_matches_engine() {
        // (flags & 0x0180) == 0x0080 -> unavailable; 0x0000, 0x0100, 0x0180 -> NOT unavailable.
        assert!(!is_map_data_unavailable(0x0000));
        assert!(!is_map_data_unavailable(0x0100));
        assert!(!is_map_data_unavailable(0x0180));
        assert!(is_map_data_unavailable(MAP_DATA_UNAVAIL_VALUE));
        assert!(is_map_data_unavailable(0xFE00 | MAP_DATA_UNAVAIL_VALUE));
        assert!(!is_proxy_unavailable(0x0000, 0x00));
        assert!(is_proxy_unavailable(MAP_DATA_UNAVAIL_VALUE, 0x00));
        assert!(is_proxy_unavailable(0x0000, PROXY_CAP_UNAVAILABLE_BIT));
    }

    #[test]
    fn indoor_restriction_masks_clear_safehouse_bits_precisely() {
        // Live Jason's House (int=140545) CPlayerRestrictionCache values:
        let jason_house = [0x96CE_6F73, 0x4BC0_E145, 0x0019_0C48];
        let engine_sm = [0x0000_0000, 0x0021_1846, 0x0020_0080];
        let sm = effective_sprint_mask(engine_sm);
        assert_eq!(sm, SPRINT_RESTRICT_MASK_BASE);

        // Sprint only: clears bits 34 (0x04) & 38 (0x40), leaves weapon bits intact!
        let (after_sprint, cw, cs) = apply_restriction_masks(jason_house, false, true, sm);
        assert!(!cw);
        assert!(cs);
        assert_eq!(after_sprint[0] & 0x00C0_0000, 0x00C0_0000);
        assert_eq!(after_sprint[1] & engine_sm[1], 0);
        assert_eq!(after_sprint[1] & 0x0000_0044, 0);

        // Weapons only: clears block bits (0x16/0x17/0x1B/0x2F/0x3B/0x49) and sets positive allow bit 0x51!
        let (after_wep, cw2, cs2) = apply_restriction_masks(jason_house, true, false, sm);
        assert!(cw2);
        assert!(!cs2);
        assert_eq!(after_wep[0] & WEAPON_RESTRICT_MASK[0], 0);
        assert_eq!(after_wep[1] & WEAPON_RESTRICT_MASK[1], 0);
        assert_eq!(after_wep[2] & WEAPON_RESTRICT_MASK[2], 0);
        assert_eq!(after_wep[2] & WEAPON_ALLOW_BIT_W2, WEAPON_ALLOW_BIT_W2);
        assert_eq!(after_wep[1] & 0x0000_0044, 0x0000_0044);

        // Both enabled: clears both sets, sets 0x51 allow bit, preserves unrelated zone bits.
        let (after_both, cw3, cs3) = apply_restriction_masks(jason_house, true, true, sm);
        assert!(cw3 && cs3);
        assert_eq!(after_both[0] & WEAPON_RESTRICT_MASK[0], 0);
        assert_eq!(after_both[2] & WEAPON_ALLOW_BIT_W2, WEAPON_ALLOW_BIT_W2);
        assert_eq!(after_both[1] & engine_sm[1], 0);
        assert_eq!(after_both[0] & 0x1600_0000, 0x1600_0000);
    }

    #[test]
    fn motion_cap_clearing_preserves_outdoor_flags() {
        // Outdoor value observed live: 0x0060_0000 (bits 21-22) must remain untouched.
        let (out_next, out_cleared) = clear_motion_cap_bits(0x0060_0000);
        assert!(!out_cleared);
        assert_eq!(out_next, 0x0060_0000);

        // Indoor value observed live in Jason's House: 0x0000_0400 (bit 10) must be cleared.
        let (in_next, in_cleared) = clear_motion_cap_bits(0x0000_0400);
        assert!(in_cleared);
        assert_eq!(in_next, 0);

        // Mixed bits: clears only MOTION_LOCO_CAP_MASK.
        let (mix_next, mix_cleared) = clear_motion_cap_bits(0x0060_0000 | MOTION_LOCO_CAP_MASK);
        assert!(mix_cleared);
        assert_eq!(mix_next, 0x0060_0000);
    }

    #[test]
    fn filter_weapon_zone_query_bypasses_only_weapon_bits() {
        assert_eq!(
            filter_weapon_zone_query([0x0040_0000, 0, 0], false),
            ZoneQueryAction::Forward([0x0040_0000, 0, 0])
        );
        assert_eq!(
            filter_weapon_zone_query([0x0040_0000, 0, 0], true),
            ZoneQueryAction::Return(0)
        );
        assert_eq!(
            filter_weapon_zone_query([0x0080_0000, 0, 0x200], true),
            ZoneQueryAction::Return(0)
        );
        // Positive-polarity bit 0x51 query from CanUseWeapon (0x144abc010): returns 1 (allowed)!
        assert_eq!(
            filter_weapon_zone_query([0, 0, WEAPON_ALLOW_BIT_W2], true),
            ZoneQueryAction::Return(1)
        );
        assert_eq!(
            filter_weapon_zone_query([0x0040_0001, 0, 0], true),
            ZoneQueryAction::Forward([0x0000_0001, 0, 0])
        );
        assert_eq!(
            filter_weapon_zone_query([0, 0x0000_0004, 0], true),
            ZoneQueryAction::Forward([0, 0x0000_0004, 0])
        );
    }

    #[test]
    fn effective_sprint_mask_ignores_uninitialized_all_ones() {
        assert_eq!(
            effective_sprint_mask([u32::MAX, u32::MAX, u32::MAX]),
            SPRINT_RESTRICT_MASK_BASE
        );
    }

    #[test]
    fn config_defaults_and_radius_clamping() {
        let mut cfg = Config::default();
        assert!(cfg.auto_unlock);
        assert!(cfg.auto_uncap);
        assert!(cfg.unlock_unavailable_interiors);
        assert!(cfg.sprint_indoors);
        assert!(!cfg.allow_weapons_indoors);
        assert!(!cfg.auto_push_open);
        assert!(!cfg.ignore_mission_doors);
        assert_eq!(cfg.radius_index, DEFAULT_RADIUS_INDEX);
        assert_eq!(cfg.radius_m(), RADIUS_OPTIONS[DEFAULT_RADIUS_INDEX]);
        assert_eq!(Config::clamp_radius_index(99), RADIUS_OPTIONS.len() - 1);

        cfg.cycle_radius();
        assert_eq!(cfg.radius_index, (DEFAULT_RADIUS_INDEX + 1) % RADIUS_OPTIONS.len());
    }

    #[test]
    fn bool_arg_parser_accepts_common_forms() {
        assert_eq!(parse_bool_arg("on"), Some(true));
        assert_eq!(parse_bool_arg("1"), Some(true));
        assert_eq!(parse_bool_arg("true"), Some(true));
        assert_eq!(parse_bool_arg("off"), Some(false));
        assert_eq!(parse_bool_arg("0"), Some(false));
        assert_eq!(parse_bool_arg("false"), Some(false));
        assert_eq!(parse_bool_arg("maybe"), None);
    }
}
