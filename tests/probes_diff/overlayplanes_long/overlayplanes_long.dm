// Extended overlay plane change stress & identity-matching probe (40 and 100 changes).
// Covers TG's update_appearance_planes, managed_overlays / update_appearance,
// emissive_appearance / emissive_blocker, filters, colour matrices, transforms,
// appearance_flags, alpha/pixel_* coercions, dir, underlays, images, FLOAT_PLANE
// across z-levels, duplicate appearances, and static vs mutable appearance paths.

/world
	name = "overlayplanes_long probe"
	tick_lag = 1
	maxx = 2
	maxy = 2
	maxz = 3

#define TRUE 1
#define FALSE 0
#define NONE 0
#define NEXT_PARENT_COMMAND "next_parent"
#define TEST_EMISSIVE_PLANE -2
#define TEST_GAME_PLANE 0
#define TEST_PLANE_RANGE 25
#define PLANE_TO_TRUE(p) ((p) - (round((p) / TEST_PLANE_RANGE) * TEST_PLANE_RANGE))
#define SET_PLANE_W_SCALAR(ma, true_plane, offset) ((ma).plane = (true_plane) - ((offset) * TEST_PLANE_RANGE))
#define EMISSIVE_APP_FLAGS (KEEP_APART | RESET_COLOR | RESET_ALPHA | RESET_TRANSFORM)

/proc/mk_emissive_color(alpha_ratio = 1)
	return list(0,0,0,0, 0,0,0,0, 0,0,0,0, 0,0,0,alpha_ratio, 1,1,1,0)

/proc/mk_em_block_color(alpha_ratio = 1)
	return list(0,0,0,0, 0,0,0,0, 0,0,0,0, 0,0,0,alpha_ratio, 0,0,0,1)

/obj/carrier
	icon = 'probe.dmi'
	icon_state = "nothing"
	var/list/managed_overlays
	var/list/update_overlays_on_z
	var/list/update_on_z
	var/plane_offset = 0
	var/managed_mode = 0

/obj/sample
	name = "sample"
	icon = 'probe.dmi'
	icon_state = "nothing"
	layer = 5
	dir = 4

/obj/render_blocker
	icon = 'probe.dmi'
	icon_state = "nothing"
	plane = TEST_EMISSIVE_PLANE
	appearance_flags = EMISSIVE_APP_FLAGS

/mob/walker
	icon = 'probe.dmi'
	icon_state = "nothing"
	var/list/managed_overlays
	var/list/overlays_standing
	var/list/update_overlays_on_z
	var/list/update_on_z
	var/plane_offset = 0

/proc/iconstate2app(ic, state)
	var/static/image/stringbro = new()
	stringbro.icon = ic
	stringbro.icon_state = state
	return stringbro.appearance

/proc/icon2app(ic)
	var/static/image/iconbro = new()
	iconbro.icon = ic
	return iconbro.appearance

/atom/proc/build_app_list(list/items)
	if(!islist(items))
		items = list(items)
	for(var/ov in items)
		if(!ov)
			items -= ov
			continue
		if(istext(ov))
			var/idx = items.Find(ov)
			items[idx] = iconstate2app(icon, ov)
		else if(isicon(ov))
			var/idx = items.Find(ov)
			items[idx] = icon2app(ov)
	return items

/atom/proc/tg_add_overlay(list/items)
	if(!overlays)
		return
	overlays += build_app_list(items)

/atom/proc/tg_cut_overlay(list/items)
	if(!overlays)
		return
	overlays -= build_app_list(items)

/proc/mk_ma(ic = null, state = "", lay = FLOAT_LAYER, pl = FLOAT_PLANE, af = 0)
	var/mutable_appearance/m = new()
	m.icon = ic
	m.icon_state = state
	m.layer = lay
	m.plane = pl
	m.appearance_flags |= af
	return m

/proc/tg_emissive_app(ic, state, offset = 0, lay = FLOAT_LAYER, alp = 255, af = 0)
	var/mutable_appearance/m = new()
	m.icon = ic
	m.icon_state = state
	m.layer = lay
	m.alpha = 255
	m.appearance_flags |= af | EMISSIVE_APP_FLAGS
	SET_PLANE_W_SCALAR(m, TEST_EMISSIVE_PLANE, offset)
	m.color = mk_emissive_color(alp / 255)
	return m

/proc/tg_emissive_blocker(ic, state, offset = 0, lay = FLOAT_LAYER, alp = 255, af = 0)
	var/mutable_appearance/m = new()
	m.icon = ic
	m.icon_state = state
	m.layer = lay
	m.alpha = alp
	m.appearance_flags |= af | EMISSIVE_APP_FLAGS
	SET_PLANE_W_SCALAR(m, TEST_EMISSIVE_PLANE, offset)
	m.color = mk_em_block_color(alp / 255)
	return m

/proc/tg_fast_emissive_blocker(atom/src_atom, offset = 0)
	var/mutable_appearance/b = new()
	b.icon = src_atom.icon
	b.icon_state = src_atom.icon_state
	b.layer = FLOAT_LAYER
	b.appearance_flags |= src_atom.appearance_flags | EMISSIVE_APP_FLAGS
	b.dir = src_atom.dir
	if(src_atom.alpha == 255)
		b.color = mk_em_block_color(1)
	else
		b.color = mk_em_block_color(src_atom.alpha / 255)
	SET_PLANE_W_SCALAR(b, TEST_EMISSIVE_PLANE, offset)
	return b

/proc/tg_make_directional(mutable_appearance/to_process, d = NORTH)
	var/image/holder = image(to_process, dir = d)
	return new /mutable_appearance(holder)

// Exact upstream /tg/station build_planeed_apperance_queue.
/proc/tg_build_queue(list/mutable_appearance/appearances)
	var/list/queue
	if(islist(appearances))
		queue = appearances.Copy()
	else
		queue = list(appearances)
	var/queue_index = 0
	var/list/parent_queue = list()

	while(queue_index < length(queue))
		queue_index++
		var/mutable_appearance/appearance = queue[queue_index]
		if(!appearance || appearance == NEXT_PARENT_COMMAND)
			continue
		var/mutable_appearance/new_appearance = new /mutable_appearance()
		new_appearance.appearance = appearance
		if(length(appearance.overlays))
			queue += NEXT_PARENT_COMMAND
			parent_queue += appearance
			for(var/mutable_appearance/child_appearance as anything in appearance.overlays)
				queue += child_appearance

	if(!length(queue))
		return null

	var/lower_parent = 0
	var/upper_parent = 0
	var/queue_size = length(queue)
	while(lower_parent <= queue_size)
		var/target = round((upper_parent - lower_parent) / 2)
		if((upper_parent - lower_parent) % 2)
			target = ((upper_parent - lower_parent) - 1) / 2
		for(var/delta_index in 1 to target)
			var/old_lower = queue[lower_parent + delta_index]
			queue[lower_parent + delta_index] = queue[upper_parent - delta_index]
			queue[upper_parent - delta_index] = old_lower
		lower_parent = upper_parent
		while(upper_parent <= queue_size)
			upper_parent += 1
			if(length(queue) < upper_parent)
				break
			if(queue[upper_parent] == NEXT_PARENT_COMMAND)
				break

	var/list/apperance_to_position = list()
	for(var/i in 1 to length(queue))
		apperance_to_position[queue[i]] = i

	var/list/parent_indexes = list()
	for(var/mutable_appearance/parent as anything in parent_queue)
		parent_indexes += apperance_to_position[parent]

	return list(queue, parent_indexes)

// Exact upstream /tg/station update_appearance_planes.
/atom/proc/tg_update_planes(list/mutable_appearance/appearances, new_offset)
	var/list/build_list = tg_build_queue(appearances)
	if(!length(build_list))
		return appearances

	var/list/hand_back = list()
	var/list/processing_queue = build_list[1]
	var/list/parents_queue = build_list[2]
	var/parents_index = 0
	for(var/item in processing_queue)
		if(item == NEXT_PARENT_COMMAND)
			parents_index++
			continue
		var/mutable_appearance/iter_apper = item
		if(parents_index)
			var/parent_src_index = parents_queue[parents_index]
			var/mutable_appearance/parent = processing_queue[parent_src_index]
			parent.overlays -= iter_apper.appearance
		else
			tg_cut_overlay(iter_apper)

	var/queue_index = length(processing_queue)
	parents_index = length(parents_queue)
	while(queue_index >= 1)
		var/item = processing_queue[queue_index]
		if(item == NEXT_PARENT_COMMAND)
			parents_index--
			queue_index--
			continue
		var/mutable_appearance/new_iter = new /mutable_appearance()
		new_iter.appearance = item
		if(new_iter.plane != FLOAT_PLANE)
			SET_PLANE_W_SCALAR(new_iter, PLANE_TO_TRUE(new_iter.plane), new_offset)
		if(parents_index)
			var/parent_src_index = parents_queue[parents_index]
			var/mutable_appearance/parent = processing_queue[parent_src_index]
			parent.overlays += new_iter.appearance
		else
			tg_add_overlay(new_iter)
			var/list/does_nothing = new_iter.overlays.Copy()
			if(length(does_nothing) < 0)
				return null
			hand_back += new_iter
		queue_index--
	return hand_back

// Compact trace of per-change counts: if every step equals expected_init, returns "init->N*init",
// otherwise returns full per-step counts "init->c1,c2,..." so any drift is visible step-by-step.
/proc/fmt_counts(init_len, list/counts)
	var/all_same = TRUE
	for(var/c in counts)
		if(c != init_len)
			all_same = FALSE
			break
	if(all_same)
		return "[init_len]->[length(counts)]x[init_len]"
	return "[init_len]->[jointext(counts, ",")]"

// Exact Voidcrew atom_appearance.dm managed_overlays replacement logic.
/obj/carrier/proc/tg_update_managed(list/new_overlays)
	var/nulls = 0
	for(var/i in 1 to length(new_overlays))
		var/atom/maybe_not = new_overlays[i]
		if(isnull(maybe_not))
			nulls++
			continue
		if(istext(maybe_not) || isicon(maybe_not))
			continue
		new_overlays[i] = maybe_not.appearance
	if(nulls)
		for(var/i in 1 to nulls)
			new_overlays -= null

	var/identical = FALSE
	var/new_length = length(new_overlays)
	if(!managed_overlays && !new_length)
		identical = TRUE
	else if(!islist(managed_overlays))
		if(new_length == 1 && managed_overlays == new_overlays[1])
			identical = TRUE
	else if(length(managed_overlays) == new_length)
		identical = TRUE
		for(var/i in 1 to length(managed_overlays))
			if(managed_overlays[i] != new_overlays[i])
				identical = FALSE
				break

	if(!identical)
		var/full_control = FALSE
		if(managed_overlays)
			full_control = length(overlays) == (islist(managed_overlays) ? length(managed_overlays) : 1)
			if(full_control)
				overlays = null
			else
				tg_cut_overlay(managed_overlays)
		switch(length(new_overlays))
			if(0)
				managed_overlays = null
			if(1)
				tg_add_overlay(new_overlays)
				managed_overlays = new_overlays[1]
			else
				tg_add_overlay(new_overlays)
				managed_overlays = new_overlays

// Helper: run tg_update_planes N times with cycling (0..2) or monotonic (1..N) offsets.
/proc/run_planes(atom/mob, list/group, steps, monotonic = FALSE)
	var/init_len = length(mob.overlays)
	var/list/counts = list()
	for(var/i in 1 to steps)
		var/off = monotonic ? i : (i % 3)
		group = mob.tg_update_planes(group, off)
		counts += length(mob.overlays)
	return list(fmt_counts(init_len, counts), group)

// T1: Existing T1 shape (plain MAs: FLOAT_PLANE + explicit plane) across 40 cycling, 40 monotonic, 100 cycling.
/proc/t1()
	var/obj/carrier/m1 = new()
	var/list/g1 = list(mk_ma('probe.dmi', "float_a", -5, FLOAT_PLANE), mk_ma('probe.dmi', "plane_b", -6, TEST_EMISSIVE_PLANE))
	m1.tg_add_overlay(g1)
	var/list/r40c = run_planes(m1, g1, 40, FALSE)
	var/list/r100 = run_planes(m1, r40c[2], 60, FALSE)

	var/obj/carrier/m2 = new()
	var/list/g2 = list(mk_ma('probe.dmi', "float_a", -5, FLOAT_PLANE), mk_ma('probe.dmi', "plane_b", -6, TEST_EMISSIVE_PLANE))
	m2.tg_add_overlay(g2)
	var/list/r40m = run_planes(m2, g2, 40, TRUE)
	return "c40=[r40c[1]]|c100=[r100[1]]|m40=[r40m[1]]"

// T2: Existing T2 shape (1-level nested MA with emissive child) across 40 and 100 changes.
/proc/t2()
	var/obj/carrier/mob = new()
	var/mutable_appearance/coat = mk_ma('probe.dmi', "coat", -10, FLOAT_PLANE)
	coat.overlays += mk_ma('probe.dmi', "coat", FLOAT_LAYER, TEST_EMISSIVE_PLANE, RESET_COLOR)
	var/list/g = list(coat)
	mob.tg_add_overlay(g)
	var/init_top = length(mob.overlays)
	var/list/top_c = list()
	var/list/ch_c = list()
	for(var/i in 1 to 100)
		g = mob.tg_update_planes(g, i % 3)
		if(i <= 40 || i == 100)
			top_c += length(mob.overlays)
			var/mutable_appearance/cur = g[1]
			ch_c += length(cur.overlays)
	var/mutable_appearance/last_cur = g[1]
	var/last_pl = "none"
	if(length(last_cur.overlays))
		var/ch0 = last_cur.overlays[1]
		last_pl = ch0:plane
	return "top=[fmt_counts(init_top, top_c)]|ch=[fmt_counts(1, ch_c)]|pl=[last_pl]"

// T3: Existing T3 shape (2-level nested MODsuit: standing -> draw_target -> emissive + sep) across 40 and 100 changes.
/proc/t3()
	var/obj/carrier/mob = new()
	var/mutable_appearance/draw_target = mk_ma('probe.dmi', "mod_helmet", -15, FLOAT_PLANE)
	draw_target.overlays += mk_ma('probe.dmi', "mod_helmet", FLOAT_LAYER, TEST_EMISSIVE_PLANE, RESET_COLOR)
	var/mutable_appearance/standing = mk_ma(null, "", -15, FLOAT_PLANE, KEEP_TOGETHER)
	standing.overlays += draw_target
	standing.overlays += mk_ma('probe.dmi', "mod_visor", -15, TEST_EMISSIVE_PLANE)
	var/list/g = list(standing)
	mob.tg_add_overlay(g)
	var/list/top_c = list()
	var/list/mid_c = list()
	var/list/leaf_c = list()
	for(var/i in 1 to 100)
		g = mob.tg_update_planes(g, i % 3)
		if(i <= 40 || i == 100)
			top_c += length(mob.overlays)
			var/mutable_appearance/t = g[1]
			mid_c += length(t.overlays)
			var/leaf_sum = 0
			for(var/ch in t.overlays)
				leaf_sum += length(ch:overlays)
			leaf_c += leaf_sum
	return "top=[fmt_counts(1, top_c)]|mid=[fmt_counts(2, mid_c)]|leaf=[fmt_counts(1, leaf_c)]"

// T4: Existing T4 shape (/image + emissive + nested /image) across 40 and 100 changes.
/proc/t4()
	var/obj/carrier/mob = new()
	var/image/limb = image('probe.dmi', null, "limb", -12)
	var/mutable_appearance/em = mk_ma('probe.dmi', "limb", -12, TEST_EMISSIVE_PLANE, RESET_COLOR)
	var/image/nested_img = image('probe.dmi', null, "nested", -13)
	nested_img.overlays += mk_ma('probe.dmi', "nested_em", FLOAT_LAYER, TEST_EMISSIVE_PLANE, RESET_COLOR)
	var/list/g = list(limb, em, nested_img)
	mob.tg_add_overlay(g)
	var/list/r40 = run_planes(mob, g, 40, FALSE)
	var/list/r100 = run_planes(mob, r40[2], 60, FALSE)
	return "c40=[r40[1]]|c100=[r100[1]]"

// T5: Existing T5 shape (mixed sources: read-back appearance, MA from /icon, iconstate2app) across 40 and 100 changes.
/proc/t5()
	var/obj/carrier/mob = new()
	var/obj/carrier/src_obj = new()
	src_obj.overlays += mk_ma('probe.dmi', "readback", -4, TEST_EMISSIVE_PLANE)
	var/stored_app = src_obj.overlays[1]
	var/icon/I = icon('probe.dmi', "nothing")
	var/mutable_appearance/from_icon = new(I)
	from_icon.icon_state = "nothing"
	from_icon.plane = TEST_GAME_PLANE
	var/app_from_text = iconstate2app('probe.dmi', "txt_ov")
	var/list/g = list(stored_app, from_icon, app_from_text)
	mob.tg_add_overlay(g)
	var/list/r40 = run_planes(mob, g, 40, FALSE)
	var/list/r100 = run_planes(mob, r40[2], 60, FALSE)
	return "c40=[r40[1]]|c100=[r100[1]]"

// T6: Existing T6 shape (two distinct duplicate MAs with duplicate children) across 40 and 100 changes.
/proc/t6()
	var/obj/carrier/mob = new()
	var/mutable_appearance/p1 = mk_ma('probe.dmi', "dup", -5, FLOAT_PLANE)
	p1.overlays += mk_ma('probe.dmi', "ch", FLOAT_LAYER, TEST_EMISSIVE_PLANE)
	p1.overlays += mk_ma('probe.dmi', "ch", FLOAT_LAYER, TEST_EMISSIVE_PLANE)
	var/mutable_appearance/p2 = mk_ma('probe.dmi', "dup", -5, FLOAT_PLANE)
	p2.overlays += mk_ma('probe.dmi', "ch", FLOAT_LAYER, TEST_EMISSIVE_PLANE)
	p2.overlays += mk_ma('probe.dmi', "ch", FLOAT_LAYER, TEST_EMISSIVE_PLANE)
	var/list/g = list(p1, p2)
	mob.tg_add_overlay(g)
	var/list/r40 = run_planes(mob, g, 40, FALSE)
	var/list/r100 = run_planes(mob, r40[2], 60, FALSE)
	var/list/g_end = r100[2]
	return "c40=[r40[1]]|c100=[r100[1]]|ch=[length(g_end[1]:overlays)]/[length(g_end[2]:overlays)]"

// T7: Same MA instance added twice, and same static appearance added twice, across 40 changes.
/proc/t7()
	// (a) Same flat MA added twice via tg_update_planes
	var/obj/carrier/m1 = new()
	var/mutable_appearance/a = mk_ma('probe.dmi', "same_a", -5, TEST_EMISSIVE_PLANE)
	var/list/g1 = list(a, a)
	m1.tg_add_overlay(g1)
	var/list/r1 = run_planes(m1, g1, 40, FALSE)

	// (b) Same nested MA added twice via tg_update_planes
	var/obj/carrier/m2 = new()
	var/mutable_appearance/p = mk_ma('probe.dmi', "same_p", -5, FLOAT_PLANE)
	p.overlays += mk_ma('probe.dmi', "same_c", FLOAT_LAYER, TEST_EMISSIVE_PLANE)
	var/list/g2 = list(p, p)
	m2.tg_add_overlay(g2)
	var/list/r2 = run_planes(m2, g2, 40, FALSE)

	// (c) Same static appearance added twice via tg_update_planes
	var/obj/carrier/m3 = new()
	var/sa = a.appearance
	var/list/g3 = list(sa, sa)
	m3.tg_add_overlay(g3)
	var/list/r3 = run_planes(m3, g3, 40, FALSE)

	// (d) Direct cut/add of duplicate appearance x40
	var/obj/carrier/m4 = new()
	var/mutable_appearance/d = mk_ma('probe.dmi', "dup_d", -5, TEST_EMISSIVE_PLANE)
	m4.tg_add_overlay(list(d, d))
	var/list/c4 = list()
	for(var/i in 1 to 40)
		m4.tg_cut_overlay(list(d, d))
		SET_PLANE_W_SCALAR(d, TEST_EMISSIVE_PLANE, i % 3)
		m4.tg_add_overlay(list(d, d))
		c4 += length(m4.overlays)
	return "ma2=[r1[1]]|nest2=[r2[1]]|app2=[r3[1]]|dir=[fmt_counts(2, c4)]"

// T8: tg add_overlay / cut_overlay across plane offset changes, plus overlays |= on atom and image.
/proc/t8()
	// (a) update_overlays_on_z pattern: cut -> change plane -> add x40
	var/obj/carrier/o1 = new()
	var/mutable_appearance/ma = mk_ma('probe.dmi', "on_z", -5, TEST_EMISSIVE_PLANE)
	o1.update_overlays_on_z = list(ma)
	o1.tg_add_overlay(o1.update_overlays_on_z)
	var/list/c1 = list()
	for(var/i in 1 to 40)
		o1.tg_cut_overlay(o1.update_overlays_on_z)
		for(var/mutable_appearance/u in o1.update_overlays_on_z)
			SET_PLANE_W_SCALAR(u, PLANE_TO_TRUE(u.plane), i % 3)
		o1.tg_add_overlay(o1.update_overlays_on_z)
		c1 += length(o1.overlays)

	// (b) Atom's own plane changes while FLOAT_PLANE + explicit overlays are cut/re-added x40
	var/obj/carrier/o2 = new()
	var/mutable_appearance/mf = mk_ma('probe.dmi', "fl", -5, FLOAT_PLANE)
	var/mutable_appearance/me = mk_ma('probe.dmi', "ex", -5, TEST_EMISSIVE_PLANE)
	o2.tg_add_overlay(list(mf, me))
	var/list/c2 = list()
	for(var/i in 1 to 40)
		SET_PLANE_W_SCALAR(o2, TEST_GAME_PLANE, i % 3)
		o2.tg_cut_overlay(list(mf, me))
		SET_PLANE_W_SCALAR(me, TEST_EMISSIVE_PLANE, i % 3)
		o2.tg_add_overlay(list(mf, me))
		c2 += length(o2.overlays)

	// (c) overlays |= same appearance vs changing plane on atom and /image (40 iterations)
	var/obj/carrier/o3 = new()
	var/mutable_appearance/m3 = mk_ma('probe.dmi', "or_a", -5, TEST_EMISSIVE_PLANE)
	o3.overlays |= m3
	var/list/c3_same = list()
	for(var/i in 1 to 40)
		o3.overlays |= m3
		c3_same += length(o3.overlays)

	var/image/im4 = image('probe.dmi', null, "or_img", -5)
	var/mutable_appearance/m4 = mk_ma('probe.dmi', "or_b", -5, TEST_EMISSIVE_PLANE)
	im4.overlays |= m4
	var/list/c4_img = list()
	for(var/i in 1 to 40)
		im4.overlays |= m4
		c4_img += length(im4.overlays)

	// (d) Mutating ma.plane BEFORE cut_overlay (expected to leak on BOTH dd and ours unless DD tracks identity)
	var/obj/carrier/o5 = new()
	var/mutable_appearance/m5 = mk_ma('probe.dmi', "mut_before", -5, TEST_EMISSIVE_PLANE)
	o5.tg_add_overlay(m5)
	var/list/c5 = list()
	for(var/i in 1 to 40)
		SET_PLANE_W_SCALAR(m5, TEST_EMISSIVE_PLANE, i)
		o5.tg_cut_overlay(m5)
		o5.tg_add_overlay(m5)
		c5 += length(o5.overlays)

	return "onz=[fmt_counts(1, c1)]|atompl=[fmt_counts(2, c2)]|or_atom=[c3_same[1]]/[c3_same[40]]|or_img=[c4_img[1]]/[c4_img[40]]|mut=[c5[1]]/[c5[40]]"

// T9: managed_overlays replaced by update_appearance() across 40 plane changes (Voidcrew atom_appearance.dm).
/proc/t9()
	// (a) full_control = TRUE (only managed overlay)
	var/obj/carrier/a1 = new()
	a1.tg_update_managed(list(tg_emissive_app('probe.dmi', "glow", 0)))
	var/list/c1 = list()
	for(var/i in 1 to 40)
		a1.tg_update_managed(list(tg_emissive_app('probe.dmi', "glow", i % 3)))
		c1 += length(a1.overlays)

	// (b) full_control = FALSE (1 unmanaged overlay + 1 managed emissive overlay)
	var/obj/carrier/a2 = new()
	a2.tg_add_overlay(mk_ma('probe.dmi', "unmanaged", -4, FLOAT_PLANE))
	a2.tg_update_managed(list(tg_emissive_app('probe.dmi', "glow", 0)))
	var/list/c2 = list()
	for(var/i in 1 to 40)
		a2.tg_update_managed(list(tg_emissive_app('probe.dmi', "glow", i % 3)))
		c2 += length(a2.overlays)

	// (c) fast_emissive_blocker static init pattern (atoms_movable.dm lines 170-188) + 1 unmanaged overlay
	var/obj/carrier/a3 = new()
	a3.dir = EAST
	a3.tg_add_overlay(mk_ma('probe.dmi', "unmanaged", -4, FLOAT_PLANE))
	var/static/mutable_appearance/static_blocker = new()
	static_blocker.icon = a3.icon
	static_blocker.icon_state = a3.icon_state
	static_blocker.dir = a3.dir
	static_blocker.appearance_flags = a3.appearance_flags | EMISSIVE_APP_FLAGS
	static_blocker.color = mk_em_block_color(1)
	SET_PLANE_W_SCALAR(static_blocker, TEST_EMISSIVE_PLANE, 0)
	var/flat = static_blocker.appearance
	a3.overlays += flat
	a3.managed_overlays = flat
	var/list/c3 = list()
	for(var/i in 1 to 40)
		a3.tg_update_managed(list(tg_fast_emissive_blocker(a3, i % 3)))
		c3 += length(a3.overlays)

	// (d) Multiple managed overlays (sprite + emissive + blocker) + 1 unmanaged overlay
	var/obj/carrier/a4 = new()
	a4.tg_add_overlay(mk_ma('probe.dmi', "unmanaged", -4, FLOAT_PLANE))
	a4.tg_update_managed(list(
		mk_ma('probe.dmi', "base", -5, FLOAT_PLANE),
		tg_emissive_app('probe.dmi', "glow", 0),
		tg_emissive_blocker('probe.dmi', "blk", 0),
	))
	var/list/c4 = list()
	for(var/i in 1 to 40)
		a4.tg_update_managed(list(
			mk_ma('probe.dmi', "base", -5, FLOAT_PLANE),
			tg_emissive_app('probe.dmi', "glow", i % 3),
			tg_emissive_blocker('probe.dmi', "blk", i % 3),
		))
		c4 += length(a4.overlays)

	return "fc=[fmt_counts(1, c1)]|nofc=[fmt_counts(2, c2)]|fastblk=[fmt_counts(2, c3)]|multi=[fmt_counts(4, c4)]"

// T10: emissive_appearance and emissive_blocker (alpha=255 and alpha=128) across 40 changes via tg_update_planes.
/proc/t10()
	var/obj/carrier/mob = new()
	var/mutable_appearance/e255 = tg_emissive_app('probe.dmi', "e255", 0, -5, 255)
	var/mutable_appearance/e128 = tg_emissive_app('probe.dmi', "e128", 0, -5, 128)
	var/mutable_appearance/b255 = tg_emissive_blocker('probe.dmi', "b255", 0, -5, 255)
	var/mutable_appearance/b128 = tg_emissive_blocker('probe.dmi', "b128", 0, -5, 128)
	var/mutable_appearance/nested = mk_ma('probe.dmi', "parent", -5, FLOAT_PLANE, KEEP_TOGETHER)
	nested.overlays += tg_emissive_app('probe.dmi', "ne", 0, FLOAT_LAYER, 180)
	nested.overlays += tg_emissive_blocker('probe.dmi', "nb", 0, FLOAT_LAYER, 180)
	var/list/g = list(e255, e128, b255, b128, nested)
	mob.tg_add_overlay(g)
	var/list/r = run_planes(mob, g, 40, FALSE)
	var/mutable_appearance/last_n = r[2][5]
	return "ov=[r[1]]|nch=[length(last_n.overlays)]"

// T11: EMISSIVE_BLOCK_UNIQUE pattern: /obj atom added directly to overlays + managed_overlays, plane changing x40.
/proc/t11()
	var/obj/carrier/a1 = new()
	a1.tg_add_overlay(mk_ma('probe.dmi', "unmanaged", -4, FLOAT_PLANE))
	var/obj/render_blocker/blk = new()
	blk.color = mk_em_block_color(1)
	a1.overlays += blk
	a1.managed_overlays = blk
	var/list/c1 = list()
	for(var/i in 1 to 40)
		// Same pattern as atoms_movable: if blk.plane changed BEFORE update_appearance(), managed_overlays holds blk ref!
		var/old_app = blk.appearance
		a1.tg_cut_overlay(old_app)
		SET_PLANE_W_SCALAR(blk, TEST_EMISSIVE_PLANE, i % 3)
		a1.overlays += blk
		c1 += length(a1.overlays)

	// (b) Updating via tg_update_managed when managed_overlays holds the /obj directly and blk.plane is changed first vs after
	var/obj/carrier/a2 = new()
	a2.tg_add_overlay(mk_ma('probe.dmi', "unmanaged", -4, FLOAT_PLANE))
	var/obj/render_blocker/blk2 = new()
	blk2.color = mk_em_block_color(1)
	a2.overlays += blk2
	a2.managed_overlays = blk2
	var/list/c2 = list()
	for(var/i in 1 to 40)
		SET_PLANE_W_SCALAR(blk2, TEST_EMISSIVE_PLANE, i % 3)
		a2.tg_update_managed(list(blk2))
		c2 += length(a2.overlays)

	// (c) Same but blk2 is NOT mutated before cut (managed_overlays stores blk2.appearance from update_appearance)
	var/obj/carrier/a3 = new()
	a3.tg_add_overlay(mk_ma('probe.dmi', "unmanaged", -4, FLOAT_PLANE))
	var/obj/render_blocker/blk3 = new()
	blk3.color = mk_em_block_color(1)
	a3.tg_update_managed(list(blk3))
	var/list/c3 = list()
	for(var/i in 1 to 40)
		SET_PLANE_W_SCALAR(blk3, TEST_EMISSIVE_PLANE, i % 3)
		a3.tg_update_managed(list(blk3))
		c3 += length(a3.overlays)

	return "explicit=[fmt_counts(2, c1)]|rawobj=[c2[1]]/[c2[40]]|managed=[fmt_counts(2, c3)]"

// T12: All appearance_flags combinations across 40 plane changes.
/proc/t12()
	var/obj/carrier/mob = new()
	var/list/flags_list = list(
		KEEP_APART,
		KEEP_TOGETHER,
		RESET_COLOR,
		RESET_ALPHA,
		RESET_TRANSFORM,
		TILE_BOUND,
		PIXEL_SCALE,
		LONG_GLIDE,
		NO_CLIENT_COLOR,
		KEEP_APART | KEEP_TOGETHER | RESET_COLOR | RESET_ALPHA | RESET_TRANSFORM | TILE_BOUND | PIXEL_SCALE | LONG_GLIDE | NO_CLIENT_COLOR,
	)
	var/list/g = list()
	for(var/idx in 1 to length(flags_list))
		g += mk_ma('probe.dmi', "f[idx]", -5, TEST_EMISSIVE_PLANE, flags_list[idx])
	mob.tg_add_overlay(g)
	var/list/r = run_planes(mob, g, 40, FALSE)
	return "ov=[r[1]]"

// T13: Filters on overlays (every common filter type) across 40 plane changes via tg_update_planes AND managed_overlays.
/proc/t13()
	var/obj/carrier/mob = new()
	var/list/g = list()

	var/mutable_appearance/f1 = mk_ma('probe.dmi', "f_blur", -5, TEST_EMISSIVE_PLANE)
	f1.filters = filter(type = "blur", size = 2)
	g += f1

	var/mutable_appearance/f2 = mk_ma('probe.dmi', "f_outline", -5, TEST_EMISSIVE_PLANE)
	f2.filters = filter(type = "outline", size = 1, color = "#ff0000")
	g += f2

	var/mutable_appearance/f3 = mk_ma('probe.dmi', "f_shadow", -5, TEST_EMISSIVE_PLANE)
	f3.filters = filter(type = "drop_shadow", x = 1, y = -1, size = 2, color = "#00000080")
	g += f3

	var/mutable_appearance/f4 = mk_ma('probe.dmi', "f_color", -5, TEST_EMISSIVE_PLANE)
	f4.filters = filter(type = "color", color = mk_emissive_color(1))
	g += f4

	var/mutable_appearance/f5 = mk_ma('probe.dmi', "f_alpha", -5, TEST_EMISSIVE_PLANE)
	f5.filters = filter(type = "alpha", icon = 'probe.dmi', x = 0, y = 0)
	g += f5

	var/mutable_appearance/f6 = mk_ma('probe.dmi', "f_alpha_rt", -5, TEST_EMISSIVE_PLANE)
	f6.filters = filter(type = "alpha", icon = icon('probe.dmi', "nothing"), x = 1, y = 1)
	g += f6

	var/mutable_appearance/f7 = mk_ma('probe.dmi', "f_layer", -5, TEST_EMISSIVE_PLANE)
	var/matrix/M = matrix()
	M.Scale(2)
	f7.filters = filter(type = "layer", transform = M, color = "#00ff00")
	g += f7

	var/mutable_appearance/f8 = mk_ma('probe.dmi', "f_bloom", -5, TEST_EMISSIVE_PLANE)
	f8.filters = filter(type = "bloom", threshold = "#ffffff", size = 2, alpha = 128)
	g += f8

	var/mutable_appearance/f9 = mk_ma('probe.dmi', "f_named", -5, TEST_EMISSIVE_PLANE)
	f9.filters = list(
		filter(type = "outline", name = "out", size = 1, color = "#ff0000"),
		filter(type = "blur", name = "bl", size = 1),
	)
	g += f9

	mob.tg_add_overlay(g)
	var/list/r = run_planes(mob, g, 40, FALSE)

	// Also test fresh-rebuilt filter overlays via managed_overlays (with 1 unmanaged overlay so cut_overlay runs!)
	var/obj/carrier/m2 = new()
	m2.tg_add_overlay(mk_ma('probe.dmi', "unm", -4, FLOAT_PLANE))
	var/list/c2 = list()
	for(var/i in 0 to 40)
		var/mutable_appearance/fm = mk_ma('probe.dmi', "rebuilt", -5, TEST_EMISSIVE_PLANE - ((i % 3) * TEST_PLANE_RANGE))
		fm.filters = list(
			filter(type = "outline", name = "out", size = 1, color = "#ff0000"),
			filter(type = "color", color = mk_emissive_color(1)),
		)
		m2.tg_update_managed(list(fm))
		if(i >= 1)
			c2 += length(m2.overlays)

	return "planes=[r[1]]|managed=[fmt_counts(2, c2)]"

// T14: Filter tag drift: overlay added with filter tag 2 (after adding/removing first filter),
// then removed using a fresh identical filter (tag 1), across 40 plane changes.
/proc/t14()
	var/obj/carrier/o = new()
	var/list/c = list()
	for(var/i in 1 to 40)
		var/pl = TEST_EMISSIVE_PLANE - ((i % 3) * TEST_PLANE_RANGE)
		var/mutable_appearance/a = mk_ma('probe.dmi', "tagdrift", -5, pl)
		a.filters += filter(type = "blur", size = 1)
		a.filters += filter(type = "blur", size = 2)
		a.filters -= a.filters[1] // remaining filter has tag 2
		o.overlays += a

		var/mutable_appearance/b = mk_ma('probe.dmi', "tagdrift", -5, pl)
		b.filters = filter(type = "blur", size = 2) // fresh filter has tag 1
		o.overlays -= b
		c += length(o.overlays)
	return "drift=[fmt_counts(0, c)]"

// T15: Colour matrices, colour strings, and color matrix + alpha interaction (both orders) across 40 changes.
/proc/t15()
	// (a) Various colour representations via tg_update_planes
	var/obj/carrier/m1 = new()
	var/list/g1 = list()
	var/mutable_appearance/c_str1 = mk_ma('probe.dmi', "s1", -5, TEST_EMISSIVE_PLANE)
	c_str1.color = "#ff0000"
	g1 += c_str1
	var/mutable_appearance/c_str2 = mk_ma('probe.dmi', "s2", -5, TEST_EMISSIVE_PLANE)
	c_str2.color = "red"
	g1 += c_str2
	var/mutable_appearance/c_str3 = mk_ma('probe.dmi', "s3", -5, TEST_EMISSIVE_PLANE)
	c_str3.color = "#ff000080"
	g1 += c_str3
	var/mutable_appearance/c_m20 = mk_ma('probe.dmi', "m20", -5, TEST_EMISSIVE_PLANE)
	c_m20.color = mk_emissive_color(1)
	g1 += c_m20
	var/mutable_appearance/c_m16 = mk_ma('probe.dmi', "m16", -5, TEST_EMISSIVE_PLANE)
	c_m16.color = list(1,0,0,0, 0,0.5,0,0, 0,0,0.5,0, 0,0,0,1)
	g1 += c_m16
	var/mutable_appearance/c_m9 = mk_ma('probe.dmi', "m9", -5, TEST_EMISSIVE_PLANE)
	c_m9.color = list(0.5,0,0, 0,0.5,0, 0,0,1)
	g1 += c_m9
	var/mutable_appearance/c_rows = mk_ma('probe.dmi', "rows", -5, TEST_EMISSIVE_PLANE)
	c_rows.color = list(list(1,0,0,0), list(0,0.5,0,0), list(0,0,0.5,0), list(0,0,0,1))
	g1 += c_rows
	// Color matrix then alpha, and alpha then color matrix, on MA and /image
	var/mutable_appearance/c_ma_ca = mk_ma('probe.dmi', "maca", -5, TEST_EMISSIVE_PLANE)
	c_ma_ca.color = mk_emissive_color(1)
	c_ma_ca.alpha = 128
	g1 += c_ma_ca
	var/image/c_img_ca = image('probe.dmi', null, "imgca", -5)
	c_img_ca.plane = TEST_EMISSIVE_PLANE
	c_img_ca.color = mk_emissive_color(1)
	c_img_ca.alpha = 128
	g1 += c_img_ca
	m1.tg_add_overlay(g1)
	var/list/r1 = run_planes(m1, g1, 40, FALSE)

	// (b) Cross-representation cut: "#FF0000" vs "#ff0000" vs "red", nested rows rebuilt fresh
	var/obj/carrier/m2 = new()
	var/list/c2 = list()
	for(var/i in 1 to 40)
		var/pl = TEST_EMISSIVE_PLANE - ((i % 3) * TEST_PLANE_RANGE)
		var/mutable_appearance/x = mk_ma('probe.dmi', "x", -5, pl)
		x.color = "#FF0000"
		m2.overlays += x
		var/mutable_appearance/y = mk_ma('probe.dmi', "x", -5, pl)
		y.color = "#ff0000"
		m2.overlays -= y
		c2 += length(m2.overlays)

	var/obj/carrier/m3 = new()
	var/list/c3 = list()
	for(var/i in 1 to 40)
		var/pl = TEST_EMISSIVE_PLANE - ((i % 3) * TEST_PLANE_RANGE)
		var/mutable_appearance/x = mk_ma('probe.dmi', "r", -5, pl)
		x.color = list(list(1,0,0,0), list(0,0.5,0,0), list(0,0,0.5,0), list(0,0,0,1))
		m3.overlays += x
		var/mutable_appearance/y = mk_ma('probe.dmi', "r", -5, pl)
		y.color = list(list(1,0,0,0), list(0,0.5,0,0), list(0,0,0.5,0), list(0,0,0,1))
		m3.overlays -= y
		c3 += length(m3.overlays)

	return "planes=[r1[1]]|case=[fmt_counts(0, c2)]|rows=[fmt_counts(0, c3)]"

// T16: alpha, pixel_*, icon_*, maptext_*, blend_mode, invisibility, mouse_opacity, vis_flags,
// render_source/target, including fractional & out-of-range numeric values across 40 plane changes.
/proc/t16()
	var/obj/carrier/m1 = new()
	var/mutable_appearance/a = mk_ma('probe.dmi', "props", -5, TEST_EMISSIVE_PLANE)
	a.alpha = 180
	a.pixel_x = 3
	a.pixel_y = -4
	a.pixel_w = 2
	a.pixel_z = -1
	a.icon_w = 1
	a.icon_z = 2
	a.maptext = "hi"
	a.maptext_width = 64
	a.maptext_height = 16
	a.maptext_x = 4
	a.maptext_y = -2
	a.blend_mode = BLEND_ADD
	a.invisibility = 5
	a.mouse_opacity = 2
	a.vis_flags = VIS_INHERIT_ID | VIS_INHERIT_PLANE
	a.render_source = "*src"
	a.render_target = "*dst"
	var/list/g1 = list(a)
	m1.tg_add_overlay(g1)
	var/list/r1 = run_planes(m1, g1, 40, FALSE)

	// (b) Fractional / out-of-range values on MA vs integer equivalents
	var/obj/carrier/m2 = new()
	var/list/c2 = list()
	for(var/i in 1 to 40)
		var/pl = TEST_EMISSIVE_PLANE - ((i % 3) * TEST_PLANE_RANGE)
		var/mutable_appearance/x = mk_ma('probe.dmi', "frac", -5, pl + 0.5)
		x.alpha = 128.5
		x.pixel_x = 1.5
		m2.overlays += x
		var/mutable_appearance/y = mk_ma('probe.dmi', "frac", -5, pl)
		y.alpha = 128
		y.pixel_x = 1
		m2.overlays -= y
		c2 += length(m2.overlays)

	// (c) Same fractional MA updated via tg_update_planes x40
	var/obj/carrier/m3 = new()
	var/mutable_appearance/xf = mk_ma('probe.dmi', "frac2", -5, TEST_EMISSIVE_PLANE)
	xf.alpha = 128.5
	xf.pixel_x = 1.5
	var/list/g3 = list(xf)
	m3.tg_add_overlay(g3)
	var/list/r3 = run_planes(m3, g3, 40, FALSE)

	return "props=[r1[1]]|frac_eq=[fmt_counts(0, c2)]|frac_pl=[r3[1]]"

// T17: transform matrices across 40 plane changes.
/proc/t17()
	var/obj/carrier/mob = new()
	var/mutable_appearance/t1 = mk_ma('probe.dmi', "id", -5, TEST_EMISSIVE_PLANE)
	t1.transform = matrix()
	var/mutable_appearance/t2 = mk_ma('probe.dmi', "sc", -5, TEST_EMISSIVE_PLANE)
	t2.transform = matrix().Scale(2, 0.5)
	var/mutable_appearance/t3 = mk_ma('probe.dmi', "rot", -5, TEST_EMISSIVE_PLANE)
	t3.transform = matrix().Turn(45)
	var/mutable_appearance/t4 = mk_ma('probe.dmi', "tr", -5, TEST_EMISSIVE_PLANE)
	t4.transform = matrix().Translate(3, -5)
	var/mutable_appearance/t5 = mk_ma('probe.dmi', "nul", -5, TEST_EMISSIVE_PLANE)
	t5.transform = null
	var/list/g = list(t1, t2, t3, t4, t5)
	mob.tg_add_overlay(g)
	var/list/r = run_planes(mob, g, 40, FALSE)

	// Also test transform = matrix(1,0,0,0,1,0) vs transform = null removal
	var/obj/carrier/m2 = new()
	var/list/c2 = list()
	for(var/i in 1 to 40)
		var/pl = TEST_EMISSIVE_PLANE - ((i % 3) * TEST_PLANE_RANGE)
		var/mutable_appearance/x = mk_ma('probe.dmi', "id2", -5, pl)
		x.transform = matrix()
		m2.overlays += x
		var/mutable_appearance/y = mk_ma('probe.dmi', "id2", -5, pl)
		y.transform = null
		m2.overlays -= y
		c2 += length(m2.overlays)

	return "planes=[r[1]]|idnul=[fmt_counts(0, c2)]"

// T18: dir and directional appearances across 40 plane changes.
/proc/t18()
	var/obj/carrier/mob = new()
	var/mutable_appearance/d_def = mk_ma('probe.dmi', "d_def", -5, TEST_EMISSIVE_PLANE)
	var/mutable_appearance/d_south = mk_ma('probe.dmi', "d_south", -5, TEST_EMISSIVE_PLANE)
	d_south.dir = SOUTH
	var/mutable_appearance/d_east = mk_ma('probe.dmi', "d_east", -5, TEST_EMISSIVE_PLANE)
	d_east.dir = EAST
	var/mutable_appearance/d_zero = mk_ma('probe.dmi', "d_zero", -5, TEST_EMISSIVE_PLANE)
	d_zero.dir = 0
	var/image/i_exp = image('probe.dmi', null, "i_exp", -5, EAST)
	i_exp.plane = TEST_EMISSIVE_PLANE
	var/image/i_post = image('probe.dmi', null, "i_post", -5)
	i_post.plane = TEST_EMISSIVE_PLANE
	i_post.dir = WEST
	var/mutable_appearance/d_tg = tg_make_directional(mk_ma('probe.dmi', "d_tg", -5, TEST_EMISSIVE_PLANE), EAST)
	var/obj/sample/smp = new()
	smp.dir = NORTH
	smp.plane = TEST_EMISSIVE_PLANE
	var/list/g = list(d_def, d_south, d_east, d_zero, i_exp, i_post, d_tg, smp)
	mob.tg_add_overlay(g)
	var/list/r = run_planes(mob, g, 40, FALSE)
	return "planes=[r[1]]"

// T19: overlays changed on atom vs on mutable_appearance vs via appearance = vs read-back wrap vs binary -.
/proc/t19()
	// (a) Via atom.appearance = ma across 40 plane changes
	var/obj/carrier/o1 = new()
	var/mutable_appearance/host = mk_ma('probe.dmi', "host", -5, TEST_GAME_PLANE)
	var/mutable_appearance/ch = mk_ma('probe.dmi', "ch", -5, TEST_EMISSIVE_PLANE)
	host.overlays += ch
	o1.appearance = host
	var/list/c1 = list()
	for(var/i in 1 to 40)
		var/mutable_appearance/next_host = new(o1)
		var/old_ch = next_host.overlays[1]
		next_host.overlays -= old_ch
		var/mutable_appearance/next_ch = new(old_ch)
		SET_PLANE_W_SCALAR(next_ch, TEST_EMISSIVE_PLANE, i % 3)
		next_host.overlays += next_ch
		o1.appearance = next_host
		c1 += length(o1.overlays)

	// (b) Reading back o.overlays[1] into new /mutable_appearance(old), cutting by it, changing plane, re-adding x40
	var/obj/carrier/o2 = new()
	var/image/im = image('probe.dmi', null, "rb_img", -5, EAST)
	im.plane = TEST_EMISSIVE_PLANE
	o2.overlays += im
	var/list/c2 = list()
	for(var/i in 1 to 40)
		var/old_app = o2.overlays[1]
		var/mutable_appearance/ed = new(old_app)
		o2.overlays -= ed
		SET_PLANE_W_SCALAR(ed, TEST_EMISSIVE_PLANE, i % 3)
		o2.overlays += ed
		c2 += length(o2.overlays)

	// (c) Mutating ma.overlays -= child (by raw MA) AFTER o.overlays += ma compiles ma.overlays
	var/obj/carrier/o3 = new()
	var/mutable_appearance/p3 = mk_ma('probe.dmi', "p3", -5, FLOAT_PLANE)
	var/mutable_appearance/c3_ch = mk_ma('probe.dmi', "c3", -5, TEST_EMISSIVE_PLANE)
	p3.overlays += c3_ch
	o3.overlays += p3
	var/list/c3 = list()
	for(var/i in 1 to 40)
		o3.overlays -= p3
		p3.overlays -= c3_ch // raw MA against compiled p3.overlays!
		SET_PLANE_W_SCALAR(c3_ch, TEST_EMISSIVE_PLANE, i % 3)
		p3.overlays += c3_ch
		o3.overlays += p3
		c3 += length(p3.overlays)

	// (d) Binary `o.overlays = o.overlays - ma` / `+ ma` across 40 plane changes
	var/obj/carrier/o4 = new()
	var/mutable_appearance/m4 = mk_ma('probe.dmi', "bin", -5, TEST_EMISSIVE_PLANE)
	o4.overlays += m4
	var/list/c4 = list()
	for(var/i in 1 to 40)
		o4.overlays = o4.overlays - m4
		SET_PLANE_W_SCALAR(m4, TEST_EMISSIVE_PLANE, i % 3)
		o4.overlays = o4.overlays + m4
		c4 += length(o4.overlays)

	return "via_app=[fmt_counts(1, c1)]|rb=[fmt_counts(1, c2)]|ma_sub=[fmt_counts(1, c3)]|bin=[fmt_counts(1, c4)]"

// T20: Underlays across 40 plane changes (plain MA, dir-modified MA, nested underlays, /image underlays, emissive).
/proc/t20()
	// (a) Plain MA & emissive underlays via -= / += x40
	var/obj/carrier/o1 = new()
	var/mutable_appearance/u1 = mk_ma('probe.dmi', "u1", -5, TEST_EMISSIVE_PLANE)
	var/mutable_appearance/u2 = tg_emissive_app('probe.dmi', "u2", 0)
	o1.underlays += list(u1, u2)
	var/list/c1 = list()
	for(var/i in 1 to 40)
		o1.underlays -= list(u1, u2)
		SET_PLANE_W_SCALAR(u1, TEST_EMISSIVE_PLANE, i % 3)
		SET_PLANE_W_SCALAR(u2, TEST_EMISSIVE_PLANE, i % 3)
		o1.underlays += list(u1, u2)
		c1 += length(o1.underlays)

	// (b) Dir-modified MA in underlays, cut by u vs u.appearance x40
	var/obj/carrier/o2 = new()
	var/mutable_appearance/ud = mk_ma('probe.dmi', "ud", -5, TEST_EMISSIVE_PLANE)
	ud.dir = EAST
	o2.underlays += ud
	var/list/c2 = list()
	for(var/i in 1 to 40)
		o2.underlays -= ud.appearance
		SET_PLANE_W_SCALAR(ud, TEST_EMISSIVE_PLANE, i % 3)
		o2.underlays += ud
		c2 += length(o2.underlays)

	// (c) Underlays via Remove and RemoveAll on dir-modified MA x40
	var/obj/carrier/o3 = new()
	var/mutable_appearance/ur = mk_ma('probe.dmi', "ur", -5, TEST_EMISSIVE_PLANE)
	ur.dir = EAST
	o3.underlays += ur
	var/list/c3 = list()
	for(var/i in 1 to 40)
		o3.underlays.Remove(ur)
		SET_PLANE_W_SCALAR(ur, TEST_EMISSIVE_PLANE, i % 3)
		o3.underlays.Add(ur)
		c3 += length(o3.underlays)

	// (d) Nested underlay on a MA overlay across 40 plane changes
	var/obj/carrier/o4 = new()
	var/mutable_appearance/p4 = mk_ma('probe.dmi', "p4", -5, FLOAT_PLANE)
	var/mutable_appearance/cu4 = mk_ma('probe.dmi', "cu4", -5, TEST_EMISSIVE_PLANE)
	p4.underlays += cu4
	o4.overlays += p4
	var/list/c4 = list()
	for(var/i in 1 to 40)
		o4.overlays -= p4
		var/old_cu = p4.underlays[1]
		p4.underlays -= old_cu
		var/mutable_appearance/ncu = new(old_cu)
		SET_PLANE_W_SCALAR(ncu, TEST_EMISSIVE_PLANE, i % 3)
		p4.underlays += ncu
		o4.overlays += p4
		c4 += length(o4.overlays)

	return "plain=[fmt_counts(2, c1)]|dir_app=[fmt_counts(1, c2)]|dir_rem=[fmt_counts(1, c3)]|nest_ul=[fmt_counts(1, c4)]"

// T21: Images (/image) whose plane changes across 40 changes.
/proc/t21()
	// (a) /image added to atom.overlays, plane changed between cut & add x40
	var/obj/carrier/o1 = new()
	var/image/im1 = image('probe.dmi', null, "img1", -5)
	im1.plane = TEST_EMISSIVE_PLANE
	o1.overlays += im1
	var/list/c1 = list()
	for(var/i in 1 to 40)
		o1.overlays -= im1
		SET_PLANE_W_SCALAR(im1, TEST_EMISSIVE_PLANE, i % 3)
		o1.overlays += im1
		c1 += length(o1.overlays)

	// (b) /image's own overlays updated across 40 plane changes using -= / += and |=
	var/image/im2 = image('probe.dmi', o1, "img2", -5)
	var/mutable_appearance/ov2 = mk_ma('probe.dmi', "ov2", -5, TEST_EMISSIVE_PLANE)
	im2.overlays |= ov2
	var/list/c2 = list()
	for(var/i in 1 to 40)
		im2.overlays -= ov2
		SET_PLANE_W_SCALAR(ov2, TEST_EMISSIVE_PLANE, i % 3)
		im2.overlays |= ov2
		c2 += length(im2.overlays)

	// (c) /image with loc = o1 whose own plane changes 40 times while carrying an overlay
	var/image/im3 = image('probe.dmi', o1, "img3", -5)
	im3.overlays += mk_ma('probe.dmi', "ch3", -5, FLOAT_PLANE)
	var/list/c3 = list()
	for(var/i in 1 to 40)
		SET_PLANE_W_SCALAR(im3, TEST_GAME_PLANE, i % 3)
		c3 += length(im3.overlays)

	// (d) image(ma) constructed from MA and cut/re-added x40
	var/obj/carrier/o4 = new()
	var/mutable_appearance/src_ma = mk_ma('probe.dmi', "src_ma", -5, TEST_EMISSIVE_PLANE)
	var/image/im4 = image(src_ma)
	o4.overlays += im4
	var/list/c4 = list()
	for(var/i in 1 to 40)
		o4.overlays -= im4
		SET_PLANE_W_SCALAR(im4, TEST_EMISSIVE_PLANE, i % 3)
		o4.overlays += im4
		c4 += length(o4.overlays)

	return "ov=[fmt_counts(1, c1)]|img_ov=[fmt_counts(1, c2)]|loc_pl=[fmt_counts(1, c3)]|from_ma=[fmt_counts(1, c4)]"

// T22: Mob moving between z=1, z=2, z=3 (different plane offsets 0, 1, 2) 40 times,
// exercising FLOAT_PLANE overlays, explicit-plane overlays, managed_overlays, overlays_standing,
// update_overlays_on_z, and update_on_z.
/mob/walker/proc/step_z(new_z)
	var/turf/T = locate(1, 1, new_z)
	loc = T
	var/off = new_z - 1
	if(off == plane_offset)
		return
	plane_offset = off
	SET_PLANE_W_SCALAR(src, TEST_GAME_PLANE, off)

	// managed_overlays update (fast_emissive_blocker)
	var/mutable_appearance/blk = tg_fast_emissive_blocker(src, off)
	var/new_app = blk.appearance
	if(managed_overlays != new_app)
		if(managed_overlays)
			if(length(overlays) == 1)
				overlays = null
			else
				tg_cut_overlay(managed_overlays)
		tg_add_overlay(list(new_app))
		managed_overlays = new_app

	// update_on_z images
	for(var/image/u in update_on_z)
		SET_PLANE_W_SCALAR(u, PLANE_TO_TRUE(u.plane), off)

	// update_overlays_on_z
	if(length(update_overlays_on_z))
		tg_cut_overlay(update_overlays_on_z)
		for(var/mutable_appearance/u in update_overlays_on_z)
			if(u.plane != FLOAT_PLANE)
				SET_PLANE_W_SCALAR(u, PLANE_TO_TRUE(u.plane), off)
		tg_add_overlay(update_overlays_on_z)

	// carbon overlays_standing
	for(var/i in 1 to length(overlays_standing))
		var/list/grp = overlays_standing[i]
		if(length(grp))
			overlays_standing[i] = tg_update_planes(grp, off)

/proc/t22()
	var/mob/walker/W = new(locate(1, 1, 1))
	W.plane = TEST_GAME_PLANE
	var/mutable_appearance/init_blk = tg_fast_emissive_blocker(W, 0)
	W.managed_overlays = init_blk.appearance
	W.tg_add_overlay(list(W.managed_overlays))

	// Standing slot 1: FLOAT_PLANE coat + explicit emissive child
	var/mutable_appearance/coat = mk_ma('probe.dmi', "coat", -10, FLOAT_PLANE)
	coat.overlays += tg_emissive_app('probe.dmi', "coat_e", 0)
	// Standing slot 2: 2-level MODsuit helmet
	var/mutable_appearance/helm = mk_ma('probe.dmi', "helm", -15, FLOAT_PLANE)
	helm.overlays += tg_emissive_app('probe.dmi', "helm_e", 0)
	var/mutable_appearance/mod_top = mk_ma(null, "", -15, FLOAT_PLANE, KEEP_TOGETHER)
	mod_top.overlays += helm
	mod_top.overlays += tg_emissive_app('probe.dmi', "visor_e", 0, -15)
	// Standing slot 3: /image bodypart on FLOAT_PLANE
	var/image/bp = image('probe.dmi', null, "bp", -12)
	W.overlays_standing = list(list(coat), list(mod_top), list(bp))
	for(var/list/grp in W.overlays_standing)
		W.tg_add_overlay(grp)

	// update_overlays_on_z: 1 explicit-plane emissive + 1 FLOAT_PLANE badge
	var/mutable_appearance/oz1 = tg_emissive_app('probe.dmi', "oz_e", 0, -8)
	var/mutable_appearance/oz2 = mk_ma('probe.dmi', "oz_f", -8, FLOAT_PLANE)
	W.update_overlays_on_z = list(oz1, oz2)
	W.tg_add_overlay(W.update_overlays_on_z)

	var/image/uimg = image('probe.dmi', W, "uimg", -7)
	uimg.plane = TEST_EMISSIVE_PLANE
	W.update_on_z = list(uimg)

	var/init_len = length(W.overlays)
	var/list/counts = list()
	var/list/z_seq = list(2, 3, 2, 1)
	for(var/i in 1 to 40)
		var/nz = z_seq[((i - 1) % 4) + 1]
		W.step_z(nz)
		counts += length(W.overlays)
	// Check FLOAT_PLANE overlays kept FLOAT_PLANE while explicit-plane children match final offset 0
	var/float_count = 0
	for(var/ov in W.overlays)
		if(ov:plane == FLOAT_PLANE)
			float_count++
	return "ov=[fmt_counts(init_len, counts)]|fl=[float_count]|mobpl=[W.plane]|uimgpl=[uimg.plane]"

// T23: Plane numeric edge cases (-0.0, FLOAT_PLANE <-> 0, int16 boundary 32767 / -32768 / 40000).
/proc/t23()
	// (a) -0.0 vs 0
	var/obj/carrier/o1 = new()
	var/list/c1 = list()
	for(var/i in 1 to 40)
		var/mutable_appearance/a = mk_ma('probe.dmi', "nz", -5, 0)
		o1.overlays += a
		var/mutable_appearance/b = mk_ma('probe.dmi', "nz", -5, -1 * 0)
		o1.overlays -= b
		c1 += length(o1.overlays)

	// (b) Toggling plane between FLOAT_PLANE and 0 and -25 x40
	var/obj/carrier/o2 = new()
	var/mutable_appearance/m2 = mk_ma('probe.dmi', "tog", -5, FLOAT_PLANE)
	o2.overlays += m2
	var/list/c2 = list()
	for(var/i in 1 to 40)
		o2.overlays -= m2
		m2.plane = (i % 3 == 0) ? FLOAT_PLANE : ((i % 3 == 1) ? 0 : -25)
		o2.overlays += m2
		c2 += length(o2.overlays)

	// (c) Large / negative plane values (int16 clamping/wrapping)
	var/obj/carrier/o3 = new()
	var/list/vals = list(32767, -32768, 40000, -40000, 65536)
	var/list/out3 = list()
	for(var/v in vals)
		var/mutable_appearance/m3 = mk_ma('probe.dmi', "big", -5, v)
		o3.overlays += m3
		var/stored_pl = o3.overlays[length(o3.overlays)]:plane
		o3.overlays -= m3
		out3 += "[v]->[stored_pl]:[length(o3.overlays)]"
		o3.overlays.Cut()

	return "nz=[fmt_counts(0, c1)]|tog=[fmt_counts(1, c2)]|big=[jointext(out3, ",")]"

// T24: new /mutable_appearance(src) vs m.appearance = src for icon file, runtime /icon, /obj, /image, MA, static app.
/proc/t24()
	var/list/out = list()
	var/icon/rt_ic = icon('probe.dmi', "nothing")

	// (a) new /mutable_appearance('probe.dmi')
	var/obj/carrier/o1 = new()
	var/mutable_appearance/m1 = new('probe.dmi')
	m1.icon_state = "nothing"
	m1.plane = TEST_EMISSIVE_PLANE
	o1.overlays += m1
	var/list/r1 = run_planes(o1, list(m1), 40, FALSE)
	out += "file=[r1[1]]:ic=[isnull(m1.icon)]"

	// (b) new /mutable_appearance(rt_ic)
	var/obj/carrier/o2 = new()
	var/mutable_appearance/m2 = new(rt_ic)
	m2.icon_state = "nothing"
	m2.plane = TEST_EMISSIVE_PLANE
	o2.overlays += m2
	var/list/r2 = run_planes(o2, list(m2), 40, FALSE)
	out += "rt=[r2[1]]:ic=[isnull(m2.icon)]"

	// (c) new /mutable_appearance(obj_sample)
	var/obj/carrier/o3 = new()
	var/obj/sample/smp = new()
	var/mutable_appearance/m3 = new(smp)
	m3.plane = TEST_EMISSIVE_PLANE
	o3.overlays += m3
	var/list/r3 = run_planes(o3, list(m3), 40, FALSE)
	out += "obj=[r3[1]]"

	// (d) Direct cut/add of 'probe.dmi' and rt_ic and text
	var/obj/carrier/o4 = new()
	o4.overlays += 'probe.dmi'
	o4.overlays += rt_ic
	o4.overlays += "nothing"
	var/list/c4 = list()
	for(var/i in 1 to 40)
		o4.overlays -= 'probe.dmi'
		o4.overlays -= rt_ic
		o4.overlays -= "nothing"
		o4.overlays += 'probe.dmi'
		o4.overlays += rt_ic
		o4.overlays += "nothing"
		c4 += length(o4.overlays)
	out += "raw=[fmt_counts(3, c4)]"

	return jointext(out, "|")

// T25: Static appearances (including nested static appearances) held in overlays_standing across 40 plane changes.
/proc/t25()
	var/obj/carrier/mob = new()
	var/mutable_appearance/p = mk_ma('probe.dmi', "sp", -5, FLOAT_PLANE)
	p.overlays += tg_emissive_app('probe.dmi', "sc", 0)
	var/sa_nested = p.appearance
	var/sa_flat = tg_emissive_app('probe.dmi', "sf", 0).appearance
	var/sa_txt = iconstate2app('probe.dmi', "stxt")
	var/sa_ic = icon2app('probe.dmi')
	var/list/g = list(sa_nested, sa_flat, sa_txt, sa_ic)
	mob.tg_add_overlay(g)
	var/list/r = run_planes(mob, g, 40, FALSE)
	return "ov=[r[1]]"

// T26: Nested MA whose overlays list contains raw text, icon, type path, /obj, /image across 40 plane changes.
/proc/t26()
	var/obj/carrier/mob = new()
	var/mutable_appearance/p = mk_ma('probe.dmi', "mix_p", -5, FLOAT_PLANE)
	p.overlays += "raw_txt"
	p.overlays += 'probe.dmi'
	p.overlays += /obj/sample
	var/obj/sample/smp = new()
	smp.plane = TEST_EMISSIVE_PLANE
	p.overlays += smp
	var/image/im = image('probe.dmi', null, "raw_im", -5)
	im.plane = TEST_EMISSIVE_PLANE
	p.overlays += im
	var/list/g = list(p)
	mob.tg_add_overlay(g)
	var/list/r = run_planes(mob, g, 40, FALSE)
	var/mutable_appearance/last_p = r[2][1]
	return "ov=[r[1]]|ch=[length(last_p.overlays)]"

// T27: mouse_*_pointer vars (number, icon, static appearance, MA) on overlays across 40 plane changes.
/proc/t27()
	var/obj/carrier/mob = new()
	var/mutable_appearance/m1 = mk_ma('probe.dmi', "ptr1", -5, TEST_EMISSIVE_PLANE)
	m1.mouse_over_pointer = 1
	m1.mouse_drag_pointer = 'probe.dmi'
	m1.mouse_drop_pointer = mk_ma('probe.dmi', "cur", -1, FLOAT_PLANE)
	var/list/g = list(m1)
	mob.tg_add_overlay(g)
	var/list/r = run_planes(mob, g, 40, FALSE)
	return "ov=[r[1]]"

// T28: /image overlays with nested /mutable_appearance and /image children across 40 plane changes,
// including direct image.overlays.Remove / RemoveAll / Cut / =.
/proc/t28()
	var/image/host = image('probe.dmi', null, "ihost", -5)
	var/mutable_appearance/ch = mk_ma('probe.dmi', "ich", -5, TEST_EMISSIVE_PLANE)
	host.overlays += ch
	var/list/c1 = list()
	for(var/i in 1 to 40)
		host.overlays.Remove(ch)
		SET_PLANE_W_SCALAR(ch, TEST_EMISSIVE_PLANE, i % 3)
		host.overlays.Add(ch)
		c1 += length(host.overlays)

	var/image/host2 = image('probe.dmi', null, "ihost2", -5)
	var/mutable_appearance/ch2 = mk_ma('probe.dmi', "ich2", -5, TEST_EMISSIVE_PLANE)
	ch2.dir = EAST
	host2.overlays += ch2
	var/list/c2 = list()
	for(var/i in 1 to 40)
		host2.overlays.RemoveAll(ch2.appearance)
		SET_PLANE_W_SCALAR(ch2, TEST_EMISSIVE_PLANE, i % 3)
		host2.overlays += ch2
		c2 += length(host2.overlays)

	return "rem=[fmt_counts(1, c1)]|ra_dir=[fmt_counts(1, c2)]"

// T29: Isolated numeric & string coercions on /mutable_appearance, /image, and /obj in appearances.
/proc/t29()
	var/list/out = list()
	// Helper: compare two MAs' appearances
	var/mutable_appearance/a
	var/mutable_appearance/b

	// plane fractional truncation
	a = mk_ma('probe.dmi', "p", -5, -2.5)
	b = mk_ma('probe.dmi', "p", -5, -2)
	out += "pl_frac=[a.appearance == b.appearance]:[a.appearance:plane]"

	// plane null vs 0
	a = mk_ma('probe.dmi', "p", -5, null)
	b = mk_ma('probe.dmi', "p", -5, 0)
	out += "pl_null=[a.appearance == b.appearance]:[a.appearance:plane]"

	// plane int16 wrap equivalence (40000 vs -25536)
	a = mk_ma('probe.dmi', "p", -5, 40000)
	b = mk_ma('probe.dmi', "p", -5, -25536)
	out += "pl_wrap=[a.appearance == b.appearance]:[a.appearance:plane]"

	// alpha fractional & clamping on MA
	a = mk_ma('probe.dmi', "p", -5, 0); a.alpha = 128.5
	b = mk_ma('probe.dmi', "p", -5, 0); b.alpha = 128
	out += "alp_frac=[a.appearance == b.appearance]:[a.appearance:alpha]"
	a = mk_ma('probe.dmi', "p", -5, 0); a.alpha = 300
	b = mk_ma('probe.dmi', "p", -5, 0); b.alpha = 255
	out += "alp_hi=[a.appearance == b.appearance]:[a.appearance:alpha]"
	a = mk_ma('probe.dmi', "p", -5, 0); a.alpha = -10
	b = mk_ma('probe.dmi', "p", -5, 0); b.alpha = 0
	out += "alp_lo=[a.appearance == b.appearance]:[a.appearance:alpha]"

	// pixel_x fractional & large on MA
	a = mk_ma('probe.dmi', "p", -5, 0); a.pixel_x = 1.5
	b = mk_ma('probe.dmi', "p", -5, 0); b.pixel_x = 1
	out += "px_frac=[a.appearance == b.appearance]:[a.appearance:pixel_x]"
	a = mk_ma('probe.dmi', "p", -5, 0); a.pixel_x = 40000
	out += "px_big=[a.appearance:pixel_x]"

	// invisibility / luminosity / appearance_flags / blend_mode / icon_state / name / gender
	a = mk_ma('probe.dmi', "p", -5, 0); a.invisibility = 5.5
	b = mk_ma('probe.dmi', "p", -5, 0); b.invisibility = 5
	out += "inv_frac=[a.appearance == b.appearance]:[a.appearance:invisibility]"
	a = mk_ma('probe.dmi', "p", -5, 0); a.icon_state = null
	b = mk_ma('probe.dmi', "p", -5, 0); b.icon_state = ""
	out += "st_null=[a.appearance == b.appearance]"
	a = mk_ma('probe.dmi', "p", -5, 0); a.name = null
	b = mk_ma('probe.dmi', "p", -5, 0); b.name = ""
	out += "nm_null=[a.appearance == b.appearance]"
	a = mk_ma('probe.dmi', "p", -5, 0); a.appearance_flags = null
	b = mk_ma('probe.dmi', "p", -5, 0); b.appearance_flags = 0
	out += "af_null=[a.appearance == b.appearance]"
	a = mk_ma('probe.dmi', "p", -5, 0); a.blend_mode = null
	b = mk_ma('probe.dmi', "p", -5, 0); b.blend_mode = 0
	out += "bm_null=[a.appearance == b.appearance]"
	a = mk_ma('probe.dmi', "p", null, 0)
	b = mk_ma('probe.dmi', "p", 0, 0)
	out += "lay_null=[a.appearance == b.appearance]:[a.appearance:layer]"
	return jointext(out, "|")

// T30: Complete color canonicalization matrix (case, short hex, named, alpha-hex, white/null/identity,
// 9/12/16/20/row matrices, reduced plain color, and matrix + alpha ordering).
/proc/t30()
	var/list/out = list()
	var/mutable_appearance/a
	var/mutable_appearance/b

	a = mk_ma('probe.dmi', "c", -5, 0); a.color = "#FF0000"
	b = mk_ma('probe.dmi', "c", -5, 0); b.color = "#ff0000"
	out += "case=[a.appearance == b.appearance]:[a.appearance:color]"

	a = mk_ma('probe.dmi', "c", -5, 0); a.color = "#f00"
	out += "short=[a.appearance == b.appearance]"

	a = mk_ma('probe.dmi', "c", -5, 0); a.color = "red"
	out += "named=[a.appearance == b.appearance]"

	a = mk_ma('probe.dmi', "c", -5, 0); a.color = "#ff0000ff"
	out += "hex8ff=[a.appearance == b.appearance]"

	a = mk_ma('probe.dmi', "c", -5, 0); a.color = "#ffffff"
	b = mk_ma('probe.dmi', "c", -5, 0); b.color = null
	out += "w_null=[a.appearance == b.appearance]"

	a = mk_ma('probe.dmi', "c", -5, 0); a.color = "white"
	out += "wn_null=[a.appearance == b.appearance]"

	a = mk_ma('probe.dmi', "c", -5, 0); a.color = list(1,0,0,0, 0,1,0,0, 0,0,1,0, 0,0,0,1, 0,0,0,0)
	out += "id20_null=[a.appearance == b.appearance]"

	a = mk_ma('probe.dmi', "c", -5, 0); a.color = list(1,0,0,0, 0,0,0,0, 0,0,0,0, 0,0,0,1, 0,0,0,0)
	b = mk_ma('probe.dmi', "c", -5, 0); b.color = "#ff0000"
	out += "redmat_hex=[a.appearance == b.appearance]:[islist(a.appearance:color)]"

	a = mk_ma('probe.dmi', "c", -5, 0); a.color = "#ff000080"
	b = mk_ma('probe.dmi', "c", -5, 0); b.color = "#ff0000"; b.alpha = 128
	out += "hex8a=[a.appearance == b.appearance]:[a.appearance:alpha]:[a.appearance:color]"

	// 9-el vs 16-el vs 20-el vs 4-row equivalent matrices
	var/mutable_appearance/m9 = mk_ma('probe.dmi', "c", -5, 0); m9.color = list(0.5,0.2,0, 0,0.5,0, 0,0,1)
	var/mutable_appearance/m16 = mk_ma('probe.dmi', "c", -5, 0); m16.color = list(0.5,0.2,0,0, 0,0.5,0,0, 0,0,1,0, 0,0,0,1)
	var/mutable_appearance/m20 = mk_ma('probe.dmi', "c", -5, 0); m20.color = list(0.5,0.2,0,0, 0,0.5,0,0, 0,0,1,0, 0,0,0,1, 0,0,0,0)
	var/mutable_appearance/mrows = mk_ma('probe.dmi', "c", -5, 0); mrows.color = list(list(0.5,0.2,0,0), list(0,0.5,0,0), list(0,0,1,0), list(0,0,0,1))
	var/mutable_appearance/mrows2 = mk_ma('probe.dmi', "c", -5, 0); mrows2.color = list(list(0.5,0.2,0,0), list(0,0.5,0,0), list(0,0,1,0), list(0,0,0,1))
	var/mr_c = mrows.appearance:color
	out += "mat=[m9.appearance == m20.appearance],[m16.appearance == m20.appearance],[mrows.appearance == mrows2.appearance]:mrows=[islist(mr_c) ? jointext(mr_c, ",") : mr_c]"

	// Color matrix + alpha ordering on MA vs /image vs /obj
	var/mutable_appearance/ma_ca = mk_ma('probe.dmi', "c", -5, 0); ma_ca.color = mk_emissive_color(1); ma_ca.alpha = 128
	var/mutable_appearance/ma_ac = mk_ma('probe.dmi', "c", -5, 0); ma_ac.alpha = 128; ma_ac.color = mk_emissive_color(1)
	out += "ma_ord=[ma_ca.appearance == ma_ac.appearance]:ca=[ma_ca.appearance:alpha]/[islist(ma_ca.appearance:color)]:ac=[ma_ac.appearance:alpha]/[islist(ma_ac.appearance:color)]"

	var/image/im_ca = image('probe.dmi', null, "c", -5); im_ca.plane = 0; im_ca.color = mk_emissive_color(1); im_ca.alpha = 128
	var/image/im_ac = image('probe.dmi', null, "c", -5); im_ac.plane = 0; im_ac.alpha = 128; im_ac.color = mk_emissive_color(1)
	out += "im_ord=[im_ca.appearance == im_ac.appearance]:ca=[im_ca.appearance:alpha]/[islist(im_ca.appearance:color)]:ac=[im_ac.appearance:alpha]/[islist(im_ac.appearance:color)]"

	return jointext(out, "|")

// T31: Complete filter appearance identity matrix (tags, empty name, defaults, filter colors/matrices/transforms, += vs =).
/proc/t31()
	var/list/out = list()
	var/mutable_appearance/a
	var/mutable_appearance/b

	// Tag drift (tag 2 vs tag 1)
	a = mk_ma('probe.dmi', "f", -5, 0)
	a.filters += filter(type = "blur", size = 1)
	a.filters += filter(type = "blur", size = 2)
	a.filters -= a.filters[1]
	b = mk_ma('probe.dmi', "f", -5, 0)
	b.filters = filter(type = "blur", size = 2)
	out += "tag=[a.appearance == b.appearance]"

	// Empty name vs omitted name vs null name
	a = mk_ma('probe.dmi', "f", -5, 0); a.filters = filter(type = "blur", size = 2, name = "")
	b = mk_ma('probe.dmi', "f", -5, 0); b.filters = filter(type = "blur", size = 2)
	out += "name_e=[a.appearance == b.appearance]"
	a = mk_ma('probe.dmi', "f", -5, 0); a.filters = filter(type = "blur", size = 2, name = null)
	out += "name_n=[a.appearance == b.appearance]"

	// Explicit default vs omitted default
	a = mk_ma('probe.dmi', "f", -5, 0); a.filters = filter(type = "blur", size = 1)
	b = mk_ma('probe.dmi', "f", -5, 0); b.filters = filter(type = "blur")
	out += "def=[a.appearance == b.appearance]"

	// Color case/name in outline filter
	a = mk_ma('probe.dmi', "f", -5, 0); a.filters = filter(type = "outline", color = "#FF0000")
	b = mk_ma('probe.dmi', "f", -5, 0); b.filters = filter(type = "outline", color = "red")
	out += "fcol=[a.appearance == b.appearance]"

	// Color matrix forms in color filter
	a = mk_ma('probe.dmi', "f", -5, 0); a.filters = filter(type = "color", color = list(list(1,0,0,0), list(0,0.5,0,0), list(0,0,1,0), list(0,0,0,1)))
	b = mk_ma('probe.dmi', "f", -5, 0); b.filters = filter(type = "color", color = list(1,0,0,0, 0,0.5,0,0, 0,0,1,0, 0,0,0,1, 0,0,0,0))
	out += "fmat=[a.appearance == b.appearance]"

	// Identity transform in layer filter vs omitted
	a = mk_ma('probe.dmi', "f", -5, 0); a.filters = filter(type = "layer", transform = matrix())
	b = mk_ma('probe.dmi', "f", -5, 0); b.filters = filter(type = "layer")
	out += "flay=[a.appearance == b.appearance]"

	// += vs = vs = list()
	a = mk_ma('probe.dmi', "f", -5, 0); a.filters += filter(type = "blur", size = 2)
	b = mk_ma('probe.dmi', "f", -5, 0); b.filters = list(filter(type = "blur", size = 2))
	out += "add_eq=[a.appearance == b.appearance]"

	// Duplicate-name += stub vs fresh unnamed + named
	a = mk_ma('probe.dmi', "f", -5, 0)
	a.filters += filter(type = "blur", name = "x", size = 1)
	a.filters += filter(type = "blur", name = "x", size = 2)
	b = mk_ma('probe.dmi', "f", -5, 0)
	b.filters = list(filter(type = "blur", size = 1), filter(type = "blur", name = "x", size = 2))
	out += "dupname=[a.appearance == b.appearance]"

	return jointext(out, "|")

// T32: Transform canonicalization including -0.0 and identity matrix.
/proc/t32()
	var/list/out = list()
	var/mutable_appearance/a = mk_ma('probe.dmi', "t", -5, 0)
	var/mutable_appearance/b = mk_ma('probe.dmi', "t", -5, 0)
	var/neg_zero = 0.0
	neg_zero = -neg_zero
	a.transform = matrix(2, neg_zero, 0, 0, 2, neg_zero)
	b.transform = matrix(2, 0, 0, 0, 2, 0)
	out += "nz=[a.appearance == b.appearance]"

	var/obj/carrier/o = new()
	o.overlays += a
	var/list/c = list()
	for(var/i in 1 to 40)
		var/pl = TEST_EMISSIVE_PLANE - ((i % 3) * TEST_PLANE_RANGE)
		a.plane = pl
		b.plane = pl
		o.overlays.Cut()
		o.overlays += a
		o.overlays -= b
		c += length(o.overlays)
	out += "nz40=[fmt_counts(0, c)]"

	// Turn(180) twice vs identity
	var/mutable_appearance/t1 = mk_ma('probe.dmi', "t", -5, 0)
	var/matrix/m = matrix()
	m.Turn(180)
	m.Turn(180)
	t1.transform = m
	var/mutable_appearance/t2 = mk_ma('probe.dmi', "t", -5, 0)
	t2.transform = null
	out += "turn360=[t1.appearance == t2.appearance]"

	return jointext(out, "|")

// T33: Aliased overlay list (`var/list/L = o.overlays`), /turf, /area, /mob overlays across 40 plane changes.
/proc/t33()
	// Aliased overlays list
	var/obj/carrier/o = new()
	var/list/L = o.overlays
	var/mutable_appearance/ma = mk_ma('probe.dmi', "alias", -5, TEST_EMISSIVE_PLANE)
	L += ma
	var/list/c1 = list()
	for(var/i in 1 to 40)
		L -= ma
		SET_PLANE_W_SCALAR(ma, TEST_EMISSIVE_PLANE, i % 3)
		L += ma
		c1 += length(o.overlays)

	// /turf overlays across 40 plane changes
	var/turf/T = locate(1, 1, 1)
	T.overlays.Cut()
	var/mutable_appearance/mt = mk_ma('probe.dmi', "t_ov", -5, TEST_EMISSIVE_PLANE)
	T.tg_add_overlay(list(mt))
	var/list/rt = run_planes(T, list(mt), 40, FALSE)
	T.overlays.Cut()

	// /area overlays across 40 plane changes
	var/area/A = T.loc
	A.overlays.Cut()
	var/mutable_appearance/ma_a = mk_ma('probe.dmi', "a_ov", -5, TEST_EMISSIVE_PLANE)
	A.tg_add_overlay(list(ma_a))
	var/list/ra = run_planes(A, list(ma_a), 40, FALSE)
	A.overlays.Cut()

	return "alias=[fmt_counts(1, c1)]|turf=[rt[1]]|area=[ra[1]]"

// T34: 3-level nesting, shared DAG child, combined overlays+underlays on MA, and glide_size / animate_movement.
/proc/t34()
	// (a) 3-level nested MA across 40 plane changes
	var/obj/carrier/o1 = new()
	var/mutable_appearance/l3 = mk_ma('probe.dmi', "l3", FLOAT_LAYER, TEST_EMISSIVE_PLANE)
	var/mutable_appearance/l2 = mk_ma('probe.dmi', "l2", -10, FLOAT_PLANE)
	l2.overlays += l3
	var/mutable_appearance/l1 = mk_ma('probe.dmi', "l1", -10, FLOAT_PLANE, KEEP_TOGETHER)
	l1.overlays += l2
	var/mutable_appearance/l0 = mk_ma(null, "", -10, FLOAT_PLANE)
	l0.overlays += l1
	o1.tg_add_overlay(list(l0))
	var/list/r1 = run_planes(o1, list(l0), 40, FALSE)

	// (b) Shared DAG child: p1 and p2 both contain the same child MA instance
	var/obj/carrier/o2 = new()
	var/mutable_appearance/shared = mk_ma('probe.dmi', "sh", FLOAT_LAYER, TEST_EMISSIVE_PLANE)
	var/mutable_appearance/p1 = mk_ma('probe.dmi', "p1", -10, FLOAT_PLANE)
	var/mutable_appearance/p2 = mk_ma('probe.dmi', "p2", -10, FLOAT_PLANE)
	p1.overlays += shared
	p2.overlays += shared
	o2.tg_add_overlay(list(p1, p2))
	var/list/r2 = run_planes(o2, list(p1, p2), 40, FALSE)

	// (c) glide_size and animate_movement on /obj added to overlays
	var/obj/carrier/o3 = new()
	var/obj/sample/s1 = new()
	s1.plane = TEST_EMISSIVE_PLANE
	s1.glide_size = 8
	var/obj/sample/s2 = new()
	s2.plane = TEST_EMISSIVE_PLANE
	s2.glide_size = 16
	o3.overlays += s1
	o3.overlays -= s2
	var/glide_eq = (s1.appearance == s2.appearance)
	var/glide_rem = length(o3.overlays)

	var/obj/sample/a1 = new()
	a1.plane = TEST_EMISSIVE_PLANE
	a1.animate_movement = 1
	var/obj/sample/a2 = new()
	a2.plane = TEST_EMISSIVE_PLANE
	a2.animate_movement = 2
	var/amov_eq = (a1.appearance == a2.appearance)

	return "n3=[r1[1]]|dag=[r2[1]]|glide=[glide_eq]/[glide_rem]|amov=[amov_eq]"

// T35: Subtype /mutable_appearance with New() setting plane = FLOAT_PLANE (Voidcrew pattern),
// plus remaining appearance vars (desc, suffix, text, gender, luminosity, infra_luminosity, opacity, density, override, screen_loc).
/mutable_appearance/tg_float/New(to_copy)
	..()
	if(!to_copy)
		plane = FLOAT_PLANE

/proc/t35()
	var/obj/carrier/o = new()
	var/mutable_appearance/tg_float/m = new()
	m.icon = 'probe.dmi'
	m.icon_state = "s"
	m.name = "nm"
	m.desc = "ds"
	m.suffix = "sf"
	m.text = "tx"
	m.gender = "female"
	m.luminosity = 3
	m.infra_luminosity = 2
	m.opacity = 1
	m.density = 1
	m.override = 1
	m.screen_loc = "1,1"
	m.plane = TEST_EMISSIVE_PLANE
	o.tg_add_overlay(list(m))
	var/list/r = run_planes(o, list(m), 40, FALSE)

	// Also test new /mutable_appearance/tg_float(m) copy preserves plane != FLOAT_PLANE
	var/mutable_appearance/tg_float/cp = new(m)
	var/cp_eq = (cp.appearance == m.appearance)
	return "ov=[r[1]]|cp=[cp_eq]:[cp.plane]"

// T36: Direct 1-vs-41 reproduction cases across 40 plane changes (retaining 1 live overlay each step):
// (a) filter tag drift, (b) uppercase hex color cut by lowercase hex color, (c) nested-row color matrix rebuilt each change.
/proc/t36()
	// (a) Filter tag drift: start with 1 overlay, replace across 40 plane changes
	var/obj/carrier/oa = new()
	var/mutable_appearance/prev_a = mk_ma('probe.dmi', "live", -5, TEST_EMISSIVE_PLANE)
	prev_a.filters += filter(type = "blur", size = 1)
	prev_a.filters += filter(type = "blur", size = 2)
	prev_a.filters -= prev_a.filters[1]
	oa.overlays += prev_a
	var/list/ca = list()
	for(var/i in 1 to 40)
		var/mutable_appearance/cut_a = mk_ma('probe.dmi', "live", -5, prev_a.plane)
		cut_a.filters = filter(type = "blur", size = 2)
		oa.overlays -= cut_a
		var/mutable_appearance/next_a = mk_ma('probe.dmi', "live", -5, TEST_EMISSIVE_PLANE - ((i % 3) * TEST_PLANE_RANGE))
		next_a.filters += filter(type = "blur", size = 1)
		next_a.filters += filter(type = "blur", size = 2)
		next_a.filters -= next_a.filters[1]
		oa.overlays += next_a
		prev_a = next_a
		ca += length(oa.overlays)

	// (b) Color string format difference (#FF0000 vs #ff0000) across 40 plane changes
	var/obj/carrier/ob = new()
	var/cur_pl_b = TEST_EMISSIVE_PLANE
	var/mutable_appearance/init_b = mk_ma('probe.dmi', "live", -5, cur_pl_b)
	init_b.color = "#FF0000"
	ob.overlays += init_b
	var/list/cb = list()
	for(var/i in 1 to 40)
		var/mutable_appearance/cut_b = mk_ma('probe.dmi', "live", -5, cur_pl_b)
		cut_b.color = "#ff0000"
		ob.overlays -= cut_b
		cur_pl_b = TEST_EMISSIVE_PLANE - ((i % 3) * TEST_PLANE_RANGE)
		var/mutable_appearance/next_b = mk_ma('probe.dmi', "live", -5, cur_pl_b)
		next_b.color = "#FF0000"
		ob.overlays += next_b
		cb += length(ob.overlays)

	// (c) Nested-row color matrix rebuilt each plane change (40 changes)
	var/obj/carrier/oc = new()
	var/cur_pl_c = TEST_EMISSIVE_PLANE
	var/mutable_appearance/init_c = mk_ma('probe.dmi', "live", -5, cur_pl_c)
	init_c.color = list(list(1,0,0,0), list(0,0.5,0,0), list(0,0,0.5,0), list(0,0,0,1))
	oc.overlays += init_c
	var/list/cc = list()
	for(var/i in 1 to 40)
		var/mutable_appearance/cut_c = mk_ma('probe.dmi', "live", -5, cur_pl_c)
		cut_c.color = list(list(1,0,0,0), list(0,0.5,0,0), list(0,0,0.5,0), list(0,0,0,1))
		oc.overlays -= cut_c
		cur_pl_c = TEST_EMISSIVE_PLANE - ((i % 3) * TEST_PLANE_RANGE)
		var/mutable_appearance/next_c = mk_ma('probe.dmi', "live", -5, cur_pl_c)
		next_c.color = list(list(1,0,0,0), list(0,0.5,0,0), list(0,0,0.5,0), list(0,0,0,1))
		oc.overlays += next_c
		cc += length(oc.overlays)

	return "tag=[fmt_counts(1, ca)]|col=[fmt_counts(1, cb)]|rows=[fmt_counts(1, cc)]"


// T37: Which float fields tell -0.0 from 0.0 when appearances are compared. Integer fields cannot.
/proc/mk_kind(kind)
	switch(kind)
		if("OBJ")
			var/obj/sample/o = new()
			return o
		if("IMG")
			return image('probe.dmi', null, "k", -5)
	return mk_ma('probe.dmi', "k", -5, 0)

/proc/app_eq(datum/a, datum/b)
	return (a:appearance == b:appearance)

/proc/t37()
	var/list/out = list()
	var/nz = 0.0
	nz = -nz
	for(var/kind in list("OBJ", "IMG", "MA"))
		var/list/r = list()
		var/datum/a
		var/datum/b
		for(var/fn in list("layer", "pixel_x", "alpha", "plane"))
			a = mk_kind(kind); b = mk_kind(kind)
			a:vars[fn] = nz; b:vars[fn] = 0
			r += "[fn]:[app_eq(a, b)]"
		a = mk_kind(kind); b = mk_kind(kind)
		a:transform = matrix(1, nz, 0, 0, 1, nz); b:transform = null
		r += "t_id:[app_eq(a, b)]"
		a = mk_kind(kind); b = mk_kind(kind)
		a:transform = matrix(2, nz, 0, 0, 2, 0); b:transform = matrix(2, 0, 0, 0, 2, 0)
		r += "t_b:[app_eq(a, b)]"
		a = mk_kind(kind); b = mk_kind(kind)
		a:transform = matrix(2, 0, nz, 0, 2, 0); b:transform = matrix(2, 0, 0, 0, 2, 0)
		r += "t_c:[app_eq(a, b)]"
		a = mk_kind(kind); b = mk_kind(kind)
		a:color = list(0.5,nz,0,0, 0,0.5,0,0, 0,0,1,0, 0,0,0,1, 0,0,0,0)
		b:color = list(0.5,0,0,0, 0,0.5,0,0, 0,0,1,0, 0,0,0,1, 0,0,0,0)
		r += "c20:[app_eq(a, b)]"
		a = mk_kind(kind); b = mk_kind(kind)
		a:color = list(list(0.5,nz,0,0), list(0,0.5,0,0), list(0,0,1,0), list(0,0,0,1))
		b:color = list(list(0.5,0,0,0), list(0,0.5,0,0), list(0,0,1,0), list(0,0,0,1))
		r += "crow:[app_eq(a, b)]"
		a = mk_kind(kind); b = mk_kind(kind)
		a:color = list(1,nz,0,0, 0,1,0,0, 0,0,1,0, 0,0,0,1, 0,0,0,0)
		b:color = null
		r += "c_id:[app_eq(a, b)]:[islist(a:appearance:color)]"
		out += "[kind]([jointext(r, ",")])"

	var/list/f = list()
	var/mutable_appearance/x
	var/mutable_appearance/y
	x = mk_kind("MA"); x.filters = filter(type = "blur", size = nz)
	y = mk_kind("MA"); y.filters = filter(type = "blur", size = 0)
	f += "size:[app_eq(x, y)]"
	x = mk_kind("MA"); x.filters = filter(type = "drop_shadow", x = nz, y = 0)
	y = mk_kind("MA"); y.filters = filter(type = "drop_shadow", x = 0, y = 0)
	f += "x:[app_eq(x, y)]"
	x = mk_kind("MA"); x.filters = filter(type = "layer", transform = matrix(2, nz, 0, 0, 2, 0))
	y = mk_kind("MA"); y.filters = filter(type = "layer", transform = matrix(2, 0, 0, 0, 2, 0))
	f += "tr:[app_eq(x, y)]"
	x = mk_kind("MA"); x.filters = filter(type = "layer", transform = matrix(1, nz, 0, 0, 1, 0))
	y = mk_kind("MA"); y.filters = filter(type = "layer")
	f += "tr_id:[app_eq(x, y)]"
	x = mk_kind("MA"); x.filters = filter(type = "color", color = list(0.5,nz,0,0, 0,0.5,0,0, 0,0,1,0, 0,0,0,1, 0,0,0,0))
	y = mk_kind("MA"); y.filters = filter(type = "color", color = list(0.5,0,0,0, 0,0.5,0,0, 0,0,1,0, 0,0,0,1, 0,0,0,0))
	f += "col:[app_eq(x, y)]"
	x = mk_kind("MA"); x.filters = filter(type = "wave", x = 1, y = 1, size = 1, offset = nz)
	y = mk_kind("MA"); y.filters = filter(type = "wave", x = 1, y = 1, size = 1, offset = 0)
	f += "off:[app_eq(x, y)]"
	out += "FLT([jointext(f, ",")])"
	return jointext(out, "|")

// T38: What a color write leaves on the owner and in its appearance, alpha included.
/proc/fmt_val(v)
	if(isnull(v))
		return "null"
	if(islist(v))
		var/list/parts = list()
		for(var/x in v)
			parts += fmt_val(x)
		return "L([jointext(parts, " ")])"
	if(istext(v))
		return "'[v]'"
	return "[v]"

/proc/color_row(kind, list/cases)
	var/list/out = list()
	for(var/k in cases)
		var/datum/a = mk_kind(kind)
		a:color = cases[k]
		out += "[k]:[fmt_val(a:color)]/[a:alpha]/[fmt_val(a:appearance:color)]/[a:appearance:alpha]"
	return "[kind]([jointext(out, ",")])"

/proc/t38()
	var/list/cases = list(
		"up" = "#FF0000",
		"short" = "#f00",
		"name" = "red",
		"h8ff" = "#ff0000ff",
		"h880" = "#ff000080",
		"w880" = "#ffffff80",
		"white" = "#ffffff",
		"bad" = "bogus",
		"id20" = list(1,0,0,0, 0,1,0,0, 0,0,1,0, 0,0,0,1, 0,0,0,0),
		"red20" = list(1,0,0,0, 0,0,0,0, 0,0,0,0, 0,0,0,1, 0,0,0,0),
		"m9" = list(0.5,0.25,0, 0,0.5,0, 0,0,1),
		"m16" = list(0.5,0.25,0,0, 0,0.5,0,0, 0,0,1,0, 0,0,0,1),
		"rows" = list(list(0.5,0.25,0,0), list(0,0.5,0,0), list(0,0,1,0), list(0,0,0,1)),
		"half" = list(0.5,0.25,0,0, 0,0.5,0,0, 0,0,1,0, 0,0,0,0.5, 0,0,0,0)
	)
	return "[color_row("OBJ", cases)]|[color_row("IMG", cases)]|[color_row("MA", cases)]"

// T39: Numeric writes as each kind of owner stores them.
/proc/num_direct(kind)
	var/list/out = list()
	var/datum/a = mk_kind(kind)
	for(var/v in list(-2.5, 40000, -40000, 65536, null, "abc"))
		a:plane = v
		out += "pl[a:plane]/[a:appearance:plane]"
	for(var/v in list(128.5, 300, -10, null))
		a:alpha = v
		out += "al[a:alpha]/[a:appearance:alpha]"
	for(var/v in list(1.5, 40000, -40000, null))
		a:pixel_x = v
		out += "px[a:pixel_x]/[a:appearance:pixel_x]"
	for(var/v in list(5.5, 200, -200))
		a:invisibility = v
		out += "iv[a:invisibility]/[a:appearance:invisibility]"
	for(var/v in list(0, -5, 10.5))
		a:maptext_width = v
		out += "mw[a:maptext_width]/[a:appearance:maptext_width]"
	return "[kind]([jointext(out, ",")])"

/proc/t39()
	return "[num_direct("OBJ")]|[num_direct("IMG")]|[num_direct("MA")]"

// T40: null and "" are different text values in an appearance, except an atom's or image's screen_loc.
/proc/text_write(datum/a, fn, v)
	switch(fn)
		if("name")
			a:name = v
			return a:name
		if("desc")
			a:desc = v
			return a:desc
		if("suffix")
			a:suffix = v
			return a:suffix
		if("text")
			a:text = v
			return a:text
		if("icon_state")
			a:icon_state = v
			return a:icon_state
		if("maptext")
			a:maptext = v
			return a:maptext
		if("render_source")
			a:render_source = v
			return a:render_source
		if("render_target")
			a:render_target = v
			return a:render_target
		if("screen_loc")
			a:screen_loc = v
			return a:screen_loc

/proc/t40()
	var/list/out = list()
	for(var/kind in list("OBJ", "IMG", "MA"))
		var/list/r = list()
		for(var/fn in list("name", "desc", "suffix", "text", "icon_state", "maptext", "render_source", "render_target", "screen_loc"))
			var/datum/a = mk_kind(kind)
			var/datum/b = mk_kind(kind)
			var/av = text_write(a, fn, null)
			var/bv = text_write(b, fn, "")
			r += "[fn]:[app_eq(a, b)][fmt_val(av)][fmt_val(bv)]"
		out += "[kind]([jointext(r, ",")])"
	return jointext(out, "|")

// T41: Colour matrix and alpha written in either order, on each kind of owner.
/proc/t41()
	var/list/out = list()
	for(var/kind in list("OBJ", "IMG", "MA"))
		var/list/r = list()
		var/datum/a = mk_kind(kind)
		a:color = mk_emissive_color(1); a:alpha = 128
		r += "ca:[a:alpha]/[fmt_val(a:color)]/[a:appearance:alpha]/[fmt_val(a:appearance:color)]"
		a = mk_kind(kind)
		a:alpha = 128; a:color = mk_emissive_color(1)
		r += "ac:[a:alpha]/[fmt_val(a:color)]/[a:appearance:alpha]/[fmt_val(a:appearance:color)]"
		a = mk_kind(kind)
		a:alpha = 128; a:color = list(0.5,0.25,0, 0,0.5,0, 0,0,1)
		r += "a9:[a:alpha]/[fmt_val(a:color)]/[a:appearance:alpha]/[fmt_val(a:appearance:color)]"
		a = mk_kind(kind)
		a:alpha = 128; a:color = "#ff0000"
		r += "ah:[a:alpha]/[fmt_val(a:color)]"
		a = mk_kind(kind)
		a:color = "#ff000080"; a:alpha = 64
		r += "ha:[a:alpha]/[fmt_val(a:color)]"
		a = mk_kind(kind)
		a:alpha = 128; a:color = null
		r += "an:[a:alpha]/[fmt_val(a:color)]"
		out += "[kind]([jointext(r, ",")])"
	return jointext(out, "|")

// T42: glide_size and animate_movement travel with an appearance that is assigned.
/proc/t42()
	var/list/out = list()
	var/obj/sample/src_o = new()
	src_o.glide_size = 8
	src_o.animate_movement = 2
	var/obj/sample/d1 = new()
	d1.appearance = src_o.appearance
	out += "static=[d1.glide_size]/[d1.animate_movement]"
	var/obj/sample/d2 = new()
	var/mutable_appearance/m = new(src_o)
	d2.appearance = m
	out += "ma=[d2.glide_size]/[d2.animate_movement]:[m.appearance == src_o.appearance]"
	var/obj/sample/d3 = new()
	d3.glide_size = 4
	d3.appearance = /obj/sample
	out += "type=[d3.glide_size]/[d3.animate_movement]"
	var/obj/sample/d4 = new()
	d4.glide_size = 4
	d4.animate_movement = 2
	d4.appearance = mk_ma('probe.dmi', "g", -5, 0)
	out += "plain=[d4.glide_size]/[d4.animate_movement]"
	var/mob/walker/w = new()
	w.appearance = src_o.appearance
	out += "mob=[w.glide_size]/[w.animate_movement]"
	var/obj/sample/d6 = new()
	d6.overlays += src_o
	var/obj/sample/d7 = new()
	d7.appearance = d6.overlays[1]
	out += "ov=[d7.glide_size]/[d7.animate_movement]"
	return jointext(out, "|")

// T43: Vars set in the type definition are folded the same way as run-time writes.
/obj/defaults
	name = "defaults"
	icon = 'probe.dmi'
	icon_state = "d"

/obj/defaults/col_up
	color = "#FF0000"

/obj/defaults/col_name
	color = "red"

/obj/defaults/col_a
	color = "#ff000080"

/obj/defaults/col_white
	color = "#ffffff"

/obj/defaults/pl_wrap
	plane = 40000

/obj/defaults/al_frac
	alpha = 128.5

/obj/defaults/col_mat
	color = list(0.5,0.25,0, 0,0.5,0, 0,0,1)

/obj/defaults/nums
	alpha = 128.5
	pixel_x = 40000
	invisibility = 5

/image/col_up
	color = "#FF0000"

/proc/init_row(datum/a)
	var/was = a:color
	var/ini = initial(a:color)
	var/eq1 = (was == ini)
	a:color = ini
	var/eq2 = (a:color == initial(a:color))
	return "[fmt_val(was)]/[fmt_val(ini)]:[eq1][eq2]"

/proc/def_row(path, fn, v)
	var/obj/defaults/a = new path()
	var/obj/defaults/b = new /obj/defaults()
	if(fn)
		b.vars[fn] = v
	var/obj/carrier/o = new()
	o.overlays += path
	var/before = length(o.overlays)
	o.overlays -= b
	return "[app_eq(a, b)]:[before]>[length(o.overlays)]"

/proc/t43()
	var/list/out = list()
	out += "up=[def_row(/obj/defaults/col_up, "color", "#ff0000")]"
	out += "name=[def_row(/obj/defaults/col_name, "color", "#ff0000")]"
	out += "a=[def_row(/obj/defaults/col_a, "color", "#ff000080")]"
	out += "white=[def_row(/obj/defaults/col_white, null, null)]"
	out += "wrap=[def_row(/obj/defaults/pl_wrap, "plane", -25536)]"
	out += "al=[def_row(/obj/defaults/al_frac, "alpha", 128)]"
	var/obj/defaults/col_up/u = new()
	var/obj/defaults/col_name/n = new()
	var/obj/defaults/col_a/ca = new()
	var/obj/defaults/pl_wrap/pw = new()
	var/obj/defaults/al_frac/af = new()
	out += "read=[u.color],[n.color],[ca.color]/[ca.alpha],[pw.plane],[af.alpha]"
	out += "init=[initial(ca.alpha)],[initial(pw.plane)],[initial(af.alpha)]"
	var/obj/defaults/type_u = /obj/defaults/col_up
	var/obj/defaults/type_ca = /obj/defaults/col_a
	var/obj/defaults/type_pw = /obj/defaults/pl_wrap
	out += "tinit=[initial(type_u.color)],[initial(type_ca.color)]/[initial(type_ca.alpha)],[initial(type_pw.plane)]"
	out += "up=[init_row(new /obj/defaults/col_up())]"
	out += "name=[init_row(new /obj/defaults/col_name())]"
	out += "a=[init_row(new /obj/defaults/col_a())]"
	out += "white=[init_row(new /obj/defaults/col_white())]"
	out += "img=[init_row(new /image/col_up())]"
	var/obj/defaults/nums/nn = new()
	out += "nums=[nn.alpha],[nn.pixel_x],[nn.invisibility]"
	var/obj/defaults/col_mat/cm = new()
	out += "mat=[fmt_val(cm.color)]"
	return jointext(out, "|")
