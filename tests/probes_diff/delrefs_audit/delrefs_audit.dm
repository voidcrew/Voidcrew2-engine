// Exhaustive differential audit of del() reference scrubbing across every
// DM storage path, list/alist mutation, built-in view, call chain, and special type.

/world
	name = "delrefs_audit"
	tick_lag = 1
	sleep_offline = 0
	maxx = 5
	maxy = 5
	maxz = 1
	turf = /turf/da_base
	area = /area/da_base

/area/da_base
	var/a_ref

/area/da_custom
	var/a_ref

/turf/da_base
	var/t_ref
	var/t_num = 1

/turf/da_alt
	var/t_ref
	var/t_num = 2

/datum/da_target
	var/id = 0
	var/name = "tgt"

/datum/da_target/New(nid)
	..()
	id = nid

/datum/da_box
	var/direct_ref
	var/var_by_name
	var/ctor_ref
	var/static/s_ref
	var/static/s_list

/datum/da_box/New(arg_ref)
	..()
	ctor_ref = arg_ref

/obj/da_obj
	name = "da_obj"
	var/o_ref

/obj/da_big
	name = "da_big"
	bound_width = 64
	bound_height = 64
	var/o_ref

/mob/da_mob
	name = "da_mob"
	var/m_ref

/mob/da_mob/verb/da_ping()
	return 1

/image/da_img
	var/i_ref

/mutable_appearance/da_ma
	var/ma_ref

var/global/da_g_ref
var/global/da_g_list
var/global/da_log = ""

/proc/da_kill(x)
	del(x)

// T1: All object var write paths (direct, vars[], New() arg, static, global,
// world var, turf, area, mob, obj, image, mutable_appearance) for both object and list targets.
/proc/t1()
	var/datum/da_target/d = new(11)
	var/datum/da_box/b = new(d)
	b.direct_ref = d
	b.vars["var_by_name"] = d
	b.s_ref = d
	da_g_ref = d
	var/turf/da_base/T = locate(1, 1, 1)
	T.t_ref = d
	var/area/da_base/A = T.loc
	A.a_ref = d
	var/mob/da_mob/M = new(T)
	M.m_ref = d
	var/obj/da_obj/O = new(T)
	O.o_ref = d
	var/image/da_img/I = new()
	I.i_ref = d
	var/mutable_appearance/da_ma/MA = new()
	MA.ma_ref = d

	da_kill(d)
	var/r_obj = "[isnull(b.direct_ref)],[isnull(b.var_by_name)],[isnull(b.ctor_ref)],[isnull(b.s_ref)],[isnull(da_g_ref)],[isnull(T.t_ref)],[isnull(A.a_ref)],[isnull(M.m_ref)],[isnull(O.o_ref)],[isnull(I.i_ref)],[isnull(MA.ma_ref)]"

	var/list/L = list("k")
	var/datum/da_box/b2 = new(L)
	b2.direct_ref = L
	b2.vars["var_by_name"] = L
	b2.s_list = L
	da_g_list = L
	T.t_ref = L
	A.a_ref = L
	M.m_ref = L
	O.o_ref = L
	I.i_ref = L
	MA.ma_ref = L

	del(L)
	var/r_list = "[isnull(b2.direct_ref)],[isnull(b2.var_by_name)],[isnull(b2.ctor_ref)],[isnull(b2.s_list)],[isnull(da_g_list)],[isnull(T.t_ref)],[isnull(A.a_ref)],[isnull(M.m_ref)],[isnull(O.o_ref)],[isnull(I.i_ref)],[isnull(MA.ma_ref)]"

	del(b)
	del(b2)
	del(M)
	del(O)
	del(I)
	del(MA)
	return "obj=[r_obj]|list=[r_list]"

// T2: All /list mutating ops, nested lists, list held only by another list, and args list.
/proc/da_args_check(datum/da_target/a, list/al)
	var/list/A = args
	da_kill(a)
	del(al)
	return "[isnull(A[1])],[isnull(A[2])],[isnull(a)],[isnull(al)]"

/proc/t2()
	var/datum/da_target/d1 = new(1)
	var/datum/da_target/d2 = new(2)
	var/datum/da_target/d3 = new(3)

	var/list/L_add = list()
	L_add += d1
	var/list/L_or = list()
	L_or |= d1
	var/list/L_sub = list(d1, d2)
	L_sub -= d2
	var/list/L_and = list(d1, d2)
	L_and &= list(d1, d3)
	var/list/L_xor = list(d2)
	L_xor ^= list(d2, d1)
	var/list/L_madd = list()
	L_madd.Add(d1)
	var/list/L_ins = list("a", "b")
	L_ins.Insert(2, d1)
	var/list/L_swap = list("x", d1)
	L_swap.Swap(1, 2)
	var/list/L_cut = list("a", d2, "b")
	L_cut.Cut(2, 3)
	L_cut += d1
	var/list/L_copy = L_add.Copy()
	var/list/L_splice = list("p", "q", "r")
	L_splice.Splice(2, 3, d1)
	var/list/L_idx = list("a", "b")
	L_idx[2] = d1
	var/list/L_ak = list()
	L_ak[d1] = "v1"
	var/list/L_av = list()
	L_av["k1"] = d1
	var/list/L_len = list("a", "b", "c")
	L_len.len = 1
	L_len.len = 3
	L_len[3] = d1
	// 4-deep nested lists
	var/list/n4 = list(d1)
	var/list/n3 = list(n4)
	var/list/n2 = list(n3)
	var/list/n1 = list(n2)

	da_kill(d1)
	var/r1 = "[isnull(L_add[1])],[isnull(L_or[1])],[isnull(L_sub[1])],[isnull(L_and[1])],[isnull(L_xor[1])],[isnull(L_madd[1])],[isnull(L_ins[2])],[isnull(L_swap[1])],[isnull(L_cut[3])],[isnull(L_copy[1])],[isnull(L_splice[2])],[isnull(L_idx[2])],[isnull(L_ak[1])],[isnull(L_av["k1"])],[isnull(L_len[3])],[isnull(n1[1][1][1][1])]"

	// List held only by another list, deleted via outer[1]
	var/list/outer = list(list(d2))
	del(outer[1])
	var/r_inner = "[isnull(outer[1])],[refcount(d2)]"

	// args list
	var/datum/da_target/da = new(9)
	var/list/dla = list(1, 2)
	var/r_args = da_args_check(da, dla)

	del(d2)
	del(d3)
	return "ops=[r1]|inner=[r_inner]|args=[r_args]"

// T3: All /alist mutating ops + nested alists + list-in-alist / alist-in-list.
/proc/t3()
	var/datum/da_target/d1 = new(1)
	var/datum/da_target/d2 = new(2)
	var/datum/da_target/keep = new(3)

	var/alist/A_kv = alist()
	A_kv[d1] = "v_d1"
	A_kv["k_d1"] = d1
	A_kv[keep] = keep

	var/alist/A_add = alist()
	A_add += alist(d1 = "a", "b" = d1)

	var/alist/A_or = alist("keep" = 1)
	A_or |= alist(d1 = 2, "x" = d1)

	var/alist/A_sub = alist(d1 = 1, d2 = 2)
	A_sub -= d2

	var/alist/A_and = alist(d1 = 1, d2 = 2)
	A_and &= list(d1)

	var/alist/A_madd = alist()
	A_madd.Add(alist("m" = d1))

	var/alist/A_copy = A_kv.Copy()

	var/alist/A_cut = alist(d2 = 9)
	A_cut.Cut()
	A_cut[d1] = "after_cut"

	var/alist/A_len = alist(d2 = 9)
	A_len.len = 0
	A_len["after_len"] = d1

	var/alist/A_nest_inner = alist("deep" = d1)
	var/alist/A_nest_outer = alist("sub" = A_nest_inner)
	var/list/L_holds_al = list(A_nest_inner)

	da_kill(d1)
	var/r_d1 = "[A_kv.len],[isnull(A_kv["k_d1"])],[A_kv[keep]==keep]|[A_add.len],[isnull(A_add["b"])]|[A_or.len],[isnull(A_or["x"])]|[A_sub.len]|[A_and.len]|[isnull(A_madd["m"])]|[A_copy.len],[isnull(A_copy["k_d1"])]|[A_cut.len]|[isnull(A_len["after_len"])]|[isnull(A_nest_outer["sub"]["deep"])]"

	var/r_del_al = "ok"
	try
		del(A_nest_inner)
	catch(var/exception/e)
		r_del_al = "E:[e.name]"
	var/r_after_al = "[isnull(A_nest_outer["sub"])],[isnull(L_holds_al[1])]"

	del(d2)
	del(keep)
	return "d1=[r_d1]|del_al=[r_del_al]|after_al=[r_after_al]"

// T4: Built-in lists & fields: contents, loc, locs (multi-tile), world.contents,
// vis_contents, vis_locs, overlays, underlays, image.loc, filters (render_source),
// verbs, regex.group.
/proc/t4()
	var/turf/T1 = locate(2, 2, 1)
	var/obj/da_obj/holder = new(T1)
	var/obj/da_obj/child = new(holder)
	var/obj/da_big/big = new(T1)
	var/big_locs_before = big.locs.len
	var/in_wc_before = (child in world.contents)

	// vis_contents / vis_locs
	var/obj/da_obj/vis_h = new(T1)
	var/obj/da_obj/vis_m = new(T1)
	vis_h.vis_contents += vis_m
	var/vis_before = "[vis_h.vis_contents.len],[vis_m.vis_locs.len]"

	// overlays / underlays from an object and a mutable_appearance
	var/obj/da_obj/ov_src = new(T1)
	ov_src.name = "ov_src"
	var/mutable_appearance/da_ma/ov_ma = new()
	ov_ma.name = "ov_ma"
	holder.overlays += ov_src
	holder.underlays += ov_ma

	// image.loc pointing to obj, mob, turf, datum
	var/obj/da_obj/img_o = new(T1)
	var/mob/da_mob/img_m = new(T1)
	var/datum/da_target/img_d = new(44)
	var/image/i_o = image(loc = img_o)
	var/image/i_m = image(loc = img_m)
	var/image/i_d = image(loc = img_d)

	// filters with render_source and named filter
	var/obj/da_obj/flt_owner = new(T1)
	var/matrix/flt_mat = matrix()
	flt_owner.filters += filter(type = "alpha", render_source = "*rs_test")
	flt_owner.filters += filter(type = "color", color = list(1,0,0, 0,1,0, 0,0,1))
	var/list/saved_filters = flt_owner.filters

	// verbs
	var/mob/da_mob/vmob = new(T1)
	var/list/saved_verbs = vmob.verbs

	// regex.group
	var/regex/R = regex("(a)(b)")
	R.Find("ab")
	var/datum/da_target/rg_d = new(55)
	R.group += rg_d
	R.group["k"] = rg_d

	// Now delete targets and verify
	da_kill(child)
	var/after_child = "[holder.contents.len],[child in world.contents]"

	da_kill(vis_m)
	var/after_vis_m = "[vis_h.vis_contents.len]"
	var/obj/da_obj/vis_m2 = new(T1)
	vis_h.vis_contents += vis_m2
	da_kill(vis_h)
	var/after_vis_h = "[vis_m2.vis_locs.len]"
	del(vis_m2)

	da_kill(ov_src)
	da_kill(ov_ma)
	var/after_ov = "[holder.overlays.len],[holder.underlays.len]"

	da_kill(img_o)
	da_kill(img_m)
	da_kill(img_d)
	var/after_img = "[isnull(i_o.loc)],[isnull(i_m.loc)],[isnull(i_d.loc)]"

	da_kill(flt_mat)
	var/flt_after_mat = "[flt_owner.filters.len]"
	da_kill(flt_owner)
	var/flt_after_owner = "[isnull(saved_filters)],[saved_filters.len]"

	da_kill(vmob)
	var/verbs_after = "[isnull(saved_verbs)]"

	da_kill(rg_d)
	var/rg_after = "[isnull(R.group[3])],[isnull(R.group["k"])]"

	del(big)
	var/big_after = "[isnull(big)]"
	del(holder)
	del(i_o)
	del(i_m)
	del(i_d)
	del(R)
	return "wc=[in_wc_before],big=[big_locs_before]->[big_after]|child=[after_child]|vis=[vis_before]->[after_vis_m],[after_vis_h]|ov=[after_ov]|img=[after_img]|flt=[flt_after_mat],[flt_after_owner]|verbs=[verbs_after]|rg=[rg_after]"

// T5: callee / caller chains (caller.src and caller.usr right after del inside callee),
// plus call()() and CALLBACK-style datum with arg list.
/datum/da_chain_node
	var/tag_id = 0

/datum/da_chain_node/proc/outer_call(datum/da_chain_node/callee_obj, mob/da_mob/u)
	usr = u
	var/r = callee_obj.inner_kill(src, u)
	return "outer_ok:[r]"

/datum/da_chain_node/proc/inner_kill(datum/da_chain_node/c_src, mob/da_mob/c_usr)
	var/before = "[caller.src == c_src],[caller.usr == c_usr]"
	da_kill(c_src)
	da_kill(c_usr)
	var/after = "[isnull(caller.src)],[caller.src == null],[isnull(caller.usr)],[caller.usr == null]"
	da_log = "b=[before],a=[after]"
	return da_log

/datum/da_callback
	var/datum/object
	var/delegate
	var/list/arguments

/datum/da_callback/New(o, d, list/a)
	object = o
	delegate = d
	arguments = a

/datum/da_callback/proc/invoke()
	if(isnull(object))
		return "null_obj:[isnull(arguments[1])],[arguments[2]]"
	return call(object, delegate)(arglist(arguments))

/datum/da_cb_recv
/datum/da_cb_recv/proc/echo(a, b)
	return "echo:[isnull(a)],[b]"

/proc/t5()
	da_log = ""
	var/datum/da_chain_node/n1 = new
	var/datum/da_chain_node/n2 = new
	var/mob/da_mob/u = new
	var/r_chain = n1.outer_call(n2, u)
	var/chain_inner = da_log
	del(n2)

	var/datum/da_cb_recv/recv1 = new
	var/datum/da_target/arg1 = new(1)
	var/datum/da_callback/cb1 = new(recv1, "echo", list(arg1, "keep"))
	da_kill(arg1)
	var/r_cb1 = cb1.invoke()
	del(recv1)
	del(cb1)

	var/datum/da_cb_recv/recv2 = new
	var/datum/da_target/arg2 = new(2)
	var/datum/da_callback/cb2 = new(recv2, "echo", list(arg2, "keep2"))
	da_kill(recv2)
	da_kill(arg2)
	var/r_cb2 = cb2.invoke()
	del(cb2)

	return "chain=[isnull(r_chain) ? "null" : r_chain],inner=[chain_inner]|cb1=[r_cb1]|cb2=[r_cb2]"

// T6: spawn() capturing src, usr, proc args, locals + values in sleep across delete.
var/global/da_t6_spawn_live = ""
var/global/da_t6_spawn_dead_src = ""
var/global/da_t6_sleep_iter = ""

/datum/da_spawner
	var/label = ""

/datum/da_spawner/proc/launch_live(datum/da_target/p_arg, list/p_list, mob/da_mob/u)
	var/datum/da_target/p_loc = p_arg
	usr = u
	spawn(1)
		da_t6_spawn_live = "src=[isnull(src)],usr=[isnull(usr)],arg=[isnull(p_arg)],loc=[isnull(p_loc)],lst=[isnull(p_list)]"

/datum/da_spawner/proc/launch_dead_src()
	da_t6_spawn_dead_src = "started;"
	spawn(1)
		da_t6_spawn_dead_src += "RESUMED"

/proc/da_t6_iter_sleeper(datum/da_target/d1, datum/da_target/d2)
	set waitfor = 0
	var/list/L = list(d1, d2)
	var/out = ""
	for(var/x in L)
		sleep(1)
		out += "[isnull(x)],"
	da_t6_sleep_iter = out

/proc/da_t6_start()
	da_t6_spawn_live = "pending"
	da_t6_spawn_dead_src = "pending"
	da_t6_sleep_iter = "pending"
	var/datum/da_spawner/s1 = new
	var/datum/da_spawner/s2 = new
	var/datum/da_target/a1 = new(1)
	var/list/l1 = list("x")
	var/mob/da_mob/u1 = new
	s1.launch_live(a1, l1, u1)
	s2.launch_dead_src()
	var/datum/da_target/i1 = new(2)
	var/datum/da_target/i2 = new(3)
	da_t6_iter_sleeper(i1, i2)
	da_kill(a1)
	del(l1)
	da_kill(u1)
	da_kill(s2)
	da_kill(i1)
	da_kill(i2)
	return "started"

/proc/da_tick()
	return "tick"

/proc/da_t6_read()
	return "live=[da_t6_spawn_live]|dead_src=[da_t6_spawn_dead_src]|iter=[da_t6_sleep_iter]"

/proc/t6()
	da_t6_start()
	sleep(4)
	return da_t6_read()

// T7: Special built-in types: savefile (incl. del inside Write()), regex (incl. cursor),
// icon, matrix, database, exception, and animate() holding a deleted datum.
/datum/da_sf_root
	var/datum/da_sf_child/first
	var/datum/da_sf_child/second
	var/list/saved_list

/datum/da_sf_child
	var/kill_target
	var/tag_val = 0

/datum/da_sf_child/Write(savefile/F)
	..()
	if(kill_target)
		var/t = kill_target
		kill_target = null
		da_kill(t)

/proc/t7()
	// 1. savefile + del() during Write()
	var/savefile/F = new("da_t7_tmp.sav")
	var/datum/da_sf_root/root = new
	var/datum/da_sf_child/c1 = new
	c1.tag_val = 1
	var/datum/da_sf_child/c2 = new
	c2.tag_val = 2
	c2.kill_target = c1
	root.first = c1
	root.second = c2
	F["root"] << root
	var/sf_after_write = "[isnull(c1)],[isnull(root.first)],[!isnull(c2)]"
	var/list/sf_holder = list(F)
	del(F)
	var/sf_after_del = "[isnull(F)],[isnull(sf_holder[1])]"
	fdel("da_t7_tmp.sav")
	del(c2)
	del(root)

	// 2. regex + del(R)
	var/regex/R = regex("t", "g")
	var/r_find1 = R.Find("ttt")
	var/r_find2 = R.Find("ttt")
	var/list/r_holder = list(R)
	del(R)
	var/r_after = "[r_find1],[r_find2],[isnull(R)],[isnull(r_holder[1])]"

	// 3. icon (local, alias, global, object var, list, alist, atom.icon snapshot preserved)
	var/icon/I = new()
	var/icon/I_alias = I
	da_g_ref = I
	var/obj/da_obj/io = new
	io.o_ref = I
	io.icon = I
	var/list/i_holder = list(I)
	var/alist/i_al = alist("k" = I)
	del(I)
	var/i_after = "[isnull(I)],[isnull(I_alias)],[isnull(da_g_ref)],[isnull(io.o_ref)],[isnull(i_holder[1])],[isnull(i_al["k"])],[isicon(io.icon)]"
	del(io)

	// 4. matrix
	var/matrix/M = matrix()
	M.Scale(2)
	var/obj/da_obj/mo = new
	mo.transform = M
	var/list/m_holder = list(M)
	del(M)
	var/matrix/mo_m = mo.transform
	var/m_after = "[isnull(M)],[isnull(m_holder[1])],[mo_m.a]"
	del(mo)

	// 5. database
	var/database/db = new()
	var/list/db_holder = list(db)
	del(db)
	var/db_after = "[isnull(db)],[isnull(db_holder[1])]"

	// 6. exception (caught error + thrown datum)
	var/exception/caught_e
	try
		CRASH("da_boom")
	catch(var/exception/e)
		caught_e = e
	var/list/e_holder = list(caught_e)
	del(caught_e)
	var/datum/da_target/td = new(88)
	var/caught_d
	try
		throw td
	catch(var/x)
		caught_d = x
	var/list/td_holder = list(caught_d)
	da_kill(td)
	var/exc_after = "[isnull(caught_e)],[isnull(e_holder[1])],[isnull(caught_d)],[isnull(td_holder[1])]"

	// 7. animate() while object holds a datum that is then deleted
	var/obj/da_obj/ao = new(locate(3, 3, 1))
	var/datum/da_target/ad = new(99)
	ao.o_ref = ad
	animate(ao, pixel_x = 12, time = 50)
	da_kill(ad)
	var/anim_after = "[isnull(ao.o_ref)],[isnull(ad)]"
	del(ao)

	return "sf=[sf_after_write]/[sf_after_del]|re=[r_after]|ic=[i_after]|mx=[m_after]|db=[db_after]|ex=[exc_after]|an=[anim_after]"

// T8: ChangeTurf (new /turf/B(T)), list held by replaced turf, del(turf), turf contents & vars.
/proc/t8()
	var/turf/da_base/T = locate(4, 4, 1)
	var/datum/da_target/d1 = new(1)
	var/datum/da_target/d2 = new(2)
	var/list/L_only = list(d2)
	var/list/L_shared = list("keep")
	T.t_ref = d1
	var/rc_d1_before = refcount(d1)
	var/obj/da_obj/m = new(T)

	// Replace turf: old t_ref must release d1, movable stays in T.contents
	var/turf/da_alt/T2 = new /turf/da_alt(T)
	var/after_ct1 = "[T == T2],[T2.type],[isnull(T2.t_ref)],[refcount(d1)],[m.loc == T2],[m in T2.contents]"

	// Now store L_only solely on T2 and drop local, then replace T2 -> L_only must drop d2 refcount
	T2.t_ref = L_only
	L_only = null
	var/rc_d2_on_turf = refcount(d2)
	var/turf/da_base/T3 = new /turf/da_base(T2)
	var/rc_d2_after_ct = refcount(d2)

	// Store L_shared and d1 on T3, replace T3, then del(L_shared) and del(d1)
	var/datum/da_box/H = new
	H.direct_ref = L_shared
	T3.t_ref = L_shared
	var/turf/da_alt/T4 = new /turf/da_alt(T3)
	T4.t_ref = d1
	da_kill(d1)
	del(L_shared)
	var/after_dels = "[isnull(T4.t_ref)],[isnull(H.direct_ref)]"

	// del(m) while on replaced turf
	da_kill(m)
	var/m_gone = "[T4.contents.len]"

	// del(T4) replaces with world.turf, nulling T4 local while alias stays valid pointing to new turf
	var/turf/T4_alias = T4
	T4.t_ref = d2
	del(T4)
	var/after_del_t = "[isnull(T4)],[!isnull(T4_alias)],[T4_alias.type],[isnull(T4_alias:t_ref)],[refcount(d2)]"

	del(H)
	del(d2)
	return "ct1=[after_ct1]|d2=[rc_d1_before],[rc_d2_on_turf]->[rc_d2_after_ct]|dels=[after_dels]|m=[m_gone]|delt=[after_del_t]"

/world/New()
	..()
	var/list/lines = list()
	for(var/i = 1 to 8)
		var/p = text2path("/proc/t[i]")
		lines += "T[i]=[call(p)()]"
	text2file(jointext(lines, "\n") + "\n", "oracle_delrefs_audit.txt")
