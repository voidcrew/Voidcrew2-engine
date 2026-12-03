/proc/copy_in_callee(list/source)
	return source.Copy()

/proc/clear_in_callee(list/holder, address)
	holder.Cut()
	return isnull(locate(address))

/proc/check_saved_operand(datum/saved, was_empty, address)
	return "[!isnull(saved)]|[was_empty]|[saved == locate(address)]"

/proc/publish_and_clear(list/holder)
	var/address = ref(holder[1])
	holder.Cut()
	return !isnull(locate(address))

/proc/check_first_publication(datum/saved, held)
	return !isnull(saved) && held

/proc/t1()
	// The first numeric address in this world is published inside the
	// callback, after its caller has already saved the first argument.
	var/list/holder = list(new/datum)
	var/held = check_first_publication(holder[1], publish_and_clear(holder))
	var/matrix/old = matrix()
	var/address = ref(old)
	old = null
	var/matrix/replacement = matrix()
	return "[held]|[locate(address) == replacement]"

/proc/t2()
	var/list/source = list(17)
	var/list/old = source.Copy()
	var/address = ref(old)
	old = null
	var/list/replacement = source.Copy()
	return "[locate(address) == replacement]|[replacement[1]]"

/proc/t3()
	var/list/source = list(29)
	var/list/old = source.Copy()
	var/address = ref(old)
	old = null
	var/list/replacement = copy_in_callee(source)
	return "[locate(address) == replacement]|[replacement[1]]"

/proc/t4()
	var/list/holder = list(new/datum)
	var/address = ref(holder[1])
	// The first argument already occupies the caller's operand stack when
	// the second argument drops the final stored edge in the callee.
	return check_saved_operand(holder[1], clear_in_callee(holder, address), address)

/proc/t5()
	var/list/holder = list(new/datum)
	var/address = ref(holder[1])
	return clear_in_callee(holder, address)
