/client
	var/custom_flag = 123
	var/custom_name = "hello"

/mob/gap_mc_preset
	key = "Alice Smith"

// @cov ref:/mob/var/key ref:/mob/var/ckey
// @note compile-time key default does not initialize mob.key/mob.ckey
/proc/t1()
	var/mob/gap_mc_preset/m = new
	return "key=[m.key]|ckey=[isnull(m.ckey) ? "null" : m.ckey]"

// @cov ref:/proc/initial
// @note initial(/client::var) returns null because tag 0x3b is omitted in Var::Initial
/proc/t2()
	return "[initial(/client::custom_flag)]|[initial(/client::custom_name)]"
