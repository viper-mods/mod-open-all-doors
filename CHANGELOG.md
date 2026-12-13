# Changelog

## v0.1.0

- Initial release of Open All Doors for GTA VI (1.0.2.1).
- Automatic proximity door unlocking via GTA VI's native `CDoorSystem` priority lock-layer API (non-destructive: preserves vanilla lock layers 0-11 and writes to slot 12, touching only verified door objects with `CObjectDoorComponent`).
- Automatic nearby `CInteriorProxy` uncapping and load-state requests so real interiors stream cleanly when approaching previously locked buildings.
- In-game menu (launcher-assigned Key Bindings menu key) with live nearby door/interior counters, configurable radius (15m / 25m / 40m / 60m), Auto-Nudge option, manual Swing Open Nearby Doors action, optional Respect Mission Locks toggle, and full Restore Vanilla Door States.
