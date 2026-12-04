/mob/gap_mc_preset
	key = "Alice Smith"

// @cov ref:/mob/var/key ref:/mob/var/ckey
// @note compile-time key default does not initialize mob.key/mob.ckey
/proc/t1()
	var/mob/gap_mc_preset/m = new
	return "key=[m.key]|ckey=[isnull(m.ckey) ? "null" : m.ckey]"
