"""Stage the sensing probe with the shipping Voidcrew wrappers and nearest targeting behavior.

Usage: python game_probe.py GAME_CHECKOUT SCRATCH_DIRECTORY
Compile SCRATCH_DIRECTORY/level_sense.dme, then run it with --jobs 0, 1 and 8.
"""
from pathlib import Path
import sys


def definition(source, name):
    lines = source.read_text(encoding="utf-8-sig").splitlines()
    start = next(i for i, line in enumerate(lines) if line.startswith(name + "("))
    end = start + 1
    while end < len(lines) and (not lines[end].strip() or lines[end].startswith(("\t", " "))):
        end += 1
    return "\n".join(lines[start:end])


def stage(game, output):
    fixture = """
#define GAME_SENSE 1
#define RD_CALL(name) call_ext("rustdream", "byond:" + name)
#define CONFIG_GET(entry) 1
#define PROBE_SCAN(center, radius) rd_target_hearers(radius, center)
#define PROBE_CLOSEST(center, items) nearest_behavior(center, items)
/datum/config_entry/number
    var/default
    var/min_val
    var/max_val
/datum/ai_controller/var/atom/pawn
/datum/controller/subsystem/proc/OnConfigLoad()
    return
var/global/datum/controller/subsystem/processing/ai_behaviors/SSai_behaviors = new
/proc/rd_has(system)
    var/list/caps = RD_CALL("rd_caps")()
    return !!caps[system]
/proc/get_turf(atom/value)
    return isturf(value) ? value : value?.loc
/proc/nearest_behavior(turf/center, list/candidates)
    var/datum/ai_controller/controller = new
    controller.pawn = center
    var/datum/ai_behavior/find_potential_targets/nearest/behavior = new
    return behavior.pick_final_target(controller, candidates)
/datum/ai_behavior/proc/pick_final_target(datum/ai_controller/controller, list/candidates)
    return
"""
    parts = [
        fixture,
        definition(game / "code/__HELPERS/atoms.dm", "/proc/get_closest_atom"),
        (game / "voidcrew/modules/rustdream/level_sense.dm").read_text(encoding="utf-8-sig"),
        (game / "code/datums/ai/basic_mobs/basic_ai_behaviors/nearest_targeting.dm").read_text(encoding="utf-8-sig"),
        Path(__file__).with_name("level_sense.dme").read_text(encoding="utf-8"),
    ]
    output.mkdir(parents=True, exist_ok=True)
    target = output / "level_sense.dme"
    target.write_text("\n".join(parts), encoding="utf-8")
    return target


if __name__ == "__main__":
    print(stage(Path(sys.argv[1]), Path(sys.argv[2])))
