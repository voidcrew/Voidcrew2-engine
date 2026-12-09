// json_encode parity: ASCII escaping, control chars, depth limit 20, JSON_STRICT,
// numeric special keys, .vars proxies, filters, vectors, and pretty printing.

/datum/je_box
	var/a = 1
	var/b = "hi"
	var/list/c = null

/obj/je_obj
	name = "je box"

/proc/je_nan()
	var/x = 1.#INF
	return x - x

/proc/je_inf()
	return 1.#INF

/proc/je_try(val, flags)
	try
		return "ok:[json_encode(val, flags)]"
	catch(var/exception/e)
		return "err:[e.name]"

// T1: ASCII-only escaping for BMP, astral emoji, slashes, apostrophe, quotes, backslash
/proc/t1()
	var/bmp = "[ascii2text(0x00e9)][ascii2text(0x20ac)][ascii2text(0x4e2d)]"
	var/astral = "[ascii2text(0x1f600)]"
	var/punct = "a/b'c\"d\\e"
	return "[json_encode(bmp)]|[json_encode(astral)]|[json_encode(punct)]"

// T2: control characters 1..31 and DEL 0x7f
/proc/t2()
	var/s = ""
	for(var/i = 1 to 31)
		s += ascii2text(i)
	s += ascii2text(127)
	return json_encode(s)

// T3: depth limit 20 on nested lists (19, 20, 21 layers around scalar)
/proc/t3()
	var/list/d19 = list("leaf")
	for(var/i = 1 to 18)
		d19 = list(d19)
	var/list/d20 = list(d19)
	var/list/d21 = list(d20)
	return "[json_encode(d19)]|[json_encode(d20)]|[json_encode(d21)]"

// T4: depth limit 20 on associative list keys and values
/proc/t4()
	var/list/a19 = list("k" = "v")
	for(var/i = 1 to 18)
		a19 = list("n" = a19)
	var/list/a20 = list("n" = a19)
	return "[json_encode(a19)]|[json_encode(a20)]"

// T5: JSON_STRICT (flag 2) accepts string keys & plain arrays, rejects non-string keys
/proc/t5()
	var/list/ok_arr = list(1, 2, "x")
	var/list/ok_map = list("a" = 1, "b" = list("c" = 2))
	var/list/bad_mixed = list("a" = 1, 2)
	var/list/bad_null = list()
	bad_null[null] = 1
	var/list/bad_path = list(/datum/je_box = 1)
	var/alist/bad_alist = alist(7 = "q")
	var/list/bad_nested = list(bad_alist)
	var/datum/je_box/D = new
	var/obj/je_obj/O = new
	O.filters = list(filter(type = "blur", size = 2))
	return "[je_try(ok_arr, 2)]|[je_try(ok_map, 2)]|[je_try(bad_mixed, 2)]|[je_try(bad_null, 2)]|[je_try(bad_path, 2)]|[je_try(bad_alist, 2)]|[je_try(bad_nested, 2)]|[je_try(D.vars, 2)]|[je_try(O.filters, 2)]"

// T6: numeric keys in non-strict mode including NaN and infinities
/proc/t6()
	var/alist/A = alist()
	A[1] = "a"
	A[2.5] = "b"
	A[je_inf()] = "c"
	A[-je_inf()] = "d"
	var/alist/AN = alist()
	AN[je_nan()] = "e"
	var/list/M = list("a" = 1, je_inf(), -je_inf(), je_nan())
	return "[json_encode(A)]|[json_encode(AN)]|[json_encode(M)]"

// T7: .vars proxy on datum (skips "vars", encodes as JSON object, handles self-ref)
/proc/t7()
	var/datum/je_box/D = new
	D.c = list(1, 2)
	var/r1 = json_encode(D.vars)
	D.c = D.vars
	var/r2 = json_encode(D.vars)
	return "[r1]|[r2]"

// T8: standalone filter, attached atom.filters, atom.filters[1], drop_shadow & alpha
/proc/t8()
	var/f1 = filter(type = "blur", size = 2)
	var/f2 = filter(type = "outline", name = "glow", size = 3, color = "#ff0000")
	var/f3 = filter(type = "drop_shadow", x = 2, y = -2, size = 4, offset = 1, color = "#112233")
	var/f4 = filter(type = "alpha")
	var/obj/je_obj/O = new
	O.filters = list(f1, f2)
	return "[json_encode(f1)]|[json_encode(f2)]|[json_encode(O.filters)]|[json_encode(O.filters[1])]|[json_encode(f3)]|[json_encode(f4)]"

// T9: vectors (2D and 3D) in compact and pretty mode
/proc/t9()
	var/v2 = vector(1, 2)
	var/v3 = vector(3, 4, 5)
	return "[json_encode(v2)]|[json_encode(v3)]|[replacetext(replacetext(json_encode(v2, 1), "\n", "\\n"), "\t", "\\t")]"

// T10: matrix does not increment depth at depth 19
/proc/t10()
	var/list/m19 = list(matrix(1, 2, 3, 4, 5, 6))
	for(var/i = 1 to 18)
		m19 = list(m19)
	return json_encode(m19)

// T11: all 14 filter types json_encode (rays passes factor=0.5 to match dd's
// getter quirk; see filterdefaults.dm)
/proc/t11()
	var/list/types = list("alpha", "angular_blur", "bloom", "blur", "color", "displace", "drop_shadow", "layer", "motion_blur", "outline", "radial_blur", "ripple", "wave")
	var/list/parts = list()
	for(var/t in types)
		parts += json_encode(filter(type = t))
	parts += json_encode(filter(type = "rays", factor = 0.5))
	return jointext(parts, "|")
