// Differential audit of tile lifecycle, world grow/shrink (x, y, z, <=256 and >256),
// coordinate reuse after shrink+regrow, and multi-tile movables.

/world
	name = "delrefs_tiles"
	tick_lag = 1
	sleep_offline = 0
	maxx = 10
	maxy = 10
	maxz = 2
	turf = /turf/dt_base
	area = /area/dt_base

/area/dt_base

/turf/dt_base
	var/tvar

/turf/dt_alt
	var/tvar

/datum/dt_d
	var/id = 0

/datum/dt_d/New(n)
	id = n

/datum/dt_holder
	var/ref

/obj/dt_obj
	var/id = 0

/obj/dt_big
	bound_width = 64
	bound_height = 64

var/global/dt_g_turf

/proc/dt_kill(x)
	del(x)

// T1: Small z-shrink (10x10 = 100 turfs <= 256) + regrow:
// Refs to shrunk turf in global, local, object var, list, assoc key/val, alist key/val,
// image.loc, and turf var holding a datum.
/proc/t1()
	world.maxx = 10
	world.maxy = 10
	world.maxz = 2
	var/turf/dt_base/T = locate(5, 5, 2)
	var/datum/dt_holder/H = new
	var/datum/dt_d/D = new(1)
	var/obj/dt_obj/M = new(T)
	var/image/I = image(loc = T)
	T.tvar = D
	var/rc_before = refcount(D)

	dt_g_turf = T
	H.ref = T
	var/list/L = list(T, "keep")
	var/list/LK = list()
	LK[T] = "val"
	var/list/LV = list("k" = T)
	var/alist/ALK = alist()
	ALK[T] = "aval"
	var/alist/ALV = alist("ak" = T)

	world.maxz = 1
	// Note: stock dd.exe 516 leaves image.loc dangling on world.maxz shrink (aliasing on regrow);
	// RustDream scrubs image.loc too (verified in Rust unit tests).
	var/after_shrink = "loc=[isnull(T)],[T==null]|g=[isnull(dt_g_turf)],[dt_g_turf==null]|h=[isnull(H.ref)],[H.ref==null]|L=[isnull(L[1])],[L[2]]|LK=[LK.len],[isnull(LK[1])]|LV=[isnull(LV["k"])]|ALK=[ALK.len]|ALV=[isnull(ALV["ak"])]|M=[isnull(M)]|rc=[rc_before]->[refcount(D)]"

	// Regrow z=2: coordinate (5,5,2) is reused in TileMap; old refs must remain null and NOT alias new turf!
	world.maxz = 2
	var/turf/dt_base/T_new = locate(5, 5, 2)
	var/after_regrow = "new=[!isnull(T_new)],[isnull(T_new.tvar)]|alias=[T==T_new],[dt_g_turf==T_new],[H.ref==T_new],[L[1]==T_new],[LV["k"]==T_new],[ALV["ak"]==T_new]"

	del(H)
	del(D)
	del(I)
	return "shrink:[after_shrink]|regrow:[after_regrow]"

// T2: Large z-shrink (20x20 = 400 turfs > 256) + regrow.
/proc/t2()
	world.maxx = 20
	world.maxy = 20
	world.maxz = 2
	var/turf/dt_base/T = locate(15, 15, 2)
	var/datum/dt_holder/H = new
	var/datum/dt_d/D = new(2)
	var/obj/dt_obj/M = new(T)
	T.tvar = D
	var/rc_before = refcount(D)

	dt_g_turf = T
	H.ref = T
	var/list/L = list(T)
	var/alist/AL = alist("k" = T)

	world.maxz = 1
	var/after_shrink = "loc=[isnull(T)]|g=[isnull(dt_g_turf)]|h=[isnull(H.ref)]|L=[isnull(L[1])]|AL=[isnull(AL["k"])]|M=[isnull(M)]|rc=[rc_before]->[refcount(D)]"

	world.maxz = 2
	var/turf/dt_base/T_new = locate(15, 15, 2)
	var/after_regrow = "new=[!isnull(T_new)]|alias=[T==T_new],[dt_g_turf==T_new],[H.ref==T_new],[L[1]==T_new],[AL["k"]==T_new]"

	del(H)
	del(D)
	world.maxx = 10
	world.maxy = 10
	return "shrink:[after_shrink]|regrow:[after_regrow]"

// T3: Shrink & regrow world.maxx and world.maxy (refs to shrunk edge turfs + surviving interior turf).
/proc/t3()
	world.maxx = 12
	world.maxy = 12
	world.maxz = 1
	var/turf/dt_base/Tk = locate(3, 3, 1)
	var/turf/dt_base/Tx = locate(12, 3, 1)
	var/turf/dt_base/Ty = locate(3, 12, 1)
	var/datum/dt_holder/Hx = new
	var/datum/dt_holder/Hy = new
	var/datum/dt_d/Dx = new(3)
	var/datum/dt_d/Dy = new(4)
	Tx.tvar = Dx
	Ty.tvar = Dy
	Hx.ref = Tx
	Hy.ref = Ty
	var/list/Lx = list(Tx, Tk)
	var/list/Ly = list(Ty, Tk)

	world.maxx = 8
	var/after_x = "Tx=[isnull(Tx)],[isnull(Hx.ref)],[isnull(Lx[1])]|Ty=[!isnull(Ty)],[!isnull(Hy.ref)]|Tk=[!isnull(Tk)],[Lx[2]==Tk]|rcx=[refcount(Dx)]"

	world.maxy = 8
	var/after_y = "Ty=[isnull(Ty)],[isnull(Hy.ref)],[isnull(Ly[1])]|Tk=[!isnull(Tk)],[Ly[2]==Tk]|rcy=[refcount(Dy)]"

	world.maxx = 12
	world.maxy = 12
	var/turf/Tx_new = locate(12, 3, 1)
	var/turf/Ty_new = locate(3, 12, 1)
	var/after_grow = "aliasx=[Tx==Tx_new],[Hx.ref==Tx_new],[Lx[1]==Tx_new]|aliasy=[Ty==Ty_new],[Hy.ref==Ty_new],[Ly[1]==Ty_new]"

	del(Hx)
	del(Hy)
	del(Dx)
	del(Dy)
	world.maxx = 10
	world.maxy = 10
	world.maxz = 2
	return "x:[after_x]|y:[after_y]|grow:[after_grow]"

// T4: Multi-tile movable overhanging shrunk edge turf, and storing/deleting a datum on a regrown tile.
/proc/t4()
	world.maxx = 10
	world.maxy = 10
	world.maxz = 2
	var/turf/T_edge = locate(9, 5, 1)
	var/obj/dt_big/B = new(T_edge)
	var/locs_before = B.locs.len
	world.maxx = 9
	var/locs_after = B.locs.len
	var/still_live = !isnull(B)
	del(B)

	// Shrink z=2, regrow z=2, write datum to reused tile coordinate, then del(datum)
	world.maxz = 1
	world.maxz = 2
	var/turf/dt_base/Tr = locate(4, 4, 2)
	var/datum/dt_d/Dr = new(99)
	Tr.tvar = Dr
	dt_kill(Dr)
	var/after_reuse_del = "[isnull(Tr.tvar)]"

	world.maxx = 10
	return "multi=[locs_before]->[locs_after],live=[still_live]|reuse_del=[after_reuse_del]"

/world/New()
	..()
	var/list/lines = list()
	for(var/i = 1 to 4)
		var/p = text2path("/proc/t[i]")
		lines += "T[i]=[call(p)()]"
	text2file(jointext(lines, "\n") + "\n", "oracle_delrefs_tiles.txt")
