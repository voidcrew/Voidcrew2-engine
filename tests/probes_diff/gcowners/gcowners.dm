/world
	tick_lag = 1
	maxx = 1
	maxy = 1
	maxz = 1

var/global/chain_log = ""
var/global/chain_ref
var/global/sibling
var/global/other_ref
var/global/list/dead_tokens
var/global/root_result
var/global/obj/display
var/global/image/sprite
var/global/regex/matcher
var/global/savefile/file

/datum/chain/Del()
	chain_log += "base"
	..(arglist(list()))

/datum/chain/second/Del()
	chain_log += "second-"
	del(sibling)
	..(args)

/datum/chain/second/third/Del()
	chain_log += "third-"
	..()

/proc/prepare_chain()
	var/datum/chain/second/third/d = new
	chain_ref = ref(d)
	sibling = new /datum
	other_ref = ref(sibling)

/proc/t1()
	return "[chain_log]|[isnull(locate(chain_ref))]|[isnull(locate(other_ref))]"

/proc/make_transients()
	dead_tokens = list()
	for(var/i in 1 to 512)
		var/list/v = list(i)
		dead_tokens += ref(v)

/proc/t2()
	var/living = 0
	for(var/token in dead_tokens)
		if(locate(token))
			living++
	return "[length(dead_tokens)]|[living]"

/proc/prepare_holders()
	display = new(locate(1, 1, 1))
	sprite = image(null, display)
	sprite.filters += filter(type="blur", size=3)
	animate(display, transform=matrix(2, 0, 0, 0, 2, 0), time=10)
	matcher = regex("(two)")
	matcher.Find("one two")
	file = new()
	file["entry"] << list("saved")

/proc/t3()
	var/dm_filter/f = sprite.filters[1]
	var/list/read
	file["entry"] >> read
	return "[sprite.loc == display]|[f.size]|[matcher.group[1]]|[read[1]]"

/proc/inner_frame()
	// Cross a lowered ID threshold in this call with an outer operand pending.
	for(var/i in 1 to 256)
		var/list/fill = list(i)
		if(fill.len != 1)
			return 0
	return 7

/proc/consume(list/first, second)
	return "[first[1]]|[second]"

/proc/t4()
	return consume(list("outer operand"), inner_frame())

/proc/tick_gc()
	return 0

/world/New()
	..()
	prepare_chain()
	make_transients()
	prepare_holders()
	sleep(5)
	text2file("T1=[t1()]\nT2=[t2()]\nT3=[t3()]\nT4=[t4()]\n", "oracle_gcowners.txt")
