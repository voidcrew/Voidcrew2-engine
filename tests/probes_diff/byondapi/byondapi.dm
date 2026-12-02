// byondapi: call_ext("lib", "byond:fn") against the test library in lib/ (built by
// prepare.ps1: byondapi_test.dll for dd.exe, byondapi_test64.dll for rustyond).
// Each /proc/tN is one check; its return value is compared with dd.exe's.
//
// dd.exe raises a failing Byondapi call made during call_ext() as a runtime error at
// the call_ext() site (it unwinds through the library), so the cN() helpers catch it.

#define LIB "byondapi_test"
#define API(f) call_ext(LIB, "byond:" + f)
#define AWAIT(f) call_ext(LIB, "byond,await:" + f)

/world
	name = "byondapi probe"
	tick_lag = 1
	maxx = 3
	maxy = 3
	maxz = 1

/datum/thing
	var/foo = 3
	var/list/bag

/datum/thing/New(f)
	if (f)
		foo = f

/datum/thing/proc/add(a, b)
	return a + b + foo

/datum/thing/proc/fails()
	var/list/L = null
	return L[1]

/datum/thing/proc/sleeper()
	. = 5
	sleep(1)
	return 6

/obj/o
	name = "probe obj"

/proc/gadd(a, b)
	return a * 100 + b

/proc/fmt(v)
	if (isnull(v))
		return "null"
	if (istext(v))
		return "\"[v]\""
	if (islist(v))
		var/list/L = v
		var/list/parts = list()
		for (var/x in L)
			parts += fmt(x)
		return "list([jointext(parts, ",")])"
	if (istype(v, /datum) || istype(v, /atom))
		return "obj([v:type])"
	return "[v]"

/proc/c0(f)
	try
		return fmt(API(f)())
	catch (var/exception/e)
		return "caught [e.name]"

/proc/c1(f, a)
	try
		return fmt(API(f)(a))
	catch (var/exception/e)
		return "caught [e.name]"

/proc/c2(f, a, b)
	try
		return fmt(API(f)(a, b))
	catch (var/exception/e)
		return "caught [e.name]"

/proc/c3(f, a, b, c)
	try
		return fmt(API(f)(a, b, c))
	catch (var/exception/e)
		return "caught [e.name]"

/proc/t1()
	var/datum/thing/D = new
	var/list/L = list(1)
	return "[API("echo")(5)]|[API("echo")("hi")]|[isnull(API("echo")(null))]|[API("echo")(D) == D]|[API("echo")(L) == L]|[API("echo")(/datum/thing)]|[API("echo")(world) == world]|[API("argcount")()]|[API("argcount")(1, 2, 3, 4, 5, 6, 7, 8, 9)]"

/proc/t2()
	var/datum/thing/D = new
	var/obj/o/O = new(locate(1, 1, 1))
	var/mob/M = new
	var/area/A = locate(/area)
	var/turf/T = locate(1, 1, 1)
	// Not /list: rustyond's /list type path shares the list tag (docs/RUNTIME-STATUS.md).
	return API("kinds")(null, 0, 1, "", "x", list(), D, world, /datum/thing, T, O, M, A, /obj/o, /proc/gadd, 'byondapi.dm', /mob)

/proc/t3()
	return API("nums")(1.5, -2, null, "x", 1e30)

/proc/t4()
	var/datum/thing/D = new
	var/obj/o/O = new
	return API("tostr")(1.5, "abc", null, D, O, list(1), /datum/thing, world, 1e7, "")

/proc/t5()
	return API("strids")()

/proc/t6()
	var/datum/thing/D = new
	var/turf/T = locate(2, 3, 1)
	return "[c2("readvar", D, "foo")]|[c2("readvar", D, "nonexistent")]|[c2("readvar_id", D, "foo")]|[c2("readvar", world, "maxx")]|[c2("readvar", T, "y")]|[c2("readvar", D, "type")]|[c2("readvar", list(1, 2), "len")]|[c2("readvar", null, "x")]|[c2("readvar", 3, "x")]|[c2("readvar", "text", "len")]"

/proc/t7()
	var/datum/thing/D = new
	var/a = c3("writevar", D, "foo", 7)
	var/b = D.foo
	var/c = c3("writevar", D, "nonexistent", 1)
	var/d = c3("writevar_id", D, "foo", 8)
	var/e = D.foo
	var/list/L = list(1, 2, 3)
	var/f = c3("writevar", L, "len", 1)
	var/g = c3("writevar", null, "x", 1)
	return "[a]|[b]|[c]|[d]|[e]|[f]|[L.len]|[g]"

/proc/t8()
	var/datum/thing/D = new
	return "[c3("callproc", D, "add", 2)]|[c2("callproc", D, "missing")]|[c3("callproc_id", D, "add", 1)]|[c2("callproc", D, "fails")]|[c2("callproc", null, "add")]"

/proc/t9()
	return "[c3("callglobal", "gadd", 4, 5)]|[c3("callglobal", "/proc/gadd", 4, 5)]|[c1("callglobal", "nope")]|[c3("callglobal_id", "gadd", 1, 2)]"

/proc/t10()
	var/datum/thing/A = API("newobj")(/datum/thing, 5)
	var/datum/thing/B = API("newobj")("/datum/thing")
	var/datum/thing/E = API("newarglist")(/datum/thing, list(9))
	var/obj/o/O = API("newobj")(/obj/o, locate(2, 2, 1))
	return "[fmt(A)] [A:foo]|[fmt(B)] [B:foo]|[c1("newobj", null)]|[c1("newobj", "/nonexistent/type")]|[fmt(E)] [E:foo]|[fmt(O)] [O.x],[O.y]"

/proc/t11()
	return fmt(API("mklist")(1, "a", null))

/proc/t12()
	return "[c1("readlist", list(1, 2, "x"))]|[c1("readlist", list())]|[c1("readlist", list("a" = 1, "b" = 2))]|[c1("readlist", 5)]|[c1("readlist", null)]"

/proc/t13()
	return "[c1("readassoc", list("a" = 1, "b", 3))]|[c1("readassoc", list())]|[c1("readassoc", 5)]"

/proc/t14()
	var/list/L = list(1, 2, 3)
	var/r = API("writelist")(L, 5, 6)
	var/list/M = list("a" = 1)
	var/r2 = API("writelist")(M, "z")
	return "[fmt(r)] [fmt(L)]|[fmt(r2)] [fmt(M)] [fmt(M["a"])]|[c2("writelist", 4, 1)]"

/proc/t15()
	var/list/L = list(10, 20)
	var/list/K = list("k" = 4)
	var/a = c2("listget", L, 2)
	var/b = c2("listget", K, "k")
	var/c = c2("listget", L, 5)
	var/d = c3("listset", L, 1, 99)
	var/e = c3("listset", L, "new", 1)
	var/f = c2("listget", K, "missing")
	var/g = c2("listget", 5, 1)
	var/h = c3("listset", L, 7, 1)
	return "[a]|[b]|[c]|[d]|[e] [fmt(L)] [fmt(L["new"])]|[f]|[g]|[h]"

/proc/t16()
	return "[c1("length", "hello")]|[c1("length", list(1, 2))]|[c1("length", 5)]|[c1("length", null)]"

/proc/t17()
	var/datum/thing/D = new
	var/obj/o/O = new(locate(3, 3, 1))
	return "[API("locatein")(/datum/thing, list(D)) == D]|[istype(API("locatein")(/obj/o), /obj/o)]|[c2("locatein", /datum/thing, list())]|[c1("locatein", "/obj/o")]|[c2("locatein", /obj/o, 5)]"

/proc/t18()
	return "[API("locatexyz")(2, 2, 1) == locate(2, 2, 1)]|[c3("locatexyz", 9, 9, 9)]|[c3("locatexyz", 0, 1, 1)]"

/proc/t19()
	var/list/B = API("block")(1, 1, 1, 2, 2, 1)
	var/list/C = block(1, 1, 1, 2, 2, 1)
	var/same = B.len == C.len + 1
	for (var/i in 1 to C.len)
		if (B[i + 1] != C[i])
			same = 0
	return "[B[1]] [same]|[fmt(API("block")(5, 5, 5, 6, 6, 6))]|[fmt(API("block")(2, 2, 1, 1, 1, 1))]"

/proc/t20()
	var/datum/thing/D = new
	return "[API("istype")(D, "/datum/thing")][API("istype")(D, "/datum")][API("istype")(D, "/obj")][API("istype")(D, "/datum/nonexistent")][API("istype")(5, "/datum")][API("istype")(list(), "/list")][API("istype")(locate(1, 1, 1), "/turf")]"

/proc/t21()
	var/obj/o/O = new(locate(2, 3, 1))
	var/obj/o/P = new
	return "[c1("xyz", locate(3, 2, 1))]|[c1("xyz", O)]|[c1("xyz", new /datum/thing)]|[c1("xyz", P)]|[c1("xyz", 5)]"

/proc/t22()
	var/obj/o/O = new(locate(2, 3, 1))
	O.step_x = 5
	O.step_y = 7
	O.bound_x = 2
	O.bound_width = 20
	var/obj/o/P = new
	var/list/out = list(c1("pixloc", locate(1, 1, 1)), c1("pixloc", O), c1("pixloc", new /datum/thing), c1("pixloc", P))
	for (var/d in list(0, 1, 2, 4, 8, 5, 6, 9, 10, 3))
		out += c2("boundpixloc", O, d)
	return jointext(out, "|")

/proc/t23()
	var/datum/thing/D = new
	var/a = refcount(D)
	var/b = API("refcount")(D)
	var/c = API("increfs")(D)
	return "[a] [fmt(b)] [fmt(c)] [c1("refcount", 5)] [c1("refcount", "s")]"

/proc/t24()
	var/datum/thing/D = new
	return "[API("testref")(D)]|[API("testref")(list())]|[API("testref")("s")]|[API("testref")(5)]|[API("testref")(null)]|[API("testref")(new /obj/o)]"

/proc/t25()
	var/datum/thing/D = new
	return "[API("equals")(1, 1)][API("equals")("a", "a")][API("equals")(D, D)][API("equals")(D, new /datum/thing)][API("equals")(1, "1")][API("equals")(null, 0)][API("equals")(null, null)]"

/proc/t26()
	return API("version")()

/proc/t27()
	return c1("crash", "boom")

/proc/t28()
	var/list/L = list()
	var/x = c3("writevar", L, "len", -1)
	return "[x] [L.len]"

/proc/t29()
	var/datum/thing/D = new
	D.foo = 41
	return c2("threadsync", D, "foo")

// byond,await: t37-t40. dd.exe 516.1667 resumes the awaiting proc with the
// Byond_Return value, but the first proc return after the resume returns one level too
// many: the returning proc's caller ends at once with its own `.`. When the awaiting
// proc returns first, its caller is skipped; when it calls a proc first, it ends itself
// when that call returns. A chain whose extra return reaches the oracle's world/New
// would end world/New, so each chain runs spawned under aw_top() and the check sleeps
// until it is done.

/proc/t31()
	return c0("no_such_function")

/proc/t32()
	try
		call_ext("no_such_library_zz", "byond:f")()
		return "no error"
	catch (var/exception/e)
		return "caught [e.name]"

/proc/t33()
	var/datum/thing/D = new
	return c2("callproc", D, "sleeper")

// No try around the call: dd.exe reports the error as a runtime error in the proc
// that ran call_ext() and ends that proc there (its caller gets null). rustyond lets
// the library function run on to its return first (byondapi.rs, "deferred abort").
var/t34_after = 0

/proc/t34_inner()
	var/datum/thing/D = new
	t34_after = 0
	var/a = API("readvar")(D, "nonexistent")
	t34_after = 1
	return "continued [a]"

/proc/t34()
	var/r = t34_inner()
	return "[fmt(r)] after=[t34_after]"

/proc/t35()
	return API("tostr")(1/3, 123456789, 1e20, 0.1, 1e-5, 16777217, -0.5, 1#INF, -1#INF, 100, 1234567)

/proc/t36()
	var/datum/thing/D = new
	var/list/L = list(1, 2)
	return "[c2("readvar", D, "vars") == D.vars]|[c2("readvar", L, "len")]|[c2("readvar", world, "nonexistent_world_var")]"

var/list/aw_log

/proc/aw_note(t)
	aw_log += "[t]"
	return 555

/proc/aw_inner(kind, post)
	. = 99
	var/r = AWAIT(kind)(1, 2)
	if (post == "ret")
		aw_log += "ret [r]"
		return r + 200
	if (post == "nested")
		. = r + 100
		var/q = aw_note2()
		aw_log += "q=[fmt(q)]"
		return r
	aw_note("resumed [r]")
	aw_log += "after call"
	return r

/proc/aw_note2()
	aw_note("in note2")
	return 444

/proc/aw_outer(kind, post)
	var/r = aw_inner(kind, post)
	aw_log += "outer got [fmt(r)]"
	return r

/proc/aw_top(kind, post)
	var/r = aw_outer(kind, post)
	aw_log += "top got [fmt(r)]"

/proc/aw_go(kind, post)
	aw_log = list()
	spawn(0)
		aw_top(kind, post)
	return "started"

/proc/aw_read()
	return jointext(aw_log, "|")

// A tick for the rustyond --exec-seq chains (run_diff.ps1 seqSpecs).
/proc/aw_tick()
	return ""

// Each await check starts its chain, sleeps, and reads the log. On rustyond the
// harness runs them as go, tick..., read chains, since --exec does not wait for sleeps.
/proc/aw_go37()
	return aw_go("aw_now", "call")
/proc/t37()
	aw_go37()
	sleep(5)
	return aw_read()

/proc/aw_go38()
	return aw_go("aw_thread_plain", "ret")
/proc/t38()
	aw_go38()
	sleep(5)
	return aw_read()

/proc/aw_go39()
	return aw_go("aw_thread", "nested")
/proc/t39()
	aw_go39()
	sleep(5)
	return aw_read()

/proc/aw_go40()
	return aw_go("aw_thread_async", "call")
/proc/t40()
	aw_go40()
	sleep(5)
	return aw_read()

/proc/aw_go44()
	return aw_go("aw_kind", "call")
/proc/t44()
	aw_go44()
	sleep(5)
	return aw_read()

// Calls on a forged reference (TestRef reports these invalid, t24).
/proc/t41()
	var/list/out = list()
	for (var/ty in list(0x21, 0x02, 0x0F))
		var/list/row = list()
		for (var/op in 0 to 8)
			// Byond_XYZ on a forged obj ref succeeds in dd.exe (it reads an unused obj
			// slot); rustyond fails it as for any other dead ref. Not checked.
			if (ty == 0x02 && op == 7)
				continue
			row += c2("badref", ty, op)
		out += jointext(row, ",")
	return jointext(out, "#")

// Worker-thread calls (lib thread_start): ReadVar (t42), a blocking ThreadSync (t45)
// and a non-blocking ThreadSync whose callback runs later on the server thread (t46).
var/datum/thing/thread_obj

/proc/th_go(mode)
	thread_obj = new /datum/thing(12)
	API("thread_start")(thread_obj, mode)
	return "started"

/proc/th_read()
	return API("thread_result")()

// Waits until the worker thread has logged `parts` lines (up to 10 s), so a loaded
// machine doesn't read the log before the thread is done.
/proc/th_wait(parts)
	var/r = th_read()
	for(var/i in 1 to 100)
		if(r && length(splittext(r, "|")) >= parts)
			break
		sleep(1)
		r = th_read()
	return r

/proc/th_go42()
	return th_go(0)
/proc/t42()
	th_go42()
	return th_wait(1)

/proc/th_go45()
	return th_go(1)
/proc/t45()
	th_go45()
	return th_wait(1)

/proc/th_go46()
	return th_go(2)
/proc/t46()
	th_go46()
	return th_wait(2)

// WriteList on special lists: a vars list can't be cut; overlays take the value.
// (dd.exe also refuses a non-verb on an atom's verbs list, "wrong type of value for
// list"; rustyond doesn't, docs/RUNTIME-STATUS.md.)
/proc/t43()
	var/datum/thing/D = new
	var/obj/o/O = new
	return "[c2("writelist", D.vars, 1)]|[c2("writelist", O.overlays, 1)]|[length(O.overlays)]"

/proc/t47()
	var/obj/old_parent = new(locate(1, 1, 1))
	var/obj/new_parent = new(locate(1, 1, 1))
	var/obj/child = new(locate(1, 1, 1))
	old_parent.vis_contents += child
	var/list/view = child.vis_locs
	var/before = refcount(old_parent)
	var/result = c2("writelist", view, new_parent)
	return "[result]|[length(view)]|[view[1] == new_parent]|[length(old_parent.vis_contents)]|[child in new_parent.vis_contents]|[refcount(old_parent) - before]"
