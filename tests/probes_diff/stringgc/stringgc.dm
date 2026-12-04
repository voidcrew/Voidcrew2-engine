// Run-time text after other text has been dropped (string reclaim, WP-202).
// Stock reference counts strings: a string's id is released at its last
// reference and reissued last-freed-first, so new text can get a lower id than
// older text (tests/probes_reclaim/stringreuse has the stock record). These
// checks hold whichever ids text gets: the facts DM code can rely on.

/world
	name = "stringgc probe"

/proc/sg_id(t)
	return text2num(copytext(ref(t), 5, -1), 16)

/proc/sg_make(prefix, i)
	return "[prefix]_[i]_[i * 7]"

// Make and drop run-time text so later text may reuse its ids.
/proc/sg_churn(prefix)
	var/list/L = list()
	for(var/i in 1 to 40)
		L += sg_make(prefix, i)
	L.Cut(1, 21)
	return L

/proc/sg_ascending(list/ids)
	for(var/i in 2 to length(ids))
		if(ids[i] <= ids[i - 1])
			return 0
	return 1

// An alist iterates its text keys in string id order.
/proc/t1()
	var/list/keep = sg_churn("t1churn")
	var/alist/A = alist()
	for(var/i in 1 to 12)
		A[sg_make("t1key", 13 - i)] = i
	var/list/ids = list()
	for(var/k in A)
		ids += sg_id(k)
	return "[length(A)]|[sg_ascending(ids)]|[length(keep)]"

// A savefile lists compiled names first, then run-time names in id order.
/proc/t2()
	var/list/keep = sg_churn("t2churn")
	fdel("stringgc.sav")
	var/savefile/F = new("stringgc.sav")
	var/list/names = list()
	for(var/i in 1 to 6)
		names += sg_make("t2name", 7 - i)
	for(var/n in names)
		F[n] = 1
	F["compiled_name"] = 2
	var/list/d = F.dir
	var/list/ids = list()
	for(var/i in 2 to length(d))
		ids += sg_id(d[i])
	. = "[d[1]]|[length(d)]|[sg_ascending(ids)]|[length(keep)]"
	F = null
	fdel("stringgc.sav")

// Text held by a list, an assoc value, an object var and a global stays
// locatable and intact after the rest is dropped.
var/global/sg_global
/datum/sg_holder
	var/held
/proc/t3()
	sg_churn("t3churn")
	var/list/L = list(sg_make("t3item", 1))
	var/list/A = list("k" = sg_make("t3value", 2))
	var/datum/sg_holder/H = new
	H.held = sg_make("t3var", 3)
	sg_global = sg_make("t3global", 4)
	sg_churn("t3more")
	var/list/held = list(L[1], A["k"], H.held, sg_global)
	var/list/out = list()
	for(var/t in held)
		out += "[locate(ref(t)) == t]"
	return "[jointext(out, ",")]|[L[1]]|[A["k"]]|[H.held]|[sg_global]"

// Text made again after its only holder dropped equals the key a list kept.
/proc/t4()
	var/list/A = list()
	A[sg_make("t4key", 1)] = "found"
	var/t = sg_make("t4lone", 2)
	t = null
	sg_churn("t4churn")
	var/again = sg_make("t4key", 1)
	var/lone = sg_make("t4lone", 2)
	return "[A[again]]|[again == A[1]]|[lone]|[isnull(t)]"
