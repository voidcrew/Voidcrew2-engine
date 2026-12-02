use fancy_regex::Regex;
use std::{fs, path::Path};

#[test]
fn raw_object_and_mutable_list_access_stays_in_the_storage_modules() {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let storage = [src.join("runtime/heap.rs"), src.join("runtime/lists.rs"), src.join("engine/tiles.rs")];
    let forbidden = Regex::new(concat!(
        r"\bobjects\s*\.\s*(?:try_)?borrow(?:_mut)?\s*\(",
        r"|\.\s*fields\s*\.\s*(?:get|insert|entries)\s*\(",
        r"|\bdmlists\s*\.\s*(?:try_)?borrow_mut\s*\(",
    )).unwrap();
    let mut dirs = vec![src];
    let mut violations = Vec::new();
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                dirs.push(path);
            } else if path.extension().is_some_and(|ext| ext == "rs") && !storage.contains(&path) {
                let source = fs::read_to_string(&path).unwrap();
                for found in forbidden.find_iter(&source) {
                    let found = found.unwrap();
                    let line = source[..found.start()].bytes().filter(|&b| b == b'\n').count() + 1;
                    violations.push(format!("{}:{line} {}", path.display(), found.as_str().trim()));
                }
            }
        }
    }
    violations.sort();
    assert!(violations.is_empty(), "{}", violations.join("\n"));
}
