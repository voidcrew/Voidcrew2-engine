// Readable verb/proc settings on /procpath and /callee.
// Probes name, desc, category, hidden, invisibility, popup_menu, instant, src,
// background, waitfor on verbs and procs that set and do not set each.

/world
	name = "verbsettings probe"
	tick_lag = 1

/mob/verb/plain_verb()
/mob/proc/plain_proc()
/proc/global_proc()

/mob/verb/named_verb()
	set name = "Custom Name"

/mob/verb/dot_name_verb()
	set name = ".dotcmd"

/mob/verb/desc_verb()
	set desc = "Custom Desc"

/mob/verb/empty_desc_verb()
	set desc = ""

/mob/verb/cat_verb()
	set category = "Custom Cat"

/mob/verb/empty_cat_verb()
	set category = ""

/mob/verb/null_cat_verb()
	set category = null

/mob/verb/hidden1_verb()
	set hidden = 1

/mob/verb/hidden0_verb()
	set hidden = 0

/mob/verb/invis50_verb()
	set invisibility = 50

/mob/verb/invis0_verb()
	set invisibility = 0

/mob/verb/invis1_verb()
	set invisibility = 1

/mob/verb/invis_neg1_verb()
	set invisibility = -1

/mob/verb/invis100_verb()
	set invisibility = 100

/mob/verb/invis101_verb()
	set invisibility = 101

/mob/verb/invis127_verb()
	set invisibility = 127

/mob/verb/invis128_verb()
	set invisibility = 128

/mob/verb/invis200_verb()
	set invisibility = 200

/proc/callee_invis50()
	set invisibility = 50
	return read_callee(callee)

/proc/callee_invis0()
	set invisibility = 0
	return read_callee(callee)

/mob/verb/popup0_verb()
	set popup_menu = 0

/mob/verb/popup1_verb()
	set popup_menu = 1

/mob/verb/instant1_verb()
	set instant = 1

/mob/verb/instant0_verb()
	set instant = 0

/mob/verb/bg1_verb()
	set background = 1

/mob/verb/wf0_verb()
	set waitfor = 0

/mob/verb/src_usr_verb()
	set src = usr

/mob/verb/src_view_verb()
	set src in view(1)

/obj/verb/obj_plain_verb()
/turf/verb/turf_plain_verb()
/area/verb/area_plain_verb()
/client/verb/client_plain_verb()

/mob/verb/combo_verb()
	set name = "Combo"
	set desc = "ComboDesc"
	set category = null
	set hidden = 1
	set invisibility = 25
	set popup_menu = 0
	set instant = 1
	set background = 1
	set waitfor = 0
	set src in oview(2)

/client/verb/keydown_like()
	set name = "keyDown"
	set category = null
	set hidden = 1
	set instant = 1

/proc/callee_cat_null()
	set name = "CalleeNull"
	set desc = "CalleeDesc"
	set category = null
	set hidden = 1
	return read_callee(callee)

/proc/callee_plain()
	return read_callee(callee)

/proc/callee_cat_set()
	set category = "CatX"
	set desc = ""
	return read_callee(callee)

/proc/shape(v)
	if(isnull(v))
		return "null"
	if(istext(v))
		return "str:[v]"
	if(isnum(v))
		return "num:[v]"
	if(ispath(v))
		return "path:[v]"
	return "other:[v]"

/datum/var_names
	var/hidden
	var/popup_menu
	var/instant
	var/background
	var/nonexistent_xyz

/proc/read_one(P, field)
	try
		switch(field)
			if("name") return shape(P:name)
			if("desc") return shape(P:desc)
			if("category") return shape(P:category)
			if("hidden") return shape(P:hidden)
			if("invisibility") return shape(P:invisibility)
			if("popup_menu") return shape(P:popup_menu)
			if("instant") return shape(P:instant)
			if("background") return shape(P:background)
			if("nonexistent_xyz") return shape(P:nonexistent_xyz)
			if("type") return shape(P:type)
			if("vars") return shape(P:vars)
	catch(var/exception/e)
		return "ERR:[e.name]"
	return "NONE"

/proc/read_all(P)
	var/list/fields = list("name", "desc", "category", "hidden", "invisibility", "popup_menu", "instant", "background")
	var/list/out = list()
	for(var/f in fields)
		out += "[f]=[read_one(P, f)]"
	return jointext(out, "|")

/proc/read_callee(C)
	var/list/fields = list("name", "desc", "category", "hidden", "invisibility", "popup_menu", "instant", "background")
	var/list/out = list()
	for(var/f in fields)
		out += "[f]=[read_one(C, f)]"
	return jointext(out, "|")

/proc/t1()
	return read_all(/mob/verb/plain_verb)
/proc/t2()
	return read_all(/mob/proc/plain_proc)
/proc/t3()
	return read_all(/proc/global_proc)
/proc/t4()
	return read_all(/mob/verb/named_verb)
/proc/t5()
	return read_all(/mob/verb/dot_name_verb)
/proc/t6()
	return read_all(/mob/verb/desc_verb)
/proc/t7()
	return read_all(/mob/verb/empty_desc_verb)
/proc/t8()
	return read_all(/mob/verb/cat_verb)
/proc/t9()
	return "[read_one(/mob/verb/plain_verb, "type")]|[read_one(/mob/verb/plain_verb, "vars")]"
/proc/t10()
	return read_all(/mob/verb/empty_cat_verb)
/proc/t11()
	return read_all(/mob/verb/null_cat_verb)
/proc/t12()
	return read_all(/mob/verb/hidden1_verb)
/proc/t13()
	return read_all(/mob/verb/hidden0_verb)
/proc/t14()
	return read_all(/mob/verb/invis50_verb)
/proc/t15()
	return read_all(/mob/verb/invis0_verb)
/proc/t16()
	return read_all(/mob/verb/popup0_verb)
/proc/t17()
	return read_all(/mob/verb/popup1_verb)
/proc/t18()
	return read_all(/mob/verb/instant1_verb)
/proc/t19()
	return read_all(/mob/verb/instant0_verb)
/proc/t20()
	return read_all(/mob/verb/bg1_verb)
/proc/t21()
	return read_all(/mob/verb/wf0_verb)
/proc/t22()
	return read_all(/mob/verb/src_usr_verb)
/proc/t23()
	return read_all(/mob/verb/src_view_verb)
/proc/t24()
	return read_all(/obj/verb/obj_plain_verb)
/proc/t25()
	return read_all(/turf/verb/turf_plain_verb)
/proc/t26()
	return read_all(/area/verb/area_plain_verb)
/proc/t27()
	return read_all(/client/verb/client_plain_verb)
/proc/t28()
	return read_all(/mob/verb/combo_verb)
/proc/t29()
	return read_all(/client/verb/keydown_like)
/proc/t30()
	return callee_plain()
/proc/t31()
	return callee_cat_null()
/proc/t32()
	return callee_cat_set()
/proc/t33()
	return "[read_one(/mob/verb/invis1_verb, "invisibility")]|[read_one(/mob/verb/invis_neg1_verb, "invisibility")]|[read_one(/mob/verb/invis100_verb, "invisibility")]|[read_one(/mob/verb/invis101_verb, "invisibility")]|[read_one(/mob/verb/invis127_verb, "invisibility")]|[read_one(/mob/verb/invis128_verb, "invisibility")]|[read_one(/mob/verb/invis200_verb, "invisibility")]"
/proc/t34()
	return "[read_one(/mob/verb/plain_verb, "nonexistent_xyz")]|[callee_invis50()]|[callee_invis0()]"
/proc/t35()
	var/P = /mob/verb/plain_verb
	var/T = P:type
	return "[istext(P)]|[ispath(P)]|[istext(T)]|[ispath(T)]|[T == P]|[T == "/mob/verb/plain_verb"]"

/mob/vord/verb/m1()
	set name = "M1"
/mob/vord/verb/m2()
	set name = "M2"
/mob/vord/sub/m1()
	return ..()
/mob/vord/sub/verb/s1()
	set name = "S1"
/mob/vord/sub/verb/s2()
	set name = "S2"
/mob/vord/proc/dyn1()
	set name = "D1"
/mob/vord/proc/dyn2()
	set name = "D2"

/proc/vpaths(list/L)
	var/list/out = list()
	for(var/P in L)
		out += "[P]"
	return jointext(out, ",")

/proc/t36()
	var/mob/vord/sub/M = new
	var/init = vpaths(M.verbs)
	M.verbs += list(/mob/vord/proc/dyn1, /mob/vord/proc/dyn2)
	var/after_plus = vpaths(M.verbs)
	M.verbs += /mob/vord/proc/dyn1
	var/after_dup = vpaths(M.verbs)
	return "[init]|[after_plus]|[after_dup]"

/proc/t37()
	var/mob/vord/M = new
	M.verbs.Add(/mob/vord/proc/dyn1)
	M.verbs |= /mob/vord/proc/dyn2
	M.verbs -= /mob/vord/verb/m1
	return vpaths(M.verbs)
