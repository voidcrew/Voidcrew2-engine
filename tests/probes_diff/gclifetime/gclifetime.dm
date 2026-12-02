/world
	maxx = 1
	maxy = 1
	maxz = 1

var/global/obj/held

// Keep the owner on the map and in a global throughout the check.
/proc/held_count()
	return refcount(held)

/proc/t1()
	var/obj/parent = new(locate(1, 1, 1))
	held = parent
	var/obj/child = new(locate(1, 1, 1))
	parent.vis_contents += child
	var/list/forward_view = parent.vis_contents
	var/list/inverse_view = child.vis_locs
	var/before = "[length(forward_view)]|[length(inverse_view)]"
	var/count_before = held_count()
	try
		del(child.vis_locs)
	catch
		.
	return "[before]|[held_count() - count_before]|[isnull(inverse_view)]|[length(forward_view)]|[length(child.vis_locs)]"

var/global/error_log = ""

/datum/finalizer/Del()
	throw EXCEPTION("in Del")

/world/Error(exception/e)
	error_log += e.name

/proc/release_local()
	var/datum/finalizer/a = new
	a = null

/proc/t2()
	error_log = ""
	var/caught
	try
		release_local()
		var/list/L
		L.Cut()
	catch(var/exception/e)
		caught = e.name
	return "[!!findtext(error_log, "in Del")]|[caught != "in Del"]"

/datum/marked
	var/marker = "present"

/proc/t3()
	var/datum/marked/owner = new
	var/list/fields = owner.vars
	var/list/ordinary = list("present")
	return "[fields["marker"]]|[isnull(locate(ref(fields)))]|[locate(ref(ordinary)) == ordinary]"
