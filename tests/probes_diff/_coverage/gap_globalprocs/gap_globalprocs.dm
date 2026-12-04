/datum/gap_gp_item
	var/x = 11
	var/tmp/tx = 22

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
