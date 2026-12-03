#define RD(name) call_ext("rustdream","byond:"+name)
#define FLOOR /turf/open/misc/dirt/dry
#define STONE /turf/open/floor/plating/mossy_stone

/world
    name = "Level Commit Test"
    maxx = 40
    maxy = 40
    turf = /turf/base
    area = /area/base
    mob = /mob/observer
    view = 4
/area/base
/area
    var/static_lighting=0
/area/surface
/area/cave
/turf/base
    icon = 'tile.dmi'
    icon_state = "right_leg"
    color = "#ff0000"
/turf/eager
/turf
    var/list/atmos_adjacent_turfs
    var/smoothing_junction = 0
    var/initial_gas_mix = "O2=20"
    var/flags_1 = 0
    var/baseturfs
    var/air
/datum/gas_mixture/immutable/planetary/shared_turf
/datum/controller
    var/global/list/planetary_shared_turf_air = list()
    var/list/planetary = list()
    var/list/string_lists = list()
var/global/datum/controller/GLOB = new
var/global/datum/controller/SSair = new
var/global/area/surface/A
var/global/area/cave/B
var/global/area/original
var/global/turf/held
var/global/before
var/global/image_id
var/global/job
var/global/mixed
var/global/variants
var/global/side

/turf/open/misc/dirt/dry
    icon = 'tile.dmi'
    icon_state = "right_leg"
    color = "#00ff00"
/turf/open/misc/dirt/dry/New()
    flags_1 |= 32
    baseturfs = FLOOR
    air = GLOB.planetary_shared_turf_air[initial_gas_mix]
    ..()
/turf/open/floor/plating/mossy_stone/New()
    flags_1 |= 32
    baseturfs = STONE
    air = GLOB.planetary_shared_turf_air[initial_gas_mix]
    ..()
/turf/open/floor/plating/rubble
    icon_state="rubblefull"

/proc/setup(size)
    world.maxx=size
    world.maxy=size
    A=new
    B=new
    held=locate(1,1,1)
    original=held.loc
    if(!GLOB) GLOB=new
    if(!SSair) SSair=new
    GLOB.planetary_shared_turf_air["O2=20"]=new /datum/gas_mixture/immutable/planetary/shared_turf
    SSair.planetary["O2=20"]=new /datum/gas_mixture/immutable/planetary

/proc/row(path=FLOOR)
    return list("flags_1"=32,"baseturfs"=path,"air"=GLOB.planetary_shared_turf_air["O2=20"],"vis_contents"=list())

/proc/build_old(n, x0=1, y0=1, columns=0)
    var/start=world.tick_usage * world.tick_lag
    for(var/y in 0 to n-1)
        for(var/x in 0 to n-1)
            var/turf/T=locate(x+x0,y+y0,1)
            if(!columns && (y*n+x)%2)
                B.contents += T
                T=new STONE(T)
            else
                A.contents += T
                T=new FLOOR(T)
            if(columns)
                T.smoothing_junction=(y*n+x)%11
    return world.tick_usage * world.tick_lag - start

/proc/parent_level()
    side=text2num(world.GetConfig("env","LEVEL_SIZE"))
    setup(side)
    var/ms=build_old(side)
    var/start=world.tick_usage * world.tick_lag
    for(var/y in 1 to side)
        for(var/x in 1 to side)
            var/turf/T=locate(x,y,1)
            original.contents += T
            new /turf/base(T)
    var/release_ms=world.tick_usage * world.tick_lag-start
    return "parent [side] [ms]ms [release_ms]ms"

/proc/level_start()
    side=text2num(world.GetConfig("env","LEVEL_SIZE"))
    setup(side ? side : 40)
    image_id=RD("rd_image_define")(FLOOR,row())
    if(side)
        var/stone=RD("rd_image_define")(STONE,row(STONE))
        job=RD("rd_test_level")(side,side,FLOOR,image_id,STONE,3,stone)
    else
        before=RD("rd_world_hash")(1,3,4,32,32)
        RD("rd_var_bind")(list(list(FLOOR,"smoothing_junction","tile","u8"),list(FLOOR,"baseturfs","tile","val")))
        job=RD("rd_test_level")(32,32,FLOOR,image_id,/turf/eager,1)
        mixed=RD("rd_test_level")(4,3,FLOOR,image_id,/turf/eager,2)
        var/path=/turf/open/floor/plating/rubble
        var/list/variant_row=row(path)
        variant_row["icon_state"]="rubbleplate"
        var/one=RD("rd_image_define")(path,variant_row)
        variant_row["icon_state"]="rubblepillar"
        var/two=RD("rd_image_define")(path,variant_row)
        variants=RD("rd_test_level")(2,1,path,one,path,3,two)
    return "started"

/proc/level_finish()
    if(RD("rd_job_poll")(job)!=2 || (mixed && RD("rd_job_poll")(mixed)!=2) || (variants && RD("rd_job_poll")(variants)!=2))
        return "pending"
    var/result=level_check()
    return findtext(result,"done:")==1 ? result : "done:failed [result]"

/proc/level_check()
    if(side)
        var/list/I=RD("rd_level_commit")(job,1,1,1,1,list(A,B))
        var/list/R=RD("rd_level_release")(1,1,1,side,side,/turf/base,original)
        if(I["tiles"]!=side*side || I["eager"] || R["tiles"]!=side*side || held.type!=/turf/base)
            return "bad benchmark receipt"
        return "done:bench [side] [I["ms"]] [R["ms"]]"
    held=locate(3,4,1)
    var/obj/blocker=new(held)
    var/list/movables=RD("rd_region_contents")(1,3,4,32,32)
    if(movables.len!=1 || movables[1]!=blocker)
        return "bad movable query"
    try
        RD("rd_level_commit")(job,1,1,3,4,list(A))
        return "occupied commit accepted"
    catch(var/exception/e)
        if(!findtext(e.name,"movable")) return "wrong occupied error [e.name]"
    del(blocker)
    if(RD("rd_world_hash")(1,3,4,32,32)!=before) return "failed commit changed block"
    // Only a vars view refers to the old tile's storage at this coordinate.
    var/list/old_view=held.vars
    var/view_refs=refcount(old_view)
    var/datum/spill=new
    var/datum/packed=new
    var/datum/ordinary=new
    var/datum/shared_air=GLOB.planetary_shared_turf_air["O2=20"]
    var/spill_refs=refcount(spill)
    var/packed_refs=refcount(packed)
    var/ordinary_refs=refcount(ordinary)
    var/air_refs=refcount(shared_air)
    var/list/I=RD("rd_level_commit")(job,1,1,3,4,list(A))
    if(refcount(old_view)!=view_refs-1) return "commit retained old vars view"
    if(I["eager"] || I["tiles"]!=1024 || I["area_tiles"][A]!=1024) return "bad receipt"
    if(held.type!=FLOOR || held.loc!=A || held.flags_1!=32 || held.air!=GLOB.planetary_shared_turf_air["O2=20"] || held.baseturfs!=FLOOR) return "bad image"
    var/turf/next=locate(4,4,1)
    if(next.smoothing_junction!=1 || held.vis_contents==next.vis_contents) return "column or shared vis"
    held.flags_1=63
    var/list/dirty=RD("rd_region_touched")(1,3,4,32,32)
    if(!(held in dirty) || next.flags_1!=32) return "bad own override"
    held.flags_1=32
    if(RD("rd_area_turf_count")(A,1)!=1024 || length(RD("rd_area_turfs")(A,1))!=1024) return "bad area membership"
    var/turf/outside=locate(1,1,1)
    var/list/kept=RD("rd_area_keep_members")(list(held,outside,held,next),list(held))
    if(kept.len!=3 || kept[1]!=outside || kept[2]!=held || kept[3]!=next) return "bad ordered departure"
    if(RD("rd_area_count_type")(list(kept,list(held)),/turf/open)!=3) return "bad live open-area count"
    var/image_hash=RD("rd_world_hash")(1,3,4,32,32)
    blocker=new(held)
    try
        RD("rd_level_release")(1,3,4,32,32,/turf/base,original)
        return "occupied release accepted"
    catch(var/exception/release_error)
        if(!findtext(release_error.name,"movable")) return "wrong release error"
    del(blocker)
    if(!RD("rd_var_bound")(FLOOR,"smoothing_junction") || !RD("rd_var_bound")(FLOOR,"baseturfs")) return "missing tile bindings"
    if(next.smoothing_junction!=1 || next.vars["baseturfs"]!=FLOOR || next.air!=shared_air) return "wrong column or image fallback"
    next.smoothing_junction=spill
    next.vars["baseturfs"]=packed
    next.air=ordinary
    if(next.vars["smoothing_junction"]!=spill || next.baseturfs!=packed || next.vars["air"]!=ordinary) return "wrong tile override"
    if(held.smoothing_junction!=0 || held.baseturfs!=FLOOR || held.air!=shared_air) return "override affected neighbor"
    if(refcount(spill)!=spill_refs+1 || refcount(packed)!=packed_refs+1 || refcount(ordinary)!=ordinary_refs+1) return "wrong tile reference increment"
    var/list/new_view=next.vars
    view_refs=refcount(new_view)
    RD("rd_level_release")(1,3,4,32,32,/turf/base,original)
    if(refcount(spill)!=spill_refs || refcount(packed)!=packed_refs || refcount(ordinary)!=ordinary_refs || refcount(shared_air)!=air_refs) return "release leaked tile reference"
    if(refcount(new_view)!=view_refs-1) return "release retained old vars view"
    if(held!=locate(3,4,1) || held.type!=/turf/base || held.loc!=original || RD("rd_world_hash")(1,3,4,32,32)!=before) return "bad release"
    build_old(32,3,4,1)
    var/old_hash=RD("rd_world_hash")(1,3,4,32,32)
    if(old_hash!=image_hash) return "unequal [old_hash] [image_hash]"
    var/list/M=RD("rd_level_commit")(mixed,1,1,3,4,list(A,B))
    if(M["eager"]!=6 || M["area_tiles"][B]!=6 || M["eager_tiles"][1]!=next || next.type!=/turf/eager || next.loc!=B) return "bad mixed commit"
    A.static_lighting=1
    M=RD("rd_level_commit")(mixed,1,1,3,4,list(A,B))
    if(M["eager"]!=12 || held.flags_1 & 32) return "static lighting needs eager initialize"
    A.static_lighting=0
    var/datum/gas_mixture/immutable/planetary/above=SSair.planetary["O2=20"]
    SSair.planetary["O2=20"]=null
    M=RD("rd_level_commit")(mixed,1,1,3,4,list(A,B))
    if(M["eager"]!=12 || held.air) return "missing atmosphere above"
    SSair.planetary["O2=20"]=above
    M=RD("rd_level_commit")(variants,1,1,3,4,list(A,B))
    if(M["eager"] || held.icon_state!="rubbleplate" || next.icon_state!="rubblepillar") return "variant look"
    try
        var/list/bad_row=row()
        bad_row["flags_1"]=0
        RD("rd_image_define")(FLOOR,bad_row)
        return "uninitialized row accepted"
    catch(var/exception/flag_error)
        if(!findtext(flag_error.name,"INITIALIZED_1")) return "wrong image error"
    return "done:ok [image_hash]"

// A remote eye can stand in an empty reservation while its mob remains outside.
// The kit verifies arrival of the new map on the connected stock client.
/mob/observer/Login()
    ..()
    if(!world.GetConfig("env","LEVEL_LIVE")) return
    setup(40)
    loc=locate(1,1,1)
    client.eye=locate(20,20,1)
    client.perspective=EYE_PERSPECTIVE
    image_id=RD("rd_image_define")(FLOOR,row())
    job=RD("rd_test_level")(8,8,FLOOR,image_id,/turf/eager,0)

/mob/observer/verb/Repaint()
    if(!world.GetConfig("env","LEVEL_LIVE")) return
    var/list/I=RD("rd_level_commit")(job,1,1,17,17,list(A))
    world.log << "LEVEL LIVE committed [I["tiles"]]"

/mob/observer/verb/Land()
    if(!world.GetConfig("env","LEVEL_LIVE")) return
    loc=locate(20,20,1)
    client.eye=src
    client.perspective=MOB_PERSPECTIVE
    world.log << "LEVEL LIVE standing on [loc.type]"

// Small game-caller fixture for the class static cache, distinct neighbour lists,
// sparse cleanup and per-z area-index reconciliation.
/proc/game_level_start()
    setup(8)
    GLOB.planetary_shared_turf_air = list("O2=20" = new /datum/gas_mixture/immutable/planetary/shared_turf)
    RD("rd_var_bind")(list(list(/turf,"atmos_adjacent_turfs","tile","val")))
    image_id = RD("rd_image_define")(FLOOR,row())
    job = RD("rd_test_level")(3,3,FLOOR,image_id,/turf/eager,0)
    return "submitted"

/proc/game_level_finish()
    var/list/installed = RD("rd_level_commit")(job,1,1,3,3,list(A,B))
    if(installed["eager"] || !(original in installed["previous_areas"])) return "wrong install receipt"
    var/turf/centre = locate(4,4,1)
    var/turf/edge = locate(4,3,1)
    var/obj/later = new(centre)
    var/obj/first = new(edge)
    var/obj/second = new(edge)
    var/obj/nested = new(first)
    var/obj/other = new(locate(4,2,1))
    var/list/region = RD("rd_region_contents")(1,3,3,3,3)
    if(region.len!=3 || region[1]!=first || region[2]!=second || region[3]!=later) return "wrong region contents or order"
    later.loc = other.loc
    second.loc = first
    region = RD("rd_region_contents")(1,4,3,1,1)
    if(region.len!=1 || region[1]!=first) return "stale contents after movement"
    first.loc = other.loc
    if(length(RD("rd_region_contents")(1,3,3,3,3))) return "vacated region still occupied"
    del(nested)
    del(second)
    del(first)
    del(later)
    del(other)
    if(length(centre.atmos_adjacent_turfs)!=4 || length(edge.atmos_adjacent_turfs)!=3) return "wrong adjacency"
    if(centre.atmos_adjacent_turfs[edge]!=1 || edge.atmos_adjacent_turfs[centre]!=1) return "one-way edge"
    if(length(RD("rd_region_touched")(1,3,3,3,3,1))) return "native lists entered the DM scrub set"
    edge.flags_1 = 96
    var/list/touched = RD("rd_region_touched")(1,3,3,3,3,1)
    if(touched.len!=1 || touched[1]!=edge) return "lost DM override"
    var/turf/outside = locate(4,2,1)
    outside.atmos_adjacent_turfs = list()
    outside.atmos_adjacent_turfs[edge] = 1
    var/list/r = RD("rd_level_release")(1,3,3,3,3,/turf/base,original)
    if(outside.atmos_adjacent_turfs) return "outside turf kept a released air edge"
    if(!(A in r["previous_areas"]) || centre.atmos_adjacent_turfs || centre.loc!=original) return "bad release"
    if(RD("rd_area_turf_count")(A,1) || RD("rd_area_turf_count")(original,1)!=64) return "bad area indexes"
    RD("rd_job_free")(job)
    return "game level ok"
