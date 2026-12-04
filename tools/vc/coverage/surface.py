"""Reviewed, feature-specific joins across compiler, VM, wire, game and client boundaries."""
import re
import subprocess

from catalog import MOUSE, ROOT, ref_id
from client_checks import smallest_check
from engine import assign, in_function, locate, production_sources, MAIN, EXEC, WIRE, SERVER, MESSAGES


def enrich(cat,game):
    builtins = "src/runtime/builtins.rs"
    builtin_vars = "src/runtime/builtin_vars.rs"
    client = "src/runtime/client.rs"
    dispatch = "src/runtime/dispatch.rs"
    state = "src/runtime/state.rs"
    movement = "src/runtime/movement.rs"
    savefile_vm = "src/runtime/savefile_vm.rs"
    appearance = "src/runtime/appearance.rs"
    heap = "src/runtime/heap.rs"
    regex_rs = "src/runtime/regex.rs"
    vis_rs = "src/runtime/vis.rs"
    net_vis = "src/net/vis.rs"
    net_images = "src/net/images.rs"
    client_images = "src/runtime/client_images.rs"
    scheduler = "src/runtime/scheduler.rs"
    ticker = "src/runtime/ticker.rs"
    proc_refs = "src/runtime/proc_refs.rs"
    arith = "src/runtime/arith.rs"
    bytecode = "src/bytecode.rs"
    binary = "src/binary.rs"
    layout = "src/format/layout.rs"
    lifecycle = "src/lifecycle.rs"
    rt_lifecycle = "src/runtime/lifecycle.rs"
    spatial = "src/runtime/spatial.rs"
    textref = "src/runtime/textref.rs"
    commands_rs = "src/commands.rs"
    server_lifecycle = "src/net/server_lifecycle.rs"
    initializers = "src/runtime/initializers.rs"

    db_ops = {"Open":"OPEN","Close":"CLOSE","Error":"ERROR_CODE","ErrorMsg":"ERROR","Add":"QUERY_ADD",
              "Execute":"QUERY_EXEC","NextRow":"QUERY_NEXT","Reset":"QUERY_RESET","RowsAffected":"QUERY_ROWS_AFFECTED",
              "Columns":"ROW_COLUMN_NAMES","GetColumn":"ROW_COLUMN_VALUE","GetRowData":"ROW_LIST","Clear":"QUERY_CLEAR"}
    published_skin = in_function(SERVER,"send_skin",r'\.send\(S2C_SKIN_TEXT,')
    browse_send = locate(MAIN,r'server\.send_to_clients\(&clients, net::messages::S2C_BROWSE,')
    winset_send = locate(MAIN,r'server\.send_to_clients\(&clients, net::messages::S2C_WINSET,')
    output_send = locate(MAIN,r'server\.send_to_clients\(&clients, net::messages::S2C_OUTPUT,')
    winget_send = locate(MAIN,r'server\.send_winget_query\(')
    browse_rsc_send = locate(MAIN,r'server\.send_browse_rsc\(')
    frame_send = locate(MAIN,r'server\.send_to_clients\(&clients, typ,')
    file_send = locate(MAIN,r'server\.send_file\(')
    verb_dispatch = locate(MAIN,r'Command::Verb\(verb\) => dispatch_verbs')
    quit_handler = locate(SERVER,r'C2S_QUIT =>')

    browse_file = in_function(EXEC,"queue_browse","browse_file")
    output_file = in_function(EXEC,"queue_output","output_file")
    list_winset = in_function(EXEC,"winset_text","list_to_params")

    for row in cat.values():
        leaf = row.label.rsplit("/",1)[-1]
        catname = row.category
        if catname == "icon proc":
            path = "src/runtime/icons.rs"
            start = int(locate(path,r"fn icon_method_call").split(":")[-1])
            if leaf=="New":
                evidence = locate(EXEC,r"self.icon_new\(")
            else:
                evidence = locate(path,rf'^            "{leaf}"(?: \| "[^"]+")* =>',start,start+65)
            assign(row,"implemented",[evidence],"Icon method reads or transforms icon pixel data.")
        if catname == "matrix proc":
            assign(row,"implemented",[locate(builtins,rf'"{leaf}" => \d+,'),locate(builtins,r'let result = match self.matrix_op')],"Matrix method selects and executes its transformation.")
        if catname in {"database proc","database/query proc"}:
            owner = "Database" if catname=="database proc" else "Query"
            op = "QUERY_ABORT" if leaf=="Close" and owner=="Query" else db_ops.get(leaf)
            if op:
                assign(row,"implemented",[locate("src/runtime/database.rs",rf'\(Kind::{owner}, {op}\) =>')],"SQLite database operation executes for this receiver and method code.")
        if catname == "savefile var":
            pattern = rf'^            "{leaf}" =>'
            if leaf=="byond_build":
                pattern = r'if name == "byond_version" \{ 0 \} else \{ 16 \}'
            assign(row,"implemented",[locate(savefile_vm,pattern)],"Savefile cursor, file metadata or compatibility bits are accessed by the native handle.")
        if catname == "list proc" and leaf in ("Copy","Cut"):
            assign(row,"implemented",[locate(builtins,r'^            "Copy" \| "Cut" =>')],"List method copies or removes a bounded range.")
        if catname == "list var" and leaf=="len":
            assign(row,"implemented",[locate(EXEC,r'Var::Field\(id\) if \*id == f.world.len_id')],"The VM reads or updates the list backing length.")
        if catname=="regex proc":
            func = {"Find":"find","Replace":"replace","New":"new"}.get(leaf)
            assign(row,"implemented",[locate(regex_rs,rf'fn regex_{func}\(')],"Compiled regex is created, matched or applied to a replacement.")
        if catname=="atom proc" and leaf.lower() in MOUSE:
            assign(row,"implemented",[locate(client,'"'+leaf+'"'),locate(client,r'self.call_as\(proc,.*argv\[1\.\.\]')],"Default client callback dispatches the mouse event to the atom.")
        if catname=="client proc" and leaf in {"Move","New","Del","Topic","Stat","MeasureText","North","South","East","West","Northeast","Northwest","Southeast","Southwest"}:
            assign(row,"implemented",[in_function(client,"client_builtin",rf'^\s*(?:"|\| ").*\b{leaf}"')],"Live client default method binds, dispatches or forwards the operation.")
        if catname=="atom var" and leaf in {"mouse_drag_pointer","mouse_over_pointer","mouse_drop_pointer"}:
            assign(row,"partial",[locate(WIRE,r'for \(index, name\) in \["mouse_over_pointer"'),locate(WIRE,r'record.pointers\[index\] =')],"Numeric pointers are published. Icon-valued pointers retain the template value.")
        if catname=="mouse parameter" and row.id!="mouse-key:catcher":
            assign(row,"implemented",[locate(MAIN,r'let params = command.params'),locate(MAIN,r'location, &control, &params')],"Stock client produces the key; the server forwards the mouse parameter string unchanged to DM. Mouse geometry and modifier generation are client-side.")
        if catname=="global proc" and leaf in {"startup","missile","noise_hash","load_resource","get_steps_to"} and not row.status:
            opcode = {"startup":"005e","missile":"000b","noise_hash":"0172","load_resource":"0165","get_steps_to":"0173"}[leaf]
            op = cat.get("opcode:"+opcode)
            if op and op.status=="absent" and leaf in {"startup","missile"}:
                assign(row,"absent",[op.origin,op.engine],"The compiler instruction for this builtin reaches the unimplemented dispatch fallback.")
        if catname in ("game-defined client var","proc var","verb var"):
            row.client = "no"
        # Group: Game-defined client vars use the shared heap + DMB class_defaults + vars proxy.
        if catname == "game-defined client var":
            assign(row,"implemented",[
                locate(MAIN,r"fn make_object\("),
                locate(heap,r"struct ObjSlot\b"),
                locate(initializers,r"fn run_initializers\("),
                locate(state,r"fn make_vars_list_with\("),
            ],"Game-declared /client var stored in the shared object heap, seeded from DMB class_defaults/initializers, and exposed via client.vars.")

    # World procs with no native default (BUILTIN_PROCS only).
    for leaf in ("IsSubscribed","AddCredits","ClearMedal","GetCredits","GetMedal","GetScores","OpenPort","PayCredits","Repop","SetMedal","SetScores","Export"):
        path = '/world/proc/'+leaf
        start = int(locate(dispatch,r'\("/world", &\[').split(":")[-1])-1
        others = [(p,n) for p,ss in production_sources() for n,s in ss if '"'+leaf+'"' in s and p!=dispatch]
        if not others:
            assign(cat[ref_id(path)],"name only",[locate(dispatch,'"'+leaf+'"',start,start+6),locate(dispatch,"unimplemented built-in proc")],"Recognized world method; no production default handling was found.")
    assign(cat[ref_id("/world/proc/Export")],"partial",[in_function(rt_lifecycle,"world_export","park_native_query"),locate("src/runtime/export.rs","fn http_target"),locate("src/runtime/export.rs","Self::Topic")],
           "The calling proc sleeps during loopback Topic and HTTP or operator-configured numeric HTTP GETs. HTTP returns status, headers and a content file. Unsupported destinations and forms return null.")
    assign(cat[ref_id("/client/proc/Export")],"partial",[in_function(client,"client_builtin","##action=load_rsc"),locate(SERVER,"C2S_FILE_RESULT =>")],
           "Compiled sound preload offers a resource and resumes the caller on a client result. Other client export actions return null.")

    # Remaining world procs (New, Tick, Topic, Error).
    assign(cat[ref_id("/world/proc/New")],"implemented",[locate(MAIN,r'proc_index\.get\("/world/New"\)'),locate(dispatch,r'\("/world", &\["New",')],
           "Boot invokes /world/New() after globals and map atoms; built-in ..() is a no-op.")
    assign(cat[ref_id("/world/proc/Tick")],"implemented",[locate(scheduler,r"fn world_tick\("),locate(MAIN,r"vm\.world_tick\(\)")],
           "Tick loop invokes /world/Tick() each tick with waitfor=0 isolation.")
    assign(cat[ref_id("/world/proc/Topic")],"implemented",[locate(server_lifecycle,r"fn on_world_topic\("),locate(lifecycle,r"fn answer_world_topics\(")],
           "Inbound c2s 0x0083 dispatches /world/Topic(T, addr, null, key) and encodes scalar Num/Text replies (Master is always null; non-scalar replies drop).")
    assign(cat[ref_id("/world/proc/Error")],"partial",[locate(scheduler,r"fn handle_runtime_error\("),locate(dispatch,r"unimplemented built-in proc")],
           "Uncaught errors dispatch /world/Error(exception, null), but built-in ..() is unimplemented and logs an unimplemented-proc diagnostic instead of default logging.")

    # Client vars with partial or implemented wire handling.
    for leaf in ("show_verb_panel","default_verb_category"):
        evidence = locate(MESSAGES,r'let show_verb_panel = flags') if leaf=="show_verb_panel" else locate(MAIN,r'default_verb_category.for_wire\(')
        assign(cat[ref_id("/client/var/"+leaf)],"partial",[evidence,locate(SERVER,r'\.send\(S2C_CONFIG,')],"Startup configuration comes from the compiled world or class. Per-client writes have no identified update path.")
    for leaf in ("address","byond_build","byond_version","ckey","computer_id","connection","key"):
        row = cat[ref_id("/client/var/"+leaf)]
        ev = locate(MAIN,rf'^\s*\("{leaf}", (?:text\(|Val::num\()')
        assign(row,"partial" if leaf in ("byond_version","connection") else "implemented",[ev,locate(MAIN,r'vm.set_field_by_name\(client, name, value\)')],"Populated from the accepted session." if leaf not in ("byond_version","connection") else "Connection path assigns a constant for stock 516 DreamSeeker sessions.")
        row.client = "yes"
    assign(cat[ref_id("/client/var/gender")],"partial",[
        in_function(state,"readonly_write_error",r'"gender"'),
        locate(SERVER,r"fn decode_account_key\("),
    ],"Read-only write rule is enforced and client_mob reads it, but decode_account_key strips the '|gender' suffix so client.gender is never initialized at login.")
    for leaf in ("pixel_x","pixel_y","pixel_w","pixel_z"):
        row=cat[ref_id("/client/var/"+leaf)]
        ev=locate(WIRE,r'pixel_offsets\(vm, client') or locate(SERVER,r'pixel_offsets\(vm, client')
        assign(row,"implemented",[in_function(WIRE,"pixel_offsets",rf'"{leaf}"'),ev],"Client pixel offset feeds the wire view state.")
    for leaf in ("inactivity","virtual_eye","authenticate"):
        row=cat[ref_id("/client/var/"+leaf)]
        block=in_function(state,"readonly_write_error",rf'"{leaf}"')
        assign(row,"partial",[block],"Read-only client write rule is enforced. Native value computation has not been identified.")
    for path,ev,extra in [
        ("/client/var/mob",in_function(client,"bind_client_mob",r'set_field_by_name\(client, "mob"'),locate(MAIN,r'server.resync_view\(')),
        ("/mob/var/client",locate(client,r'set_field_by_name\(.*"client", client\)'),locate(MAIN,r'server.resync_view\(')),
        ("/client/proc/MeasureText",in_function(client,"client_builtin",r'"MeasureText" =>'),locate(MAIN,r'server.send_measure_text_query\(')),
        ("/client/var/verbs",in_function(client,"init_client_builtin_fields",r'"verbs"'),locate(SERVER,r'c.send\(0x0011, frame\)')),
    ]:
        assign(cat[ref_id(path)],"implemented",[ev,extra],"Native VM state or method is connected to live client handling.")
    for key,pat in [("view",r'fn client_view_diameter'),("eye",r'field_by_name\([^,]+, "eye"'),("perspective",r'field_by_name\([^,]+, "perspective"')]:
        ev = locate(MAIN,pat) or locate(WIRE,pat)
        assign(cat[ref_id("/client/var/"+key)],"implemented",[ev,locate(SERVER,r'\.send\(0x003e,' if key=="view" else r'\.send\(S2C_WORLDSTATE,')],"Live view or eye state reaches the client's map update.")
    for leaf in ("screen","show_popup_menus"):
        cat[ref_id("/client/var/"+leaf)].visibility=5

    # World vars: initialized from DMB/runtime vs partial vs name-only vs absent.
    for leaf in ("turf","area","mob","system_type","params","timezone","byond_version","byond_build","maxx","maxy"):
        row=cat[ref_id("/world/var/"+leaf)]
        assign(row,"implemented",[locate(MAIN,rf'\(id_of\("{leaf}"\), (?:Val|world_params)'),
                                  locate(state,r'self.initial_fields.get\(&id\)')],
               "World field is initialized from the runtime or compiled world and is accessible to DM.")
    assign(cat[ref_id("/world/var/icon_size")],"implemented",[locate(layout,r"tile_w"),locate(MESSAGES,r"tile_w|icon_size") or locate(WIRE,r"tile_w"),locate(movement,r"self\.world\.tile_w")],
           "Parsed from DMB, read-only enforced, published in s2c 0x00c8, and used by movement/bounds/filters.")
    assign(cat[ref_id("/world/var/map_format")],"implemented",[locate(layout,r"map_format"),locate(WIRE,r"map_format")],
           "Parsed from DMB, read-only enforced, published in s2c 0x00c8, and controls isometric camera mapping.")
    assign(cat[ref_id("/world/var/loop_checks")],"implemented",[locate(MAIN,r"loop_budget"),locate(EXEC,r"fn loop_checks_on\("),locate(ticker,r"fn loop_back_jump\(")],
           "Parsed from DMB header flag bit 0x02, read-only enforced, and gates recursion limit and loop budget.")
    assign(cat[ref_id("/world/var/name")],"implemented",[locate(MAIN,r'id_of\("name"\)'),locate(SERVER,r"fn update_world_name\(")],
           "Parsed from DMB, readable/writable, and broadcast to clients via s2c 0x0072.")
    assign(cat[ref_id("/world/var/contents")],"partial",[locate(state,r"WORLD_CONTENTS"),locate(state,r"fn world_atoms\(")],
           "Direct world.contents enumerates live atoms and rejects writes, but world.vars[\"contents\"] returns null.")
    assign(cat[ref_id("/world/var/view")],"partial",[locate(layout,r"view_size|view_w"),locate(MAIN,r'id_of\("view"\)'),locate(client,r'world\.get\(.*view') or locate(state,r"fn get\(")],
           "Compile-time world.view seeds vm.view_size and new clients, but runtime world.vars[\"view\"] writes are not rejected as read-only and desync from view().")
    assign(cat[ref_id("/world/var/port")],"partial",[locate(MAIN,r'\(id_of\("port"\), Val::num\(0\.0\)\)'),in_function(state,"readonly_write_error",r'"port"')],
           "Read-only write rule is enforced, but world.port is hardcoded to 0.0 and never populated from --listen / Server::bind.")
    for leaf,reason in [
        ("address","Listed in WORLD_VARS only; always reads null and is never populated with the server IP."),
        ("internet_address","Listed in WORLD_VARS with read-only check; always reads null and never queries public IP/hub."),
        ("sleep_offline","Hardcoded 1.0 in world_fields; zero production reads anywhere in src/ and never pauses ticks when offline."),
        ("host","Hardcoded empty string in world_fields with read-only check; never populated from host identity."),
        ("reachable","Listed in WORLD_VARS with read-only check; always reads null with no hub reachability check."),
    ]:
        start = int(locate(MAIN,r"const WORLD_VARS:").rsplit(":",1)[1]) - 1
        ev = locate(MAIN,'"' + leaf + '"',start,start+15) or locate(MAIN,rf'id_of\("{leaf}"\)')
        assign(cat[ref_id("/world/var/"+leaf)],"name only",[ev],reason)
    for leaf in ("status","hub","game_state"):
        assign(cat[ref_id("/world/var/"+leaf)],"partial",[locate(state,rf'Some\("{leaf}"|"{leaf}"\)'),locate(MAIN,"world_text_fields")],
               "Compiled defaults and local assignments are visible to DM. Hub publication is outside the runtime.")
    assign(cat[ref_id("/world/var/hub_password")],"partial",[locate(MAIN,"Vm::md5_text\(hub_setting"),in_function(state,"set_dm_world_field","hub_password")],
           "Default reads as the empty-input digest. The nonempty service-dependent setting is unverified.")
    assign(cat[ref_id("/world/var/cache_lifespan")],"absent",[locate(MAIN,r"const WORLD_VARS:"),locate(layout,r"fn parse_world_settings|world_settings") or locate(layout,r"tile_w")],
           "Omitted from WORLD_VARS and skipped during DMB world-settings load; reads null instead of DD's write-only error and has no cache-TTL effect.")

    # Movement hooks, atom/datum/mob procs.
    for leaf,func in (("Enter","builtin_enter"),("Exit","builtin_exit"),("Move","builtin_move"),("Bump","builtin_bump")):
        path = "/atom/movable/proc/"+leaf if leaf in ("Move","Bump") else "/atom/proc/"+leaf
        assign(cat[ref_id(path)],"implemented",[locate(movement,"fn "+func+r"\(")],"Native movement method checks or applies the transition.")
    for leaf in ("Cross","Uncross","Entered","Exited","Crossed","Uncrossed"):
        assign(cat[ref_id("/atom/proc/"+leaf)],"implemented",[in_function(movement,"atom_builtin",rf'"{leaf}"'),locate(movement,rf'call_hook\(.*"{leaf}"')],
               "Native movement hook executes and dispatches overrides during tile movement (LEGACY_MOVEMENT_MODE).")
    assign(cat[ref_id("/atom/proc/New")],"implemented",[locate(dispatch,r"fn find_new_proc\("),locate(EXEC,r"set_loc\(f, id, location\)"),locate(MAIN,r"fn construct_mapped_atoms\(")],
           "Map load, world resize, and new() initialize atom location/defaults and run /atom/New().")
    assign(cat[ref_id("/datum/proc/New")],"implemented",[locate(dispatch,r"fn find_new_proc\("),locate(dispatch,r'\("/datum", &\["New",')],
           "new() allocates datum instances, runs initializers, and dispatches /datum/New() with no-op ..().")
    assign(cat[ref_id("/datum/proc/Topic")],"implemented",[in_function(client,"client_builtin",r'"Topic" =>'),locate(MAIN,r"fn dispatch_topics\(")],
           "C2S_TOPIC resolves href src and default /client/Topic forwards to datum/Topic(href, href_list).")
    for leaf in ("Write","Read"):
        assign(cat[ref_id("/datum/proc/"+leaf)],"implemented",[locate(savefile_vm,rf"fn {leaf.lower()}_object\("),locate(savefile_vm,r"fn savefile_datum_builtin\(")],
               "Savefile serialization dispatches DM Write/Read overrides and default saved-var persistence via ..().")
    assign(cat[ref_id("/datum/proc/Del")],"partial",[locate(spatial,r"fn delete_object\("),locate(dispatch,r"const NOOP_BUILTINS")],
           "del() and GC invoke /datum/Del() and tombstone the object, but /datum/Del is missing from NOOP_BUILTINS so ..() logs an unimplemented-proc diagnostic.")
    assign(cat[ref_id("/mob/proc/Login")],"implemented",[locate(client,r"fn call_mob_login\("),locate(client,r"fn builtin_login_basics\(")],
           "Client bind/transfer invokes /mob/Login() with default turf placement and statobj setup.")
    assign(cat[ref_id("/mob/proc/Logout")],"implemented",[locate(client,r"fn call_mob_logout\("),in_function(client,"client_builtin",r'"Logout" =>')],
           "Disconnect, kick, and mob transfer invoke /mob/Logout() with non-blocking sleep isolation.")

    # Datum vars and parent_type across datum/obj/turf/mob.
    assign(cat[ref_id("/datum/var/type")],"partial",[locate(state,r"fn readonly_write_error\("),locate(state,r"self\.type_field|type_field")],
           "Reads work for datums/lists/typepaths, but readonly_write_error omits 'type' on plain /datum (allowing d.vars[\"type\"] mutation) and vector.type formats as type89.")
    assign(cat[ref_id("/datum/var/parent_type")],"partial",[locate(state,r"if \*id == f\.world\.parent_type_id"),locate(state,r"par != 0xFFFF && par != 0")],
           "Reads class_parents for most types, but `par != 0` in state.rs returns null whenever a subtype's parent is DMB class index 0.")
    for owner in ("obj","turf","mob"):
        assign(cat[ref_id(f"/{owner}/var/parent_type")],"implemented",[locate(state,r"if \*id == f\.world\.parent_type_id"),locate(EXEC,r"fn initial_type_var\(")],
               "Reads DMB class_parents with read-only enforcement (subject to the class-0 edge tracked on /datum/var/parent_type).")
    assign(cat[ref_id("/datum/var/vars")],"partial",[locate(state,r"fn make_vars_list_with\("),locate(EXEC,r"VarProxy::Obj")],
           "Named string reads/writes and iteration work, but numeric indexing d.vars[1] returns null, .Add/.Cut are unblocked, and special vars (appearance/static) are bypassed.")
    assign(cat[ref_id("/datum/var/tag")],"partial",[locate(heap,r"tag_index"),locate(EXEC,r"locate_text_ref")],
           "Live tag_index supports locate(\"tag\"), locate(\"[tag]\"), and GC pinning, but empty string tag=\"\" is erroneously indexed by locate(\"\").")

    # Atom vars (remaining 13) + image/var/loc + mob key/ckey.
    assign(cat[ref_id("/atom/var/desc")],"implemented",[locate(state,r"enum AtomCoercion"),locate(appearance,r'"desc"')],
           "Stored on atom heap with text coercion, appearance copy, and savefile persistence.")
    assign(cat[ref_id("/atom/var/loc")],"implemented",[locate(state,r"pub\(crate\) fn set_loc\("),locate(state,r"fn area_destination\(")],
           "Live spatial containment with cycle checks, refcounts, lighting, and MapMutation tracking.")
    for axis in ("x","y","z"):
        assign(cat[ref_id("/atom/var/"+axis)],"partial",[locate(state,r"fn atom_coords\("),locate(state,r"fn set_object_field\(")],
               f"Live reads compute coordinates from loc/grid and block turf/area writes, but writing movable.{axis} is a silent no-op instead of relocating.")
    assign(cat[ref_id("/atom/var/density")],"implemented",[locate(movement,r"fn is_dense\("),locate(WIRE,r"fn live_word\b")],
           "Flag-coerced, checked by movement collision, and published in appearance word bit 1.")
    assign(cat[ref_id("/atom/var/contents")],"partial",[locate(state,r"fn atom_contents\("),locate(builtin_vars,r"fn replace_contents\(")],
           "Direct assignment and +=/-= move atoms, but non-area contents returns a throwaway snapshot so .Add/.Remove/.Cut and aliases fail to move atoms.")
    assign(cat[ref_id("/atom/var/gender")],"partial",[locate(builtin_vars,r'"bad gender"'),locate(state,r"fn dm_format_str\(")],
           "Validates gender strings and handles \\a plural, but pronoun text macros (\\he/\\him/\\his/\\himself) are dropped and wire appearance gender bits are not updated.")
    assign(cat[ref_id("/atom/var/vis_contents")],"implemented",[locate(vis_rs,r"struct VisIndex"),locate(net_vis,r"fn put_items\("),locate(SERVER,r"fn flush_vis_contents\(")],
           "Bidirectional special list with cycle/dedup enforcement and wire 0x00d8 publication (images in atom vis_contents are omitted).")
    assign(cat[ref_id("/atom/var/vis_locs")],"implemented",[locate(vis_rs,r"vis_locs"),locate(EXEC,r"vis_locs")],
           "Live bidirectional special list kept in sync with vis_contents in BYOND-sorted order.")
    assign(cat[ref_id("/atom/var/override")],"implemented",[locate(appearance,r'"override"'),locate(WIRE,r"IMAGE_OVERRIDE_BIT")],
           "Flag-coerced, preserved in appearances, and published on images via IMAGE_OVERRIDE_BIT.")
    assign(cat[ref_id("/atom/var/appearance")],"partial",[locate(appearance,r"fn copy_appearance_vars\("),locate(EXEC,r"write_appearance")],
           "Reading/interning and static immutability work, but atom.appearance = x never emits MapMutation::Visual for wire flush and atom.vars[\"appearance\"] bypasses hooks.")
    assign(cat[ref_id("/atom/var/mouse_drop_zone")],"implemented",[locate(WIRE,r"const MOUSE_DROP_ZONE"),in_function(WIRE,"live_word",r'"mouse_drop_zone"')],
           "A runtime write marks the atom visual and sets bit 0x100 of the appearance word, so the client gets a new appearance and a rebind.")
    assign(cat[ref_id("/image/var/loc")],"implemented",[locate(client_images,r"IMAGE_VISUAL_VARS"),locate(net_images,r"0x0033|0x0035|ImageEvent")],
           "Weakly attached image target watched for visual updates and encoded in s2c 0x0033/0x0035.")
    for leaf in ("key","ckey"):
        assign(cat[ref_id("/mob/var/"+leaf)],"partial",[locate(client,r"fn assign_mob_key\("),locate(heap,r"fn set_mob_identity\(")],
               "Runtime assignment syncs key/ckey and enforces uniqueness, but compile-time key defaults do not initialize mob.key/ckey and rewriting on an attached mob skips transfer.")

    # Atom/movable vars (remaining 9).
    assign(cat[ref_id("/atom/movable/var/particles")],"partial",[locate("src/net/particles.rs",r"pub\(crate\) fn frames\("),locate(SERVER,r"fn flush_particles\("),locate("src/net/server/map_link.rs",r"fn publish_particles\(")],
           "The definition is sent in the particles slot of the holder's record and cleared with 0xffff; the client simulates. The miniature covers live field changes, persistence and detachment. In-place list edits and list-form transforms remain unverified.")
    assign(cat[ref_id("/atom/movable/var/step_size")],"name only",[locate(MAIN,r'"step_size"'),locate(EXEC,r'"step_size"')],
           "Seeded default 32.0 and saved-var entry only; zero executable reads anywhere in src/ and ignored by step().")
    assign(cat[ref_id("/atom/movable/var/locs")],"partial",[locate(appearance,r"fn locs_of\("),locate(appearance,r"fn bound_cells\(")],
           "Computes bounding turfs on arena maps, but multi-tile movables are missing from overlapped turfs' contents and TileMap coords are missed.")
    for leaf in ("bound_width","bound_height","bound_x","bound_y"):
        assign(cat[ref_id("/atom/movable/var/"+leaf)],"partial",[locate(EXEC,r"fn pixel_box\("),locate(appearance,r"fn bound_cells\(")],
               "Used by bounds()/obounds()/bounds_dist() and locs_of on arena maps, but ignored by movement/collision/wire and broken on tiled worlds.")
    for leaf in ("step_x","step_y"):
        assign(cat[ref_id("/atom/movable/var/"+leaf)],"partial",[locate(EXEC,r"fn pixel_box\("),locate(movement,r'"step_x"')],
               "Read by bounds() and Bump() pixel-mover check, but Move()/step() ignore pixel offsets and tile-boundary wrapping/wire are absent.")

    # Regex vars (6).
    for leaf in ("name","flags","match","group","index"):
        assign(cat[ref_id("/regex/var/"+leaf)],"implemented",[locate(regex_rs,rf'"{leaf}"'),locate(regex_rs,r"fn regex_find\(")],
               "Populated and updated by regex creation and matching (verified against stock DD).")
    assign(cat[ref_id("/regex/var/next")],"partial",[locate(regex_rs,r'"next"'),locate(regex_rs,r"state\.cursor|cursor")],
           "Written after global Find()/non-global Replace(), but regex_find reads private state.cursor so DM writes to R.next are ignored and explicit Start is overridden.")

    # Stat panels & mob vision.
    for leaf in ("statobj","statpanel"):
        assign(cat[ref_id("/client/var/"+leaf)],"implemented",[locate(client,r'matches!\(name.as_str\(\), "statobj" \| "statpanel"'),locate(MAIN,r'server.send_stat_frame\(')],"The write updates stat state and the server publishes the panel frame.")
    for leaf in ("sight","see_in_dark","see_invisible","see_infrared"):
        assign(cat[ref_id("/mob/var/"+leaf)],"implemented",[in_function(WIRE,"live_vision",rf'vars\.{leaf}\b'),
                   locate("src/net/server/map_link.rs",r'\.send\(S2C_WORLDSTATE, &WireWorld::vision_body')],
               "The active mob's vision values feed the per-connection update.")

    # Structured DM control flow & statements.
    for name,inst in {"if":"0011","while":"00fa","do":"00f9","break":"000f","continue":"000f","goto":"000f"}.items():
        op=cat["opcode:"+inst]
        if op.status=="implemented":
            assign(cat[ref_id("/proc/"+name)],"implemented",[op.engine],"The compiler lowers this control flow to VM jumps; the runtime tests or transfers the program counter.")
    assign(cat[ref_id("/proc/for")],"implemented",[cat["opcode:0052"].engine,cat["opcode:00fd"].engine],
           "Compiler lowers for loops to IterLoad/IterNext/ForRange/KeyValueIter instructions executed by the VM.")
    assign(cat[ref_id("/proc/set")],"partial",[locate(state,r"pub\(crate\) struct ProcInfo"),locate(MAIN,r"fn build_verb_frames\(")],
           "DMB proc/verb settings populate ProcInfo and s2c 0x0011, but set invisibility is unchecked server-side, verbs with id >= 65536 are dropped by u16::try_from, and flags & 0x20 misses extended flags.")

    # Global procs missed by 1:1 opcode mapping.
    assign(cat[ref_id("/proc/nameof")],"implemented",[locate(binary,r"fn parse|min compatibility") or locate(EXEC,r"0x0006")],
           "Compile-time intrinsic lowered to a string literal by dm.exe before DMB load.")
    assign(cat[ref_id("/proc/initial")],"partial",[locate(state,r"Var::Initial\("),locate(EXEC,r"fn initial_type_var\(")],
           "Handles fields, type::var, and vars[\"k\"], but initial(atom.color) shares its backing list across calls and initial(/client::var) omits client type tag 0x3b.")
    assign(cat[ref_id("/proc/sound")],"implemented",[locate(EXEC,r"fn sound_fields\("),locate(MAIN,r"server\.send_sound\(")],
           "Constructs /sound datums via stddef /sound/New and serializes sound fields to s2c 0x006d.")
    assign(cat[ref_id("/proc/exception")],"implemented",[locate(EXEC,r"fn new_exception\("),cat["opcode:012d"].engine],
           "stddef EXCEPTION macro creates /exception datums handled by Try/Throw/Catch opcodes.")
    assign(cat[ref_id("/proc/floor")],"partial",[locate(EXEC,r"fn map_components\("),cat["opcode:0043"].engine],
           "Lowers to 0x43 Round (f32::floor) for numbers and vectors, but /pixloc support is absent (NewPixloc 0x17f unimplemented).")
    assign(cat[ref_id("/proc/arglist")],"partial",[cat["opcode:00cd"].engine,locate(dispatch,r"fn bind_args|arglist") or cat["opcode:00cf"].engine],
           "Standard call/new arglist opcodes work, but SpawnArgList (0xce) and CallExtLoadedArgList (0x17b) are absent and new T(arglist(list())) without custom New diverges from DD.")
    assign(cat[ref_id("/proc/file")],"implemented",[locate(EXEC,r"tp\.tag == 0x27"),locate(builtins,r'"file" =>')],
           "Creates tag 0x27 file references wired into file I/O, append, browse, ftp/run, icon, and savefile ops.")
    assign(cat[ref_id("/proc/assert")],"implemented",[cat["opcode:00c7"].engine],
           "Macro compiles to 0xc7 Crash which formats a stack trace and throws a catchable runtime error.")
    assign(cat[ref_id("/proc/regex_quote")],"implemented",[locate(regex_rs,r"fn regex_new\("),cat["opcode:013a"].engine],
           "stddef proc calls regex(text, 1) (0x13a RegexNew) which escapes regex metacharacters.")
    assign(cat[ref_id("/proc/call_ext")],"partial",[cat["opcode:0116"].engine,locate(EXEC,r"fn call_ext\(")],
           "call_ext(lib, func)(args) (0x116/0x117) works for native DLLs and Byondapi, but load_ext()/call_ext(loaded) opcodes (0x179-0x17b) are unimplemented.")
    assign(cat[ref_id("/proc/issaved")],"partial",[locate(EXEC,r"fn is_saved_var\("),locate(MAIN,r"class_saved_vars")],
           "Accurately distinguishes normal, tmp, const, and static vars on instances, but issaved(typepath:var) returns 0 instead of 1.")

    # Operators missed by 1:1 opcode mapping.
    for op_id,ev,reason in [
        ("ref:/operator/%2e",[locate(bytecode,r"AM_SET_CACHE"),locate(state,r"AM_DOT")],"Member access, return var '.', and self-call .() executed via access modifiers and CallSelf opcodes."),
        ("ref:/operator/%3f%2e",[cat["opcode:013d"].engine,cat["opcode:013e"].engine],"Null-safe dereference and call executed via SetCacheJmpIfNull/SetCachePopJmpIfNull."),
        ("ref:/operator/%3f",[cat["opcode:000d"].engine,cat["opcode:0011"].engine],"Ternary operator lowered to Test + Jz + Jmp executed by the VM."),
        ("ref:/operator/::",[locate(bytecode,r"AM_GLOBAL"),locate(EXEC,r"fn initial_type_var\(")],"Static/global/typepath qualification lowered to AM_GLOBAL, CallGlob, and AM_INITIAL."),
        ("ref:/operator/%3f[]",[cat["opcode:013d"].engine,cat["opcode:015b"].engine],"Null-safe indexing executed via SetCacheJmpIfNull and PushCacheKey/ListGet/ListSet."),
        ("ref:/operator/||=",[cat["opcode:00b2"].engine,cat["opcode:013c"].engine],"Short-circuit logical-or assignment lowered to JmpOr/PushTop/SetVar."),
        ("ref:/operator/%3c%3e",[cat["opcode:0038"].engine],"Compile-time alias for != lowered to 0x38 Tne."),
        ("ref:/operator/%3f:",[cat["opcode:013d"].engine,locate(dispatch,r"DynamicProc") or cat["opcode:013e"].engine],"Null-safe untyped dereference/call executed via SetCacheJmpIfNull + dynamic lookup."),
    ]:
        assign(cat[op_id],"implemented",ev,reason)
    assign(cat["ref:/operator/%3c%3c"],"partial",[cat["opcode:0082"].engine,cat["opcode:0003"].engine],
           "Bitshift, output, and savefile writes work, but binary/output operator<< overloading on custom datums is not invoked.")
    assign(cat["ref:/operator/%3e%3e"],"partial",[cat["opcode:0083"].engine,cat["opcode:00af"].engine],
           "Bitshift and savefile reads work, but operator>> overloading on custom datums is not invoked.")
    assign(cat["ref:/operator/%3c%3c/output"],"partial",[cat["opcode:0003"].engine,locate(builtins,r"fn output\(")],
           "Text, sound, file, image, and UI outputs work, but 0x0a OutputKey is unimplemented and datum operator<< overloads are not invoked.")
    assign(cat["ref:/operator/overload"],"partial",[locate(arith,r"fn call_operator\(")],
           "Arithmetic, bitwise, aug-assign, indexing, <=>, and interpolation operator\"\" work, but <<, >>, <, >, <=, >=, ~=, ~!, %%, and turn() overloads are missing.")
    assign(cat["ref:/savefile/operator/%3e%3e"],"implemented",[cat["opcode:00af"].engine,locate(savefile_vm,r"fn savefile_read\(")],
           "Savefile >> reads scalars, lists, cyclic refs, and custom datum Read() methods (saved /turf unsupported).")

    # Proc vars (5).
    assign(cat[ref_id("/proc/var/src")],"implemented",[locate(bytecode,r"AM_SRC"),locate(state,r"Var::Src")],
           "Current receiver propagated across calls, spawn, and sleep; deletion cancels sleeping frames.")
    assign(cat[ref_id("/proc/var/usr")],"implemented",[locate(bytecode,r"AM_USR"),locate(MAIN,r"fn dispatch_verbs\(")],
           "Player mob bound on verbs, Topic, mouse callbacks, and client/New and propagated through spawn/sleep.")
    assign(cat[ref_id("/proc/var/global")],"implemented",[locate(bytecode,r"AM_GLOBAL"),locate(state,r"fn make_global_vars\(")],
           "Global slots and live global.vars proxy enforce global var/const immutability.")
    assign(cat[ref_id("/proc/var/args")],"partial",[locate(bytecode,r"AM_ARGS"),locate(state,r"args_list")],
           "Live args list syncs element writes and ..() forwarding, but resizing args.len mutates instead of raising DD's runtime error.")
    assign(cat[ref_id("/proc/var/callee")],"partial",[locate(proc_refs,r"fn proc_ref_var\("),locate(bytecode,r"AM_CALLEE")],
           "Exposes name/desc/category/file/line/args/src/usr/proc/caller, but callee.type errors, istype(/callee) is false, and callee.name= overwrites src.name.")

    # Language: preprocessor directives, compiler symbols, null, var qualifiers, set flags.
    dmb_loader = locate(binary,r"min compatibility|parse_header|pub struct")
    dbg_line = cat["opcode:0084"].engine
    for row in cat.values():
        if row.id.startswith("ref:/dm/preprocessor/"):
            assign(row,"implemented",[dmb_loader,dbg_line],
                   "Compile-time preprocessor directive/symbol evaluated by dm.exe before DMB load; runtime honors DMB debug/compatibility/math metadata.")
    assign(cat["ref:/dm/null"],"implemented",[locate(bytecode,r"AM_NULL"),locate(state,r"fn null\(")],
           "Tag 0x00 null value with BYOND truthiness, equality, and null-deref error semantics.")
    assign(cat["ref:/var/tmp"],"implemented",[locate(MAIN,r"class_saved_vars"),locate(savefile_vm,r"fn default_write\(")],
           "DMB tmp flag (4) excluded from class_saved_vars, honored by issaved() and savefile Write/Read.")
    assign(cat["ref:/var/final"],"implemented",[dmb_loader],
           "Compile-time override-prohibition modifier enforced by dm.exe before DMB load.")
    assign(cat["ref:/var/const"],"partial",[locate(builtin_vars,r"flags & 2 != 0"),locate(MAIN,r"class_saved_vars")],
           "Global var/const is enforced on global.vars, but class var/const flag (3) is discarded after class_saved_vars so obj.vars[\"c\"] = x mutates without error.")
    assign(cat["ref:/var/global"],"partial",[locate(MAIN,r"global_initializer"),locate(dispatch,r"fn class_static_slot\(")],
           "Global and class static slots work directly, but obj.vars[\"static_field\"] reads/writes an instance field instead of redirecting to the shared static slot.")
    assign(cat["ref:/proc/set/waitfor"],"implemented",[locate(state,r"WAITFOR"),in_function(dispatch,"call_as_program_inner",r"waitfor")],
           "DMB WAITFOR flag (0x04) parsed into ProcInfo and honored on sleeping calls (non-blocking return).")
    for setting,ev,reason in [
        ("name",[locate(MAIN,r"fn build_verb_frames\("),locate(EXEC,r'"name" =>')],"DMB verb display name sent in s2c 0x0011 and exposed on procpath/callee."),
        ("category",[locate(MAIN,r"fn build_verb_frames\("),locate(MESSAGES,r"default_verb_category")],"DMB verb category and null-category bit (0x20) sent in s2c 0x0011."),
        ("desc",[locate(MAIN,r"fn build_verb_frames\("),locate(EXEC,r'"desc" =>')],"DMB verb description sent in s2c 0x0011 and exposed on procpath/callee."),
        ("hidden",[locate(state,r"HIDDEN"),locate(MAIN,r"fn build_verb_frames\(")],"DMB hidden flag (0x01) parsed and forwarded verbatim in s2c 0x0011 for DreamSeeker menu/expansion hiding."),
        ("src",[locate(ticker,r"fn resolve_verb_src\("),locate(MAIN,r"fn dispatch_verbs\(")],"DMB verb src range enforced server-side in resolve_verb_src (view/oview/range/usr/world; set src in list(...) unsupported)."),
        ("instant",[locate(state,r"fn is_instant\("),locate(commands_rs,r"struct CommandQueue")],"DMB instant flag (0x200) bypasses the 1-regular-command-per-tick queue cap."),
        ("popup_menu",[locate(MAIN,r"fn build_verb_frames\("),locate(MESSAGES,r"const NO_POPUP_MENUS")],"DMB popup_menu bit (0x40) forwarded verbatim in s2c 0x0011 for DreamSeeker context-menu filtering."),
    ]:
        assign(cat["ref:/verb/set/"+setting],"implemented",ev,reason)

    # Client-initiated .quit command fixed in 7743b68.
    if "command:.quit" in cat:
        assign(cat["command:.quit"],"implemented",[quit_handler,locate(client,r"fn client_gone\(")],
               "Server acknowledges C2S_QUIT (0x0000) with S2C_QUIT(0), enters Phase::Quitting, and runs client_gone (/client/Del + mob/Logout).")

    for name in ("reboot","topic","isbanned"):
        row=cat[ref_id("/world/proc/"+name)]
        row.client="yes"
        if not row.observer:
            row.observer="DreamSeeker"

    # Composite behaviours from the owner's play session.
    # Narrow each observation check to its owning subsystem so unrelated merges (like 7743b68 popup menus)
    # do not wipe out still-open symptoms.
    def matches_observation(root,revision,paths):
        result = subprocess.run(["git","-C",str(root),"diff","--quiet",revision,"--",*paths],
                                stdout=subprocess.DEVNULL,stderr=subprocess.DEVNULL)
        return result.returncode==0

    game_unchanged = matches_observation(game,"2e082fa1",["interface/skin.dmf","code/_onclick/hud","code/modules/tgui",
                                                          "code/controllers/subsystem/tgui.dm","tgui/packages"])
    hud_unchanged = matches_observation(ROOT,"4911c6e",["src/net/server/map_link.rs"]) and game_unchanged
    tgui_unchanged = matches_observation(ROOT,"4911c6e",["src/runtime/client.rs","src/runtime/execute.rs"]) and game_unchanged

    for name,label,points,engine_ref,detail,still_open in [
        ("level-hud","HUD retention across an eye/z change",
         [("code/_onclick/hud/hud.dm","COMSIG_HUD_Z_CHANGED, eye_turf.z"),("code/_onclick/hud/fullscreen.dm","/mob/on_changed_z_level(")],
         locate("src/net/server/map_link.rs",r'\.send\(S2C_HUD,'),
         "Owner observed missing HUD buttons after a level change. Server sends HUD deltas; the affected game interaction has not been replayed.",
         hud_unchanged),
        ("two-tgui","Two independent open tgui windows",
         [("code/controllers/subsystem/tgui.dm","window = new(user.client, window_id"),("code/modules/tgui/tgui.dm","window = SStgui.request_pooled_window")],
         browse_send,
         "Owner observed a failure to keep two windows open. Window-targeted browser frames exist; the cause has not been isolated.",
         tgui_unchanged)]:
        row = cat.add("interaction:"+name,"game interaction",label,"gameplay observation (WP179 brief)",True)
        row.visibility = 6
        for path,marker in points:
            for num,line in enumerate((game/path).read_text(encoding="utf8").splitlines(),1):
                if marker in line:
                    row.use(path,num,{"use"})
        assign(row,"partial" if still_open else "",[engine_ref],detail if still_open else detail+" Relevant source changed; recheck this interaction.")
        if name=="level-hud":
            assertion = locate("tests/live/check_picture.py",r'_hud"\]')
            if assertion:
                row.test("tests/live/check_picture.py",int(assertion.rsplit(":",1)[1]),"live (single badge only)")
    reconnect = cat.get("command:.reconnect")
    if reconnect:
        reconnect.visibility = 6
        assign(reconnect,"partial",[quit_handler,published_skin,locate(client,r'self.detach_client\(src, depth')],
               "7743b68 implemented C2S_QUIT ack and native reconnect re-login, but full second-session DreamSeeker UI usability (winget/chat) remains unverified.")
        ret_check = locate("tests/live/check_return_interface.py",r"def ")
        if ret_check:
            reconnect.test("tests/live/check_return_interface.py",int(ret_check.rsplit(":",1)[1]),"live (C2S_QUIT + relogin)")
    popup_check = locate("tests/live/check_popup_clicks.py",r"def ")
    if popup_check:
        cat[ref_id("/client/var/show_popup_menus")].test("tests/live/check_popup_clicks.py",int(popup_check.rsplit(":",1)[1]),"live")
    cat[ref_id("/client/var/screen")].reason += " See interaction:level-hud for the reported cross-level symptom."

    # Specific server-side defects inside DM/browser interface call forms and skin command forms,
    # plus opaque-passthrough 'needs a client' classification for all remaining client-only rows.
    for row in cat.values():
        catname = row.category
        if catname == "interface call form" and not row.status:
            parts = row.id.split("/")
            channel = parts[0].removeprefix("call:")
            api = parts[1] if len(parts) > 1 else ""
            feat = row.label
            if channel == "dm":
                if api in ("browse","output") and re.match(r"^dm (browse|output)\('[^']+'",feat):
                    assign(row,"needs a client",[browse_file if api == "browse" else output_file,file_send],
                           "Compiled files use the file offer and pull path. This game control's presentation requires a client.")
                    row.client_check = smallest_check(row)
                elif api == "winset" and "| list(" in feat:
                    assign(row,"needs a client",[list_winset,winset_send],
                           "List keys and values use the DM parameter encoder. The effect of these particular window settings requires a client.")
                    row.client_check = smallest_check(row)
                elif api == "winset" and "command=.reconnect" in feat:
                    assign(row,"partial",[winset_send,quit_handler],
                           "Server transmits S2C_WINSET for command=.reconnect, but full second-session DreamSeeker UI usability after reconnect remains unverified.")
                elif api == "link" and "?debug=profile" in feat:
                    assign(row,"partial",[locate(EXEC,r"S2C_LINK"),frame_send],
                           "Server emits S2C_LINK, but the target debug-profile topic (c2s 0x001d/0x00b5) is unimplemented.")
                elif api in ("ftp","run"):
                    assign(row,"partial",[locate(EXEC,r"fn queue_file_send\("),file_send],
                           "Server pushes files via S2C_RESOURCE (0x009f), inheriting OutputFtp/OutputRun partial support (runtime /icon and /savefile datums are dropped).")
                else:
                    transport = {"winset":winset_send,"winget":winget_send,"winexists":winget_send,"browse":browse_send,
                                 "browse_rsc":browse_rsc_send,"output":output_send,"link":frame_send,"winclone":frame_send,"winshow":frame_send}.get(api,published_skin)
                    assign(row,"needs a client",[transport],
                           f"Server encodes and transmits the {api} wire frame; argument-specific UI presentation and client behavior require DreamSeeker.")
                    row.client_check = smallest_check(row)
            else:
                if api == "command" and ".reconnect" in feat:
                    assign(row,"partial",[browse_send,quit_handler],
                           "Browser triggers DreamSeeker .reconnect; full second-session DreamSeeker UI usability after reconnect remains unverified.")
                elif api == "command" and ".quit" in feat:
                    assign(row,"needs a client",[browse_send,quit_handler],
                           "Server acknowledges resulting C2S_QUIT (0x0000); browser JS dispatch of Byond.command('.quit') requires DreamSeeker.")
                    row.client_check = smallest_check(row)
                elif api == "command" and "wiki" in feat:
                    assign(row,"needs a client",[browse_send,verb_dispatch],
                           "Server dispatches the resulting wiki game verb; browser JS command dispatch requires DreamSeeker.")
                    row.client_check = smallest_check(row)
                else:
                    assign(row,"needs a client",[browse_send],
                           "Browser-local Byond JS bridge call inside DreamSeeker; server only delivers the HTML/JS document via S2C_BROWSE.")
                    row.client_check = smallest_check(row)
        elif catname == "skin command form" and not row.status:
            if row.label.strip().lower() == ".reconnect":
                assign(row,"partial",[published_skin,quit_handler],
                       "Skin menu triggers .reconnect; full second-session DreamSeeker UI usability after reconnect remains unverified.")
            elif row.label.strip().lower() == ".quit":
                assign(row,"needs a client",[published_skin,quit_handler],
                       "Server sends skin.dmf and acknowledges C2S_QUIT; menu click handling requires DreamSeeker.")
                row.client_check = smallest_check(row)
            elif row.label.strip().lower() in ("adminhelp","hotkeys-help"):
                assign(row,"needs a client",[published_skin,verb_dispatch],
                       "Server sends skin.dmf and dispatches the target game verb; menu click invocation requires DreamSeeker.")
                row.client_check = smallest_check(row)
            else:
                assign(row,"needs a client",[published_skin],
                       "Skin command form passed opaquely in S2C_SKIN_TEXT and executed locally by DreamSeeker.")
                row.client_check = smallest_check(row)
        elif catname in {"skin element","skin group","skin macro","skin parameter","skin control type"} and not row.status:
            assign(row,"needs a client",[published_skin],
                   "Passed opaquely to DreamSeeker via S2C_SKIN_TEXT (and S2C_WINSET/S2C_WINGET); server does not parse or render skin controls.")
            row.client_check = smallest_check(row)
        elif catname == "client command" and not row.status:
            assign(row,"needs a client",[published_skin,winset_send],
                   "Client-local DreamSeeker dot-command delivered via skin.dmf or S2C_WINSET; server never executes it directly.")
            row.client_check = smallest_check(row)
        elif catname == "browser API" and not row.status:
            assign(row,"needs a client",[browse_send],
                   "Client-local DreamSeeker browser JS API (byond://winset or byond://winget); server only delivers HTML/JS via S2C_BROWSE.")
            row.client_check = smallest_check(row)

    # Some packet types use a literal opcode or the opposite direction's constant on replies.
    for direction,number,path,pattern,status,reason in [
        ("c2s",1,SERVER,r'self.on_handshake\(idx,',"implemented","Server handles the native handshake."),
        ("c2s",0x1a,SERVER,r'return self.on_login\(idx,',"implemented","Server decodes and binds a login."),
        ("c2s",0x36,SERVER,r'send_quit\(QuitReason::CertificateFailed',"partial","Certificate response is recognized; the server cannot complete this verification path."),
        ("s2c",0x6d,SERVER,r'fn send_sound\(',"implemented","Server sends a sound body to its targets."),
        ("c2s",0x62,SERVER,r'^            S2C_INPUT_PROMPT =>',"implemented","Client input reply resolves a registered prompt."),
        ("s2c",0x3e,SERVER,r'\.send\(0x003e, &world.bounds_body',"implemented","Server sends the map viewport bounds."),
    ]:
        row = cat.get(f"wire:{direction}/{number:04x}")
        if row:
            assign(row,status,[locate(path,pattern)],reason)
    # Direction-specific projection: number of DM sites able to request the frame.
    # Keep shared/system traffic blank instead of inventing a count.
    for num,feature in [(0xa7,"output"),(0x84,"browse"),(0xfe,"browse_rsc"),(0xa8,"winset"),(0xb1,"winclone"),(0xb2,"winshow"),(0x79,"link")]:
        row=cat.get(f"wire:s2c/{num:04x}")
        proc=cat[ref_id("/proc/"+feature)]
        if row and proc.count:
            row.count,row.files,row.examples=proc.count,proc.files,proc.examples.copy()
            row.reason += f" Game count is static /proc/{feature} producer lines; runtime deliveries depend on arguments."
