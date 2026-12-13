# Open All Doors (VIper Mod)

Automatically unlocks locked world and interior doors around the player in GTA VI (businesses, houses, apartments, motels, and more), uncaps nearby interior proxies so real interiors stream cleanly, and lets you restore every door back to its exact vanilla state at any time.

## Features

- **Auto-Unlock Nearby Doors (ON by default)**: Periodically scans nearby world objects (every 350 ms, zero FPS impact), verifies each entity has GTA VI's native door component (`CObjectDoorComponent`) so non-door props are never touched, and clears locked/sealed/barricaded/frozen-shut flags using the engine's own highest-priority lock layer (slot 12).
- **Auto-Uncap Nearby Interiors (ON by default)**: Detects nearby capped or disabled `CInteriorProxy` entries, uncaps/enables them, and requests full interior streaming as you approach.
- **Swing Open Nearby Doors & Auto-Nudge**: Push nearby unlocked doors open from the menu, or toggle Auto-Nudge (3 m) to swing stubborn doors slightly ajar as you walk up.
- **Respect Mission-Owned Locks (optional)**: Toggle on if you want doors currently owned by an active mission script to keep their vanilla locks.
- **Restore Vanilla Door States**: Disabling Auto-Unlock, clicking **Restore Vanilla Door States**, or unloading the mod clears our override layer (slot 12) and restores every tracked door and interior proxy to its exact original game state.
- **In-Game Menu**: Open with the menu key assigned in the VIper Launcher's **Key Bindings** tab (or controller `View + D-pad Down`). Shows live counts of nearby doors, unlocked doors, nearby interior proxies, and your current interior.

> **Honest note on GTA VI buildings**: Any building that has a real modeled interior (shops, houses, apartments, motels, story interiors) can be opened and explored once unlocked and uncapped. Buildings that are purely decorative exterior shell meshes with fake/baked doors have no interior geometry behind them.

## Building

```sh
rustup target add x86_64-pc-windows-msvc
cargo build --release --locked
```

Output DLL: `target/x86_64-pc-windows-msvc/release/viper_open_all_doors.dll`.

## Credits

- **jordan23** (`@jordan230747`, [Discord](https://discord.com/users/1187572662147485697)) — original Open All Interior Doors request
