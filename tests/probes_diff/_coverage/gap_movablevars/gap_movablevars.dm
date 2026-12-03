/area/gap_mv_a
/turf/gap_mv_floor
	density = 0

/obj/gap_mv_box
	density = 0

/obj/gap_mv_big
	bound_width = 64
	bound_height = 32

// @cov ref:/atom/movable/var/locs ref:/atom/movable/var/bound_width ref:/atom/movable/var/bound_height
// @note multi-tile movable missing from extra overlapped turf.contents
/proc/t1()
	var/obj/gap_mv_big/big = new(locate(2, 2, 1))
	var/turf/t32 = locate(3, 2, 1)
	return "in_extra=[big in t32.contents]"

// @cov ref:/atom/movable/var/step_x ref:/atom/movable/var/step_y ref:/atom/movable/var/step_size
// @note pixel Move(loc, dir, step_x, step_y) and step_size ignored by tile-only movement
/proc/t2()
	var/obj/gap_mv_box/a = new(locate(2, 2, 1))
	a.Move(locate(2, 2, 1), EAST, 8, 4)
	var/after_m = "[a.step_x],[a.step_y]"
	a.step_size = 16
	step(a, EAST)
	var/after_step = "[a.x],[a.y],[a.step_x],[a.step_y]"
	return "mv=[after_m]|st=[after_step]"
