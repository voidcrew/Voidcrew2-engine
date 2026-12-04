#define RD(name) call_ext("rustdream", "byond:" + name)

/datum/biome/surface
/datum/biome/cave
/turf/ground
/turf/rock
/turf/river
/obj/flower
/obj/structure/spawner/nest
/obj/item/stack/ore/iron
/obj/anomaly
/mob/grazer
/mob/hunter
/mob/boss

var/global/job
var/global/waited

/proc/climate(key, n)
    var/list/rows = list()
    for(var/i in 1 to n)
        rows += list(list(key, key, key, key, key))
    return rows

/proc/biome(key)
    return list("key" = key, "open" = list(/turf/ground = 1), "closed" = list(/turf/rock = 1), \
        "flora" = list(/obj/flower = 1), "flora_chance" = 15, \
        "features" = list(/obj/structure/spawner/nest = 1), "feature_chance" = 10, \
        "mobs" = list(/mob/grazer = 2, "megafauna" = 1), "mob_chance" = 70, \
        "dangerous" = list(/mob/hunter = 1), "megafauna" = list(/mob/boss = 1))

/proc/recipe()
    var/list/ore_profile = list("chance" = 80, "choices" = list(/obj/item/stack/ore/iron = 1))
    var/list/band = list("mob_chance_mult" = 1, "mob_upgrade_prob" = 40, "spawner_budget" = 3, \
        "anomaly_budget" = 2, "megafauna_allowed" = 1, "anomalies" = list(/obj/anomaly = 1))
    return list("v" = 2, "name" = "bridge fixture", "mountain_height" = 0.52, "perlin_zoom" = 17, \
        "heat_shares" = list(1,1,1,1,1,1), "cave_heat_shares" = list(1,1,1,1), "humidity_shares" = list(1,1,1,1,1), \
        "ca" = list(47,3,4,3), "biomes" = list(biome(/datum/biome/surface), biome(/datum/biome/cave)), \
        "overworld" = climate(/datum/biome/surface,6), "caves" = climate(/datum/biome/cave,4), \
        "ore" = list("walls" = list(/turf/rock = list(ore_profile,ore_profile,ore_profile)), \
            "minerals" = list(/obj/item/stack/ore/iron = list("spread_chance" = 35, "scan_state" = "iron"))), \
        "tile_classes" = list(/turf/ground = list("gas" = "O2=20"), \
            /turf/rock = list("dense" = 1, "opaque" = 1, "image" = 123, "mineral_floor" = /turf/ground, \
                "smoothing_flags" = 9, "smoothing_groups" = list(57), "can_smooth_with" = list(57)), \
            /turf/river = list("gas" = "CO2=10")), \
        "rivers" = list("turf_type" = /turf/river, "node_count" = 4, "spread_chance" = 20, \
            "spread_loss" = 11, "detour_chance" = 20, "biomes" = null), \
        "bands" = list(band,band,band), "dock_strip_rows" = 4)

/proc/await_plan()
    set waitfor = 0
    waited = RD("rd_job_wait")(job)

/proc/start_plan()
    var/list/caps = RD("rd_caps")()
    if(caps["planet"] < 2)
        return "planet capability"
    var/list/s = recipe()
    var/list/classes = s["tile_classes"]
    var/list/rock = classes[/turf/rock]
    rock["typo"] = 1
    try
        RD("rd_planet_define")(s)
        return "unknown nested field accepted"
    catch(var/exception/e)
        if(!findtext(e.name, "typo"))
            return "unexpected definition error [e.name]"
    rock -= "typo"
    var/list/bad = recipe()
    bad["typo"] = 1
    if(!refused(bad, "typo"))
        return "unknown top-level key accepted"
    bad = recipe()
    var/list/biomes = bad["biomes"]
    biomes.Cut(2)
    if(!refused(bad, "missing biome"))
        return "matrix naming a missing biome accepted"
    bad = recipe()
    var/list/rows = bad["overworld"]
    rows.Cut(6)
    if(!refused(bad, "rows"))
        return "wrong row count accepted"
    placement_setup(s)
    var/handle = RD("rd_planet_define")(s)
    if(RD("rd_planet_submit")(handle, list("seed"=41, "width"=65535, "height"=65535, "band"=2, "deadline"=null)) != 0)
        return "byte budget exceeded but submitted"
    var/list/params = list("seed"=41, "width"=63, "height"=38, "band"=2, "deadline"=null, "levels"=1)
    job = RD("rd_planet_submit")(handle, params)
    try
        RD("rd_planet_info")(job)
        return "unfinished job info accepted"
    catch(var/exception/early)
        if(!findtext(early.name, "planet job must be DONE"))
            return "unexpected unfinished job error [early.name]"
    await_plan()
    return "started"

/proc/refused(list/spec, message)
    try
        RD("rd_planet_define")(spec)
    catch(var/exception/e)
        return findtext(e.name, message) > 0
    return 0

/proc/finish_plan()
    if(!waited)
        return "pending"
    var/list/info = RD("rd_planet_info")(job)
    var/list/gases = info["gas_strings"]
    if(info["width"] != 63 || info["height"] != 38 || info["levels"] != 1 || info["tiles"] != 2394 || info["ruins"] != 0)
        return "done: dimensions"
    if(length(gases) != 2 || !("O2=20" in gases) || !("CO2=10" in gases) || info["eager"] != 2394)
        return "done: palette or eager count"
    try
        RD("rd_level_commit")(job,1,1,2,3,list(surface))
        return "done:missing cave accepted"
    catch(var/exception/e)
        if(!findtext(e.name,"area key")) return "done:wrong error [e.name]"
    var/list/stats = RD("rd_stats")()
    for(var/stage in list("tick", "drain", "map_flush", "send", "commit"))
        for(var/field in list("count", "p50_ms", "p99_ms", "max_ms"))
            if(!("[stage]_[field]" in stats))
                return "done:missing histogram [stage]_[field]"
    var/commits = stats["commit_count"]
    var/list/receipt = RD("rd_level_commit")(job,1,1,2,3,list(surface,cave))
    stats = RD("rd_stats")()
    if(stats["commit_count"] <= commits)
        return "done:commit_count did not rise ([commits] -> [stats["commit_count"]])"
    var/error = verify_cells(receipt,63,38)
    if(error) return "done:[error]"
    var/hash = RD("rd_world_hash")(1,2,3,63,38)
    var/dump = RD("rd_planet_dump")(job)
    if(!findtext(dump, "/obj/item/stack/ore/iron") || !findtext(dump, "/turf/river"))
        return "done: dump lacks ore or river"
    var/chunk = text2num(world.GetConfig("env", "PLANET_TEST_CHUNK"))
    if(info["terrain"])
        var/visited = 0
        var/ores = 0
        var/rivers = 0
        var/caves = 0
        while(TRUE)
            var/list/rows = RD("rd_planet_take")(job, "terrain", chunk)
            if(!length(rows))
                break
            for(var/list/row in rows)
                if(length(row) != 10 || row[1] + 63 * row[2] != visited || row[3] != 1 || !ispath(row[4], /turf))
                    return "done: invalid terrain row"
                if(row[5] != (row[6] ? /datum/biome/cave : /datum/biome/surface))
                    return "done: biome/area mismatch"
                visited++
                caves += row[6]
                rivers += row[7]
                if(row[8])
                    if(row[8] != /obj/item/stack/ore/iron || row[9] < 1 || row[9] > 3 || row[10] != /turf/ground)
                        return "done: ore row"
                    ores++
        if(visited != info["tiles"] || caves != info["cave_tiles"] || !ores || !rivers || !findtext("\n[dump]\n", "\nriver\t[rivers]\n") || !findtext("\n[dump]\n", "\nore\t/obj/item/stack/ore/iron\t[ores]\n"))
            return "done: column totals"
    for(var/kind in list("mobs", "links", "eager", "bleed", "objects", "anomalies", "spawners", "ruins", "megafauna"))
        var/list/empty = RD("rd_planet_take")(job, kind, 0)
        if(!islist(empty) || length(empty))
            return "done: zero request [kind]"
        var/list/entries = list()
        var/list/seen = list()
        while(TRUE)
            var/list/batch = RD("rd_planet_take")(job, kind, chunk)
            if(!islist(batch) || length(batch) > chunk)
                return "done: batch size [kind]"
            if(!length(batch))
                break
            for(var/list/row in batch)
                var/x = row[1]
                var/y = row[2]
                var/path = row[4]
                if(length(row) != 4 || !isnum(x) || !isnum(y) || round(x) != x || round(y) != y || x < 0 || x >= 63 || y < 0 || y >= 38 || row[3] != 1)
                    return "done: invalid coordinate [kind]"
                var/key = "[x],[y]"
                if(key in seen)
                    return "done: duplicate [kind] at [key]"
                if(kind == "eager" && y * 63 + x != length(entries))
                    return "done: eager scan order at [key]"
                seen[key] = 1
                if(kind == "bleed" && !isnull(path) || kind == "eager" && !ispath(path,/turf) || \
                    kind == "objects" && path != /obj/flower || kind == "mobs" && !(path in list(/mob/grazer,/mob/hunter)) || \
                    kind == "anomalies" && path != /obj/anomaly || kind == "spawners" && path != /obj/structure/spawner/nest || \
                    kind == "megafauna" && path != /mob/boss)
                    return "done: wrong payload [kind] [path]"
                entries += "[x],[y],[row[3]],[path]"
        var/list/exhausted = RD("rd_planet_take")(job, kind, 10)
        if(!islist(exhausted) || length(exhausted))
            return "done: repeated exhausted read [kind]"
        var/expected_empty = kind == "ruins" || kind == "links"
        if((length(entries) == 0) != expected_empty || !(kind in info) || length(entries) != info[kind])
            return "done: wrong count [kind] [length(entries)]"
        world.log << "V2 [kind] [length(entries)] [md5(jointext(entries,"\n"))]"
    if(dump != RD("rd_planet_dump")(job))
        return "done: dump changed after draining"
    RD("rd_job_free")(job)
    return "done:ok [info["hash"]] [md5(dump)] [hash]"
