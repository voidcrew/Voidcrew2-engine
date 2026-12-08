// The headless wire course runs after Login. The ordinary differential harness calls t1..t3.
/world
	fps = 20
	maxx = 9
	maxy = 9
	maxz = 2
	view = 3
	sleep_offline = 0
	mob = /mob/tester
	turf = /turf/test_tile
	area = /area/test_area

/turf/test_tile
	icon = 'icon.dmi'

/area/test_area
	name = "area-endpoint"
	icon = 'icon.dmi'

/area/second
	name = "second-area"
	icon = 'icon.dmi'

/obj/fixture
	icon = 'icon.dmi'
	var/list/filter_names = list("blur", "wave")

/obj/fixture/proc/get_filter(filter_name)
	return filters[filter_names.Find(filter_name)]

/proc/t1()
	var/obj/fixture/o = new
	o.filters = list(filter(type="blur",size=1),filter(type="wave",size=2))
	var/f = o.get_filter("wave")
	animate(f, list("size"=5), time=3)
	return "[length(o.filters)],[o.filters[1]:size],[f:size]"

/proc/t2()
	var/image/i = image('icon.dmi')
	animate(i, pixel_x=4, time=3)
	animate(pixel_x=7, time=3)
	return i.pixel_x

/proc/t3()
	var/turf/t = locate(2,2,1)
	if(!t)
		return "no tile"
	animate(t, alpha=241, time=3)
	var/result = t.alpha
	t.alpha = 255
	return result

var/global/visits = 0
var/global/image/shared_image

/mob/tester/Login()
	. = ..()
	loc = locate(5,5,1)
	visits++
	if(visits > 1)
		if(shared_image)
			client.images += shared_image
		mark("late [world.time]")
		spawn(5)
			loc = locate(5,5,2)
			mark("enter-z2")
		return
	spawn(4)
		course()

/mob/tester/proc/mark(label)
	src << output("WP226 [label]", "rdmark")

/mob/tester/proc/course()
	var/turf/t = locate(6,5,1)
	var/area/a = t.loc
	var/obj/fixture/hud = new
	hud.name = "screen-filters"
	hud.screen_loc = "1,1"
	hud.filters = list(filter(type="blur",size=1),filter(type="wave",size=2,x=3,y=4))
	var/obj/fixture/plane = new
	plane.name = "plane-filters"
	plane.appearance_flags |= PLANE_MASTER
	plane.plane = 2
	plane.screen_loc = "CENTER,CENTER"
	plane.filters = list(filter(type="outline",size=1,color="#ff2211"))
	var/obj/fixture/floor_obj = new(t)
	floor_obj.name = "removed-filter"
	floor_obj.filters = list(filter(type="drop_shadow",size=1,x=2,y=3))
	client.screen += list(hud,plane)
	sleep(2)
	mark("client")
	animate(client,pixel_x=4,pixel_y=-3,pixel_w=7,pixel_z=-8,time=2,loop=2,easing=SINE_EASING)
	animate(pixel_x=-2,pixel_y=5,time=2,flags=ANIMATION_RELATIVE)
	animate(client,color="#55bbff",transform=matrix(1,0,3,0,1,4),time=3,flags=ANIMATION_PARALLEL)
	sleep(2)
	mark("end-now")
	animate(client,pixel_x=0,pixel_y=0,time=2,flags=ANIMATION_END_NOW)
	sleep(2)
	mark("tile")
	animate(t,pixel_x=3,alpha=231,time=4)
	animate(pixel_x=-3,time=2)
	animate(a,color="#cc8844",time=4)
	sleep(2)
	mark("filters")
	animate(hud.filters[1],size=5,time=6)
	animate(hud.get_filter("wave"),offset=7,x=-2,time=4,flags=ANIMATION_PARALLEL)
	animate(plane.filters[1],size=3,color="#118844",time=4)
	animate(floor_obj.filters[1],size=5,x=6,time=8)
	sleep(2)
	mark("remove")
	floor_obj.filters = null
	animate(hud.get_filter("blur"),list("size"=2),time=6)
	hud.filters = null
	hud.filters += filter(type="blur",size=2)
	hud.filters += filter(type="wave",size=2,x=-2,y=4,offset=7)
	sleep(2)
	filter_cases(t)
	mark("images")
	var/image/first = image('icon.dmi',t,"",10)
	first.name = "before-one"
	animate(first,alpha=100,time=20)
	client.images += first
	var/image/chain = image('icon.dmi',t,"",11)
	chain.name = "before-chain"
	animate(chain,pixel_x=1,time=7)
	animate(pixel_x=2,time=8)
	animate(pixel_x=3,time=9)
	client.images += chain
	shared_image = image('icon.dmi',t,"",12)
	shared_image.name = "shared-active"
	client.images += shared_image
	sleep(2)
	mark("held-one")
	animate(shared_image,pixel_y=4,time=4)
	sleep(2)
	mark("held-chain [world.time]")
	animate(shared_image,alpha=147,time=100,flags=ANIMATION_END_NOW)
	animate(pixel_y=13,time=100)
	animate(pixel_x=5,time=100)
	sleep(2)
	mark("done")
	var/turf/near_tile = locate(7,5,1)
	var/turf/far_tile = locate(5,5,2)
	var/area/second/other = new
	other.contents += near_tile
	near_tile.name = "active-visible-tile"
	far_tile.name = "active-distant-tile"
	sleep(2)
	mark("long-terrain [world.time]")
	animate(near_tile,pixel_y=3,time=200)
	animate(far_tile,pixel_y=7,time=200)
	animate(other,alpha=71,time=200)
	sleep(2)
	mark("client-transform")
	animate(client,transform=matrix(2,0,1,0,2,-1),time=3)
