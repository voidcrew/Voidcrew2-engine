// Text conversion for datums, atoms, areas, turfs, lists, images and types
// with name unset/null/""/set across "[x]", "\the [x]", "\a [x]", text(), json_encode().

/world
	name = "textconv probe"
	tick_lag = 1

/datum/no_name_var
/datum/null_name
	var/name
/datum/empty_name
	var/name = ""
/datum/lower_name
	var/name = "widget"
/datum/upper_name
	var/name = "Widget"
/datum/num_name
	var/name = 42
/datum/zero_name
	var/name = 0
/datum/path_name
	var/name = /datum/no_name_var
/datum/proper_name
	var/name = "\proper widget"
/datum/improper_name
	var/name = "\improper Widget"

/obj/def_name
/obj/null_name
	name = null
/obj/empty_name
	name = ""
/obj/set_lower
	name = "crate"
/obj/set_upper
	name = "Crate"

/mob/def_name
/mob/null_name
	name = null
/mob/empty_name
	name = ""
/mob/set_lower
	name = "hero"
/mob/set_upper
	name = "Hero"

/turf/def_name
/turf/null_name
	name = null
/turf/empty_name
	name = ""
/turf/set_lower
	name = "floor"
/turf/set_upper
	name = "Floor"

/area/def_name
/area/null_name
	name = null
/area/empty_name
	name = ""
/area/set_lower
	name = "room"
/area/set_upper
	name = "Room"

/proc/conv(x)
	var/list/assoc = list()
	assoc[x] = 1
	return "s=[x]|the=\the [x]|a=\a [x]|txt=[text("[]", x)]|tthe=[text("\the []", x)]|je=[json_encode(x)]|jl=[json_encode(list(x))]|jk=[json_encode(assoc)]"

/proc/t1()
	return conv(new /datum/no_name_var)
/proc/t2()
	return conv(new /datum/null_name)
/proc/t3()
	return conv(new /datum/empty_name)
/proc/t4()
	return conv(new /datum/lower_name)
/proc/t5()
	return conv(new /datum/upper_name)
/proc/t6()
	return conv(new /datum/num_name)
/proc/t7()
	return conv(new /datum/zero_name)
/proc/t8()
	return conv(new /datum/path_name)
/proc/t9()
	return conv(new /datum/proper_name)
/proc/t10()
	return conv(new /datum/improper_name)

/proc/t11()
	return conv(new /obj/def_name)
/proc/t12()
	return conv(new /obj/null_name)
/proc/t13()
	return conv(new /obj/empty_name)
/proc/t14()
	return conv(new /obj/set_lower)
/proc/t15()
	return conv(new /obj/set_upper)
/proc/t16()
	var/obj/O = new /obj/def_name
	O.name = 7
	return conv(O)

/proc/t17()
	return conv(new /mob/def_name)
/proc/t18()
	return conv(new /mob/null_name)
/proc/t19()
	return conv(new /mob/empty_name)
/proc/t20()
	return conv(new /mob/set_lower)
/proc/t21()
	return conv(new /mob/set_upper)

/proc/t22()
	return conv(locate(1, 1, 1))
/proc/t23()
	return conv(locate(2, 1, 1))
/proc/t24()
	return conv(locate(3, 1, 1))
/proc/t25()
	return conv(locate(4, 1, 1))
/proc/t26()
	return conv(locate(5, 1, 1))

/proc/t27()
	var/turf/T = locate(1, 1, 1)
	return conv(T.loc)
/proc/t28()
	var/turf/T = locate(2, 1, 1)
	return conv(T.loc)
/proc/t29()
	var/turf/T = locate(3, 1, 1)
	return conv(T.loc)
/proc/t30()
	var/turf/T = locate(4, 1, 1)
	return conv(T.loc)
/proc/t31()
	var/turf/T = locate(5, 1, 1)
	return conv(T.loc)

/proc/t32()
	var/image/I = image(null)
	return conv(I)
/proc/t33()
	var/image/I = image(null)
	I.name = null
	return conv(I)
/proc/t34()
	var/image/I = image(null)
	I.name = ""
	return conv(I)
/proc/t35()
	var/image/I = image(null)
	I.name = "spark"
	return conv(I)
/proc/t36()
	var/image/I = image(null)
	I.name = "Spark"
	return conv(I)

/proc/t37()
	var/list/L = list()
	return "s=[L]|the=\the [L]|a=\a [L]|txt=[text("[]", L)]|tthe=[text("\the []", L)]|je=[json_encode(L)]"
/proc/t38()
	var/list/L = list(1, 2)
	return "s=[L]|the=\the [L]|a=\a [L]|txt=[text("[]", L)]|tthe=[text("\the []", L)]|je=[json_encode(L)]"
/proc/t39()
	return conv(/datum/no_name_var)
/proc/t40()
	return conv(/obj/set_lower)
/proc/t41()
	return conv(/turf/set_lower)
/proc/t42()
	return conv(/area/set_lower)
/proc/t43()
	return conv(/client)
/proc/t44()
	return conv(/list)
/proc/t45()
	return conv(/image)
/proc/t46()
	return conv(/proc/t1)
/proc/t47()
	var/datum/null_name/D = new
	D.name = "later"
	D.name = null
	return conv(D)
/proc/t48()
	var/obj/set_lower/O = new
	O.name = null
	return conv(O)
/proc/t49()
	var/obj/set_lower/O = new
	O.name = ""
	return conv(O)
/proc/t50()
	var/image/I = image(null)
	I.name = 7
	return conv(I)
/proc/t51()
	var/mutable_appearance/M = new
	return conv(M)
/proc/t52()
	var/mutable_appearance/M = new
	M.name = null
	return conv(M)
/proc/t53()
	var/mutable_appearance/M = new
	M.name = ""
	return conv(M)
/proc/t54()
	var/mutable_appearance/M = new
	M.name = "overlay"
	return conv(M)
/proc/t55()
	var/mutable_appearance/M = new
	M.name = "Overlay"
	return conv(M)
/proc/t56()
	var/mutable_appearance/M = new
	M.name = 7
	return conv(M)
/proc/t57()
	var/datum/null_name/D = new
	D.name = list(1, 2)
	return conv(D)
