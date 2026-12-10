// Returned-list lifetime & reclamation differential fixture (Item 4).
// Tests direct stack consumption, multi-frame returns, sleep, spawn, discard,
// stored-before-return, recursion, returning src/arg, and crossing 200,000 objects.

/world
	name = "refcount_ret"
	tick_lag = 1
	sleep_offline = 0
	maxx = 2
	maxy = 2
	maxz = 1

/datum/rr_item
	var/tag_id = 0

/datum/rr_item/New(n)
	tag_id = n

/datum/rr_holder
	var/list/stored
	var/ref

var/global/rr_log = ""
var/global/list/rr_g_list
var/global/rr_t3_res = ""
var/global/rr_t4_res = ""

/datum/rr_tmp
	var/id = 0

/datum/rr_tmp/New(n)
	id = n

/datum/rr_tmp/Del()
	rr_log += "DEL([id]);"
	..()

/datum/rr_tmp/proc/ping()
	rr_log += "PING([id]);"
	return id

/datum/rr_tmp/proc/ret_self()
	return src

/proc/rr_make(datum/d)
	var/list/L = list()
	L += d
	return L

/proc/rr_make_assoc(datum/d)
	var/list/L = list()
	L["k"] = d
	return L

/proc/rr_make_pair(datum/d)
	return list(d, "ok")

/proc/rr_pass(list/L)
	return L[1]

/proc/rr_f1(datum/d)
	var/list/L = list(d, "deep")
	return L

/proc/rr_f2(datum/d)
	return rr_f1(d)

/proc/rr_f3(datum/d)
	return rr_f2(d)

/proc/rr_f4(datum/d)
	return rr_f3(d)

/proc/rr_id(x)
	return x

/proc/rr_churn_settle()
	var/datum/rr_item/tmp = new(0)
	return tmp ? 1 : 0

// T1: Direct consumption on caller's stack: iterated, indexed, assoc-indexed,
// passed as arg, length(), `in`, and returned-value usability + release.
// Each case runs in a helper proc so dd.exe's function-scoped loop/temp locals
// do not mask whether the returned list itself was released.
/proc/rr_t1_iter(datum/rr_item/d)
	var/ok = 0
	for(var/x in rr_make(d))
		if(x == d)
			ok++
	return ok

/proc/rr_t1_idx(datum/rr_item/d)
	return (rr_make(d)[1] == d)

/proc/rr_t1_assoc(datum/rr_item/d)
	return (rr_make_assoc(d)["k"] == d)

/proc/rr_t1_arg(datum/rr_item/d)
	return (rr_pass(rr_make(d)) == d)

/proc/rr_t1_len(datum/rr_item/d)
	return length(rr_make_pair(d))

/proc/rr_t1_in(datum/rr_item/d)
	return (d in rr_make(d))

/proc/t1()
	var/datum/rr_item/d = new(1)
	var/iter_ok = rr_t1_iter(d)
	var/rc1 = refcount(d)

	var/idx_ok = rr_t1_idx(d)
	var/rc2 = refcount(d)

	var/assoc_ok = rr_t1_assoc(d)
	var/rc3 = refcount(d)

	var/arg_ok = rr_t1_arg(d)
	var/rc4 = refcount(d)

	var/len_ok = rr_t1_len(d)
	var/rc5 = refcount(d)

	var/in_ok = rr_t1_in(d)
	var/rc6 = refcount(d)

	return "ok=[iter_ok],[idx_ok],[assoc_ok],[arg_ok],[len_ok],[in_ok]|rc=[rc1],[rc2],[rc3],[rc4],[rc5],[rc6]"

// T2: Multi-frame return chain (f4->f3->f2->f1), thrown away in statement position
// (once and in a loop), both usable when consumed and released when done.
/proc/rr_t2_iter(datum/rr_item/d)
	var/seen = 0
	for(var/x in rr_f4(d))
		if(x == d)
			seen++
	return seen

/proc/t2()
	var/datum/rr_item/d = new(2)
	var/deep_ok = (rr_f4(d)[1] == d && rr_f4(d)[2] == "deep")
	var/rc1 = refcount(d)

	// Thrown away once
	rr_make(d)
	var/rc2 = refcount(d)

	// Thrown away 50 times in a loop
	for(var/i = 1 to 50)
		rr_f4(d)
	var/rc3 = refcount(d)

	// Iterate multi-frame returned list directly
	var/seen = rr_t2_iter(d)
	var/rc4 = refcount(d)
	return "deep=[deep_ok],seen=[seen]|rc=[rc1],[rc2],[rc3],[rc4]"

// T3: Returned list used across sleep(), while another proc runs and settles mid-sleep!
// Case A: for(x in rr_make(d)) sleep(1)
// Case B: rr_make(d)[rr_sleep_one()]  (returned list parked on caller operand stack across sleep!)
// Case C: rr_sleep_arg(rr_make(d))
// Case D: rr_sleep_make(d)[rr_churn_settle()] (sleeping callee returns list, caller settles before popping it!)
var/global/datum/rr_item/rr_t3_dA
var/global/datum/rr_item/rr_t3_dB
var/global/datum/rr_item/rr_t3_dC
var/global/datum/rr_item/rr_t3_dD
var/global/rr_t3_okA = 0
var/global/rr_t3_okB = 0
var/global/rr_t3_okC = 0
var/global/rr_t3_okD = 0

/proc/rr_sleep_one()
	sleep(1)
	return 1

/proc/rr_sleep_make(datum/rr_item/d)
	sleep(1)
	var/list/L = list(d)
	return L

/proc/rr_t3_workerA(datum/rr_item/d)
	set waitfor = 0
	for(var/x in rr_make(d))
		sleep(1)
		if(x == d)
			rr_t3_okA++

/proc/rr_t3_workerB(datum/rr_item/d)
	set waitfor = 0
	var/v = rr_make(d)[rr_sleep_one()]
	if(v == d)
		rr_t3_okB = 1

/proc/rr_t3_sleep_arg(list/L, datum/rr_item/d)
	set waitfor = 0
	sleep(1)
	if(L[1] == d)
		rr_t3_okC = 1

/proc/rr_t3_workerD(datum/rr_item/d)
	set waitfor = 0
	var/v = rr_sleep_make(d)[rr_churn_settle()]
	if(v == d)
		rr_t3_okD = 1

/proc/rr_t3_start()
	rr_t3_okA = 0
	rr_t3_okB = 0
	rr_t3_okC = 0
	rr_t3_okD = 0
	rr_t3_dA = new(31)
	rr_t3_dB = new(32)
	rr_t3_dC = new(33)
	rr_t3_dD = new(34)
	rr_t3_workerA(rr_t3_dA)
	rr_t3_workerB(rr_t3_dB)
	rr_t3_sleep_arg(rr_make(rr_t3_dC), rr_t3_dC)
	rr_t3_workerD(rr_t3_dD)
	// Force an in-flight settle while all four workers are parked in sleep(1)!
	rr_churn_settle()
	return "started"

/proc/rr_tick()
	rr_churn_settle()
	return "tick"

/proc/rr_t3_read()
	var/rA = refcount(rr_t3_dA)
	var/rB = refcount(rr_t3_dB)
	var/rC = refcount(rr_t3_dC)
	var/rD = refcount(rr_t3_dD)
	var/res = "ok=[rr_t3_okA],[rr_t3_okB],[rr_t3_okC],[rr_t3_okD]|rc=[rA],[rB],[rC],[rD]"
	rr_t3_dA = null
	rr_t3_dB = null
	rr_t3_dC = null
	rr_t3_dD = null
	return res

/proc/t3()
	rr_t3_start()
	sleep(3)
	return rr_t3_read()

// T4: Returned list inside spawn(): iterated, thrown away, returned from spawn, stored in global.
var/global/datum/rr_item/rr_t4_d1
var/global/datum/rr_item/rr_t4_d2
var/global/datum/rr_item/rr_t4_d3
var/global/datum/rr_item/rr_t4_d4
var/global/rr_t4_seen = 0

/proc/rr_t4_start()
	rr_t4_seen = 0
	rr_t4_d1 = new(41)
	rr_t4_d2 = new(42)
	rr_t4_d3 = new(43)
	rr_t4_d4 = new(44)
	rr_g_list = null
	spawn(0)
		for(var/x in rr_make(rr_t4_d1))
			if(x == rr_t4_d1)
				rr_t4_seen++
	spawn(0)
		rr_make(rr_t4_d2)
	spawn(0)
		return rr_make(rr_t4_d3)
	spawn(0)
		rr_g_list = rr_make(rr_t4_d4)
	return "started"

/proc/rr_t4_read()
	var/r1 = refcount(rr_t4_d1)
	var/r2 = refcount(rr_t4_d2)
	var/r3 = refcount(rr_t4_d3)
	var/r4_kept = refcount(rr_t4_d4)
	var/kept_ok = (!isnull(rr_g_list) && rr_g_list[1] == rr_t4_d4)
	rr_g_list = null
	var/r4_drop = refcount(rr_t4_d4)
	var/res = "seen=[rr_t4_seen],kept=[kept_ok]|rc=[r1],[r2],[r3],[r4_kept]->[r4_drop]"
	rr_t4_d1 = null
	rr_t4_d2 = null
	rr_t4_d3 = null
	rr_t4_d4 = null
	return res

/proc/t4()
	rr_t4_start()
	sleep(3)
	return rr_t4_read()

// T5: Returned list stored BEFORE return (in holder var, global, outer list):
// must stay alive and usable, then release when that holder drops it.
/proc/rr_store_and_return(datum/rr_item/d, datum/rr_holder/H)
	var/list/L = list(d, "stored")
	H.stored = L
	return L

/proc/t5()
	var/datum/rr_item/d = new(5)
	var/datum/rr_holder/H = new
	var/ok1 = (rr_store_and_return(d, H)[2] == "stored")
	var/rc_kept = refcount(d)
	var/ok2 = (!isnull(H.stored) && H.stored[1] == d && H.stored.len == 2)
	H.stored = null
	var/rc_drop = refcount(d)

	// Stored in caller's local, used, then local cleared
	var/list/locL = rr_make(d)
	var/rc_loc = refcount(d)
	var/ok3 = (locL[1] == d)
	locL = null
	var/rc_loc_drop = refcount(d)

	del(H)
	return "ok=[ok1],[ok2],[ok3]|rc=[rc_kept]->[rc_drop],[rc_loc]->[rc_loc_drop]"

// T6: Recursion returning lists and consuming child returned lists directly.
/proc/rr_rec(datum/rr_item/d, depth)
	if(depth <= 0)
		return list(d)
	// Consume child list directly on operand stack, also discard a sibling returned list
	var/first = rr_rec(d, depth - 1)[1]
	rr_make(d)
	return list(first, depth)

/proc/t6()
	var/datum/rr_item/d = new(6)
	var/ok = (rr_rec(d, 8)[1] == d && rr_rec(d, 8)[2] == 8)
	var/rc = refcount(d)
	return "ok=[ok]|rc=[rc]"

// T7: Returning src or an argument, and temporary receiver Del() on helper exit.
/proc/rr_t7_self()
	var/datum/rr_tmp/held = new(1)
	var/same = (held.ret_self() == held)
	var/rc_held = refcount(held)
	held = null
	return "[same],[rc_held]"

/proc/rr_t7_ping()
	var/p = (new /datum/rr_tmp(2)).ping()
	rr_log += "AFTER_PING;"
	return p

/proc/rr_t7_chain()
	var/r_id = (new /datum/rr_tmp(3)).ret_self().ping()
	rr_log += "AFTER_CHAIN;"
	return r_id

/proc/t7()
	var/datum/rr_item/d = new(7)
	var/ok_id_direct = (rr_id(rr_make(d))[1] == d)
	var/rc1 = refcount(d)

	var/list/L = list(d)
	var/ok_id_held = (rr_id(L)[1] == d)
	var/rc2 = refcount(d)
	L = null
	var/rc3 = refcount(d)

	rr_log = ""
	var/s_res = rr_t7_self()
	var/log_held = rr_log

	rr_log = ""
	var/p = rr_t7_ping()
	var/log_ping = rr_log

	rr_log = ""
	var/r_id = rr_t7_chain()
	var/log_chain = rr_log

	return "id=[ok_id_direct],[ok_id_held]|rc=[rc1],[rc2],[rc3]|self=[s_res],[log_held]|ping=[p],[log_ping]|chain=[r_id],[log_chain]"

// T8: Returned lists past the 200,000-object threshold (including crossing mid-flight
// while a returned list is deferred on a caller's stack!).
var/global/list/rr_ballast
var/global/datum/rr_item/rr_t8_d
var/global/rr_t8_mid = ""

/proc/rr_grow_ballast()
	rr_ballast = list()
	rr_ballast.len = 200050
	for(var/i = 1 to 200050)
		rr_ballast[i] = list()
	return 1

/proc/rr_t8_start()
	rr_t8_d = new(8)
	// Trigger enter_large_world while a returned list sits on our operand stack!
	var/cross_ok = (rr_make(rr_t8_d)[rr_grow_ballast()] == rr_t8_d)
	// Now past 200,000 objects: run direct consumption, multi-frame, discard, recursion, stored-before-return
	var/seen = 0
	for(var/x in rr_make(rr_t8_d))
		if(x == rr_t8_d)
			seen++
	var/idx_ok = (rr_f4(rr_t8_d)[1] == rr_t8_d)
	rr_make(rr_t8_d)
	var/rec_ok = (rr_rec(rr_t8_d, 5)[1] == rr_t8_d)
	var/datum/rr_holder/H = new
	var/st_ok = (rr_store_and_return(rr_t8_d, H)[2] == "stored")
	var/kept_ok = (!isnull(H.stored) && H.stored[1] == rr_t8_d)
	H.stored = null
	del(H)
	rr_t8_mid = "[cross_ok],[seen],[idx_ok],[rec_ok],[st_ok],[kept_ok]"
	return "started"

/proc/rr_t8_read()
	var/rc = refcount(rr_t8_d)
	rr_t8_d = null
	rr_ballast = null
	return "ok=[rr_t8_mid]|rc=[rc]"

/proc/t8()
	rr_t8_start()
	sleep(3)
	return rr_t8_read()

/world/New()
	..()
	var/list/lines = list()
	for(var/i = 1 to 8)
		var/p = text2path("/proc/t[i]")
		lines += "T[i]=[call(p)()]"
	text2file(jointext(lines, "\n") + "\n", "oracle_refcount_ret.txt")
