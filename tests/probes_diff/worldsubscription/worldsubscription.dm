/proc/t1()
	var/free = world.IsSubscribed(null)
	return "[isnull(free)]|[isnum(free)]|[free]"

/proc/t2()
	var/v = world.IsSubscribed(null, "BYOND")
	return "[isnull(v)]|[isnum(v)]|[v]"
