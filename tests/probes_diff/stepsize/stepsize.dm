// step() with step_size and Speed in a 16-pixel world. Each /proc/tN is one check; its return
// value is compared with dd.exe's.

/world
	name = "stepsize probe"
	tick_lag = 1
	icon_size = 16
	maxx = 12
	maxy = 6
	maxz = 1

/obj/ss_plain
/obj/ss_32
	step_size = 32
/obj/ss_8
	step_size = 8

/proc/st(obj/o)
	return "[o.x],[o.step_x],[o.step_size]"

// The default step is the world's tile size.
/proc/t1()
	var/obj/ss_plain/a = new(locate(2, 2, 1))
	var/before = st(a)
	var/r = step(a, EAST)
	return "[before]|[r]|[st(a)]"

// A compiled step of two tiles moves two tiles.
/proc/t2()
	var/obj/ss_32/a = new(locate(2, 3, 1))
	var/r = step(a, EAST)
	return "[r]|[st(a)]"

// So does one assigned at run time.
/proc/t3()
	var/obj/ss_plain/a = new(locate(2, 4, 1))
	a.step_size = 32
	var/r = step(a, EAST)
	return "[r]|[st(a)]"

// Speed replaces step_size for a pixel mover.
/proc/t4()
	var/obj/ss_8/a = new(locate(2, 5, 1))
	var/r = step(a, EAST, 4)
	var/first = st(a)
	var/r2 = step(a, EAST)
	return "[r]|[first]|[r2]|[st(a)]"

// Speed is ignored for a tile mover, below or above a tile.
/proc/t5()
	var/obj/ss_plain/a = new(locate(2, 6, 1))
	var/r = step(a, EAST, 4)
	var/first = st(a)
	var/r2 = step(a, EAST, 40)
	return "[r]|[first]|[r2]|[st(a)]"

// Assigning the tile size leaves the mover a tile mover.
/proc/t6()
	var/obj/ss_plain/a = new(locate(6, 2, 1))
	a.step_size = 16
	var/r = step(a, EAST, 4)
	return "[r]|[st(a)]"

/world/New()
	var/out = ""
	for (var/i in 1 to 6)
		out += "T[i]=[call("/proc/t[i]")()]\n"
	text2file(out, "oracle_stepsize.txt")
