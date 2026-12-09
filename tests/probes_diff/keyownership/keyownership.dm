var/global/list/key_box
var/global/key_weak = ""
var/global/key_deleted = 0

/datum/key_subject
	Del()
		key_deleted++
		return ..()

/proc/make_key_box(mode)
	var/datum/key_subject/key = new
	key_weak = "\ref[key]"
	if(mode == 1)
		key_box = list(key)
	else
		key_box = mode == 2 ? list() : alist()
		key_box[key] = 123

/proc/read_key_count()
	var/datum/key_subject/key = locate(key_weak)
	return refcount(key)

/proc/clear_key_box()
	key_box = null

/proc/check_key_drop(mode)
	clear_key_box()
	key_deleted = 0
	make_key_box(mode)
	clear_key_box()
	return "[key_deleted]:[!isnull(locate(key_weak))]"

/proc/t1()
	make_key_box(1)
	return read_key_count()
/proc/t2()
	make_key_box(2)
	return read_key_count()
/proc/t3()
	make_key_box(3)
	return read_key_count()
/proc/t4()
	return check_key_drop(1)
/proc/t5()
	return check_key_drop(2)
/proc/t6()
	return check_key_drop(3)

/proc/t7()
    key_deleted = 0
    make_key_box(3)
    key_box.Cut()
    return "[key_deleted]:[!isnull(locate(key_weak))]"

/proc/t8()
    key_deleted = 0
    make_key_box(3)
    key_box.Remove(locate(key_weak))
    return "[key_deleted]:[!isnull(locate(key_weak))]"

/world/New()
	text2file("T1=[t1()]\nT2=[t2()]\nT3=[t3()]\nT4=[t4()]\nT5=[t5()]\nT6=[t6()]\nT7=[t7()]\nT8=[t8()]", "oracle_keyownership.txt")
