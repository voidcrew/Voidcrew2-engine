#define DEBUG

world
	view = 2

var/global/gap_wv_tick_count = 0
var/global/gap_wv_err_parent = 0

/area/gap_wv_a
/turf/gap_wv_floor
/obj/gap_wv_marker

/world/New()
	..()
	var/list/out = list()
	var/missing = 0
	for (var/i = 1; missing < 8; i++)
		var/path = text2path("/proc/t[i]")
		if (!path)
			missing++
			continue
		missing = 0
		if (i == 7)
			sleep(2)
		out += "T[i]=[call(path)()]"
	text2file(jointext(out, "\n"), "oracle_[PROBE].txt")

/world/Tick()
	gap_wv_tick_count++
	..()

/world/Error(exception/E, e_src)
	gap_wv_err_parent = 1
	..()

/proc/gap_wv_trigger_err()
	var/obj/gap_wv_marker/m = null
	m.name = "x"

// @cov ref:/world/var/contents
// @note world.vars["contents"] returns null instead of world.contents
/proc/t1()
	var/c = world.vars["contents"]
	return "islist=[islist(c)]|nonnull=[!isnull(c)]"

// @cov ref:/world/var/view
// @note world.vars["view"] accepts runtime write without updating view()
/proc/t2()
	var/turf/center = locate(4, 4, 1)
	var/v1 = length(view(center))
	var/ro = 0
	try
		world.vars["view"] = 1
	catch(var/exception/e1)
		ro = 1
	var/v2 = length(view(center))
	var/cur = world.view
	return "v1=[v1]|ro=[ro]|v2=[v2]|cur=[cur]"

// @cov ref:/world/var/cache_lifespan
// @note world.cache_lifespan reads null instead of DD write-only error
/proc/t3()
	var/v = "ERR"
	try
		v = isnull(world.cache_lifespan) ? "null" : "[world.cache_lifespan]"
	catch(var/exception/e1)
		v = "EX:[e1.name]"
	return "val=[v]|invars=["cache_lifespan" in world.vars]"

// @cov ref:/world/var/hub_password
// @note world.hub_password reads null instead of non-null string on DD
/proc/t4()
	return "hp_null=[isnull(world.hub_password)]"

// @cov ref:/world/proc/error
// @note calling ..() inside /world/Error emits unimplemented built-in proc diagnostic
/proc/t5()
	gap_wv_err_parent = 0
	gap_wv_trigger_err()
	return "ran=[gap_wv_err_parent]"

// @cov ref:/world/proc/export
// @note world.Export() returns null with unimplemented built-in proc diagnostic
/proc/t6()
	var/r = world.Export("http://127.0.0.1:29959/nonexistent")
	return "null=[isnull(r)]"

/proc/gap_wv_tick_step()
	return gap_wv_tick_count

// @cov ref:/world/proc/tick
// @seq gap_wv_tick_step,gap_wv_tick_step,t7
/proc/t7()
	return "ticks=[gap_wv_tick_count > 0]"
