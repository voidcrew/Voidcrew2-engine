/datum/identity_target
	var/datum/identity_weak/weak_owner

/datum/identity_weak
	var/ref_text

/datum/identity_weak/proc/resolve()
	var/datum/identity_target/target = locate(ref_text)
	if(istype(target) && target.weak_owner == src)
		return target

/proc/t1()
	var/datum/D = new
	var/datum/alias = D
	var/list/container = list(D)
	var/address = "\ref[D]"
	var/live = locate(address) == D
	del D
	var/empty = isnull(locate(address))
	var/datum/replacement = new
	return "[live]|[empty]|[isnull(alias)]|[isnull(container[1])]|[locate(address) == replacement]"

/proc/t2()
	var/datum/identity_weak/W = new
	var/datum/identity_target/D = new
	W.ref_text = ref(D)
	D.weak_owner = W
	var/live = W.resolve() == D
	D = null
	var/datum/identity_target/replacement = new
	return "[live]|[isnull(W.resolve())]|[locate(W.ref_text) == replacement]"

/proc/t3()
	var/datum/D = new
	var/address = ref(D)
	var/list/holder = list(D)
	D = null
	var/held = locate(address) == holder[1]
	holder.Cut()
	return "[held]|[isnull(locate(address))]"

/proc/t4()
	var/list/L = list(17)
	var/list/alias = L
	var/address = ref(L)
	del L
	var/gone = isnull(locate(address))
	var/list/replacement = list(42)
	return "[gone]|[isnull(alias)]|[locate(address) == replacement]|[replacement[1]]"

/proc/t5()
	var/list/A = alist("old" = 19)
	var/address = ref(A)
	A = null
	var/gone = isnull(locate(address))
	var/list/replacement = alist("new" = 23)
	return "[gone]|[locate(address) == replacement]|[replacement["new"]]"

/proc/t6()
	var/n = 413
	var/s = "identitygc [n]"
	var/address = ref(s)
	var/held = locate(address) == s
	s = null
	return "[held]|[isnull(locate(address))]"
