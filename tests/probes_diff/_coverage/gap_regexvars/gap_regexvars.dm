// @cov ref:/regex/var/next
// @note writing R.next = 1 does not rewind cursor and explicit Start is overridden
/proc/t1()
	var/regex/r = regex("\\d+", "g")
	var/p1 = r.Find("a11b222c")
	r.next = 1
	var/p2 = r.Find("a11b222c")
	var/p3 = r.Find("a11b222c", 1)
	return "p1=[p1]|after_reset=[p2]|explicit_start=[p3]"
