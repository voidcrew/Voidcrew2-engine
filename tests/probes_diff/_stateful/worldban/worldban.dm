// Kept out of the standard differential pass. Stock DreamDaemon stores an APP ban in the user's own
// BYOND cfg/ban.txt and does not drop it in the same run, so its answer alternates from one run to the
// next and every run edits a file outside the repository. Run it by hand, and remove the entry after.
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
