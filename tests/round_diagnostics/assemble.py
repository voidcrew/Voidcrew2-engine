"""Assemble a miniature world with the diagnostic branches from a Voidcrew checkout."""
import argparse
from pathlib import Path
import shutil


def procedure(source, signature):
    """A top-level DM proc has an unindented signature and indented body."""
    lines = source.splitlines()
    start = next(i for i, line in enumerate(lines) if line.startswith(signature + "("))
    end = start + 1
    while end < len(lines) and (not lines[end] or lines[end].startswith("\t")):
        end += 1
    return "\n".join(lines[start:end]).rstrip()


def section(source, first, after):
    start = source.index(first)
    return source[start:source.index(after, start)].rstrip()


def assemble(game, dest):
    def read(path):
        return (game / path).read_text(encoding="utf-8-sig")

    signals = read("code/datums/signals.dm")
    profiler = read("code/controllers/subsystem/profiler.dm")
    viewport = read("code/modules/client/verbs/ooc.dm")
    viewport_check = section(viewport, '\tif(!sizes["mapwindow.size"])', '\tvar/list/map_size =')
    ticker = read("code/controllers/subsystem/ticker.dm")
    ban = read("code/modules/admin/sql_ban_system.dm")
    tts = read("code/controllers/subsystem/tts.dm")
    log_holder = read("code/modules/logging/log_holder.dm")
    hud = read("code/_onclick/hud/screentip.dm")
    ship = read("voidcrew/edits/ship_silicon.dm")
    ship_slots = read("voidcrew/mapping/shuttles/_shuttle.dm")
    bogatyr_crew = read("voidcrew/mapping/ship_crew/bogatyr.dm")
    bogatyr_modules = read("voidcrew/modules/ship_upgrades/workshop/bogatyr.dm")
    lab = section(bogatyr_modules, "/datum/ship_upgrade_module/workshop_bogatyr_microbiological_lab\n",
                  "\tpart_cost =")
    lab_row = next(line for line in lab.splitlines() if line.startswith("\tjob_slots_add ="))
    parts = [
        Path(__file__).with_name("fixture.dm").read_text(encoding="utf-8"),
        read("code/__DEFINES/stack_trace.dm"),
        read("code/__HELPERS/stack_trace.dm"),
        *(procedure(signals, "/datum/proc/" + name)
          for name in ("RegisterSignal", "RegisterSignals", "_SendSignal")),
        procedure(hud, "/atom/movable/screen/screentip/Initialize"),
        procedure(ship, "/proc/ship_job_definition_error"),
        section(bogatyr_crew, "/datum/outfit/job/workshop_bogatyr_job_2\n", "\tname ="),
        "/datum/ship_upgrade_module/workshop_bogatyr_microbiological_lab\n" + lab_row,
        procedure(read("code/__HELPERS/text.dm"), "/proc/trim"),
        "/proc/check_ship_rows(list/job_slot_definitions)\n"
        + section(ship_slots, "\tfor(var/list/job_definition as anything in job_slot_definitions)\n\t\t// Skip",
                  "\t\tvar/datum/outfit/job/job_outfit") + '\n\t\ttrace("valid ship row")',
        "/proc/last_music()\n" + section(ticker, "\tvar/list/old_login_lines =", "\tvar/list/old_login_parts")
        + '\n\ttrace("music [old_login_music]")',
        procedure(read("code/game/world.dm"), "/world/Profile"),
        "/proc/read_profiles()\n"
        + section(profiler, "\tvar/current_profile_data =", "\tfetch_cost =") + "\n"
        + section(profiler, "\tif(!length(current_profile_data))", "\tvar/prof_file =") + "\n"
        + section(profiler, "\tif(!length(current_sendmaps_data))", "\tvar/sendmaps_file ="),
        "/proc/check_ban_key(player_key)\n"
        + section(ban, "\tif(!player_key)", "\t// Convert to ckey"),
        "/proc/check_tts_response(datum/response/response)\n"
        + section(tts, "\tif(response.errored || response.status_code != 200)", "\tavailable_speakers ="),
        procedure(log_holder, "/datum/log_holder/proc/recursive_jsonify"),
        "/proc/empty_viewport_reply()\n\tvar/list/sizes = params2list(\"\")\n" + viewport_check,
        "/client/proc/viewport_reply()\n"
        + section(viewport, "\tvar/list/sizes = params2list(winget(src", "\tvar/list/map_size =")
        + '\n\ttrace("viewport controls [!!sizes[\"mainwindow.split.size\"]] [!!sizes[\"mapwindow.size\"]]")',
        read("code/__DEFINES/overlays.dm"),
        "/obj/proc/check_overlays()\n\tVALIDATE_OVERLAY_LIMIT(src)",
    ]
    dest.parent.mkdir(parents=True, exist_ok=True)
    icon = Path("icons/testing/greyscale_error.dmi")
    (dest.parent / icon.parent).mkdir(parents=True, exist_ok=True)
    shutil.copyfile(game / icon, dest.parent / icon)
    dest.write_text("\n\n".join(parts) + "\n", encoding="utf-8")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("game", type=Path)
    parser.add_argument("dme", type=Path)
    args = parser.parse_args()
    assemble(args.game, args.dme)
