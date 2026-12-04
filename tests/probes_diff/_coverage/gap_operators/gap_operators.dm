/datum/gap_op_box
	var/v = 6
	var/const/c = 33
	var/static/s = 100

	proc/operator<<(other)
		return "SHL:[v]:[other]"

	proc/operator>>(other)
		return "SHR:[v]:[other]"

	proc/operator<(other)
		return v < other ? 9 : 8

	proc/operator~=(other)
		return v == other ? 5 : 4

	proc/operator%%(other)
		return (v + other) * 3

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

/proc/gap_args_resize(a, b)
	var/err = 0
	try
		args.len = 3
		args[3] = b * 100
	catch(var/exception/e)
		err = 1
	return "err=[err]|len=[args.len]"

// @cov ref:/operator/overload ref:/operator/%3c%3c
// @note operator<< overload not invoked
/proc/t1()
	var/datum/gap_op_box/b = new
	return "[b << 7]"

// @cov ref:/operator/overload ref:/operator/%3e%3e
// @note operator>> overload not invoked
/proc/t2()
	var/datum/gap_op_box/b = new
	return "[b >> 2]"

// @cov ref:/operator/overload
// @note comparison (<), equivalence (~=), and float-mod (%%) overloads not invoked
/proc/t3()
	var/datum/gap_op_box/b = new
	return "[b < 10]|[b ~= 6]|[b %% 2]"

// @cov ref:/proc/var/callee
// @note callee.type missing, istype(/callee) false, callee.name= overwrites src.name
/proc/t6()
	var/datum/gap_op_callee/c = new
	return c.check_all()

// @cov ref:/proc/var/args
// @note args.len resize accepted without DD runtime error
/proc/t7()
	return gap_args_resize(2, 3)
