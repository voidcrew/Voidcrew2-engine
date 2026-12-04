/proc/cov_rx_cb(m, g1)
	return "[uppertext(g1)]"

// @cov ref:/regex/var/name ref:/regex/var/flags
/proc/t1()
	var/regex/r = regex("a(b+)c", "ig")
	var/n1 = r.name
	var/f1 = r.flags
	r.name = "changed"
	r.flags = ""
	var/hit = r.Find("xABBCy")
	return "[n1]|[f1]|[r.name]|[r.flags]|[hit]"

// @cov ref:/regex/var/match ref:/regex/var/group ref:/regex/var/index
/proc/t2()
	var/regex/r = regex("(\[a-z]+)=(\\d+)")
	var/pre = "[isnull(r.match)]|[isnull(r.group)]|[isnull(r.index)]"
	var/pos = r.Find("foo=12 bar=34")
	var/m1 = r.match
	var/g1 = r.group ? "[r.group.len]:[r.group[1]]:[r.group[2]]" : "null"
	var/i1 = r.index
	return "[pre]|[pos]|[m1]|[g1]|[i1]"

// @cov ref:/regex/var/group
/proc/t3()
	var/regex/r = regex("a(b*)c")
	r.Find("ac")
	var/v = r.group ? r.group[1] : "NOGROUP"
	return "[isnull(v) ? "NULL" : "STR:[length(v)]"]"

// @cov ref:/regex/var/match ref:/regex/var/index
/proc/t4()
	var/regex/r = regex("abc")
	r.Find("123abc")
	var/miss = r.Find("zzz")
	return "miss=[miss]|match=[isnull(r.match) ? "null" : r.match]|idx=[isnull(r.index) ? "null" : r.index]"

// @cov ref:/regex/var/next
/proc/t5()
	var/regex/r = regex("\\d+", "g")
	var/p1 = r.Find("a11b222c")
	var/n1 = r.next
	var/p2 = r.Find("a11b222c")
	var/n2 = r.next
	var/p3 = r.Find("a11b222c")
	var/n3 = isnull(r.next)
	return "[p1],[n1]|[p2],[n2]|[p3],[n3]"

// @cov ref:/regex/var/match ref:/regex/var/group ref:/regex/var/index
/proc/t6()
	var/regex/r = regex("a(\\w)")
	var/res = r.Replace("xay", /proc/cov_rx_cb)
	return "[res]|idx=[r.index]|next=[r.next]"

// @cov ref:/regex/var/next
/proc/t7()
	var/regex/r = regex("\\d+", "g")
	var/p1 = r.Find("a11b222c")
	r.next = 1
	var/p2 = r.Find("a11b222c")
	var/p3 = r.Find("a11b222c", 1)
	return "p1=[p1]|after_reset=[p2]|explicit_start=[p3]"

// @cov ref:/regex/var/next
/proc/t8()
	var/regex/r = regex("x", "g")
	r.Find("xx..x")
	r.next = 4
	var/forward = r.Find("xx..x")
	r.next = null
	var/rewind = r.Find("xx..x")
	r.next = 5
	var/new_text = r.Find("xx")
	return "[forward]|[rewind]|[new_text]"
