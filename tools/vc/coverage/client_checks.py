"""Smallest DreamSeeker client checks for client-only / opaque-passthrough rows."""
import re


COMMAND_CHECKS = {
    ".winset": "DreamSeeker: trigger a skin `.winset` command (e.g. Say/Me/OOC button) and confirm the target control property updates locally.",
    ".output": "DreamSeeker: invoke `Byond.command('.output statbrowser:set_theme ...')` from tgui-panel and confirm statbrowser receives the JS call.",
    ".options": "DreamSeeker: run `winset(client, null, \"command=.options\")` and confirm the Options & Messages dialog opens.",
    ".screenshot": "DreamSeeker: trigger File -> Screenshot (`.screenshot` / `.screenshot auto`) and confirm DreamSeeker writes a screenshot of the map control.",
    ".configure": "DreamSeeker: run `winset(client, null, \"command=\\\".configure graphics-hwmode on\\\"\")` and confirm DreamSeeker toggles hardware mode.",
    ".auto": "DreamSeeker: press the screenshot keybinding (`winset(user, null, \"command=.auto\")`) and compare client reaction against stock DD.",
    ".quit": "DreamSeeker: trigger `.quit`, confirm server replies S2C_QUIT(0) and DreamSeeker exits cleanly without hang.",
    ".reconnect": "DreamSeeker: trigger `.reconnect`, confirm client re-opens a second session and completes winget + chat usability.",
}

BROWSER_API_CHECKS = {
    "winset": "DreamSeeker: call `Byond.winset(windowId, { 'is-visible': true })` inside a browser control and verify the skin window mutates locally.",
    "winget": "DreamSeeker: call `await Byond.winget(windowId, 'pos')` inside a browser control and verify the callback receives the window coordinates.",
}


def smallest_check(row):
    """Return the smallest concrete DreamSeeker check that settles this row."""
    cat = row.category
    label = row.label

    if cat == "client command":
        leaf = label.rsplit("/", 1)[-1].lower()
        if leaf in COMMAND_CHECKS:
            return COMMAND_CHECKS[leaf]
        return f"DreamSeeker: run client command `{leaf}` from input/skin and compare local client effect against stock DD."

    if cat == "browser API":
        leaf = label.rsplit("/", 1)[-1].removeprefix("Byond.").lower()
        if leaf in BROWSER_API_CHECKS:
            return BROWSER_API_CHECKS[leaf]
        return f"DreamSeeker: call `{label}` inside a browser control and confirm the client bridge returns the expected result."

    if cat == "skin parameter":
        param = label.rsplit("/", 1)[-1]
        if param in ("on-close", "on-show", "on-hide", "on-focus", "on-blur", "on-size", "on-change", "on-status", "on-tab"):
            return f"DreamSeeker: trigger the UI event for `{param}` on a game skin control and confirm the bound command fires."
        if param in ("command", "saved-params", "macro", "menu", "parent", "left", "right", "splitter"):
            return f"DreamSeeker: load game skin and exercise `{param}` (via skin control or winset/winget) against stock DD."
        return f"DreamSeeker: load game skin, inspect/change `{param}` via winset/winget or UI interaction, and confirm presentation matches stock DD."

    if cat == "skin control type":
        ctype = label.rsplit("/", 1)[-1]
        return f"DreamSeeker: open a game skin control of type `{ctype}` and verify rendering, layout, and input match stock DD."

    if cat == "skin group":
        return f"DreamSeeker: open/activate `{label}` from the delivered skin.dmf and verify DreamSeeker builds its children without skin errors."

    if cat == "skin element":
        return f"DreamSeeker: connect with the game skin, display `{label}`, and verify it renders and responds to interaction matching stock DD."

    if cat == "skin macro":
        key = label.split(" / ", 1)[-1]
        return f"DreamSeeker: press/release macro `{key}` in the game window and confirm the bound command executes matching stock DD."

    if cat == "skin command form":
        short = label[:90]
        return f"DreamSeeker: activate the skin menu/button/macro carrying `{short}` and confirm the client or server effect matches stock DD."

    if cat == "interface call form":
        return _call_form_check(row.id, label)

    if row.client == "yes":
        return f"DreamSeeker: exercise `{label}` in a minimal live fixture against stock DD and verify client-visible state."
    return ""


def _call_form_check(row_id, label):
    parts = row_id.split("/")
    channel = parts[0].removeprefix("call:") if parts else ""
    api = parts[1] if len(parts) > 1 else ""
    m = re.match(r"^(?:dm|browser)\s+\w+\((.*)\)$", label)
    arg_text = (m[1] if m else label)[:100]

    if channel == "browser":
        if api == "winset":
            return f"DreamSeeker: execute browser `Byond.winset({arg_text})` inside TGUI and verify the target skin control updates."
        if api == "winget":
            return f"DreamSeeker: execute browser `Byond.winget({arg_text})` inside TGUI and verify the JS callback receives live skin values."
        if api == "command":
            return f"DreamSeeker: execute browser `Byond.command({arg_text})` inside TGUI and verify the target command/verb runs."

    if api == "winset":
        return f"DreamSeeker: trigger DM `winset({arg_text})` and verify the target skin property or command effect in the client."
    if api == "winget":
        return f"DreamSeeker: trigger DM `winget({arg_text})` and verify the server receives the live client property string."
    if api == "winexists":
        return f"DreamSeeker: trigger DM `winexists({arg_text})` with the window both open and closed and verify true/false reply."
    if api == "winshow":
        return f"DreamSeeker: trigger DM `winshow({arg_text})` during login and active play and verify the window shows/hides."
    if api == "winclone":
        return f"DreamSeeker: trigger DM `winclone({arg_text})` and verify DreamSeeker creates an independent cloned popup window."
    if api == "browse":
        if arg_text.startswith("null"):
            return f"DreamSeeker: open the target browser window then call `browse({arg_text})` and confirm the window closes."
        return f"DreamSeeker: trigger DM `browse({arg_text})` and confirm the HTML/resource renders inside the named browser window."
    if api == "browse_rsc":
        return f"DreamSeeker: trigger DM `browse_rsc({arg_text})` then reference the cached filename in HTML and verify the asset loads."
    if api == "output":
        return f"DreamSeeker: trigger DM `output({arg_text})` and verify the text or JS callback updates the target control."
    if api == "link":
        return f"DreamSeeker: trigger DM `link({arg_text})` and confirm DreamSeeker opens or redirects to the URL."
    if api in ("ftp", "run"):
        return f"DreamSeeker: trigger DM `{api}({arg_text})` and confirm DreamSeeker downloads/opens the offered file."
    return f"DreamSeeker: exercise `{label[:100]}` live against stock DD and confirm client presentation matches."
