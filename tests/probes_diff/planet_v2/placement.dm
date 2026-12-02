// Place at an offset in a larger plane to catch transposition and area-key bugs.
/world
    maxx = 125
    maxy = 126
    maxz = 1
    turf = /turf/base
/turf/base
/turf
    var/generating_biome
    var/turf_flags
    var/planet_river
    var/mineralType
    var/mineralAmt
    var/scan_state
    var/turf_type
    var/smoothing_junction
    var/flags_1
    var/air
    var/initial_gas_mix
    var/baseturfs
/area
    var/static_lighting = 0
/area/surface
/area/cave
    static_lighting = 1
// These special replacement classes carry the ore in their compiled defaults.
/obj/item/stack/telecrystal_raw
/obj/item/stack/glacial_core
/turf/closed/mineral/telecrystal
    mineralType = /obj/item/stack/telecrystal_raw
/turf/closed/mineral/glacial
    mineralType = /obj/item/stack/glacial_core

/datum/gas_mixture/immutable/planetary/shared_turf
/datum/controller
    var/list/planetary_shared_turf_air = list()
    var/list/planetary = list()
    var/list/biomes = list()
var/global/datum/controller/GLOB
var/global/datum/controller/SSair
var/global/datum/controller/SSmapping
var/global/area/surface/surface
var/global/area/cave/cave
var/global/planet_name

/proc/placement_setup(list/spec)
    world.maxx = 125
    world.maxy = 126
    surface = new
    cave = new
    GLOB = new
    SSair = new
    SSmapping = new
    for(var/list/b in spec["biomes"])
        var/path = b["key"]
        SSmapping.biomes[path] = new path
    RD("rd_var_bind")(list(list(/turf,"generating_biome","tile","palette8"), \
        list(/turf,"turf_flags","tile","u32"), list(/turf,"planet_river","tile","bit"), \
        list(/turf,"mineralType","tile","palette8"), list(/turf,"mineralAmt","tile","u8"), \
        list(/turf,"scan_state","tile","palette16"), list(/turf,"turf_type","tile","val"), \
        list(/turf,"smoothing_junction","tile","u8")))

/proc/verify_cells(list/receipt,w,h)
    var/list/areas = receipt["area_tiles"]
    if(receipt["tiles"] != w*h || receipt["objects"] != 0)
        return "receipt totals"
    var/list/eager = receipt["eager_tiles"]
    var/list/image_counts = list()
    var/list/terrain_counts = list()
    var/next = 1
    var/surface_n = 0
    var/offset = 0
    while(offset < w*h)
        var/list/batch = RD("rd_test_planet_rows")(job,offset,128)
        if(!length(batch)) return "empty oracle batch"
        for(var/list/row in batch)
            var/turf/T = locate(2 + offset % w, 3 + round(offset/w), 1)
            if(T.type != row[1] || T.loc != (row[2] ? cave : surface))
                return "terrain at [offset] got [T.type] [T.loc] wanted [row[1]] area key [row[2]]"
            terrain_counts[T.type]++
            if(!row[2]) surface_n++
            if(T.generating_biome != SSmapping.biomes[row[3]] || T.turf_flags != row[4] || T.planet_river != row[5])
                return "biome/flags/river at [offset]"
            if(T.mineralType != (row[6] || initial(T.mineralType)) || T.mineralAmt != row[7] || T.scan_state != row[8] || T.turf_type != row[9])
                return "ore at [offset]"
            if(T.smoothing_junction != row[10]) return "junction at [offset]"
            if(next <= length(eager) && T == eager[next])
                next++
                if(T.flags_1 & 32) return "image on eager [offset]"
            else if(!(T.flags_1 & 32) || T.icon_state != row[11] || !T.air || T.air != GLOB.planetary_shared_turf_air[T.initial_gas_mix])
                return "image at [offset] [T.type] got '[T.icon_state]' wanted '[row[11]]'"
            else
                image_counts[T.type]++
            offset++
    for(var/path in terrain_counts)
        world.log << "TERRAIN [planet_name] [path] [terrain_counts[path]]"
    for(var/path in image_counts)
        world.log << "IMAGE [planet_name] [path] [image_counts[path]]"
    if(next != length(eager)+1 || length(eager) != receipt["eager"] || areas[surface] != surface_n || (areas[cave] || 0) != w*h-surface_n)
        return "areas/eager totals"
    if(locate(1,2,1):type != /turf/base) return "wrote outside block"
    return null

// Reconstitute live type paths in the five serialized rd_spec(2) inputs.
/proc/restore_paths(value)
    if(istext(value) && copytext(value,1,2) == "/")
        var/path = text2path(value)
        if(!path) throw new /exception("missing fixture type [value]")
        return path
    if(!islist(value)) return value
    var/list/source = value
    var/list/result = list()
    // A record may contain explicitly null fields (gas, scan_state or the
    // river biome filter). Preserve each association, including null.
    var/record = FALSE
    for(var/key in source)
        if(istext(key) && !isnull(source[key]))
            record = TRUE
            break
    for(var/i in 1 to length(source))
        var/key = source[i]
        var/restored = restore_paths(key)
        if(record)
            result[restored] = key == "name" ? source[key] : restore_paths(source[key])
        else
            result += list(restored)
    return result

/proc/register_images(list/classes)
    var/static/list/reviewed = list(/turf/open/floor/plating/mossy_stone, /turf/open/floor/plating/rubble, \
        /turf/open/floor/plating/tunnel, /turf/open/misc/asteroid/planetary_basalt/lava_land_surface, \
        /turf/open/misc/asteroid/sand/beach, /turf/open/misc/asteroid/sand/beach/dense, \
        /turf/open/misc/asteroid/snow/breathable, /turf/open/misc/dirt/dry, /turf/open/misc/dirt/jungle, \
        /turf/open/misc/dirt/jungle/dark, /turf/open/misc/dirt/jungle/wasteland, \
        /turf/open/misc/dirt/snow, /turf/open/misc/dust, /turf/open/misc/wasteland)
    for(var/path in classes)
        if(!(path in reviewed)) continue
        var/list/recipe = classes[path]
        var/gas = recipe["gas"]
        if(!SSair.planetary[gas])
            SSair.planetary[gas] = new /datum/gas_mixture/immutable/planetary
            GLOB.planetary_shared_turf_air[gas] = new /datum/gas_mixture/immutable/planetary/shared_turf
        var/list/states = list()
        for(var/list/pair in recipe["icon_variants"])
            states |= pair[2]
        if(!length(states)) states += recipe["base_icon_state"]
        for(var/state in states)
            RD("rd_image_define")(path,list("initial_gas_mix"=gas,"air"=GLOB.planetary_shared_turf_air[gas], \
        "flags_1"=32,"baseturfs"=path,"icon_state"=state))

/proc/start_export()
    planet_name = world.GetConfig("env","PLANET_TEST_RECIPE")
    var/list/s = restore_paths(json_decode(file2text("recipes/[planet_name].json")))
    placement_setup(s)
    register_images(s["tile_classes"])
    var/handle = RD("rd_planet_define")(s)
    var/seed = text2num(world.GetConfig("env","PLANET_TEST_SEED"))
    job = RD("rd_planet_submit")(handle,list("seed"=seed,"width"=123,"height"=123,"band"=1,"deadline"=null,"levels"=1))
    await_plan()
    return "started"

/proc/finish_export()
    if(!waited) return "pending"
    var/list/info = RD("rd_planet_info")(job)
    var/list/I = RD("rd_level_commit")(job,1,1,2,3,list(surface,cave))
    var/error = verify_cells(I,123,123)
    if(error) return "done:[error]"
    var/list/tiles = I["eager_tiles"]
    var/n = 0
    var/chunk = text2num(world.GetConfig("env","PLANET_TEST_CHUNK"))
    while(TRUE)
        var/list/batch = RD("rd_planet_take")(job,"eager",chunk)
        if(!length(batch)) break
        for(var/list/row in batch)
            n++
            var/turf/T = locate(2+row[1],3+row[2],1)
            if(tiles[n] != T || T.type != row[4] || row[3] != 1) return "done:eager mismatch [n]"
    if(n != I["eager"] || n != info["eager"] || n >= 15129 || !n)
        return "done:unexpected eager count [n]"
    var/hash = RD("rd_world_hash")(1,2,3,123,123)
    world.log << "PLACED [planet_name] [info["gen_ms"]] [I["convert_ms"]] [I["ms"]] [15129-n] [n] [hash]"
    // A second install can acquire new placement-dependent work after the
    // original eager stream was drained. Only newly eager coordinates may return.
    if(planet_name == "lava")
        surface.static_lighting = 1
        var/list/lit = RD("rd_level_commit")(job,1,1,2,3,list(surface,cave))
        if(lit["eager"] != 15129) return "done:static lighting fallback"
        var/prior = 1
        var/extra = 0
        var/last = -1
        while(TRUE)
            var/list/more = RD("rd_planet_take")(job,"eager",chunk)
            if(!length(more)) break
            for(var/list/row in more)
                var/cell = row[1]+123*row[2]
                if(cell <= last) return "done:fallback order"
                last = cell
                while(prior <= length(tiles))
                    var/turf/old = tiles[prior]
                    var/old_cell = old.x-2+123*(old.y-3)
                    if(old_cell == cell) return "done:replayed eager cell"
                    if(old_cell > cell) break
                    prior++
                var/turf/T = locate(row[1]+2,row[2]+3,1)
                if(T.type != row[4]) return "done:fallback type"
                extra++
        if(extra+n != 15129) return "done:missing fallback cells"
    RD("rd_job_free")(job)
    return "done:placed"
