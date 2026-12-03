// Real bridge entry points on a small, two-plane world.
#define BANK /turf/open/misc/asteroid/basalt
#define WALL /turf/closed/mineral/random/snow
/turf
    var/planetary_atmos
    var/blocks_air
    var/can_atmos_pass = -1
    var/list/atmos_adjacent_turfs
    var/base_icon_state
    var/directional_opacity
/turf/open
    plane = -6
/turf/closed
    density = 1
    opacity = 1
    plane = -4
/turf/closed/mineral
    base_icon_state = "smoothrocks"
/area
    var/list/lighting_effects
/datum/controller
    var/list/z_level_to_stack
    var/list/z_level_to_plane_offset
/obj/fixture/New()
    ..()
/turf/template_noop
/area/template_noop

/proc/native_start()
    var/list/s = recipe()
    placement_setup(s)
    world.maxz = 2
    SSmapping.z_level_to_stack = list(list(2,1),list(2,1))
    SSmapping.z_level_to_plane_offset = list(1,0)
    var/mutable_appearance/glow = new
    glow.plane = -90
    cave.lighting_effects = list(glow,glow)
    surface.static_lighting = TRUE
    var/gas = "O2=20"
    var/datum/shared = new /datum/gas_mixture/immutable/planetary/shared_turf
    GLOB.planetary_shared_turf_air[gas] = shared
    SSair.planetary[gas] = new /datum/gas_mixture/immutable/planetary
    var/bank = RD("rd_image_define")(BANK,list("version"=3,"flags_1"=32,"baseturfs"=BANK,"air"=shared,"initial_gas_mix"=gas,"planetary_atmos"=1,"icon_state"="basalt2"))
    var/mutable_appearance/rock = new
    rock.icon = 'icons/turf/mining.dmi'
    rock.icon_state = "rock"
    rock.layer = FLOAT_LAYER
    rock.plane = -5
    rock.appearance_flags = RESET_TRANSFORM
    var/wall = RD("rd_image_define")(WALL,list("version"=3,"flags_1"=8224,"baseturfs"=WALL,"directional_opacity"=15,"wall_overlay"=rock))
    RD("rd_var_bind")(list(list(/turf,"atmos_adjacent_turfs","tile","val")))
    for(var/list/b in s["biomes"])
        b["open"] = list(BANK=1)
        b["closed"] = list(WALL=1)
    var/list/classes = list()
    classes[BANK] = list("gas"=gas,"icon_variants"=list(list(bank,"basalt2")))
    classes[WALL] = list("dense"=1,"opaque"=1,"image"=wall,"mineral_amount"=5,"mineral_floor"=BANK,"base_icon_state"="smoothrocks","smoothing_flags"=9,"smoothing_groups"=list(3),"can_smooth_with"=list(3))
    s["tile_classes"] = classes
    s -= "rivers"
    var/list/walls = s["ore"]["walls"]
    walls[WALL] = walls[/turf/rock]
    walls -= /turf/rock
    var/recipe_id = RD("rd_planet_define")(s)
    job = RD("rd_planet_submit")(recipe_id,list("seed"=41,"width"=23,"height"=17,"band"=2,"deadline"=null,"levels"=1))
    await_plan()
    return "started"

/proc/native_finish()
    if(!waited) return "pending"
    var/list/caps = RD("rd_caps")()
    if(caps["level"] < 3 || !caps["level_stack"] || !caps["level_air"] || !caps["level_commit_bands"]) return "done: caps"
    var/turf/base_tile = locate(2,3,1)
    var/base_class = base_tile.type
    var/area/base_area = base_tile.loc
    var/list/reference = RD("rd_level_commit")(job,1,1,2,3,list(surface,cave))
    var/digest = RD("rd_world_hash")(1,2,3,23,17)
    var/reset = RD("rd_level_release_begin")(1,2,3,23,17,base_class,base_area)
    var/list/progress
    do
        progress = RD("rd_level_band")(reset,4)
    while(!progress["done"])
    var/list/released = RD("rd_level_finish")(reset)
    if(released["tiles"] != 391) return "done: partial release"
    var/handle = RD("rd_level_commit_begin")(job,1,1,2,3,list(surface,cave),base_class,base_area)
    do
        progress = RD("rd_level_band")(handle,2,2000)
        if(length(progress["conflicts"])) return "done: spurious conflicts"
        var/datum/gap = new // Creation serials can advance independently of band progress.
        del(gap)
    while(!progress["done"])
    var/list/r = RD("rd_level_finish")(handle)
    if(RD("rd_world_hash")(1,2,3,23,17) != digest) return "done: banded world differs"
    for(var/key in reference)
        if(key == "ms" || key == "convert_ms") continue
        if(!islist(reference[key]))
            if(reference[key] != r[key]) return "done: receipt [key]"
            continue
        var/list/expected = reference[key]
        var/list/actual = r[key]
        if(length(expected) != length(actual)) return "done: receipt [key] count"
        for(var/i in 1 to length(expected))
            if(expected[i] != actual[i]) return "done: receipt [key] order"
            if(key == "area_tiles" && expected[expected[i]] != actual[actual[i]]) return "done: area count"
    var/list/lighting = r["lighting_tiles"]
    var/list/eager = r["eager_tiles"]
    if(length(eager) != r["eager"] || length(eager) + length(lighting) != 391) return "done: counts [r["eager"]] [length(lighting)]"
    for(var/turf/T in eager)
        if(T.type != WALL || (T.x>2 && T.x<24 && T.y>3 && T.y<19) || (T in lighting)) return "done: perimeter wall"
    var/floors = 0
    var/rocks = 0
    var/ores = 0
    var/turf/inside
    var/previous_offset = -1
    for(var/turf/T in lighting)
        var/offset = (T.y-3)*23 + T.x-2
        if(offset <= previous_offset) return "done: order"
        previous_offset = offset
        if(T.type == BANK)
            floors++
            if(T.icon_state != "basalt2" || T.plane != -106 || !T.planetary_atmos || !(T in r["source_tiles"])) return "done: bank"
            if(T.x>2 && T.x<24 && T.y>3 && T.y<19 && length(T.atmos_adjacent_turfs)) inside = T
        else
            rocks++
            if(T.mineralType)
                if(T.mineralAmt < 1 || T.scan_state != "iron") return "done: ore fields"
                ores++
            if(T.type != WALL || T.plane != -104 || T.directional_opacity != 15 || T.icon_state != "smoothrocks-[T.smoothing_junction]" || !length(T.overlays) || T.overlays[1]:plane != -105 || T.turf_type != BANK || length(T.atmos_adjacent_turfs)) return "done: rock [T.type] [T.plane] [T.icon_state]"
        if(T.loc == cave && (T.luminosity!=1 || T.overlays[length(T.overlays)]:plane != -90)) return "done: cave overlay"
    if(!inside || !rocks || !ores || floors != length(r["source_tiles"]) || length(r["eager_masks"]) != r["eager"]) return "done: coverage [floors] [rocks] [ores]"
    var/turf/neighbor = inside.atmos_adjacent_turfs[1]
    inside.atmos_adjacent_turfs = null
    var/list/rejected = RD("rd_level_finish_air")(job,1,1,2,3,list(inside))
    if(length(rejected) || !inside.atmos_adjacent_turfs[neighbor] || !neighbor.atmos_adjacent_turfs[inside] || inside.atmos_adjacent_turfs == neighbor.atmos_adjacent_turfs) return "done: air repair"
    rejected = RD("rd_level_finish_air")(job,1,1,3,3,list(inside))
    if(length(rejected)!=1 || rejected[1]!=inside) return "done: stale placement"
    var/datum/old_air = neighbor.air
    neighbor.air = new /datum/gas_mixture/immutable/planetary/shared_turf
    rejected = RD("rd_level_finish_air")(job,1,1,2,3,list(inside))
    if(length(rejected)!=1 || rejected[1]!=inside) return "done: changed neighbor gas"
    neighbor.air = old_air
    var/old_plane = inside.plane
    inside.plane = -6
    rejected = RD("rd_level_finish_air")(job,1,1,2,3,list(inside))
    if(length(rejected)!=1 || rejected[1]!=inside) return "done: changed plane"
    inside.plane = old_plane
    var/obj/blocker = new(inside)
    rejected = RD("rd_level_finish_air")(job,1,1,2,3,list(inside))
    if(length(rejected)!=1 || rejected[1]!=inside) return "done: occupied"
    del(blocker)
    var/turf/stale = lighting[1]
    RD("rd_level_release")(1,stale.x,stale.y,1,1,/turf/base,surface)
    var/list/batch = RD("rd_planet_take")(job,"lighting",2)
    if(length(batch)!=1 || batch[1]!=lighting[2]) return "done: stale light"
    rejected = RD("rd_level_finish_air")(job,1,1,2,3,list(stale))
    if(length(rejected)!=1) return "done: stale air"
    var/list/footprint = RD("rd_template_footprint")('edited.dmm',locate(1,1,2),2,1)
    if(!islist(footprint) || length(footprint["ground"])!=1 || length(footprint["fixtures"])!=1 || length(footprint["air_boundary"])!=6) return "done: footprint"
    RD("rd_job_free")(job)
    return "done:ok floors=[floors] walls=[rocks] ore=[ores]"
