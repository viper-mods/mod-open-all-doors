# Changelog

## v0.2.0

- **Unlock Unavailable Interiors** (ON by default): clears unavailable-interior lock flags in `g_MapDataStore` and `CInteriorProxy` across game interiors so locked interiors can stream and be explored, with full restoration when turned off or on Restore/unload.
- **Sprint Indoors** (ON by default): removes indoor and safehouse slow-walk caps in `CPlayerRestrictionCache` and `CPedMotionData` so you can jog and sprint freely inside buildings.
- **Allow Weapons Indoors** (OFF by default): lifts safehouse and interior weapon-equip restrictions in `CPlayerRestrictionCache` and keeps weapon controls enabled while inside interiors.
- Added Launcher Settings UI (`viper_open_all_doors.ui.html`), additional console commands (`doors_unavail`, `doors_sprint`, `doors_weapons`), and optional rebindable actions (`toggle_unavailable_interiors`, `toggle_sprint_indoors`, `toggle_weapons_indoors`).

## v0.1.0

- Initial release of Open All Doors for GTA VI (1.0.2.1).
- Automatic proximity door unlocking via GTA VI's native `CDoorSystem` priority lock-layer API (non-destructive: preserves vanilla lock layers 0-11 and writes to slot 12, touching only verified door objects with `CObjectDoorComponent`).
- Automatic nearby `CInteriorProxy` uncapping and load-state requests so real interiors stream cleanly when approaching previously locked buildings.
- In-game menu (launcher-assigned Key Bindings menu key) with live nearby door/interior counters, configurable radius (15m / 25m / 40m / 60m), Auto-Nudge option, manual Swing Open Nearby Doors action, optional Respect Mission Locks toggle, and full Restore Vanilla Door States.
