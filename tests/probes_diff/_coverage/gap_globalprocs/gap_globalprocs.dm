/datum/gap_gp_item
	var/x = 11
	var/tmp/tx = 22

/obj/gap_gp_atom
	color = list(1,0,0, 0,1,0, 0,0,1)

// @cov ref:/proc/initial
// @note initial(atom.color) shares backing list across calls instead of copying
/proc/t1()
	var/obj/gap_gp_atom/a = new
	var/list/c1 = initial(a.color)
	var/is_list = islist(c1)
	if (is_list)
		c1[1] = 9
	var/list/c2 = initial(a.color)
	return "[is_list]|[islist(c2) ? c2[1] : "null"]"

// @cov ref:/proc/arglist
// @note new T(arglist(list())) without custom New does not match DD error
/proc/t2()
	var/r = "ok"
	try
		var/datum/gap_gp_item/d = new /datum/gap_gp_item(arglist(list()))
		r = "[istype(d, /datum/gap_gp_item)]"
	catch(var/exception/e)
		r = "EX"
	return r

// @cov ref:/proc/issaved
// @note issaved(typepath:var) returns 0 instead of 1
/proc/t3()
	var/T = /datum/gap_gp_item
	return "[issaved(T:x)]|[issaved(T:tx)]"

// @cov ref:/proc/call_ext
// @note load_ext / call_ext(loaded) opcodes 0x179-0x17b are unimplemented
/proc/t4()
	var/err = ""
	try
		var/fn = load_ext("definitely_missing_cov_lib_999.dll", "no_such_fn")
		call_ext(fn)()
	catch(var/exception/e)
		err = findtext(e.name, "unimplemented") ? "UNIMPL" : "ERR"
	return "[err]"
