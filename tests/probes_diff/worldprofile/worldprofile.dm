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

/proc/t5()
	return "[isnull(world.Profile(PROFILE_STOP, "bogus", "json"))]|[isnull(world.Profile(PROFILE_STOP, "proc", "json"))]"

/proc/t6()
	return "[islist(world.Profile(PROFILE_STOP, null, "JSON"))]|[istext(world.Profile(PROFILE_STOP, null, "json"))]"

/proc/t7()
	var/list/rows = world.Profile(PROFILE_RESTART, "SeNdMaPs", null)
	return "[islist(rows)]|[jointext(rows,"|",1,4)]|[length(rows)]"

/proc/t8()
	world.Profile(PROFILE_RESTART)
	profile_fixture_work(1)
	world.Profile(PROFILE_CLEAR)
	profile_fixture_work(2)
	var/list/rows = json_decode(world.Profile(PROFILE_STOP, null, "json"))
	for(var/list/row in rows)
		if(findtext(row["name"], "profile_fixture_work"))
			return row["calls"]
	return "missing"

/proc/t9()
	return "[isnull(world.Profile(258))]|[islist(world.Profile(257))]"

/proc/t10()
	world.Profile(PROFILE_RESTART)
	profile_fixture_work(1)
	profile_fixture_work(2)
	var/list/total = json_decode(world.Profile(PROFILE_STOP, null, "json"))
	var/list/average = json_decode(world.Profile(PROFILE_STOP | PROFILE_AVERAGE, null, "json"))
	for(var/list/a in total)
		if(findtext(a["name"], "profile_fixture_work"))
			for(var/list/b in average)
				if(b["name"] == a["name"])
					return "[a["calls"] == b["calls"]]|[abs(a["self"] - b["self"] * 2) < 0.000001][abs(a["total"] - b["total"] * 2) < 0.000001][abs(a["real"] - b["real"] * 2) < 0.000001][abs(a["over"] - b["over"] * 2) < 0.000001]"
	return "missing"

/proc/t11()
	var/result = world.Profile(PROFILE_STOP, "json")
	return "[isnull(result)]|[istext(result)]"
