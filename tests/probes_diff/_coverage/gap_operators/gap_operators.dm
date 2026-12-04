/datum/gap_op_callee
	var/name = "orig"
	proc/check_all()
		var/ct = "ERR"
		try
			ct = "[callee.type]"
		catch(var/exception/e1)
			ct = "ERR"
		var/ci = istype(callee, /callee)
		name = "orig"
		var/err = 0
		var/c_dyn = callee
		try
			c_dyn:name = "mut"
		catch(var/exception/e2)
			err = 1
		return "[ct]|[ci]|err=[err]|src_name=[name]"

// @cov ref:/proc/var/callee
// @note callee.type missing, istype(/callee) false, callee.name= overwrites src.name
/proc/t6()
	var/datum/gap_op_callee/c = new
	return c.check_all()
