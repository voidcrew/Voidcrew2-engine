/proc/release_sound(list/keep, send_sound)
	var/sound/S = sound()
	S.volume = 37
	if(keep)
		keep += S
	if(send_sound)
		world << S
	return ref(S)

/proc/t1()
	var/address = release_sound(null, FALSE)
	return isnull(locate(address))

/proc/t2()
	var/list/keep = list()
	var/address = release_sound(keep, FALSE)
	var/sound/S = locate(address)
	var/volume = S.volume
	var/matched = (S == keep[1])
	S = null
	keep.Cut()
	return "[matched]|[volume]|[isnull(locate(address))]"

/proc/t3()
	var/address = release_sound(null, TRUE)
	return isnull(locate(address))

/proc/release_icon(list/keep, obj/owner)
	var/icon/I = icon('square.png')
	if(keep)
		keep += I
	if(owner)
		owner.icon = I
	return ref(I)

/proc/t4()
	var/list/keep = list()
	var/address = release_icon(keep, null)
	var/icon/I = keep[1]
	var/held = (locate(address) == I)
	var/icon/copy = icon(I)
	var/width = copy.Width()
	I = null
	keep.Cut()
	return "[held]|[isnull(locate(address))]|[copy.Width() == width && width > 0]"

/proc/t5()
	var/obj/O = new
	var/address = release_icon(null, O)
	var/retired = isnull(locate(address))
	var/icon/copied = icon(O.icon)
	return "[retired]|[copied.Width() > 0]"

/proc/t6()
	var/sound/S = sound()
	var/address = ref(S)
	var/list/keep = list(S)
	del(S)
	return "[isnull(locate(address))]|[isnull(keep[1])]"
