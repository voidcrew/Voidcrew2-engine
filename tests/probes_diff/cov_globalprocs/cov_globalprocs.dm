#define DEBUG

/world
	maxx = 5
	maxy = 5
	maxz = 1

/datum/cov_gp_item
	var/x = 11
	var/tmp/tx = 22
	var/const/cx = 33
	var/static/sx = 44

/obj/cov_gp_atom
	name = "gp_atom"
	override = 1

/proc/cov_gp_sum(a, b = 10, c = 100)
	return a + b + c

/datum/cov_gp_base
	var/val = 0
	New(a = 0, b = 0)
		val = a + b
	proc/compute(a, b)
		return a * 10 + b

/datum/cov_gp_child
	parent_type = /datum/cov_gp_base
	compute(a, b)
		return ..(arglist(list(a + 1, b + 2)))

// @cov ref:/proc/initial
/proc/t1()
	var/datum/cov_gp_item/d = new
	d.x = 99
	var/obj/cov_gp_atom/a = new
	return "[initial(d.x)]|[initial(/datum/cov_gp_item::x)]|[initial(d.vars["x"])]|[initial(d.type)]|[initial(d.parent_type)]|[isnull(initial(a.override))]"

// @cov ref:/proc/nameof
/proc/t2()
	var/datum/cov_gp_item/d = new
	var/my_local = 1
	return "[nameof(d.x)]|[nameof(my_local)]|[nameof(/datum/cov_gp_item::tx)]"

// @cov ref:/proc/sound
/proc/t3()
	var/sound/s = sound(null, repeat = 1, wait = 0, channel = 3, volume = 75)
	s.pitch = 1.5
	s.x = 2
	s.y = -3
	s.z = 1
	s.falloff = 4
	s.priority = 10
	return "[istype(s, /sound)]|[s.repeat]|[s.wait]|[s.channel]|[s.volume]|[s.pitch]|[s.x]|[s.y]|[s.z]|[s.falloff]|[s.priority]"

// @cov ref:/proc/exception
/proc/t4()
	try
		throw EXCEPTION("boom_msg")
	catch(var/exception/e)
		return "[istype(e, /exception)]|[e.name]|[findtext(e.file, "cov_globalprocs") > 0]|[e.line > 0]"
	return "NO_CATCH"

// @cov ref:/proc/floor
/proc/t5()
	var/vector/v = floor(vector(1.9, -1.2))
	return "[floor(3.9)]|[floor(-3.1)]|[floor(0)]|[floor(5)]|[v.x],[v.y]"

// @cov ref:/proc/arglist
/proc/t6()
	var/r1 = cov_gp_sum(arglist(list(1, 2, 3)))
	var/r2 = cov_gp_sum(arglist(list(5, "c" = 200)))
	var/datum/cov_gp_child/ch = new
	var/r3 = ch.compute(2, 3)
	var/datum/cov_gp_base/b = new /datum/cov_gp_base(arglist(list(7, 8)))
	return "[r1]|[r2]|[r3]|[b.val]"

// @cov ref:/proc/file
/proc/t7()
	var/p = "cov_gp_file.txt"
	if (fexists(p))
		fdel(p)
	var/f = file(p)
	var/is_f = isfile(f)
	f << "abc"
	var/ex1 = fexists(p)
	var/txt = trimtext(file2text(f))
	var/len = length(f)
	fdel(p)
	var/ex2 = fexists(p)
	return "[is_f]|[ex1]|[txt]|[len > 0]|[ex2]"

// @cov ref:/proc/assert
/proc/t8()
	ASSERT(1)
	var/caught = 0
	try
		ASSERT(0)
	catch(var/exception/e)
		caught = 1
	return "ok|[caught]"

// @cov ref:/proc/regex_quote
/proc/t9()
	return REGEX_QUOTE("a.b+c(d)\[e]^$?*|\\")

// @cov ref:/proc/issaved
/proc/t10()
	var/datum/cov_gp_item/d = new
	var/T = /datum/cov_gp_item
	return "[issaved(d.x)]|[issaved(d.tx)]|[issaved(d.cx)]|[issaved(d.sx)]|[issaved(d.vars["x"])]|[issaved(d.vars["tx"])]|[issaved(T:x)]|[issaved(T:tx)]"

// @cov ref:/proc/call_ext
/proc/t11()
	var/err = 0
	try
		call_ext("definitely_missing_cov_lib_999.dll", "no_such_fn")()
	catch(var/exception/e)
		err = 1
	var/ld_err = ""
	try
		var/fn = load_ext("definitely_missing_cov_lib_999.dll", "no_such_fn")
		call_ext(fn)()
	catch(var/exception/e2)
		ld_err = findtext(e2.name, "unimplemented") ? "UNIMPL" : "ERR"
	var/bad_handle = 0
	try
		call_ext(null)()
	catch(var/exception/e3)
		bad_handle = 1
	return "err=[err]|ld=[ld_err]|bad=[bad_handle]"

// @cov ref:/proc/floor ref:/pixloc
/proc/t12()
	var/pixloc/p = new /pixloc(10.7, 20.9, 1)
	var/pixloc/fp = floor(p)
	var/pixloc/p2 = pixloc(10.7, 20.9, 1)
	var/obj/o = new(locate(2, 3, 1))
	o.step_x = 4
	o.step_y = 7
	var/pixloc/pa = o.pixloc
	var/oob = 0
	try
		pixloc(10, 20, 0)
	catch(var/exception/e)
		oob = 1
	return "[fp.x],[fp.y],[fp.z]|[fp.step_x],[fp.step_y]|[p2.x],[p2.y]|[pa.x],[pa.y]|[istype(p, /pixloc)]|[p.type]|[oob]"
