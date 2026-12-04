/client
	var/custom_flag = 123
	var/custom_name = "hello"

/obj/arg_color
	color = list(1,0,0, 0,1,0, 0,0,1)

/datum/arg_plain
	var/value = 11

/datum/arg_custom
	var/seen
	New(a, b)
		seen = "[a],[b]"

/obj/arg_plain

// @cov ref:/proc/initial
/proc/t1()
	var/obj/arg_color/a = new
	var/list/c1 = initial(a.color)
	if(islist(c1))
		c1[1] = 9
	var/list/c2 = initial(a.color)
	return "[islist(c1)]|[islist(c2) ? c2[1] : "null"]"

// @cov ref:/proc/initial
/proc/t2()
	return "[initial(/client::custom_flag)]|[initial(/client::custom_name)]"

/proc/construct(type, L)
	try
		var/datum/d = new type(arglist(L))
		if(istype(d, /datum/arg_custom))
			var/datum/arg_custom/c = d
			return c.seen
		return "ok"
	catch(var/exception/e)
		return "EX:[e.name]"

// @cov ref:/proc/arglist
/proc/t3()
	return "[construct(/datum/arg_plain,list())]|[construct(/datum/arg_plain,list(1))]|[construct(/obj/arg_plain,list())]"

// @cov ref:/proc/arglist
/proc/t4()
	return "[construct(/datum/arg_custom,list())]|[construct(/datum/arg_custom,list(1,"b"=9))]|[construct(/datum/arg_custom,null)]"

/proc/resize_args(a, b)
	var/list/L = args
	var/result = ""
	try
		L.len = 3
		result += "ok"
	catch(var/exception/e)
		result += "EX:[e.name]"
	L[1] = 17
	return "[result]|[L.len]|[a],[b]"

// @cov ref:/proc/var/args
/proc/t5()
	return resize_args(2, 3)

/proc/args_methods(a, b)
	var/list/L = args
	var/list/results = list()
	try
		L.Add(3)
		results += "add:ok"
	catch(var/exception/e1)
		results += e1.name
	try
		L.Cut()
		results += "cut:ok"
	catch(var/exception/e2)
		results += e2.name
	try
		L[3] = 5
		results += "index:ok"
	catch(var/exception/e3)
		results += e3.name
	try
		L.len = L.len
		results += "same:ok"
	catch(var/exception/e4)
		results += e4.name
	return jointext(results, "|")

// @cov ref:/proc/var/args
/proc/t6()
	return args_methods(1, 2)

// @cov ref:/proc/arglist
/proc/t7()
	return "[construct(/datum/arg_custom,42)]|[construct(/datum/arg_plain,null)]"

