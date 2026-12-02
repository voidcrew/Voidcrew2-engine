// One job, three consecutive world levels, surface at the highest z.
/proc/start_stack()
    var/list/s = recipe()
    var/list/classes = s["tile_classes"]
    classes[/turf/base] = list("gas" = "O2=20")
    classes[/turf/open/floor/plating/tunnel] = list("gas" = "O2=20")
    s["level_specs"] = list( \
        list("links_down"=2, "link_spacing"=3, "landing_turf"=/turf/ground), \
        list("links_down"=3, "link_spacing"=4, "landing_turf"=/turf/base, "link_type"=/obj/flower), \
        list("initial_closed_chance"=65, "landing_turf"=/turf/open/floor/plating/tunnel))
    placement_setup(s)
    world.maxz = 3
    var/handle = RD("rd_planet_define")(s)
    job = RD("rd_planet_submit")(handle,list("seed"=41,"width"=23,"height"=17,"band"=2,"deadline"=null,"levels"=3))
    await_plan()
    return "started"

/proc/finish_stack()
    if(!waited) return "pending"
    var/list/info = RD("rd_planet_info")(job)
    var/n = 23*17
    if(info["levels"] != 3 || info["tiles"] != n*3 || info["links"] != 5)
        return "done:stack counts"
    var/list/eager = RD("rd_planet_take")(job,"eager",n+3)
    var/list/hashes = list()
    for(var/k in 1 to 3)
        var/z = 4-k
        var/list/r = RD("rd_level_commit")(job,k,z,2,3,list(surface,cave))
        if(r["tiles"] != n || r["eager"] != n || length(r["eager_tiles"]) != n || !isnum(r["convert_ms"]))
            return "done:stack receipt [k]"
        var/list/areas = r["area_tiles"]
        if(k > 1 && areas[cave] != n) return "done:cave area [k]"
        hashes += RD("rd_world_hash")(z,2,3,23,17)
    try
        RD("rd_level_commit")(job,4,1,2,3,list(surface,cave))
        return "done:out of range commit accepted"
    catch(var/exception/e)
        if(!findtext(e.name,"missing planet job level")) return "done:wrong error [e.name]"
    eager += RD("rd_planet_take")(job,"eager",n*3)
    if(length(eager) != 3*n || length(RD("rd_planet_take")(job,"eager",1))) return "done:eager count"
    for(var/i in 1 to length(eager))
        var/list/row = eager[i]
        var/c = (i-1)%n
        if(row[1] != c%23 || row[2] != round(c/23) || row[3] != round((i-1)/n)+1)
            return "done:eager order [i]"
        var/turf/T = locate(2+row[1],3+row[2],4-row[3])
        if(T.type != row[4]) return "done:eager class [i]"
    var/list/floors = list(/turf/ground,/turf/base,/turf/open/floor/plating/tunnel)
    var/list/digest = list()
    var/list/pairs = list(0,0)
    while(TRUE)
        var/list/batch = RD("rd_planet_take")(job,"links",3)
        if(!length(batch)) break
        for(var/list/row in batch)
            var/k = row[3]
            if(length(row) != 4 || !(k in list(1,2)) || row[4] != (k == 1 ? null : /obj/flower))
                return "done:link record"
            pairs[k]++
            for(var/depth in k to k+1)
                var/turf/T = locate(2+row[1],3+row[2],4-depth)
                if(T.type != floors[depth] || T.planet_river || !(T.turf_flags & 16))
                    return "done:landing at [row[1]],[row[2]],[depth]"
            digest += "[row[1]],[row[2]],[k],[row[4]]"
    if(pairs[1] != 2 || pairs[2] != 3) return "done:pair counts"
    for(var/kind in list("objects","mobs","spawners","megafauna","anomalies","bleed","ruins"))
        var/list/rows = RD("rd_planet_take")(job,kind,3*n)
        if(length(rows) != info[kind]) return "done:count [kind]"
        var/last = 1
        for(var/list/row in rows)
            if(row[3] < last || row[3] > 3) return "done:depth order [kind]"
            last = row[3]
    RD("rd_job_free")(job)
    return "done:stack [info["hash"]] [jointext(hashes,",")] [md5(jointext(digest,"|"))]"
