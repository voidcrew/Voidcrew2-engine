// One HUD parallax layer. A view change replaces all the offset copies of
// its texture. Walking changes its position between view changes.
/atom/movable/screen/proc/retile(width, height)
	var/static/grid = 32 * 15
	var/static/scale = 32 / grid
	var/radius_x = -round(-((width / 2) * scale)) + 1
	var/radius_y = -round(-((height / 2) * scale)) + 1
	var/list/tiles = list()
	for(var/x in -radius_x to radius_x)
		for(var/y in -radius_y to radius_y)
			if(x == 0 && y == 0)
				continue
			var/mutable_appearance/tile = new
			tile.icon_state = "stars"
			tile.pixel_w = grid * x
			tile.pixel_z = grid * y
			tiles += tile
	overlays = null
	var/cleared = length(overlays)
	overlays += tiles
	return "[length(tiles)]/[cleared]/[length(overlays)]"

/proc/t1()
	var/atom/movable/screen/layer = new
	var/list/observed = list()
	for(var/i in 1 to 5)
		observed += layer.retile(15, 15)
		layer.pixel_w += 32
	return jointext(observed, ",")

/proc/t2()
	var/atom/movable/screen/layer = new
	var/list/observed = list()
	observed += layer.retile(15, 15)
	observed += layer.retile(94, 90)
	observed += layer.retile(94, 90)
	layer.overlays.Cut()
	observed += "cut=[length(layer.overlays)]"
	observed += layer.retile(15, 15)
	return jointext(observed, ",")
