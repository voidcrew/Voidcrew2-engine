// assemble.py appends the actual DM branches from the requested game revision.
#define DEBUG
#define NONE 0
#define QDELETED(X) isnull(X)
#define PROC_REF(X) (nameof(.proc/##X))
#define START_PROCESSING(S, X)
#define COMSIG_MOB_LOGIN "mob_login"
#define COMSIG_MOB_LOGOUT "mob_logout"
#define CONFIG_GET(X) forbid_all_profiling
#define SCHEMA_VERSION "version"
#define LOG_CATEGORY_SCHEMA_VERSION_NOT_SET "unset"
#define isdatum(X) istype(X, /datum)

var/global/datum/config/config = new
var/global/forbid_all_profiling = FALSE
var/global/diagnostic_case
var/global/client_test_done = FALSE

/world
	maxx = 3
	maxy = 3
	maxz = 1
	sleep_offline = FALSE

/datum/config
	var/loaded = TRUE

/datum
	var/list/_listen_lookup
	var/list/_signal_procs

/datum/proc/serialize_list(options, semvers)
	return list()

/proc/semver_to_list(version)
	return version

/proc/pass()
	return

/proc/trace(message)
	text2file(message, "trace.txt")

/proc/log_signal(message)
	trace("override")

/world/Error(exception/E)
	var/summary = E.name
	var/pos = findtext(summary, "%//%")
	if(pos)
		summary = copytext(summary, 1, pos)
	// The overlay diagnostic lists every appearance after the first line.
	pos = findtext(summary, "\n")
	if(pos)
		summary = copytext(summary, 1, pos)
	if(findtext(summary, "list index out of bounds"))
		summary = "list index out of bounds"
	trace("error [diagnostic_case] [summary]")

/datum/hud
	var/mob/mymob

/atom/movable/screen
	var/datum/hud/hud

/atom/movable/screen/proc/Initialize(mapload, datum/hud/hud_owner)
	hud = hud_owner

/atom/movable/screen/screentip
	var/hits = 0

/atom/movable/screen/screentip/proc/update_view()
	return

/atom/movable/screen/screentip/proc/update_fallback()
	return

/atom/movable/screen/screentip/proc/on_connection_changed(datum/source)
	hits++
	return TRUE

/mob/dead/observer
	name = "fixture observer"
/mob/dead/new_player
	name = "fixture lobby"
/mob/living/carbon/human
	name = "fixture human"

/datum/job/crew
/datum/outfit/job
	var/jobtype
/datum/outfit/job/crew
	jobtype = /datum/job/crew
/datum/outfit/job/crew/inherited
/datum/outfit/centcom/ert/marine/medic
/datum/ship_upgrade_module
	var/list/job_slots_add
/obj/item/robot_model

/datum/response
	var/errored = TRUE
	var/status_code = 0
	var/error = "fixture refused connection"

/proc/overlays2text(list/overlays)
	return ""

/proc/mutable_appearance(icon)
	return new /mutable_appearance(icon)

/obj/proc/add_overlay(overlay)
	overlays += overlay

/world/New()
	..()
	diagnostic_case = "screentip"
	var/datum/hud/h = new
	var/list/mob_types = list(/mob/dead/observer, /mob/dead/observer, /mob/dead/new_player, /mob/living/carbon/human)
	for(var/mob_type in mob_types)
		h.mymob = new mob_type
		var/atom/movable/screen/screentip/tip = new
		tip.Initialize(FALSE, h)
		h.mymob._SendSignal(COMSIG_MOB_LOGIN, list(h.mymob))
		h.mymob._SendSignal(COMSIG_MOB_LOGOUT, list(h.mymob))
		trace("screentip [mob_type] callbacks [tip.hits]")

	diagnostic_case = "ship"
	var/datum/ship_upgrade_module/lab = new /datum/ship_upgrade_module/workshop_bogatyr_microbiological_lab
	check_ship_rows(list(list("outfit"=/datum/outfit/job/crew/inherited)) + lab.job_slots_add)
	diagnostic_case = "tts"
	check_tts_response(new /datum/response)
	diagnostic_case = "lobby"
	last_music()
	text2file("old.ogg\nnext.ogg", "data/last_round_lobby_music.txt")
	last_music()
	diagnostic_case = "profile allowed"
	read_profiles()
	diagnostic_case = "profile forbidden"
	forbid_all_profiling = TRUE
	read_profiles()
	diagnostic_case = "missing key"
	check_ban_key(null)
	diagnostic_case = "empty serialized child"
	var/datum/log_holder/holder = new
	var/list/result = holder.recursive_jsonify(list("child"=list()), list())
	trace("serialized remaining [length(result)]")
	diagnostic_case = "parallax cap"
	var/obj/layer = new
	for(var/i in 1 to 120)
		var/mutable_appearance/a = new
		a.pixel_x = i
		layer.overlays += a
	layer.check_overlays()
	trace("overlays after cap [length(layer.overlays)]")
	diagnostic_case = "empty viewport"
	empty_viewport_reply()

	if(world.params["player"])
		diagnostic_case = "connected viewport"
		for(var/tick in 1 to 100)
			if(client_test_done)
				break
			sleep(1)
		trace("viewport complete [client_test_done]")
	shutdown()

/mob/Login()
	..()
	client.viewport_reply()
	client_test_done = TRUE
