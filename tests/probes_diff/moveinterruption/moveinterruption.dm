var/global/interrupt_mode = 0
var/global/interrupt_log = ""

/obj/interrupted

/turf/interruption
	Cross(atom/movable/incoming)
		if(istype(incoming, /obj/interrupted))
			interrupt_log += "Cross;"
			switch(interrupt_mode)
				if(1)
					incoming.loc = null
				if(2)
					incoming.loc = locate(1,1,1)
				if(3)
					del(incoming)
		return 1
	Exited()
		interrupt_log += "Exited;"
	Entered()
		interrupt_log += "Entered;"

/proc/interrupted_move(mode)
	interrupt_mode = mode
	var/obj/interrupted/mover = new(locate(2,2,1))
	interrupt_log = ""
	var/result = mover.Move(locate(3,2,1), EAST)
	var/where = "null"
	if(mover && mover.loc)
		where = "[mover.x],[mover.y],[mover.z]"
	var/output = "[result]:[isnull(mover)]:[where]:[interrupt_log]"
	del(mover)
	return output

/proc/t1()
	return interrupted_move(1)
/proc/t2()
	return interrupted_move(2)
/proc/t3()
	return interrupted_move(3)

/world/New()
	text2file("T1=[t1()]\nT2=[t2()]\nT3=[t3()]", "oracle_moveinterruption.txt")
