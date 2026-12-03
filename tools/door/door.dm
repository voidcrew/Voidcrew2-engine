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
    private_destination = destination
    private_port = port
    private_secret = secret

/world/Topic()
    return null

/client
    authenticate = 1

/client/New(topic_data)
    if(!private_destination || connection != "seeker" || !address || address == "::1" || findtext(address, "127.") == 1 || findtext(lowertext(address), "::ffff:127.") == 1 || !ckey || findtext(key, "Guest-") == 1)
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

    // Only this retry bit is recognized. It can stop a loop, never grant access.
    var/retried = topic_data == "retry=1" || topic_data == "?retry=1"
    . = ..(null)
    if(.)
        spawn(1)
            forward_when_ready(retried)

/client/Topic()
    return null

/client/proc/forward_when_ready(retried)
    var/waiting = 0
    while(src)
        var/url = "http://127.0.0.1:[private_port]/issue/[private_secret]/[url_encode(address)]/[url_encode(key)]"
        var/list/response = world.Export(url)
        if(!src)
            return
        if(islist(response) && findtext(response["STATUS"], "200") == 1 && response["CONTENT"])
            var/pass = file2text(response["CONTENT"])
            if(istext(pass) && length(pass) == 64 && hex_pass.Find(pass))
                var/suffix = retried ? "&retry=1" : ""
                src << link("[private_destination]?rd=[pass][suffix]")
                return
        if(!waiting)
            src << "Waiting for the game server. You will be connected when it is ready."
            waiting = 1
        sleep(10 + rand(0, 5))
