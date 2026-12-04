/area/cov_av_a
	name = "Area A"

/area/cov_av_b
	name = "Area B"

/turf/cov_av_floor
	name = "floor"
	density = 0

/turf/cov_av_wall
	name = "wall"
	density = 1

/obj/cov_av_item
	name = "box"
	desc = "plain box"
	density = 0
	alpha = 200
	color = "#ff0000"
	mouse_drop_zone = 0

/mob/cov_av_mob
	name = "hero"
	gender = MALE
	density = 1

// @cov ref:/atom/var/desc ref:/atom/var/density ref:/atom/var/override ref:/atom/var/mouse_drop_zone
/proc/t1()
	var/obj/cov_av_item/o = new(locate(1, 1, 1))
	var/d1 = o.desc
	o.desc = 123
	o.density = 5
	o.override = 3
	o.mouse_drop_zone = 7
	return "[d1]|[o.desc]|[o.density]|[o.override]|[o.mouse_drop_zone]"

// @cov ref:/atom/var/loc ref:/atom/var/x ref:/atom/var/y ref:/atom/var/z
/proc/t2()
	var/turf/t_a = locate(2, 3, 1)
	var/turf/t_b = locate(4, 2, 1)
	var/obj/cov_av_item/box = new(t_a)
	var/obj/cov_av_item/inner = new(box)
	var/r1 = "[box.loc == t_a]|[box.x],[box.y],[box.z]|[inner.x],[inner.y],[inner.z]"
	box.loc = t_b
	var/r2 = "[box.loc == t_b]|[box.x],[box.y],[box.z]|[inner.x],[inner.y],[inner.z]"
	box.loc = null
	var/r3 = "[isnull(box.loc)]|[box.x],[box.y],[box.z]"
	var/ro_err = 0
	try
		t_a.vars["x"] = 1
	catch(var/exception/e)
		ro_err = 1
	return "[r1]|[r2]|[r3]|ro=[ro_err]"

// @cov ref:/atom/var/contents
/proc/t3()
	var/turf/t = locate(1, 4, 1)
	var/obj/cov_av_item/a = new(t)
	var/obj/cov_av_item/b = new
	t.contents += b
	var/in1 = (b in t.contents) && (b.loc == t)
	t.contents -= a
	var/out1 = !(a in t.contents) && isnull(a.loc)
	return "[in1]|[out1]"

// @cov ref:/atom/var/gender
/proc/t4()
	var/mob/cov_av_mob/m = new(locate(1, 2, 1))
	m.gender = FEMALE
	var/g1 = m.gender
	m.gender = PLURAL
	var/g2 = m.gender
	var/bad = 0
	try
		m.gender = "invalid_gender"
	catch(var/exception/e)
		bad = 1
	var/art = "\a [m]"
	return "[g1]|[g2]|bad=[bad]|art=[art]"

// @cov ref:/atom/var/vis_contents ref:/atom/var/vis_locs
/proc/t5()
	var/obj/cov_av_item/p = new(locate(1, 5, 1))
	var/obj/cov_av_item/c = new
	p.vis_contents += c
	var/r1 = "[c in p.vis_contents]|[p in c.vis_locs]"
	var/cyc = 0
	try
		c.vis_contents += p
	catch(var/exception/e)
		cyc = 1
	p.vis_contents -= c
	var/r2 = "[!(c in p.vis_contents)]|[!(p in c.vis_locs)]"
	return "[r1]|cyc=[cyc]|[r2]"

// @cov ref:/atom/var/appearance
/proc/t6()
	var/obj/cov_av_item/a = new(locate(2, 5, 1))
	a.name = "red_box"
	a.alpha = 120
	var/obj/cov_av_item/b = new(locate(3, 5, 1))
	var/app = a.appearance
	var/imm = 0
	try
		app:alpha = 50
	catch(var/exception/e)
		imm = 1
	b.appearance = app
	return "[b.name]|[b.alpha]|imm=[imm]"

// @cov ref:/image/var/loc
/proc/t7()
	var/obj/cov_av_item/o1 = new(locate(1, 1, 1))
	var/obj/cov_av_item/o2 = new(locate(2, 1, 1))
	var/image/I = image(null, o1)
	var/r1 = (I.loc == o1)
	I.loc = o2
	var/r2 = (I.loc == o2)
	del(o2)
	var/r3 = isnull(I.loc)
	return "[r1]|[r2]|[r3]"

// @cov ref:/atom/var/appearance ref:/datum/var/vars
/proc/t8()
	var/obj/cov_av_item/a = new(locate(2, 5, 1))
	a.name = "via_vars"
	a.alpha = 111
	var/obj/cov_av_item/b = new(locate(3, 5, 1))
	var/app = a.vars["appearance"]
	b.vars["appearance"] = app
	return "nonnull=[!isnull(app)]|[b.name]|[b.alpha]"
