// Intentionally declare /datum/gap_dv_a first so it takes class index 0.
/datum/gap_dv_a
	var/x = 10
	Del()
		..()

/datum/gap_dv_b
	parent_type = /datum/gap_dv_a

/datum/gap_dv_plain
	var/a = 1

// @cov ref:/datum/var/type
// @note vector.type formats as type89 instead of /vector
/proc/t1()
	var/vector/V = vector(1, 2)
	return "[V.type]"

// @cov ref:/datum/var/type
// @note writing datum.vars["type"] silently mutates type on plain /datum
/proc/t2()
	var/datum/gap_dv_plain/d = new
	var/err = 0
	try
		d.vars["type"] = /datum/gap_dv_a
	catch(var/exception/e)
		err = 1
	return "err=[err]|type=[d.type]"

// @cov ref:/datum/var/parent_type
// @note parent_type returns null when parent is DMB class index 0
/proc/t3()
	var/datum/gap_dv_b/d = new
	return "[d.parent_type]"

// @cov ref:/datum/var/tag
// @note empty string tag "" incorrectly indexed by locate("")
/proc/t6()
	var/datum/gap_dv_plain/d = new
	d.tag = ""
	return "[isnull(locate(""))]"

// @cov ref:/datum/proc/del
// @note calling ..() inside /datum/Del emits unimplemented built-in proc diagnostic
/proc/t7()
	var/datum/gap_dv_b/b = new
	del(b)
	return "[isnull(b)]"
