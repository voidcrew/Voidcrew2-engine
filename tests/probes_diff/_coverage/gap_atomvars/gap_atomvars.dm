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
