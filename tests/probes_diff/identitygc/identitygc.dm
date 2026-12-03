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


// All three neighbours are kept alive until the middle one is deleted. The
// predicted spelling never passes through ref() or locate() before deletion.
/proc/next_spelling(value, offset = 1)
	var/s = ref(value)
	var/n = text2num(copytext(s, -7, -1), 16)
	return "[copytext(s, 1, -7)][num2text(n + offset, 6, 16)]\]"

/proc/unexposed_datum(explicit)
	var/list/keep = new/list(256)
	for(var/i in 1 to 256)
		keep[i] = new/datum
	var/datum/first = new
	var/datum/middle = new
	var/datum/last = new
	var/address = next_spelling(first)
	if(explicit)
		del middle
	else
		middle = null
	var/datum/replacement = new
	return "[locate(address) == replacement]|[locate(ref(last)) == last]"

/proc/unexposed_list(explicit)
	// The stock driver runs all checks in one world. T11 must exhaust the
	// numbers released by T8 before predicting its three adjacent slots.
	var/count = explicit ? 256 : 2048
	var/list/keep = new/list(count)
	for(var/i in 1 to count)
		keep[i] = list(i)
	var/list/first = list(1)
	var/list/middle = list(2)
	var/list/last = list(3)
	var/address = next_spelling(first)
	if(explicit)
		del middle
	else
		middle = null
	var/list/replacement = list(4)
	if(!explicit)
		var/list/occupant = locate(address)
		var/payload = islist(occupant) ? occupant[1] : -1
		var/consecutive = ref(last) == next_spelling(first, 2)
		return "[consecutive]|[occupant == replacement]|[payload]|[locate(ref(last)) == last]"
	return "[locate(address) == replacement]|[locate(ref(last)) == last]"

/proc/t7()
	return unexposed_datum(1)

/proc/t8()
	return unexposed_list(1)

/proc/t9()
	var/list/keep = new/list(256)
	for(var/i in 1 to 256)
		keep[i] = new/datum
	var/datum/a = new
	var/datum/b = new
	var/datum/c = new
	var/datum/d = new
	var/list/spellings = list(ref(a), ref(b), ref(c), ref(d))
	del b
	del d
	del a
	del c
	var/list/replacements = new/list(4)
	for(var/i in 1 to 4)
		replacements[i] = new/datum
	var/list/order = list()
	for(var/address in spellings)
		order += replacements.Find(locate(address))
	return jointext(order, ",")

/proc/t10()
	return unexposed_datum(0)

/proc/t11()
	return unexposed_list(0)
