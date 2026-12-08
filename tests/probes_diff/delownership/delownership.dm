var/global/owner_log = ""
var/global/owner_weak = ""

/datum/owned_child
	Del()
		owner_log += "child;"
		return ..()

/datum/retained_owner
	var/datum/owned_child/child
	var/cleanup = FALSE
	Del()
		owner_log += "owner;"
		if(cleanup)
			return ..()

/proc/make_owner()
	var/datum/retained_owner/owner = new
	owner.child = new /datum/owned_child
	owner_weak = "\ref[owner]"
	return

/proc/recover_owner()
	var/datum/retained_owner/owner = locate(owner_weak)
	return istype(owner.child, /datum/owned_child)

/proc/finish_owner()
	var/datum/retained_owner/owner = locate(owner_weak)
	owner.cleanup = TRUE
	del(owner)
	return isnull(owner)

/proc/t1()
	owner_log = ""
	make_owner()
	var/result = "[owner_log]:[recover_owner()]"
	return "[result]:[finish_owner()]:[owner_log]"

/proc/t2()
	owner_log = ""
	make_owner()
	var/datum/force = new
	refcount(force)
	recover_owner()
	refcount(force)
	recover_owner()
	refcount(force)
	var/result = owner_log
	finish_owner()
	return result

/proc/t3()
	owner_log = ""
	var/datum/retained_owner/owner = new
	owner.child = new /datum/owned_child
	var/datum/retained_owner/alias = owner
	del(owner)
	var/result = "[isnull(owner)]:[istype(alias.child, /datum/owned_child)]:[owner_log]"
	alias.cleanup = TRUE
	del(alias)
	return "[result]:[isnull(alias)]:[owner_log]"

/proc/t4()
	owner_log = ""
	make_owner()
	var/datum/retained_owner/owner = locate(owner_weak)
	var/count = refcount(owner)
	finish_owner()
	return num2text(count, 20)

/proc/explicit_then_drop()
	var/datum/retained_owner/owner = new
	owner_weak = "\ref[owner]"
	del(owner)
	return

/proc/t5()
	owner_log = ""
	explicit_then_drop()
	var/result = owner_log
	finish_owner()
	return result

/proc/t6()
	owner_log = ""
	var/datum/retained_owner/owner = new
	owner.child = new /datum/owned_child
	owner.cleanup = TRUE
	owner.Del()
	return "[isnull(owner)]:[owner_log]"

/world/New()
	text2file("T1=[t1()]\nT2=[t2()]\nT3=[t3()]\nT4=[t4()]\nT5=[t5()]\nT6=[t6()]", "oracle_delownership.txt")
