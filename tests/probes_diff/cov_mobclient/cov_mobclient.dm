/mob/cov_mc_mob
	name = "m"

// @cov ref:/mob/var/key ref:/mob/var/ckey
/proc/t1()
	var/mob/cov_mc_mob/a = new
	var/mob/cov_mc_mob/b = new
	a.key = "Alice Smith!"
	var/r1 = "[a.key]|[a.ckey]"
	b.ckey = "alicesmith"
	var/r2 = "[isnull(a.key)]|[isnull(a.ckey)]|[b.key]|[b.ckey]"
	b.key = ""
	var/r3 = "[isnull(b.key)]|[isnull(b.ckey)]"
	return "[r1]|[r2]|[r3]"

// @cov ref:/client/var/dir ref:/client/var/color ref:/client/var/gender ref:/client/var/show_popup_menus
/proc/t2()
	return "dir=[isnull(/client::dir) ? "null" : /client::dir]|col=[isnull(/client::color) ? "null" : /client::color]|gen=[isnull(/client::gender) ? "null" : /client::gender]|pop=[/client::show_popup_menus]"
