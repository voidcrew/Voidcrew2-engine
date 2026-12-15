# Voidcrew 2 engine

A server for BYOND games written in Rust. It loads a compiled DM world (`.dmb` and `.rsc`),
runs its code, and talks to the normal BYOND client, so players connect with DreamSeeker
as usual. It replaces Dream Daemon; the DM compiler and the client are still BYOND's.

It was built to run [Voidcrew 2](https://github.com/voidcrew/Voidcrew2), a
Space Station 13 game where crews fly ships and land on generated planets. The aim was a
server without Dream Daemon's limits: 64-bit memory, and heavy work such as building a
planet done on other threads while the round keeps ticking.

This is a fork of [RustDream](https://github.com/RandomDudeFromTheRim/RustDream), taken at
commit `16ff6a5c` on 1 December 2026, with about 1,150 commits on top. Its original README is
kept as [docs/UPSTREAM-README.md](docs/UPSTREAM-README.md).

**Development stopped in December 2026.** The repository is an archive. Fork it and do what
you like with it; nobody is answering issues.

## Quick start with Voidcrew 2

The game repository has a script that fetches this engine at the commit it was tested with,
builds both, and starts a server. You don't need to clone this repository yourself.

```
git clone https://github.com/voidcrew/Voidcrew2.git
cd Voidcrew2
python tools/voidcrew2/vc2.py setup
python tools/voidcrew2/vc2.py start
```

Then open `byond://127.0.0.1:25567` in the BYOND client. The game's README has the details.

## Build and run it by hand

You need Windows, a Rust toolchain and, for compiling worlds, BYOND 516.

```
cargo build --release
```

The server is `target\release\byond-dmb.exe`. Start a compiled world with the launcher, which
runs it without a window, keeps a pid file and writes logs to `%TEMP%\rustyond-serve\<port>.out`
and `.err`:

```
python tools/scripts/serve.py start --engine ours --dmb C:\path\to\world.dmb --port 25567 --max-sec 0 -- -trusted
python tools/scripts/serve.py status
python tools/scripts/serve.py stop --port 25567
```

- `--max-sec 0` keeps it up until you stop it. Without it the launcher stops the server after 15 minutes.
- The server listens on `127.0.0.1` unless you pass `--bind-address`.
- Native libraries a world calls must be 64-bit. For /tg/ code that means `rust_g64.dll` from the
  [rust-g releases](https://github.com/tgstation/rust-g/releases) beside the `.dmb`.
- Voidcrew 2 needs the environment variable `RUSTYOND_BRIDGE=1`, which lets the game hand planet
  work to the engine. The game's script sets it.

## What it does

- Runs DM bytecode: objects, lists, procs, sleeping and spawned procs, runtime errors, savefiles,
  regexes, JSON, icons and DMI files, appearances, overlays, filters and animations.
- Loads maps, and adds and removes whole map levels while the round runs.
- Serves stock DreamSeeker clients: map and HUD updates, input, verbs, sounds, browser windows
  and resource download.
- Builds and removes Voidcrew 2's planets off the main thread: terrain, plants, animals, ruins,
  lighting and air.
- Carries its own test tools: a differential suite that compares single behaviours with real
  Dream Daemon, a headless load client that plays many players at once, and profilers.

## How far it got

Measured in December 2026 on a 32-core server with 60 simulated players walking around, using
Voidcrew 2's `main`:

| | |
|---|---|
| A 510x510x3 planet ready to land on | 9.6 s |
| Two such planets requested together | 16.7 s |
| Three together | 26.0 s |
| Removing one again | about 35 s, spread over ticks |
| Longest tick while loading or unloading | under 100 ms |
| Rust tests | 1,130 pass |
| Differential suite against Dream Daemon 516 | 3,282 cases: 3,189 match, 26 known differences, the rest have no usable Dream Daemon result |

The game's own checks at that point: 116 selected unit tests pass, and a 20-minute round with 20
connected clients completes.

## What is not done

Read this before planning anything on top of it.

- **Sign-in.** Players arrive as guests. The engine does not talk to BYOND's hub, so it cannot tell
  who a client is. `src/net/door.rs` and `tools/door` hold a front door used in the project's own
  playtests; it is not packaged or documented.
- **No real crowd has played on it.** The 60 players were simulated. Real clients were one or two
  people at a time.
- **No long round.** The longest runs were 20 to 60 minutes, so memory growth over hours is unknown.
- **Most of the game is unproven.** Only 116 of the game's unit tests are run here, and the
  differential suite covers single behaviours, not whole features.
- **Not hardened.** Nobody has reviewed the network code against a client that sends bad data on
  purpose. Don't put it on the open internet as it is.
- **No hosting tools.** It has never run under tgstation-server, and it was not tested against a
  real SQL database.
- **Windows only** in practice. The tools assume it.
- [docs/PARITY-GAPS.md](docs/PARITY-GAPS.md), [docs/RUNTIME-STATUS.md](docs/RUNTIME-STATUS.md) and
  [docs/NETWORK-TODO.md](docs/NETWORK-TODO.md) list known differences from Dream Daemon. Parts of
  them date from before the fork.

## Turning parts off

Newer fast paths can be switched off one by one, which is the quickest way to find out whether
one of them causes a problem. Set `RUSTDREAM_DISABLE` to a comma-separated list before starting.
Engine-side names include `serve_between_ticks`, `value_gc_spare_time`, `icon_recolor_cache`,
`split_handle_index`, `signals`, `screen_edit_in_place` and `cleanup_list_index` (on `staging`).
The game reads the same variable for its own switches; search both repositories for
`RUSTDREAM_DISABLE` to find them all.

Other settings are environment variables that start with `RUSTYOND_`. Search `src/` for the name
you need; [docs/PERFORMANCE.md](docs/PERFORMANCE.md), [docs/PROFILER.md](docs/PROFILER.md) and
[docs/DEBUGGING.md](docs/DEBUGGING.md) describe the common ones.

## Tests

```
cargo test --release
powershell -NoProfile -ExecutionPolicy Bypass -File tests\probes_diff\run_diff.ps1 -Build release
```

The first needs nothing else. The second compares with real Dream Daemon and needs BYOND 516
installed in `C:\Program Files (x86)\BYOND\bin` or in the folder named by `BYOND_BIN`.
[docs/TESTING.md](docs/TESTING.md) has the rest. Some scripts under `tools/vc/` mention tools
that were private to the project and are not included.

## Branches

- `main`: the last version that passed every check, together with Voidcrew 2's `main`.
- `staging`: `main` plus a rewrite of the index used when map levels are removed. It was measured
  (planet removal about 4 s faster) but did not go through the full checks. It pairs with
  Voidcrew 2's `staging`.

## Where things are

| Path | What |
|---|---|
| `src/runtime/` | The DM virtual machine: values, lists, procs, built-in procs, garbage collection |
| `src/engine/` | Maps and levels, planet building and removal, lighting, signals |
| `src/net/` | The client protocol and the server loop |
| `tests/probes_diff/` | Differential cases, each a small DM world |
| `tools/scripts/` | Launcher, profilers and report scripts |
| `tools/load_client/` | The headless load client |
| `docs/` | Formats, protocol notes, status and testing |

## Licence and credit

RustDream is the work of its authors and was published without a licence. The changes made for
Voidcrew 2 are under the MIT licence. [LICENSE.md](LICENSE.md) says exactly what that covers.
