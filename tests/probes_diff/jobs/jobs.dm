#define RD(name) call_ext("rustdream", "byond:" + name)

var/global/trace = ""
var/global/first_job
var/global/failed_job
var/global/cancelled_job

/proc/leaf(job, label, indirect)
    var/status
    if(indirect)
        status = RD("rd_job_wait")(arglist(list(job)))
    else
        status = RD("rd_job_wait")(job)
    trace += "[label][status]"
    return status + 10

/proc/middle(job, label, indirect)
    var/value = leaf(job, label, indirect)
    trace += "m[value]"
    return value + 10

/proc/waiter(job, label, indirect)
    set waitfor = 0
    var/value = middle(job, label, indirect)
    trace += "w[value]|"

/proc/start_jobs()
    var/list/caps = RD("rd_caps")()
    var/list/stats = RD("rd_stats")()
    world.log << "JOB workers=[stats["workers"]] caps=[caps["job"]]"
    first_job = RD("rd_test_job")(15, 0)
    failed_job = RD("rd_test_job")(0, 1)
    cancelled_job = RD("rd_test_job")(1, 0)
    waiter(failed_job, "F", 1)
    waiter(first_job, "A", 0)
    waiter(first_job, "B", 1)
    waiter(cancelled_job, "C", 0)
    var/cancel = RD("rd_job_cancel")(cancelled_job)
    return "started:[cancel]:[trace]"

/proc/finish_jobs()
    if(RD("rd_job_poll")(cancelled_job) < 2)
        return "pending"
    var/status = RD("rd_job_wait")(first_job)
    var/progress = RD("rd_job_progress")(first_job)
    var/msg = RD("rd_job_error")(failed_job)
    var/already_done = RD("rd_job_cancel")(first_job)
    RD("rd_job_free")(first_job)
    var/stale = 0
    try
        RD("rd_job_poll")(first_job)
    catch(var/exception/e)
        stale = findtext(e.name, "stale job handle") > 0
    RD("rd_job_free")(failed_job)
    RD("rd_job_free")(cancelled_job)
    var/list/stats = RD("rd_stats")()
    return "done:[trace][status],[progress],[msg],[already_done],[stale],[stats["bytes_reserved"]]"

/proc/hidden_test()
    try
        RD("rd_test_job")(0, 0)
    catch(var/exception/e)
        return e.name
    return "unexpected success"
