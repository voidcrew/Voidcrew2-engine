#define DEBUG

world
	name = "CovWorld"
	view = 2
	icon_size = 32
	map_format = SIDE_MAP

/area/cov_wv_a
/turf/cov_wv_floor
/obj/cov_wv_marker

var/global/cov_wv_tick_count = 0
var/global/cov_wv_err_parent = 0
var/global/cov_wv_export_started = 0
var/global/cov_wv_export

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
		if (i == 12)
			sleep(2)
		out += "T[i]=[call(path)()]"
	text2file(jointext(out, "\n"), "oracle_[PROBE].txt")

/world/Tick()
	cov_wv_tick_count++
	..()

/world/Error(exception/E, e_src)
	cov_wv_err_parent = 1
	..()

/proc/cov_wv_trigger_err()
	var/obj/cov_wv_marker/m = null
	m.name = "x"

/proc/cov_wv_tick_step()
	return cov_wv_tick_count

// @cov ref:/world/var/icon_size ref:/world/var/map_format ref:/world/var/loop_checks ref:/world/var/name
/proc/t1()
	var/ro_ic = 0
	var/ro_mf = 0
	var/ro_lc = 0
	try
		world.vars["icon_size"] = 64
	catch(var/exception/e1)
		ro_ic = 1
	try
		world.vars["map_format"] = TILED_ICON_MAP
	catch(var/exception/e2)
		ro_mf = 1
	try
		world.vars["loop_checks"] = 0
	catch(var/exception/e3)
		ro_lc = 1
	var/n1 = world.name
	world.name = "Renamed"
	var/n2 = world.name
	world.name = n1
	return "[world.icon_size]|[world.map_format]|[world.loop_checks]|[n1]|[n2]|ro=[ro_ic],[ro_mf],[ro_lc]"

// @cov ref:/world/var/contents
/proc/t2()
	var/obj/cov_wv_marker/m = new(locate(1, 1, 1))
	var/n = world.contents.len
	var/found = (m in world.contents)
	var/ro = 0
	try
		world.vars["contents"] = list()
	catch(var/exception/e)
		ro = 1
	return "[n > 0]|[found]|ro=[ro]"

// @cov ref:/world/var/address
/proc/t3()
	var/ro = 0
	try
		world.vars["address"] = "1.2.3.4"
	catch(var/exception/e1)
		ro = 1
	return "ro=[ro]"

// @cov ref:/world/var/port ref:/world/var/internet_address ref:/world/var/host ref:/world/var/reachable
/proc/t4()
	var/ro_p = 0
	var/ro_ia = 0
	var/ro_h = 0
	var/ro_r = 0
	try
		world.vars["port"] = 1234
	catch(var/exception/e1)
		ro_p = 1
	try
		world.vars["internet_address"] = "x"
	catch(var/exception/e2)
		ro_ia = 1
	try
		world.vars["host"] = "x"
	catch(var/exception/e3)
		ro_h = 1
	try
		world.vars["reachable"] = 1
	catch(var/exception/e4)
		ro_r = 1
	return "ro=[ro_p],[ro_ia],[ro_h],[ro_r]"

// @cov ref:/world/var/sleep_offline ref:/world/var/hub ref:/world/var/status ref:/world/var/game_state
/proc/t5()
	return "so=[world.sleep_offline]|hub=[isnull(world.hub)]|st=[isnull(world.status)]|gs=[world.game_state]"

// @cov ref:/world/var/contents
/proc/t6()
	var/c = world.vars["contents"]
	return "islist=[islist(c)]|nonnull=[!isnull(c)]|same=[c == world.contents]"

// @cov ref:/world/var/view
/proc/t7()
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
/proc/t8()
	var/v = "ERR"
	try
		v = isnull(world.cache_lifespan) ? "null" : "[world.cache_lifespan]"
	catch(var/exception/e1)
		v = "EX:[e1.name]"
	return "val=[v]|invars=["cache_lifespan" in world.vars]"

// @cov ref:/world/var/hub_password
/proc/t9()
	return "hp_null=[isnull(world.hub_password)]|hp=[world.hub_password]"

// @cov ref:/world/proc/error
/proc/t10()
	cov_wv_err_parent = 0
	cov_wv_trigger_err()
	return "ran=[cov_wv_err_parent]"

// world.Export sleeps until the request ends. dd.exe calls t11 once and waits; the
// runtime harness cannot wait inside one call, so it polls t11 until the answer is in.
// @cov ref:/world/proc/export
// @seq t11,t11
/proc/t11()
	if(!cov_wv_export_started)
		cov_wv_export_started = 1
		var/r = world.Export("http://127.0.0.1:29959/nonexistent")
		cov_wv_export = "null=[isnull(r)]|islist=[islist(r)]|st=[islist(r) ? r["STATUS"] : ""]"
	return cov_wv_export

// @cov ref:/world/proc/tick
// @seq cov_wv_tick_step,cov_wv_tick_step,t12
/proc/t12()
	return "ticks=[cov_wv_tick_count > 0]"

// @cov ref:/world/var/contents
/proc/t13()
	var/n0 = world.contents.len
	var/l0 = length(world.contents)
	var/datum/d = new()
	var/nd = world.contents.len
	var/obj/cov_wv_marker/o = new(locate(1, 1, 1))
	var/mob/m = new(locate(1, 1, 1))
	var/area/cov_wv_a/a = new()
	var/nc = world.contents.len
	var/lc = length(world.contents)
	new /turf/cov_wv_floor(locate(1, 1, 1))
	var/nt = world.contents.len
	world.maxz++
	var/nz1 = world.contents.len
	var/lz1 = length(world.contents)
	var/obj/cov_wv_marker/oz1 = new(locate(1, 1, world.maxz))
	var/obj/cov_wv_marker/oz2 = new(locate(2, 1, world.maxz))
	var/nzo = world.contents.len
	del(oz1)
	var/nzod = world.contents.len
	world.maxz--
	var/nz0 = world.contents.len
	var/lz0 = length(world.contents)
	world.maxx++
	var/nx1 = world.contents.len
	world.maxx--
	var/nx0 = world.contents.len
	del(o)
	del(m)
	del(d)
	var/nend = world.contents.len
	var/lend = length(world.contents)
	return "0=[n0],[l0]|d=[nd-n0]|c=[nc-n0],[lc-l0]|t=[nt-nc]|z1=[nz1-nt],[lz1-nt]|zo=[nzo-nz1],[nzod-nz1]|z0=[nz0-nt],[lz0-nt]|x=[nx1-nz0],[nx0-nz0]|end=[nend-n0],[lend-l0]|a=[!isnull(a)]|oz2=[isnull(oz2)]"
