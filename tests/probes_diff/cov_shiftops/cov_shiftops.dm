/datum/shift_box
	var/v = 6
	var/last
	proc/operator<<(other)
		last = other
		return "SHL:[v]:[other]"
	proc/operator>>(other)
		return "SHR:[v]:[other]"
	proc/operator<(other)
		return v < other ? 9 : 0
	proc/operator>(other)
		return v > other ? 7 : 0
	proc/operator<=(other)
		return v <= other ? 4 : 0
	proc/operator>=(other)
		return v >= other ? 3 : 0
	proc/operator~=(other)
		return v == other ? 5 : 0
	proc/operator%%(other)
		return (v + other) * 3

// @cov ref:/operator/overload ref:/operator/%3c%3c
/proc/t1()
	var/datum/shift_box/b = new
	return "[b << 7]"

// @cov ref:/operator/overload ref:/operator/%3e%3e
/proc/t2()
	var/datum/shift_box/b = new
	return "[b >> 2]"

// @cov ref:/operator/%3c%3c/output
/proc/t3()
	var/datum/shift_box/b = new
	b << 123
	var/first = b.last
	b << "item [4]"
	return "[first]|[b.last]"

// @cov ref:/operator/overload
/proc/t4()
	var/datum/shift_box/b = new
	return "[b < 10]|[b > 2]|[b <= 6]|[b >= 6]|[b ~= 6]|[b ~= 9]|[b ~! 6]|[b ~! 9]|[b %% 2]"

