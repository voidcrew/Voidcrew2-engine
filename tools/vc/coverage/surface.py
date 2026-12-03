"""Reviewed, feature-specific joins across compiler, VM, wire, game and client boundaries."""
import re
import subprocess

from catalog import MOUSE, ROOT, ref_id
from engine import assign, in_function, locate, production_sources, MAIN, EXEC, WIRE, SERVER, MESSAGES


def enrich(cat,game):
    builtins = "src/runtime/builtins.rs"
    client = "src/runtime/client.rs"
    dispatch = "src/runtime/dispatch.rs"
    db_ops = {"Open":"OPEN","Close":"CLOSE","Error":"ERROR_CODE","ErrorMsg":"ERROR","Add":"QUERY_ADD",
              "Execute":"QUERY_EXEC","NextRow":"QUERY_NEXT","Reset":"QUERY_RESET","RowsAffected":"QUERY_ROWS_AFFECTED",
              "Columns":"ROW_COLUMN_NAMES","GetColumn":"ROW_COLUMN_VALUE","GetRowData":"ROW_LIST","Clear":"QUERY_CLEAR"}
    published_skin = locate(SERVER,r'\.send\(S2C_SKIN_TEXT, &skin_text')
    for row in cat.values():
        leaf = row.label.rsplit("/",1)[-1]
        catname = row.category
        if catname in {"skin element","skin group","skin macro","skin parameter","skin control type","skin command form","client command","skin/tgui verb"} and not row.engine:
            row.engine = published_skin
            row.reason = "The server sends the skin to DreamSeeker. Feature-specific execution or presentation has not been established."
        if catname in {"skin/tgui verb","client command"}:
            # Many dot-prefixed strings are game verbs with set name = ".…".
            row.reason += " The command spelling can also resolve to a game verb."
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
            path = "src/runtime/savefile_vm.rs"
            pattern = rf'^            "{leaf}" =>'
            if leaf=="byond_build":
                pattern = r'if name == "byond_version" \{ 0 \} else \{ 16 \}'
            assign(row,"implemented",[locate(path,pattern)],"Savefile cursor, file metadata or compatibility bits are accessed by the native handle.")
        if catname == "list proc" and leaf in ("Copy","Cut"):
            assign(row,"implemented",[locate(builtins,r'^            "Copy" \| "Cut" =>')],"List method copies or removes a bounded range.")
        if catname == "list var" and leaf=="len":
            assign(row,"implemented",[locate(EXEC,r'Var::Field\(id\) if \*id == f.world.len_id')],"The VM reads or updates the list backing length.")
        if catname=="regex proc":
            func = {"Find":"find","Replace":"replace","New":"new"}.get(leaf)
            assign(row,"implemented",[locate("src/runtime/regex.rs",rf'fn regex_{func}\(')],"Compiled regex is created, matched or applied to a replacement.")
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
    for leaf in ("IsSubscribed","AddCredits","ClearMedal","GetCredits","GetMedal","GetScores","OpenPort","PayCredits","Repop","SetMedal","SetScores"):
        path = '/world/proc/'+leaf
        start = int(locate(dispatch,r'\("/world", &\[').split(":")[-1])-1
        others = [(p,n) for p,ss in production_sources() for n,s in ss if '"'+leaf+'"' in s and p!=dispatch]
        if not others:
            assign(cat[ref_id(path)],"name only",[locate(dispatch,'"'+leaf+'"',start,start+6),locate(dispatch,"unimplemented built-in proc")],"Recognized world method; no production default handling was found.")
    for leaf in ("show_verb_panel","default_verb_category"):
        evidence = locate(MESSAGES,r'let show_verb_panel = flags') if leaf=="show_verb_panel" else locate(MAIN,r'default_verb_category.for_wire\(')
        assign(cat[ref_id("/client/var/"+leaf)],"partial",[evidence,locate(SERVER,r'\.send\(S2C_CONFIG,')],"Startup configuration comes from the compiled world or class. Per-client writes have no identified update path.")
    for leaf in ("address","byond_build","byond_version","ckey","computer_id","connection","key"):
        row = cat[ref_id("/client/var/"+leaf)]
        ev = locate(MAIN,rf'^\s*\("{leaf}", (?:text\(|Val::num\()')
        assign(row,"partial" if leaf in ("byond_version","connection") else "implemented",[ev,locate(MAIN,r'vm.set_field_by_name\(client, name, value\)')],"Populated from the accepted session." if leaf not in ("byond_version","connection") else "Connection path assigns a constant for stock 516 DreamSeeker sessions.")
        row.client = "yes"
    for leaf in ("pixel_x","pixel_y","pixel_w","pixel_z"):
        row=cat[ref_id("/client/var/"+leaf)]
        ev=locate(WIRE,r'pixel_offsets\(vm, client') or locate(SERVER,r'pixel_offsets\(vm, client')
        assign(row,"implemented",[in_function(WIRE,"pixel_offsets",rf'"{leaf}"'),ev],"Client pixel offset feeds the wire view state.")
    for leaf in ("inactivity","virtual_eye","authenticate"):
        row=cat[ref_id("/client/var/"+leaf)]
        block=in_function("src/runtime/state.rs","readonly_write_error",rf'"{leaf}"')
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
    for leaf in ("turf","area","mob","system_type","params","timezone","byond_version","byond_build","maxx","maxy"):
        row=cat[ref_id("/world/var/"+leaf)]
        assign(row,"implemented",[locate(MAIN,rf'\(id_of\("{leaf}"\), (?:Val|world_params)'),
                                  locate("src/runtime/state.rs",r'self.initial_fields.get\(&id\)')],
               "World field is initialized from the runtime or compiled world and is accessible to DM.")
    for leaf,func in (("Enter","builtin_enter"),("Exit","builtin_exit"),("Move","builtin_move")):
        path = "/atom/movable/proc/Move" if leaf=="Move" else "/atom/proc/"+leaf
        assign(cat[ref_id(path)],"implemented",[locate("src/runtime/movement.rs","fn "+func+r"\(")],"Native movement method checks or applies the transition.")
    for leaf in ("statobj","statpanel"):
        assign(cat[ref_id("/client/var/"+leaf)],"implemented",[locate(client,r'matches!\(name.as_str\(\), "statobj" \| "statpanel"'),locate(MAIN,r'server.send_stat_frame\(')],"The write updates stat state and the server publishes the panel frame.")
    for leaf in ("sight","see_in_dark","see_invisible","see_infrared"):
        assign(cat[ref_id("/mob/var/"+leaf)],"implemented",[in_function(WIRE,"live_vision",rf'vars\.{leaf}\b'),
                   locate("src/net/server/map_link.rs",r'\.send\(S2C_WORLDSTATE, &WireWorld::vision_body')],
               "The active mob's vision values feed the per-connection update.")
    # Structured DM control flow is lowered by dm.exe. The VM executes the jump.
    for name,inst in {"if":"0011","while":"00fa","do":"00f9","break":"000f","continue":"000f","goto":"000f"}.items():
        op=cat["opcode:"+inst]
        if op.status=="implemented":
            assign(cat[ref_id("/proc/"+name)],"implemented",[op.engine],"The compiler lowers this control flow to VM jumps; the runtime tests or transfers the program counter.")
    for name in ("reboot","topic","isbanned"):
        row=cat[ref_id("/world/proc/"+name)]
        row.client="yes"
        if not row.observer:
            row.observer="DreamSeeker"
    # Composite behaviours are independent of confidence in their component opcodes.
    def matches_observation(root,revision,paths):
        result = subprocess.run(["git","-C",str(root),"diff","--quiet",revision,"--",*paths],
                                stdout=subprocess.DEVNULL,stderr=subprocess.DEVNULL)
        return result.returncode==0
    observation_applies = (
        matches_observation(ROOT,"4911c6e",["src/main.rs","src/net","src/runtime/client.rs","src/runtime/execute.rs"])
        and matches_observation(game,"2e082fa1",["interface/skin.dmf","code/_onclick/hud","code/modules/tgui",
                                                "code/controllers/subsystem/tgui.dm","tgui/packages"])
    )
    for name,label,points,engine_ref,detail in [
        ("level-hud","HUD retention across an eye/z change",
         [("code/_onclick/hud/hud.dm","COMSIG_HUD_Z_CHANGED, eye_turf.z"),("code/_onclick/hud/fullscreen.dm","/mob/on_changed_z_level(")],
         locate("src/net/server/map_link.rs",r'\.send\(S2C_HUD,'),
         "Owner observed missing HUD buttons after a level change. Server sends HUD deltas; the affected game interaction has not been replayed."),
        ("two-tgui","Two independent open tgui windows",
         [("code/controllers/subsystem/tgui.dm","window = new(user.client, window_id"),("code/modules/tgui/tgui.dm","window = SStgui.request_pooled_window")],
         locate(MAIN,r'\.send_to_clients\(&clients, net::messages::S2C_BROWSE,'),
         "Owner observed a failure to keep two windows open. Window-targeted browser frames exist; the cause has not been isolated.")]:
        row = cat.add("interaction:"+name,"game interaction",label,"gameplay observation (WP179 brief)",True)
        row.visibility = 6
        for path,marker in points:
            for num,line in enumerate((game/path).read_text(encoding="utf8").splitlines(),1):
                if marker in line:
                    row.use(path,num,{"use"})
        assign(row,"partial",[engine_ref],detail)
        if name=="level-hud":
            assertion = locate("tests/live/check_picture.py",r'_hud"\]')
            if assertion:
                row.test("tests/live/check_picture.py",int(assertion.rsplit(":",1)[1]),"live (single badge only)")
    reconnect = cat.get("command:.reconnect")
    if reconnect:
        reconnect.visibility = 6
        assign(reconnect,"partial",[published_skin,locate(client,r'self.detach_client\(src, depth')],"Owner observed the reconnect command had no effect. Skin delivery and detach paths exist. Cause within the command-to-session interaction is unresolved.")
    if not observation_applies:
        for key in ("interaction:level-hud","interaction:two-tgui","command:.reconnect"):
            if key in cat:
                cat[key].status = ""
                cat[key].reason += " Relevant source changed or the observation baseline is unavailable. Recheck this interaction."
    cat[ref_id("/client/var/screen")].reason += " See interaction:level-hud for the reported cross-level symptom."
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
