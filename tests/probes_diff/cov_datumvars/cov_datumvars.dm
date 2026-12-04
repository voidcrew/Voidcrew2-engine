var/global/cov_dv_log = ""

// Declare /datum/cov_dv_a first so it takes DMB class index 0, exercising
// parent_type resolution when a parent lives at class index 0.
/datum/cov_dv_a
	var/x = 10
	var/tmp/tx = 20
	var/y = "hi"

	New(nx = 10)
		..()
		x = nx

	Del()
		cov_dv_log += "Del([x]);"
		..()

	Write(savefile/F)
		..()
		F["extra"] << x + 1

	Read(savefile/F)
		..()
		var/e
		F["extra"] >> e
		y = "read:[e]"

	Topic(href, href_list)
		return "topic:[href]:[href_list["k"]]"

/datum/cov_dv_b
	parent_type = /datum/cov_dv_a
	x = 50

	New(nx = 50)
		..(nx + 1)

/datum/cov_dv_plain
	var/a = 1
	var/b = 2

/datum/cov_dv_selfdel
	New()
		del(src)

/obj/cov_dv_obj
	name = "dv_obj"

/turf/cov_dv_turf
	name = "dv_turf"

/mob/cov_dv_mob
	name = "dv_mob"

// @cov ref:/datum/var/type
/proc/t1()
	var/datum/cov_dv_b/d = new
	var/list/L = list(1)
	var/T = /datum/cov_dv_b
	return "[d.type]|[T:type]|[L.type]|[initial(d.type)]"

// @cov ref:/datum/var/parent_type ref:/obj/var/parent_type ref:/turf/var/parent_type ref:/mob/var/parent_type
/proc/t2()
	var/datum/cov_dv_b/d = new
	var/obj/cov_dv_obj/o = new
	var/mob/cov_dv_mob/m = new
	var/TT = /turf/cov_dv_turf
	var/err = 0
	try
		d.vars["parent_type"] = /datum
	catch(var/exception/e)
		err = 1
	var/image/I = image(null)
	return "[d.parent_type]|[o.parent_type]|[TT:parent_type]|[m.parent_type]|[I.parent_type]|[/image::parent_type]|err=[err]"

// @cov ref:/datum/var/vars
/proc/t3()
	var/datum/cov_dv_a/d = new(42)
	var/r1 = d.vars["x"]
	d.vars["x"] = 77
	var/r2 = d.x
	var/same = (d.vars == d.vars)
	var/self_v = (d.vars["vars"] == d.vars)
	var/has_x = ("x" in d.vars)
	var/err = 0
	try
		d.vars["vars"] = list()
	catch(var/exception/e)
		err = 1
	return "[r1]|[r2]|[same]|[self_v]|[has_x]|[d.vars.len > 0]|err=[err]"

// @cov ref:/datum/var/tag
/proc/t4()
	var/datum/cov_dv_plain/d = new
	d.tag = "cov_unique_tag_1"
	var/f1 = (locate("cov_unique_tag_1") == d)
	var/f2 = (locate("\[cov_unique_tag_1]") == d)
	d.tag = null
	var/f3 = isnull(locate("cov_unique_tag_1"))
	return "[f1]|[f2]|[f3]"

// @cov ref:/datum/proc/new ref:/datum/proc/del
/proc/t5()
	cov_dv_log = ""
	var/datum/cov_dv_b/b = new(15)
	var/x_after_new = b.x
	del(b)
	var/datum/cov_dv_selfdel/sd = new
	return "[x_after_new]|[isnull(b)]|[cov_dv_log]|[isnull(sd)]"

// @cov ref:/datum/proc/write ref:/datum/proc/read ref:/savefile/operator/%3e%3e
/proc/t6()
	var/p = "cov_dv_test.sav"
	if (fexists(p))
		fdel(p)
	var/datum/cov_dv_a/d = new(88)
	d.tx = 999
	var/savefile/F = new(p)
	F["item"] << d
	F["num"] << 123
	del(F)
	var/savefile/F2 = new(p)
	var/datum/cov_dv_a/out_d
	var/out_n
	F2["item"] >> out_d
	F2["num"] >> out_n
	del(F2)
	fdel(p)
	return "[istype(out_d, /datum/cov_dv_a)]|[out_d.x]|[out_d.tx]|[out_d.y]|[out_n]"

// @cov ref:/datum/proc/topic
/proc/t7()
	var/datum/cov_dv_a/d = new
	var/datum/cov_dv_plain/p = new
	return "[d.Topic("k=v", list("k" = "v"))]|[isnull(p.Topic("a=1", list("a" = "1")))]"

// @cov ref:/datum/var/vars
/proc/t8()
	var/datum/cov_dv_plain/d = new
	var/v1 = d.vars[1]
	var/oob = 0
	try
		var/tmp = d.vars[999]
		oob = !isnull(tmp)
	catch(var/exception/e1)
		oob = 1
	var/w1 = 0
	try
		d.vars[1] = "z"
	catch(var/exception/e2)
		w1 = 1
	return "[isnull(v1) ? "null" : "ok"]|[v1 in d.vars]|oob=[oob]|w1=[w1]"

// @cov ref:/datum/var/vars
/proc/t9()
	var/datum/cov_dv_plain/d = new
	var/e_add = 0
	var/e_cut = 0
	var/e_rem = 0
	var/e_len = 0
	try
		d.vars.Add("bogus")
	catch(var/exception/e1)
		e_add = 1
	try
		d.vars.Cut()
	catch(var/exception/e2)
		e_cut = 1
	try
		d.vars.Remove("a")
	catch(var/exception/e3)
		e_rem = 1
	try
		d.vars.len = 0
	catch(var/exception/e4)
		e_len = 1
	return "add=[e_add]|cut=[e_cut]|rem=[e_rem]|len=[e_len]"

// @cov ref:/datum/var/type ref:/datum/var/tag
/proc/t10()
	var/vector/V = vector(1, 2)
	var/alist/A = alist()
	var/datum/cov_dv_plain/d = new
	var/type_err = 0
	try
		d.vars["type"] = /datum/cov_dv_a
	catch(var/exception/e)
		type_err = 1
	d.tag = ""
	return "[V.type]|[A.type]|err=[type_err]|type=[d.type]|empty=[isnull(locate(""))]|tagnull=[isnull(d.tag)]"
