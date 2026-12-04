/area/cov_mv_a
/turf/cov_mv_floor
	density = 0

/obj/cov_mv_box
	density = 0

/obj/cov_mv_big
	bound_width = 64
	bound_height = 32
	bound_x = 0
	bound_y = 0

// @cov ref:/atom/movable/var/bound_width ref:/atom/movable/var/bound_height ref:/atom/movable/var/bound_x ref:/atom/movable/var/bound_y ref:/atom/movable/var/step_x ref:/atom/movable/var/step_y ref:/atom/movable/var/step_size
/proc/t1()
	var/obj/cov_mv_box/b = new(locate(2, 2, 1))
	return "[b.bound_width]|[b.bound_height]|[b.bound_x]|[b.bound_y]|[b.step_x]|[b.step_y]|[b.step_size]"

// @cov ref:/atom/movable/var/locs ref:/atom/movable/var/bound_width ref:/atom/movable/var/bound_height
/proc/t2()
	var/obj/cov_mv_big/big = new(locate(2, 2, 1))
	var/err = 0
	try
		big.vars["locs"] = list()
	catch(var/exception/e)
		err = 1
	var/turf/t22 = locate(2, 2, 1)
	var/turf/t32 = locate(3, 2, 1)
	var/h22 = (t22 in big.locs)
	var/h32 = (t32 in big.locs)
	return "len=[big.locs.len]|has22=[h22]|has32=[h32]|ro=[err]"

// @cov ref:/atom/movable/var/bound_width ref:/atom/movable/var/bound_height ref:/atom/movable/var/bound_x ref:/atom/movable/var/bound_y ref:/atom/movable/var/step_x ref:/atom/movable/var/step_y
/proc/t3()
	var/obj/cov_mv_box/a = new(locate(2, 2, 1))
	var/obj/cov_mv_box/b = new(locate(3, 2, 1))
	a.bound_width = 48
	a.step_x = 4
	var/list/hits = obounds(a)
	return "hit=[b in hits]|dist=[bounds_dist(a, b)]"

// @cov ref:/atom/movable/var/particles
/proc/t4()
	var/obj/cov_mv_box/a = new(locate(1, 1, 1))
	var/particles/p = new
	p.count = 50
	a.particles = p
	return "[istype(a.particles, /particles)]|[a.particles.count]"

/obj/cov_mv_span
	bound_width = 96
	bound_height = 64

// @cov ref:/atom/movable/var/locs ref:/atom/movable/var/bound_width ref:/atom/movable/var/bound_height
/proc/t5()
	var/turf/anchor = locate(1, 1, 1)
	var/turf/edge = locate(3, 2, 1)
	var/obj/cov_mv_span/b = new(anchor)
	var/created = (b in edge.contents)
	var/list/hits = bounds(edge)
	var/count = 0
	for(var/obj/cov_mv_span/hit in hits)
		if(hit == b)
			count++
	b.bound_width = 32
	var/shrunk = (b in edge.contents)
	b.bound_width = 96
	b.loc = locate(2, 3, 1)
	var/moved = (b in edge.contents)
	var/turf/other = locate(4, 4, 1)
	var/arrived = (b in other.contents)
	del(b)
	return "[created]|[count]|[shrunk]|[moved]|[arrived]|[length(other.contents)]"

// @cov ref:/atom/movable/var/step_x ref:/atom/movable/var/step_y ref:/atom/movable/var/step_size
/proc/t6()
	var/obj/cov_mv_box/a = new(locate(2, 2, 1))
	a.Move(locate(2, 2, 1), EAST, 8, 4)
	var/after_m = "[a.step_x],[a.step_y]"
	a.step_size = 16
	step(a, EAST)
	var/after_step = "[a.x],[a.y],[a.step_x],[a.step_y]"
	step(a, EAST)
	var/after_cross = "[a.x],[a.y],[a.step_x],[a.step_y]"
	return "mv=[after_m]|st=[after_step]|cr=[after_cross]"
