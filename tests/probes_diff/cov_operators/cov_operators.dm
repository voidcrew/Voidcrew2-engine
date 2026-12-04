#define DEBUG
#define COV_NUM 42
#define COV_TEMP 99
#undef COV_TEMP

var/global/cov_g = 10
var/global/const/COV_GC = 77
var/global/cov_wait_log = ""

/datum/cov_op_box
	var/v = 5
	var/tmp/t = 12
	var/const/c = 33
	var/static/s = 100
	var/final/f = 7
	var/list/items = list("a" = 1, "b" = 2)

	proc/add_v(n)
		. = v + n

	proc/self_fact(n)
		if (n <= 1)
			return 1
		return n * .(n - 1)

	proc/operator+(other)
		return v + (istype(other, /datum/cov_op_box) ? other:v : other)

	proc/operator-(other)
		return v - other

	proc/operator*(other)
		return v * other

	proc/operator[](k)
		return items[k]

	proc/operator[]=(k, val)
		items[k] = val

	proc/operator+=(other)
		v += other
		return src

	proc/operator<=>(other)
		return v - other

	proc/operator""()
		return "BOX([v])"

/datum/cov_op_sub
	parent_type = /datum/cov_op_box
	v = 20

	add_v(n)
		return ..(n) + 100

/datum/cov_op_callee
	var/name = "orig"
	proc/inner(a, b)
		var/c_name = callee.name
		var/c_src = (callee.src == src)
		var/c_proc = "[callee.proc]"
		var/c_args = "[callee.args[1]],[callee.args[2]]"
		var/c_caller = callee.caller ? "[callee.caller.proc]" : "none"
		return "[c_name]|[c_src]|[c_proc]|[c_args]|[c_caller]"

	proc/outer()
		return inner(3, 4)

	proc/check_meta()
		var/ct = "[callee.type]"
		var/ci = istype(callee, /callee)
		name = "orig"
		var/err = 0
		var/c_dyn = callee
		try
			c_dyn:name = "mut"
		catch(var/exception/e)
			err = 1
		return "[ct]|[ci]|err=[err]|src_name=[name]"

/mob/cov_verb_meta
	verb/v_meta()
		set name = "Meta Verb"
		set category = "MetaCat"
		set desc = "Meta Desc"
		set hidden = 1
		set instant = 1
		set popup_menu = 0
		set src in view(1)
		return 1

/proc/cov_waitfor_zero()
	set waitfor = 0
	cov_wait_log += "A"
	sleep(1)
	cov_wait_log += "B"
	return 11

/proc/cov_global_helper(x)
	return x + 1

/proc/cov_args_mut(a, b)
	args[1] = a * 10
	return "[a]|[args[1]]|[args.len]|[b]"

// @cov ref:/operator/%2e ref:/proc/var/src
/proc/t1()
	var/datum/cov_op_box/b = new
	return "[b.v]|[b.add_v(3)]|[b.self_fact(4)]"

// @cov ref:/operator/%3f%2e ref:/operator/%3f[]
/proc/t2()
	var/datum/cov_op_box/b = new
	var/datum/cov_op_box/n = null
	var/list/L = list(10, 20)
	var/list/NL = null
	return "[b?.v]|[isnull(n?.v)]|[b?.add_v(2)]|[isnull(n?.add_v(2))]|[L?[2]]|[isnull(NL?[2])]"

// @cov ref:/operator/%3f ref:/operator/%3c%3e ref:/operator/||=
/proc/t3()
	var/a = 1 ? "T" : "F"
	var/b = 0 ? "T" : "F"
	var/c = (3 <> 4)
	var/d = (3 <> 3)
	var/x = 0
	x ||= 7
	var/y = 5
	y ||= 9
	return "[a]|[b]|[c]|[d]|[x]|[y]"

// @cov ref:/operator/::
/proc/t4()
	var/datum/cov_op_sub/s = new
	return "[/datum/cov_op_box::v]|[/datum/cov_op_sub::v]|[s.add_v(5)]|[::cov_global_helper(9)]|[/datum/cov_op_box::s]"

// @cov ref:/operator/%3f:
/proc/t5()
	var/datum/cov_op_box/b = new
	var/n = null
	return "[b?:v]|[isnull(n?:v)]|[b?:add_v(4)]|[isnull(n?:add_v(4))]"

// @cov ref:/operator/%3c%3c ref:/operator/%3e%3e ref:/operator/%3c%3c/output
/proc/t6()
	var/s1 = 1 << 4
	var/s2 = 32 >> 2
	var/p = "cov_op_out.txt"
	if (fexists(p))
		fdel(p)
	var/f = file(p)
	f << "hello"
	var/txt = file2text(p)
	fdel(p)
	return "[s1]|[s2]|[trimtext(txt)]"

// @cov ref:/operator/overload
/proc/t7()
	var/datum/cov_op_box/b = new
	b.v = 10
	b["k"] = 99
	var/r1 = b + 5
	var/r2 = b - 3
	var/r3 = b * 2
	var/r4 = b["k"]
	b += 4
	var/r5 = (b <=> 10)
	var/r6 = "[b]"
	return "[r1]|[r2]|[r3]|[r4]|[b.v]|[r5]|[r6]"

// @cov ref:/proc/for
/proc/t8()
	var/sum = 0
	for (var/i in 1 to 10 step 2)
		sum += i
	var/list/L = list("a" = 1, "b" = 2, "c" = 3)
	var/kv = ""
	for (var/k, v in L)
		kv += "[k]=[v];"
	var/list/mix = list(new /datum/cov_op_box, new /datum/cov_op_sub, "str")
	var/subs = 0
	for (var/datum/cov_op_sub/x in mix)
		subs++
	return "[sum]|[kv]|[subs]"

// @cov ref:/dm/null ref:/var/tmp ref:/var/final ref:/var/global
/proc/t9()
	var/datum/cov_op_box/b = new
	var/n = null
	var/n_checks = "[isnull(n)]|[n == 0]|[n == ""]"
	var/tmp_saved = "[issaved(b.v)]|[issaved(b.t)]|[issaved(b.c)]|[issaved(b.s)]"
	var/fin = b.f
	cov_g = 25
	return "[n_checks]|[tmp_saved]|[fin]|[cov_g]"

// @cov ref:/var/const ref:/proc/var/global
/proc/t10()
	cov_g = 25
	var/g_err = 0
	try
		global.vars["COV_GC"] = 88
	catch(var/exception/e)
		g_err = 1
	return "g_err=[g_err]|val=[COV_GC]|gvar=[global.vars["cov_g"]]"

// @cov ref:/proc/set/waitfor
/proc/t11()
	cov_wait_log = ""
	var/r = cov_waitfor_zero()
	cov_wait_log += "C"
	return "[r]|[cov_wait_log]"

// @cov ref:/proc/var/args ref:/proc/var/usr
/proc/t12()
	return "[cov_args_mut(2, 3)]|[isnull(usr)]"

// @cov ref:/proc/var/callee
/proc/t13()
	var/datum/cov_op_callee/c = new
	return c.outer()

// @cov ref:/proc/set ref:/verb/set/name ref:/verb/set/category ref:/verb/set/desc
/proc/t14()
	var/p = /mob/cov_verb_meta/verb/v_meta
	return "[p:name]|[p:category]|[p:desc]"

// @cov ref:/proc/set ref:/verb/set/hidden ref:/verb/set/instant ref:/verb/set/popup_menu ref:/verb/set/src
/proc/t15()
	var/mob/cov_verb_meta/m = new
	return "vlen=[m.verbs.len]|has=[/mob/cov_verb_meta/verb/v_meta in m.verbs]"

// @cov ref:/dm/preprocessor/define ref:/dm/preprocessor/undef ref:/dm/preprocessor/ifdef ref:/dm/preprocessor/ifndef ref:/dm/preprocessor/if ref:/dm/preprocessor/elif ref:/dm/preprocessor/else ref:/dm/preprocessor/endif ref:/dm/preprocessor/include ref:/dm/preprocessor/__line__ ref:/dm/preprocessor/__file__ ref:/dm/preprocessor/__proc__ ref:/dm/preprocessor/__implied_type__ ref:/dm/preprocessor/dm_version ref:/dm/preprocessor/dm_build
/proc/t16()
	var/res = "[COV_NUM]"
#ifdef COV_TEMP
	res += "|BAD_UNDEF"
#else
	res += "|OK_UNDEF"
#endif
#ifndef COV_MISSING
	res += "|OK_IFNDEF"
#endif
#if COV_NUM == 1
	res += "|BAD_IF"
#elif COV_NUM == 42
	res += "|OK_ELIF"
#else
	res += "|BAD_ELSE"
#endif
	var/datum/cov_op_box/b = new __IMPLIED_TYPE__()
	res += "|[b.type]|line=[__LINE__ > 0]|file=[findtext(__FILE__, "cov_operators") > 0]|proc=[__PROC__]|ver=[DM_VERSION >= 515]|bld=[DM_BUILD > 0]"
	return res

// @cov ref:/var/const
/proc/t17()
	var/datum/cov_op_box/b = new
	var/c_err = 0
	try
		b.vars["c"] = 99
	catch(var/exception/e)
		c_err = 1
	return "c_err=[c_err]|val=[b.c]|via=[b.vars["c"]]"

// @cov ref:/var/global ref:/datum/var/vars
/proc/t18()
	var/datum/cov_op_box/b1 = new
	var/datum/cov_op_box/b2 = new
	b1.s = 200
	var/via_vars = b2.vars["s"]
	b1.vars["s"] = 300
	return "via=[via_vars]|b1=[b1.s]|b2=[b2.s]"

// @cov ref:/proc/var/callee
/proc/t19()
	var/datum/cov_op_callee/c = new
	return c.check_meta()
