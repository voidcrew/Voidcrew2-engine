/mob/tester/proc/filter_cases(turf/tile)
	var/obj/fixture/ripple = new(tile)
	ripple.name = "filter-ripple"
	ripple.filters += filter(type="ripple", radius=1, size=2, repeat=3)
	var/obj/fixture/displace = new(tile)
	displace.name = "filter-displace"
	displace.filters += filter(type="displace", size=1, render_source="displacement")
	var/obj/fixture/mask = new(tile)
	mask.name = "filter-mask"
	mask.filters += filter(type="alpha", x=1, render_source="mask")
	var/obj/fixture/radial = new(tile)
	radial.name = "filter-radial"
	radial.filters += filter(type="radial_blur", size=1, x=2, y=3)
	var/obj/fixture/cut = new(tile)
	cut.name = "filter-cut"
	cut.filters = list(filter(type="blur", size=1), filter(type="blur", size=2))
	sleep(1)
	mark("filter-families")
	animate(ripple.filters[1], radius=6, time=5)
	animate(displace.filters[1], size=16, time=6)
	animate(mask.filters[1], x=-4, time=7)
	animate(radial.filters[1], x=7, y=-5, time=8)
	animate(cut.filters[1], size=4, time=9)
	cut.filters -= cut.filters[1]
	sleep(1)
