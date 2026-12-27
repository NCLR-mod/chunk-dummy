# Feature request: visible player-type NPC / connectionless fake player with a real `minecraft:player` entity

## Summary

For a chunk-loader dummy mod, I need to spawn named stationary NPCs that use the **real player entity type/id** (`minecraft:player`), have a player skin, can be right-clicked, and can be found by entity commands/selectors while the server is running. They should not require a real client connection and should not necessarily appear in the online player list.

The current API provides two separate halves, but neither covers this use case.

## Current alternatives

### 1. `PlayersServerHost::fake_player`

The provided SDK declares:

```rust
fn fake_player(
    &mut self,
    level: LevelRef,
    uuid: u128,
    name: &str,
) -> Option<PlayerRef>;
```

In the supplied source, this creates a connectionless `Guest` with `GuestKind::Fake`, and tests show that its entity kind is `minecraft:player`. However, the implementation also shows that fake guests are not normal online participants:

- `Guest::connectionless(...)` creates `GuestKind::Fake`.
- `Guest::participates_online()` is false for `GuestKind::Fake`.
- `Guest::participates_in_player_simulation()` is also false unless the kind is `Network`.
- `PlayersServerHost::server_players()` / `online_players()` only return online participants.
- Client broadcast and player-list synchronization paths filter by `participates_online()`.
- `level.online_players(...)` documents that fake players watch nothing.

So this gives mod logic a `PlayerRef` and a runtime entity id, but not a visible, client-synchronized player NPC that can serve as a stable in-world anchor and be targeted as a normal player entity.

### 2. `ServerHost::summon("minecraft:mannequin", ...)`

A visible body can be spawned with `minecraft:mannequin`, a profile UUID, description NBT, custom name, pose, and so on. It renders with a player-like model/skin and emits entity interaction events.

But its entity type is `minecraft:mannequin`, not `minecraft:player`. It therefore does not satisfy integrations or commands that specifically expect/select a player entity, and it does not expose the same player data/handle behavior as a `PlayerRef`.

Trying to summon `minecraft:player` through the normal entity-summon path is also not a supported replacement for constructing a player with a game profile.

## Requested capability

Please add a supported way to spawn a **player-type NPC** / enhanced fake player with an option set similar to:

```rust
SpawnPlayerNpcOptions {
    uuid: Uuid,
    name: String,
    profile: Option<GameProfile>, // skin textures when available
    position: Vec3,
    yaw/pitch: ...,
    visible_to_clients: bool,     // send spawn + metadata + skin
    listed_in_tab: bool,          // default false for NPCs
    simulated: bool,              // default false; no movement/AI required
    persist: PersistencePolicy,   // session-only or saved with the level
}
```

An extension of `fake_player` with visibility/profile options would also work. The exact API shape is less important than the behavior below.

## Acceptance criteria

1. The spawned object reports entity type `minecraft:player` and has a stable runtime entity id and UUID.
2. Nearby clients receive the normal player spawn/metadata/skin data, so the NPC is visible without a real network connection.
3. It can be positioned/rotated in a level and teleported within or across dimensions through entity/player handles.
4. Right-click interaction reaches the existing `entity_interact` hook with the NPC entity id.
5. Entity commands and selectors can address it as a player entity while it is loaded, for example by type/name/UUID, without requiring it to be in the Tab player list.
6. It does not send join/leave chat messages or count as a real online player unless explicitly requested.
7. A removal API despawns it and releases any associated server state.
8. If persistence is not implemented initially, a clear session-only lifecycle and respawn-by-mod strategy is sufficient; the important missing piece is the visible player-type runtime entity.

## Mod use case

The `chunk_dummy` mod creates named stationary anchors (`player`, `player1`, `player2`, ...), currently represented by mannequins plus vanilla forceload tickets. Users interact with them by touch through a right-click menu and use short commands such as `/pt <name>` for teleportation.

Several external command-block/selector workflows and compatibility tools expect these anchors to have the `minecraft:player` entity identity rather than a mannequin identity. A visible connectionless player NPC would let the mod keep the friendly in-world body while also exposing the expected player entity id/type.

## Environment

- Horizon mod API / ABI package: provided `nclr-sdk-final-abi1-wire-compat-with-ai` SDK.
- Mod side: server-side wasm mod (`side = "both"` manifest, server hooks used).
- Current workaround: `minecraft:mannequin` + `ChunkRef::set_forced(true)`.
