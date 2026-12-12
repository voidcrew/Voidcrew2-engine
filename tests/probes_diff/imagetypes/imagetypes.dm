// Built-in vars set in the type definition of an /image or /mutable_appearance subtype.
// Each /proc/tN is one check; its return value is compared with dd.exe's.

/world
	name = "imagetypes probe"
	tick_lag = 1
	maxx = 2
	maxy = 2
	maxz = 1

// --- The game's own types, copied ------------------------------------------------

#define EFFECTS_LAYER 5000
#define FOV_EFFECT_LAYER 100
#define FULLSCREEN_PLANE 28
#define MOUSE_OPACITY_TRANSPARENT 0

/image
	var/list/realized_overlays
	var/list/realized_underlays

/image/fov_image
	icon = 'probe.dmi'
	layer = EFFECTS_LAYER + FOV_EFFECT_LAYER
	appearance_flags = RESET_COLOR | RESET_TRANSFORM
	plane = FULLSCREEN_PLANE

/mutable_appearance/New(mutable_appearance/to_copy)
	..()
	if(!to_copy)
		plane = FLOAT_PLANE

/mutable_appearance/emissive_blocker

/mutable_appearance/emissive_blocker/New()
	. = ..()
	color = list(0,0,0,0, 0,0,0,0, 0,0,0,0, 0,0,0,1, 0,0,0,0)

/mutable_appearance/appearance_mirror
	var/appearance_ref

/mutable_appearance/appearance_mirror/New(mutable_appearance/appearance_father)
	. = ..()
	appearance_ref = !!appearance_father

// --- Test types -------------------------------------------------------------------

/obj/holder
	icon = 'probe.dmi'
	icon_state = "holder"

/obj/donor
	name = "donor"
	desc = "a donor"
	icon = 'probe.dmi'
	icon_state = "donor"
	layer = 4
	plane = 3
	alpha = 90
	pixel_x = 6
	appearance_flags = KEEP_APART
	color = "#00ff00"

/image/nums
	alpha = 100
	plane = 7
	layer = 8
	pixel_x = 9
	pixel_y = 10
	pixel_w = 11
	pixel_z = 12
	dir = EAST
	opacity = 1
	density = 1
	override = 1
	invisibility = 3
	luminosity = 2
	blend_mode = BLEND_ADD
	appearance_flags = KEEP_TOGETHER
	mouse_opacity = 2
	mouse_drop_zone = 1
	mouse_over_pointer = 2
	mouse_drag_pointer = 3
	mouse_drop_pointer = 4
	glide_size = 5
	animate_movement = 2
	infra_luminosity = 1
	maptext_width = 64
	maptext_height = 65
	maptext_x = 66
	maptext_y = 67

/image/texts
	name = "typed name"
	desc = "typed desc"
	icon = 'probe.dmi'
	icon_state = "typed"
	gender = FEMALE
	suffix = "typed suffix"
	text = "T"
	maptext = "typed maptext"
	color = "#FF0000"
	render_source = "src_a"
	render_target = "tgt_a"

/image/texts/placed
	screen_loc = "1,1"

/image/nums/child
	plane = 70
	name = "child"

/image/nums/child/grandchild
	alpha = 33

/image/odd
	plane = 40000
	alpha = 100.5
	pixel_x = 1.7
	pixel_y = 40000
	invisibility = 101
	color = "#ff000080"
	maptext_x = 40000
	layer = 1.25
	dir = 0

/image/nulls
	name = null
	desc = null
	icon = null
	icon_state = null
	color = null
	maptext = null
	mouse_drop_pointer = null
	screen_loc = null

/image/zeroes
	alpha = 0
	plane = 0
	layer = 0
	mouse_opacity = 0
	mouse_drop_pointer = 0

/image/lists
	color = list(0.5,0,0, 0,0.5,0, 0,0,1)
	transform = matrix(2, 0, 0, 0, 2, 0)
	overlays = list("a", "b")

/image/dyn
	color = list(1,0,0, 0,1,0, 0,0,0.5)
	alpha = 50

/image/noparent
	plane = 5
	alpha = 60
	pixel_x = 3

/image/noparent/New()
	return

/image/withnew
	plane = 5
	alpha = 60
	pixel_x = 3
	var/seen

/image/withnew/New()
	seen = "[plane],[alpha],[pixel_x]"
	..()
	seen += "/[plane],[alpha],[pixel_x]"
	plane = 6

/mutable_appearance/typed
	name = "ma typed"
	icon = 'probe.dmi'
	icon_state = "ma"
	alpha = 100
	plane = 7
	layer = 8
	pixel_x = 9
	dir = EAST
	color = "#FF0000"
	appearance_flags = KEEP_TOGETHER
	density = 1
	opacity = 1
	mouse_opacity = 2
	maptext = "m"
	var/own_var = 5

/mutable_appearance/lists
	transform = matrix(2, 0, 0, 0, 2, 0)
	color = list(0.5,0,0, 0,0.5,0, 0,0,1)
	overlays = list("a", "b")

/image/texts/alpha_text
	color = "#ff000080"

/mutable_appearance/typed/noparent
	plane = 12

/mutable_appearance/typed/noparent/New()
	return

// One var each, compared with the same value written at run time.
/image/one
/image/one/v_alpha
	alpha = 100
/image/one/v_plane
	plane = 7
/image/one/v_layer
	layer = 8
/image/one/v_pixel_x
	pixel_x = 9
/image/one/v_pixel_w
	pixel_w = 9
/image/one/v_dir
	dir = EAST
/image/one/v_opacity
	opacity = 1
/image/one/v_density
	density = 1
/image/one/v_override
	override = 1
/image/one/v_invisibility
	invisibility = 3
/image/one/v_luminosity
	luminosity = 2
/image/one/v_blend_mode
	blend_mode = BLEND_ADD
/image/one/v_appearance_flags
	appearance_flags = KEEP_TOGETHER
/image/one/v_mouse_opacity
	mouse_opacity = 2
/image/one/v_mouse_drop_zone
	mouse_drop_zone = 1
/image/one/v_mouse_over_pointer
	mouse_over_pointer = 2
/image/one/v_mouse_drop_pointer
	mouse_drop_pointer = 4
/image/one/v_glide_size
	glide_size = 5
/image/one/v_animate_movement
	animate_movement = 2
/image/one/v_infra_luminosity
	infra_luminosity = 1
/image/one/v_maptext_width
	maptext_width = 64
/image/one/v_maptext_x
	maptext_x = 66
/image/one/v_name
	name = "n"
/image/one/v_desc
	desc = "d"
/image/one/v_icon
	icon = 'probe.dmi'
/image/one/v_icon_state
	icon_state = "s"
/image/one/v_gender
	gender = FEMALE
/image/one/v_suffix
	suffix = "x"
/image/one/v_text
	text = "T"
/image/one/v_maptext
	maptext = "m"
/image/one/v_color
	color = "#ff0000"
/image/one/v_render_source
	render_source = "src_a"
/image/one/v_render_target
	render_target = "tgt_a"

/image/dyn4
	color = list(1,0,0,0, 0,1,0,0, 0,0,1,0, 0,0,0.5,0.5)
	alpha = 50

/image/pointers
	mouse_over_pointer = 0
	mouse_drag_pointer = 0

// --- Helpers ----------------------------------------------------------------------

/proc/fmt(v)
	if(isnull(v))
		return "null"
	if(istext(v))
		return "'[v]'"
	if(isicon(v) || isfile(v))
		return "icon"
	if(islist(v))
		var/list/out = list()
		for(var/item in v)
			out += fmt(item)
		return "{[jointext(out, ",")]}"
	if(istype(v, /matrix))
		var/matrix/m = v
		return "m([m.a],[m.b],[m.c],[m.d],[m.e],[m.f])"
	return "[v]"

/proc/nums_of(image/I)
	return "a=[fmt(I.alpha)] p=[fmt(I.plane)] l=[fmt(I.layer)] px=[fmt(I.pixel_x)],[fmt(I.pixel_y)],[fmt(I.pixel_w)],[fmt(I.pixel_z)] d=[fmt(I.dir)] op=[fmt(I.opacity)] de=[fmt(I.density)] ov=[fmt(I.override)] inv=[fmt(I.invisibility)] lum=[fmt(I.luminosity)] bl=[fmt(I.blend_mode)] af=[fmt(I.appearance_flags)] mo=[fmt(I.mouse_opacity)] mz=[fmt(I.mouse_drop_zone)] mp=[fmt(I.mouse_over_pointer)],[fmt(I.mouse_drag_pointer)],[fmt(I.mouse_drop_pointer)] gs=[fmt(I.glide_size)] am=[fmt(I.animate_movement)] il=[fmt(I.infra_luminosity)] mt=[fmt(I.maptext_width)],[fmt(I.maptext_height)],[fmt(I.maptext_x)],[fmt(I.maptext_y)]"

/proc/texts_of(image/I)
	return "n=[fmt(I.name)] de=[fmt(I.desc)] ic=[fmt(I.icon)] is=[fmt(I.icon_state)] g=[fmt(I.gender)] su=[fmt(I.suffix)] te=[fmt(I.text)] ma=[fmt(I.maptext)] c=[fmt(I.color)] rs=[fmt(I.render_source)] rt=[fmt(I.render_target)] sl=[fmt(I.screen_loc)]"

/proc/all_of(image/I)
	return "[nums_of(I)] [texts_of(I)]"

/proc/inits_of(image/I)
	return "a=[fmt(initial(I.alpha))] p=[fmt(initial(I.plane))] l=[fmt(initial(I.layer))] px=[fmt(initial(I.pixel_x))],[fmt(initial(I.pixel_y))] d=[fmt(initial(I.dir))] op=[fmt(initial(I.opacity))] de=[fmt(initial(I.density))] ov=[fmt(initial(I.override))] inv=[fmt(initial(I.invisibility))] bl=[fmt(initial(I.blend_mode))] af=[fmt(initial(I.appearance_flags))] mo=[fmt(initial(I.mouse_opacity))] mp=[fmt(initial(I.mouse_over_pointer))],[fmt(initial(I.mouse_drop_pointer))] gs=[fmt(initial(I.glide_size))] am=[fmt(initial(I.animate_movement))] mt=[fmt(initial(I.maptext_width))],[fmt(initial(I.maptext_x))] n=[fmt(initial(I.name))] is=[fmt(initial(I.icon_state))] c=[fmt(initial(I.color))] g=[fmt(initial(I.gender))]"

/proc/same(datum/a, datum/b)
	return "[a:appearance == b:appearance]"

// The overlay left after adding one thing and removing another.
/proc/left(add, remove)
	var/obj/holder/H = new()
	H.overlays += add
	. = length(H.overlays)
	H.overlays -= remove
	return "[.]>[length(H.overlays)]"

/proc/first_overlay(add)
	var/obj/holder/H = new()
	H.overlays += add
	return H.overlays[1]

// --- The game's field-of-view image ------------------------------------------------

// T1: As created.
/proc/t1()
	var/image/fov_image/F = new()
	return all_of(F)

// T2: After play_fov_effect's writes, read from the image and from its appearance.
/proc/mk_fov(angle = 0)
	var/image/fov_image/F = new()
	F.loc = locate(1, 1, 1)
	F.icon_state = "attack"
	F.dir = SOUTH
	if(angle)
		var/matrix/matrix = new
		matrix.Turn(angle)
		F.transform = matrix
	F.mouse_opacity = MOUSE_OPACITY_TRANSPARENT
	return F

/proc/t2()
	var/image/fov_image/F = mk_fov(90)
	return "[all_of(F)] tr=[fmt(F.transform)]|[all_of(F.appearance)]"

// T3: The same look built at run time is the same appearance.
/proc/t3()
	var/image/fov_image/F = mk_fov()
	var/image/I = image('probe.dmi', locate(1, 1, 1), "attack", EFFECTS_LAYER + FOV_EFFECT_LAYER)
	I.dir = SOUTH
	I.plane = FULLSCREEN_PLANE
	I.appearance_flags = RESET_COLOR | RESET_TRANSFORM
	I.mouse_opacity = 0
	var/image/wrong = image('probe.dmi', locate(1, 1, 1), "attack", EFFECTS_LAYER + FOV_EFFECT_LAYER)
	wrong.dir = SOUTH
	wrong.appearance_flags = RESET_COLOR | RESET_TRANSFORM
	wrong.mouse_opacity = 0
	return "[same(F, I)][same(F, wrong)] [left(F, I)]"

// T4: Copies of it.
/proc/t4()
	var/image/fov_image/F = mk_fov()
	var/obj/holder/H = new()
	H.appearance = F
	var/mutable_appearance/M = new(F)
	var/image/I = image(F)
	var/image/J = new()
	J.appearance = F.appearance
	return "[H.plane],[H.layer],[H.appearance_flags]|[M.plane],[M.layer],[M.appearance_flags]|[I.plane],[I.layer],[I.appearance_flags]|[J.plane],[J.layer],[J.appearance_flags]"

// T5: As an overlay, by instance and by type path.
/proc/t5()
	return "[all_of(first_overlay(new /image/fov_image()))]|[all_of(first_overlay(/image/fov_image))]|[left(/image/fov_image, new /image/fov_image())]"

// T6: The game's two /mutable_appearance subtypes.
/proc/t6()
	var/mutable_appearance/emissive_blocker/E = new()
	var/obj/donor/D = new()
	var/mutable_appearance/appearance_mirror/A = new(D.appearance)
	var/mutable_appearance/appearance_mirror/B = new()
	return "[all_of(E)]|[all_of(A)] [A.appearance_ref]|[all_of(B)] [B.appearance_ref]"

// --- /image subtypes ----------------------------------------------------------------

// T7: A plain image, for comparison.
/proc/t7()
	var/image/I = new()
	return "[all_of(I)]|[all_of(I.appearance)]"

// T8: Every number var.
/proc/t8()
	var/image/nums/I = new()
	return "[nums_of(I)]|[nums_of(I.appearance)]"

// T9: Every text var.
/proc/t9()
	var/image/texts/placed/I = new()
	return "[texts_of(I)] tag=[fmt(I.tag)] str='[I]'|[texts_of(I.appearance)]"

// T10: Inherited and partly overridden.
/proc/t10()
	var/image/nums/child/C = new()
	var/image/nums/child/grandchild/G = new()
	return "[all_of(C)]|[all_of(G)]"

// T11: Values stock stores in another form.
/proc/t11()
	var/image/odd/I = new()
	return "[all_of(I)]|[all_of(I.appearance)]|[inits_of(I)]"

// T12: Null in the type.
/proc/t12()
	var/image/nulls/I = new()
	return "[all_of(I)]|[all_of(I.appearance)]"

// T13: Zero in the type.
/proc/t13()
	var/image/zeroes/I = new()
	return "[all_of(I)]|[all_of(I.appearance)]"

// T14: Lists and matrices in the type.
/proc/t14()
	var/image/lists/I = new()
	var/image/lists/J = new()
	. = "[fmt(I.color)] [fmt(I.transform)] [fmt(I.filters)] ov=[length(I.overlays)] a=[I.alpha] [same(I, J)]"
	var/matrix/m = I.transform
	m.a = 9
	I.transform = m
	return "[.]|[fmt(J.transform)] [fmt(I.transform)]"

// T15: Colour matrix beside alpha in the type.
/proc/t15()
	var/image/dyn/I = new()
	var/image/J = new()
	J.color = list(1,0,0, 0,1,0, 0,0,0.5)
	J.alpha = 50
	var/image/K = new()
	K.alpha = 50
	K.color = list(1,0,0, 0,1,0, 0,0,0.5)
	var/image/dyn4/I4 = new()
	var/obj/donor/D = new()
	D.appearance = /image/dyn
	return "[fmt(I.color)] [I.alpha] [same(I, J)][same(I, K)]|[fmt(I4.color)] [I4.alpha]|[initial(I.alpha)] [initial(I4.alpha)]|[fmt(D.color)] [D.alpha]"

// T16: initial() on the instance and on a type path.
/proc/t16()
	var/image/nums/child/I = new()
	I.plane = 1
	I.alpha = 2
	I.name = "changed"
	var/image/P = /image/nums/child
	var/image/Q = /image/texts
	var/image/R = /image
	return "[inits_of(I)]|[inits_of(P)]|[inits_of(Q)]|[inits_of(R)]"

// T17: Reading through a type path without initial().
/proc/t17()
	var/image/P = /image/nums
	var/image/Q = /image/texts
	var/image/R = /image
	return "[fmt(P.plane)],[fmt(P.alpha)],[fmt(P.layer)],[fmt(P.pixel_x)],[fmt(P.appearance_flags)]|[fmt(Q.name)],[fmt(Q.icon_state)],[fmt(Q.color)]|[fmt(R.plane)],[fmt(R.alpha)],[fmt(R.name)]"

// T18: The arguments of new() replace the type's values one by one.
/proc/t18()
	var/obj/holder/H = new()
	var/image/nums/A = new('probe.dmi', H, "s", 5, NORTH, 3, 4)
	var/image/nums/B = new('probe.dmi')
	var/image/nums/C = new('probe.dmi', "s")
	var/image/nums/D = new(icon = 'probe.dmi', layer = 2)
	var/image/texts/E = new('probe.dmi')
	var/image/texts/G = new('probe.dmi', "s")
	return "[nums_of(A)]|[nums_of(B)]|[nums_of(C)]|[nums_of(D)]|[texts_of(E)]|[texts_of(G)]"

// T19: new() with a source takes the source's whole look.
/proc/t19()
	var/obj/donor/D = new()
	var/image/nums/A = new(D)
	var/image/texts/B = new(D)
	var/image/nums/C = new(D.appearance, null, "s", 5)
	var/mutable_appearance/M = new(D)
	var/image/texts/E = new(M)
	var/image/nums/F = new(new /image/texts())
	return "[all_of(A)]|[all_of(B)]|[all_of(C)]|[all_of(E)]|[all_of(F)]"

// T20: `appearance =` on a typed image, both ways.
/proc/t20()
	var/obj/donor/D = new()
	var/image/nums/A = new()
	A.appearance = D
	var/obj/holder/H = new()
	H.appearance = new /image/nums()
	var/obj/holder/H2 = new()
	H2.appearance = /image/nums
	var/image/I = new()
	I.appearance = /image/texts
	return "[all_of(A)]|[H.plane],[H.alpha],[H.layer],[H.pixel_x],[H.dir],[H.density],[H.opacity],[H.glide_size]|[H2.plane],[H2.alpha],[H2.layer],[H2.pixel_x],[H2.dir],[H2.density],[H2.opacity]|[texts_of(I)]"

// T21: Equal to a plain image with the same values written at run time.
/proc/t21()
	var/image/noparent/A = new()
	var/image/I = new()
	I.plane = 5
	I.alpha = 60
	I.pixel_x = 3
	var/image/T = new /image/texts()
	var/image/U = new()
	U.name = "typed name"
	U.desc = "typed desc"
	U.icon = 'probe.dmi'
	U.icon_state = "typed"
	U.gender = FEMALE
	U.suffix = "typed suffix"
	U.text = "T"
	U.maptext = "typed maptext"
	U.color = "#ff0000"
	U.render_source = "src_a"
	U.render_target = "tgt_a"
	return "[same(A, I)] [left(A, I)] [left(I, A)] [same(T, U)] [left(T, U)] [same(new /image/nums(), new /image/nums())]"

// T22: A type with its own New(), with and without the parent call.
/proc/t22()
	var/image/noparent/A = new()
	var/image/withnew/B = new()
	var/image/withnew/C = new('probe.dmi', "s")
	return "[nums_of(A)]|[nums_of(B)] [B.seen]|[nums_of(C)] [C.seen] [fmt(C.icon)] [fmt(C.icon_state)]"

// T23: As overlays: by instance, by type path, and removing one with the other.
/proc/t23()
	return "[nums_of(first_overlay(new /image/nums()))]|[nums_of(first_overlay(/image/nums))]|[texts_of(first_overlay(/image/texts))]|[left(/image/nums, new /image/nums())] [left(new /image/nums(), /image/nums)] [left(/image/texts, new /image/texts())] [left(/image/zeroes, new /image/zeroes())]"

// T24: A dir in the type, with a run-time dir and an argument, as an overlay.
/proc/t24()
	var/image/nums/A = new()
	var/image/nums/B = new()
	B.dir = WEST
	var/image/nums/C = new('probe.dmi', dir = WEST)
	var/image/nums/D = new()
	D.dir = EAST
	return "[first_overlay(A):dir] [first_overlay(B):dir] [first_overlay(C):dir] [first_overlay(D):dir] [same(A, D)]"

// T25: Writing back what the type says, and writing the base value over it.
/proc/t25()
	var/image/nums/A = new()
	A.plane = 1
	A.plane = initial(A.plane)
	var/image/nums/B = new()
	B.plane = FLOAT_PLANE
	B.alpha = 255
	B.pixel_x = 0
	B.name = null
	var/image/texts/T = new()
	T.name = null
	T.color = null
	T.icon_state = null
	return "[same(A, new /image/nums())] [nums_of(B)]|[texts_of(T)]"

// T26: An atom that takes the type's plane keeps it through a copy of a copy.
/proc/t26()
	var/mutable_appearance/M = new(new /image/nums())
	var/mutable_appearance/N = new /mutable_appearance(M)
	var/mutable_appearance/O = new()
	O.appearance = new /image/nums()
	return "[nums_of(M)]|[nums_of(N)]|[nums_of(O)]"

// --- /mutable_appearance subtypes ------------------------------------------------------

// T27: A plain mutable appearance, then a typed one.
/proc/t27()
	var/mutable_appearance/M = new()
	var/mutable_appearance/typed/T = new()
	return "[all_of(M)]|[all_of(T)] [T.own_var]|[all_of(T.appearance)]|[same(M, T)]"

// T28: New() without the parent call.
/proc/t28()
	var/mutable_appearance/typed/noparent/T = new()
	return "[all_of(T)] [T.own_var]|[all_of(T.appearance)]"

// T29: initial() and plain reads through a type path.
/proc/t29()
	var/mutable_appearance/typed/I = new()
	var/mutable_appearance/P = /mutable_appearance/typed
	var/mutable_appearance/typed/Q = /mutable_appearance/typed
	var/mutable_appearance/R = /mutable_appearance
	return "[inits_of(I)]|[inits_of(P)]|[fmt(P.plane)],[fmt(P.alpha)],[fmt(P.layer)],[fmt(P.name)],[fmt(P.icon_state)],[fmt(P.color)],[fmt(Q.own_var)],[fmt(initial(Q.own_var))]|[inits_of(R)]|[fmt(R.plane)],[fmt(R.alpha)],[fmt(R.name)]"

// T30: With a source, and as overlays.
/proc/t30()
	var/obj/donor/D = new()
	var/mutable_appearance/typed/T = new(D)
	return "[all_of(T)]|[all_of(first_overlay(/mutable_appearance/typed))]|[all_of(first_overlay(new /mutable_appearance/typed()))]|[left(/mutable_appearance/typed, new /mutable_appearance/typed())]"

// T31: `appearance = /mutable_appearance/typed`.
/proc/t31()
	var/obj/holder/H = new()
	H.appearance = /mutable_appearance/typed
	var/image/I = new()
	I.appearance = /mutable_appearance/typed
	return "[H.plane],[H.alpha],[H.layer],[H.name],[H.icon_state]|[all_of(I)]"

// --- vars lists --------------------------------------------------------------------------

/proc/var_names(datum/d)
	var/list/out = list()
	for(var/v in d.vars)
		out += v
	return "[length(out)]:[jointext(out, ",")]"

// T32: The names in an image's vars list, in order.
/proc/t32()
	return var_names(new /image())

// T33: The names in a mutable appearance's vars list, in order.
/proc/t33()
	return var_names(new /mutable_appearance())

// T34: A subtype's vars list, with a var of its own.
/proc/t34()
	return "[var_names(new /image/withnew())]|[var_names(new /mutable_appearance/typed())]"

// T35: Reading through vars.
/proc/t35()
	var/image/nums/I = new()
	var/list/L = I.vars
	return "[fmt(L["plane"])],[fmt(L["alpha"])],[fmt(L["layer"])],[fmt(L["pixel_x"])],[fmt(L["type"])],[fmt(L["parent_type"])],[fmt(L["loc"])],[fmt(L["x"])],[fmt(L["realized_overlays"])],[("plane" in L)],[("loc" in L)],[("no_such" in L)],[L.Find("plane") > 0],[fmt(I.vars["name"])]"

// T36: Writing through vars.
/proc/t36()
	var/image/nums/I = new()
	I.vars["plane"] = 3
	I.vars["alpha"] = 300
	I.vars["color"] = "#FF0000"
	I.vars["name"] = "via vars"
	I.vars["icon_state"] = "v"
	I.vars["realized_overlays"] = list(1, 2)
	var/mutable_appearance/M = new()
	M.vars["plane"] = 4
	M.vars["alpha"] = 12
	M.vars["name"] = "ma via vars"
	var/obj/holder/H = new()
	I.vars["loc"] = H
	return "[I.plane],[I.alpha],[I.color],[I.name],[I.icon_state],[length(I.realized_overlays)],[I.loc == H]|[M.plane],[M.alpha],[M.name]"

// T37: Every value read through vars equals the direct read.
/proc/t37()
	var/image/texts/I = new()
	var/mutable_appearance/M = new(new /obj/donor())
	return "[fmt(I.vars["name"])],[fmt(I.vars["desc"])],[fmt(I.vars["icon_state"])],[fmt(I.vars["gender"])],[fmt(I.vars["color"])],[fmt(I.vars["maptext"])],[fmt(I.vars["dir"])],[fmt(I.vars["overlays"])],[fmt(I.vars["filters"])],[fmt(I.vars["transform"])]|[fmt(M.vars["name"])],[fmt(M.vars["plane"])],[fmt(M.vars["layer"])],[fmt(M.vars["pixel_x"])],[fmt(M.vars["appearance_flags"])],[fmt(M.vars["overlays"])],[fmt(M.vars["transform"])]"

// T38: issaved() and initial() through vars.
/proc/t38()
	var/image/nums/I = new()
	I.plane = 1
	return "[fmt(initial(I.vars["plane"]))],[issaved(I.vars["plane"])],[issaved(I.plane)],[issaved(I.loc)]"

// --- Turfs ---------------------------------------------------------------------------------

// T39: A turf keeps glide_size and animate_movement through `appearance =`.
/proc/t39()
	var/turf/T = locate(1, 1, 1)
	var/mutable_appearance/M = new()
	M.glide_size = 6
	M.animate_movement = 3
	T.appearance = M
	. = "[T:appearance:glide_size],[T:appearance:animate_movement]"
	var/obj/holder/H = new()
	H.appearance = T
	. += "|[H.glide_size],[H.animate_movement]"
	var/image/I = image(T)
	. += "|[I.glide_size],[I.animate_movement]"
	. += "|[T.appearance == M.appearance]"
	var/turf/U = locate(2, 1, 1)
	. += "|[U:appearance:glide_size],[U:appearance:animate_movement]"

// T40: The same for an area.
/proc/t40()
	var/area/A = new()
	var/mutable_appearance/M = new()
	M.glide_size = 6
	M.animate_movement = 3
	A.appearance = M
	. = "[A:appearance:glide_size],[A:appearance:animate_movement]"
	var/obj/holder/H = new()
	H.appearance = A
	. += "|[H.glide_size],[H.animate_movement]|[A.appearance == M.appearance]"

// --- The rest ----------------------------------------------------------------------------

// T41: x, y and z of an image.
/proc/t41()
	var/image/I = image('probe.dmi', locate(2, 1, 1))
	var/obj/holder/H = new(locate(2, 1, 1))
	var/image/J = image('probe.dmi', H)
	return "[I:x],[I:y],[I:z]|[J:x],[J:y],[J:z]|[I.vars["x"]]"

// T42: Pointer vars: unset, null and 0.
/proc/t42()
	var/image/A = new()
	var/image/B = new()
	B.mouse_over_pointer = 0
	var/image/C = new()
	C.mouse_drop_pointer = 0
	var/image/D = new()
	D.mouse_drop_pointer = null
	var/image/pointers/E = new()
	return "[same(A, B)][same(C, D)][same(A, C)][same(B, E)]|[fmt(A.mouse_over_pointer)],[fmt(B.mouse_over_pointer)],[fmt(C.mouse_drop_pointer)],[fmt(D.mouse_drop_pointer)],[fmt(E.mouse_over_pointer)]|[fmt(B:appearance:mouse_over_pointer)],[fmt(C:appearance:mouse_drop_pointer)],[fmt(D:appearance:mouse_drop_pointer)]"

// T43: One type var at a time against the same run-time write.
/proc/t43()
	var/list/writes = list("alpha" = 100, "plane" = 7, "layer" = 8, "pixel_x" = 9, "pixel_w" = 9, "dir" = EAST, "opacity" = 1, "density" = 1, "override" = 1, "invisibility" = 3, "luminosity" = 2, "blend_mode" = BLEND_ADD, "appearance_flags" = KEEP_TOGETHER, "mouse_opacity" = 2, "mouse_drop_zone" = 1, "mouse_over_pointer" = 2, "mouse_drop_pointer" = 4, "glide_size" = 5, "animate_movement" = 2, "infra_luminosity" = 1, "maptext_width" = 64, "maptext_x" = 66, "name" = "n", "desc" = "d", "icon" = 'probe.dmi', "icon_state" = "s", "gender" = FEMALE, "suffix" = "x", "text" = "T", "maptext" = "m", "color" = "#ff0000", "render_source" = "src_a", "render_target" = "tgt_a")
	var/list/out = list()
	for(var/v in writes)
		var/path = text2path("/image/one/v_[v]")
		var/image/A = new path()
		var/image/B = new()
		B.vars[v] = writes[v]
		var/image/C = new()
		out += "[v]=[fmt(A.vars[v])],[same(A, B)][same(A, C)]"
	return jointext(out, " ")

// T44: Reads through an atom's type path, for comparison with T17.
/proc/t44()
	var/obj/donor/P = /obj/donor
	return "[fmt(P.plane)],[fmt(P.alpha)],[fmt(P.name)],[fmt(P.color)],[fmt(P.vars)]"

// T45: The rest of the built-in names through vars, on an image and on a copy.
/proc/t45()
	var/image/nums/I = new()
	var/list/out = list()
	for(var/v in list("animate_movement", "y", "z", "screen_loc", "pixel_step_size", "glide_size", "vis_contents", "tag", "suffix", "text", "underlays", "visibility", "luminosity", "contents", "verbs", "override", "icon_w", "icon_z", "mouse_over_pointer", "maptext_width"))
		out += "[v]=[fmt(I.vars[v])]"
	return jointext(out, " ")

// T46: Lists and a matrix in a mutable appearance's type.
/proc/t46()
	var/mutable_appearance/lists/M = new()
	var/mutable_appearance/lists/N = first_overlay(/mutable_appearance/lists)
	return "[fmt(M.color)] [fmt(M.transform)] ov=[length(M.overlays)] a=[M.alpha]|[fmt(N.color)] [fmt(N.transform)] ov=[length(N.overlays)] a=[N.alpha]"

// T47: The type values of every type found by typesof(), and what kind of path they are.
/proc/t47()
	var/list/out = list()
	for(var/path in typesof(/image/nums))
		var/image/I = new path()
		out += "[path]=[I.plane],[I.alpha],[I.appearance_flags],[I.type == path],[istype(I, /image/nums)],[ispath(path, /image)]"
	var/image/nums/child/C = new()
	var/image/P = /image/nums/child
	out += "[C.parent_type == /image/nums],[P.parent_type == /image/nums],[initial(C.parent_type) == /image/nums],[fmt(P.parent_type)],[fmt(initial(P.type))]"
	return jointext(out, " ")

// T48: The alpha a compiled #rrggbbaa colour carries.
/proc/t48()
	var/image/texts/alpha_text/I = new()
	return "[I.color] [I.alpha] [fmt(initial(I.color))] [fmt(initial(I.alpha))]|[first_overlay(I):alpha] [first_overlay(/image/texts/alpha_text):alpha]"

// T49: A change to one image's colour matrix leaves its type and the next image alone.
/proc/t49()
	var/image/dyn4/I = new()
	I.alpha = 128
	var/image/dyn4/J = new()
	// dd.exe drops a type's matrix on the first alpha write (I.color is null): a known gap.
	return "[I.alpha]|[fmt(J.color)] [J.alpha]|[fmt(initial(J.color))]"
