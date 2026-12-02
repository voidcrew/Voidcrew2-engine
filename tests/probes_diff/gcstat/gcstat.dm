// Reproduce TG garbage subsystem's refcount(D) check in isolation.

/world
	name = "gcstat probe"
	tick_lag = 1
	maxx = 2
	maxy = 2
	maxz = 1

/world/New()
	text2file("T1=[t1()]\nT2=[t2()]\nT3=[t3()]\n", "oracle_gcstat.txt")

/datum
	var/gc_destroyed = 0

/datum/gc_d

/datum/gc_sub
	var/list/queues = list(list())

	proc/Queue(datum/d)
		var/list/queue = queues[1]
		queue[++queue.len] = list(5, d, d.gc_destroyed)

	proc/HandleQueue()
		var/list/queue = queues[1]
		var/out = ""
		for (var/i in 1 to length(queue))
			var/list/L = queue[i]
			var/datum/D = L[2]
			out += "[refcount(D)]"
		return out

/proc/t1()
	var/datum/gc_d/d = new
	var/datum/gc_sub/s = new
	s.Queue(d)
	d = null
	return s.HandleQueue()

/proc/t2()
	var/datum/gc_d/d = new
	var/datum/gc_sub/s = new
	s.Queue(d)
	return s.HandleQueue() + "|" + "[refcount(d)]"

/proc/retire_wrapper(datum/item)
	var/list/queue = list(list(1, item, 0))
	queue.Cut()

/proc/t3()
	var/datum/item = new
	var/before = refcount(item)
	retire_wrapper(item)
	return "[before]|[refcount(item)]"
