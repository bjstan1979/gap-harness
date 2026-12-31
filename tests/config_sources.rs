//! Use real child environments so parallel tests never mutate process state.
use serde_json::Value;
use std::process::Command;

fn command() -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_gap-harness"));
    for (key, _) in std::env::vars_os() {
        if key
            .to_string_lossy()
            .to_ascii_uppercase()
            .starts_with("GAP_")
        {
            cmd.env_remove(key);
        }
    }
    cmd.arg("--config-sources").env_remove("TAVILY_API_KEY");
    cmd
}

fn inspect(cmd: &mut Command) -> Value {
    let output = cmd.output().unwrap();
    for bytes in [&output.stdout, &output.stderr] {
        assert!(!String::from_utf8_lossy(bytes).contains("private-marker"));
    }
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

#[test]
fn sources_follow_precedence_without_echoing_secrets_or_paths() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("private-marker.json");
    let mut cmd = command();
    cmd.env("GAP_HOME", dir.path())
        .env("GAP_CONNECTIONS_PATH", &path)
        .env("GAP_AUTH_PATH", "  ")
        .env("GAP_FAST_MODEL", "private-marker")
        .env("CODEBUDDY_API_KEY", "private-marker")
        .env("GAP_MAX_CONCURRENT_SUBAGENTS", "999")
        .env("GAP_AUTO_COMPACT_TOKENS", "private-marker")
        .env("TAVILY_API_KEY", "private-marker");
    let report = inspect(&mut cmd);
    assert_eq!(report["files"]["auth.json"], "GAP_HOME");
    assert_eq!(report["files"]["connections.json"], "GAP_CONNECTIONS_PATH");
    assert_eq!(report["web_search_key_source"], "TAVILY_API_KEY");
    assert_eq!(report["max_concurrent_subagents"]["value"], 8);
    assert_eq!(report["compact_override_tokens"]["source"], "default");
    assert_eq!(
        inspect(cmd.env("GAP_WEB_SEARCH_KEY", "private-marker"))["web_search_key_source"],
        "GAP_WEB_SEARCH_KEY"
    );
    std::fs::write(path,r#"[{"name":"tavily","enabled":true,"transport":{"type":"http","url":"https://mcp.tavily.com/mcp/?tavilyApiKey=private-marker","headers":{}}}]"#).unwrap();
    assert_eq!(inspect(&mut cmd)["web_search_key_source"], "connections");
}

#[cfg(windows)]
#[test]
fn portable_root_is_next_to_executable_even_in_another_directory() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let exe = dir.path().join("gap.exe");
    std::fs::copy(env!("CARGO_BIN_EXE_gap-harness"), &exe).unwrap();
    let mut cmd = Command::new(exe);
    cmd.current_dir(cwd.path())
        .env_remove("GAP_HOME")
        .env_remove("GAP_AUTH_PATH")
        .env("GAP_CONNECTIONS_PATH", dir.path().join("unused"))
        .arg("--config-sources");
    assert_eq!(inspect(&mut cmd)["files"]["auth.json"], "portable");
    assert!(dir.path().join(".gap-harness/auth.json").exists());
    assert!(!cwd.path().join(".gap-harness").exists());
}
