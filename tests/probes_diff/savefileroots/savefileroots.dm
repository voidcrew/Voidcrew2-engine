// Savefile operation alias roots survive collection and release on completion
// Each /proc/tN is one check; its return value is compared with dd.exe's.

/world
	name = "savefileroots probe"
	tick_lag = 1

/proc/t1()
	var/datum/root_leaf/leaf = new
	var/datum/root_holder/holder = new
	holder.first = leaf
	holder.second = leaf
	var/savefile/F = new
	F["saved"] << holder
	del(holder)
	del(leaf)
	leaf_destroyed = 0
	inside_retained = 0
	inside_alias = 0
	var/datum/root_holder/decoded
	F["saved"] >> decoded
	var/datum/force = new
	refcount(force)
	return "[inside_retained]:[inside_alias]:[leaf_destroyed]"

var/global/leaf_destroyed = 0
var/global/inside_retained = 0
var/global/inside_alias = 0

/datum/root_leaf
	var/value = 17
	Del()
		leaf_destroyed++
		return ..()

/datum/root_holder
	var/datum/root_leaf/first
	var/datum/root_leaf/second
	Read(savefile/F)
		var/datum/root_leaf/temporary
		F["first"] >> temporary
		var/identity = "\ref[temporary]"
		temporary = null
		var/datum/force = new
		refcount(force)
		inside_retained = !leaf_destroyed
		F["second"] >> temporary
		inside_alias = !isnull(temporary) && "\ref[temporary]" == identity && temporary.value == 17
		temporary = null
