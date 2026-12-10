// Comprehensive semantics of del(X) and stale references across object types,
// holder locations, sleeping procs, and ID reuse.
// Each /proc/tN is one check; /world/New writes oracle_delrefs.txt.

/world
	name = "delrefs probe"
	tick_lag = 1
	sleep_offline = 0
	maxx = 3
	maxy = 3
	maxz = 1
	turf = /turf/dr_default
	area = /area/dr_default

var/global/dr_log = ""
var/global/datum/dr_d/g_dat
var/global/obj/dr_o/g_obj
var/global/mob/dr_m/g_mob
var/global/dr_sleep_local_res = ""
var/global/dr_sleep_src_res = ""
var/global/dr_sleep_chain_res = ""

/area/dr_default

/turf/dr_default
	name = "default turf"
	var/val = 10

/turf/dr_default/New()
	dr_log += "DefTurfNew;"
	..()

/turf/dr_custom
	name = "custom turf"
	var/val = 20

/turf/dr_custom/Del()
	dr_log += "CustomTurfDel;"
	..()

/turf/dr_custom/proc/ping()
	return "turf_pong"

/datum/dr_d
	var/name = "d_name"
	var/val = 11

/datum/dr_d/Del()
	dr_log += "DDel([val]);"
	..()

/datum/dr_d/proc/ping()
	return "d_pong"

/datum/dr_d/proc/sleep_on_src()
	set waitfor = 0
	dr_sleep_src_res += "D1;"
	sleep(1)
	dr_sleep_src_res += "D2;"

/datum/dr_other
	var/name = "other_d"
	var/val = 77

/datum/dr_other/proc/ping()
	return "other_d_pong"

/obj/dr_o
	name = "o_name"
	var/val = 22

/obj/dr_o/Del()
	dr_log += "ODel([val]);"
	..()

/obj/dr_o/proc/ping()
	return "o_pong"

/obj/dr_o/proc/sleep_on_src()
	set waitfor = 0
	dr_sleep_src_res += "O1;"
	sleep(1)
	dr_sleep_src_res += "O2;"

/obj/dr_other_obj
	name = "other_o"
	var/val = 88

/obj/dr_other_obj/proc/ping()
	return "other_o_pong"

/mob/dr_m
	name = "m_name"
	var/val = 33
	var/stat = 0

/mob/dr_m/Del()
	dr_log += "MDel([val]);"
	..()

/mob/dr_m/proc/ping()
	return "m_pong"

/mob/dr_m/proc/Adjacent(atom/other)
	return 1

/mob/dr_m/proc/sleep_on_src()
	set waitfor = 0
	dr_sleep_src_res += "M1;"
	sleep(1)
	dr_sleep_src_res += "M2;"

/mob/dr_m/proc/sleep_waitfor()
	dr_sleep_chain_res += "W1;"
	sleep(1)
	dr_sleep_chain_res += "W2;"
	return "w_ret"

/mob/dr_m/proc/del_self_sync(via_helper)
	dr_log += "S1;"
	if(via_helper)
		hard_delete(src)
	else
		del(src)
	dr_log += "S2;"
	return "after_del"

/mob/dr_other_mob
	name = "other_m"
	var/val = 99

/mob/dr_other_mob/proc/ping()
	return "other_m_pong"

// /mob/living-like type with Destroy() and Del()
/mob/dr_living
	name = "pirate"
	var/val = 44
	var/stat = 0
	var/gc_destroyed = 0

/mob/dr_living/proc/Destroy()
	gc_destroyed = 1
	dr_log += "Destroy([val]);"
	return 0

/mob/dr_living/Del()
	dr_log += "LivingDel([val]);"
	..()

/mob/dr_living/proc/Adjacent(atom/other)
	return 1

/mob/dr_living/proc/ping()
	return "living_pong"

// Subtype whose Del() omits ..()
/mob/dr_living_nodel
	name = "stubborn"
	var/val = 55

/mob/dr_living_nodel/Del()
	dr_log += "NoSuperDel([val]);"

/mob/dr_living_nodel/proc/ping()
	return "stubborn_pong"

/obj/dr_child_nodel
	name = "child_nodel"
	var/val = 66

/obj/dr_child_nodel/Del()
	dr_log += "ChildNoSuperDel;"
	loc = null

/datum/dr_holder
	var/datum/dr_d/d
	var/obj/dr_o/o
	var/mob/dr_m/m
	var/mob/dr_living/assailant
	var/image/img
	var/untyped

/proc/hard_delete(datum/D)
	del(D)

/proc/clean_err(exception/e)
	var/s = "[e.name]"
	s = replacetext(s, ascii2text(13), "")
	s = replacetext(s, "\n", "\\n")
	return "E:[s]"

// Full battery of operations on an untyped value x, compared against old_copy and other_del
/proc/probe_val(x, old_copy, other_del, live_other, want_type)
	var/r_isnull = isnull(x)
	var/r_truth = x ? 1 : 0
	var/r_not = !x
	var/r_istype_d = istype(x, /datum)
	var/r_istype_t = istype(x, want_type)
	var/r_eq_null = (x == null)
	var/r_ne_null = (x != null)
	var/r_eq_old = (x == old_copy)
	var/r_eq_other_del = (x == other_del)
	var/r_eq_live = (x == live_other)

	var/r_rname
	try
		r_rname = "V:[x:name]"
	catch(var/exception/e1)
		r_rname = clean_err(e1)

	var/r_rval
	try
		r_rval = "V:[x:val]"
	catch(var/exception/e2)
		r_rval = clean_err(e2)

	var/r_rtype
	try
		r_rtype = "V:[x:type]"
	catch(var/exception/e3)
		r_rtype = clean_err(e3)

	var/r_wname
	try
		x:name = "z"
		r_wname = "ok"
	catch(var/exception/e4)
		r_wname = clean_err(e4)

	var/r_wval
	try
		x:val = 999
		r_wval = "ok"
	catch(var/exception/e5)
		r_wval = clean_err(e5)

	var/r_dyncall
	try
		r_dyncall = "V:[x:ping()]"
	catch(var/exception/e6)
		r_dyncall = clean_err(e6)

	var/r_callfn
	try
		r_callfn = "V:[call(x, "ping")()]"
	catch(var/exception/e7)
		r_callfn = clean_err(e7)

	var/r_hascall = hascall(x, "ping")
	var/r_str = "[x]"
	var/r_the = "\the [x]"
	var/r_ref = ref(x)
	var/r_refm = "\ref[x]"
	return "n=[r_isnull],t=[r_truth],![r_not],td=[r_istype_d],tt=[r_istype_t],en=[r_eq_null],nn=[r_ne_null],eo=[r_eq_old],ed=[r_eq_other_del],el=[r_eq_live]|rn=[r_rname]|rv=[r_rval]|rt=[r_rtype]|wn=[r_wname]|wv=[r_wval]|dc=[r_dyncall]|cf=[r_callfn]|hc=[r_hascall]|s=[r_str]|th=[r_the]|rf=[r_ref]|rm=[r_refm]"

// Compact battery for secondary checks
/proc/probe_short(x, want_type)
	var/rn
	try
		rn = "V:[x:name]"
	catch(var/exception/e1)
		rn = clean_err(e1)
	var/wn
	try
		x:name = "z"
		wn = "ok"
	catch(var/exception/e2)
		wn = clean_err(e2)
	var/dc
	try
		dc = "V:[x:ping()]"
	catch(var/exception/e3)
		dc = clean_err(e3)
	return "n=[isnull(x)],t=[x?1:0],it=[istype(x,want_type)],en=[x==null],nn=[x!=null],hc=[hascall(x,"ping")],s=[x],rf=[ref(x)]|rn=[rn]|wn=[wn]|dc=[dc]"

// Typed static-dispatch battery for /mob/dr_m
/proc/probe_typed_mob(mob/dr_m/m)
	var/r_imp = istype(m)
	var/rn
	try
		rn = "V:[m.name]"
	catch(var/exception/e1)
		rn = clean_err(e1)
	var/rv
	try
		rv = "V:[m.val]"
	catch(var/exception/e2)
		rv = clean_err(e2)
	var/rx
	try
		rx = "V:[m.x]"
	catch(var/exception/e3)
		rx = clean_err(e3)
	var/wn
	try
		m.name = "z"
		wn = "ok"
	catch(var/exception/e4)
		wn = clean_err(e4)
	var/wv
	try
		m.val = 123
		wv = "ok"
	catch(var/exception/e5)
		wv = clean_err(e5)
	var/sc
	try
		sc = "V:[m.ping()]"
	catch(var/exception/e6)
		sc = clean_err(e6)
	var/sa
	try
		sa = "V:[m.Adjacent(null)]"
	catch(var/exception/e7)
		sa = clean_err(e7)
	return "imp=[r_imp],n=[isnull(m)],en=[m==null]|rn=[rn]|rv=[rv]|rx=[rx]|wn=[wn]|wv=[wv]|sc=[sc]|sa=[sa]"

// T1: Baseline null behavior (untyped + typed mob)
/proc/t1()
	var/x = null
	var/y = null
	var/datum/dr_d/live = new
	var/mob/dr_m/tm = null
	var/r = "[probe_val(x, y, y, live, /mob/dr_m)]||T:[probe_typed_mob(tm)]"
	del(live)
	return r

// T2: Plain /datum
/proc/t2()
	dr_log = ""
	var/datum/dr_d/d = new
	var/datum/dr_d/alias = d
	var/datum/dr_d/d2 = new
	var/datum/dr_d/live = new
	var/u = d
	del(d)
	del(d2)
	var/sc
	try
		sc = "V:[alias.ping()]"
	catch(var/exception/e)
		sc = clean_err(e)
	var/r = "log=[dr_log]|orig=[isnull(d)],en=[d==null]|sc=[sc]|u:[probe_val(u, alias, d2, live, /datum/dr_d)]"
	del(live)
	return r

// T3: /obj on a turf
/proc/t3()
	dr_log = ""
	var/turf/T = locate(1, 1, 1)
	var/obj/dr_o/o = new(T)
	var/obj/dr_o/alias = o
	var/obj/dr_o/o2 = new
	var/obj/dr_o/live = new
	var/u = o
	var/in_before = (o in T.contents)
	del(o)
	del(o2)
	var/in_after = (alias in T.contents)
	var/sc
	try
		sc = "V:[alias.ping()]"
	catch(var/exception/e)
		sc = clean_err(e)
	var/r = "log=[dr_log]|in=[in_before]->[in_after],clen=[length(T.contents)]|orig=[isnull(o)]|sc=[sc]|u:[probe_val(u, alias, o2, live, /obj/dr_o)]"
	del(live)
	return r

// T4: /mob on a turf
/proc/t4()
	dr_log = ""
	var/turf/T = locate(1, 2, 1)
	var/mob/dr_m/m = new(T)
	var/mob/dr_m/alias = m
	var/mob/dr_m/m2 = new
	var/mob/dr_m/live = new
	var/u = m
	var/in_before = (m in T.contents)
	del(m)
	del(m2)
	var/r = "log=[dr_log]|in=[in_before],clen=[length(T.contents)]|orig=[isnull(m)]|T:[probe_typed_mob(alias)]|u:[probe_val(u, alias, m2, live, /mob/dr_m)]"
	del(live)
	return r

// T5: /mob/living-like with Destroy() + Del() (with and without ..())
/proc/t5()
	dr_log = ""
	var/mob/dr_living/L = new(locate(1, 3, 1))
	var/mob/dr_living/L_alias = L
	L.Destroy()
	del(L)
	var/sc1
	try
		sc1 = "V:[L_alias.Adjacent(null)]"
	catch(var/exception/e1)
		sc1 = clean_err(e1)

	var/mob/dr_living_nodel/S = new(locate(1, 3, 1))
	var/mob/dr_living_nodel/S_alias = S
	del(S)
	var/s_alive = !isnull(S_alias)
	var/s_call
	try
		s_call = "V:[S_alias.ping()]"
	catch(var/exception/e2)
		s_call = clean_err(e2)
	// Clean up stubborn mob if it survived? (its Del omits ..(), leave it)
	return "log=[dr_log]|L:[probe_short(L_alias, /mob/dr_living)]|Ladj=[sc1]|S_alive=[s_alive],S_eq=[S==S_alias],S_call=[s_call]"

// T6: /image deleted, and /image whose loc is deleted
/proc/t6()
	dr_log = ""
	var/obj/dr_o/host = new(locate(2, 1, 1))
	var/image/I = image(null, host, "icon_st")
	var/image/I_alias = I
	var/image/I2 = image(null, host)
	var/image/I_live = image(null, host)
	var/u = I
	del(I)
	del(I2)
	var/r1 = probe_val(u, I_alias, I2, I_live, /image)

	// Now delete host while I_live.loc == host
	var/loc_before = (I_live.loc == host)
	del(host)
	var/loc_after = isnull(I_live.loc)
	var/loc_eq = (I_live.loc == null)
	var/i_still_live = !isnull(I_live)
	del(I_live)
	return "del_img:[r1]||del_host:before=[loc_before],after_null=[loc_after],eq_null=[loc_eq],img_live=[i_still_live]"

// T7: /turf deleted (stock replaces with world.turf)
/proc/t7()
	dr_log = ""
	var/turf/T = new /turf/dr_custom(locate(2, 2, 1))
	var/turf/T_alias = T
	var/t_before = "[T.type]"
	var/ref_before = ref(T)
	del(T)
	var/turf/now_T = locate(2, 2, 1)
	var/same_as_loc = (T_alias == now_T)
	var/same_ref = (ref(now_T) == ref_before)
	var/r_orig = "n=[isnull(T)],t=[T?1:0],ty=[T ? "[T.type]" : "null"],eq_loc=[T == now_T]"
	var/r_alias = "n=[isnull(T_alias)],t=[T_alias?1:0],ty=[T_alias ? "[T_alias.type]" : "null"],same_loc=[same_as_loc],same_ref=[same_ref],nm=[T_alias ? T_alias.name : "null"]"
	return "log=[dr_log]|before=[t_before]|now=[now_T.type]|orig=[r_orig]|alias=[r_alias]"

// T8: Object inside another's contents (delete child vs delete parent)
/proc/t8()
	dr_log = ""
	var/obj/dr_o/box = new(locate(2, 3, 1))
	box.val = 1
	var/obj/dr_o/item1 = new(box)
	item1.val = 2
	var/obj/dr_o/item2 = new(box)
	item2.val = 3
	var/obj/dr_o/i1_alias = item1
	var/obj/dr_o/i2_alias = item2
	var/obj/dr_o/box_alias = box

	// 8a: delete child inside box
	del(item1)
	var/a = "log1=[dr_log]|blen=[length(box.contents)]|i1=[isnull(i1_alias)],en=[i1_alias==null]"

	// 8b: delete box containing item2 (and nested mob)
	dr_log = ""
	var/mob/dr_m/nested = new(item2)
	nested.val = 4
	var/mob/dr_m/n_alias = nested
	del(box)
	var/b = "log2=[dr_log]|box=[isnull(box_alias)]|i2=[isnull(i2_alias)],en=[i2_alias==null]|n=[isnull(n_alias)],en=[n_alias==null]|i2_probe:[probe_short(i2_alias, /obj/dr_o)]"
	return "[a]||[b]"

// T9: Typed vars on another datum + exact bench scenario (hard_delete(D) then assailant.Adjacent() && assailant.stat)
/proc/t9()
	dr_log = ""
	var/datum/dr_holder/H = new
	var/mob/dr_living/pirate = new(locate(3, 1, 1))
	var/mob/dr_m/target = new(locate(3, 1, 1))
	var/obj/dr_o/o = new(locate(3, 1, 1))
	var/datum/dr_d/d = new
	H.assailant = pirate
	H.m = target
	H.o = o
	H.d = d
	H.untyped = pirate

	// Exact bench hard-delete path: pass through proc(datum/D) calling del(D)
	pirate.Destroy()
	hard_delete(pirate)
	hard_delete(o)
	hard_delete(d)

	var/adj_res
	try
		adj_res = "V:[H.assailant.Adjacent(target)]"
	catch(var/exception/e1)
		adj_res = clean_err(e1)

	var/stat_res
	try
		stat_res = "V:[H.assailant.stat]"
	catch(var/exception/e2)
		stat_res = clean_err(e2)

	var/stat_write
	try
		H.assailant.stat = 2
		stat_write = "ok"
	catch(var/exception/e3)
		stat_write = clean_err(e3)

	var/o_call
	try
		o_call = "V:[H.o.ping()]"
	catch(var/exception/e4)
		o_call = clean_err(e4)

	var/d_call
	try
		d_call = "V:[H.d.ping()]"
	catch(var/exception/e5)
		d_call = clean_err(e5)

	var/r = "log=[dr_log]|assailant=[isnull(H.assailant)],en=[H.assailant==null],adj=[adj_res],stat=[stat_res],sw=[stat_write]|o=[isnull(H.o)],oc=[o_call]|d=[isnull(H.d)],dc=[d_call]|u=[isnull(H.untyped)]"
	del(target)
	del(H)
	return r

// T10: Global vars
/proc/t10()
	dr_log = ""
	var/datum/dr_d/d = new
	var/obj/dr_o/o = new(locate(3, 2, 1))
	var/mob/dr_m/m = new(locate(3, 2, 1))
	g_dat = d
	g_obj = o
	g_mob = m
	hard_delete(d)
	hard_delete(o)
	hard_delete(m)
	return "d:[probe_short(g_dat, /datum/dr_d)]||o:[probe_short(g_obj, /obj/dr_o)]||m:[probe_typed_mob(g_mob)]"

// T11: List entries (plain list)
/proc/t11()
	var/mob/dr_m/m = new
	var/obj/dr_o/o = new
	var/datum/dr_d/d = new
	var/list/L = list(m, o, d, "keep")
	hard_delete(m)
	hard_delete(o)
	hard_delete(d)
	var/in_null = (null in L)
	var/find_null = L.Find(null)
	var/all_seen = 0
	var/null_seen = 0
	for(var/x in L)
		all_seen++
		if(isnull(x))
			null_seen++
	var/mob_seen = 0
	for(var/mob/mx in L)
		mob_seen++
	var/e1 = probe_short(L[1], /mob/dr_m)
	var/e2 = probe_short(L[2], /obj/dr_o)
	var/e3 = probe_short(L[3], /datum/dr_d)
	return "len=[L.len],in_null=[in_null],find=[find_null],all=[all_seen],nulls=[null_seen],mobs=[mob_seen],k4=[L[4]]|1:[e1]|2:[e2]|3:[e3]"

// T12: Associative /list key and value (including two deleted keys)
/proc/t12()
	var/mob/dr_m/m1 = new
	var/mob/dr_m/m2 = new
	var/obj/dr_o/o = new
	var/datum/dr_d/d = new
	var/list/LK = list()
	LK[m1] = "v_m1"
	LK[o] = "v_o"
	LK[d] = "v_d"
	LK["keep"] = "v_keep"
	LK[m2] = "v_m2"

	var/list/LV = list("m" = m1, "o" = o, "d" = d, "k" = "ok")

	hard_delete(m1)
	hard_delete(o)
	hard_delete(d)
	hard_delete(m2)

	var/list/kdump = list()
	for(var/i = 1 to LK.len)
		var/k = LK[i]
		var/v = LK[k]
		kdump += "[i]:[isnull(k) ? "null" : k]=[isnull(v) ? "null" : v]"
	var/lk_null = isnull(LK[null]) ? "null" : "[LK[null]]"
	var/lk_m1 = isnull(LK[m1]) ? "null" : "[LK[m1]]"
	var/lv_m = probe_short(LV["m"], /mob/dr_m)
	var/lv_o = probe_short(LV["o"], /obj/dr_o)
	var/lv_d = probe_short(LV["d"], /datum/dr_d)
	return "LKlen=[LK.len],LKnull=[lk_null],LKm1=[lk_m1],dump=[jointext(kdump, ";")]||LVlen=[LV.len],k=[LV["k"]]|m:[lv_m]|o:[lv_o]|d:[lv_d]"

// T13: Associative /alist key and value (including two deleted keys)
/proc/t13()
	var/mob/dr_m/m1 = new
	var/mob/dr_m/m2 = new
	var/datum/dr_d/d = new
	var/alist/AK = alist()
	AK[m1] = "v_m1"
	AK[d] = "v_d"
	AK["keep"] = "v_keep"
	AK[m2] = "v_m2"

	var/alist/AV = alist()
	AV["m"] = m1
	AV["d"] = d
	AV["k"] = "ok"

	hard_delete(m1)
	hard_delete(d)
	hard_delete(m2)

	var/list/adump = list()
	for(var/k in AK)
		var/v = AK[k]
		adump += "[isnull(k) ? "null" : k]=[isnull(v) ? "null" : v]"
	var/ak_null = isnull(AK[null]) ? "null" : "[AK[null]]"
	var/av_m = probe_short(AV["m"], /mob/dr_m)
	var/av_d = probe_short(AV["d"], /datum/dr_d)
	return "AKlen=[AK.len],AKnull=[ak_null],dump=[jointext(adump, ";")]||AVlen=[AV.len],k=[AV["k"]]|m:[av_m]|d:[av_d]"

// T14: Proc argument and caller local
/proc/dr_arg_direct(mob/dr_m/A)
	del(A)
	return "A:[probe_typed_mob(A)]|args1=[isnull(args[1])],en=[args[1]==null]"

/proc/dr_arg_via_helper(mob/dr_m/A)
	hard_delete(A)
	return "A:[probe_typed_mob(A)]|args1=[isnull(args[1])],en=[args[1]==null]"

/proc/t14()
	var/mob/dr_m/m1 = new
	var/r1 = dr_arg_direct(m1)
	var/c1 = probe_typed_mob(m1)
	var/mob/dr_m/m2 = new
	var/r2 = dr_arg_via_helper(m2)
	var/c2 = probe_typed_mob(m2)
	return "dir:[r1]|caller1:[c1]||hlp:[r2]|caller2:[c2]"

// T15: usr deleted (via alias and directly)
/proc/dr_del_usr_helper(mob/dr_m/m)
	del(m)

/proc/t15()
	var/mob/dr_m/m1 = new
	usr = m1
	dr_del_usr_helper(m1)
	var/r1 = probe_short(usr, /mob/dr_m)
	var/mob/dr_m/m2 = new
	usr = m2
	del(usr)
	var/r2 = probe_short(usr, /mob/dr_m)
	var/r3 = "m2=[isnull(m2)],en=[m2==null]"
	usr = null
	return "alias:[r1]||direct:[r2]|[r3]"

// T16: vis_contents, overlays, underlays
/proc/t16()
	var/obj/dr_o/holder = new(locate(3, 3, 1))
	var/mob/dr_m/m = new(locate(3, 3, 1))
	var/obj/dr_o/o = new(locate(3, 3, 1))
	var/image/I = image(null, holder)
	holder.vis_contents += m
	holder.vis_contents += o
	holder.overlays += o
	holder.overlays += I
	holder.underlays += o
	var/vc_before = length(holder.vis_contents)
	var/ov_before = length(holder.overlays)
	var/un_before = length(holder.underlays)
	del(m)
	del(I)
	var/vc_mid = length(holder.vis_contents)
	var/ov_mid = length(holder.overlays)
	var/un_mid = length(holder.underlays)
	var/o_vlocs_before = length(o.vis_locs)
	var/list/saved_vc = holder.vis_contents
	del(holder)
	var/o_vlocs_after = length(o.vis_locs)
	var/saved_vc_null = isnull(saved_vc)
	var/saved_vc_eq = (saved_vc == null)
	del(o)
	return "vc=[vc_before]->[vc_mid]|ov=[ov_before]->[ov_mid]|un=[un_before]->[un_mid]|vlocs=[o_vlocs_before]->[o_vlocs_after]|svc=[saved_vc_null],[saved_vc_eq]"

// T17: loc of child when parent deleted + child whose Del omits ..()
/proc/t17()
	dr_log = ""
	var/obj/dr_o/parent = new(locate(2, 1, 1))
	var/obj/dr_child_nodel/child = new(parent)
	var/image/img = image(null, parent)
	var/before = "c=[child.loc == parent],i=[img.loc == parent]"
	del(parent)
	var/c_live = !isnull(child)
	var/c_loc_null = c_live ? isnull(child.loc) : -1
	var/i_live = !isnull(img)
	var/i_loc_null = i_live ? isnull(img.loc) : -1
	del(img)
	return "log=[dr_log]|before=[before]|c_live=[c_live],c_loc_null=[c_loc_null]|i_live=[i_live],i_loc_null=[i_loc_null]"

// T18: locate() by tag, by \ref text, and weakref-style locate(ref_text)
/proc/t18()
	var/mob/dr_m/m = new
	var/obj/dr_o/o = new
	var/datum/dr_d/d = new
	m.tag = "dr_tag_m"
	o.tag = "dr_tag_o"
	d.tag = "dr_tag_d"
	var/rm = ref(m)
	var/ro = ref(o)
	var/rd = ref(d)
	var/rim = "\ref[m]"
	var/b = "tm=[locate("dr_tag_m")==m],to=[locate("dr_tag_o")==o],td=[locate("dr_tag_d")==d],rm=[locate(rm)==m],ro=[locate(ro)==o],rd=[locate(rd)==d],rim=[locate(rim)==m]"
	del(m)
	del(o)
	del(d)
	var/a = "tm=[isnull(locate("dr_tag_m"))],to=[isnull(locate("dr_tag_o"))],td=[isnull(locate("dr_tag_d"))],rm=[isnull(locate(rm))],ro=[isnull(locate(ro))],rd=[isnull(locate(rd))],rim=[isnull(locate(rim))]"
	return "before:[b]|after:[a]"

// T19: ID reuse after delete (direct stale vars must NEVER reach the new object)
/proc/t19()
	var/datum/dr_d/d1 = new
	var/obj/dr_o/o1 = new
	var/mob/dr_m/m1 = new
	var/datum/dr_d/d_alias = d1
	var/obj/dr_o/o_alias = o1
	var/mob/dr_m/m_alias = m1
	var/rd1 = ref(d1)
	del(d1)
	del(o1)
	del(m1)

	var/list/new_ds = list()
	var/list/new_os = list()
	var/list/new_ms = list()
	var/d_reused = 0
	for(var/i = 1 to 8)
		var/datum/dr_other/nd = new
		if(ref(nd) == rd1)
			d_reused = 1
		new_ds += nd
		new_os += new /obj/dr_other_obj
		new_ms += new /mob/dr_other_mob

	var/d_eq_any = (d_alias in new_ds)
	var/o_eq_any = (o_alias in new_os)
	var/m_eq_any = (m_alias in new_ms)
	var/loc_rd = locate(rd1)
	var/r = "dreused=[d_reused],loc_other=[istype(loc_rd, /datum/dr_other)]|in_new=[d_eq_any],[o_eq_any],[m_eq_any]|d:[probe_short(d_alias, /datum/dr_other)]|o:[probe_short(o_alias, /obj/dr_other_obj)]|m:[probe_short(m_alias, /mob/dr_other_mob)]"
	for(var/x in new_ds)
		del(x)
	for(var/x in new_os)
		del(x)
	for(var/x in new_ms)
		del(x)
	return r

// T20: Proc local, proc argument, and usr in a sleeping proc that resumes after delete
/proc/dr_sleeper_worker(mob/dr_m/arg_m, obj/dr_o/arg_o, datum/dr_d/arg_d)
	set waitfor = 0
	var/mob/dr_m/loc_m = arg_m
	var/obj/dr_o/loc_o = arg_o
	var/datum/dr_d/loc_d = arg_d
	var/untyped_m = arg_m
	usr = arg_m
	sleep(1)
	dr_sleep_local_res = "am:[probe_typed_mob(arg_m)]|lm:[probe_short(loc_m, /mob/dr_m)]|lo:[probe_short(loc_o, /obj/dr_o)]|ld:[probe_short(loc_d, /datum/dr_d)]|um:[probe_short(untyped_m, /mob/dr_m)]|usr:[probe_short(usr, /mob/dr_m)]"
	usr = null

/proc/dr_sleep_local_start()
	dr_sleep_local_res = "pending"
	var/mob/dr_m/m = new
	var/obj/dr_o/o = new
	var/datum/dr_d/d = new
	dr_sleeper_worker(m, o, d)
	hard_delete(m)
	hard_delete(o)
	hard_delete(d)
	return "started"

/proc/dr_tick()
	return "tick"

/proc/dr_sleep_local_read()
	return dr_sleep_local_res

/proc/t20()
	dr_sleep_local_start()
	sleep(3)
	return dr_sleep_local_read()

// T21: src of sleeping procs (datum, obj, mob, and waitfor caller chain)
/proc/dr_chain_caller(mob/dr_m/m)
	set waitfor = 0
	dr_sleep_chain_res += "C1;"
	var/r = m.sleep_waitfor()
	dr_sleep_chain_res += "C2(r=[isnull(r) ? "null" : r],m=[isnull(m)]);"

/proc/dr_sleep_src_start()
	dr_sleep_src_res = ""
	dr_sleep_chain_res = ""
	var/datum/dr_d/d = new
	var/obj/dr_o/o = new
	var/mob/dr_m/m = new
	var/mob/dr_m/m2 = new
	d.sleep_on_src()
	o.sleep_on_src()
	m.sleep_on_src()
	dr_chain_caller(m2)
	hard_delete(d)
	hard_delete(o)
	hard_delete(m)
	hard_delete(m2)
	return "started"

/proc/dr_sleep_src_read()
	return "src=[dr_sleep_src_res]|chain=[dr_sleep_chain_res]"

/proc/t21()
	dr_sleep_src_start()
	sleep(3)
	return dr_sleep_src_read()

// T22: Synchronous del(src) (direct and via helper)
/proc/t22()
	dr_log = ""
	var/mob/dr_m/m1 = new
	m1.val = 1
	var/r1 = m1.del_self_sync(0)
	var/log1 = dr_log
	dr_log = ""
	var/mob/dr_m/m2 = new
	m2.val = 2
	var/r2 = m2.del_self_sync(1)
	var/log2 = dr_log
	return "direct:r=[isnull(r1) ? "null" : r1],m=[isnull(m1)],log=[log1]|helper:r=[isnull(r2) ? "null" : r2],m=[isnull(m2)],log=[log2]"

// T23: Saved special views (vars, contents, overlays, vis_contents) across del(owner)
/proc/t23()
	var/mob/dr_m/m = new(locate(1, 1, 1))
	var/obj/dr_o/o = new(m)
	var/list/v = m.vars
	var/list/c = m.contents
	var/list/ov = m.overlays
	var/list/vc = m.vis_contents
	del(m)
	var/vn
	try
		vn = "V:[v["name"]]"
	catch(var/exception/e1)
		vn = clean_err(e1)
	var/cl
	try
		cl = "V:[c.len]"
	catch(var/exception/e2)
		cl = clean_err(e2)
	return "v=[isnull(v)],[v==null],vn=[vn]|c=[isnull(c)],[c==null],cl=[cl]|ov=[isnull(ov)],[ov==null]|vc=[isnull(vc)],[vc==null]|o=[isnull(o)]"

// T24: del(turf) with contents, turf Del() omitting ..(), and del(area)
/turf/dr_custom_nodel
	name = "stubborn turf"

/turf/dr_custom_nodel/Del()
	dr_log += "TurfNoSuperDel;"

/proc/t24()
	dr_log = ""
	var/turf/T = new /turf/dr_custom(locate(1, 3, 1))
	var/obj/dr_o/on_turf = new(T)
	on_turf.val = 7
	var/obj/dr_o/o_alias = on_turf
	del(T)
	var/turf/now1 = locate(1, 3, 1)
	var/r1 = "log1=[dr_log]|now1=[now1.type]|o_null=[isnull(o_alias)],o_loc=[o_alias ? (o_alias.loc == now1) : -1]"

	dr_log = ""
	var/turf/T2 = new /turf/dr_custom_nodel(locate(2, 3, 1))
	var/turf/T2_alias = T2
	del(T2)
	var/turf/now2 = locate(2, 3, 1)
	var/r2 = "log2=[dr_log]|now2=[now2.type]|a2=[T2_alias.type]"

	var/area/A = locate(/area/dr_default)
	var/area/A_alias = A
	del(A)
	var/r3 = "area_live=[!isnull(A_alias)],area_type=[A_alias ? "[A_alias.type]" : "null"]"
	return "[r1]||[r2]||[r3]"

// T25: Assoc list preserving existing LK[null], and list -= null removing nulled entries
/proc/t25()
	var/mob/dr_m/m = new
	var/datum/dr_d/d = new
	var/list/LK = list()
	LK[null] = "real_null"
	LK[m] = "v_m"
	LK[d] = "v_d"
	hard_delete(m)
	hard_delete(d)
	var/knull = LK[null]
	var/list/L = list(new /mob/dr_m, "stay", new /datum/dr_d)
	var/m_ref = L[1]
	var/d_ref = L[3]
	hard_delete(m_ref)
	hard_delete(d_ref)
	var/before_sub = L.len
	L -= null
	var/after_sub = L.len
	var/rem_all = L.RemoveAll(null)
	return "LKlen=[LK.len],LKnull=[knull]|L=[before_sub]->[after_sub],rem=[rem_all],Llen=[L.len],L1=[L[1]]"

// T26: Multi-frame synchronous src deletion (a.foo -> b.bar -> hard_delete(a)) and detached src=null
/datum/dr_caller
	var/label = ""

/datum/dr_caller/proc/call_other(datum/dr_caller/B)
	dr_log += "[label]1;"
	var/r = B.kill_target(src)
	dr_log += "A2([r]);"
	return "a_ret"

/datum/dr_caller/proc/kill_target(datum/T)
	dr_log += "[label]1;"
	hard_delete(T)
	dr_log += "[label]2;"
	return "b_ret"

/datum/dr_caller/proc/detached_del()
	var/datum/me = src
	src = null
	dr_log += "D1;"
	hard_delete(me)
	dr_log += "D2(me=[isnull(me)]);"
	return "det_ret"

/proc/t26()
	dr_log = ""
	var/datum/dr_caller/A = new
	A.label = "A"
	var/datum/dr_caller/B = new
	B.label = "B"
	var/r1 = A.call_other(B)
	var/log1 = dr_log
	del(B)
	dr_log = ""
	var/datum/dr_caller/C = new
	var/r2 = C.detached_del()
	var/log2 = dr_log
	return "chain:r=[isnull(r1) ? "null" : r1],A=[isnull(A)],log=[log1]|det:r=[r2],C=[isnull(C)],log=[log2]"

// T27: Special views (underlays, verbs, filters, vis_locs), safe-nav ?., type predicates on stale
/proc/t27()
	var/mob/dr_m/m = new(locate(1, 2, 1))
	var/obj/dr_o/holder = new(locate(1, 2, 1))
	holder.vis_contents += m
	var/list/un = m.underlays
	var/list/vb = m.verbs
	var/list/fl = m.filters
	var/list/vl = m.vis_locs
	var/mob/dr_m/alias = m
	hard_delete(m)
	var/sn = alias?.name
	var/sc = alias?.ping()
	var/preds = "[isobj(alias)],[ismob(alias)],[isturf(alias)],[isarea(alias)],[ismovable(alias)],[isloc(alias)],[isicon(alias)],[islist(alias)]"
	del(holder)
	return "un=[isnull(un)],[un==null]|vb=[isnull(vb)],[vb==null]|fl=[isnull(fl)],[fl==null]|vl=[isnull(vl)],[vl==null]|sn=[isnull(sn)]|sc=[isnull(sc)]|p=[preds]"

// T28: Code after ..() inside Del(), and sleeping Del() before ..()
var/global/mob/dr_sleep_del/g_sdel_alias
var/global/dr_sdel_res = ""

/mob/dr_after_super/Del()
	dr_log += "before;"
	..()
	dr_log += "after;"

/mob/dr_sleep_del/Del()
	dr_log += "sdel1;"
	sleep(1)
	dr_log += "sdel2;"
	..()
	dr_log += "sdel3;"

/proc/dr_t28_start()
	dr_log = ""
	var/mob/dr_after_super/a = new
	var/mob/dr_after_super/aa = a
	del(a)
	var/r1 = "log1=[dr_log],aa=[isnull(aa)]"

	dr_log = ""
	var/mob/dr_sleep_del/s = new
	g_sdel_alias = s
	del(s)
	dr_sdel_res = "[r1]|mid_log=[dr_log],mid_null=[isnull(g_sdel_alias)]"
	return "started"

/proc/dr_t28_read()
	return "[dr_sdel_res]|end_log=[dr_log],end_null=[isnull(g_sdel_alias)]"

/proc/t28()
	dr_t28_start()
	sleep(3)
	return dr_t28_read()

// T29: del() scrubs object vars, lists, assoc lists, alists, globals, sleeping proc locals, turf contents & turf vars, and deleted lists
var/global/dr_t29_sleep_res = ""
var/global/dr_t29_res = ""
var/global/list/g_t29_list

/proc/dr_t29_sleeper(obj/dr_o/arg_o)
	set waitfor = 0
	var/obj/dr_o/loc_o = arg_o
	sleep(1)
	dr_t29_sleep_res = "arg=[isnull(arg_o)],loc=[isnull(loc_o)]"

/proc/dr_t29_start()
	dr_t29_sleep_res = "pending"
	var/turf/dr_default/T = locate(2, 2, 1)
	var/obj/dr_o/target = new(T)
	var/datum/dr_holder/H = new
	H.o = target
	H.untyped = target
	var/list/pos_l = list(target, "keep")
	var/list/ak_l = list()
	ak_l[target] = "ak_v"
	var/list/av_l = list()
	av_l["av_k"] = target
	var/alist/alk = alist()
	alk[target] = "alk_v"
	var/alist/alv = alist()
	alv["alv_k"] = target
	g_obj = target
	T.val = target
	var/in_turf_before = (target in T.contents)
	var/turf_len_before = T.contents.len
	dr_t29_sleeper(target)
	hard_delete(target)
	var/turf_len_after = T.contents.len

	var/list/dead_l = list("x")
	var/datum/dr_holder/HL = new
	HL.untyped = dead_l
	var/list/outer_l = list(dead_l)
	var/turf/dr_default/T2 = locate(3, 2, 1)
	T2.val = dead_l
	g_t29_list = dead_l
	del(dead_l)

	dr_t29_res = "obj=[isnull(H.o)],[isnull(H.untyped)]|pos=[isnull(pos_l[1])],[pos_l[2]]|ak=[ak_l.len],[isnull(ak_l[1])]|av=[isnull(av_l["av_k"])]|alk=[alk.len]|alv=[isnull(alv["alv_k"])]|g=[isnull(g_obj)]|turf=[in_turf_before],[turf_len_before]->[turf_len_after],tv=[isnull(T.val)]|dlist=[isnull(HL.untyped)],[isnull(outer_l[1])],[isnull(T2.val)],[isnull(g_t29_list)]"
	del(H)
	del(HL)
	T.val = 10
	T2.val = 10
	return "started"

/proc/dr_t29_read()
	return "[dr_t29_res]|sleep=[dr_t29_sleep_res]"

/proc/t29()
	dr_t29_start()
	sleep(3)
	return dr_t29_read()

// T30: del() scrubs overflowed objects (>64 distinct containers, with and without a turf var holder)
/proc/t30()
	var/datum/dr_d/pop1 = new
	var/list/holders1 = list()
	var/list/lists1 = list()
	for(var/i = 1 to 72)
		var/datum/dr_holder/h = new
		h.d = pop1
		holders1 += h
	for(var/i = 1 to 10)
		var/list/L = list(pop1)
		lists1 += list(L)
	hard_delete(pop1)
	var/surv_h1 = 0
	for(var/datum/dr_holder/h in holders1)
		if(!isnull(h.d))
			surv_h1++
		del(h)
	var/surv_l1 = 0
	for(var/list/L in lists1)
		if(!isnull(L[1]))
			surv_l1++

	var/datum/dr_d/pop2 = new
	var/list/holders2 = list()
	for(var/i = 1 to 72)
		var/datum/dr_holder/h = new
		h.d = pop2
		holders2 += h
	var/turf/dr_default/T = locate(3, 3, 1)
	T.val = pop2
	hard_delete(pop2)
	var/surv_h2 = 0
	for(var/datum/dr_holder/h in holders2)
		if(!isnull(h.d))
			surv_h2++
		del(h)
	var/tv2 = isnull(T.val)
	T.val = 10
	return "no_tile:h=[surv_h1],l=[surv_l1]|with_tile:h=[surv_h2],tv=[tv2]"

/world/New()
	..()
	var/list/lines = list()
	for(var/i = 1 to 30)
		var/p = text2path("/proc/t[i]")
		lines += "T[i]=[call(p)()]"
	text2file(jointext(lines, "\n") + "\n", "oracle_delrefs.txt")
