"""Join catalogue entries to executable paths. Vocabulary lists alone never earn implementation credit."""
from collections import defaultdict
from functools import lru_cache
import re

from catalog import ROOT, MOUSE, ref_id

EXEC = "src/runtime/execute.rs"
MAIN = "src/main.rs"
SERVER = "src/net/server.rs"
WIRE = "src/net/wire.rs"
LOAD = "src/load_client.rs"
PICTURE = "src/load_client/picture.rs"
MESSAGES = "src/net/messages.rs"


@lru_cache(None)
def lines(path):
    return (ROOT/path).read_text(encoding="utf8").splitlines()


def locate(path, pattern, start=0, end=None):
    regex = re.compile(pattern)
    for i,line in enumerate(lines(path)[start:end],start+1):
        if regex.search(line) and not line.lstrip().startswith("//"):
            return f"{path}:{i}"
    return ""


def in_function(path,name,pattern):
    """Resolve a behaviour witness only inside the specified Rust function."""
    start = locate(path,rf"\bfn {name}\b")
    if not start:
        return ""
    i = int(start.rsplit(":",1)[1])-1
    indent = re.match(r"\s*",lines(path)[i])[0]
    end = next((j for j in range(i+1,len(lines(path))) if lines(path)[j]==indent+"}"),len(lines(path)))
    return locate(path,pattern,i,end)


def assign(row,status,evidence,reason):
    if evidence and all(evidence):
        row.status = status
        row.engine = " | ".join(dict.fromkeys(evidence))
        row.reason = reason


def numbers(pattern):
    for token in pattern.split("|"):
        bits = token.strip().split("..=")
        if len(bits)==2:
            yield from range(int(bits[0],16),int(bits[1],16)+1)
        elif bits[0]:
            yield int(bits[0],16)


OPCLIENT = set("""Output OutputFormat OutputSoundOld Link OutputFtp OutputRun OutputKey Missile Stat Alert BrowseRsc Flick
StatPanel StatPanelCheck Browse BrowseOpt Input InputMode0 InputColor PromptCheck SoundSendLegacy SoundDatumSendLegacy
WinOutput WinSet WinGet WinClone WinShow WinExists Animate NullAnimate""".lower().split())
ALIASES = {"output":"winoutput","ftp":"outputftp","run":"outputrun","return":"ret","del":"del","log":"log",
           "pick":"pick","locate":"locateref","list":"newlist","alist":"newalist","image":"newimage",
           "matrix":"matrixnew","pixloc":"newpixloc","vector":"newvector","regex":"regexnew","filter":"filternewarglist",
           "icon":"iconnew","generator":"makegenerator","nameof":None,"read":None,"statpanel":"statpanel",
           "load_ext":"loadext","call_ext":"callextloaded","switch":"switch","length":"length"}
SYMBOLS = {"!":"Not","!=":"Tne","%":"Mod","%%":"FloatMod","%=":"AugMod","%%=":"AugFloatMod","&":"Band",
           "&&":"JmpAnd","&=":"AugBand",">":"Tg",">>=":"AugRShift",">=":"Tge","<":"Tl","<<=":"AugLShift",
           "<=":"Tle","<=>":"Spaceship","*":"Mul","**":"Pow","*=":"AugMul","+":"Add","++":"PostInc",
           "+=":"AugAdd","-":"Sub","--":"PostDec","-=":"AugSub","/":"Div","/=":"AugDiv",":=":"AssignInto",
           "=":"SetVar","==":"Teq","[]":"ListGet","^":"Bxor","^=":"AugXor","in":"IsIn","|":"Bor",
           "|=":"AugBor","||":"JmpOr","~":"Bnot","~=":"TestEquiv","~!":"TestNotEquiv"}


def opcodes(cat):
    body = "\n".join(lines(EXEC))
    start = body.index("            match op {",body.index("fn exec_body"))
    end = body.index('unimplemented opcode',start)
    base = body.count("\n",0,start)
    arms = {}
    for m in re.finditer(r"(?m)^ {16}(0x[\da-fA-F]+(?:\.\.=0x[\da-fA-F]+)?(?:\s*\|\s*0x[\da-fA-F]+(?:\.\.=0x[\da-fA-F]+)?)*)\s*=>",body[start:end]):
        line = base+body[start:start+m.start()].count("\n")+1
        arms.update((n,f"{EXEC}:{line}") for n in numbers(m[1]))
    fallback = locate(EXEC,"unimplemented opcode")
    rows = {}
    for line,s in enumerate(lines("src/opcodes.rs"),1):
        m = re.search(r'(0x[\da-f]+) => Some\(\("(\w+)"',s)
        if not m:
            continue
        num,name = int(m[1],16),m[2]
        row = cat.add(f"opcode:{num:04x}","opcode",name,f"src/opcodes.rs:{line}",name.lower() in OPCLIENT)
        rows[name.lower()] = row
        if num in arms:
            assign(row,"implemented",[arms[num]],"Interpreter dispatch executes this instruction; coverage is at instruction granularity.")
        else:
            assign(row,"absent",[fallback],"Decoded instruction reaches the VM's unimplemented-opcode error.")
        if name.lower().startswith("walk"):
            assign(row,"partial",[arms.get(num),locate("src/runtime/walk.rs","fn advance_walks")],"Schedules tile movement through Move. Pixel speeds and vector walking are incomplete.")
        if name in ("WaitforBegin","WaitforEnd"):
            assign(row,"name only",[arms.get(num)],"Empty legacy wait-counter arm.")
        if name in ("Flick","ShutdownArgs","OutputFtp","OutputRun","JsonDecode","JsonDecodeFlags"):
            row.status = "partial"
            row.reason = {"Flick":"Icon-value flick is diagnosed and dropped.","ShutdownArgs":"Remote child shutdown is unsupported.","OutputFtp":"Some file-like datum kinds are dropped.","OutputRun":"Some file-like datum kinds are dropped."}.get(name,"Handles permissive keys, strings and extended numbers. The nested-input limit and malformed Unicode diagnostics are unverified.")
        paths = {
            "Browse": (EXEC, "queue_browse", "browse_file"),
            "BrowseOpt": (EXEC, "queue_browse", "browse_file"),
            "WinOutput": (EXEC, "queue_output", "output_file"),
            "WinSet": (EXEC, "winset_text", "list_to_params"),
            "WinClone": (SERVER, "skin_control", "S2C_WINCLONE"),
            "WinShow": (SERVER, "skin_control", "S2C_WINSHOW"),
        }
        if name in paths:
            witness = in_function(*paths[name])
            if witness:
                row.engine += " | " + witness
            else:
                row.status = "partial"
                row.reason = f"The application delivery path for {name} needs verification."
    for row in list(cat.values()):
        if row.category in ("global proc","statement"):
            name = row.label.rsplit("/",1)[-1].lower()
            opname = ALIASES.get(name,name.replace("_",""))
        elif row.category == "operator":
            opname = SYMBOLS.get(row.label.removeprefix("/operator/"),"").lower()
        else:
            continue
        if opname in rows:
            other = rows[opname]
            row.status,row.engine,row.reason = other.status,other.engine,other.reason
            if row.status == "absent":
                # Alternative compiler lowerings and stddef.dm methods need separate review.
                row.status = ""
                row.reason = "Named instruction is absent; alternative compiler lowering has not been established."
    return rows


def network(cat):
    symbols = {}
    def add(direction,n,origin,name=None):
        key = f"wire:{direction}/{n:04x}"
        row = cat.add(key,"network "+direction,name or f"{direction} 0x{n:04x}",origin,True)
        if name:
            symbols[name] = row
        row.reason = "DM source has no direct packet ids. Game reach is unknown unless mapped to a producer."
        return row
    for file in sorted((ROOT/"src/net").rglob("*.rs")):
        path = file.relative_to(ROOT).as_posix()
        for i,s in enumerate(lines(path),1):
            m = re.search(r"\bconst ((s2c|c2s)_\w+): u16 = (0x[\da-f]+)",s,re.I)
            if m:
                add(m[2].lower(),int(m[3],16),f"{path}:{i}",m[1])
    path = "docs/audit/wire-protocol.md"
    direction = None
    for i,s in enumerate(lines(path),1):
        if s.startswith("DD dispatches c2s"):
            direction = "c2s"
        if s.startswith("s2c ids DD builds"):
            direction = "s2c"
        if not s.strip():
            direction = None
        if direction:
            for val in re.findall(r"0x[\da-f]+",s):
                add(direction,int(val,16),f"{path}:{i}")
    for i,s in enumerate(lines(MESSAGES),1):
        if 'fn dd_handles_c2s(' in s:
            start = i
            break
    for i,s in enumerate(lines(MESSAGES)[start:],start+1):
        if s=="}":
            break
        for val in re.findall(r"0x[\da-f]+",s.partition("//")[0]):
            add("c2s",int(val,16),f"{MESSAGES}:{i}")
    # Current literal send sites catch ids introduced since the historical inventory.
    for path,source in production_sources():
        if not (path in (MAIN,EXEC) or path.startswith("src/net/")):
            continue
        for i,s in source:
            for m in re.finditer(r"(?:\.send\(|\.send_to_clients\([^,]+,\s*|typ:\s*)(?:[\w:]+::)?(S2C_\w+|0x[0-9a-f]+)\s*[,)]",s):
                row = symbols.get(m[1]) if not m[1].startswith("0x") else add("s2c",int(m[1],16),f"{path}:{i}")
                if row and not row.status:
                    assign(row,"implemented",[f"{path}:{i}"],"Production server emits this message. Per-game packet counts require a trace.")
    command_start = int(locate(SERVER,r" fn on_command\(").split(":")[-1])
    for i,s in enumerate(lines(SERVER)[command_start:],command_start+1):
        if s.startswith("    }"):
            break
        m = re.match(r" {12}(C2S_\w+|0x[\da-f]+)\s*=>\s*(.*)",s)
        if m:
            row = symbols.get(m[1]) if not m[1].startswith("0x") else add("c2s",int(m[1],16),f"{SERVER}:{i}")
            if row:
                active = m[2] != "{}" and not re.match(r"\{\s*\}",m[2])
                assign(row,"implemented" if active else "name only",[f"{SERVER}:{i}"],"Inbound command dispatch." if active else "Frame accepted by an empty handler.")
    return symbols


def reviewed(cat):
    def setrow(key,status,path,pat,reason,extra=()):
        row = cat[ref_id(key)]
        assign(row,status,[locate(path,pat)]+[locate(p,s) for p,s in extra],reason)
    start = int(locate(MAIN, "const CLIENT:").rsplit(":",1)[1])
    for n,s in enumerate(lines(MAIN)[start:],start+1):
        if "];" in s:
            break
        for name in re.findall(r'"(\w+)"',s):
            if name not in {"tag","type","parent_type","vars"} and ref_id("/client/var/"+name) not in cat:
                cat.add("field:/client/var/"+name,"client var","/client/var/"+name,f"{MAIN}:{n}",True)
    lifecycle = "src/runtime/lifecycle.rs"
    config = "src/runtime/world_config.rs"
    for proc,status,path,pattern,reason in [
        ("Profile","partial","src/runtime/world_profile.rs","fn world_profile","Per-proc timers and aggregate map sends are available. Native sendmaps subcategories and per-call overhead remain incomplete."),
        ("GetConfig","partial",config,"fn disk_config","Game-local settings persist. Host-account config interoperability is incomplete."),
        ("SetConfig","partial",config,"fn disk_config","Game-local settings persist. Host-account config interoperability is incomplete."),
        ("Reboot","partial",lifecycle,'"Reboot" =>',"Reloads the DMB and carries headless clients across rounds. Stock-client reconnect parity remains unverified."),
        ("IsBanned","partial",config,"fn config_ban","Local ban matching feeds the login gate. Hub-linked identities and timed expiry are incomplete."),
        ("IsSubscribed","partial",lifecycle,'"IsSubscribed" =>',"Offline verdicts are available. Member lookups need a hub connection."),
        ("OpenPort","partial",lifecycle,'"OpenPort" =>',"Hosted worlds can switch, close or choose a port within a launch range. Native cfg/byond.txt port policy is incomplete."),
        ("Del","partial",lifecycle,"fn run_world_del","Waits for the shutdown continuation with a 30-second deadline. Network waits during shutdown need a fixture.")]:
        setrow("/world/proc/"+proc,status,path,pattern,reason)
    for row in cat.values():
        leaf = row.label.rsplit("/",1)[-1]
        if row.category == "list proc":
            path = "src/runtime/builtins.rs"
            start = int(locate(path,"fn list_method").split(":")[-1])
            assign(row,"implemented",[locate(path,rf'^            "{leaf}" =>',start)],"List method executes on the backing list.")
        if row.category == "savefile proc":
            path = "src/runtime/savefile_vm.rs"
            if leaf in ("Lock","Unlock"):
                assign(row,"name only",[locate(path,'"Lock" \\| "Unlock" =>')],"Returns success without taking an OS file lock.")
            else:
                assign(row,"implemented",[locate(path,rf'^            "{leaf}" =>')],"Savefile method reads or changes the file tree.")
        if row.category == "world var":
            assign(row,"implemented",[locate("src/runtime/state.rs",rf'id if id == self\.(?:ticker\.)?{leaf}_id =>')],"Computed world-field read.")
        if row.category in ("atom var","atom/movable var") and row.client == "yes":
            # Search the live atom record, never a filter or another receiver's
            # identically named property (e.g. a filter has its own "icon").
            ref = (in_function(WIRE,"fill_live_record",rf'"{leaf}"') or
                   in_function(WIRE,"atom_record_body",rf'"{leaf}"') or
                   in_function(WIRE,"live_word",rf'"{leaf}"'))
            hooks = {"transform":"v.transform = transform_any","color":"let rgba = color_any",
                     "alpha":"let rgba = color_any","filters":"v.filters =","overlays":"record.overlays =",
                     "underlays":"record.underlays ="}
            if not ref and leaf in hooks:
                ref = in_function(WIRE,"fill_live_record",re.escape(hooks[leaf])) or in_function(WIRE,"atom_record_body",re.escape(hooks[leaf]))
            assign(row,"implemented",[ref,locate(SERVER,r'\.send\(S2C_APPEARANCE,')],"Live atom value feeds appearance publication; separate visual interactions need their own checks.")
        if row.category == "sound var":
            assign(row,"implemented",[in_function(EXEC,"sound_fields",rf'\b(?:num|var)\("{leaf}"'),locate(MAIN,r"server.send_sound\(")],"Sound playback reads the field and sends the sound frame.")
    for leaf in ("show_popup_menus","show_map","mouse_pointer_icon","control_freak","command_text","lazy_eye","edge_limit","preload_rsc"):
        path = MAIN
        start = int(locate(path,"const CLIENT:").split(":")[-1])-1
        evidence = locate(path,'"' + leaf + '"',start,start+20)
        # Fail closed if a merge introduces a new consumer. A reviewer can then follow it to the wire.
        extras = [(p,n) for p,ss in production_sources() for n,s in ss if '"'+leaf+'"' in s and not (p==MAIN and start<=n<=start+20)]
        if not extras:
            assign(cat[ref_id("/client/var/"+leaf)],"name only",[evidence],"Present in client.vars enumeration; no production reader or wire publisher of this field was located.")
    for leaf in ("dir","color"):
        path = MAIN
        start = int(locate(path,"const CLIENT:").split(":")[-1])-1
        evidence = locate(path,'"' + leaf + '"',start,start+20)
        net_reads = [(p,n) for p,ss in production_sources() if p.startswith("src/net/") for n,s in ss if '"'+leaf+'"' in s and "client" in s.lower()]
        if evidence and not net_reads:
            extra_ref = locate(SERVER,r'client\.color and filters are not covered') if leaf=="color" else ""
            refs = [evidence] + ([extra_ref] if extra_ref else [])
            reason = "Stored as a plain client field with no wire publication (send_animations explicitly skips client.color)." if leaf=="color" else "Stored as a plain client field with no initialization, validation, or wire/movement consumer."
            assign(cat[ref_id("/client/var/"+leaf)],"name only",refs,reason)
        # A changed value is queued by the VM (`queue_client_draws`) and sent to that client.
        queued = locate("src/runtime/scheduler.rs",r"fn queue_client_draws\(")
        if leaf == "dir":
            assign(cat[ref_id("/client/var/dir")],"partial",[queued,locate(MESSAGES,r"pub fn client_dir\(")],
                   "A change to a cardinal direction is sent as 0x0070 with the direction byte. A write before the client is admitted is not sent, and movement keys are not turned.")
        else:
            assign(cat[ref_id("/client/var/color")],"partial",[queued,locate(SERVER,r"pub fn refresh_client_color\("),in_function(WIRE,"client_appearance_body",r"color_any\(vm, client\)")],
                   "A change rebuilds and rebinds the client appearance with the colour or matrix and refreshes the view. animate() on client.color is not sent.")
    for leaf in ("GetAPI","SetAPI","CheckPassport","RenderIcon","SoundQuery","SendPage","Import","AllowUpload"):
        path = "src/runtime/dispatch.rs"
        start = int(locate(path,r'\("/client", &\[').split(":")[-1])-1
        evidence = locate(path,'"'+leaf+'"',start,start+10)
        others = [(p,n) for p,ss in production_sources() for n,s in ss if '"'+leaf+'"' in s and p!=path]
        if not others:
            assign(cat[ref_id("/client/proc/"+leaf)],"name only",[evidence,locate(path,"unimplemented built-in proc")],"Known client method with no native default handler identified.")
    # client.show_popup_menus wired in 7743b68 via NO_POPUP_MENUS bit in S2C_CONFIG.
    setrow("/client/var/show_popup_menus","implemented","src/runtime/builtin_vars.rs",r'name == "show_popup_menus"',
           "Live writes toggle NO_POPUP_MENUS in S2C_CONFIG and initial state comes from the DMB world flags.",
           [(SERVER,r"fn set_popup_menus\("),(MESSAGES,r"const NO_POPUP_MENUS")])
    setrow("/client/proc/IsByondMember","partial","src/runtime/builtins.rs",r'cname == "IsByondMember"',
           "Hardcoded 0.0 stub ignoring login membership data, missing from client_builtin for ..(), and accepts non-client receivers.")
    for key,path,pat,extra in [
        ("screen",SERVER,r"pub\(crate\) fn refresh_client_huds",("src/net/server/map_link.rs","fn update_hud")),
        ("images",MAIN,"server.refresh_client_images",("src/runtime/client.rs","self.register_client_images")),
        ("eye",WIRE,r'field_by_name\(.*"eye"',(SERVER,r'\.send\(S2C_WORLDSTATE,')),
        ("fps","src/runtime/builtin_vars.rs",r"client_timing_body\(name,",(SERVER,r'\.send\(0x0037,')),
        ("tick_lag","src/runtime/builtin_vars.rs",r"client_timing_body\(name,",(SERVER,r'\.send\(0x0037,'))]:
        setrow("/client/var/"+key,"implemented",path,pat,"Client state is consumed by the live publication path.",[extra])
    # Record the narrower fixture separately from the owner's game-level observation.
    cat[ref_id("/client/var/screen")].reason += " The picture fixture checks a badge during eye changes; the owner reports disappearing game HUD buttons."
    for key,code in {"winset":"S2C_WINSET","winget":"send_winget_query","winexists":"send_winget_query","browse":"S2C_BROWSE,","browse_rsc":"send_browse_rsc","output":"S2C_OUTPUT,"}.items():
        row = cat[ref_id("/proc/"+key)]
        wire = locate(MAIN,r"server\..*"+code if not code.startswith("send_") else r"server\."+code)
        if row.engine and wire:
            row.engine += " | "+wire
            if row.status == "implemented":
                row.reason = "VM call reaches the client transport. Specific skin, reply and window behaviours are separate rows."
    for leaf,dest in {"link":"S2C_LINK","winshow":"S2C_WINSHOW","winclone":"S2C_WINCLONE"}.items():
        row = cat[ref_id("/proc/"+leaf)]
        status = "partial" if leaf in ("winshow","winclone") and not in_function(SERVER,"skin_control",r"S2C_WINCLONE|S2C_WINSHOW") else "implemented"
        extra_ref = [locate(SERVER,r"fn skin_dependent\(")] if status == "partial" else []
        reason = "VM builds the frame, but S2C_WINCLONE/S2C_WINSHOW are not in skin_control() (dropped/reordered before S2C_SKIN_TEXT)." if status == "partial" else "VM constructs and sends the addressed client message."
        assign(row,status,[locate(EXEC,"typ: .*"+dest),locate(MAIN,r"server.send_to_clients\(&clients, typ,")]+extra_ref,reason)
    for leaf in MOUSE:
        path = "src/runtime/client.rs"
        row = cat[ref_id("/client/proc/"+leaf)]
        name = row.label.split("/")[-1]
        assign(row,"implemented",[locate(path,'"'+name+'"'),locate(MAIN,'let result = call_mouse_proc')],"Decoded mouse input dispatches a DM callback; parameter-specific behaviours are separate rows.")


@lru_cache(None)
def production_sources():
    out = []
    for path in sorted((ROOT/"src").rglob("*.rs")):
        rel = path.relative_to(ROOT).as_posix()
        if "/tests/" in rel or rel.endswith("tests.rs"):
            continue
        ss = []
        for n,s in enumerate(lines(rel),1):
            if re.match(r"^(?:pub\(\w+\) )?mod tests\b",s):
                break
            if not s.lstrip().startswith("//"):
                ss.append((n,s))
        out.append((rel,ss))
    return out
