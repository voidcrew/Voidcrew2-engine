/area/gap_av_a
/turf/gap_av_floor
	density = 0

/obj/gap_av_item
	name = "box"
	alpha = 200

/mob/gap_av_mob
	name = "hero"
	gender = MALE

// @cov ref:/atom/var/x ref:/atom/var/y ref:/atom/var/z
// @note writing movable.x / movable.y should relocate the movable
/proc/t1()
	var/obj/gap_av_item/o = new(locate(1, 1, 1))
	o.x = 4
	o.y = 3
	return "[o.x],[o.y],[o.z]|[o.loc == locate(4, 3, 1)]"

// @cov ref:/atom/var/contents
// @note turf.contents.Add / alias / identity (live special list vs snapshot)
/proc/t2()
	var/turf/t = locate(2, 4, 1)
	var/obj/gap_av_item/a = new
	var/obj/gap_av_item/b = new
	t.contents.Add(a)
	var/after_add = (a.loc == t)
	var/list/alias = t.contents
	alias += b
	var/after_alias = (b.loc == t)
	var/same = (t.contents == t.contents)
	t.contents.Remove(a)
	var/after_rem = isnull(a.loc)
	return "add=[after_add]|alias=[after_alias]|same=[same]|rem=[after_rem]"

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
