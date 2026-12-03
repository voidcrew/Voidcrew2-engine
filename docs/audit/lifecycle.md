# Engine lifecycle, scheduling and engine-called procs

Scope: world startup, shutdown and reboot, world procs the engine calls, the tick loop,
sleep/spawn, loop and recursion limits, client and mob lifecycle, input dispatch (verbs, topics,
mouse, movement keys) and the built-in movement procs. Read for rustyond: `src/main.rs` (boot,
`start_client`, the serve loop, `dispatch_*`), `src/runtime/{scheduler,dispatch,client,movement,walk,spatial,builtins,state}.rs`,
`execute.rs` sleep/spawn/step/del/stat opcodes, and `src/net/messages.rs` `parse_input`. Read for
DD: the annotated byondcore (`interp/functions.c` Movable_Move, ClientStep, ClientMoveProc,
DoEventNewLink, Client_CallTopic, CrashProc; `net/functions.c` LoadServer, Server_Start,
CheckBans, Login_KickDuplicateKey, RebootWorldEvent, ShutdownWorld, CloseServer;
`annotations/runproc/runproc.json` for the recursion budget), `OPCODES.md` (0x00c, 0x024, 0x025,
0x05d/0x05e/0x0b6, loop opcodes 0x0f8-0x0fa), and the reference text for every world, client
and mob proc named below. The probes `moveprobe`, `spawnmarker`, `loginplace` and `loginvm` were also read.

## Gap table

| item | DD behaviour (own words, short) | rustyond now (file:line) | status | impact | size |
|---|---|---|---|---|---|
| Map-loaded atom `New()` | Every atom placed by the compiled map is created with `New()` during map load, before `world/New` | Only mapped areas get `New()`. Turfs, objs and mobs from the DMB map get field initializers only (`main.rs:2993-3005`) | missing | SS13 | M |
| Boot-time preview mob | No mob exists until a client logs in (or the map/DM code makes one) | The listening server starts with a wire-only placeholder. The `unconnected` fixture checks `world.mob.New()` before the first connection. | done | TG | M |
| Port open before load | `Server_Start` opens the listening socket before `LoadServer` loads the DMB | Binds only after `world/New` returns (`main.rs:3089`) | partial | rare | M |
| `world/Tick()` | Called every tick after sleepers and queued commands, just before map sends. Treated as `waitfor=0` | Called by the serve loop after sleepers and queued commands, before the map flush, and by the headless tick loops; a sleep inside it leaves its task queued (`runtime/scheduler.rs` `world_tick`) | done | TG | S |
| `world/Reboot()` built-in | `..()` sets the reboot flag, runs `world/Del` once, reloads the DMB from scratch, and clients relogin. Reason is 0 for code, 1 for host Ctrl+R, 2 for Topic | No built-in: `..()` prints a `[rustyond]` line and returns null (`runtime/lifecycle.rs:world_builtin`). A TG restart vote leaves the world ending (known, RUNTIME-STATUS). Re-queued as its own package: `run()` must keep the `Server` across a VM rebuild | missing | TG | L |
| `world/Del`, `del(world)`, `shutdown()` | `del world` and `shutdown()` call ShutdownWorld, which calls `world/Del` once and then quits the links. The calling proc carries on (probe `worldshutdown`). `startup()` parks the proc | `del world`, opcode 0x05d and 0x0b6 with a null address request the shutdown and the proc carries on; the built-in `world/Del` behind `..()` does the same (`runtime/lifecycle.rs`). The next scheduler pass runs `world/Del` once and exits; the serve loop closes its links first (`lifecycle.rs:shutdown_serve`). A `world/Del` that sleeps is not waited for (DD: up to 30 s, `[rustyond]` line). Child worlds (0x05e `startup()`, 0x0b6 with an address) are not supported | partial | TG | S |
| `world/IsBanned` | Called before `client/New` with (key, address, computer_id, type). A list result rejects the login and shows its message | Called at login with (key, address, computer_id, "seeker") before the link gets its config frames; null/0/"" allow, a list with a true `Login` allows, anything else refuses with `0x00b6` "Banned by host: <message or desc>" and `0x0000` reason 10 (`lifecycle.rs:gate_login`, `runtime/lifecycle.rs:decide_ban`, unit-tested). An `IsBanned` that sleeps is waited for: the suspended call is hooked and the login finishes when it returns (`PendingLogins`). The built-in default (`..()`) returns null and reads no host ban file; it diagnoses when `SetConfig("ban", ...)` entries exist | partial | TG | S |
| `client/New` returning null | DD's `Link_FinishLogin`: after `client/New`, a client with no mob carrying its key gets `0x0000` reason 0 and its link ends (`client/Del` runs). The callback ignores New's return value, so a New that calls `..()` and returns null is admitted, despite the reference | Same rule, also for a `client/New` that sleeps (checked when it returns) (`lifecycle.rs:refuse_unbound_client`). Checked live against dd.exe (`tests/live/client_new.py`): `..()` then null is admitted, null without `..()` ends the link after `client/Del`, a New that sets its own mob and returns null is admitted on it, returning a different mob than `client.mob` or 1 changes nothing, and a New that sleeps before `..()` is admitted once it returns; a reconnect with the same key gets the mob that key already has (`--seq`, five connections in one session) | done | TG | S |
| Connection topic | `client/New(TopicData)` receives the connect topic, and the built-in `client/New` then calls `client/Topic` with it | `client/New` gets the TopicData text (null without one); the built-in calls the client's `Topic(href, href_list, hsrc, hsrc_command)` after binding the mob (`client.rs:call_connect_topic`). With no `Topic` proc on the client type nothing is called | done | SS13 | S |
| Inbound `world/Topic` | `?query` packets on the world port call `world/Topic(T, addr, master, key)`. `Reboot`/`Del` are honoured for master. The result is sent back. A per-IP limiter bans an IP that floods | A `0x0083` on a fresh link calls `world/Topic(T, "ip[:port]", null, Keys)` (Keys null unless flag 2 names a key); a number or text result is sent back as `0x0083 [0x2a][f32]` / `[0x06][cstring]`, also after a sleep (`server_lifecycle.rs`, `lifecycle.rs:answer_world_topics`). The limiter matches DD's (`TopicFlood`, unit-tested). Master is always null (no parent DreamDaemon). Not done or unverified: the encrypted key tail, the reply bytes against dd.exe, replies for null/other results (`[rustyond]` line), closing idle topic links | partial | TG | S |
| `world.Export` / `world.Import` | Sends a topic to another server or an HTTP GET, sleeps, and returns the reply. Import fetches the sent file | Unresolved built-in: a diagnostic and null (`dispatch.rs:132-137`) | missing | SS13 | M |
| `SetConfig`/`GetConfig("env", ...)` | The `env` set is the real process environment (not persistent) | Kept in an in-memory map only (`builtins.rs:774-825`). TG's `SetConfig("env","LUAU_PATH",...)` never reaches the Lua DLL | wrong | TG | S |
| `SetConfig`/`GetConfig` other sets | Stored in BYOND's cfg files. The `ban`/`keyban` sets feed the default `IsBanned` | Memory only, gone on restart, not consulted at login | partial | SS13 | M |
| `world.Profile()` | Controls the profiler. REFRESH returns a report (text, or JSON with `format="json"`) | Always returns null (`builtins.rs:829`). TG `init_profiler`/`profiler` get null where they expect a JSON string | partial | TG | M |
| `OpenPort`, `SetMedal`/`GetMedal`/`ClearMedal`, `SetScores`/`GetScores` | Hub-backed. With no hub they return null; OpenPort returns 1/0 | Diagnostic plus null (`dispatch.rs:132-137`). OpenPort never returns 1 | unverified | rare | S |
| `world.cpu`, `world.map_cpu` | Percent of a tick spent on procs plus map sends, and the map-send share alone | Measured by the serve loop over each tick period (VM work plus the tick's map flush), stored on `WorldState` (`record_tick_cpu`). DD's smoothing, if any, is not pinned; headless runs read 0 | partial | TG | M |
| `world.tick_usage` | Share of the current tick used so far | Wall time since the tick began (`state.rs:350-367`), matching the DM reference; it keeps growing through map sends and between-tick input and is no longer used as the `sleep(-1)` backlog gate | done | TG | M |
| `world.timeofday` | Deciseconds since 00:00 GMT, finer than a second | Whole seconds times 10 (`state.rs:203-210`) (known) | wrong | TG | S |
| Tick structure | One tick: resume sleepers, run queued client commands (one normal verb per client, any instant ones), `world/Tick`, then map sends | Ticks run continuously while serving (`--ticks` is a no-op). Each tick: `advance_tick`, drain sleepers and spawns, queued commands, `world/Tick`, map flush. The server hands over verbs and movement keys in arrival order (`Server::take_commands`); one arriving between ticks runs at once when its client's slot is free (`src/commands.rs`), and what it changes goes out with the next tick's map flush. A client's backlog is capped at 64 waiting commands (rustyond's limit, `[rustyond]` diagnostic on a drop; dd.exe's is not pinned). Mouse and topic input still runs and flushes as it arrives | done | TG | M |
| Verb rate and `set instant` | A player gets one non-instant verb per tick. Instant verbs skip the queue | `CommandQueue`: one regular command (verb or movement key) per client per tick; instant verbs (settings bit 0x200) run at once and jump ahead of waiting ones | done | TG | M |
| `sleep(-1)` and other negative values | A backlog check: DD parks when its first eligible ordinary timer is more than 500 ms overdue; the backlogged case is a zero wake on modern DMBs, not a full tick. Values of -5 or below never sleep | `execute.rs:1564-1585` uses tick-deadline lateness as a proxy, not DD's timer list; `world.tick_usage` no longer gates it. Empty-list, in-flight and immediate-timer exceptions are not modelled; rustyond drains all due wake-0 tasks where DD's source has a one-waiter cap while its timer probe remains true; NaN also zero-wakes (`execute.rs:1564-1589`, `lifecycle2` T5/T6/T7/T8; T7 pins wake-0 ordering, not the cap) | partial | SS13 | S |
| `sleep(0)` | Resumes "as soon as other immediately pending events are processed". The opcode schedules it for 0 ticks on modern DMBs | Zero wake (`execute.rs:1580-1585`); same-tick ordering is not pinned by the decompilation (`worldstate` probe) | partial | TG | M |
| Sleeper whose src was deleted | Ends when it would resume (reference, `sleep`) | `resume_chain` runs it anyway (`scheduler.rs:384-407`) | missing | SS13 | S |
| Wake ordering and cap | Sleepers are woken by wake time. Same-time order is not pinned | Linear scan in insertion order. At most 50,000 tasks per drain, and the rest wait (`scheduler.rs:533-548`) | unverified | rare | S |
| `set background` and the infinite loop check | Loop opcodes count a per-frame budget. When it runs out, DD prints "Infinite loop suspected--switching proc to background..." and the proc yields. `world.loop_checks=0` turns this off | Back-jumps (0x0f8/0x0f9/0x0fa/0x12f) count `Frame.loop_slice`: 0x100000, or unlimited with the header's loop_checks=0 bit. Exhaustion prints DD's warning, makes the proc background and parks it; background procs refill 10 jumps until a 50 ms deadline. A proc's first park in a tick resumes after the events already due that tick; a second park in the same tick waits for the next tick, so `world.time` moves while a background loop spins. dd.exe runs a `spawn(0)` queued before a long background loop while the loop is unfinished (`loopbudget` t5, counted, not timed); its resume point and whether `world.time` moves are not pinned. A spawned body starts its own budget. The old 50M-instruction error is gone | done | SS13 | M |
| Recursion limit | A global call budget. When it runs out, DD raises "Maximum recursion level reached..." and unwinds the whole call chain. `loop_checks=0` turns this off | A fixed depth of 64 with the error "call depth exceeded", and only the deepest frame fails (`dispatch.rs:475-477`) | wrong | SS13 | M |
| `client/Stat`, `stat()`, `statpanel()` | `client/Stat` runs every 8th tick per client, staggered by link index (not again while one is asleep); its default calls `statobj.Stat()`. `stat()`/`statpanel()` fill the panels; a `0x006a` frame follows each cycle | `runtime/statpanel.rs`, read from the decompiled server: cadence, cycles (ready links only), the panel and line model, the rerun on a lost view, the statobj loc section, `0x006b` tab select, `client.statpanel`/`statobj` writes. No oracle check yet (PLAUSIBLE). Left: values for atoms off the client's map (RUNTIME-STATUS) | partial | SS13 | L |
| `client/Command` | Gets typed text that matches no verb | The wire subtypes for it are parsed as `Other` and dropped (`messages.rs:708`) | missing | SS13 | M |
| Verb access and src range | DD only runs a verb the player has (in their verbs or a src in range) and checks `set src in view(1)` and similar | `resolve_verb_src`: the src must have the verb in `verbs` (an override matches its base verb) and be in its `set src` range (view/oview/range/orange/usr/usr.loc/usr.group/world and the per-type defaults); a `set src =` verb takes its src from the range, so mob verbs run on the current mob. With no `set src`, the default comes from the type of src: a verb defined on `/atom` or `/atom/movable` takes the mob/obj/turf/area default of the object it runs on. When several qualify DD picks at random, rustyond the first. The verb id is checked against the global verb proc set: every connection is sent every verb definition at login, so that is the connection's own list too. Unit tests cover the decisions (`ticker.rs`); no dd.exe probe can send a command headlessly, so the refusals themselves are unverified against dd.exe | done | TG | M |
| Verb argument types | Arguments are checked against the input type and pool (mob/obj in view, num, text) | `convert_verb_arg` checks each sent value against the `as` mask and the atom pool (its `in` clause, or `view()` when it has none) and refuses the command on a mismatch. An argument whose mask is 0 takes any value (rustyond assumption; not pinned). `in list(...)` pools, file/icon/sound uploads, and what DD tells the client on a refusal are not implemented | partial | SS13 | M |
| `client/Topic` with no DM override | The built-in parses the href and calls `hsrc.Topic` | `dispatch_topics` drops the topic when the client class has no `Topic` proc (`main.rs:455-458`), although `client_builtin("Topic")` exists | wrong | SS13 | S |
| `client/Topic` with no mob | Still runs, with usr null | Skipped (`main.rs:449-452`) | wrong | rare | S |
| `_src_` aliases | The engine sets hsrc only from a leading `[ref]` or `src=`. TG's own `client/Topic` handles `_src_` | The engine replaces hsrc for `_src_=holder` and `_src_=usr` itself (`main.rs:419-430`) | wrong | TG | S |
| Client mouse built-ins | Each client mouse proc's default forwards to the object: `MouseEntered`/`Exited`/`Move` as `(location, control, params)`; `MouseDrag`/`Drop` as `src_object.Proc(over_object, src_location, over_location, src_control, over_control, params)`; `MouseWheel` as `object.MouseWheel(dx, dy, location, control, params)` | Only Click, DblClick, MouseDown and MouseUp forward (`client.rs:171-182`). The others get a diagnostic plus null through `..()` | missing | TG | S |
| Drag, drop and wheel input | Mouse subtype 7 carries drag/drop/wheel | Not parsed (`messages.rs:707`) and not dispatched (`main.rs:903-913`). MouseDrag, MouseDrop and MouseWheel never fire | missing | TG | M |
| Hover procs | The client reports hover. DD derives Entered/Exited/Move | Derived on the server from consecutive hover reports (`main.rs:861-899`) | unverified | client | M |
| `client/Del` on disconnect | Default: call `mob.Logout()`, then kill the link | usr is the client object (`client.rs:673`). usr is never a client in DD, and the kick path uses null | wrong | TG | S |
| `del(client)` | Sends a quit to the link, runs `client/Del` and disconnects | No-op (`spatial.rs:281`) | missing | TG | S |
| `mob/Logout()` default | Does nothing | Sets `mob.client` to null (`client.rs:270-274`), so an explicit `M.Logout()` desyncs client and mob | wrong | rare | S |
| Duplicate key | Links with one ckey: the higher login priority stays; on equal priority the link whose latest input is not later gets quit reason 3 ("Another connection has been made using your login key") and is deallocated before the new `client/New` | Matched on ckey; all rustyond keys are guests (equal priority), so the input tick decides (`server_lifecycle.rs:resolve_duplicate_key`). The ended older client's `client/Del` runs before the new `client/New` (`lifecycle.rs:finish_gate`). The initial input tick (rustyond: connect time) is unverified | partial | client | M |
| Key authentication | Keys are checked against the hub, and a machine gets one stable guest key | Every connection is a fresh guest (known) | missing | client | L |
| Direction key at the map edge or in a container | `ClientStep` targets the tile from the mob's own turf, clamped to the map. A mob not on a turf passes null. `client.Move` is always called | `step_from_mob` uses the outermost turf, and when the step leaves the map it returns 0 without calling `client.Move` (`client.rs:184-202`, `walk.rs:64-71`) | wrong | TG | S |
| `walk()` family | Steps every Lag ticks through `Move`. A new walk replaces the old one. A manual `client.Move` cancels it | Accepted and does nothing (`execute.rs:1969-1973`) (known) | missing | SS13 | M |
| Pixel movement | `Move(loc, dir, step_x, step_y)`, bounds, `step_size` slides and box-based Cross/Uncross | The step arguments are ignored and moves are tile-only (`movement.rs:162`) | missing | SS13 | L |
| Slide return value | Pixels moved: one tile is `world.icon_size` | Fixed at 32 (`movement.rs:31`) | wrong | rare | S |
| `world.movement_mode` | Selects legacy, tile or pixel rules | Not defined (known) | missing | rare | M |
| Diagonal fallback | Not described in the reference or the decompilation | Tries only the diagonal (`movement.rs`) | unverified | TG | S |
| `mob/Login` placement | Places a locationless mob "near (1,1,1)" and sets `statobj`. The search order is not in the decompilation | Scans x, then y, then z, skips dense turfs, and tries `Move` on each (`client.rs:417-441`) | unverified | client | S |
| `new` on a verb typepath | Returns the path and adds it to `loc.verbs` | Implemented (`execute.rs:493-530`), but RUNTIME-STATUS and NETWORK-TODO still list it as unsupported, and no probe covers it | unverified | TG | S |
| Global init versus map load order | Globals, then the map, then `world/New` (exact order not found) | Globals, then Genesis, then mapped field initializers, then area `New()`, then `world/New` (`main.rs:2971-3014`) | unverified | SS13 | S |

Checked OK (13): the Move/Enter/Exit/Cross/Uncross/Bump/Exited/Entered order and return values
for tile moves (`moveprobe`); `spawn(-1)` running inline, `spawn(0)` and delayed spawn
(`spawnmarker`); `set waitfor=0` returning `.` on the first sleep; usr and src surviving
sleep and spawn (frames are cloned); the caller waiting while a callee sleeps; a clientless
`Login()` (`loginplace`); key, ckey, client and mob transfer order (`loginvm`); the `client/New`
mob choice (bound mob, then a mob with the key, then a prototype with the key default, then
`world.mob`, named after the key); the built-in `client/Topic` redirect to `hsrc.Topic`;
`client.Click`/`DblClick`/`MouseDown`/`MouseUp` forwarding; `client.North` going through
`client.Move` to `mob.Move`; `world.time` stepping by `tick_lag` and `fps` mirroring it;
`step*()` going through `Move`.

## Quick fixes (size S)

1. `world/Tick` (`src/main.rs`, the serve loop at `main.rs:3133-3136`, and the headless tick
   loops at `main.rs:3271`/`3286`/`3369`/`3503`). After the post-advance `vm.drain()` and
   before `flush_map_mutations`, look up `vm.world_proc("Tick")` and call it with `WORLD` as src.
   Save `vm.suspended` and restore it afterwards so the tick never waits. Evidence: the
   reference entry for `world_proc_Tick` says it runs "after sleeping procs and queued commands, just
   before map information is sent" and has `waitfor=0` built in. TG defines `/world/Tick`
   (`tgstation/code/game/world.dm:274`).
2. (Superseded: dd.exe ignores the return value, see the row above and
   `tests/live/client_new.py`.) `client/New` returning null (`main.rs:start_client`). When the call returns `Ok(v)` with
   `v.tag == 0` and `vm.suspended` is false (it didn't sleep), refuse the connection: remove
   `client_id` from `vm_clients`, push `Outbound::Disconnect { client: client_id }`, mark the
   slot `DELETED_CLASS` and return None. Evidence: `client_proc_New` in the reference (a null
   return disallows the connection), and `DoEventNewLink` in `interp/functions.c` (~28135).
3. `SetConfig`/`GetConfig` env set (`builtins.rs`, the `GetConfig`/`SetConfig` arm near line
   774). When `set == "env"`, SetConfig calls `std::env::set_var(name, value)` (or
   `remove_var` for null). GetConfig with a name returns `std::env::var(name)` as text, or null.
   Evidence: `world_proc_GetConfig` in the reference ("env: system environment variables
   (changes are not persistent)"), and TG's `SetConfig("env", "LUAU_PATH", ...)` in
   `code/controllers/subsystem/lua.dm:41`.
4. `world.timeofday` (`state.rs:realtimeofday`). Use `as_millis() % 86_400_000 / 100` so the
   value has decisecond resolution instead of whole seconds. Evidence: `world_var_timeofday`
   in the reference ("time (in 1/10 seconds) since 00:00:00 GMT today"), and RUNTIME-STATUS
   lists it as a known gap.
5. (Done: negative sleep now uses a separate tick-deadline backlog signal and zero-wakes on
   modern DMBs; see the row above.) `sleep` with a negative value (`execute.rs`, opcode 0x24).
   Read the raw value before clamping. Evidence: OPCODES.md 0x024 (-5 < n < 0 parks only when
   the server is behind, n <= -5 continues), `proc_sleep` in the reference (sleep(-1) "only
   sleeps the current procedure if other scheduled events have become backlogged"), and
   byond-re 0x101771f0.
6. A sleeper whose src was deleted (`scheduler.rs:resume_chain`). Before `self.exec` for frame
   `c`, if `c.f.src.tag == 0x29` and its slot is `DELETED_CLASS`, don't run it: set
   `value = Some(Val::null())`, `k += 1` and `continue`. Evidence: `proc_sleep` in the reference
   ("a sleeping procedure whose src object gets deleted will automatically terminate when
   execution returns to it").
7. `client/Topic` with no DM override (`main.rs:dispatch_topics`, lines 455-458). When
   `class_method(class, "Topic")` is None, call `vm.client_builtin("Topic", client, &[href,
   href_list, hsrc], &frame, 0)` with a standalone frame whose usr is the player, instead of
   `continue`. Evidence: `client_proc_Topic` in the reference ("Default action: Call the hsrc
   object's own Topic() proc").
8. `client/Topic` with no mob (`main.rs:dispatch_topics`, lines 449-452). Don't skip: call
   with `player = null` as usr. Evidence: `Client_CallTopic` (`interp/functions.c` ~27474)
   doesn't depend on the mob.
9. `_src_` aliases (`main.rs:topic_source_args`, lines 419-430). Delete the `_src_` block so
   hsrc comes only from a leading `[ref]` or `src=`. Evidence: `Client_CallTopic` resolves only
   those two; TG's own `/client/Topic` handles `_src_` (`code/modules/client/client_procs.dm`).
10. Client mouse built-ins (`client.rs:client_builtin`, the `"Click" | ...` arm at line 171).
    - Add `MouseEntered`, `MouseExited` and `MouseMove` to the same forwarding arm.
    - Add `MouseDrag`/`MouseDrop`: call `argv[0].<name>(argv[1..])`, where argv is
      `(src_object, over_object, src_location, over_location, src_control, over_control, params)`.
    - Add `MouseWheel`: call `argv[0].MouseWheel(argv[1..])`, where argv is
      `(object, delta_x, delta_y, location, control, params)`.

    Evidence: the reference for `client_proc_MouseDrag`, `MouseDrop`, `MouseWheel`,
    `MouseEntered` and the others ("Default action: call object.Proc(...)").
11. `client/Del` usr on disconnect (`client.rs:client_gone`, line 673). Pass `Val::null()` (or
    the client's mob) as usr instead of `object`. Evidence: usr is always a mob or null in DM.
    The kick path in the same file (`kick_client`, from a dd.exe oracle) runs `client/Del` with
    `usr == null`.
12. `del(client)` (`spatial.rs:delete_object`, line 281). For a client class, call
    `self.client_gone(v.data)` and then push `Outbound::Disconnect { client: v.data }`, instead
    of returning. Evidence: OPCODES.md 0x00c ("5 (client) sends a quit message and deallocates
    the link"), and `client_proc_Del` in the reference ("Called when the player disconnects").
13. `mob/Logout` default (`client.rs:client_builtin`, lines 270-274). Return `Ok(null)` without
    touching `mob.client`. Evidence: `mob_proc_Logout` in the reference ("Default action: None").
    The engine already clears `mob.client` before it calls Logout (`transfer_client`,
    `detach_client`).
14. Direction keys at the map edge and in containers (`client.rs:client_builtin`, the
    `"North" | ...` arm, plus `walk.rs:step_from_mob`).
    - Use the mob's own loc when it is a turf. Otherwise use null.
    - When the step would leave the map, use the current turf (clamped).
    - Always call `client.Move(target, dir)`.
    - In the `"Move"` arm, call `mob.Move(new_loc, dir)` even when `new_loc` is null.

    Evidence: `ClientStep` (`interp/functions.c:19385`) clamps to the map bounds and passes null
    for a mob not on a turf. `ClientMoveProc`/`MoveDir` (`functions.c:19357`, `19930`) always
    call `mob.Move`.
15. Slide return value (`movement.rs`, `TILE_PIXELS`). Read `world.icon_size` (its width, for
    the `"WxH"` form) instead of a constant 32. Evidence: the reference for
    `atom_movable_proc_Move` (a slide returns the pixels moved), and `Movable_Move`
    (`functions.c:20099`).

Not S yet (behaviour not pinned): `sleep(0)` in the same tick, the recursion limit value, and
the `OpenPort`/medal/score return values.

## Open questions (need a dd.exe probe or live capture)

- Does `sleep(0)` resume in the same tick (after other due events) or the next one? Probe: log
  `world.time` around `sleep(0)` and a same-tick `spawn(0)`.
- What is the recursion budget's starting value? Is the error text exactly "Maximum recursion
  level reached"? Does the whole chain unwind? Probe: a recursive counter under
  `try`/`catch` at each level.
- In what order do map atoms get `New()` (per z/y/x, turfs before contents?), relative to
  global initializers and `world/New`? Probe: append to a global list from turf, obj and
  area `New()` and from a global var initializer.
- Does a diagonal `Move` that fails fall back to its cardinal components, and in which order?
  Probe: a diagonal step with one cardinal blocked, tracing Enter and Bump.
- What search order does `mob/Login` use when it places a mob? Probe: a dense (1,1,1) and a
  dense row, logged in from a live client.
- What is usr in `client/Del` on a real disconnect? Does deleting a mob that has a client
  disconnect that client? Needs a live client (`tests/live`).
- What does `world.Profile(PROFILE_REFRESH, format="json")` return with the profiler off
  (null, or "[]")? Probe.
- Does `client/New` that sleeps still bind the mob, and what does the engine do with the value
  it returns later? Needs a live client.
- What does the wire subtype 7 drag/drop/wheel body look like? Needs a DreamSeeker capture.
