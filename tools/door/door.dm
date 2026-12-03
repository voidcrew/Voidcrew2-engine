// Stock DreamDaemon alone authenticates these clients. Run in a private directory
// under a service identity that can read door.json; restrict the file to that identity.
var/private_destination
var/private_port
var/private_secret
var/regex/hex_pass = regex(@"^[0-9a-f]{64}$")

/world
    name = "Connecting"
    maxx = 1
    maxy = 1
    maxz = 1
    visibility = 0

/world/New()
    ..()
    var/list/config = json_decode(file2text("door.json"))
    var/regex/endpoint = regex(@"^byond://[a-zA-Z0-9.-]+:[0-9]+$")
    if(!islist(config))
        return
    var/destination = config["engine"]
    var/port = config["issuer_port"]
    var/secret = config["secret"]
    if(!istext(destination) || !endpoint.Find(destination) || !isnum(port) || port < 1 || port > 65535 || port != round(port) || !istext(secret) || length(secret) != 64 || !hex_pass.Find(secret))
        world.log << "Front door configuration invalid."
        return
    // The engine recomputes proofs made with these built-ins. Admit nobody if this BYOND
    // version does not give the text the engine expects for them.
    if(lowertext(sha1("abc")) != "a9993e364706816aba3e25717850c26c9cd0d89d" || door_field("Az 09") != "417a203039")
        world.log << "Front door self-test failed."
        return
    private_destination = destination
    private_port = port
    private_secret = secret
    world.log << "Front door self-test passed."

/world/Topic()
    return null

// A request field: the lowercase hex of 1 to 64 printable ASCII characters. Nothing between
// this world and the engine can rewrite hex. Any other text has no pass to ask for.
/proc/door_field(text)
    if(!istext(text) || !length(text) || length(text) > 64)
        return null
    . = ""
    for(var/i in 1 to length(text))
        var/code = text2ascii(text, i)
        if(code < 32 || code > 126)
            return null
        . += num2text(code, 2, 16)
    return lowertext(.)

// One loopback request. Only a 200 with exactly 64 hex digits is an answer.
/proc/door_fetch(url)
    var/list/response = world.Export(url)
    if(!islist(response) || findtext(response["STATUS"], "200") != 1 || !response["CONTENT"])
        return null
    var/answer = file2text(response["CONTENT"])
    if(istext(answer) && length(answer) == 64 && hex_pass.Find(answer))
        return answer
    return null

// Nobody at the door is shown to anybody else, and nothing about a player outlives the visit.
// The default would name each mob after its key, put it on the one turf in everyone's view,
// and keep it there after the player has gone.
/mob
    name = "visitor"

/mob/Login()
    name = "visitor"
    loc = null

/mob/Logout()
    ..()
    del(src)

/client
    authenticate = 1

/client/New(topic_data)
    if(!private_destination || connection != "seeker" || !address || address == "::1" || findtext(address, "127.") == 1 || findtext(lowertext(address), "::ffff:127.") == 1 || !ckey || findtext(key, "Guest-") == 1 || !door_field(address) || !door_field(key) || !door_field(ckey))
        return null
    // Only this retry bit is recognized. It can stop a loop, never grant access.
    var/retried = topic_data == "retry=1" || topic_data == "?retry=1"
    . = ..(null)
    if(.)
        spawn(1)
            forward_when_ready(retried)

/client/Topic()
    return null

// Ask the engine for a pass for this client's own address and key. The secret stays in this
// process: the engine gets a proof that only fits its own fresh challenge and these fields.
/client/proc/request_pass()
    var/a = door_field(address)
    var/k = door_field(key)
    var/c = door_field(ckey)
    if(!a || !k || !c)
        return null
    var/issuer = "http://127.0.0.1:[private_port]"
    var/challenge = door_fetch("[issuer]/challenge")
    if(!challenge)
        return null
    var/inner = lowertext(sha1("[private_secret]/[challenge]/[a]/[k]/[c]"))
    var/proof = lowertext(sha1("[private_secret]/[inner]"))
    return door_fetch("[issuer]/issue/[challenge]/[proof]/[a]/[k]/[c]")

/client/proc/forward_when_ready(retried)
    var/waiting = 0
    while(src)
        var/pass = request_pass()
        if(!src)
            return
        if(pass)
            var/suffix = retried ? "&retry=1" : ""
            src << link("[private_destination]?rd=[pass][suffix]")
            // A stock client has left by now. Nothing else keeps a place here.
            sleep(50)
            if(src)
                del(src)
            return
        if(!waiting)
            src << "Waiting for the game server. You will be connected when it is ready."
            waiting = 1
        sleep(10 + rand(0, 5))
