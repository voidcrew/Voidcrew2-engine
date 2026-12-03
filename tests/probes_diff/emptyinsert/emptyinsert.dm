// Insert into a fresh /icon() keeps Width()/Height() at zero. Named states
// still have pixels, which TG's getFlatIcon() blends into its portrait.

/proc/t1()
	var/icon/source = icon('sq.png')
	var/icon/destination = new /icon()
	destination.Insert(source, "state", SOUTH, 1, 0)
	return "[destination.Width()]x[destination.Height()]|[jointext(destination.IconStates(), ",")]"

/proc/t2()
	var/icon/source = icon('sq.png')
	var/icon/destination = new /icon()
	destination.Insert(source, "", 1, 1, 0)
	return "[destination.Width()]x[destination.Height()]|[jointext(destination.IconStates(), ",")]"

// The shape TG uses: build a zero-sized /icon with Insert, then insert it as
// the source of a second Insert.
/proc/t3()
	var/icon/source = icon('sq.png')
	var/icon/partial = new /icon()
	partial.Insert(source, "", SOUTH, 1, 0)
	var/icon/out = icon('sq.png')
	out.Insert(partial, dir = 1)
	return "[out.Width()]x[out.Height()]"

// Granular checks without IconStates()/jointext.
/proc/t4()
	var/icon/destination = new /icon()
	destination.Insert(icon('sq.png'), "state", SOUTH, 1, 0)
	return "[destination.Width()]x[destination.Height()]"

/proc/t5()
	var/icon/destination = new /icon()
	destination.Insert(icon('sq.png'), "state", SOUTH, 1, 0)
	return "[length(icon_states(destination))]"

/proc/t6()
	var/icon/partial = new /icon()
	partial.Insert(icon('sq.png'), "", SOUTH, 1, 0)
	var/icon/out = icon('sq.png')
	out.Insert(partial, dir = 1)
	return "ok:[out.Width()]x[out.Height()]"

/proc/t7()
	var/icon/partial = new /icon()
	partial.Insert(icon('sq.png'), "", SOUTH, 1, 0)
	return "partial:[partial.Width()]x[partial.Height()]"

/proc/t8()
	var/icon/z = new /icon()
	var/icon/o = icon('sq.png')
	o.Insert(z, dir = 1)
	return "ok:[o.Width()]x[o.Height()]"

/proc/t9()
	var/icon/z = new /icon()
	var/icon/o = icon('sq.png')
	o.Insert(z, "", 1, 1, 0)
	return jointext(icon_states(o), ",")

// ---- Edge cases for Insert() on zero-sized /icon values ----
// All arguments are positional: named-argument builtin binding is a separate
// pre-existing issue and is deliberately not exercised here.

/proc/state_names(var/icon/I)
    return jointext(icon_states(I), ",")

/proc/fresh_zero()
    return new /icon()

// Baselines: what the fixture states look like before any Insert.
/proc/t10()
    var/icon/I = icon('variants.dmi')
    return "[I.Width()]x[I.Height()]|[state_names(I)]"

/proc/t11()
    return state_names(icon('dirs.dmi'))

/proc/t12()
    var/icon/z = fresh_zero()
    return "[z.Width()]x[z.Height()]|[state_names(z)]"

/proc/t13()
    var/icon/z = fresh_zero()
    z.Insert(icon('sq.png'), "s", 1, 1, 0)
    return "[state_names(z)]|[jointext(z.IconStates(), ",")]"

// Zero-sized destination metadata.
/proc/t14()
    var/icon/z = fresh_zero()
    z.Insert(icon('sq.png'), "a", 1, 1, 0)
    z.Insert(icon('sq.png'), "b", 2, 1, 0)
    return "[z.Width()]x[z.Height()]|[state_names(z)]"

/proc/t15()
    var/icon/z = fresh_zero()
    z.Insert(icon('sq.png'), "a", 1, 1, 0)
    z.Insert(icon('sq.png'), "a", 1, 1, 1)
    return "[z.Width()]x[z.Height()]|[state_names(z)]"

/proc/t16()
    var/icon/z = fresh_zero()
    z.Insert(icon('sq.png'), "a", 1, 1, 0)
    z.Insert(icon('sq.png'), "a", 2, 2, 0)
    return "[z.Width()]x[z.Height()]|[state_names(z)]"

/proc/t17()
    var/icon/z = fresh_zero()
    z.Insert('sq.png', "r", 1, 1, 0)
    return "[z.Width()]x[z.Height()]|[state_names(z)]"

// Direction and frame edge values on a zero-sized destination.
/proc/t18()
    var/icon/z = fresh_zero()
    z.Insert(icon('sq.png'), "x", 0, 1, 0)
    return "[z.Width()]x[z.Height()]|[state_names(z)]"

/proc/t19()
    var/icon/z = fresh_zero()
    z.Insert(icon('sq.png'), "x", 3, 1, 0)
    return "[z.Width()]x[z.Height()]|[state_names(z)]"

/proc/t20()
    var/icon/z = fresh_zero()
    z.Insert(icon('sq.png'), "x", 99, 1, 0)
    return "[z.Width()]x[z.Height()]|[state_names(z)]"

/proc/t21()
    var/icon/z = fresh_zero()
    z.Insert(icon('sq.png'), "x", 1, 0, 0)
    return "[z.Width()]x[z.Height()]|[state_names(z)]"

/proc/t22()
    var/icon/z = fresh_zero()
    z.Insert(icon('sq.png'), "x", 1, -1, 0)
    return "[z.Width()]x[z.Height()]|[state_names(z)]"

/proc/t23()
    var/icon/z = fresh_zero()
    z.Insert(icon('sq.png'), "x", 1, 17, 0)
    return "[z.Width()]x[z.Height()]|[state_names(z)]"

/proc/t24()
    var/icon/z = fresh_zero()
    z.Insert(icon('sq.png'), "x", 1, 20, 0)
    return "[z.Width()]x[z.Height()]|[state_names(z)]"

/proc/t25()
    var/icon/z = fresh_zero()
    z.Insert(icon('sq.png'), "x", 1, 1, 0, -1)
    return "[z.Width()]x[z.Height()]|[state_names(z)]"

// The same edge values on a non-zero destination.
/proc/t26()
    var/icon/I = icon('sq.png')
    I.Insert(icon('sq.png'), "x", 3, 1, 0)
    return "[I.Width()]x[I.Height()]|[state_names(I)]"

/proc/t27()
    var/icon/I = icon('sq.png')
    I.Insert(icon('sq.png'), "x", 1, 17, 0)
    return "[I.Width()]x[I.Height()]|[state_names(I)]"

// Inserting a source with recorded states carries the requested state name.
/proc/t28()
    var/icon/z = fresh_zero()
    z.Insert(icon('sq.png'), "carried", 1, 1, 0)
    var/icon/I = icon('sq.png')
    I.Insert(z, "dropped", 1, 1, 0)
    return "[I.Width()]x[I.Height()]|[state_names(I)]"

// Alias identity: dd.exe mutates the icon in place.
/proc/t29()
    var/icon/a = fresh_zero()
    var/icon/b = a
    a.Insert(icon('sq.png'), "alias", 1, 1, 0)
    return "[a == b]|[a.Width()]|[b.Width()]|[state_names(b)]"

// Multi-frame / multi-direction source, omitted dir and frame.
/proc/t30()
    var/icon/z = fresh_zero()
    z.Insert(icon('variants.dmi'), "walk")
    return "[z.Width()]x[z.Height()]|[state_names(z)]"

/proc/t31()
    var/icon/I = icon('sq.png')
    I.Insert(icon('variants.dmi'), "walk")
    return "[I.Width()]x[I.Height()]|[state_names(I)]"

/proc/t32()
    var/icon/z = fresh_zero()
    z.Insert(icon('dirs.dmi'), "d", SOUTH, 1, 0)
    z.Insert(icon('dirs.dmi'), "d", EAST, 1, 0)
    return "[z.Width()]x[z.Height()]|[state_names(z)]"

// Movement states and icon_states(icon, 1) / IconStates(1).
/proc/t33()
    var/icon/I = icon('variants.dmi')
    return "m0=[state_names(I)]|m1=[jointext(icon_states(I, 1), ",")]"

/proc/t34()
    var/icon/I = icon('variants.dmi')
    return "m0=[jointext(I.IconStates(), ",")]|m1=[jointext(I.IconStates(1), ",")]"

/proc/solid_tile(w, h, paint)
    var/icon/tile = icon('sq.png')
    tile.Scale(w,h)
    tile.DrawBox(paint,1,1,w,h)
    return tile

/proc/portrait_layer()
    var/icon/layer = new /icon()
    layer.Insert(solid_tile(2,3,"#11dd33"), "", SOUTH, 1, 0)
    return layer

/proc/t35()
    var/icon/layer = portrait_layer()
    var/icon/poster = solid_tile(4,4,"#b9c0c7")
    poster.Blend(layer,ICON_OVERLAY)
    return "[layer.Width()]x[layer.Height()]|[layer.GetPixel(2,3)]|[poster.GetPixel(2,3)]|[poster.GetPixel(4,4)]"

/proc/t36()
    var/icon/layer = portrait_layer()
    var/icon/selected = icon(layer,"",SOUTH,1,0)
    var/icon/reloaded = icon(fcopy_rsc(layer))
    return "[selected.Width()]x[selected.Height()]|[selected.GetPixel(2,3)]|[reloaded.GetPixel(2,3)]"

/proc/t37()
    var/icon/layer = portrait_layer()
    layer.Scale(4,4)
    layer.DrawBox("#dd3322",1,1,1,1)
    return "[layer.Width()]x[layer.Height()]|[layer.GetPixel(1,1)]|[layer.GetPixel(4,4)]"

/proc/t38()
    var/icon/layer = portrait_layer()
    layer.Insert(solid_tile(4,4,"#6688cc"),"large",SOUTH,1)
    var/icon/poster = solid_tile(5,5,"#b9c0c7")
    poster.Insert(layer,"copied",SOUTH,1)
    return "[layer.Width()]x[layer.Height()]|[layer.GetPixel(4,4)]|[layer.GetPixel(4,4,"large")]|[poster.Width()]x[poster.Height()]|[poster.GetPixel(4,4,"copied")]"

/proc/t39()
    var/icon/layer = portrait_layer()
    var/icon/shared = layer
    layer.Blend("#ff0000",ICON_MULTIPLY)
    return "[shared.GetPixel(1,1)]|[shared.GetPixel(2,3)]|[shared.Width()]"

/proc/t40()
    var/icon/layer = portrait_layer()
    var/icon/overlay = solid_tile(1,1,"#8866cc")
    layer.Blend(overlay, ICON_OVERLAY, x=2, y=3)
    return "[layer.GetPixel(1,1)]|[layer.GetPixel(2,3)]"
