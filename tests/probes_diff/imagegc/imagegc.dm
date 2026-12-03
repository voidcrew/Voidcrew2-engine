// Dropping the last strong owner of a source image should leave a copied
// overlay appearance intact. A separately held image or view can outlive it.
/proc/t1()
	var/obj/anchor = new
	var/image/I = image(null, null, "detached")
	var/address = ref(I)
	anchor.overlays += I
	I = null
	var/image/look = anchor.overlays[1]
	return "[isnull(locate(address))]|[look.icon_state]"

/proc/t2()
	var/obj/anchor = new
	var/image/I = image(null, anchor)
	var/address = ref(I)
	var/list/keep = list(I)
	I = null
	var/held = locate(address) == keep[1]
	keep.Cut()
	return "[held]|[isnull(locate(address))]|[!isnull(anchor)]"

/proc/t3()
	var/image/I = image(null)
	I.overlays += "layer"
	var/address = ref(I)
	var/list/view = I.overlays
	I = null
	var/held = !isnull(locate(address))
	var/items = view.len
	view = null
	return "[held]|[items]|[isnull(locate(address))]"

/proc/t4()
	var/mutable_appearance/M = new
	M.overlays += "mutable layer"
	var/list/view = M.overlays
	var/address = ref(M)
	M = null
	return "[isnull(locate(address))]|[view.len]"
