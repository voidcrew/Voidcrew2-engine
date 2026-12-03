/world
	hub = "Rustyond.WorldConfigProbe"

/world/IsBanned(key, address, computer_id, type)
	return ..()

/proc/t1()
	var/key = "rustyondprobeban"
	world.SetConfig("APP/ban", key, "reason=fixture;message=Probe+only")
	var/list/hit = world.IsBanned("Rustyond Probe Ban", "192.0.2.10", "fixture", "seeker")
	var/list/miss = world.IsBanned("Rustyond Probe Other", "127.0.0.1", "another", "seeker")
	var/out = "[world.GetConfig("ban", key)]|[islist(hit)]|[hit?["reason"]]|[hit?["message"]]|[hit?["ckey"]]|[isnull(miss)]"
	world.SetConfig("APP/ban", key, null)
	return "[out]|[isnull(world.IsBanned(key))]"
