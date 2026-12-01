#define RD(name) call_ext("rustdream","byond:" + name)

var/global/new_calls = 0
var/global/job
var/global/waited
var/global/precheck

/world
    turf = null

/area/original
/area/partial
/area/surface
/area/cave
/datum/biome/surface
/datum/biome/cave
/obj/marker

/turf
    var/flags_1 = 13
    var/datum/biome/generating_biome

/turf/start
    flags_1 = 999

/turf/terrain
    var/list/initialized = list("ready")
    New()
        ++new_calls
        ..()

/turf/terrain/a
/turf/terrain/b
/turf/terrain/c
/turf/terrain/d

/proc/rows(key, n)
    var/list/all_rows = list()
    for(var/i in 1 to n)
        all_rows += list(list(key,key,key,key,key))
    return all_rows

/proc/spec()
    var/list/a = list("key"=/datum/biome/surface,"open"=list(/turf/terrain/a=1,/turf/terrain/b=3),"closed"=list())
    var/list/b = list("key"=/datum/biome/cave,"open"=list(/turf/terrain/c=1),"closed"=list(/turf/terrain/d=1))
    return list("v"=1,"name"="two biomes","mountain_height"=0.5,"perlin_zoom"=19, \
        "heat_shares"=list(20,20,20,5,15,20),"cave_heat_shares"=list(25,25,25,25), \
        "humidity_shares"=list(20,20,20,20,20),"ca"=list(45,20,4,3),"biomes"=list(a,b), \
        "overworld"=rows(/datum/biome/surface,6),"caves"=rows(/datum/biome/cave,4))

/proc/bad_spec(list/s, message)
    try
        RD("rd_planet_define")(s)
    catch(var/exception/e)
        return findtext(e.name,message) > 0
    return 0

/proc/await_planet()
    set waitfor = 0
    waited = RD("rd_job_wait")(job)

/proc/start_planet()
    var/list/caps = RD("rd_caps")()
    if(caps["planet"] != 1)
        return "missing planet capability"
    var/list/s = spec()
    s["typo"] = 1
    if(!bad_spec(s,"typo"))
        return "unknown key accepted"
    s = spec()
    s["biomes"].Cut(2)
    if(!bad_spec(s,"missing biome"))
        return "missing biome accepted"
    s = spec()
    s["overworld"].Cut(6)
    if(!bad_spec(s,"rows"))
        return "wrong row count accepted"
    var/id = RD("rd_planet_define")(spec())
    var/list/p = list("seed"=12345,"width"=65535,"height"=65535,"band"=1,"deadline"=null)
    if(RD("rd_planet_submit")(id,p) != 0)
        return "budget"
    p["width"] = 16
    p["height"] = 16
    job = RD("rd_planet_submit")(id,p)
    try
        RD("rd_planet_info")(job)
    catch(var/exception/e)
        precheck = findtext(e.name,"DONE")
    await_planet()
    return "started"

/proc/finish_planet()
    if(!waited)
        return "pending"
    if(!precheck || waited != 2)
        return "done:wait failed [waited] [precheck]"
    var/list/info = RD("rd_planet_info")(job)
    var/list/types = info["turf_types"]
    var/list/keys = info["biomes"]
    if(info["width"] != 16 || info["height"] != 16 || info["levels"] != 1 || info["tiles"] != 256 || info["cave_tiles"] != 227 || info["gen_ms"] < 0)
        return "done:info counts [json_encode(info)]"
    if(length(types) != 4 || length(keys) != 2 || !(/datum/biome/cave in keys) || !(/datum/biome/surface in keys))
        return "done:info palette"
    var/area/surface/surface = new
    var/area/cave/cave = new
    var/datum/biome/surface/a = new
    var/datum/biome/cave/b = new
    var/list/opts = list("surface"=surface,"cave"=cave,"biome_var"="generating_biome","biomes"=list(a.type=a,b.type=b))
    var/turf/saved = locate(2,2,1)
    var/area/original = saved.loc
    var/list/old_view = original.contents
    var/list/cave_view = cave.contents
    var/obj/marker/m = new(saved)
    saved.flags_1 = 700
    var/turf/partial = locate(2,2,2)
    try
        RD("rd_planet_apply")(job,2,2,2,opts,0,1)
        return "done:missing turf accepted"
    catch(var/exception/hole)
        if(!findtext(hole.name,"not a turf") || partial?.type != /turf/start || !istype(partial.loc,/area/partial))
            return "done:partial row changed [hole.name]"
    try
        RD("rd_planet_apply")(job,1,4,2,opts,0,16)
        return "done:off map accepted"
    catch(var/exception/e)
        if(!findtext(e.name,"rectangle"))
            return "done:unexpected bounds error [e.name]"
    var/list/bindings = opts["biomes"]
    bindings -= b.type
    try
        RD("rd_planet_apply")(job,1,2,2,opts,0,16)
        return "done:missing binding accepted"
    catch(var/exception/binding_error)
        if(!findtext(binding_error.name,"missing biome"))
            return "done:unexpected binding error [binding_error.name]"
    if(saved.type != /turf/start || saved.flags_1 != 700 || saved.loc != original || length(cave_view))
        return "done:invalid install mutated the map"
    bindings[b.type] = b
    if(RD("rd_planet_apply")(job,1,2,2,opts,0,3) != 48)
        return "done:first stripe"
    var/turf/outside = locate(2,5,1)
    if(outside.type != /turf/start)
        return "done:next stripe was overwritten"
    if(RD("rd_planet_apply")(job,1,2,2,opts,3,13) != 208)
        return "done:second stripe"
    var/grid = ""
    var/list/counts = list()
    for(var/y in 2 to 17)
        for(var/x in 2 to 17)
            var/turf/terrain/t = locate(x,y,1)
            if(!(t.type in types) || t.flags_1 != 13 || t.initialized?[1] != "ready")
                return "done:class default at [x],[y]"
            var/is_cave = t.type == /turf/terrain/c || t.type == /turf/terrain/d
            if(t.loc != (is_cave ? cave : surface) || t.generating_biome != (is_cave ? b : a))
                return "done:wrong binding at [x],[y]"
            grid += copytext("[t.type]",-1)
            counts[t.type]++
    if(m.loc != saved || locate(2,2,1) != saved || !(m in saved.contents) || new_calls)
        return "done:identity, movable or New"
    if(length(old_view) != 68 || length(cave_view) != 227 + (saved.loc == cave) || length(surface.contents) != 29 + (saved.loc == surface))
        return "done:area views [length(old_view)] [length(cave_view)] [length(surface.contents)]"
    var/list/lines = list()
    for(var/path in list(/turf/terrain/a,/turf/terrain/b,/turf/terrain/c,/turf/terrain/d))
        lines += "[path]\t[counts[path]]"
    if(RD("rd_planet_dump")(job) != jointext(lines,"\n"))
        return "done:dump disagrees with installed cells"
    var/list/stats = RD("rd_stats")()
    for(var/stage in list("tick","drain","map_flush","send","commit"))
        for(var/key in list("count","p50_ms","p99_ms","max_ms"))
            if(!("[stage]_[key]" in stats))
                return "done:missing histogram [stage]_[key]"
    if(stats["commit_count"] < 2)
        return "done:commit histogram"
    world.log << "PLANET grid=[grid]"
    var/hash = info["hash"]
    RD("rd_job_free")(job)
    return "done:ok [hash]"
