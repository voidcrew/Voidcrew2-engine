var/global/index_weak = ""
var/global/index_deleted = 0
var/global/index_seen = ""
var/global/index_error_text = ""

/datum/index_subject
    var/value = 1
    Del()
        index_deleted++
        return ..()

/proc/index_subject()
    var/datum/index_subject/value = new
    index_weak = "\ref[value]"
    return value

/proc/index_observe()
    var/datum/force = new
    var/forced = refcount(force)
    var/datum/index_subject/value = locate(index_weak)
    return "[istype(value, /datum/index_subject)]:[istype(value, /datum/index_subject) ? refcount(value) : 0]:[index_deleted]:[forced > 0]"

/datum/index_operator
    proc/operator[](key)
        return index_observe()
    proc/operator[]=(key, value)
        index_seen = index_observe()

/world/Error(exception/E)
    index_error_text = E.name
    index_seen = index_observe()

/proc/t1()
    index_deleted = 0
    var/list/container = list(index_subject())
    var/key = container[1]
    container = null
    key = null
    return "[index_observe()]:[index_deleted]"

/proc/t2()
    index_deleted = 0
    var/datum/index_operator/container = new
    container[1] = index_subject()
    return "[index_seen]:[index_deleted]"

/proc/index_failing_write()
    var/list/container = list()
    container[1] = index_subject()

/proc/t3()
    index_deleted = 0
    index_failing_write()
    return "[index_seen]:[index_deleted]"

/proc/t4()
    index_deleted = 0
    var/datum/index_operator/container = new
    return container[index_subject()]

/proc/index_failing_null_write()
    var/container
    container[1] = index_subject()

/proc/t5()
    index_deleted = 0
    index_failing_null_write()
    return "[index_seen]:[index_deleted]:[index_error_text]"

/proc/t6()
    index_deleted = 0
    try
        var/list/container = list()
        container[1] = index_subject()
    catch
        index_seen = index_observe()
    return "[index_seen]:[index_deleted]"

/proc/index_failing_named_write()
    var/container
    container["key"] = index_subject()

/proc/t7()
    index_deleted = 0
    index_failing_named_write()
    return "[index_seen]:[index_deleted]:[index_error_text]"

/world/New()
    text2file("T1=[t1()]\nT2=[t2()]\nT3=[t3()]\nT4=[t4()]\nT5=[t5()]\nT6=[t6()]\nT7=[t7()]", "oracle_indexroots.txt")
