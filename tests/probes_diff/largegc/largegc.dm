/world
	tick_lag = 1
	maxx = 1
	maxy = 1
	maxz = 1

var/global/list/ballast
var/global/list/alias
var/global/list/rescued
var/global/stale
var/global/rescue_ref
var/global/woke = ""
var/global/del_log = ""
var/global/sleep_log = ""
var/global/tag_counts
var/global/tag_ref
var/global/revived
var/global/revive_ref
var/global/parent_revived
var/global/parent_ref
var/global/datum/item
var/global/wrapper_counts
var/global/list/held_vars
var/global/list/view_copy
var/global/list/view_wrapper
var/global/view_owner_ref
var/global/unheld_owner_ref

/datum/viewed
	var/marker

/proc/largegc_views()
	var/datum/viewed/a = new
	var/datum/viewed/b = new
	a.marker = "held"
	b.marker = "unheld"
	view_owner_ref = ref(a)
	unheld_owner_ref = ref(b)
	held_vars = a.vars
	var/list/temporary = b.vars
	return temporary["marker"]

/proc/largegc_release_view()
	var/datum/viewed/a = locate(view_owner_ref)
	wrapper_counts = "[a?.marker]|[held_vars["marker"]]|[isnull(locate(unheld_owner_ref))]"
	held_vars = null

/proc/t4()
	return "[wrapper_counts]|[isnull(locate(view_owner_ref))]"

/proc/t5()
	var/datum/viewed/o = new
	var/counts = "[refcount(o)]"
	held_vars = o.vars
	counts += "|[refcount(o)]"
	view_copy = held_vars
	counts += "|[refcount(o)]"
	var/list/local_view = held_vars
	counts += "|[refcount(o)]"
	view_wrapper = list(held_vars, held_vars)
	counts += "|[refcount(o)]"
	held_vars = null
	view_copy = null
	counts += "|[refcount(o)]"
	local_view = null
	view_wrapper.Cut()
	return "[counts]|[refcount(o)]"

/datum/label_base/New()
	..()
	tag = "largegc-inherited"

/datum/label_base/child

/datum/rescuer/Del()
	rescued = locate(rescue_ref)
	del_log += "D"
	..()

/datum/sleeping_del/Del()
	sleep_log += "enter"
	sleep(1)
	sleep_log += "|resume"
	..()

/datum/reviver/Del()
	revived = src

/datum/parent_reviver/Del()
	parent_revived = src
	..()

/proc/largegc_cut()
	var/list/queue = list(list(5, item, 0))
	queue.Cut()

/proc/largegc_release()
	var/datum/d = new
	tag_ref = ref(d)
	tag_counts = "[refcount(d)]"
	d.tag = "largegc-count"
	tag_counts += "|[refcount(d)]"
	d.tag = null
	tag_counts += "|[refcount(d)]"
	var/datum/reviver/r = new
	revive_ref = ref(r)
	var/datum/parent_reviver/p = new
	parent_ref = ref(p)
	item = new
	wrapper_counts = "[refcount(item)]"
	largegc_cut()
	wrapper_counts += "|[refcount(item)]"

/proc/t2()
	return "[tag_counts]|[isnull(locate(tag_ref))]|[isnull(revived)]|[isnull(locate(revive_ref))]|[wrapper_counts]|[refcount(item)]"

/proc/largegc_drop_revived()
	revived = null

/proc/t3()
	var/datum/r = locate(revive_ref)
	return "[!!r]|[refcount(r) == 0x70000000]|[isnull(parent_revived)]|[isnull(locate(parent_ref))]"

/proc/largegc_sleep(list/held)
	set waitfor = FALSE
	sleep(2)
	woke = held[1]

/proc/largegc_setup()
	ballast = list()
	ballast.len = 200050
	for(var/i in 1 to 200050)
		ballast[i] = list()
	var/datum/label_base/child/tagged = new
	var/datum/renamed = new
	renamed.tag = "largegc-runtime"
	var/list/l = list("alias")
	alias = l
	largegc_sleep(list("awake"))
	var/list/short_lived = list("stale")
	stale = ref(short_lived)
	var/list/other = list("rescued")
	rescue_ref = ref(other)
	var/datum/rescuer/r = new
	var/datum/sleeping_del/s = new
	if(!r || !s)
		return "constructor failed"
	// Keep the target on this frame across the rescuer's final release.
	r = null
	s = null
	return "[tagged.tag]|[renamed.tag]"

/proc/largegc_tick()
	return ""

/proc/t1()
	return "[!!locate("largegc-inherited")]|[!!locate("largegc-runtime")]|[alias[1]]|[isnull(locate(stale))]|[woke]|[del_log]|[rescued && rescued[1] == "rescued"]|[sleep_log]"

/world/New()
	..()
	largegc_setup()
	sleep(4)
	var/result = t1()
	largegc_release()
	sleep(3)
	var/second = t2()
	largegc_drop_revived()
	sleep(2)
	var/third = t3()
	largegc_views()
	sleep(3)
	largegc_release_view()
	sleep(3)
	text2file("T1=[result]\nT2=[second]\nT3=[third]\nT4=[t4()]\nT5=[t5()]\n", "oracle_largegc.txt")
