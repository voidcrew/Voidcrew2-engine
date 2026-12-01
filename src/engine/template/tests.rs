use super::*;

#[test]
fn classic_rectangles_and_tgm_columns_share_models() {
    let classic = r#""aa" = (/mob/test,/obj/item,/turf/test,/area/test)
"bb" = (/turf/other,/area/other)
(4,7,2) = {"
aabb
bbaa
"}
(1,1,3) = {"aa"}
"#;
    let tgm = "\u{feff}// map\r\n\"aa\" = (\r\n/mob/test,\r\n/obj/item,\r\n/turf/test,\r\n/area/test)\r\n\
        \"bb\" = (\n/turf/other,\n/area/other)\n\
        (4,7,2) = {\"\naa\nbb\n\"}\n(5,7,2) = {\"\nbb\naa\n\"}\n(1,1,3) = {\"aa\"}";
    let a = Template::parse(classic).unwrap();
    let b = Template::parse(tgm).unwrap();
    assert_eq!(a.models, b.models);
    for (pos, key) in [
        ([4, 8, 2], "aa"),
        ([5, 8, 2], "bb"),
        ([4, 7, 2], "bb"),
        ([5, 7, 2], "aa"),
        ([1, 1, 3], "aa"),
    ] {
        assert_eq!(a.model_at(pos).unwrap().key, key);
        assert_eq!(a.model_at(pos), b.model_at(pos));
    }
    assert_eq!(a.model_at([1, 1, 2]), None);
    let model = &a.models[0];
    assert_eq!(model.area().unwrap().path, "/area/test");
    assert_eq!(model.turf().unwrap().path, "/turf/test");
    assert_eq!(
        model.objects().map(|a| a.path.as_str()).collect::<Vec<_>>(),
        ["/mob/test", "/obj/item"]
    );
}

#[test]
fn constants_and_path_resolution_follow_build_cache() {
    let text = r#""a" = (
/obj/stale{
	name = "stale"
	},
/obj/item{
	name = "\improper Red";
	items = list(0, "", null, 9=7, "a,b", /obj/item=2, /obj/item=3);
	fallback = /obj/stale;
	fn = matrix(1,0,0);
	file = 'icons/map.dmi'
	},
/turf/test{
	n = -1.75e2junk
	},
/area/test{
	n = null
	})
(2,2,1) = {"a"}"#;
    let map =
        Template::parse_with_paths(text, |p| (p != "/obj/stale").then(|| p.to_owned())).unwrap();
    let [obj, turf, area] = map.models[0].members.as_slice() else {
        panic!()
    };
    use Constant::*;
    assert_eq!(
        obj.edits,
        vec![
            ("name".into(), Text("\u{fffd}\u{16}Red".into())),
            (
                "items".into(),
                List(vec![
                    (Number(9.0), Null),
                    (Text("a,b".into()), Null),
                    (Path("/obj/item".into()), Number(3.0))
                ])
            ),
            ("fallback".into(), Text("/obj/stale".into())),
            ("fn".into(), Text("matrix(1,0,0)".into())),
            ("file".into(), File("icons/map.dmi".into())),
        ]
    );
    assert_eq!(turf.edits[0].1, Number(-175.0));
    assert_eq!(area.edits[0].1, Null);
}

#[test]
fn classic_keeps_backslashes_and_first_model_definition() {
    let map = Template::parse(
        r#""a" = (/obj/item{name="\improper Foo; Bar"; n=42; n=0x1.8p+1},/turf,/area)
"a" = (/turf/ignored,/area)
(1,1,1) = {"a"}"#,
    )
    .unwrap();
    assert_eq!(map.models.len(), 1);
    assert_eq!(
        map.models[0].members[0].edits,
        [
            ("name".into(), Constant::Text(r"\improper Foo; Bar".into())),
            ("n".into(), Constant::Number(3.0)),
        ]
    );
}

#[test]
fn a_following_postfix_can_replace_a_text_macro_prefix() {
    let source = r#""a" = (
/turf{
	name = "prefix \proper \he leaf";
	desc = "prefix \a red \s leaf"
	},
/area)
(1,1,1) = {"a"}"#;
    let map = Template::parse(source).unwrap();
    assert_eq!(
        map.models[0].members[0].edits,
        [
            ("name".into(), Constant::Text("prefix leafleaf".into())),
            ("desc".into(), Constant::Text("prefix leafsleaf".into())),
        ]
    );
}

#[test]
fn invalid_grids_and_incomplete_syntax_report_locations() {
    for tail in [
        "(1,1,1) = {\"AAbb\"}",
        "(1,1,1) = {\"\naa\naaaa\n\"}",
        "(1,1,1) = {\"a\"}",
        "(0,1,1) = {\"aa\"}",
        "(4294967295,1,1) = {\"aaaa\"}",
        "\"B\" = (/turf,/area)",
        "(1,1,1) = {\"aa\"",
        "\"bb\" = (/obj{x=\"}x\",/turf,/area)",
    ] {
        let error = Template::parse(&format!("\"aa\" = (/turf,/area)\n{tail}")).unwrap_err();
        assert!(error.line >= 2 && error.column > 0, "{error}");
    }
}

mod acceptance {
    use super::*;
    use md5::{Digest, Md5};
    use serde_json::{Value, json};
    use std::{
        collections::HashSet,
        env, fs,
        path::{Path, PathBuf},
    };

    fn directory(var: &str) -> PathBuf {
        env::var_os(var)
            .unwrap_or_else(|| panic!("set {var} before running this check"))
            .into()
    }

    fn map_files(path: &Path, files: &mut Vec<PathBuf>) {
        for entry in fs::read_dir(path).unwrap() {
            let entry = entry.unwrap();
            let p = entry.path();
            if entry.file_type().unwrap().is_dir() {
                map_files(&p, files);
            } else if p.extension().is_some_and(|e| e.eq_ignore_ascii_case("dmm")) {
                files.push(p);
            }
        }
    }

    #[test]
    #[ignore = "set RD_MAP_ROOT to the game checkout's _maps directory"]
    fn all_game_maps() {
        let mut files = Vec::new();
        map_files(&directory("RD_MAP_ROOT"), &mut files);
        files.sort();
        assert!(!files.is_empty());
        let (mut models, mut tiles) = (0, 0);
        let mut errors = Vec::new();
        for file in &files {
            match Template::parse(&fs::read_to_string(file).unwrap()) {
                Ok(map) => {
                    models += map.models.len();
                    tiles += map.blocks.iter().map(|b| b.tiles.len()).sum::<usize>();
                }
                Err(err) => errors.push(format!("{}:{err}", file.display())),
            }
        }
        println!(
            "{} maps, {models} models, {tiles} cells, {} parse failures",
            files.len(),
            errors.len()
        );
        assert!(errors.is_empty(), "{}", errors.join("\n"));
    }

    fn dump_value(value: &Constant) -> Value {
        match value {
            Constant::Null => json!(["null"]),
            Constant::Number(n) => json!(["number", n]),
            Constant::Text(s) => json!([
                "text",
                crate::runtime::strip_text_markers(s),
                format!("{:x}", Md5::digest(crate::runtime::text_macro_bytes(s)))
            ]),
            Constant::File(s) => json!(["file", s]),
            Constant::Path(s) => json!(["path", s]),
            Constant::List(items) => json!([
                "list",
                items
                    .iter()
                    .map(|(k, v)| { json!([dump_value(k), dump_value(v)]) })
                    .collect::<Vec<_>>()
            ]),
        }
    }

    fn normalize_number(value: &mut Value) {
        if value[0] == "number" {
            value[1] = json!(value[1].as_str().unwrap().parse::<f32>().unwrap());
        } else if value[0] == "list" {
            for pair in value[1].as_array_mut().unwrap() {
                normalize_number(&mut pair[0]);
                normalize_number(&mut pair[1]);
            }
        }
    }

    #[test]
    #[ignore = "set RD_MAP_ROOT and RD_TEMPLATE_ORACLE (DM dumps, manifest and supplemental cases)"]
    fn dm_model_caches() {
        let root = directory("RD_MAP_ROOT");
        let dumps = directory("RD_TEMPLATE_ORACLE");
        let mut required: HashSet<String> =
            serde_json::from_slice(&fs::read(dumps.join("ruins.json")).unwrap()).unwrap();
        assert!(required.len() >= 20);
        let types: HashSet<String> =
            serde_json::from_slice(&fs::read(dumps.join("rd-template-types.json")).unwrap())
                .unwrap();
        let raw = fs::read_to_string(dumps.join("rd-template-cache.jsonl")).unwrap();
        let mut seen = HashSet::new();
        let (mut models, mut atoms, mut edits) = (0, 0, 0);
        for line in raw.lines() {
            let (name, mut expected): (String, Vec<Value>) = serde_json::from_str(line).unwrap();
            assert!(seen.insert(name.clone()), "duplicate {name}");
            let path = if let Some(relative) = name.strip_prefix("_maps/") {
                assert!(required.remove(&name), "unexpected ruin {name}");
                root.join(relative)
            } else {
                dumps.join(name.strip_prefix("data/").unwrap())
            };
            let map = Template::parse_with_paths(&fs::read_to_string(path).unwrap(), |s| {
                types.get(s).cloned()
            })
            .unwrap_or_else(|e| panic!("{name}:{e}"));
            assert_eq!(map.models.len(), expected.len(), "{name} model count");
            assert!(!expected.is_empty(), "{name} empty cache");
            for (model, row) in map.models.iter().zip(&mut expected) {
                assert_eq!(model.key, row[0].as_str().unwrap(), "{name} model order");
                let members = row[1].as_array_mut().unwrap();
                assert_eq!(
                    model.members.len(),
                    members.len(),
                    "{name} {} members",
                    model.key
                );
                for (member, dm) in model.members.iter().zip(members) {
                    assert_eq!(
                        member.path,
                        dm[0].as_str().unwrap(),
                        "{name} {} member order",
                        model.key
                    );
                    let vars = dm[1].as_array_mut().unwrap();
                    assert_eq!(
                        member.edits.len(),
                        vars.len(),
                        "{name} {} {} edit count",
                        model.key,
                        member.path
                    );
                    for ((key, value), var) in member.edits.iter().zip(vars) {
                        normalize_number(&mut var[1]);
                        assert_eq!(
                            json!([key, dump_value(value)]),
                            *var,
                            "{name} {} {} {key}",
                            model.key,
                            member.path
                        );
                        edits += 1;
                    }
                    atoms += 1;
                }
                models += 1;
            }
            println!("{name}: {} models matched", map.models.len());
        }
        assert!(required.is_empty(), "missing {required:?}");
        println!(
            "{} caches matched: {models} models, {atoms} members, {edits} var edits",
            seen.len()
        );
    }
}
