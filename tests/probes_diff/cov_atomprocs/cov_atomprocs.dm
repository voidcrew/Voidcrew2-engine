var/global/list/cov_ap_log = list()

/area/cov_ap_a
	name = "AA"
	Enter(O, OL)
		cov_ap_log += "A.Enter"
		return ..()
	Exit(O, NL)
		cov_ap_log += "A.Exit"
		return ..()
	Entered(O, OL)
		cov_ap_log += "A.Entered"
		return ..()
	Exited(O, NL)
		cov_ap_log += "A.Exited"
		return ..()

/area/cov_ap_b
	name = "AB"
	Enter(O, OL)
		cov_ap_log += "B.Enter"
		return ..()
	Exit(O, NL)
		cov_ap_log += "B.Exit"
		return ..()
	Entered(O, OL)
		cov_ap_log += "B.Entered"
		return ..()
	Exited(O, NL)
		cov_ap_log += "B.Exited"
		return ..()

/turf/cov_ap_floor
	name = "fl"
	density = 0
	Cross(O)
		cov_ap_log += "T([x],[y]).Cross"
		return ..()
	Uncross(O)
		cov_ap_log += "T([x],[y]).Uncross"
		return ..()
	Entered(O, OL)
		cov_ap_log += "T([x],[y]).Entered"
		return ..()
	Exited(O, NL)
		cov_ap_log += "T([x],[y]).Exited"
		return ..()

/turf/cov_ap_wall
	name = "wl"
	density = 1

/obj/cov_ap_sensor
	name = "sens"
	density = 0
	Cross(O)
		cov_ap_log += "S.Cross"
		return ..()
	Uncross(O)
		cov_ap_log += "S.Uncross"
		return ..()
	Crossed(O, OL)
		cov_ap_log += "S.Crossed"
		return ..()
	Uncrossed(O)
		cov_ap_log += "S.Uncrossed"
		return ..()

/obj/cov_ap_blocker
	name = "blk"
	density = 1

/mob/cov_ap_mover
	name = "mv"
	density = 1
	Bump(obstacle)
		cov_ap_log += "Bump([obstacle:name])"
		return ..()

/obj/cov_ap_reloc
	New(loc_arg)
		var/turf/alt = locate(5, 5, 1)
		..(alt)

// @cov ref:/atom/proc/new
/proc/t1()
	var/turf/t1 = locate(1, 1, 1)
	var/obj/cov_ap_sensor/s = new(t1)
	var/turf/t_rep = locate(5, 1, 1)
	var/turf/cov_ap_wall/w = new(t_rep)
	return "[s.loc == t1]|[istype(locate(5, 1, 1), /turf/cov_ap_wall)]|[w.density]"

// @cov ref:/atom/proc/new
// @note /atom/New override calling ..(other_loc)
/proc/t2()
	var/obj/cov_ap_reloc/o = new(locate(1, 1, 1))
	return "[o.x],[o.y]"

// @cov ref:/atom/proc/entered ref:/atom/proc/exited ref:/atom/proc/cross ref:/atom/proc/crossed ref:/atom/proc/uncross ref:/atom/proc/uncrossed
/proc/t3()
	cov_ap_log = list()
	var/turf/t1 = locate(3, 5, 1)
	var/turf/t2 = locate(4, 5, 1)
	var/obj/cov_ap_sensor/s1 = new(t1)
	var/obj/cov_ap_sensor/s2 = new(t2)
	var/mob/cov_ap_mover/m = new(t1)
	cov_ap_log = list()
	var/r = m.Move(t2)
	var/out = "r=[r]|[cov_ap_log.Join(",")]:loc=[m.x],[m.y]"
	del(s1)
	del(s2)
	del(m)
	return out

// @cov ref:/atom/movable/proc/bump ref:/atom/proc/cross
/proc/t4()
	cov_ap_log = list()
	var/turf/t1 = locate(2, 3, 1)
	var/turf/wall = locate(3, 3, 1)
	var/mob/cov_ap_mover/m = new(t1)
	cov_ap_log = list()
	var/r = m.Move(wall)
	var/out = "r=[r]|[cov_ap_log.Join(",")]"
	del(m)
	return out

// @cov ref:/atom/movable/proc/bump
/proc/t5()
	cov_ap_log = list()
	var/turf/t1 = locate(1, 4, 1)
	var/turf/t2 = locate(2, 4, 1)
	var/mob/cov_ap_mover/m1 = new(t1)
	var/mob/cov_ap_mover/m2 = new(t2)
	m2.group += m1
	cov_ap_log = list()
	var/r = m1.Move(t2)
	var/out = "r=[r]|m1=[m1.x],[m1.y]|m2=[m2.x],[m2.y]"
	del(m1)
	del(m2)
	return out
