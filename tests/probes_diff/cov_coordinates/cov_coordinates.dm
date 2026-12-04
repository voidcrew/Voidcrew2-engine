/obj/coordinate_probe

// @cov ref:/atom/var/x ref:/atom/var/y ref:/atom/var/z
/proc/t1()
	var/obj/coordinate_probe/o = new(locate(1, 1, 1))
	o.x = 4
	o.y = 3
	return "[o.x],[o.y],[o.z]|[o.loc == locate(4, 3, 1)]"

// @cov ref:/atom/var/z
/proc/t2()
	var/obj/o = new(locate(2, 2, 1))
	o.vars["z"] = 2
	return "[o.loc == locate(2, 2, 2)]|[o in locate(2, 2, 2).contents]"

// @cov ref:/atom/var/x
/proc/t3()
	var/obj/o = new(locate(2, 2, 1))
	o.x = 99
	var/obj/box = new(locate(3, 3, 1))
	var/obj/child = new(box)
	child.x = 2
	return "outside=[isnull(o.loc)]|nested=[child.loc == box]|child=[child.x],[child.y],[child.z]"

// @cov ref:/atom/var/x ref:/atom/var/y ref:/atom/var/z
/proc/t4()
	var/obj/n = new
	n.x = 2
	var/a = "[n.x],[n.y],[n.z]"
	n.y = 3.9
	var/b = "[n.x],[n.y],[n.z]"
	n.x = "bad"
	var/c = "[isnull(n.loc)]"
	return "[a]|[b]|[c]"
