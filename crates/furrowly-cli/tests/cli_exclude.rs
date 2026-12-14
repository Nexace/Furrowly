use std::process::Command;

#[test]
fn exclude_add_list_remove() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("furrowly.toml");
    std::fs::write(&config, "").unwrap();
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_furrowly"))
            .env("FURROWLY_DATA_DIR", dir.path())
            .env("FURROWLY_CONFIG_DIR", dir.path().join("cfg"))
            .env("FURROWLY_SOCKET", dir.path().join("run/core.sock"))
            .env("HOME", dir.path().join("home"))
            .env("FURROWLY_TEST_NO_SERVICE_MANAGER", "1")
            .env_remove("FURROWLY_API_TOKEN")
            .arg("--config")
            .arg(&config)
            .args(args)
            .output()
            .unwrap()
    };
    let add = run(&["exclude", "add", "Example.COM."]);
    assert!(
        add.status.success(),
        "{}",
        String::from_utf8_lossy(&add.stderr)
    );
    assert!(String::from_utf8_lossy(&add.stdout).contains("example.com"));
    let list = run(&["exclude", "list", "--json"]);
    assert!(list.status.success());
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&list.stdout).unwrap(),
        serde_json::json!(["example.com"])
    );
    assert!(run(&["exclude", "remove", "example.com"]).status.success());
    assert!(run(&["exclude", "list"]).stdout.is_empty());
    assert!(!run(&["exclude", "add", "http://"]).status.success());
}
