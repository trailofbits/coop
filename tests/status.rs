#![cfg(target_os = "linux")]
#![expect(clippy::unwrap_used, reason = "test assertions")]

use std::fs;
use std::process::Command;

#[test]
fn status_keeps_healthy_instances_around_a_failed_probe() {
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("data");
    let config = root.path().join("config.toml");
    fs::write(&config, format!("data_dir = {data:?}\n")).unwrap();
    for (index, name) in ["alpha", "broken", "gamma"].into_iter().enumerate() {
        let dir = data.join("instances").join(name);
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("instance.json"),
            format!(r#"{{"name":"{name}","index":{index}}}"#),
        )
        .unwrap();
    }
    let fail = |name: &str| {
        fs::write(
            data.join("instances").join(name).join("firecracker.pid"),
            "bad",
        )
        .unwrap();
    };
    let status = |args: &[&str]| {
        let output = Command::new(env!("CARGO_BIN_EXE_coop"))
            .arg("--config")
            .arg(&config)
            .arg("status")
            .args(args)
            .output()
            .unwrap();
        assert!(!output.status.success());
        let err = String::from_utf8(output.stderr).unwrap();
        assert!(err.contains("Invalid Firecracker PID file"), "{err}");
        (String::from_utf8(output.stdout).unwrap(), err)
    };
    fail("broken");
    let (text, err) = status(&[]);
    assert!(err.contains("broken"));
    assert!(text.contains("2 stopped") && text.contains("alpha") && text.contains("gamma"));
    assert!(!text.contains("broken"));
    let (json, err) = status(&["--json"]);
    assert!(err.contains("broken"));
    let rows: Vec<serde_json::Value> = serde_json::from_str(&json).unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["name"], "alpha");
    assert_eq!(rows[1]["name"], "gamma");
    assert!(status(&["broken", "--json"]).0.is_empty());

    fs::write(data.join("instances/alpha/restore-intent.json"), "{").unwrap();
    let (json, err) = status(&["--json"]);
    assert!(err.contains("alpha") && err.contains("restore-intent.json"));
    let rows: Vec<serde_json::Value> = serde_json::from_str(&json).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["name"], "gamma");

    fail("gamma");
    let (json, err) = status(&["--json"]);
    assert_eq!(json.trim(), "[]");
    for name in ["alpha", "broken", "gamma"] {
        assert!(err.contains(name));
    }
    assert!(status(&[]).0.is_empty());
}
