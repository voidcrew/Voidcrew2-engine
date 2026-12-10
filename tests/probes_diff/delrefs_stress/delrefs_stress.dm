// Randomized multi-seed differential stress test for del() reference scrubbing.
// Uses a 24-bit-exact PRNG (f32-safe in DM) across several fixed seeds, creating
// thousands of objects and lists across a random mix of reference paths, running
// random mutations and deletes, and checking every surviving reference against
// ground-truth IDs so zero deleted objects remain reachable and every live ref
// points to the exact right object.

/world
	name = "delrefs_stress"
	tick_lag = 1
	sleep_offline = 0
	maxx = 10
	maxy = 10
	maxz = 1
	turf = /turf/ds_base
	area = /area/ds_base

/area/ds_base

/turf/ds_base
	var/tref

/turf/ds_alt
	var/tref

/datum/ds_node
	var/oid = 0
	var/r1
	var/r2
	var/list/lpos
	var/list/lassoc
	var/alist/al

/datum/ds_node/New(id)
	oid = id

/obj/ds_atom
	var/oid = 0
	var/r1

/obj/ds_atom/New(loc_in, id)
	..()
	oid = id

var/global/list/ds_g_refs
var/global/ds_g_single

/datum/ds_static_holder
	var/static/s_ref

// f32-exact LCG: max intermediate 65535 * 251 + 13849 = 16,463,134 < 2^24.
var/global/ds_rng = 1

/proc/ds_next()
	ds_rng = (ds_rng * 251 + 13849) % 65536
	return ds_rng

/proc/ds_rand(n)
	return (ds_next() % n) + 1

/proc/ds_kill(x)
	del(x)

// Run one full randomized stress scenario with fixed seed.
// Creates `num_nodes` datums, `num_atoms` objs, `num_lists` standalone lists,
// `num_alists` standalone alists, plus popular overflow targets (>140 holders),
// wires random edges across direct vars, vars[], static, global, turf vars,
// contents, vis_contents, image.loc, plain/assoc lists, alists, performs random
// list mutations & ChangeTurf, deletes ~55% of targets randomly, then performs
// a complete integrity check of every surviving container.
/proc/run_stress_seed(seed)
	ds_rng = seed
	var/num_nodes = 1400
	var/num_atoms = 400
	var/num_lists = 350
	var/num_alists = 250
	var/total_objs = num_nodes + num_atoms

	// Master registry and expected-alive flags (1 = alive, 0 = deleted)
	var/list/objs = list()
	objs.len = total_objs
	var/list/alive = list()
	alive.len = total_objs

	for(var/i = 1 to num_nodes)
		objs[i] = new /datum/ds_node(i)
		alive[i] = 1
	for(var/i = 1 to num_atoms)
		var/tx = ds_rand(10)
		var/ty = ds_rand(10)
		var/oid = num_nodes + i
		objs[oid] = new /obj/ds_atom(locate(tx, ty, 1), oid)
		alive[oid] = 1

	// Ground-truth mirror tables (store expected oid 1..total_objs, or 0 for empty)
	var/list/exp_r1 = list()
	exp_r1.len = total_objs
	var/list/exp_r2 = list()
	exp_r2.len = num_nodes

	// Wire random direct var (r1) and vars["r2"] edges on objects
	for(var/i = 1 to total_objs)
		var/t1 = ds_rand(total_objs)
		exp_r1[i] = t1
		if(i <= num_nodes)
			var/datum/ds_node/N = objs[i]
			N.r1 = objs[t1]
			var/t2 = ds_rand(total_objs)
			exp_r2[i] = t2
			N.vars["r2"] = objs[t2]
		else
			var/obj/ds_atom/A = objs[i]
			A.r1 = objs[t1]

	// Force 3 popular targets (1, 2, 3) past MAX_MULTI=128 holders (150 holders each),
	// with target 2 ALSO held by a turf var so both OVERFLOW_NO_TILE and OVERFLOW_TILE fire.
	for(var/pop = 1 to 3)
		for(var/k = 1 to 150)
			var/hi = ((pop - 1) * 150 + k)
			var/datum/ds_node/H = objs[hi]
			H.r1 = objs[pop]
			exp_r1[hi] = pop

	// Wire turf vars across 50 turfs
	var/list/turf_coords_x = list()
	var/list/turf_coords_y = list()
	var/list/exp_turf = list()
	for(var/i = 1 to 50)
		var/tx = ((i - 1) % 10) + 1
		var/ty = round((i - 1) / 10) + 1
		turf_coords_x += tx
		turf_coords_y += ty
		var/turf/ds_base/T = locate(tx, ty, 1)
		var/tid = (i == 1) ? 2 : ds_rand(total_objs)
		T.tref = objs[tid]
		exp_turf += tid

	// Wire global + static refs
	var/exp_g_single = ds_rand(total_objs)
	ds_g_single = objs[exp_g_single]
	var/datum/ds_static_holder/SH = new
	var/exp_static = ds_rand(total_objs)
	SH.s_ref = objs[exp_static]

	// Wire standalone plain/assoc lists and ground truth
	var/list/lists = list()
	var/list/exp_list_items = list() // parallel list of lists of expected oids
	var/list/exp_assoc_keys = list() // parallel list of lists of expected key oids
	var/list/exp_assoc_vals = list() // parallel list of lists of expected val oids
	var/list/list_alive = list()
	lists.len = num_lists
	exp_list_items.len = num_lists
	exp_assoc_keys.len = num_lists
	exp_assoc_vals.len = num_lists
	list_alive.len = num_lists

	for(var/i = 1 to num_lists)
		var/list/L = list()
		var/list/ei = list()
		var/list/ek = list()
		var/list/ev = list()
		var/mode = i % 4
		if(mode == 0)
			// Pure positional via +=, Insert, Swap, Splice
			for(var/j = 1 to 6)
				var/tid = ds_rand(total_objs)
				L += objs[tid]
				ei += tid
			var/ins_id = ds_rand(total_objs)
			L.Insert(3, objs[ins_id])
			ei.Insert(3, ins_id)
			L.Swap(1, 4)
			ei.Swap(1, 4)
			var/spl_id = ds_rand(total_objs)
			L.Splice(2, 3, objs[spl_id])
			ei.Splice(2, 3, spl_id)
		else if(mode == 1)
			// Assoc values with string keys
			for(var/j = 1 to 5)
				var/tid = ds_rand(total_objs)
				L["k[j]"] = objs[tid]
				ev += tid
		else if(mode == 2)
			// Assoc keys = objects, vals = objects (unique keys)
			var/list/used = list()
			for(var/j = 1 to 5)
				var/kid = ds_rand(total_objs)
				while(used["[kid]"])
					kid = (kid % total_objs) + 1
				used["[kid]"] = 1
				var/vid = ds_rand(total_objs)
				L[objs[kid]] = objs[vid]
				ek += kid
				ev += vid
		else
			// |=, -=, &=, ^= mix
			var/t1 = ds_rand(total_objs)
			var/t2 = ds_rand(total_objs)
			while(t2 == t1)
				t2 = (t2 % total_objs) + 1
			var/t3 = ds_rand(total_objs)
			while(t3 == t1 || t3 == t2)
				t3 = (t3 % total_objs) + 1
			L |= objs[t1]
			L |= objs[t2]
			L ^= list(objs[t2], objs[t3])
			ei += t1
			ei += t3
		lists[i] = L
		exp_list_items[i] = ei
		exp_assoc_keys[i] = ek
		exp_assoc_vals[i] = ev
		list_alive[i] = 1

	// Wire standalone /alists
	var/list/alists = list()
	var/list/exp_al_keys = list()
	var/list/exp_al_vals = list()
	alists.len = num_alists
	exp_al_keys.len = num_alists
	exp_al_vals.len = num_alists
	for(var/i = 1 to num_alists)
		var/alist/AL = alist()
		var/list/ek = list()
		var/list/ev = list()
		if(i % 2)
			for(var/j = 1 to 4)
				var/vid = ds_rand(total_objs)
				AL["ak[j]"] = objs[vid]
				ev += vid
		else
			var/list/used = list()
			for(var/j = 1 to 4)
				var/kid = ds_rand(total_objs)
				while(used["[kid]"])
					kid = (kid % total_objs) + 1
				used["[kid]"] = 1
				var/vid = ds_rand(total_objs)
				AL[objs[kid]] = objs[vid]
				ek += kid
				ev += vid
		alists[i] = AL
		exp_al_keys[i] = ek
		exp_al_vals[i] = ev

	// Wire nested list-of-lists + node.lpos pointing to standalone lists
	var/list/list_refs_on_nodes = list()
	for(var/i = 1 to 100)
		var/li = ds_rand(num_lists)
		var/datum/ds_node/N = objs[500 + i]
		N.lpos = lists[li]
		list_refs_on_nodes += li

	// Wire vis_contents and image.loc on atoms
	var/list/vis_pairs_h = list()
	var/list/vis_pairs_m = list()
	for(var/i = 1 to 60)
		var/ha = num_nodes + ds_rand(num_atoms)
		var/ma = num_nodes + ds_rand(num_atoms)
		while(ma == ha)
			ma = num_nodes + ((ma - num_nodes) % num_atoms) + 1
		var/obj/ds_atom/H = objs[ha]
		var/obj/ds_atom/M = objs[ma]
		if(!(M in H.vis_contents))
			H.vis_contents += M
			vis_pairs_h += ha
			vis_pairs_m += ma

	var/list/imgs = list()
	var/list/exp_img_loc = list()
	for(var/i = 1 to 60)
		var/ta = num_nodes + ds_rand(num_atoms)
		imgs += image(loc = objs[ta])
		exp_img_loc += ta

	// Replace 10 turfs via ChangeTurf (their old tref is cleared, new tref set)
	for(var/i = 1 to 10)
		var/tx = turf_coords_x[i]
		var/ty = turf_coords_y[i]
		var/turf/T = locate(tx, ty, 1)
		var/turf/ds_alt/T2 = new /turf/ds_alt(T)
		var/new_tid = (i == 1) ? 2 : ds_rand(total_objs)
		T2.tref = objs[new_tid]
		exp_turf[i] = new_tid

	// Delete popular targets 1 and 2 (overflow NO_TILE and overflow TILE!), keep 3 alive,
	// plus randomly delete ~55% of remaining objects and ~40% of standalone lists!
	var/del_objs_count = 0
	var/del_lists_count = 0
	for(var/id = 1 to total_objs)
		var/do_del = 0
		if(id == 1 || id == 2)
			do_del = 1
		else if(id == 3)
			do_del = 0
		else if(ds_next() % 100 < 55)
			do_del = 1
		if(do_del)
			var/victim = objs[id]
			alive[id] = 0
			ds_kill(victim)
			del_objs_count++

	for(var/li = 1 to num_lists)
		if(ds_next() % 100 < 40)
			var/list/vl = lists[li]
			list_alive[li] = 0
			del(vl)
			del_lists_count++

	// --- EXHAUSTIVE INTEGRITY CHECK ---
	var/checked = 0
	var/live_ok = 0
	var/null_ok = 0
	var/errors = 0
	var/checksum = 0

	// 1. Master objs table itself (every deleted entry must be null, every live entry has exact oid)
	for(var/i = 1 to total_objs)
		checked++
		var/v = objs[i]
		if(!alive[i])
			if(isnull(v) && v == null)
				null_ok++
			else
				errors++
		else
			if(!isnull(v) && v:oid == i)
				live_ok++
				checksum = (checksum + i) % 1000000
			else
				errors++

	// 2. Object r1 & r2 fields on all surviving objects
	for(var/i = 1 to total_objs)
		if(!alive[i])
			continue
		var/t1 = exp_r1[i]
		var/v1 = objs[i]:r1
		checked++
		if(!alive[t1])
			if(isnull(v1))
				null_ok++
			else
				errors++
		else
			if(!isnull(v1) && v1:oid == t1)
				live_ok++
				checksum = (checksum + t1) % 1000000
			else
				errors++
		if(i <= num_nodes)
			var/datum/ds_node/N = objs[i]
			var/t2 = exp_r2[i]
			var/v2 = N.r2
			checked++
			if(!alive[t2])
				if(isnull(v2))
					null_ok++
				else
					errors++
			else
				if(!isnull(v2) && v2:oid == t2)
					live_ok++
					checksum = (checksum + t2) % 1000000
				else
					errors++

	// 3. Node refs to standalone lists
	for(var/i = 1 to 100)
		var/ni = 500 + i
		if(!alive[ni])
			continue
		var/datum/ds_node/N = objs[ni]
		var/li = list_refs_on_nodes[i]
		checked++
		if(!list_alive[li])
			if(isnull(N.lpos))
				null_ok++
			else
				errors++
		else
			if(!isnull(N.lpos) && N.lpos == lists[li])
				live_ok++
			else
				errors++

	// 4. Turf vars
	for(var/i = 1 to 50)
		var/turf/T = locate(turf_coords_x[i], turf_coords_y[i], 1)
		var/tid = exp_turf[i]
		var/tv = T:tref
		checked++
		if(!alive[tid])
			if(isnull(tv))
				null_ok++
			else
				errors++
		else
			if(!isnull(tv) && tv:oid == tid)
				live_ok++
				checksum = (checksum + tid) % 1000000
			else
				errors++
		T:tref = null

	// 5. Global & static
	checked += 2
	if(!alive[exp_g_single])
		if(isnull(ds_g_single))
			null_ok++
		else
			errors++
	else
		if(!isnull(ds_g_single) && ds_g_single:oid == exp_g_single)
			live_ok++
		else
			errors++
	if(!alive[exp_static])
		if(isnull(SH.s_ref))
			null_ok++
		else
			errors++
	else
		if(!isnull(SH.s_ref) && SH.s_ref:oid == exp_static)
			live_ok++
		else
			errors++

	// 6. Standalone lists (every surviving list's items & assoc values)
	for(var/i = 1 to num_lists)
		if(!list_alive[i])
			checked++
			if(isnull(lists[i]))
				null_ok++
			else
				errors++
			continue
		var/list/L = lists[i]
		var/mode = i % 4
		if(mode == 0 || mode == 3)
			var/list/ei = exp_list_items[i]
			if(L.len != ei.len)
				errors++
			else
				for(var/j = 1 to ei.len)
					var/tid = ei[j]
					var/v = L[j]
					checked++
					if(!alive[tid])
						if(isnull(v))
							null_ok++
						else
							errors++
					else
						if(!isnull(v) && v:oid == tid)
							live_ok++
						else
							errors++
		else if(mode == 1)
			var/list/ev = exp_assoc_vals[i]
			for(var/j = 1 to ev.len)
				var/tid = ev[j]
				var/v = L["k[j]"]
				checked++
				if(!alive[tid])
					if(isnull(v))
						null_ok++
					else
						errors++
				else
					if(!isnull(v) && v:oid == tid)
						live_ok++
					else
						errors++
		else
			var/list/ek = exp_assoc_keys[i]
			var/list/ev = exp_assoc_vals[i]
			if(L.len != ek.len)
				errors++
			else
				for(var/j = 1 to ek.len)
					var/kid = ek[j]
					var/vid = ev[j]
					var/kv = L[j]
					checked++
					if(!alive[kid])
						if(isnull(kv))
							null_ok++
						else
							errors++
					else
						if(!isnull(kv) && kv:oid == kid)
							live_ok++
							var/vv = L[kv]
							checked++
							if(!alive[vid])
								if(isnull(vv))
									null_ok++
								else
									errors++
							else
								if(!isnull(vv) && vv:oid == vid)
									live_ok++
								else
									errors++
						else
							errors++

	// 7. Standalone /alists
	for(var/i = 1 to num_alists)
		var/alist/AL = alists[i]
		if(i % 2)
			var/list/ev = exp_al_vals[i]
			for(var/j = 1 to ev.len)
				var/tid = ev[j]
				var/v = AL["ak[j]"]
				checked++
				if(!alive[tid])
					if(isnull(v))
						null_ok++
					else
						errors++
				else
					if(!isnull(v) && v:oid == tid)
						live_ok++
					else
						errors++
		else
			var/list/ek = exp_al_keys[i]
			var/list/ev = exp_al_vals[i]
			var/exp_len = 0
			for(var/j = 1 to ek.len)
				var/kid = ek[j]
				var/vid = ev[j]
				if(alive[kid])
					exp_len++
					var/vv = AL[objs[kid]]
					checked++
					if(!alive[vid])
						if(isnull(vv))
							null_ok++
						else
							errors++
					else
						if(!isnull(vv) && vv:oid == vid)
							live_ok++
						else
							errors++
			checked++
			if(AL.len == exp_len)
				live_ok++
			else
				errors++

	// 8. vis_contents / vis_locs
	for(var/i = 1 to vis_pairs_h.len)
		var/ha = vis_pairs_h[i]
		var/ma = vis_pairs_m[i]
		if(alive[ha])
			var/obj/ds_atom/H = objs[ha]
			checked++
			if(alive[ma])
				if(objs[ma] in H.vis_contents)
					live_ok++
				else
					errors++
			else
				// Dead member must not appear; verify no null or dead entry in vis_contents
				var/bad = 0
				for(var/x in H.vis_contents)
					if(isnull(x))
						bad = 1
				if(!bad)
					null_ok++
				else
					errors++
		if(alive[ma])
			var/obj/ds_atom/M = objs[ma]
			checked++
			if(alive[ha])
				if(objs[ha] in M.vis_locs)
					live_ok++
				else
					errors++
			else
				var/bad = 0
				for(var/x in M.vis_locs)
					if(isnull(x))
						bad = 1
				if(!bad)
					null_ok++
				else
					errors++

	// 9. image.loc
	for(var/i = 1 to imgs.len)
		var/image/I = imgs[i]
		var/ta = exp_img_loc[i]
		checked++
		if(!alive[ta])
			if(isnull(I.loc))
				null_ok++
			else
				errors++
		else
			if(!isnull(I.loc) && I.loc:oid == ta)
				live_ok++
			else
				errors++
		del(I)

	// Cleanup
	ds_g_single = null
	SH.s_ref = null
	del(SH)
	for(var/i = 1 to total_objs)
		if(alive[i])
			del(objs[i])

	return "s=[seed],del=[del_objs_count]/[del_lists_count],chk=[checked],live=[live_ok],nul=[null_ok],err=[errors],cs=[checksum]"

/proc/t1()
	return run_stress_seed(101)

/proc/t2()
	return run_stress_seed(202)

/proc/t3()
	return run_stress_seed(303)

/proc/t4()
	return run_stress_seed(404)

/proc/t5()
	return run_stress_seed(505)

/world/New()
	..()
	var/list/lines = list()
	for(var/i = 1 to 5)
		var/p = text2path("/proc/t[i]")
		lines += "T[i]=[call(p)()]"
	text2file(jointext(lines, "\n") + "\n", "oracle_delrefs_stress.txt")
