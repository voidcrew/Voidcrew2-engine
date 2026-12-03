// The game wraps Profile and forwards named arguments to its native parent.
/world/Profile(command, type, format)
	return ..()

/proc/profile_fixture_work(value)
	return value + 1

/proc/t1()
	return "[PROFILE_STOP]|[PROFILE_CLEAR]|[PROFILE_AVERAGE]|[isnull(world.Profile(PROFILE_RESTART))]"

/proc/t2()
	world.Profile(PROFILE_RESTART)
	profile_fixture_work(1)
	profile_fixture_work(2)
	var/list/rows = world.Profile(PROFILE_STOP)
	var/calls
	for(var/i = 7; i <= length(rows); i += 6)
		if(findtext(rows[i], "profile_fixture_work"))
			calls = rows[i+5]
	return "[jointext(rows, "|", 1, 7)]/[calls]"

/proc/t3()
	world.Profile(PROFILE_RESTART)
	profile_fixture_work(1)
	var/json = world.Profile(PROFILE_REFRESH, format="json")
	var/list/rows = istext(json) ? json_decode(json) : list()
	for(var/list/row in rows)
		if(findtext(row["name"], "profile_fixture_work"))
			return "[row["name"]]|[row["calls"]]|[isnum(row["self"])][isnum(row["total"])][isnum(row["real"])][isnum(row["over"])]"
	return "missing"

/proc/t4()
	world.Profile(PROFILE_RESTART, type="sendmaps")
	var/list/rows = world.Profile(PROFILE_REFRESH, type="sendmaps")
	return "[jointext(rows, "|", 1, 4)]|[istext(world.Profile(PROFILE_STOP, type="sendmaps", format="json"))]"
