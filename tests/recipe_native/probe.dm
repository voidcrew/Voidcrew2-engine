#define RD(name) call_ext("rustdream", "byond:" + name)
#define W 24
#define H 17

/world
    maxx = 28
    maxy = 21
    maxz = 3
    turf = /turf/base
    sleep_offline = FALSE

/turf
    var/smoothing_junction
    var/turf_flags
    var/flags_1
/turf
    var/air
    var/list/atmos_adjacent_turfs
    var/baseturfs
    var/initial_gas_mix
/turf/open
    var/can_atmos_pass = 1
/datum/recipe_mapping
    var/list/multiz_levels = list(list(1,0),list(1,1),list(0,1))
var/global/datum/recipe_mapping/SSmapping = new
/datum/controller
    var/list/planetary_shared_turf_air = list()
    var/list/planetary = list()
/datum/gas_mixture/immutable/planetary/shared_turf
var/global/datum/controller/GLOB
var/global/datum/controller/SSair
var/global/images = 0
var/global/turf/shelf_image
var/global/ore_tiles = 0
/turf/base
/turf/moss
/turf/moss/pale
/turf/moss/dark
/turf/sand
/turf/open/misc/dirt/dry
/turf/fern
/turf/channel
/turf/lake
    smoothing_junction = 7
/turf/basalt
/obj/item/stack/ore/plasma
/turf/closed/mineral
    var/mineralType
    var/mineralAmt
    var/turf_type
/turf/closed/mineral/mycelial/abyss/amethyst
    mineralType = /obj/item/stack/ore/plasma
    mineralAmt = 3
    turf_type = /turf/basalt
/turf/lichen
/turf/open/openspace/spring
/obj/flower
/obj/stair
/mob/grazer
/datum/planet_prefab/camp
/area/default_level
/area/marsh
/area/ridge

var/global/job
var/global/waited
var/global/start_error
var/global/list/problems = list()
var/global/list/checked_docs = list()
var/global/list/shaft_cells = list()

/proc/fixture()
    var/list/doc = json_decode(file2text("../../src/engine/recipe/tests/recipes/three_level.recipe.json"))
    doc["areas"] = list("marsh"="marsh_area", "ridge"="ridge_area")
    var/list/p = doc["palette"]
    p["canopy"]["moss"]["turf"] = list(list("moss",3), list("pale",1), list("dark",1))
    p["canopy"]["pool"]["vertical"] = "open"
    p["canopy"]["pool"]["area"] = "marsh"
    p["canopy"]["sand"]["area"] = "ridge"
    p["deep"]["basalt"]["turf"] = list(list("basalt",2),list("black",1))
    doc["connectors"] = list("spring_stair"=list("object"="stair","on"="lower","dir"="north","moves"=list()))
    var/list/stages = doc["stages"]
    stages += list(list("stage"="paint","level"="canopy","rules"=list(list("when"="x == 1","set"="pool"),list("when"="x == 2","set"="sand"))))
    stages += list(list("stage"="place","level"="canopy","object"="flower","at"="spring","offsets"=list(list(0,1))))
    stages += list(list("stage"="place","level"="deep","object"="flower","at"="spring","offsets"=list(list(0,-1))))
    stages += list(list("stage"="place","connector"="spring_stair","at"="spring"))
    stages += list(list("stage"="landmarks","pads"=list(list("name"="shelter","level"="deep","at"="spring","reserve"=list(1,1),"prefab"="camp"), \
        list("name"="absent","level"="deep","at"="spring","require"="0","reserve"=list(1,1),"prefab"="camp"))))
    stages += list(list("stage"="paint","level"="shelf","rules"=list(list("when"="x <= 5","set"="clay"))))
    stages += list(list("stage"="fauna","level"="shelf","where"="1","step"=list(1,1),"chance"=1,"cap"=2, \
        "tables"=list(list("kinds"=list("clay","fern","channel"),"default"="grazer","rows"=list()))))
    doc["layers"]["sites"] += "anchors"
    stages += list(list("stage"="input","level"="deep","grid"="kind","sites"=list("anchors")))
    return doc

/proc/palette()
    return list("moss"=/turf/moss,"pale"=/turf/moss/pale,"dark"=/turf/moss/dark,"pool"=/turf/open/openspace/spring, \
        "sand"=/turf/sand,"clay"=/turf/open/misc/dirt/dry,"channel"=/turf/channel,"fern"=/turf/fern, \
        "basalt"=/turf/basalt,"black"=/turf/closed/mineral/mycelial/abyss/amethyst,"lichen"=/turf/lichen,"lake"=/turf/lake, \
        "marsh_area"=/area/marsh,"ridge_area"=/area/ridge,"flower"=/obj/flower,"stair"=/obj/stair,"grazer"=/mob/grazer,"camp"=/datum/planet_prefab/camp)

/proc/level_row(list/types,gas)
    var/list/classes = list()
    for(var/type in types)
        var/smooth = (type == /turf/moss || type == /turf/open/misc/dirt/dry)
        var/list/row = list("gas"=gas,"dense"=0,"opaque"=0,"turf_flags"=16,"image"=0,"base_icon_state"="ground", \
            "smoothing_flags"=smooth,"can_smooth_with"=list(7),"smoothing_groups"=list(7),"icon_variants"=list())
        if(ispath(type,/turf/closed/mineral))
            var/turf/closed/mineral/rock = type
            row["gas"] = null
            row["dense"] = TRUE
            row["mineral_floor"] = initial(rock.turf_type)
            row["mineral_amount"] = initial(rock.mineralAmt)
        classes[type] = row
    return list("baseturf"=/turf/base,"air"=gas,"classes"=classes)

/proc/levels()
    return list("canopy"=level_row(list(/turf/moss,/turf/moss/pale,/turf/moss/dark,/turf/sand,/turf/open/openspace/spring),"O2=20"), \
        "shelf"=level_row(list(/turf/open/misc/dirt/dry,/turf/fern,/turf/channel),"N2=20"), \
        "deep"=level_row(list(/turf/lake,/turf/lichen,/turf/basalt,/turf/closed/mineral/mycelial/abyss/amethyst),"CO2=20"))

/proc/await_recipe()
    set waitfor = FALSE
    waited = RD("rd_job_wait")(job)

/proc/recipe_start()
    GLOB = new
    SSair = new
    var/datum/shared = new /datum/gas_mixture/immutable/planetary/shared_turf
    GLOB.planetary_shared_turf_air["N2=20"] = shared
    SSair.planetary["N2=20"] = new /datum/gas_mixture/immutable/planetary
    RD("rd_image_define")(/turf/open/misc/dirt/dry,list("flags_1"=32,"baseturfs"=/turf/base, \
        "initial_gas_mix"="N2=20","air"=shared,"icon_state"="ground-255"))
    var/list/doc = fixture()
    var/list/p = palette()
    var/list/lv = levels()
    var/list/caps = RD("rd_caps")()
    if(caps["recipe"] != 1 || !caps["recipe_ordered_air"] || caps["level_vertical"] < 2)
        start_error = "recipe capability"
        return
    for(var/i in 1 to 5)
        var/list/bad = fixture()
        var/list/table = bad["palette"]["canopy"]
        switch(i)
            if(1)
                bad["unsupported"] = 12
            if(2)
                table["moss"]["vertical"] = "sideways"
            if(3)
                table["sand"]["area"] = "missing"
            if(4)
                table["pool"]["turf"] = "missing_turf"
            if(5)
                bad["stages"][1]["out"] = "unbound_field"
        var/list/errors = RD("rd_recipe_check")(bad,p,lv,null)
        if(!islist(errors) || !length(errors))
            start_error = "invalid document accepted [i]"
            return
        checked_docs += list(errors)
    var/list/errors = RD("rd_recipe_check")(doc,p,lv,null)
    if(length(errors))
        start_error = "valid document rejected [json_encode(errors)]"
        return
    RD("rd_class_vertical")(/turf/open/openspace/spring,"open")
    var/id = RD("rd_recipe_define")(doc,p,lv,null)
    if(!isnum(id) || id < 1 || id != RD("rd_recipe_define")(fixture(),palette(),levels(),null))
        start_error = "definition handle [id]"
        return
    RD("rd_var_bind")(list(list(/turf,"smoothing_junction","tile","u8"),list(/turf,"turf_flags","tile","u32"), \
        list(/turf,"atmos_adjacent_turfs","tile","val"), \
        list(/turf/closed/mineral,"mineralType","tile","palette8"),list(/turf/closed/mineral,"mineralAmt","tile","u8"),list(/turf/closed/mineral,"turf_type","tile","palette8")))
    var/list/grid = new/list(W*H)
    for(var/i in 1 to W*H)
        grid[i] = (i % 3)
    var/list/inputs = list("deep"=list("kind"=grid,"sites"=list("anchors"=list(W*H,1))))
    job = RD("rd_recipe_submit")(id,list("width"=W,"height"=H,"seed"=41,"band"=0,"deadline"=null,"inputs"=inputs))
    grid.Cut() // The submitted job already owns an immutable snapshot.
    if(!isnum(job) || job < 1)
        start_error = "submission [job]"
        return
    await_recipe()

/proc/bands(handle)
    var/list/progress
    do
        progress = RD("rd_level_band")(handle,3,2000)
        if(length(progress["conflicts"]))
            problems += "band conflict"
    while(!progress["done"])

/proc/compare_depth(depth,list/info,base_area)
    var/z = 4-depth
    var/list/area_keys = info["areas"][depth]
    var/list/install_areas = list()
    for(var/key in area_keys)
        switch(key)
            if(0)
                install_areas += new /area/default_level()
            if("marsh")
                install_areas += new /area/marsh()
            if("ridge")
                install_areas += new /area/ridge()
            else
                problems += "unknown area key [key]"
    var/handle
    if(depth == 1 || depth == 2)
        handle = RD("rd_level_commit_begin")(job,depth,z,2,3,install_areas,/turf/base,base_area,list("ordinary_air"=1))
    else
        handle = RD("rd_level_commit_begin")(job,depth,z,2,3,install_areas,/turf/base,base_area)
    bands(handle)
    var/list/receipt = RD("rd_level_finish")(handle)
    if(receipt["tiles"] != W*H)
        problems += "commit receipt"
    if(depth == 2)
        var/turf/candidate = locate(4,5,z)
        var/list/rejected = RD("rd_level_finish_air")(job,depth,z,2,3,list(candidate))
        if(!receipt["ordinary_air"] || length(receipt["air_boundary"]) || length(rejected) != 1 || rejected[1] != candidate)
            problems += "ordinary air publication"
    var/cell = 0
    var/mismatches = 0
    while(cell < W*H)
        var/list/rows = RD("rd_test_planet_rows")(job,cell,53,depth)
        if(!length(rows))
            return list(cell,1)
        for(var/list/row in rows)
            var/turf/T = locate(2+cell%W,3+round(cell/W),z)
            if(depth == 2 && length(T.atmos_adjacent_turfs))
                problems += "native horizontal edge on ordinary air level"
            if(T.type != row[1] || !isnull(row[3]) || T.loc != install_areas[row[2]+1] || T.smoothing_junction != row[10] || T.turf_flags != row[4])
                mismatches++
            if(istype(T,/turf/closed/mineral/mycelial/abyss/amethyst))
                var/turf/closed/mineral/ore = T
                ore_tiles++
                if(ore.mineralType != /obj/item/stack/ore/plasma || ore.mineralAmt != 3 || ore.turf_type != /turf/basalt)
                    mismatches++
            if(istype(T,/turf/open/openspace) && !isnull(T.smoothing_junction))
                mismatches++
            if(istype(T,/turf/lake) && T.smoothing_junction != 7)
                mismatches++
            if(T.flags_1 & 32)
                images++
                if(depth == 2 && !shelf_image)
                    shelf_image = T
                if(T.icon_state != row[11] || T.icon_state != "ground-255")
                    mismatches++
            if(istype(T,/turf/open/openspace))
                shaft_cells += T
            cell++
    return list(cell,mismatches)

/proc/recipe_finish()
    if(start_error)
        return "done:error [start_error]"
    if(!waited)
        if(RD("rd_job_error")(job))
            return "done:error [RD("rd_job_error")(job)]"
        return "pending"
    var/list/info = RD("rd_planet_info")(job)
    var/list/report = RD("rd_recipe_report")(job)
    var/list/sites = RD("rd_recipe_sites")(job,"spring")
    if(info["levels"] != 3 || info["tiles"] != W*H*3 || info["hash"] != report["hash"] || info["gen_ms"] != report["gen_ms"])
        return "done:error job metadata"
    if(report["sites"]["spring"] != 1 || length(sites) != 1 || length(sites[1]) != 7 || sites[1][3] != 3 || !report["checks"][1][3])
        return "done:error recipe report/sites"
    var/list/anchors = RD("rd_recipe_sites")(job,"anchors")
    if(length(anchors) != 2 || anchors[1][1] != W-1 || anchors[1][2] != H-1 || anchors[1][3] != 3 || anchors[2][1] != 0 || anchors[2][2] != 0)
        return "done:error input anchors"
    var/list/pads = RD("rd_recipe_sites")(job,"shelter")
    var/list/missing = RD("rd_recipe_sites")(job,"absent")
    if(report["counters"]["landmarks_missed"] != 1 || !islist(missing) || length(missing) || length(pads) != 1 || pads[1][1] != sites[1][1] || length(info["areas"][1]) != 3)
        return "done:error pad or area lookup"
    var/list/base_areas = list()
    var/cells = 0
    var/mismatches = 0
    for(var/depth = 3, depth >= 1, depth--)
        var/turf/base = locate(2,3,4-depth)
        base_areas += base.loc
        var/list/result = compare_depth(depth,info,base.loc)
        cells += result[1]
        mismatches += result[2]
    var/list/counts = list()
    for(var/kind in list("eager","objects","connectors","mobs","bleed"))
        var/total = 0
        var/last_y = -1
        while(TRUE)
            var/list/batch = RD("rd_planet_take")(job,kind,31)
            if(!length(batch))
                break
            for(var/list/row in batch)
                total++
                var/turf/T = locate(2+row[1],3+row[2],4-row[3])
                if(length(row) != 5 || !T || (kind == "eager" && (T.type != row[4] || !isnull(row[5]))))
                    problems += "bad [kind] row"
                if(kind == "objects" && row[2] < last_y)
                    problems += "object order"
                if(kind == "connectors" && (row[4] != /obj/stair || row[5]?[1] != "dir" || row[5]?[2] != NORTH))
                    problems += "connector variables"
                if(kind == "objects" && (row[4] != /obj/flower || !isnull(row[5])))
                    problems += "object variables"
                last_y = row[2]
        counts[kind] = total
        if(total != info[kind])
            problems += "count for [kind]"
    if(!ore_tiles || !images || counts["eager"] + images != cells || counts["objects"] != 2 || counts["connectors"] != 1 || counts["mobs"] != 2)
        problems += "missing rows"
    // The band installed eager shafts before their air was initialized. Replay
    // one authored placement and check both endpoints and a stale same-type ref.
    var/replayed = FALSE
    for(var/turf/shaft in shaft_cells)
        var/turf/lower = locate(shaft.x,shaft.y,shaft.z-1)
        if(!istype(lower,/turf/open/misc/dirt/dry))
            continue
        // This stripe lies on the perimeter. Eager shelf floors need their
        // ordinary initialization before the upper shaft is placed.
        if(!lower.air)
            lower.air = GLOB.planetary_shared_turf_air["N2=20"]
        if(RD("rd_planet_eager_vertical")(job,1,shaft))
            problems += "accepted uninitialized eager shaft"
        shaft.flags_1 |= 32
        shaft.air = lower.air
        if(!shelf_image || RD("rd_planet_eager_vertical")(job,2,shaft) || RD("rd_planet_eager_vertical")(job,2,shelf_image))
            problems += "accepted wrong receipt or image"
        if(!RD("rd_planet_eager_vertical")(job,1,shaft) || !(lower in shaft.atmos_adjacent_turfs) || !(shaft in lower.atmos_adjacent_turfs))
            problems += "missing reciprocal eager shaft edge"
        new /turf/open/openspace/spring(shaft)
        shaft.flags_1 |= 32
        if(RD("rd_planet_eager_vertical")(job,1,shaft) || (shaft in lower.atmos_adjacent_turfs))
            problems += "accepted stale eager shaft"
        replayed = TRUE
        break
    if(!replayed)
        problems += "missing eager vertical fixture"
    // The checked release leaves openspace for DM cleanup. Retire these eager shafts first.
    var/shafts = length(shaft_cells)
    for(var/turf/T in shaft_cells)
        new /turf/base(T)
    for(var/z in 1 to 3)
        var/h
        while(!h)
            h = RD("rd_level_release_checked_begin")(z,2,3,W,H,/turf/base,base_areas[z])
        bands(h)
        var/list/end
        do
            end = RD("rd_level_finish")(h)
        while(!end["ready"])
        if(!end["certificate"]["clean"] || end["certificate"]["checked"] != W*H)
            problems += "release [z]"
    RD("rd_job_free")(job)
    var/list/timing = RD("rd_test_longest_call")()
    var/list/result = list("cells"=cells,"mismatches"=mismatches,"rows"=counts,"shafts"=shafts,"images"=images,"ore_tiles"=ore_tiles,"hash"=report["hash"], \
        "stages"=length(report["stages"]),"areas"=info["areas"],"checks"=checked_docs,"problems"=problems,"longest_call"=timing)
    return "done:[json_encode(result)]"
