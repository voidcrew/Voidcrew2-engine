// Savefile edge cases: ImportText syntax and return values, ExportText of a
// missing path, cd = null, Lock/Unlock/Flush returns, corrupt and truncated
// files, the file type byte per extension, PNG resources, fdel of an open
// file, and the bytes of nested files. Files go to tmp/ (gitignored).

/world
	name = "savefileedge probe"
	tick_lag = 1

/datum/kept
	var/q = 1
	var/list/l

/proc/flat(text)
	return replacetext(replacetext(text, "\n", "~"), "\t", ">")

/proc/fresh(name)
	fdel("tmp/[name].sav")
	return new /savefile("tmp/[name].sav")

// ImportText into a fresh file: the return value, then the whole tree.
/proc/imp(name, text, path = "/")
	var/savefile/F = fresh(name)
	var/r
	try
		r = F.ImportText(path, text)
	catch (var/exception/e)
		r = "error [e.name]"
	return flat("[isnull(r) ? "null" : r]:[F.ExportText("/")]")

/proc/t1()
	return imp("t1", "a/b = 1\nc = 2\n")

/proc/t2()
	return imp("t2", "/abs/x = 2\nrel = 3\n", "sub")

/proc/t3()
	return imp("t3", "n = -3\ne = 1.5e+10\nf = 1e-5\ng = .25\nh = -0\n")

/proc/t4()
	return imp("t4", "i = inf\nj = -inf\nk = nan\n")

/proc/t5()
	return imp("t5", "x = 1+2\ny = \"a\" + \"b\"\nz = 2*3\n")

/proc/t6()
	return imp("t6", "a\n{\n\tb = 1\n}\n")

/proc/t7()
	return imp("t7", "a { b = 1; c = 2 }\n")

/proc/t8()
	return imp("t8", "good = 1\nbad = list(\n")

/proc/t9()
	return imp("t9", "a = \n")

/proc/t10()
	return imp("t10", "= 5\n")

/proc/t11()
	return imp("t11", "s = \"unterminated\n")

/proc/t12()
	return imp("t12", "a = 1, 2, \"x\"\nb = list(1, \"k\" = 2)\n")

/proc/t13()
	return imp("t13", "")

/proc/t14()
	text2file("from = 7\nsub\n\tdeep = \"f\"\n", "tmp/t14.txt")
	var/savefile/F = fresh("t14")
	var/r = F.ImportText("/", file("tmp/t14.txt"))
	return flat("[isnull(r) ? "null" : r]:[F.ExportText("/")]")

// A failed ImportText: is what was parsed before the error kept on disk?
/proc/t15()
	var/savefile/F = fresh("t15")
	F.ImportText("/", "good = 1\nbad = list(\n")
	var/savefile/G = new("tmp/t15.sav")
	return flat("[G.ExportText("/")]|[length(file("tmp/t15.sav"))]")

// ExportText of missing and odd paths.
/proc/t16()
	var/savefile/F = fresh("t16")
	F["a"] << 1
	var/r1 = F.ExportText("/missing")
	var/r2 = F.ExportText("missing/deeper")
	var/r3 = F.ExportText()
	var/r4 = F.ExportText(null)
	return flat("[isnull(r1)]:[r1]|[isnull(r2)]:[r2]|[r3]|[r4]|[json_encode(F.dir)]")

// cd = null, cd = "", cd to a number.
/proc/t17()
	var/savefile/F = fresh("t17")
	F["a/b"] << 1
	var/list/out = list()
	F.cd = "a"
	F.cd = null
	out += "null:[F.cd]"
	F.cd = "a"
	F.cd = ""
	out += "empty:[F.cd]"
	F.cd = "/"
	F.cd = 5
	out += "num:[F.cd]"
	return jointext(out, "|")

// Lock, Unlock and Flush return values.
/proc/t18()
	var/savefile/F = fresh("t18")
	var/a = F.Lock()
	var/b = F.Lock(0)
	var/c = F.Unlock()
	var/d = F.Unlock()
	var/e = F.Flush()
	var/savefile/T = new
	var/g = T.Lock(1)
	var/h = T.Flush()
	return "[a]|[b]|[c]|[d]|[isnull(e) ? "null" : e]|[g]|[isnull(h) ? "null" : h]"

// A file that is not a savefile: reads give null, writes through << raise
// "savefile is read-only", and the file stays as it was.
// dd.exe's choice between read-only and auto-recovery also depends on the
// savefiles the process used before (docs/savefile-format.md). The harness runs
// each check in a fresh rustyond process, so dd.exe runs this one before any
// other check: the shared oracle's world/New reaches this one through ..() first.
var/global/t19_first

/world/New()
	..()
	t19_first = t19_run()

/proc/t19()
	return isnull(t19_first) ? t19_run() : t19_first

/proc/t19_run()
	fdel("tmp/t19.sav")
	fdel("tmp/t19_bad_000.sav")
	fdel("tmp/t19_bad_000.txt")
	text2file("this is not a savefile", "tmp/t19.sav")
	var/before = length(file("tmp/t19.sav"))
	var/savefile/F = new("tmp/t19.sav")
	var/x = "unset"
	F["x"] >> x
	var/d = json_encode(F.dir)
	var/w = "ok"
	try
		F["k"] << 5
	catch (var/exception/e)
		w = e.name
	var/a = "ok"
	try
		F.dir.Add("zz")
	catch (var/exception/e2)
		a = e2.name
	var/after = length(file("tmp/t19.sav"))
	return flat("[before]|[isnull(x)]|[d]|[w]|[a]|[after]|[F.Lock()]|[F.ExportText("/")]")

// A truncated savefile (a dd.exe file missing its last three bytes): it is
// backed up as _bad_000 and the handle goes on with what could be read.
/proc/t20()
	fdel("tmp/t20.sav")
	fdel("tmp/t20_bad_000.sav")
	fdel("tmp/t20_bad_000.txt")
	fcopy("trunc.sav", "tmp/t20.sav")
	var/before = length(file("tmp/t20.sav"))
	var/savefile/F = new("tmp/t20.sav")
	var/x = "unset"
	F["x"] >> x
	var/backed = "[fexists("tmp/t20_bad_000.sav")] [fexists("tmp/t20_bad_000.txt")] [length(file("tmp/t20.sav"))]"
	var/same = md5(file("tmp/t20_bad_000.sav")) == md5(file("trunc.sav"))
	var/d = json_encode(F.dir)
	F["k"] << 5
	var/after = length(file("tmp/t20.sav"))
	var/k
	F["k"] >> k
	return flat("[before]|[isnull(x) ? "null" : x]|[backed]|[same]|[d]|[after]|[k]")

// A second truncated file on the same name takes the next backup number.
/proc/t21()
	fdel("tmp/t21.sav")
	fdel("tmp/t21_bad_000.sav")
	fdel("tmp/t21_bad_000.txt")
	fdel("tmp/t21_bad_001.sav")
	fdel("tmp/t21_bad_001.txt")
	fcopy("trunc.sav", "tmp/t21.sav")
	var/savefile/F = new("tmp/t21.sav")
	var/x
	F["x"] >> x
	fdel("tmp/t21.sav")
	fcopy("trunc.sav", "tmp/t21.sav")
	var/savefile/G = new("tmp/t21.sav")
	G["x"] >> x
	return "[fexists("tmp/t21_bad_000.sav")] [fexists("tmp/t21_bad_001.sav")] [fexists("tmp/t21_bad_001.txt")]"

// A stored file with no name: ExportText shows its type through ext=.
/proc/t22()
	var/savefile/F = fresh("t22")
	F["png"] << fcopy_rsc(file("dot.png"))
	F["dmi"] << fcopy_rsc(file("blank.dmi"))
	F["rscpng"] << 'dot.png'
	var/icon/I = icon('blank.dmi')
	F["icon_rsc"] << fcopy_rsc(I)
	var/text = F.ExportText("/")
	var/list/lines = list()
	for (var/line in splittext(text, "\n"))
		if (findtext(line, "filedata(") || findtext(line, " = ") || length(line) < 12)
			lines += copytext(line, 1, findtext(line, "{"))
	// dd.exe writes a savefile to disk lazily; Flush makes the bytes current.
	F.Flush()
	return flat(jointext(lines, "|")) + "|" + md5(file("tmp/t22.sav"))

// fdel of an open file deletes the savefile objects open on it.
/proc/t23()
	var/savefile/A = fresh("t23")
	A["x"] << 1
	var/savefile/A2 = new("tmp/t23.sav")
	fdel("tmp/t23.sav")
	var/gone = fexists("tmp/t23.sav")
	var/savefile/B = new("tmp/t23.sav")
	B["y"] << 2
	var/savefile/C = new("tmp/t23.sav")
	return flat("[gone]|[isnull(A)]|[isnull(A2)]|[B.ExportText("/")]|[C.ExportText("/")]|[length(file("tmp/t23.sav"))]")

// The bytes of nested shapes written once each, parent first.
/proc/t24()
	var/savefile/F = fresh("t24")
	F["a"] << list(1, "k" = 2, list(3))
	F["a/b"] << "child"
	F["a/b/c"] << -1.5
	var/datum/kept/K = new
	K.q = 7
	K.l = list("x" = K)
	F["o"] << K
	F["f"] << 'blank.dmi'
	F["al"] << alist("a" = list(1))
	F.cd = "/seq"
	F << 1
	F << K
	F.Flush()
	return md5(file("tmp/t24.sav"))

// The same, read back through ExportText.
/proc/t25()
	var/savefile/F = new("tmp/t24.sav")
	return flat(F.ExportText("/"))

// `nan` in ImportText, read back.
/proc/t26()
	var/savefile/F = fresh("t26")
	var/r = F.ImportText("/", "a = nan\nb = list(nan)\n")
	var/a = "unset"
	F["a"] >> a
	var/list/b
	F["b"] >> b
	return flat("[r]|[isnull(a)]|[isnum(a)]|[a != a]|[length(b)]|[isnull(b && b[1])]|[F.ExportText("/")]")

// More number forms in ImportText.
/proc/t27()
	return imp("t27", "a = +3\n")

/proc/t28()
	return imp("t28", "a = nan\n")

/proc/t29()
	return imp("t29", "a = 3.\nb = 1e5\nc = 0x10\n")

/proc/t30()
	return imp("t30", "a = -0\nb = -.5\n")

/proc/t31()
	return imp("t31", "a = list(inf, 1)\nb = 1.#INF\n")

// cd to a number from a subdirectory.
/proc/t32()
	var/savefile/F = fresh("t32")
	F["a/b"] << 1
	F.cd = "a"
	F.cd = 5
	var/c1 = F.cd
	F.cd = list()
	return "[c1]|[F.cd]"

// Values after a node's text: a comment, trailing junk, nesting by tabs.
/proc/t33()
	return imp("t33", "a = 1 // note\nb = 2\n")

/proc/t34()
	return imp("t34", "a = 1 junk\nb = 2\n")

/proc/t35()
	return imp("t35", "a\n\tb\n\t\tc = 1\n\td = 2\ne = 3\n")

/proc/t36()
	return imp("t36", "a = /datum/kept\nb = object(\".0\")\nc = matrix(1,2,3,4,5,6)\nd = alist(\"k\" = 1)\n")

/proc/t37()
	return imp("t37", "we\\ ird = 1\n\"quoted\" = 2\n")

/proc/t38()
	return imp("t38", "a = 1\n  b = 2\n")

/proc/t39()
	return imp("t39", "a/../b = 1\n./c = 2\n")

/proc/t40()
	return imp("t40", "a = \"x\\ty\\\\z\\\"q\"\nb = {\"raw\nline\"}\n")

// Distinct contents per extension: the type byte, through the file's md5.
/proc/t41()
	var/list/out = list()
	for (var/ext in list("dmi", "bmp", "png", "gif", "jpg", "jpeg", "mid", "midi", "mod", "s3m", "xm", "it", "oxm", "wav", "ogg", "raw", "wma", "aiff", "mp3", "zip", "rsc", "ttf", "otf", "dmm", "sav", "txt", "json", "dll"))
		fdel("tmp/t41.[ext]")
		text2file("payload [ext]", "tmp/t41.[ext]")
		var/savefile/F = fresh("t41_[ext]")
		F["f"] << file("tmp/t41.[ext]")
		F.Flush()
		out += "[ext]=[copytext(md5(file("tmp/t41_[ext].sav")), 1, 9)]"
	return jointext(out, " ")

// The name dd.exe stores for a runtime file.
/proc/t42()
	fdel("tmp/t42.txt")
	text2file("t42 payload", "tmp/t42.txt")
	var/savefile/F = fresh("t42")
	F["f"] << file("tmp/t42.txt")
	var/text = F.ExportText("f")
	var/at = findtext(text, "name=")
	var/stop = findtext(text, ";", at)
	var/name = copytext(text, at + 5, stop)
	return "[length(name) > 20] [findtext(name, "%5ctmp%5ct42.txt") > 0] [findtext(name, "%3a") > 0]"

// /tg/station's icon2base64 pattern: fdel then new /savefile on a few
// rotating paths. fdel deletes the old savefile, so only the newest handle
// per path is alive afterwards (and rustyond keeps one tree per path).
/proc/t43()
	var/list/handles = list()
	var/icon/I = icon('blank.dmi')
	for (var/i in 1 to 30)
		var/path = "tmp/t43_[i % 3].sav"
		if (fexists(path))
			fdel(path)
		var/savefile/F = new(path)
		F["dummy"] << I
		var/text = F.ExportText("dummy")
		if (!findtext(text, "filedata("))
			return "no icon at [i]"
		handles += F
	var/alive = 0
	for (var/savefile/F in handles)
		alive++
	return "[alive] [length(handles)]"
