// refcount(): references to a value, not counting the one refcount() itself pushes.
/datum/rc_holder
	var/datum/ref
	var/list/items

var/global/datum/rc_global

/proc/rc_hold(datum/d)
	return refcount(d)

/proc/t1()
	var/datum/d = new
	var/list/L = list(d)
	var/datum/e = d
	return "[refcount(d)]|[L.len]|[e ? 1 : 0]"

/proc/t2()
	var/datum/d = new
	return "[refcount(d)]"

/proc/t3()
	var/datum/d = new
	var/datum/e = d
	e = null
	return "[refcount(d)]|[e]"

/proc/t4()
	var/datum/d = new
	var/datum/rc_holder/h = new
	h.ref = d
	var/a = refcount(d)
	h.ref = null
	return "[a]|[refcount(d)]|[refcount(h)]"

/proc/t5()
	var/datum/d = new
	var/list/L = list(d, d, d)
	var/a = refcount(d)
	L -= d
	var/b = refcount(d)
	L.Cut()
	return "[a]|[b]|[refcount(d)]"

/proc/t6()
	var/datum/d = new
	var/list/L = list()
	L[d] = d
	var/a = refcount(d)
	var/list/K = list("k" = d)
	return "[a]|[refcount(d)]|[K.len]"

/proc/t7()
	var/datum/d = new
	rc_global = d
	var/a = refcount(d)
	rc_global = null
	return "[a]|[refcount(d)]|[rc_hold(d)]"

/proc/t8()
	var/list/L = list(1, 2)
	var/list/M = L
	return "[refcount(L)]|[refcount(1)]|[refcount("text")]|[refcount(null)]|[refcount(/datum)]|[M.len]"

/proc/t9()
	var/obj/o = new
	var/turf/T = locate(1, 1, 1)
	var/a = refcount(o)
	o.loc = T
	var/b = refcount(o)
	var/c = refcount(T)
	o.loc = null
	return "[a]|[b]|[refcount(o)]|[c >= 0]"

/proc/t10()
	var/datum/rc_holder/h = new
	h.items = list()
	var/datum/d = new
	h.items += d
	var/a = refcount(d)
	qdel_like(h)
	return "[a]|[refcount(d)]"

/proc/qdel_like(datum/rc_holder/h)
	h.items = null

/proc/t11()
	var/datum/d = new
	var/list/queue = list()
	queue += list(list(5, d))
	d = null
	var/list/entry = queue[1]
	var/datum/D = entry[2]
	return "[refcount(D)]"

/proc/t12()
	var/datum/d = new
	var/datum/rc_holder/h = new
	h.ref = d
	h.ref = d
	var/a = refcount(d)
	del(h)
	return "[a]|[refcount(d)]"

/proc/t13()
	var/datum/d = new
	var/x = rc_args(d, d)
	return "[x]|[refcount(d)]"

/proc/rc_args(a, b)
	return refcount(a)

/proc/t14()
	var/obj/box = new
	var/obj/item = new
	var/a = refcount(box)
	item.loc = box
	var/b = refcount(box)
	var/c = refcount(item)
	return "[a]|[b]|[c]"

/proc/t15()
	var/turf/T = locate(1, 1, 1)
	var/area/A = T.loc
	var/mob/M = new
	return "[refcount(T)]|[refcount(A)]|[refcount(M)]|[refcount(world)]"

/datum/rc_holder/proc/self_rc()
	return refcount(src)

/proc/t16()
	var/datum/rc_holder/h = new
	return "[h.self_rc()]|[refcount(h)]"

/proc/t17()
	var/datum/d = new
	var/list/L = list(d)
	L = null
	var/a = refcount(d)
	var/list/M = list(list(list(d)))
	return "[a]|[refcount(d)]|[M.len]"

/proc/t18()
	var/datum/d = new
	var/list/L = list(1, 2)
	L[2] = d
	var/a = refcount(d)
	L.len = 1
	return "[a]|[refcount(d)]"

/proc/t19()
	var/datum/d = new
	var/list/L = list()
	L["k"] = d
	var/a = refcount(d)
	L["k"] = null
	return "[a]|[refcount(d)]"

/proc/t20()
	var/datum/d = new
	var/list/L = list()
	L += d
	var/a = refcount(d)
	var/datum/rc_holder/h = new
	h.ref = 1
	var/b = refcount(d)
	L -= d
	var/c = refcount(d)
	h.ref = 2
	return "[a]|[b]|[c]|[refcount(d)]"

/proc/t21()
	var/datum/d = new
	var/list/L = list()
	L.Add(d)
	var/a = refcount(d)
	L.Remove(d)
	var/b = refcount(d)
	var/datum/rc_holder/h = new
	h.ref = d
	var/c = refcount(d)
	var/x = h.ref
	return "[a]|[b]|[c]|[refcount(d)]|[x == d]"

/proc/rc_add(list/L, d)
	L += d

/proc/t22()
	var/datum/d = new
	var/list/L = list()
	rc_add(L, d)
	return "[refcount(d)]"

/proc/t23()
	var/datum/d = new
	var/datum/e = new
	var/list/L = list()
	L += d
	var/a = refcount(d)
	L += e
	var/b = refcount(d)
	var/n = 5
	n += 1
	var/c = refcount(e)
	var/list/M = list()
	M |= e
	return "[a]|[b]|[c]|[refcount(e)]"

/proc/rc_make_list(datum/d)
	var/list/L = list()
	L += d
	return L

/proc/rc_consume_returned(datum/d)
	var/seen = 0
	for(var/x in rc_make_list(d))
		if(x == d)
			seen++
	var/n = length(rc_make_list(d))
	return "[seen]|[n]"

/proc/t24()
	var/datum/d = new
	var/a = rc_consume_returned(d)
	var/b = refcount(d)
	var/c = length(rc_make_list(d))
	return "[a]|[b]|[c]|[refcount(d)]"

/world
	maxx = 2
	maxy = 2
	maxz = 1

/world/New()
	text2file("T1=[t1()]\nT2=[t2()]\nT3=[t3()]\nT4=[t4()]\nT5=[t5()]\nT6=[t6()]\nT7=[t7()]\nT8=[t8()]\nT9=[t9()]\nT10=[t10()]\nT11=[t11()]\nT12=[t12()]\nT13=[t13()]\nT14=[t14()]\nT15=[t15()]\nT16=[t16()]\nT17=[t17()]\nT18=[t18()]\nT19=[t19()]\nT20=[t20()]\nT21=[t21()]\nT22=[t22()]\nT23=[t23()]\nT24=[t24()]\n", "oracle_refcount.txt")
