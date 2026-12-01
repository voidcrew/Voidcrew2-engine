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

/datum/inherited_label
	tag = "largegc-inherited"

/datum/rescuer/Del()
	rescued = locate(rescue_ref)
	del_log += "D"
	..()

/datum/sleeping_del/Del()
	sleep_log += "enter"
	sleep(1)
	sleep_log += "|resume"
	..()

/proc/largegc_sleep(list/held)
	set waitfor = FALSE
	sleep(2)
	woke = held[1]

/proc/largegc_setup()
	ballast = list()
	for(var/i in 1 to 200050)
		ballast += list(list())
	var/datum/inherited_label/tagged = new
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
	text2file("T1=[t1()]\n", "oracle_largegc.txt")
