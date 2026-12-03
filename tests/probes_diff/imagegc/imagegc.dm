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

// Observe the augmented operand before and after an indexed read.
/proc/t5()
	var/obj/anchor = new
	var/image/I = image(null)
	var/address = ref(I)
	anchor.overlays += I
	var/count_after_add = refcount(I)
	I = null
	var/gone_after_drop = isnull(locate(address))
	var/list/other = list(17)
	var/item = other[1]
	return "[count_after_add]|[gone_after_drop]|[item]|[isnull(locate(address))]"

var/global/list/escaped_image_view
/proc/escape_image_view()
	var/image/I = image(null)
	escaped_image_view = I.overlays
	return ref(I)

/proc/t6()
	var/address = escape_image_view()
	var/held = !isnull(locate(address))
	escaped_image_view = null
	return "[held]|[isnull(locate(address))]"
