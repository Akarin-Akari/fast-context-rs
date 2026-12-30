use chrono::{Local, TimeZone};
use fast_context_mcp_rs::Tools;
use serde_json::{Value, json};
use std::fs;
#[tokio::test]
async fn node_parity() {
    compare(include_str!("fixtures/tools.json"), 50, 250).await;
    compare(include_str!("fixtures/short.json"), 3, 21).await;
}
async fn compare(input: &str, lines: usize, chars: usize) {
    let data: Value = serde_json::from_str(input).unwrap();
    let tmp = tempfile::tempdir().unwrap();
    fs::create_dir(tmp.path().join(".git")).unwrap();
    for (name, text) in data["files"].as_object().unwrap() {
        let path = tmp.path().join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, text.as_str().unwrap()).unwrap();
        fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(
                Local
                    .with_ymd_and_hms(2023, 11, 14, 22, 13, 20)
                    .unwrap()
                    .into(),
            )
            .unwrap();
    }
    let tools = Tools::new(tmp.path()).unwrap().with_limits(lines, chars);
    for pair in data["cases"].as_array().unwrap() {
        assert_eq!(
            tools.execute(pair[0].clone()).await,
            pair[1].as_str().unwrap(),
            "{}",
            pair[0]
        );
    }
    assert_eq!(
        tools.batch(&data["batch"]).await,
        data["output"].as_str().unwrap()
    );
}
#[cfg(unix)]
#[tokio::test]
async fn confinement() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    fs::create_dir(&root).unwrap();
    fs::write(temp.path().join("secret"), "secret").unwrap();
    std::os::unix::fs::symlink(temp.path(), root.join("escape")).unwrap();
    let t = Tools::new(&root).unwrap();
    for file in [
        "escape/secret",
        "../secret",
        "/codebase/../../secret",
        "..\\secret",
        "C:\\secret",
        "/codebase//etc/passwd",
    ] {
        assert!(
            t.execute(json!({"type":"readfile","file":file}))
                .await
                .starts_with("Error:"),
            "{file}"
        );
    }
    for kind in ["ls", "glob", "tree", "rg"] {
        for path in [".", "escape"] {
            assert!(
                !t.execute(
                    json!({"type":kind,"path":path,"pattern":if kind=="rg"{"secret"}else{"**"}})
                )
                .await
                .contains("secret")
            );
        }
    }
}

#[tokio::test]
async fn nested_ignore_and_case() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path();
    fs::create_dir(root.join("sub")).unwrap();
    fs::write(root.join(".gitignore"), "sub/drop.rs\n").unwrap();
    fs::write(root.join("sub/.gitignore"), "skip.rs\n").unwrap();
    for name in ["keep.rs", "drop.rs", "skip.rs"] {
        fs::write(root.join("sub").join(name), "HELLO").unwrap();
    }
    let tools = Tools::new(root).unwrap();
    for path in ["sub", "/codebase", "/codebase/sub"] {
        let c = json!({"type":"rg","pattern":"hello","case_sensitive":false,"path":path});
        assert_eq!(tools.execute(c).await, "/codebase/sub/keep.rs:1:HELLO\n");
    }
    assert_eq!(
        tools
            .execute(json!({"type":"rg","pattern":"hello","path":"."}))
            .await,
        "(no matches)"
    );
}

#[tokio::test]
async fn absolute_and_long_line() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("data");
    fs::write(&path, format!("{}\nend\n", "x".repeat(100000))).unwrap();
    let t = Tools::new(root.path()).unwrap();
    assert_eq!(
        t.execute(json!({"type":"readfile","file":path,"start_line":2}))
            .await,
        "2:end\n3:"
    );
}

#[tokio::test]
async fn scoped_exclusions_and_compaction() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    for d in [
        "src/main/java/com/example",
        "src/main/java/com/example/target",
        "node_modules/pkg",
        "private",
    ] {
        fs::create_dir_all(root.join(d)).unwrap();
        fs::write(root.join(d).join("Demo.java"), "needle").unwrap();
    }
    let t = Tools::new(root)
        .unwrap()
        .with_exclusions(&["private".into()]);
    let (map, _) = t.repo_map(2, &[]).unwrap();
    assert!(map.contains("src/main/java/com/example"));
    assert!(!map.contains("private") && !map.contains("node_modules"));
    let stamp = t.fingerprint();
    fs::write(root.join("private/Demo.java"), "changed needle").unwrap();
    assert_eq!(stamp, t.fingerprint());
        for kind in ["glob", "rg"] {
            let s=t.execute(json!({"type":kind,"path":"/codebase","pattern":if kind=="glob" {"**/*.java"} else {"needle"}})).await;
            assert!(!s.contains("private"), "{s}");
            assert!(s.contains("com/example/Demo.java"), "{s}");
            assert_eq!(s.matches("Demo.java").count(), 3, "{s}");
        }
    assert!(t.answer_path("/codebase/private/Demo.java").is_none());
}
#[test]
fn wide_map_preserves_later_siblings() {
    let tmp = tempfile::tempdir().unwrap();
    fs::create_dir(tmp.path().join("a")).unwrap();
    for n in 0..600 {
        fs::write(tmp.path().join(format!("a/{n}{}.txt", "x".repeat(120))), "").unwrap();
    }
    fs::write(tmp.path().join("z.rs"), "").unwrap();
    let map = Tools::new(tmp.path()).unwrap().repo_map(3, &[]).unwrap().0;
    assert!(map.len() <= 250 * 1024 && map.contains("z.rs"));
}

#[test]
fn fingerprint_changes_for_nested_sources() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("src/lib.rs");
    fs::create_dir(tmp.path().join("src")).unwrap();
    fs::write(&path, "one").unwrap();
    let tools = Tools::new(tmp.path()).unwrap();
    let first = tools.fingerprint().unwrap();
    fs::write(&path, "two longer").unwrap();
    assert_ne!(first, tools.fingerprint().unwrap());
}
