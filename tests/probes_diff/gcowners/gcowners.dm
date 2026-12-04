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

/datum/victim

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
	sibling = new /datum/victim
	other_ref = ref(sibling)

/proc/t1()
	return "[chain_log]|[!istype(locate(chain_ref), /datum/chain/second/third)]|[!istype(locate(other_ref), /datum/victim)]"

/proc/make_transients()
	dead_tokens = list()
	var/list/all = list()
	for(var/i in 1 to 512)
		var/list/v = list("gcowners-payload", i)
		all += list(v)
		dead_tokens += ref(v)
	all.Cut()

/proc/t2()
	var/living = 0
	for(var/i in 1 to length(dead_tokens))
		var/list/v = locate(dead_tokens[i])
		if(islist(v) && length(v) == 2 && v[1] == "gcowners-payload" && v[2] == i)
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

/datum/retains_identity/Del()
	return

var/global/retained_ref

/proc/drop_retained()
	var/datum/retains_identity/value = new
	retained_ref = ref(value)

/proc/t5()
	var/datum/retains_identity/value = locate(retained_ref)
	return "[istype(value)]|[refcount(value) == 0x70000000]"

/obj/leaf
	var/datum/victim/port

var/global/datum/victim/queued_port
var/global/private_leaf_ref
var/global/aliased_leaf_ref
var/global/list/escaped_view
var/global/before_drop

/proc/make_leaf_views()
	queued_port = new
	var/obj/leaf/private_leaf = new
	private_leaf.port = queued_port
	private_leaf_ref = ref(private_leaf)
	private_leaf.overlays = list()
	private_leaf.overlays = list()
	private_leaf.underlays.Cut()
	private_leaf.filters = null
	private_leaf.vis_contents.Cut()
	length(private_leaf.vis_locs)
	var/obj/leaf/aliased_leaf = new
	aliased_leaf_ref = ref(aliased_leaf)
	escaped_view = aliased_leaf.vis_contents

/proc/drop_leaf_views()
	before_drop = "[islist(escaped_view)]|[istype(locate(aliased_leaf_ref), /obj/leaf)]"
	escaped_view = null

/proc/t6()
	return "[before_drop]|[!istype(locate(private_leaf_ref), /obj/leaf)]|[!istype(locate(aliased_leaf_ref), /obj/leaf)]|[refcount(queued_port)]"

/proc/t7()
	var/obj/first = new
	var/obj/second = new
	var/before_first = refcount(first)
	var/before_second = refcount(second)
	var/image/marker = image(null, first)
	var/attached_image_count = refcount(marker)
	var/attached = "[marker.loc == first]|[refcount(first) - before_first]"
	marker.loc = second
	var/moved = "[marker.loc == second]|[refcount(first) - before_first]|[refcount(second) - before_second]"
	marker.loc = null
	return "[attached]|[moved]|[isnull(marker.loc)]|[refcount(second) - before_second]|[attached_image_count - refcount(marker)]"

var/global/obj/blocker
var/global/base_blocker_count
var/global/mutable_blocker_count
var/global/resumed_blocker_count
var/global/nested_blocker_count
var/global/unwound_blocker_count
var/global/replaced_blocker_count

/proc/blocker_count()
	return refcount(blocker)

/proc/throw_with_operand()
	var/list/temporary = list()
	temporary += blocker
	temporary.Cut()
	// Both frames now retain the same RHS. Only the outer overlay still holds it.
	nested_blocker_count = blocker_count() - base_blocker_count
	throw "release operand"

/proc/make_mutable_overlay()
	blocker = new
	base_blocker_count = blocker_count()
	var/mutable_appearance/layers = new
	layers.overlays += blocker
	mutable_blocker_count = blocker_count() - base_blocker_count
	sleep(1)
	resumed_blocker_count = blocker_count() - base_blocker_count
	try
		throw_with_operand()
	catch
		unwound_blocker_count = blocker_count() - base_blocker_count
	// Replace this frame's retained operand without changing the overlay.
	var/list/other = list()
	other += "replace"
	replaced_blocker_count = blocker_count() - base_blocker_count

/proc/t8()
	return "[mutable_blocker_count]|[resumed_blocker_count]|[nested_blocker_count]|[unwound_blocker_count]|[replaced_blocker_count]|[blocker_count() - base_blocker_count]"

var/global/datum/scratch_target
var/global/scratch_base
var/global/scratch_nested
var/global/scratch_caught
var/global/scratch_parked
var/global/scratch_awake

/proc/scratch_count()
	return refcount(scratch_target) - scratch_base

/proc/scratch_child()
	var/list/temporary = list()
	temporary += scratch_target
	temporary.Cut()
	scratch_nested = scratch_count()
	throw "release child"

/proc/read_parked_scratch()
	set waitfor = 0
	sleep(1)
	scratch_parked = scratch_count()

/proc/park_scratch()
	scratch_target = new
	scratch_base = 0
	scratch_base = scratch_count()
	var/list/temporary = list()
	temporary += scratch_target
	temporary.Cut()
	try
		scratch_child()
	catch
		scratch_caught = scratch_count()
	read_parked_scratch()
	sleep(3)
	scratch_awake = scratch_count()

/proc/t9()
	return "[scratch_nested]|[scratch_caught]|[scratch_parked]|[scratch_awake]"

var/global/list/held_overlay
var/global/obj/layer_owner

/proc/replace_aliased_overlay()
	layer_owner = new(locate(1, 1, 1))
	layer_owner.overlays = list("one")
	held_overlay = layer_owner.overlays
	layer_owner.overlays = list("two")

/proc/t10()
	var/was_list = islist(held_overlay)
	var/old_len = length(held_overlay)
	held_overlay.Cut()
	var/cleared = !length(held_overlay)
	held_overlay = null
	return "[was_list]|[old_len]|[cleared]"

/obj/key_field
	var/datum/key

var/global/datum/object_key
var/global/key_owner_ref

/proc/drop_key_owner()
	object_key = new
	var/obj/key_field/owner = new
	owner.key = object_key
	key_owner_ref = ref(owner)

/proc/t11()
	return "[!istype(locate(key_owner_ref), /obj/key_field)]|[refcount(object_key)]"

/world/New()
	..()
	prepare_chain()
	sleep(2)
	var/chain_result = t1()
	drop_retained()
	make_transients()
	prepare_holders()
	make_leaf_views()
	make_mutable_overlay()
	park_scratch()
	replace_aliased_overlay()
	drop_key_owner()
	sleep(5)
	drop_leaf_views()
	sleep(2)
	text2file("T1=[chain_result]\nT2=[t2()]\nT3=[t3()]\nT4=[t4()]\nT5=[t5()]\nT6=[t6()]\nT7=[t7()]\nT8=[t8()]\nT9=[t9()]\nT10=[t10()]\nT11=[t11()]\n", "oracle_gcowners.txt")
