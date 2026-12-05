// The same world.Export GET made more than once in one world process: does each call
// reach the HTTP server, or does a later call get an earlier answer back?
//
// The stock front door (tools/door/door.dm) asks the engine for a fresh challenge with the
// same URL on every visit. A repeated answer would be a spent challenge, and the player would
// wait at the door for ever. tests/tools/check_export_twice.py starts a stub server that
// answers every request with a new body, writes its port to exporttwice_port.txt and runs
// this world on dd.exe. The differential suite runs it without the stub: nothing listens on
// the port, and both engines must report two failed calls.

/world
	name = "exporttwice probe"
	tick_lag = 1

var/et_started = 0
var/et_result = "pending"

/proc/et_number(file, fallback)
	var/n = fexists(file) ? text2num(file2text(file)) : null
	return (isnum(n) && n >= 0) ? n : fallback

// "null" for a failed call, else the status class and the body.
/proc/et_get(url)
	var/list/r = world.Export(url)
	if(!islist(r))
		return "null"
	var/content = r["CONTENT"]
	return "[findtext(r["STATUS"], "200") == 1 ? "200" : "other"]:[content ? file2text(content) : ""]"

// world.Export sleeps until the request ends. dd.exe calls t1 once and waits; the runtime
// harness polls t1 until the answer is in.
/proc/t1()
	if(!et_started)
		et_started = 1
		if(!fexists("exporttwice_port.txt"))
			// No stub: two calls to a closed port (a refused connection takes a second or two).
			var/closed = "http://127.0.0.1:30919/challenge"
			var/n1 = et_get(closed)
			var/n2 = et_get(closed)
			et_result = "done|nostub=[n1],[n2]"
			return et_result
		var/port = et_number("exporttwice_port.txt", 30919)
		var/gap = et_number("exporttwice_gap.txt", 0)
		var/base = "http://127.0.0.1:[port]"
		// /challenge carries the engine issuer's headers (Cache-Control: no-store).
		var/a1 = et_get("[base]/challenge")
		var/a2 = et_get("[base]/challenge")
		if(gap)
			sleep(gap)
		var/a3 = et_get("[base]/challenge")
		// /plain carries no caching header at all.
		var/b1 = et_get("[base]/plain")
		var/b2 = et_get("[base]/plain")
		// The door's cure if a repeat is served from a cache: a query that differs per call.
		var/c1 = et_get("[base]/challenge?n=1")
		var/c2 = et_get("[base]/challenge?n=2")
		et_result = "done|nostore=[a1],[a2],[a3]|plain=[b1],[b2]|query=[c1],[c2]"
	return et_result
