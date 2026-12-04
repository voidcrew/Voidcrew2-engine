// Stock record for string id reuse (WP-202 item 1, design-reclaim S1-S3). Not part of
// the differential suite: it prints raw string ids, which no engine without reference
// counted strings can match. Stock 516.1689 (oracle_stringreuse.txt): a string is released
// at its last reference, inside the same proc; its id is reissued last-freed-first; text
// made again gets whatever id is free (not its old one); an /alist and a savefile dir
// order by id. locate() of a dead string ref returns whatever text now has the id and
// prints 'BUG: Bad ref (6:...) in DecRefCount' on stock: no DM code can rely on it.

/world
	name = "stringreuse"
	tick_lag = 1

var/global/list/out = list()
var/global/base = 0

/proc/sid(r)
	return text2num(copytext(r, 5, -1), 16)

/proc/rel(s)
	return sid(ref(s)) - base

/proc/mk(prefix, i)
	return "[prefix]_[i]_[i * 7]"

/world/New()
	..()
	spawn(1) run_all()

/proc/run_all()
	var/b = mk("base", 0)
	base = sid(ref(b))
	out += "base_ref=[ref(b)]"
	// S1 immediate: drop the only holder, locate the ref text in the same proc
	var/s = mk("s1", 1)
	var/r = ref(s)
	out += "S1 ref=[r] rel=[rel(s)]"
	s = null
	out += "S1 same-proc locate=[locate(r)] isnull=[isnull(locate(r))]"
	sleep(1)
	out += "S1 after sleep locate=[locate(r)] isnull=[isnull(locate(r))]"
	var/list/churn = list()
	for(var/i in 1 to 50)
		churn += mk("churn", i)
	out += "S1 after churn locate=[locate(r)]"
	churn = null
	sleep(1)
	out += "S1 after churn drop+sleep locate=[locate(r)]"
	// is the text re-made with the same id?
	var/s2 = mk("s1", 1)
	out += "S1 remade ref=[ref(s2)] same=[ref(s2) == r] locate_old=[locate(r)]"
	// S2: id reuse
	var/list/L = list()
	var/list/R = list()
	for(var/i in 1 to 10)
		var/t = mk("s2", i)
		L += t
		R += sid(ref(t))
	out += "S2 ids=[jointext(R, ",")]"
	L[3] = "x"
	L[5] = "x"
	L[7] = "x"
	out += "S2 dropped 3,5,7 no sleep"
	var/n1 = mk("s2new", 1)
	out += "S2 new1 id=[sid(ref(n1))]"
	sleep(1)
	var/n2 = mk("s2new", 2)
	var/n3 = mk("s2new", 3)
	var/n4 = mk("s2new", 4)
	var/n5 = mk("s2new", 5)
	out += "S2 after sleep new2..5 ids=[sid(ref(n2))],[sid(ref(n3))],[sid(ref(n4))],[sid(ref(n5))]"
	// order of release: drop 9 then 2 then sleep then make two
	L[9] = "x"
	L[2] = "x"
	sleep(1)
	var/n6 = mk("s2new", 6)
	var/n7 = mk("s2new", 7)
	out += "S2 drop9,2 then new6,7 ids=[sid(ref(n6))],[sid(ref(n7))]"
	// S3 alist order with run-time keys made after churn
	var/alist/A = alist()
	var/list/P = list()
	for(var/i in 1 to 6)
		var/k = mk("s3key", i)
		P += k
	// drop keys 2 and 4 texts; remake later
	P[2] = 0
	P[4] = 0
	sleep(1)
	var/k7 = mk("s3late", 7)
	var/k8 = mk("s3late", 8)
	A[k8] = 1
	A[k7] = 1
	for(var/k in P)
		if(istext(k)) A[k] = 1
	var/list/ks = list()
	var/list/kid = list()
	for(var/k in A)
		ks += k
		kid += sid(ref(k))
	out += "S3 alist order=[jointext(ks, ",")] ids=[jointext(kid, ",")]"
	// savefile dir order
	fdel("sx.sav")
	var/savefile/F = new("sx.sav")
	var/n_a = mk("sfa", 1)
	var/n_b = mk("sfb", 2)
	F[n_b] = 1
	F[n_a] = 2
	F["zz_static"] = 3
	out += "S3 savefile dir=[json_encode(F.dir)] ids a=[sid(ref(n_a))] b=[sid(ref(n_b))]"
	// does a ref text keep anything alive? ref of an assoc key etc. done
	// refcount on text
	var/q = mk("q", 1)
	out += "refcount(text)=[refcount(q)]"
	text2file(jointext(out, "\n"), "oracle_stringreuse.txt")
	world.Del()
