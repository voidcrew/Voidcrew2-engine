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
	var/obj/fixture/mixed = new(tile)
	mixed.name = "filter-cut-mixed"
	mixed.filters = list(filter(type="blur", size=1), filter(type="ripple", radius=3))
	var/obj/fixture/fresh = new(tile)
	fresh.name = "filter-fresh-pair"
	fresh.filters = list(filter(type="blur", size=7.25), filter(type="blur", size=7.5))
	var/obj/fixture/staged = new(tile)
	staged.name = "filter-staged-pair"
	staged.filters += filter(type="blur", size=8.25)
	staged.filters += filter(type="blur", size=8.5)
	sleep(1)
	mark("filter-families")
	animate(ripple.filters[1], radius=6, time=5)
	animate(displace.filters[1], size=16, time=6)
	animate(mask.filters[1], x=-4, time=7)
	animate(radial.filters[1], x=7, y=-5, time=8)
	mark("read-cut [cut.filters[1]:size] [cut.filters[2]:size]")
	animate(cut.filters[1], size=4, time=9)
	mark("write-cut [cut.filters[1]:size] [cut.filters[2]:size]")
	cut.filters -= cut.filters[1]
	mark("after-cut [cut.filters[1]:size]")
	animate(mixed.filters[1], size=4, time=9)
	mixed.filters -= mixed.filters[1]
	animate(fresh.filters[1], size=5, time=9)
	animate(staged.filters[1], size=6, time=9)
	mark("pairs [fresh.filters[1]:size] [fresh.filters[2]:size] [staged.filters[1]:size] [staged.filters[2]:size]")
	sleep(1)
