/area/gap_av_a
/turf/gap_av_floor
	density = 0

/obj/gap_av_item
	name = "box"
	alpha = 200

/mob/gap_av_mob
	name = "hero"
	gender = MALE

// @cov ref:/atom/var/gender
// @note pronoun text macros (\he \his \himself) dropped by dm_format_str
/proc/t3()
	var/mob/gap_av_mob/m = new(locate(1, 2, 1))
	m.gender = FEMALE
	return "[m] waves \his hand and \he smiles at \himself."

// @cov ref:/atom/var/appearance ref:/datum/var/vars
// @note atom.vars["appearance"] read and write bypasses appearance hooks
/proc/t4()
	var/obj/gap_av_item/a = new(locate(2, 5, 1))
	a.name = "via_vars"
	a.alpha = 111
	var/obj/gap_av_item/b = new(locate(3, 5, 1))
	var/app = a.vars["appearance"]
	b.vars["appearance"] = app
	return "nonnull=[!isnull(app)]|[b.name]|[b.alpha]"
