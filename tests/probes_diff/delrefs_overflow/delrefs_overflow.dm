// Overflow path, compaction, and slot-replacement differential tests for del().
// Exercises exact boundary (128 vs 129), 1,000, and 100,000 holders, dead-holder
// compaction, holder slot replacement, and target slot replacement.

/world
	name = "delrefs_overflow"
	tick_lag = 1
	sleep_offline = 0
	maxx = 5
	maxy = 5
	maxz = 1
	turf = /turf/ov_base
	area = /area/ov_base

/area/ov_base

/turf/ov_base
	var/ref

/turf/ov_alt
	var/ref

/datum/ov_target
	var/id = 0

/datum/ov_target/New(n)
	id = n

/datum/ov_holder
	var/ref

/proc/ov_kill(x)
	del(x)

// Helper: populate N holders (mix of objects, plain lists, assoc lists, alists, optional turf)
// and delete target, returning count of surviving non-null refs.
/proc/ov_check_count(count_objs, count_lists, count_assoc, count_alists, use_turf_before, use_turf_after, del_list_target)
	var/target
	if(del_list_target)
		target = list("tag", 42)
	else
		target = new /datum/ov_target(count_objs)

	var/turf/ov_base/T = locate(2, 2, 1)
	if(use_turf_before)
		T.ref = target

	var/list/objs = list()
	objs.len = count_objs
	for(var/i = 1 to count_objs)
		var/datum/ov_holder/h = new
		h.ref = target
		objs[i] = h

	var/list/lists = list()
	lists.len = count_lists
	for(var/i = 1 to count_lists)
		lists[i] = list(target, "keep")

	var/list/assocs = list()
	assocs.len = count_assoc
	for(var/i = 1 to count_assoc)
		var/list/L = list()
		if(i % 2)
			L[target] = "v"
		else
			L["k"] = target
		assocs[i] = L

	var/list/alists = list()
	alists.len = count_alists
	for(var/i = 1 to count_alists)
		var/alist/AL = alist()
		if(i % 2)
			AL[target] = "v"
		else
			AL["k"] = target
		alists[i] = AL

	if(use_turf_after)
		T.ref = target

	ov_kill(target)

	var/surv_o = 0
	for(var/i = 1 to count_objs)
		var/datum/ov_holder/h = objs[i]
		if(!isnull(h.ref))
			surv_o++
		del(h)

	var/surv_l = 0
	for(var/i = 1 to count_lists)
		var/list/L = lists[i]
		if(!isnull(L[1]) || L[2] != "keep")
			surv_l++

	var/surv_a = 0
	for(var/i = 1 to count_assoc)
		var/list/L = assocs[i]
		if(i % 2)
			if(L.len != 1 || !isnull(L[1]))
				surv_a++
		else
			if(!isnull(L["k"]))
				surv_a++

	var/surv_al = 0
	for(var/i = 1 to count_alists)
		var/alist/AL = alists[i]
		if(i % 2)
			if(AL.len != 0)
				surv_al++
		else
			if(!isnull(AL["k"]))
				surv_al++

	var/surv_t = 0
	if(use_turf_before || use_turf_after)
		if(!isnull(T.ref))
			surv_t = 1
		T.ref = null

	return "[surv_o],[surv_l],[surv_a],[surv_al],[surv_t]"

// T1: Exact boundary 128 (non-overflow) vs 129 (overflow), without tile, with tile before,
// and with tile added AFTER overflowing (upgrades OVERFLOW_NO_TILE -> OVERFLOW_TILE).
/proc/t1()
	var/r128 = ov_check_count(64, 32, 16, 16, 0, 0, 0)
	var/r129_nt = ov_check_count(65, 32, 16, 16, 0, 0, 0)
	var/r129_tb = ov_check_count(64, 32, 16, 16, 1, 0, 0)
	var/r129_ta = ov_check_count(65, 32, 16, 16, 0, 1, 0)
	var/r129_list = ov_check_count(65, 32, 16, 16, 0, 1, 1)
	return "128=[r128]|129nt=[r129_nt]|129tb=[r129_tb]|129ta=[r129_ta]|129lst=[r129_list]"

// T2: 1,000 distinct holders (both datum target and list target, with and without turf).
/proc/t2()
	var/r_obj = ov_check_count(400, 200, 200, 200, 0, 0, 0)
	var/r_obj_t = ov_check_count(400, 200, 200, 199, 0, 1, 0)
	var/r_lst_t = ov_check_count(400, 200, 200, 199, 1, 0, 1)
	return "1k_o=[r_obj]|1k_ot=[r_obj_t]|1k_lt=[r_lst_t]"

// T3: 100,000 holders (mix of 50,000 objects + 50,000 lists + 1 turf).
/proc/t3()
	var/datum/ov_target/target = new(100000)
	var/list/objs = list()
	objs.len = 50000
	for(var/i = 1 to 50000)
		var/datum/ov_holder/h = new
		h.ref = target
		objs[i] = h
	var/list/lists = list()
	lists.len = 50000
	for(var/i = 1 to 50000)
		lists[i] = list(target)
	var/turf/ov_base/T = locate(3, 3, 1)
	T.ref = target

	ov_kill(target)

	var/surv_o = 0
	for(var/i = 1 to 50000)
		var/datum/ov_holder/h = objs[i]
		if(!isnull(h.ref))
			surv_o++
	var/surv_l = 0
	for(var/i = 1 to 50000)
		var/list/L = lists[i]
		if(!isnull(L[1]))
			surv_l++
	var/surv_t = !isnull(T.ref)
	T.ref = null
	// Release objs/lists references without slow per-object del() loop
	objs = null
	lists = null
	return "100k:o=[surv_o],l=[surv_l],t=[surv_t]"

// T4: Holders that die BEFORE target does (dead-holder compaction at MAX_MULTI=128).
/proc/t4()
	var/datum/ov_target/target = new(4)
	var/list/live_objs = list()
	var/list/live_lists = list()
	// Create 200 temporary objects and 200 temporary lists, store target, then kill them
	for(var/i = 1 to 200)
		var/datum/ov_holder/tmp_h = new
		tmp_h.ref = target
		del(tmp_h)
		var/list/tmp_l = list(target)
		del(tmp_l)
	// Keep 5 live objects, 5 live lists, and 1 turf
	for(var/i = 1 to 5)
		var/datum/ov_holder/lh = new
		lh.ref = target
		live_objs += lh
		live_lists += list(list(target))
	var/turf/ov_base/T = locate(4, 4, 1)
	T.ref = target

	ov_kill(target)

	var/so = 0
	for(var/datum/ov_holder/lh in live_objs)
		if(!isnull(lh.ref))
			so++
		del(lh)
	var/sl = 0
	for(var/list/L in live_lists)
		if(!isnull(L[1]))
			sl++
	var/st = !isnull(T.ref)
	T.ref = null
	return "dead_compact:o=[so],l=[sl],t=[st]"

// T5: Holder slot replaced between store and del(), AND target slot replaced.
/proc/t5()
	var/turf/ov_base/T1 = locate(1, 5, 1)
	var/turf/ov_base/T2 = locate(2, 5, 1)
	var/turf/ov_base/T3 = locate(3, 5, 1)
	var/datum/ov_target/target = new(5)
	var/list/L = list("hello")
	var/datum/ov_holder/H = new

	// T1 and T2 hold target; replace T1 via ChangeTurf; keep on T2, re-add on T1
	T1.ref = target
	T2.ref = target
	T3.ref = L
	H.ref = L
	var/turf/ov_alt/T1_new = new /turf/ov_alt(T1)
	var/turf/ov_alt/T3_new = new /turf/ov_alt(T3)
	var/mid = "[isnull(T1_new.ref)],[T2.ref == target],[isnull(T3_new.ref)],[H.ref == L]"
	T1_new.ref = target
	ov_kill(target)
	del(L)
	var/after_h = "[isnull(T1_new.ref)],[isnull(T2.ref)],[isnull(H.ref)]"
	del(H)

	// Target turf slot replaced while held by 140 objects/lists (>MAX_MULTI)
	var/turf/ov_base/T4 = locate(4, 5, 1)
	var/list/holders = list()
	for(var/i = 1 to 140)
		var/datum/ov_holder/oh = new
		oh.ref = T4
		holders += oh
	var/turf/ov_alt/T4_new = new /turf/ov_alt(T4)
	var/ok_alt = 0
	for(var/datum/ov_holder/oh in holders)
		if(oh.ref == T4_new && istype(oh.ref, /turf/ov_alt))
			ok_alt++
	del(T4_new)
	var/ok_base = 0
	for(var/datum/ov_holder/oh in holders)
		if(!isnull(oh.ref) && istype(oh.ref, /turf/ov_base))
			ok_base++
		del(oh)
	return "mid=[mid]|after_h=[after_h]|turf_repl=[ok_alt],[ok_base]"

/world/New()
	..()
	var/list/lines = list()
	for(var/i = 1 to 5)
		var/p = text2path("/proc/t[i]")
		lines += "T[i]=[call(p)()]"
	text2file(jointext(lines, "\n") + "\n", "oracle_delrefs_overflow.txt")
