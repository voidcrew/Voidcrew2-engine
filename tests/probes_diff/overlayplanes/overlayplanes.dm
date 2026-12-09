// Overlay plane updates, nested mutable_appearance/appearance operations,
// removal matching, and neighbours (underlays, Remove, Find, in, ==).
// Mirrors upstream /tg/station's update_appearance_planes / SSoverlays sequence.

/world
	name = "overlayplanes probe"
	tick_lag = 1

#define NEXT_PARENT_COMMAND "next_parent"
#define TEST_EMISSIVE_PLANE -2
#define TEST_GAME_PLANE 0
#define TEST_PLANE_RANGE 25
#define PLANE_TO_TRUE(p) ((p) - (round((p) / TEST_PLANE_RANGE) * TEST_PLANE_RANGE))
#define SET_PLANE_W_SCALAR(ma, true_plane, offset) ((ma).plane = (true_plane) - ((offset) * TEST_PLANE_RANGE))

/obj/carrier
	icon = 'probe.dmi'
	icon_state = "nothing"

/obj/sample
	name = "sample"
	icon = 'probe.dmi'
	icon_state = "nothing"
	layer = 5
	dir = 4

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

// Upstream /tg/station build_planeed_apperance_queue (exact algorithm).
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

// Upstream /tg/station update_appearance_planes (exact algorithm).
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

/proc/plane_summary(list/L)
	var/list/out = list()
	for(var/x in L)
		out += "[x:icon_state]:[x:plane]:[length(x:overlays)]"
	return jointext(out, ",")

// T1: Plain mutable_appearances (FLOAT_PLANE and explicit plane) across 6 level changes.
/proc/t1()
	var/obj/carrier/mob = new()
	var/mutable_appearance/a = mk_ma('probe.dmi', "float_a", -5, FLOAT_PLANE)
	var/mutable_appearance/b = mk_ma('probe.dmi', "plane_b", -6, TEST_EMISSIVE_PLANE)
	var/list/standing = list(a, b)
	mob.tg_add_overlay(standing)
	var/list/log = list("[length(mob.overlays)]:[plane_summary(mob.overlays)]")
	for(var/off in list(1, 2, 1, 0, 2, 0))
		standing = mob.tg_update_planes(standing, off)
		log += "[length(mob.overlays)]:[length(standing)]:[plane_summary(mob.overlays)]"
	return jointext(log, "|")

// T2: 1-level nested mutable_appearance with an emissive child across 6 level changes.
/proc/t2()
	var/obj/carrier/mob = new()
	var/mutable_appearance/coat = mk_ma('probe.dmi', "coat", -10, FLOAT_PLANE)
	var/mutable_appearance/em = mk_ma('probe.dmi', "coat", FLOAT_LAYER, TEST_EMISSIVE_PLANE, RESET_COLOR)
	coat.overlays += em
	var/list/standing = list(coat)
	mob.tg_add_overlay(standing)
	var/list/log = list("[length(mob.overlays)]:[length(coat.overlays)]")
	for(var/off in list(1, 2, 1, 0, 2, 0))
		standing = mob.tg_update_planes(standing, off)
		var/mutable_appearance/cur = standing[1]
		var/child_pl = "none"
		if(length(cur.overlays))
			var/ch0 = cur.overlays[1]
			child_pl = ch0:plane
		log += "[length(mob.overlays)]:[length(cur.overlays)]:[child_pl]"
	return jointext(log, "|")

// T3: 2-level nested MODsuit shape (standing -> draw_target -> emissive_child + separate overlay)
// across 6 level changes. This is the exact structure that exploded in runtime.log.
/proc/t3()
	var/obj/carrier/mob = new()
	var/mutable_appearance/draw_target = mk_ma('probe.dmi', "mod_helmet", -15, FLOAT_PLANE)
	var/mutable_appearance/em = mk_ma('probe.dmi', "mod_helmet", FLOAT_LAYER, TEST_EMISSIVE_PLANE, RESET_COLOR)
	draw_target.overlays += em
	var/mutable_appearance/standing = mk_ma(null, "", -15, FLOAT_PLANE, KEEP_TOGETHER)
	standing.overlays += draw_target
	var/mutable_appearance/sep = mk_ma('probe.dmi', "mod_visor", -15, TEST_EMISSIVE_PLANE)
	standing.overlays += sep
	var/list/group = list(standing)
	mob.tg_add_overlay(group)
	var/list/log = list("[length(mob.overlays)]:[length(standing.overlays)]:[length(draw_target.overlays)]")
	for(var/off in list(1, 2, 1, 0, 2, 0))
		group = mob.tg_update_planes(group, off)
		var/mutable_appearance/top = group[1]
		var/list/c_lens = list()
		for(var/ch in top.overlays)
			c_lens += "[ch:icon_state]([length(ch:overlays)])"
		log += "[length(mob.overlays)]:[length(top.overlays)]:[jointext(c_lens, ",")]"
	return jointext(log, "|")

// T4: Top-level /image (like TG bodyparts) with and without nested emissive child across 4 level changes.
/proc/t4()
	var/obj/carrier/mob = new()
	var/image/limb = image('probe.dmi', null, "limb", -12)
	var/mutable_appearance/em = mk_ma('probe.dmi', "limb", -12, TEST_EMISSIVE_PLANE, RESET_COLOR)
	var/image/nested_img = image('probe.dmi', null, "nested", -13)
	nested_img.overlays += mk_ma('probe.dmi', "nested_em", FLOAT_LAYER, TEST_EMISSIVE_PLANE, RESET_COLOR)
	var/list/group = list(limb, em, nested_img)
	mob.tg_add_overlay(group)
	var/list/log = list("[length(mob.overlays)]")
	for(var/off in list(1, 2, 0, 1))
		group = mob.tg_update_planes(group, off)
		log += "[length(mob.overlays)]:[length(group)]:[plane_summary(mob.overlays)]"
	return jointext(log, "|")

// T5: Mixed sources (text via SSoverlays, icon via SSoverlays, read-back appearance, MA from icon)
// across 4 level changes.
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
	var/list/group = list(stored_app, from_icon, app_from_text)
	mob.tg_add_overlay(group)
	var/list/log = list("[length(mob.overlays)]")
	for(var/off in list(1, 2, 0, 1))
		group = mob.tg_update_planes(group, off)
		log += "[length(mob.overlays)]:[length(group)]"
	return jointext(log, "|")

// T6: Duplicate entries in overlays_standing and duplicate children in parent.overlays across 4 level changes.
/proc/t6()
	var/obj/carrier/mob = new()
	var/mutable_appearance/p1 = mk_ma('probe.dmi', "dup", -5, FLOAT_PLANE)
	p1.overlays += mk_ma('probe.dmi', "ch", FLOAT_LAYER, TEST_EMISSIVE_PLANE)
	p1.overlays += mk_ma('probe.dmi', "ch", FLOAT_LAYER, TEST_EMISSIVE_PLANE)
	var/mutable_appearance/p2 = mk_ma('probe.dmi', "dup", -5, FLOAT_PLANE)
	p2.overlays += mk_ma('probe.dmi', "ch", FLOAT_LAYER, TEST_EMISSIVE_PLANE)
	p2.overlays += mk_ma('probe.dmi', "ch", FLOAT_LAYER, TEST_EMISSIVE_PLANE)
	var/list/group = list(p1, p2)
	mob.tg_add_overlay(group)
	var/list/log = list("[length(mob.overlays)]")
	for(var/off in list(1, 2, 0, 1))
		group = mob.tg_update_planes(group, off)
		log += "[length(mob.overlays)]:[length(group[1]:overlays)]:[length(group[2]:overlays)]"
	return jointext(log, "|")

// T7: Reading .appearance on a static appearance value (read back from overlays or .appearance).
/proc/t7()
	var/obj/carrier/o = new()
	var/mutable_appearance/m = mk_ma('probe.dmi', "s1", -5, TEST_EMISSIVE_PLANE)
	m.overlays += mk_ma('probe.dmi', "c1", FLOAT_LAYER, TEST_EMISSIVE_PLANE)
	o.overlays += m
	var/a = o.overlays[1]
	var/aa = a:appearance
	var/c = a:overlays[1]
	var/ca = c:appearance
	return "[isnull(aa)]|[aa == a]|[aa == m.appearance]|[isnull(ca)]|[ca == c]|[aa:icon_state]|[ca:icon_state]"

// T8: Calling compound += and -= on a static appearance's overlays INSIDE an atom proc
// (checks whether src.overlays gets corrupted when receiver is a static appearance).
/obj/carrier/proc/mutate_static_app(a)
	overlays += "own1"
	var/before_src = length(overlays)
	var/before_a = length(a:overlays)
	a:overlays += "injected"
	var/after_add_src = length(overlays)
	var/after_add_a = length(a:overlays)
	a:overlays -= a:overlays[1]
	var/after_sub_src = length(overlays)
	var/after_sub_a = length(a:overlays)
	a:underlays += "u_inj"
	var/after_u_src = length(underlays)
	var/after_u_a = length(a:underlays)
	// Bare `overlays +=` right after `a:overlays` must still target src.
	overlays += "own2"
	var/after_own2 = length(overlays)
	return "[before_src]/[after_add_src]/[after_sub_src]/[after_u_src]/[after_own2]|[before_a]/[after_add_a]/[after_sub_a]/[after_u_a]"

/proc/t8()
	var/obj/carrier/o = new()
	var/mutable_appearance/p = mk_ma('probe.dmi', "p", -5, FLOAT_PLANE)
	p.overlays += mk_ma('probe.dmi', "c", FLOAT_LAYER, TEST_EMISSIVE_PLANE)
	var/a = p.appearance
	return o.mutate_static_app(a)

// T9: Assigning a:overlays = list("z") on a static appearance inside an atom proc (isolated in case dd errors).
/obj/carrier/proc/assign_static_overlays(a)
	overlays += "own1"
	a:overlays = list("z")
	return "[length(overlays)]|[length(a:overlays)]"

/proc/t9()
	var/obj/carrier/o = new()
	var/mutable_appearance/p = mk_ma('probe.dmi', "p")
	p.overlays += "c"
	return o.assign_static_overlays(p.appearance)

// T10: Assigning a:plane = 5 on a static appearance inside an atom proc (isolated in case dd errors).
/obj/carrier/proc/assign_static_plane(a)
	plane = 7
	a:plane = 5
	return "[plane]|[a:plane]"

/proc/t10()
	var/obj/carrier/o = new()
	var/mutable_appearance/p = mk_ma('probe.dmi', "p", -5, 3)
	return o.assign_static_plane(p.appearance)

// T11: mutable_appearance.overlays and .underlays: what is stored, and does -= X.appearance remove X?
/proc/t11()
	var/mutable_appearance/parent = mk_ma('probe.dmi', "parent")
	var/mutable_appearance/child = mk_ma('probe.dmi', "child", -5, TEST_EMISSIVE_PLANE)
	parent.overlays += child
	var/e1 = parent.overlays[1]
	var/s1 = "[length(parent.overlays)]|[e1 == child]|[e1 == child.appearance]|[istype(e1, /mutable_appearance)]"
	parent.overlays -= child.appearance
	var/after_sub_app = length(parent.overlays)
	parent.overlays -= child
	var/after_sub_ma = length(parent.overlays)

	// Now add child.appearance and try removing by child vs child.appearance
	parent.overlays += child.appearance
	var/e2 = parent.overlays[1]
	var/s2 = "[length(parent.overlays)]|[e2 == child]|[e2 == child.appearance]"
	parent.overlays -= child
	var/after_sub_ma2 = length(parent.overlays)
	parent.overlays -= child.appearance
	var/after_sub_app2 = length(parent.overlays)

	// Same for underlays on a mutable_appearance
	parent.underlays += child
	parent.underlays -= child.appearance
	var/u1 = length(parent.underlays)
	parent.underlays -= child
	var/u2 = length(parent.underlays)
	return "[s1]|subapp=[after_sub_app]|subma=[after_sub_ma]|[s2]|subma2=[after_sub_ma2]|subapp2=[after_sub_app2]|u=[u1]/[u2]"

// T12: mutable_appearance.overlays after copying from an appearance (`new_ma.appearance = parent`)
// vs copying from a mutable_appearance. What types are inside new_ma.overlays, and does -= X.appearance work?
/proc/t12()
	var/mutable_appearance/parent = mk_ma('probe.dmi', "parent")
	var/mutable_appearance/child = mk_ma('probe.dmi', "child", -5, TEST_EMISSIVE_PLANE)
	parent.overlays += child

	var/mutable_appearance/copy_from_ma = new()
	copy_from_ma.appearance = parent
	var/c1 = copy_from_ma.overlays[1]
	var/s1 = "[length(copy_from_ma.overlays)]|[c1 == child]|[c1 == child.appearance]|[istype(c1, /mutable_appearance)]"
	copy_from_ma.overlays -= child.appearance
	var/r1 = length(copy_from_ma.overlays)

	var/mutable_appearance/copy_from_app = new()
	copy_from_app.appearance = parent.appearance
	var/c2 = copy_from_app.overlays[1]
	var/s2 = "[length(copy_from_app.overlays)]|[c2 == child]|[c2 == child.appearance]|[istype(c2, /mutable_appearance)]"
	copy_from_app.overlays -= child.appearance
	var/r2 = length(copy_from_app.overlays)

	// Also check if mutating parent.overlays after copy affects copy_from_ma
	var/mutable_appearance/copy2 = new()
	copy2.appearance = parent
	parent.overlays += mk_ma('probe.dmi', "extra")
	var/indep = "[length(parent.overlays)]/[length(copy2.overlays)]"
	return "[s1]|r1=[r1]|[s2]|r2=[r2]|indep=[indep]"

// T13: Atom and image overlays/underlays removal via -= X, -= X.appearance, -= list(...), Remove, RemoveAll.
/proc/t13()
	var/obj/carrier/o = new()
	var/mutable_appearance/m = mk_ma('probe.dmi', "m1", -5, TEST_EMISSIVE_PLANE)
	o.overlays += m
	o.overlays -= m.appearance
	var/a1 = length(o.overlays)
	o.overlays += m
	o.overlays -= m
	var/a2 = length(o.overlays)
	o.overlays += m
	o.overlays -= list(m)
	var/a3 = length(o.overlays)
	o.overlays += m
	o.overlays -= list(m.appearance)
	var/a4 = length(o.overlays)
	o.overlays += m
	var/r1 = o.overlays.Remove(m)
	var/a5 = length(o.overlays)
	o.overlays += m
	var/r2 = o.overlays.Remove(m.appearance)
	var/a6 = length(o.overlays)

	// Underlays
	o.underlays += m
	o.underlays -= m.appearance
	var/u1 = length(o.underlays)
	o.underlays += m
	o.underlays -= m
	var/u2 = length(o.underlays)
	o.underlays += m
	var/ur1 = o.underlays.Remove(m)
	var/u3 = length(o.underlays)

	// Image overlays & underlays
	var/image/img = image('probe.dmi', null, "base")
	img.overlays += m
	img.overlays -= m.appearance
	var/i1 = length(img.overlays)
	img.overlays += m
	img.overlays -= m
	var/i2 = length(img.overlays)
	img.underlays += m
	img.underlays -= m.appearance
	var/i3 = length(img.underlays)
	return "ov=[a1],[a2],[a3],[a4],[a5]([r1]),[a6]([r2])|ul=[u1],[u2],[u3]([ur1])|img=[i1],[i2],[i3]"

// T14: Removal by an appearance modified AFTER adding must NOT remove it; restoring it MUST remove it.
/proc/t14()
	var/obj/carrier/o = new()
	var/mutable_appearance/m = mk_ma('probe.dmi', "m1", -5, 0)
	o.overlays += m
	o.underlays += m
	m.plane = -25
	o.overlays -= m
	o.overlays -= m.appearance
	o.underlays -= m
	o.underlays -= m.appearance
	var/after_plane = "[length(o.overlays)]/[length(o.underlays)]"
	m.plane = 0
	m.color = "#ff0000"
	o.overlays -= m
	var/after_color = "[length(o.overlays)]"
	m.color = null
	m.alpha = 128
	o.overlays.Remove(m)
	var/after_alpha = "[length(o.overlays)]"
	m.alpha = 255
	var/removed_ov = o.overlays.Remove(m)
	o.underlays -= m
	var/after_restore = "[length(o.overlays)]([removed_ov])/[length(o.underlays)]"

	// Nested child mutated after parent added to atom.overlays
	var/mutable_appearance/p = mk_ma('probe.dmi', "p", -5, 0)
	var/mutable_appearance/ch = mk_ma('probe.dmi', "ch", -5, -2)
	p.overlays += ch
	o.overlays += p
	ch.plane = -27
	o.overlays -= p
	var/after_child_mod = length(o.overlays)
	ch.plane = -2
	o.overlays -= p
	var/after_child_restore = length(o.overlays)
	return "pl=[after_plane]|col=[after_color]|alp=[after_alpha]|res=[after_restore]|ch=[after_child_mod]/[after_child_restore]"

// T15: Copies made with `copy.appearance = item` for MA, /image, /obj, and static APPEARANCE.
// Checks field preservation, appearance equality, and cross-removal on atom.overlays/underlays.
/proc/t15()
	var/list/out = list()

	// 1. Source is /mutable_appearance
	var/obj/carrier/o1 = new()
	var/mutable_appearance/ma = mk_ma('probe.dmi', "s_ma", -5, -2, KEEP_TOGETHER)
	ma.overlays += mk_ma('probe.dmi', "ch_ma", FLOAT_LAYER, -2)
	o1.overlays += ma
	var/mutable_appearance/c1 = new()
	c1.appearance = ma
	var/eq1 = (c1.appearance == ma.appearance)
	o1.overlays -= c1
	out += "ma:[eq1]:[length(o1.overlays)]"

	// 2. Source is /image (with default visible bit and mouse_drop_pointer)
	var/obj/carrier/o2 = new()
	var/image/im = image('probe.dmi', null, "s_img", -5)
	im.overlays += mk_ma('probe.dmi', "ch_img", FLOAT_LAYER, -2)
	o2.overlays += im
	var/mutable_appearance/c2 = new()
	c2.appearance = im
	var/eq2 = (c2.appearance == im.appearance)
	o2.overlays -= c2
	var/l2_a = length(o2.overlays)
	o2.overlays -= c2.appearance
	var/l2_b = length(o2.overlays)
	out += "img:[eq2]:[l2_a]/[l2_b]:mdp=[c2.mouse_drop_pointer]:pl=[c2.plane]:dir=[c2.dir]"

	// 3. Source is /image with explicit dir
	var/obj/carrier/o3 = new()
	var/image/imdir = image('probe.dmi', null, "s_dir", -5, EAST)
	o3.overlays += imdir
	var/mutable_appearance/c3 = new()
	c3.appearance = imdir
	var/eq3 = (c3.appearance == imdir.appearance)
	o3.overlays -= c3
	out += "imgdir:[eq3]:[length(o3.overlays)]:dir=[c3.dir]"

	// 4. Source is static APPEARANCE read from o.overlays[1] (from an /image)
	var/obj/carrier/o4 = new()
	o4.overlays += im
	var/app4 = o4.overlays[1]
	var/mutable_appearance/c4 = new()
	c4.appearance = app4
	var/eq4 = (c4.appearance == app4)
	o4.overlays -= c4
	out += "app_img:[eq4]:[length(o4.overlays)]:mdp=[c4.mouse_drop_pointer]:pl=[c4.plane]:dir=[c4.dir]"

	// 5. Source is static APPEARANCE from /image with explicit dir
	var/obj/carrier/o5 = new()
	o5.overlays += imdir
	var/app5 = o5.overlays[1]
	var/mutable_appearance/c5 = new()
	c5.appearance = app5
	var/eq5 = (c5.appearance == app5)
	o5.overlays -= c5
	out += "app_dir:[eq5]:[length(o5.overlays)]:dir=[c5.dir]"

	// 6. Source is /obj/sample (atom with dir=4, layer=5)
	var/obj/carrier/o6 = new()
	var/obj/sample/smp = new()
	o6.overlays += smp
	var/mutable_appearance/c6 = new()
	c6.appearance = smp
	var/eq6 = (c6.appearance == smp.appearance)
	o6.overlays -= c6
	out += "obj:[eq6]:[length(o6.overlays)]:dir=[c6.dir]"

	// 7. Source is /mutable_appearance constructed from /icon (`new /mutable_appearance(I)`)
	var/obj/carrier/o7 = new()
	var/icon/I = icon('probe.dmi', "nothing")
	var/mutable_appearance/mic = new(I)
	mic.icon_state = "nothing"
	mic.plane = FLOAT_PLANE
	o7.overlays += mic
	var/mutable_appearance/c7 = new()
	c7.appearance = mic
	var/eq7 = (c7.appearance == mic.appearance)
	o7.overlays -= c7
	var/l7_a = length(o7.overlays)
	o7.overlays += mic
	var/app7 = o7.overlays[1]
	var/mutable_appearance/c7b = new()
	c7b.appearance = app7
	var/eq7b = (c7b.appearance == app7)
	o7.overlays -= c7b
	out += "iconma:[eq7]:[l7_a]|iconapp:[eq7b]:[length(o7.overlays)]"

	return jointext(out, "|")

// T16: Target of `target.appearance = src` when target is /obj or /image vs /mutable_appearance,
// checking dir/density/screen_loc/verbs copying rules.
/proc/t16()
	var/mutable_appearance/ma = new()
	ma.icon_state = "s"
	ma.dir = WEST
	ma.density = 1
	ma.screen_loc = "1,1"

	var/obj/carrier/o_from_ma = new()
	o_from_ma.dir = NORTH
	o_from_ma.density = 0
	o_from_ma.appearance = ma

	var/obj/carrier/o_from_app = new()
	o_from_app.dir = NORTH
	o_from_app.density = 0
	o_from_app.appearance = ma.appearance

	var/mutable_appearance/ma_from_app = new()
	ma_from_app.dir = NORTH
	ma_from_app.density = 0
	ma_from_app.appearance = ma.appearance

	var/mutable_appearance/ma_from_obj = new()
	ma_from_obj.dir = NORTH
	ma_from_obj.density = 0
	var/obj/sample/smp = new()
	smp.density = 1
	smp.screen_loc = "2,2"
	ma_from_obj.appearance = smp

	var/mutable_appearance/ma_ctor_app = new(ma.appearance)

	return "oma=[o_from_ma.dir]/[o_from_ma.density]/[o_from_ma.screen_loc]|oapp=[o_from_app.dir]/[o_from_app.density]/[o_from_app.screen_loc]|maapp=[ma_from_app.dir]/[ma_from_app.density]/[ma_from_app.screen_loc]|maobj=[ma_from_obj.dir]/[ma_from_obj.density]/[ma_from_obj.screen_loc]|ctor=[ma_ctor_app.dir]/[ma_ctor_app.density]/[ma_ctor_app.screen_loc]"

// T17: Removal of one of several identical entries (how many go, which one goes),
// overlays -= list, overlays.Remove(), overlays.RemoveAll(), and underlays equivalents.
/proc/t17()
	var/obj/carrier/o = new()
	var/mutable_appearance/a = mk_ma('probe.dmi', "a")
	var/mutable_appearance/b = mk_ma('probe.dmi', "b")
	o.overlays += list(a, b, a, a)
	o.overlays -= a
	var/s1 = "[length(o.overlays)]:[plane_summary(o.overlays)]"
	o.overlays -= list(a, a)
	var/s2 = "[length(o.overlays)]:[plane_summary(o.overlays)]"

	o.overlays = list(a, b, a, b, a)
	var/r1 = o.overlays.Remove(a)
	var/s3 = "[r1]:[length(o.overlays)]:[plane_summary(o.overlays)]"
	var/r2 = o.overlays.Remove(a, b)
	var/s4 = "[r2]:[length(o.overlays)]:[plane_summary(o.overlays)]"

	o.overlays = list(a, b, a, a)
	var/ra = o.overlays.RemoveAll(a)
	var/s5 = "[ra]:[length(o.overlays)]:[plane_summary(o.overlays)]"

	// Underlays
	o.underlays = list(a, b, a, a)
	o.underlays -= a
	var/u1 = "[length(o.underlays)]:[plane_summary(o.underlays)]"
	var/ur = o.underlays.Remove(a)
	var/u2 = "[ur]:[length(o.underlays)]:[plane_summary(o.underlays)]"
	var/ura = o.underlays.RemoveAll(a)
	var/u3 = "[ura]:[length(o.underlays)]:[plane_summary(o.underlays)]"

	return "s1=[s1]|s2=[s2]|s3=[s3]|s4=[s4]|s5=[s5]|u1=[u1]|u2=[u2]|u3=[u3]"

// T18: `in`, `Find`, and `==` on overlays, underlays, image.overlays, ma.overlays, and plain Copy().
/proc/t18()
	var/obj/carrier/o = new()
	var/mutable_appearance/ma = mk_ma('probe.dmi', "ma")
	var/image/im = image('probe.dmi', null, "im")
	o.overlays += list(ma, im, "txt", /obj/sample)
	o.underlays += list(ma, im, "txt", /obj/sample)
	var/list/plain = o.overlays.Copy()
	var/ov1 = o.overlays[1]
	var/ov2 = o.overlays[2]

	var/in_ov = "[ma in o.overlays],[ma.appearance in o.overlays],[im in o.overlays],[im.appearance in o.overlays],["txt" in o.overlays],[/obj/sample in o.overlays],[ov1 in o.overlays]"
	var/in_ul = "[ma in o.underlays],[ma.appearance in o.underlays],[im in o.underlays],[im.appearance in o.underlays],["txt" in o.underlays],[/obj/sample in o.underlays]"
	var/in_pl = "[ma in plain],[ma.appearance in plain],[ov1 in plain]"
	var/find_ov = "[o.overlays.Find(ma)],[o.overlays.Find(ma.appearance)],[o.overlays.Find(im)],[o.overlays.Find(im.appearance)],[o.overlays.Find("txt")],[o.overlays.Find(/obj/sample)],[o.overlays.Find(ov1)]"
	var/find_ul = "[o.underlays.Find(ma)],[o.underlays.Find(ma.appearance)],[o.underlays.Find(ov1)]"
	var/eq = "[ov1 == ma],[ov1 == ma.appearance],[ov2 == im],[ov2 == im.appearance],[ma == ma.appearance],[ov1 ~= ma],[ov1 ~= ma.appearance]"

	// Also check ma.overlays (mutable_appearance's own overlays list)
	var/mutable_appearance/holder = new()
	holder.overlays += ma
	var/in_ma = "[ma in holder.overlays],[ma.appearance in holder.overlays],[holder.overlays.Find(ma)],[holder.overlays.Find(ma.appearance)]"

	return "inov=[in_ov]|inul=[in_ul]|inpl=[in_pl]|fov=[find_ov]|ful=[find_ul]|eq=[eq]|inma=[in_ma]"

// T19: Dir-modified MA / image / obj in overlays and underlays: -=, Remove, RemoveAll, in, Find.
/proc/t19()
	var/obj/carrier/o = new()
	var/mutable_appearance/m = mk_ma('probe.dmi', "d")
	m.dir = EAST
	o.overlays += m
	o.underlays += m
	var/s_in = "[m in o.overlays],[m.appearance in o.overlays],[m in o.underlays],[m.appearance in o.underlays]"
	var/s_find = "[o.overlays.Find(m)],[o.overlays.Find(m.appearance)],[o.underlays.Find(m)],[o.underlays.Find(m.appearance)]"
	o.overlays -= m.appearance
	o.underlays -= m.appearance
	var/after_app = "[length(o.overlays)]/[length(o.underlays)]"
	o.overlays -= m
	o.underlays -= m
	var/after_m = "[length(o.overlays)]/[length(o.underlays)]"

	// RemoveAll with dir-modified MA
	o.overlays += list(m, m)
	var/ra_m = o.overlays.RemoveAll(m)
	o.overlays += list(m, m)
	var/ra_app = o.overlays.RemoveAll(m.appearance)
	var/after_ra = "[ra_m]/[ra_app]/[length(o.overlays)]"
	return "in=[s_in]|find=[s_find]|app=[after_app]|m=[after_m]|ra=[after_ra]"

// T20: Assoc list keying with static APPEARANCE vs mutable_appearance (as in build_planeed_apperance_queue).
/proc/t20()
	var/mutable_appearance/m1 = mk_ma('probe.dmi', "k1", -5, -2)
	var/mutable_appearance/m2 = mk_ma('probe.dmi', "k2", -5, -2)
	var/a1 = m1.appearance
	var/a2 = m2.appearance
	var/list/map = list()
	map[m1] = 10
	map[m2] = 20
	map[a1] = 30
	map[a2] = 40
	var/a1_again = m1.appearance
	return "[map[m1]]|[map[m2]]|[map[a1]]|[map[a2]]|[map[a1_again]]|[length(map)]"

// T21: Cross-nested equality: parent1 has raw MA child, parent2 has static appearance child.
/proc/t21()
	var/mutable_appearance/ch = mk_ma('probe.dmi', "ch", -5, -2)
	var/mutable_appearance/p1 = mk_ma('probe.dmi', "p", -5, FLOAT_PLANE)
	p1.overlays += ch
	var/mutable_appearance/p2 = mk_ma('probe.dmi', "p", -5, FLOAT_PLANE)
	p2.overlays += ch.appearance
	var/obj/carrier/o = new()
	o.overlays += p1
	var/eq = (p1.appearance == p2.appearance)
	o.overlays -= p2
	var/l1 = length(o.overlays)
	o.overlays += p2
	o.overlays -= p1
	var/l2 = length(o.overlays)
	return "[eq]|[l1]|[l2]"

// T22: mutable_appearance.overlays -= X when X is modified after being added (by identity vs by appearance).
/proc/t22()
	var/mutable_appearance/parent = mk_ma('probe.dmi', "p")
	var/mutable_appearance/child = mk_ma('probe.dmi', "c", -5, -2)
	parent.overlays += child
	child.plane = -27
	parent.overlays -= child.appearance
	var/l1 = length(parent.overlays)
	parent.overlays -= child
	var/l2 = length(parent.overlays)
	// Same when child.appearance was added first
	var/mutable_appearance/child2 = mk_ma('probe.dmi', "c2", -5, -2)
	parent.overlays += child2.appearance
	child2.plane = -27
	parent.overlays -= child2.appearance
	var/l3 = length(parent.overlays)
	child2.plane = -2
	parent.overlays -= child2.appearance
	var/l4 = length(parent.overlays)
	return "[l1]/[l2]/[l3]/[l4]"

// T23: Pin down EXACTLY when a mutable_appearance's overlays/underlays convert in place.
// Tests: (A) reading p.appearance, (B) o.overlays += p, (C) n.appearance = p, (D) new /mutable_appearance(p),
// (E) same for underlays, (F) aliased list reference `saved = p.overlays`, (G) 2-level nesting depth.
/proc/t23()
	var/list/out = list()

	// A: reading p.appearance
	var/mutable_appearance/pa = mk_ma('probe.dmi', "pa")
	var/mutable_appearance/ca = mk_ma('probe.dmi', "ca")
	pa.overlays += ca
	var/a_before = "[pa.overlays[1] == ca]/[pa.overlays[1] == ca.appearance]"
	var/snap_a = pa.appearance
	var/a_after = "[pa.overlays[1] == ca]/[pa.overlays[1] == ca.appearance]/[isnull(snap_a)]"
	pa.overlays -= ca.appearance
	out += "A:[a_before]->[a_after]:sub=[length(pa.overlays)]"

	// B: o.overlays += p
	var/obj/carrier/ob = new()
	var/mutable_appearance/pb = mk_ma('probe.dmi', "pb")
	var/mutable_appearance/cb = mk_ma('probe.dmi', "cb")
	pb.overlays += cb
	ob.overlays += pb
	var/b_after = "[pb.overlays[1] == cb]/[pb.overlays[1] == cb.appearance]"
	pb.overlays -= cb.appearance
	out += "B:[b_after]:sub=[length(pb.overlays)]"

	// C: n.appearance = p
	var/mutable_appearance/pc = mk_ma('probe.dmi', "pc")
	var/mutable_appearance/cc = mk_ma('probe.dmi', "cc")
	pc.overlays += cc
	var/mutable_appearance/nc = new()
	nc.appearance = pc
	out += "C:p=[pc.overlays[1] == cc]/[pc.overlays[1] == cc.appearance],n=[nc.overlays[1] == cc]/[nc.overlays[1] == cc.appearance]"

	// D: new /mutable_appearance(p)
	var/mutable_appearance/pd = mk_ma('probe.dmi', "pd")
	var/mutable_appearance/cd = mk_ma('probe.dmi', "cd")
	pd.overlays += cd
	var/mutable_appearance/nd = new(pd)
	out += "D:p=[pd.overlays[1] == cd]/[pd.overlays[1] == cd.appearance],n=[nd.overlays[1] == cd]/[nd.overlays[1] == cd.appearance]"

	// E: underlays on mutable_appearance after reading p.appearance
	var/mutable_appearance/pe = mk_ma('probe.dmi', "pe")
	var/mutable_appearance/ce = mk_ma('probe.dmi', "ce")
	pe.underlays += ce
	var/snap_e = pe.appearance
	var/e_after = "[pe.underlays[1] == ce]/[pe.underlays[1] == ce.appearance]/[isnull(snap_e)]"
	pe.underlays -= ce.appearance
	out += "E:[e_after]:sub=[length(pe.underlays)]"

	// F: saved list reference before p.appearance is read
	var/mutable_appearance/pf = mk_ma('probe.dmi', "pf")
	var/mutable_appearance/cf = mk_ma('probe.dmi', "cf")
	pf.overlays += cf
	var/list/saved = pf.overlays
	var/snap_f = pf.appearance
	out += "F:same=[saved == pf.overlays]:saved=[saved[1] == cf]/[saved[1] == cf.appearance]:pf=[pf.overlays[1] == cf]/[pf.overlays[1] == cf.appearance]:[isnull(snap_f)]"

	// G: 2-level nesting (top -> mid -> leaf) after reading top.appearance
	var/mutable_appearance/ptop = mk_ma('probe.dmi', "top")
	var/mutable_appearance/pmid = mk_ma('probe.dmi', "mid")
	var/mutable_appearance/pleaf = mk_ma('probe.dmi', "leaf")
	pmid.overlays += pleaf
	ptop.overlays += pmid
	var/snap_g = ptop.appearance
	var/top1 = ptop.overlays[1]
	var/mid1 = pmid.overlays[1]
	out += "G:top1=[top1 == pmid]/[top1 == pmid.appearance]:mid1=[mid1 == pleaf]/[mid1 == pleaf.appearance]:[isnull(snap_g)]"

	// H: raw string / path inside p.overlays after reading p.appearance
	var/mutable_appearance/ph = mk_ma('probe.dmi', "ph")
	ph.overlays += "raw_state"
	ph.overlays += /obj/sample
	var/h_before = "[istext(ph.overlays[1])]/[ispath(ph.overlays[2])]"
	var/snap_h = ph.appearance
	var/h_after = "[istext(ph.overlays[1])]/[ispath(ph.overlays[2])]/[ph.overlays[1]:icon_state]/[ph.overlays[2]:icon_state]/[isnull(snap_h)]"
	out += "H:[h_before]->[h_after]"

	return jointext(out, "|")

// T24: T3 extended to inspect grandchild planes across 4 level changes!
/proc/t24()
	var/obj/carrier/mob = new()
	var/mutable_appearance/draw_target = mk_ma('probe.dmi', "mod_helmet", -15, FLOAT_PLANE)
	var/mutable_appearance/em = mk_ma('probe.dmi', "mod_helmet", FLOAT_LAYER, TEST_EMISSIVE_PLANE, RESET_COLOR)
	draw_target.overlays += em
	var/mutable_appearance/standing = mk_ma(null, "", -15, FLOAT_PLANE, KEEP_TOGETHER)
	standing.overlays += draw_target
	var/mutable_appearance/sep = mk_ma('probe.dmi', "mod_visor", -15, TEST_EMISSIVE_PLANE)
	standing.overlays += sep
	var/list/group = list(standing)
	mob.tg_add_overlay(group)
	var/list/log = list()
	for(var/off in list(1, 2, 1, 0))
		group = mob.tg_update_planes(group, off)
		var/mutable_appearance/top = group[1]
		var/list/parts = list()
		for(var/ch in top.overlays)
			var/gc_pl = "none"
			if(length(ch:overlays))
				var/gc = ch:overlays[1]
				gc_pl = "[gc:plane]"
			parts += "[ch:icon_state]([ch:plane],[length(ch:overlays)],gc=[gc_pl])"
		log += "[length(mob.overlays)]:[jointext(parts, ";")]"
	return jointext(log, "|")

// T25: Full 3x4 matrix of target.appearance = source for (obj, image, ma) x (obj, image, ma, app),
// checking dir, density, screen_loc, visible-via-equality, and mouse_drop_pointer.
/proc/t25()
	var/obj/sample/s_obj = new()
	s_obj.density = 1
	s_obj.screen_loc = "1,1"
	var/image/s_img = image('probe.dmi', null, "img", -5, EAST)
	s_img.density = 1
	var/mutable_appearance/s_ma = mk_ma('probe.dmi', "ma", -5, -2)
	s_ma.dir = WEST
	s_ma.density = 1
	s_ma.screen_loc = "3,3"
	var/s_app = s_img.appearance

	var/list/out = list()
	var/list/sources = list("obj" = s_obj, "img" = s_img, "ma" = s_ma, "app" = s_app)
	for(var/sname in sources)
		var/src_val = sources[sname]
		var/obj/carrier/tobj = new()
		tobj.dir = NORTH
		tobj.density = 0
		tobj.screen_loc = "9,9"
		tobj.appearance = src_val

		var/image/timg = image(null, null, "init", -1, NORTH)
		timg.density = 0
		timg.appearance = src_val

		var/mutable_appearance/tma = new()
		tma.dir = NORTH
		tma.density = 0
		tma.screen_loc = "9,9"
		tma.appearance = src_val

		var/src_app = (sname == "app") ? src_val : src_val:appearance
		out += "[sname]:o=[tobj.dir]/[tobj.density]/[tobj.screen_loc]/[tobj.appearance == src_app],i=[timg.dir]/[timg.density]/[timg.screen_loc]/[timg.appearance == src_app],m=[tma.dir]/[tma.density]/[tma.screen_loc]/[tma.appearance == src_app]"
	return jointext(out, "|")

// T26: overlays.Remove / underlays.Remove return values across types, missing items, lists, multi-args.
/proc/t26()
	var/obj/carrier/o = new()
	var/mutable_appearance/ma = mk_ma('probe.dmi', "a")
	o.overlays += list("s", "s", ma, ma, /obj/sample)
	var/r_txt = o.overlays.Remove("s")
	var/r_ma = o.overlays.Remove(ma)
	var/r_app = o.overlays.Remove(ma.appearance)
	var/r_path = o.overlays.Remove(/obj/sample)
	var/r_miss = o.overlays.Remove("missing")
	var/r_list = o.overlays.Remove(list("s"))
	// Also test plain list Remove return value for contrast, and overlays.Add/Insert return values
	var/list/plain = list("x", "y")
	var/r_plain_hit = plain.Remove("x")
	var/r_plain_miss = plain.Remove("z")
	var/r_add = o.overlays.Add("k")
	var/r_ins = o.overlays.Insert(1, "j")
	var/r_ul_hit = o.underlays.Add("u")
	var/r_ul_rem = o.underlays.Remove("u")
	var/r_ul_miss = o.underlays.Remove("u")
	return "rem=[r_txt],[r_ma],[r_app],[r_path],[r_miss],[r_list]|len=[length(o.overlays)]|pl=[r_plain_hit],[r_plain_miss]|add=[isnull(r_add)]|ins=[r_ins]|ul=[isnull(r_ul_hit)],[r_ul_rem],[r_ul_miss]"

// T27: Compound += / -= / |= on static appearance scalar vars vs list vars (does a:plane += 1 error?).
/obj/carrier/proc/compound_static_plane(a)
	plane = 7
	a:plane += 1
	return "[plane]|[a:plane]"

/proc/t27()
	var/obj/carrier/o = new()
	var/mutable_appearance/p = mk_ma('probe.dmi', "p", -5, 3)
	return o.compound_static_plane(p.appearance)

// T28: Compound |= on static appearance overlays inside an atom proc.
/obj/carrier/proc/bitor_static_overlays(a)
	overlays += "own1"
	a:overlays |= "inj"
	return "[length(overlays)]|[length(a:overlays)]"

/proc/t28()
	var/obj/carrier/o = new()
	var/mutable_appearance/p = mk_ma('probe.dmi', "p")
	p.overlays += "c"
	return o.bitor_static_overlays(p.appearance)

// T29: Method calls on a:overlays (static appearance) inside an atom proc: Add, Remove, Cut.
/obj/carrier/proc/methods_static_overlays(a)
	overlays += "own1"
	a:overlays.Add("x")
	a:overlays.Remove("c")
	a:overlays.Cut()
	return "[length(overlays)]|[length(a:overlays)]"

/proc/t29()
	var/obj/carrier/o = new()
	var/mutable_appearance/p = mk_ma('probe.dmi', "p")
	p.overlays += "c"
	return o.methods_static_overlays(p.appearance)

// T30: Built-in vars on /mutable_appearance and /image: density, screen_loc, verbs, dir, loc, override.
/proc/t30()
	var/mutable_appearance/m = new()
	var/before = "[m.density]|[isnull(m.screen_loc)]|[m.dir]|[m.override]|[length(m.verbs)]"
	m.density = 1
	m.screen_loc = "1,1"
	var/after = "[m.density]|[m.screen_loc]|[m.dir]|[m.override]"
	var/a = m.appearance
	return "[before]|[after]|[a:density]|[a:screen_loc]|[a:dir]"

// T31: mutable_appearance.overlays after compiling via p.appearance, then adding a NEW raw MA,
// then removing the old one by .appearance and the new one by raw MA vs .appearance.
/proc/t31()
	var/mutable_appearance/p = mk_ma('probe.dmi', "p")
	var/mutable_appearance/c1 = mk_ma('probe.dmi', "c1")
	var/mutable_appearance/c2 = mk_ma('probe.dmi', "c2")
	p.overlays += c1
	var/snap1 = p.appearance
	p.overlays += c2
	var/mid = "[length(p.overlays)]|[p.overlays[1] == c1.appearance]|[p.overlays[2] == c2]|[p.overlays[2] == c2.appearance]|[isnull(snap1)]"
	p.overlays -= c2.appearance
	var/after_sub_c2_app = length(p.overlays)
	p.overlays -= c1.appearance
	var/after_sub_c1_app = length(p.overlays)
	p.overlays -= c2
	var/after_sub_c2_raw = length(p.overlays)
	return "[mid]|lens=[after_sub_c2_app]/[after_sub_c1_app]/[after_sub_c2_raw]"

// T32: Isolate why T25 had dir=0 on tma/timg when copying s_img (check s_img.dir before/after density/screen_loc,
// and check copying into fresh vs dir-set tma/timg/tobj).
/proc/t32()
	var/image/i1 = image('probe.dmi', null, "img", -5, EAST)
	var/d1 = i1.dir
	var/d1a = i1.appearance:dir
	i1.density = 1
	var/d2 = i1.dir
	var/d2a = i1.appearance:dir
	var/mutable_appearance/m_fresh = new()
	m_fresh.appearance = i1
	var/mutable_appearance/m_dirty = new()
	m_dirty.dir = NORTH
	m_dirty.appearance = i1
	var/image/i_plain = image('probe.dmi', null, "img2", -5)
	var/mutable_appearance/m_from_plain = new()
	m_from_plain.appearance = i_plain
	var/mutable_appearance/m_from_plain_dirty = new()
	m_from_plain_dirty.dir = NORTH
	m_from_plain_dirty.appearance = i_plain
	// Check image() without loc/dir vs with dir, and check timg.appearance = s_obj / s_img / s_app
	var/image/i_nodir = image('probe.dmi', "img3")
	var/image/i_explicit = image('probe.dmi', null, "img4", -5, WEST)
	var/obj/carrier/o = new()
	o.overlays += i_explicit
	var/app_exp = o.overlays[1]
	var/mutable_appearance/m_from_ov = new()
	m_from_ov.appearance = app_exp
	return "d=[d1]/[d1a]/[d2]/[d2a]|mf=[m_fresh.dir]|md=[m_dirty.dir]|mp=[m_from_plain.dir]|mpd=[m_from_plain_dirty.dir]|in=[i_nodir.dir]|ie=[i_explicit.dir]/[app_exp:dir]/[m_from_ov.dir]"

// T33: Check target.appearance = source when target is /obj and source is /mutable_appearance (visible bit & equality),
// and when target is /image and source is /obj / /image / /mutable_appearance / APPEARANCE (dir/density/screen_loc/verbs/visible).
/proc/t33()
	var/mutable_appearance/ma = mk_ma('probe.dmi', "s", -5, -2)
	var/obj/carrier/o1 = new()
	o1.appearance = ma
	var/obj/carrier/o2 = new()
	o2.appearance = ma.appearance
	var/image/im = image('probe.dmi', null, "s", -5)
	im.plane = -2
	var/obj/carrier/o3 = new()
	o3.appearance = im
	var/mutable_appearance/ma_from_o1 = new()
	ma_from_o1.appearance = o1
	var/mutable_appearance/ma_from_o2 = new()
	ma_from_o2.appearance = o2
	// Check icon-constructed MA (visible bit) assigned to /obj and /mutable_appearance
	var/icon/I = icon('probe.dmi', "nothing")
	var/mutable_appearance/m_vis = new(I)
	m_vis.icon_state = "nothing"
	m_vis.plane = -2
	var/mutable_appearance/m_novis = new()
	m_novis.icon = I
	m_novis.icon_state = "nothing"
	m_novis.plane = -2
	var/obj/carrier/ov1 = new()
	ov1.appearance = m_vis
	var/obj/carrier/ov2 = new()
	ov2.appearance = m_novis
	return "o1==ma:[o1.appearance == ma.appearance]|o2==ma:[o2.appearance == ma.appearance]|o3==im:[o3.appearance == im.appearance]|mo1==o1:[ma_from_o1.appearance == o1.appearance]|mo2==o2:[ma_from_o2.appearance == o2.appearance]|vis:[m_vis.appearance == m_novis.appearance],[ov1.appearance == m_vis.appearance],[ov2.appearance == m_novis.appearance],[ov1.appearance == ov2.appearance]"

// T34: /image.appearance = source copies screen_loc while keeping dir and density (unless source is MA).
/proc/t34()
	var/image/i2 = image('probe.dmi', null, "img", -5, EAST)
	var/obj/sample/s_obj = new()
	s_obj.density = 1
	s_obj.screen_loc = "1,1"
	var/image/timg1 = image(null, null, "init", -1, NORTH)
	timg1.appearance = s_obj
	var/image/timg2 = image(null, null, "init", -1, NORTH)
	timg2.appearance = i2
	var/image/timg3 = image(null, null, "init", -1, NORTH)
	timg3.appearance = i2.appearance
	var/image/timg4 = image(null, null, "init", -1)
	timg4.appearance = s_obj
	var/mutable_appearance/tma2 = new()
	tma2.dir = NORTH
	tma2.appearance = i2
	return "timg1=[timg1.dir]/[timg1.density]/[timg1.screen_loc]|timg2=[timg2.dir]|timg3=[timg3.dir]|timg4=[timg4.dir]|tma2=[tma2.dir]"

// T35: Self-referential mutable_appearance overlays after compiling into an appearance.
/proc/t35()
	var/mutable_appearance/m = mk_ma('probe.dmi', "self")
	m.overlays += m
	var/obj/carrier/o = new()
	o.overlays += m
	return "[length(o.overlays)]|[length(o.overlays[1]:overlays)]|[length(m.overlays)]"



