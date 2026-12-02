/datum/ruin_pair
/area/chamber
/area/template_noop
/turf/template_noop
/obj/relic
	var/note
	var/list/marks
	var/initialized

/obj/relic/proc/Initialize(mapload)
	initialized = mapload && istype(loc,/turf/rock)

/proc/ruin_start()
	var/result = RD("rd_template_define")(/datum/ruin_pair,"pair.dmm")
	if(!islist(result) || length(result) != 1 || result[1] != /area/chamber)
		return "done: registration [result]"
	var/list/spec = recipe()
	var/list/template = list("type"=/datum/ruin_pair,"id"="pair","width"=2,"height"=2,
		"cost"=1,"mineral_cost"=0,"weight"=0.5,"duplicates"=0,"forced"=1,"unpickable"=0,"exclude"=list(),"linked"=list())
	spec["ruins"] = list("budget"=1,"mineral_budget"=0,"templates"=list(template))
	var/handle = RD("rd_planet_define")(spec)
	job = RD("rd_planet_submit")(handle,list("seed"=17,"width"=64,"height"=64,"band"=0,"deadline"=null))
	await_plan()
	return "started"

/proc/ruin_finish()
	if(!waited)
		return "pending"
	var/list/rows = RD("rd_planet_take")(job,"ruins",4)
	if(length(rows)!=1)
		return "done: plan count"
	var/list/row=rows[1]
	var/turf/t = locate(1+row[1],1+row[2],1)
	var/turf/noop = locate(t.x+1,t.y+1,1)
	var/old_type = noop.type
	var/old_area = noop.loc
	var/list/bindings = list("origin"=locate(1,1,1))
	if(!istext(RD("rd_ruin_spawn")(job,1,bindings)) || t.type==/turf/rock)
		return "done: partial stamp"
	var/area/chamber/a = new
	bindings[/area/chamber] = a
	var/list/batches=RD("rd_ruin_spawn")(job,1,bindings)
	if(!islist(batches) || length(batches)!=1 || length(batches[1])!=6 || t.type!=/turf/rock || t.loc!=a || !(t in a.contents))
		return "done: ground or count"
	if(noop.type!=old_type || noop.loc!=old_area)
		return "done: noop"
	var/list/objs = batches[1]
	for(var/i in 1 to length(objs))
		var/obj/relic/r=objs[i]
		if(r.initialized || !(r in r.loc.contents))
			return "done: early init or contents"
		r.Initialize(1)
		if(!r.initialized)
			return "done: init"
		if(i%2)
			if(r.note!="etched" || r.dir!=4 || r.marks["left"]!=3)
				return "done: override [r.note] [r.dir] [r.marks?["left"]]"
			r.marks["left"]=99
		else if(r.note || r.marks)
			return "done: shared edit"
	try
		RD("rd_ruin_spawn")(job,1,bindings)
		return "done: repeated stamp"
	catch(var/exception/e)
		if(!findtext(e.name,"already stamped"))
			return "done: unexpected error [e.name]"
	RD("rd_job_free")(job)
	return "done:ok [row[1]],[row[2]]"
