/world
	hub = "Rustyond.WorldConfigProbe"

// Use APP to isolate the fixture's writes in its DMB directory.
/proc/t1()
	var/key = "rustyondprobeadmin"
	world.SetConfig("APP/admin", key, "role=admin")
	var/list/names = world.GetConfig("admin")
	var/out = "[key in names]|[world.GetConfig("admin", key)]"
	world.SetConfig("APP/admin", key, null)
	return "[out]|[isnull(world.GetConfig("admin", key))]"

/proc/t2()
	try
		world.GetConfig("APP/admin", "probe")
	catch(var/exception/e)
		return e.name
	return "returned"
