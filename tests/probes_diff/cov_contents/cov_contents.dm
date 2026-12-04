// @cov ref:/atom/var/contents
/proc/t1()
	var/turf/t = locate(2, 4, 1)
	var/obj/a = new
	var/obj/b = new
	t.contents.Add(a)
	var/after_add = (a.loc == t)
	var/list/alias = t.contents
	alias += b
	var/after_alias = (b.loc == t)
	var/same = (t.contents == t.contents)
	t.contents.Remove(a)
	return "add=[after_add]|alias=[after_alias]|same=[same]|rem=[isnull(a.loc)]"

// @cov ref:/atom/var/contents
/proc/t2()
	var/obj/box = new
	var/mob/m = new
	var/list/view = box.contents
	var/obj/a = new(box)
	var/obj/b = new(box)
	var/list/c = view.Copy()
	var/moved = m.contents.Add(a)
	var/rem = view.Remove(b)
	return "[c.len],[c[1] == a]|[view.len],[length(m.contents)]|[isnull(moved)],[rem]"

// @cov ref:/atom/var/contents
/proc/t3()
	var/obj/box = new
	var/obj/a = new(box)
	var/obj/b = new(box)
	var/list/view = box.contents
	view.Cut(1, 2)
	var/after = "[isnull(a.loc)]|[b.loc == box]|[view.len]"
	del(box)
	return "[after]|dead=[isnull(view)]|list=[islist(view)]"
