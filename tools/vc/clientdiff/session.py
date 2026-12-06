"""The scripted play session `client_diff.py` plays on stock DreamDaemon and on the engine.

One player. Every line is a load client script line (`byond-dmb load-client --help`). The game side is
Voidcrew's bench course `voidcrew/modules/rustdream_bench/session_course.dm`: a step is asked for with the topic
`?rdsession=<step>` and answered with the mark `<step>`, which `wait-mark` waits for, so the same script runs
at the pace each server allows.

`mark NAME` starts a phase. The comparison counts and times messages per phase. A phase whose name ends in
`_wait` lasts as long as the server needs (a survey, a landing): only its content and its rates are compared,
never its counts. Every other phase is a fixed list of actions and waits.
"""

REPEAT_HZ = 30.0       # Windows key repeat rate
REPEAT_DELAY = 0.25    # and the delay before the first repeat


def hold(key, seconds):
    """A key held down for `seconds` the way Windows repeats it: one press, a pause, then presses at 30 Hz."""
    lines = [f"keydown {key}", f"idle {REPEAT_DELAY}"]
    for _ in range(max(1, int((seconds - REPEAT_DELAY) * REPEAT_HZ))):
        lines += [f"keydown {key}", f"idle {1 / REPEAT_HZ:.3f}"]
    return lines + [f"keyup {key}"]


def step(name, limit=60):
    return [f"topic ?rdsession={name}", f"wait-mark {name} {limit}"]


def walk_square():
    lines = []
    for direction in ("east", "west", "west", "east", "north", "south", "south", "north"):
        lines += [f"walk {direction}", "idle 0.5"]
    return lines


def modifier(name, key):
    """A modifier held alone, then held while walking east and west with key repeat."""
    lines = [f"mark {name}_hold", *hold(key, 2.0), "idle 1"]
    lines += [f"mark {name}_walk", f"keydown {key}", "idle 0.1", *hold("D", 1.0), *hold("A", 1.0), f"keyup {key}", "idle 1"]
    return lines + step("spot") + ["idle 1"]


CLOSE_WINDOW = "topic ?tgui=1&window_id={window}&type=close"


def script():
    s = ["wait-mark lobby 300"]
    s += ["mark lobby", "idle 6"]
    s += ["mark join_wait", *step("join", 180)]
    # the HUD arrives and the tutorial checklist opens by itself four seconds after a latejoin
    s += ["mark joined", "idle 8"]
    # what the stat panel's page asks for once it has loaded
    s += ["mark statpanel", "topic ?tgui=1&window_id=statbrowser&type=Update-Verbs",
          "topic ?tgui=1&window_id=statbrowser&type=Set-Tab&payload=%7B%22tab%22%3A%22Status%22%7D", "idle 4"]
    s += ["mark idle", "idle 10"]
    s += ["mark walk", *walk_square()]
    s += ["mark turn"]
    for direction in ("north", "east", "south", "west", "south"):
        s += [f"turn {direction}", "idle 0.5"]
    s += ["mark walk_keys", *hold("D", 1.0), *hold("A", 1.0), "idle 1", *step("spot"), "idle 1"]
    s += modifier("shift", "Shift") + modifier("ctrl", "Ctrl") + modifier("alt", "Alt")
    s += ["mark click_map", "click 1 0", "idle 1", "click 0 1 right", "idle 1", "click 1 0 middle", "idle 1",
          "click 1 0 shift", "idle 2", "click 0 -1 ctrl", "idle 1", "click 1 0 alt", "idle 2"]
    s += ["mark item", *step("item"), "idle 2"]
    s += ["mark examine", "click-object left+shift wrench", "idle 3"]
    s += ["mark effects", *step("effects"), "idle 4"]
    s += ["mark pickup", "click-object left wrench", "idle 2"]
    s += ["mark drop", "click-screen 16 16 drop", "idle 2"]
    s += ["mark hud", "click-screen 16 16 toggle combat mode", "idle 1", "click-screen 16 16 toggle combat mode", "idle 1",
          "click-screen 16 16 resist", "idle 1"]
    s += ["mark window_checklist", "open", "idle 3", "close", "idle 2"]
    s += ["mark window_language", "click-screen 16 16 language menu", "idle 3", CLOSE_WINDOW, "idle 2"]
    s += ["mark window_crafting", "click-screen 16 16 crafting menu", "idle 5", CLOSE_WINDOW, "idle 2"]
    s += ["mark speak", "speak Hello from the session script", "idle 4"]
    # the flight: the player stands at the helm with its window open from the survey to the landing
    s += ["mark helm", *step("helm"), "idle 1", "click-object left helm control console", "idle 4"]
    s += ["mark chart", *step("chart"), "idle 10"]
    s += ["mark chart_wait", "wait-mark charted 420"]
    s += ["mark charted", "idle 5"]
    s += ["mark approach", *step("approach"), "idle 8"]
    s += ["mark landing_wait", *step("land"), "wait-mark landed 240"]
    s += ["mark landed", "idle 10"]
    s += ["mark helm_close", CLOSE_WINDOW, "idle 2"]
    s += ["mark planet_walk", *step("ground"), "idle 3", *walk_square(), "click 1 0", "idle 1", "click 1 0 shift", "idle 2"]
    s += ["mark planet_keys", *hold("D", 1.0), *hold("A", 1.0), "idle 2"]
    s += ["mark aboard", *step("spot"), "idle 3"]
    s += ["mark takeoff_wait", *step("takeoff"), "wait-mark aloft 240"]
    s += ["mark aloft", "idle 8"]
    s += ["mark away", *step("away"), "idle 5"]
    # quit and return: the same guest connects again and is put back in its body
    s += ["mark quit", "reconnect 3"]
    s += ["wait-mark returned 180", "mark returned", "idle 10"]
    s += ["mark return_walk", "walk east", "idle 0.5", "walk west", "idle 0.5", "speak Back again", "idle 4"]
    # replace a live link while still aboard the ship: a second connection with the same guest takes over
    s += ["mark replace", "replace"]
    s += ["wait-mark returned 180", "mark replaced", "idle 10"]
    s += ["mark replace_walk", "walk east", "idle 0.5", "walk west", "idle 0.5", "speak Replaced link", "idle 4"]
    s += ["mark end", *step("end"), "idle 60", "stop"]
    return s


# How each phase of the script is compared.
#   walking   the player moves a tile at a time or with a held key: rates are compared as "walking"
#   keys      a key is held with repeat and the player stands still
#   idle      nothing is asked of the server
RATE_PHASES = {
    "walking": ("walk", "walk_keys", "planet_walk", "planet_keys", "shift_walk", "ctrl_walk", "alt_walk"),
    "keys": ("shift_hold", "ctrl_hold", "alt_hold"),
    "idle": ("idle", "lobby", "charted", "aloft", "returned", "replaced"),
}


def variable(phase):
    """A phase that lasts as long as the server needs, or that starts before the script can mark it."""
    return phase.endswith("_wait") or phase in ("login", "relogin", "replace_login", "quit", "replace", "end")


if __name__ == "__main__":
    print("\n".join(script()))
