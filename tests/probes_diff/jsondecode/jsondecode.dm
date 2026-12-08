// Comprehensive json_decode differential checks against dd.exe 516.1667.
// Pure ASCII source; multi-byte UTF-8 test strings are constructed at runtime.

/world
	name = "jsondecode probe"
	tick_lag = 1

/proc/jd_id(x)
	return x

/proc/jd_codes(t)
	if(!istext(t))
		return "NOTTEXT"
	var/out = ""
	for(var/i = 1 to length(t))
		out += "[text2ascii(t, i)],"
	return out

/proc/jd_show(v)
	if(isnull(v))
		return "null"
	if(isnum(v))
		if(isnan(v))
			return "nan"
		return "num:[v]"
	if(istext(v))
		return "txt:[jd_codes(v)]"
	if(islist(v))
		var/list/L = v
		var/out = "list([L.len]):"
		for(var/i = 1 to L.len)
			var/k = L[i]
			var/ks = islist(k) ? jd_show(k) : (istext(k) ? "'[k]'" : "[k]")
			var/val = L[k]
			if(isnull(val))
				out += "[ks];"
			else
				out += "[ks]=[jd_show(val)];"
		return out
	return "[v]"

/proc/jd_try(t, f, has_f = 1)
	try
		var/v = has_f ? json_decode(t, f) : json_decode(t)
		return jd_show(v)
	catch(var/exception/e)
		return "ERR:[e.name]"

/proc/jd_try_prefix(t, f = 2)
	try
		var/v = json_decode(t, f)
		return jd_show(v)
	catch(var/exception/e)
		// Native's unterminated /* scanner can read past the string terminator;
		// only the error class prefix is stable input-derived data.
		return "ERR:[copytext(e.name, 1, length("json_decode error:") + 1)]"

/proc/jd_repeat(s, n)
	var/out = ""
	for(var/i = 1 to n)
		out += s
	return out

// 1. Arity and flag conversion (0 args, non-text input, null/neg/NaN/float/overflow/low-byte flags)
/proc/t1()
	var/nan = jd_id(1e30) * jd_id(1e30) - jd_id(1e30) * jd_id(1e30)
	var/a = jd_try("1", 0, 0)
	var/b = jd_try(jd_id(null), 0, 0)
	var/c = jd_try(jd_id(123), 0, 0)
	var/d = jd_try("1/*c*/", 0, 0)
	var/e = jd_try("1/*c*/", jd_id(null))
	var/f = jd_try("'a'", 1)
	var/g = jd_try("'a'", 1.9)
	var/h = jd_try("'a'", -1)
	var/i = jd_try("'a'", nan)
	var/j = jd_try("'a'/*c*/", 1e10)
	var/k = jd_try("1/*c*/", 1e10)
	var/l = jd_try("'a'", 256)
	var/m = jd_try("'a'", 257)
	return "[a]|[b]|[c]|[d]|[e]|[f]|[g]|[h]|[i]|[j]|[k]|[l]|[m]"

// 2. Whitespace bytes (0x01..=0x20) and comment edge cases
/proc/t2()
	var/ws = "[ascii2text(1)][ascii2text(7)][ascii2text(11)][ascii2text(12)] 42 [ascii2text(31)]"
	var/a = jd_try(ws, 0, 0)
	var/b = jd_try("//hi[ascii2text(13)]1", 2)
	var/c = jd_try("//hi[ascii2text(13)]\n1", 2)
	var/d = jd_try("1//eof", 2)
	var/e = jd_try("/**/1", 2)
	var/f = jd_try("/*/*/1", 2)
	var/g = jd_try_prefix("/*/", 2)
	var/h = jd_try_prefix("  /* abc", 2)
	var/i = jd_try("1/2", 2)
	var/j = jd_try("1/2", 0)
	var/k = jd_try("/", 2)
	var/l = jd_try("/", 0)
	var/m = jd_try("{\"a\" : 1}", 0)
	var/n = jd_try("{\"a\" : 1}", 1)
	var/o = jd_try("{\"a\"/*c*/: 1}", 3)
	return "[a]|[b]|[c]|[d]|[e]|[f]|[g]|[h]|[i]|[j]|[k]|[l]|[m]|[n]|[o]"

// 3. Recursion limit (20 vs 21 vs 22; empty vs non-empty vs __number__)
/proc/t3()
	var/o20 = jd_repeat("\[", 20)
	var/c20 = jd_repeat("]", 20)
	var/o21 = jd_repeat("\[", 21)
	var/c21 = jd_repeat("]", 21)
	var/o22 = jd_repeat("\[", 22)
	var/c22 = jd_repeat("]", 22)
	var/a = islist(json_decode("[o20]1[c20]"))
	var/b = islist(json_decode("[o21][c21]"))
	var/c = jd_try("[o21]1[c21]", 2)
	var/d = jd_try("[o22][c22]", 2)
	var/e = jd_try("[o20]{\"__number__\":\"1\"}[c20]", 2)
	var/f = jd_try("[o20]{\"a\":1}[c20]", 2)
	var/g = jd_try(o21, 2)
	return "[a]|[b]|[c]|[d]|[e]|[f]|[g]"

// 4. Container syntax, trailing commas (both modes), EOF variants, duplicate keys
/proc/t4()
	var/a = jd_try("\[1,]", 2)
	var/b = jd_try("\[1,]", 1)
	var/c = jd_try("{\"a\":1,}", 2)
	var/d = jd_try("{\"a\":1,}", 1)
	var/e = jd_try("\[1", 2)
	var/f = jd_try("\[1,", 2)
	var/g = jd_try("{\"a\":1", 2)
	var/h = jd_try("{\"a\":1,", 2)
	var/i = jd_try("{\"a\"", 2)
	var/j = jd_try("{\"a\":", 2)
	var/k = jd_try("{\"a\":1,\"b\":2,\"a\":3}", 2)
	return "[a]|[b]|[c]|[d]|[e]|[f]|[g]|[h]|[i]|[j]|[k]"

// 5. Permissive object keys, array-key quirk, and numeric key formatting
/proc/t5()
	var/a = jd_try("{a:1, _b:2, 01:3, true:4, null:5, :6}", 0)
	var/b = jd_try("{1.5:2}", 0)
	var/c = jd_try("{-1:2}", 0)
	var/d = jd_try("{\[1,2]:3}", 0)
	var/e = jd_try("{\[true,true]:3}", 0)
	var/f = jd_try("{{\"__number__\":\"1.5\"}:2, {\"__number__\":\"-0\"}:3, {\"__number__\":\"-NaN\"}:4, {\"__number__\":\"Infinity\"}:5, {\"__number__\":\"1e20\"}:6}", 0)
	var/g = jd_try("{a:1}", 1)
	return "[a]|[b]|[c]|[d]|[e]|[f]|[g]"

// 6. Special __number__ form, strict-mode bug, top-level whitespace, and fallbacks
/proc/t6()
	var/a = jd_try("{\"__number__\":\"NaN\"}", 2)
	var/b = jd_try("{\"__number__\":\"-Infinity\"}", 2)
	var/c = jd_try("{'__number__':'Inf'}", 2)
	var/d = jd_try("{__number__:\"123\"}", 1)
	var/e = jd_try("{\"__number__\" : \"123\"}", 2)
	var/f = jd_try("{\"__number__\": \"123\", \"b\": 1}", 2)
	var/g = jd_try("{\"__number__\":\"1\"} ", 2)
	var/h = jd_try("\[{\"__number__\":\"1\"} ]", 2)
	var/i = jd_try("\[\"__number__\":\"1\"}", 2)
	var/j = jd_try("{\"__number__\":\"NaN\"}", 1)
	var/k = jd_try("\[{\"__number__\":\"NaN\"}, {\"__number__\":\"NaN\"}, 'ok']", 1)
	var/l = jd_try("\[{\"__number__\":\"123\"}, 'ok']", 1)
	var/m = jd_try("\[{\"__number__\":123}, 'ok']", 1)
	var/n = jd_try("{\"__number__\":\"true\"}", 2)
	return "[a]|[b]|[c]|[d]|[e]|[f]|[g]|[h]|[i]|[j]|[k]|[l]|[m]|[n]"

// 7. Strings and escapes (unterminated, trailing backslash, controls, line continuations, hex/unicode/surrogate)
/proc/t7()
	var/a = jd_try("\"hello", 2)
	var/b = jd_try("\"abc\\", 2)
	var/c = jd_try("\"a\nb\"", 1)
	var/d = jd_try("\"\\v\\a\\0\\/\"", 2)
	var/e = jd_try("\"a\\\nb\"", 2)
	var/f = jd_try("\"a\\[ascii2text(13)]\nb\"", 2)
	var/g = jd_try("\"\\x41\\xFF\"", 2)
	var/h = jd_try("\"\\u0041\\U000042\\U01F600\"", 2)
	var/i = jd_try("\"\\uD83D\\uDE00\"", 2)
	var/j = jd_try("\"a\\u0000b\"", 2)
	var/k = jd_try("\"\\u12Z\\xG\"", 2)
	var/l = jd_try("\[\"hello", 2)
	var/m = jd_try("{\"hello", 2)
	return "[a]|[b]|[c]|[d]|[e]|[f]|[g]|[h]|[i]|[j]|[k]|[l]|[m]"

// 8. Numbers (leading +, ., 01, trailing dot, exponent, 0x vs 0X, Inf/NaN, keywords & prefixes)
/proc/t8()
	var/a = jd_try("+5", 2)
	var/b = jd_try(".5", 2)
	var/c = jd_try("01", 2)
	var/d = jd_try("-01", 2)
	var/e = jd_try("1.", 2)
	var/f = jd_try("1e", 2)
	var/g = jd_try("\[1e]", 2)
	var/h = jd_try("0x10", 2)
	var/i = jd_try("\[0x10]", 2)
	var/j = jd_try("0x", 2)
	var/k = jd_try("0X10", 2)
	var/l = jd_try("0X1.8p2", 2)
	var/m = jd_try("t", 1)
	var/n = jd_try("f", 1)
	var/o = jd_try("n", 1)
	var/p = jd_try("u", 1)
	var/q = jd_try("undefined", 1)
	var/r = jd_try("Inf", 2)
	var/s = jd_try("-N", 2)
	var/t = jd_try("NaN", 1)
	var/u = jd_try("-NaN", 1)
	var/v = jd_try("_a", 2)
	var/w = jd_try("true1", 2)
	return "[a]|[b]|[c]|[d]|[e]|[f]|[g]|[h]|[i]|[j]|[k]|[l]|[m]|[n]|[o]|[p]|[q]|[r]|[s]|[t]|[u]|[v]|[w]"

// 9. Top-level trailing data, 30-byte error snippet truncation, UTF-8 byte-offset error index
/proc/t9()
	var/a = jd_try("1 2", 2)
	var/b = jd_try("   ", 2)
	var/c = jd_try(jd_repeat("@", 35), 2)
	var/emoji = json_decode("\"\\uD83D\\uDE00\"")
	var/d = jd_try("\[\"[emoji]\", @]", 2)
	var/e = jd_try("0X", 2)
	var/f = jd_try("\[0X]", 2)
	return "[a]|[b]|[c]|[d]|[e]|[f]"

// 10. Additional __number__ fallbacks, overflow/underflow, and numeric key spacing
/proc/t10()
	var/a = jd_try("{\"__number__\":\"1e\"}", 2)
	var/b = jd_try("{\"__number__\":\"0x10\"}", 2)
	var/c = jd_try("{{\"__number__\":\"1\"} : 2}", 2)
	var/d = jd_try("1e39", 2)
	var/e = jd_try("-1e39", 2)
	var/f = jd_try("1e-46", 2)
	var/g = jd_try("{\"a\":/*c*/1}", 3)
	return "[a]|[b]|[c]|[d]|[e]|[f]|[g]"
