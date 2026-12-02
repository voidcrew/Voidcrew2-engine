/world
    maxx = 3
    maxy = 2
    maxz = 1
    turf = /turf/planet/mineral

/turf/planet
    var/generating_biome
    var/turf_flags = 8
    var/planet_river = 0
    var/smoothing_junction = 3
    icon_state = "base"

/turf/planet/mineral
    var/mineralType
    var/mineralAmt = 2
    smoothing_junction = 13

/datum/sample
    var/x = 11
    var/tmp/scratch = 0
    var/payload

/proc/declarations()
    return list(list(/turf/planet, "generating_biome", "tile", "palette8"), \
        list(/turf/planet, "turf_flags", "tile", "u32"), \
        list(/turf/planet, "planet_river", "tile", "bit"), \
        list(/turf/planet, "smoothing_junction", "tile", "u8"), \
        list(/turf/planet, "icon_state", "tile", "palette16"), \
        list(/turf/planet/mineral, "mineralAmt", "tile", "u8"), \
        list(/turf/planet/mineral, "mineralType", "tile", "palette8"), \
        list(/datum/sample, "x", "object", "u16"), \
        list(/datum/sample, "scratch", "object", "f32"), \
        list(/datum/sample, "payload", "object", "val"))

/proc/fresh_tile()
    return new /turf/planet/mineral(locate(1,1,1))

/proc/t1()
    var/turf/planet/mineral/T = fresh_tile()
    var/before = T.smoothing_junction
    T.smoothing_junction = 22
    T.smoothing_junction += 5
    return "[before]|[T.smoothing_junction]|[initial(T.smoothing_junction)]"

/proc/t2()
    var/turf/planet/T = fresh_tile()
    var/list/V = T.vars
    var/before = V["turf_flags"]
    V["turf_flags"] = 33554432
    T.turf_flags += 4
    return "[before]|[T.turf_flags == 33554436]|[V["turf_flags"] == T.turf_flags]|[V == T.vars]|["planet_river" in V]"

/proc/t3()
    var/turf/planet/T = fresh_tile()
    T.smoothing_junction = "override"
    var/first = T.vars["smoothing_junction"]
    T.vars["smoothing_junction"] = null
    var/was_null = isnull(T.smoothing_junction)
    T.smoothing_junction = 255
    return "[first]|[was_null]|[T.smoothing_junction]"

/proc/t4()
    var/turf/planet/mineral/T = fresh_tile()
    var/datum/sample/B = new
    T.generating_biome = B
    T.planet_river = 1
    T.mineralType = /datum/sample
    T.mineralAmt = 3
    T.icon_state = "basalt-4"
    return "[T.generating_biome == B]|[T.planet_river]|[T.mineralType]|[T.mineralAmt]|[T.icon_state]"

/proc/t5()
    var/datum/sample/D = new
    D.vars["x"] = 99
    D.scratch = 3.25
    D.payload = list("a", "b")
    return "[D.vars["x"]]|[D.scratch]|[D.payload[2]]|[issaved(D.x)]|[issaved(D.scratch)]|[initial(D.x)]"

/proc/t6()
    var/turf/planet/T = fresh_tile()
    var/obj/O = new
    O.icon_state = "variant-2"
    T.appearance = O.appearance
    var/obj/P = new
    P.appearance = T.appearance
    return "[T.icon_state]|[P.icon_state]"

/proc/t7()
    var/turf/planet/mineral/T = fresh_tile()
    T.generating_biome = new /datum/sample
    T.mineralAmt = "overflow"
    T.smoothing_junction = 24
    var/turf/planet/floor = new /turf/planet(T)
    var/junction = floor.smoothing_junction
    T = new /turf/planet/mineral(floor)
    return "[junction]|[T.smoothing_junction]|[T.mineralAmt]|[isnull(T.generating_biome)]"

/proc/t8()
    var/datum/sample/D = new
    var/savefile/F = new
    D.x = "overflow"
    D.scratch = -123.75
    D.payload = list(6, 9)
    F["datum"] << D
    var/datum/sample/E
    F["datum"] >> E
    return "[E.x]|[E.scratch]|[E.payload[2]]"

/proc/t9()
    var/turf/planet/T = fresh_tile()
    var/datum/sample/B = new
    var/before = refcount(B)
    T.generating_biome = B
    var/with_biome = refcount(B)
    T.generating_biome = null
    return "[with_biome - before]|[refcount(B) - before]"

// The standard differential driver invokes each tN in a fresh VM. Exercise
// the binding transition there as well as in run_varbind.py's separate worlds.
/proc/t10()
    var/list/before = list()
    for(var/i in 1 to 9)
        before += call(text2path("/proc/t[i]"))()
    if(world.GetConfig("env", "RUSTDREAM_API"))
        var/list/caps = RD("rd_caps")()
        if(caps["vars"] && RD("rd_var_bind")(declarations()) != 10)
            return "registration failed"
    for(var/i in 1 to 9)
        if(before[i] != call(text2path("/proc/t[i]"))())
            return "T[i] mismatch"
    return "9 matched"

/world/New()
    ..()
    if(world.GetConfig("env", "RUSTDREAM_API") && world.GetConfig("env", "WP33_BIND") == "1")
        var/list/rows = declarations()
        var/datum/sample/D = new
        var/turf/planet/T = fresh_tile()
        D.x = 912
        T.generating_biome = D
        var/list/bad = list(rows[1], list(/datum/sample, "not_a_var", "object", "val"))
        var/failed = 0
        try
            RD("rd_var_bind")(bad)
        catch(var/exception/e)
            failed = !!e.name
        var/atomic = failed && !RD("rd_var_bound")(/turf/planet, "generating_biome")
        var/count = RD("rd_var_bind")(rows)
        var/again = RD("rd_var_bind")(rows)
        var/matches = 0
        for(var/list/R in rows)
            matches += RD("rd_var_bound")(R[1], R[2])
        var/inherited = RD("rd_var_bound")(/turf/planet/mineral, "generating_biome")
        var/unrelated = RD("rd_var_bound")(/turf/planet, "mineralAmt")
        world.log << "VARBIND setup=[atomic],[count],[again],[matches],[inherited],[unrelated],[D.x],[D == T.generating_biome]"
    var/list/out = list()
    for(var/i in 1 to 10)
        var/result = call(text2path("/proc/t[i]"))()
        out += "T[i]=[result]"
        world.log << "VARBIND T[i]=[result]"
    if(!world.GetConfig("env", "RUSTDREAM_API"))
        text2file(jointext(out, "\n"), "oracle_varbind.txt")
