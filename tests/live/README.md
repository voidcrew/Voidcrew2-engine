# Live client smoke test

Connects a stock DreamSeeker to a small world served by dd.exe and by rustyond,
so the two can be compared by screenshot and by server log. The unit tests and
the differential suite never open a real client; this does.

**It never touches the user's session.** The client runs on a separate Windows
desktop that is never shown (`DesktopDriver.cs`): input is posted to its window
handles, screenshots come from the window itself (`PrintWindow`), and servers
start without console windows. There is no focus change, cursor movement,
visible window or screen capture, so it can run while someone is working, and
nothing they type can reach the test. `window_watch.ps1` proves it: run it
around a test and it reports any window that appears on the user's desktop.

`live.dme` is a walled 15x15 room: a red player mob (`world.mob`), three blue
boxes, a green NPC that wanders, and one verb (`Where`). It declares no
`/client`, so it also checks the built-in client path. `LIVE:` lines in the
server log record login, moves and the verb.

## Run (from the repo root, Bash)

```bash
python tests/live/make_dmi.py tests/live/live.dmi
"$BYOND_BIN/dm.exe" tests/live/live.dme          # or C:/Program Files (x86)/BYOND/bin

python -I tools/scripts/serve.py start --engine ours --dmb tests/live/live.dmb --port 26002 --build fast
python -I tools/scripts/serve.py start --engine dd   --dmb tests/live/live.dmb --port 26001

S="powershell.exe -NoProfile -ExecutionPolicy Bypass -File tests/live/seeker.ps1"
$S -Action start -Port 26002                        # waits for the port, then the window
$S -Action waitlog -Log "$TEMP/rustyond-serve/26002.err" -Pattern 'world burst sent'
$S -Action keys -Keys up,up,right                   # arrow keys (posted, no focus)
$S -Action text -Text Where                         # command bar + Enter
$S -Action waitlog -Log "$TEMP/rustyond-serve/26002.out" -Pattern 'where verb'
$S -Action shot -Out "$TEMP/live.png"               # PrintWindow capture; view it with an image viewer
$S -Action close                                    # closes the window and its process
$S -Action cleanup                                  # ends any DreamSeeker left on the test desktop

python -I tools/scripts/serve.py stop --all          # stops only servers serve.py started
```

`world burst sent` is rustyond's log line for "the client has the map now";
input sent before it can be lost. dd.exe has no such line, so against dd.exe
wait for `LIVE: login` and allow a moment.

`start` refuses to run while a DreamSeeker is open on the user's desktop: a new
instance might hand its connection to that one and show it there.

Each client gets its own WebView2 profile under `%TEMP%\rustyond-live-webview`
(`cleanup` deletes them). DreamSeeker's default profile is shared with the
BYOND pager, whose browser process runs on the user's desktop; a hidden client
that joins it gets no working browser controls, so every HTML pane (TG's Status
tab, chat, lobby) stays blank or on "Loading..." and no page sends a Topic.

An elevated test runner delegates client startup to the standard interactive Windows
shell. The client and its private WebView2 profile use the same hidden desktop. To
check browser execution, serve the compiled `browser_ready/browser_ready.dme`
fixture on loopback and run `check_browser.ps1 -Port <port> -WorldDirectory <directory containing the running DMB>`.
A fresh marker confirms that JavaScript on the page reached the game's Topic handler.

## Several clients, browser panes and captures

```bash
$S -Action start -Port 26002 -DevTools 9333         # prints the client's pid
$S -Action start -Port 26002 -DevTools 9334         # a second client, its own port
$S -Action keys -ClientPid <pid> -Keys up,right     # act on one of them
$S -Action shot -ClientPid <pid> -Out "$TEMP/b.png"

python -I tests/live/devtools.py list --port 9333                 # the client's pages
python -I tests/live/devtools.py console --port 9333 statbrowser  # console + network errors
python -I tests/live/devtools.py eval --port 9333 statbrowser "status_tab_parts"

# Wire capture: point the client at the relay instead of the server.
python -I tools/proxy/wire_relay.py 26012 26002 cap.txt          # cap.txt, cap.txt.2, ...
python -I tools/proxy/decode_capture.py cap.txt --hex 32
```

For TG, pass `-Title 'Station 13'` (from Git Bash a leading `/` in `-Title`
is rewritten into a path). Serve TG's Runtime Station for this
(`python tools/scripts/build_tg.py LOW_MEMORY`, then
`serve.py --dmb ../tgstation/tgstation.low_memory.dmb`) unless the check
needs the full station. A localhost client is a TG admin (`!localhost!` rank).

What to compare against dd.exe: the room and floor are drawn, the player is
red at 2,2 (the first turf it can enter), the boxes and the wandering NPC are
visible and the NPC moves, arrow keys move the player one tile with a `LIVE:
moved` line each, the `Where` verb is listed and answers. With two clients,
each sees the other's mob and its moves.

Keys are display-only: dd.exe certifies the BYOND account the pager is signed
in to through the hub, while rustyond decodes the same login record locally and
uses its account key for `client.key`/`client.ckey` without contacting BYOND.
Two clients signed in to the same account therefore still end one another;
guests and undecodable records get their own `Guest-<id>`.

Generated files (`live.dmi`, `live.dmb`, `live.rsc`, screenshots, logs) are not
committed.

## Vision and map follow

`python tools/scripts/machine_slot.py live -- python -I tests/live/check_vision.py`
runs `vision.dme` on dd.exe and rustyond behind the wire relay: login with TG's lobby
vision, a `Join` verb (sight 0, see_invisible 25), twelve steps east past the map
cache, and a `Wide` verb (SEE_BLACKNESS). It prints each engine's `0x0007` vision
fields, map refreshes (`0x0061`/`0x0014`/`0x0020`) and origin-only `0x0008`s, and
compares the four screenshots' map area. `--engines ours` reruns one side;
`--summarize cap.txt` decodes saved captures (under `logs/`).

## Map planes and offsets

The `client_new.py` fixture compares `/client/New` return values with DD. Run
`python tools/scripts/machine_slot.py live -- python -I tests/live/client_new.py --build release`.
Add `--seq` to exercise reconnects and sleeping constructors in one session.
Admission depends on the client's mob after construction, rather than the return value.
Case `g` (`clientnew_dup.dm`) checks that a second definition of the same proc is the one
called and that its `..()` reaches the first definition.

Generate `live.dmi` as above and compile `layers.dme` with Dream Maker.
From the repo root, run the hidden-client comparison:

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File tests/live/check_layers.ps1
```

The script saves DD and rustyond captures under `logs/` and fails when the map
region differs. The player has no icon of its own: it is drawn from a blue
underlay and small red and green overlays (plus a blue one added after login),
the way /tg/station builds a human. The blue box on plane 1 is shifted up 13 DM
pixels and the identical box on plane -1 is hidden by the floor. Two screen
objects sit at the bottom left: `1,1` is built from overlays (one added after
login) and `2,1` copies an overlaid obj's `appearance`. A build that drops
overlay lists for the own mob or screen objects shows an empty player tile and
an empty or bare-blue screen tile. An optional `-BaselineExe` captures an older
build.
