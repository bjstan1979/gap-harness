//! Direct-exec script tool registry (`tool_register` and `script_call`),
//! modeled after phimint's `tools.json` + `ToolRegister`.
//!
//! Scripts registered here run directly via argv (`tokio::process::Command::new(&run[0])`)
//! without spawning a shell (`bash -c`), enforce `${ENV:VAR}` references for env overrides
//! (refusing literal secrets), and support `${param}` substitution per call.

use crate::agent::mcp_hub::resolve_env_refs;
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Mutex;
use std::time::Duration;

use tokio::sync::watch;

const DEFAULT_TIMEOUT_SECS: u64 = 60;
const MAX_TIMEOUT_SECS: u64 = 300;
const MAX_OUTPUT_BYTES: usize = 24_000;
const OUTPUT_TAIL_BYTES: usize = 6_000;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScriptParamSpec {
    #[serde(rename = "type", default = "default_string_type")]
    pub param_type: String,
    #[serde(default)]
    pub description: String,
}

fn default_string_type() -> String {
    "string".into()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScriptToolEntry {
    pub name: String,
    pub description: String,
    pub run: Vec<String>,
    #[serde(default = "default_timeout")]
    pub timeout_secs: u64,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub parameters: BTreeMap<String, ScriptParamSpec>,
}

impl ScriptToolEntry {
    fn argument_hint(&self) -> String {
        let mut keys = std::collections::BTreeSet::new();
        for part in &self.run {
            for placeholder in part.split("${").skip(1) {
                if let Some((key, _)) = placeholder.split_once('}') {
                    keys.insert(key.trim());
                }
            }
        }
        if keys.is_empty() {
            return String::new();
        }
        let mut schema = serde_json::json!({"properties":{}, "required":[]});
        for key in keys {
            let ty = self
                .parameters
                .get(key)
                .map(|p| p.param_type.as_str())
                .filter(|ty| matches!(*ty, "string" | "number" | "integer" | "boolean"))
                .unwrap_or("scalar");
            schema["properties"][key] = serde_json::json!({"type":ty});
        }
        let params = super::tool_face::parameter_hint(&schema, 200).unwrap_or_default();
        format!(" Required arguments: {params}.")
    }
}

fn default_timeout() -> u64 {
    DEFAULT_TIMEOUT_SECS
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct ToolsRegistryFile {
    #[serde(default = "default_schema_version")]
    schema_version: u32,
    #[serde(default)]
    tools: BTreeMap<String, ScriptToolEntry>,
}

fn default_schema_version() -> u32 {
    1
}

pub fn tools_json_path() -> Option<PathBuf> {
    crate::config::ConfigFile::TOOLS.path()
}

fn validate_tool_name(name: &str) -> Result<()> {
    ensure!(
        !name.is_empty() && name.len() <= 32,
        "Tool name must be 1..32 characters"
    );
    ensure!(
        name.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-'),
        "Tool name must match [a-z0-9_-]{{1,32}} (got '{name}')"
    );
    Ok(())
}

fn validate_env_ref_only(val: &str, key: &str) -> Result<()> {
    let valid = val.starts_with("${ENV:")
        && val.ends_with('}')
        && val.len() > 7
        && !val[6..val.len() - 1].contains(['$', '{', '}']);
    ensure!(
        valid,
        "env['{key}'] must be a whole-value ${{ENV:VAR}} reference; literal secrets are refused"
    );
    Ok(())
}

fn load_registry(path: &Path) -> Result<ToolsRegistryFile> {
    if !path.is_file() {
        return Ok(ToolsRegistryFile {
            schema_version: 1,
            tools: BTreeMap::new(),
        });
    }
    let raw = std::fs::read_to_string(path)
        .with_context(|| format!("Failed to read {}", path.display()))?;
    serde_json::from_str(&raw).with_context(|| format!("Invalid JSON in {}", path.display()))
}

/// Read, change and replace the registry as one step. Other sessions and
/// sub-agents share the file: without the lock the last writer would drop what
/// the others registered, and a crash midway would leave a truncated file.
fn update_registry<T>(
    path: &Path,
    change: impl FnOnce(&mut ToolsRegistryFile) -> Result<T>,
) -> Result<T> {
    // A rename would replace a symlink (dotfiles) instead of what it names.
    let target = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let _lock = super::edit::lock_file(&target)?;
    let mut reg = load_registry(&target)?;
    let value = change(&mut reg)?;
    let body = serde_json::to_vec_pretty(&reg)?;
    super::edit::atomic_write_checked(&target, &body, || Ok(()))
        .with_context(|| format!("Failed to write {}", path.display()))?;
    Ok(value)
}

pub fn registered_script_names() -> Vec<String> {
    let Some(path) = tools_json_path() else {
        return Vec::new();
    };
    load_registry(&path)
        .map(|r| r.tools.keys().cloned().collect())
        .unwrap_or_default()
}

/// Register, list, or remove direct-exec script tools in `~/.gap-harness/tools.json`.
pub fn exec_tool_register(args: &Value) -> Result<String> {
    let path = tools_json_path().context("Cannot determine tools.json path")?;
    let action = args
        .get("action")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("register");

    ensure!(
        action == "list" || super::sandbox::root().is_none(),
        "workspace-write disables tool registration"
    );
    match action {
        "list" => {
            let reg = load_registry(&path)?;
            if reg.tools.is_empty() {
                return Ok("No script tools registered.".into());
            }
            let lines: Vec<String> = reg
                .tools
                .values()
                .map(|t| {
                    format!(
                        "- `script.{}`: {} (argv: {:?}){}",
                        t.name,
                        t.description,
                        t.run,
                        t.argument_hint()
                    )
                })
                .collect();
            Ok(format!(
                "Registered script tools ({}):\n{}",
                reg.tools.len(),
                lines.join("\n")
            ))
        }
        "remove" | "delete" => {
            let name = args
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            let normalized = name.strip_prefix("script.").unwrap_or(name);
            validate_tool_name(normalized)?;
            update_registry(&path, |reg| {
                reg.tools
                    .remove(normalized)
                    .map(drop)
                    .with_context(|| format!("Script tool 'script.{normalized}' is not registered"))
            })?;
            Ok(format!(
                "Removed script.{normalized} from {}",
                path.display()
            ))
        }
        "register" => {
            let raw_name = args
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .context("tool_register requires 'name'")?;
            let name = raw_name.strip_prefix("script.").unwrap_or(raw_name);
            validate_tool_name(name)?;

            let description = args
                .get("description")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .context("tool_register requires a non-empty 'description'")?
                .to_owned();

            let run_arr = args
                .get("run")
                .and_then(Value::as_array)
                .context("tool_register requires 'run' (non-empty string array)")?;
            ensure!(!run_arr.is_empty(), "'run' cannot be empty");
            let mut run = Vec::with_capacity(run_arr.len());
            for item in run_arr {
                let s = item
                    .as_str()
                    .context("Every element of 'run' must be a string")?;
                run.push(s.to_owned());
            }
            ensure!(
                Path::new(&run[0]).is_absolute() && !run[0].contains("${"),
                "run[0] must be a fixed absolute executable path (got '{}')",
                run[0]
            );

            let timeout_secs = args
                .get("timeout_secs")
                .and_then(Value::as_u64)
                .filter(|&n| n > 0)
                .unwrap_or(DEFAULT_TIMEOUT_SECS)
                .clamp(1, MAX_TIMEOUT_SECS);

            let mut env = BTreeMap::new();
            if let Some(obj) = args.get("env").and_then(Value::as_object) {
                for (k, v) in obj {
                    let s = v
                        .as_str()
                        .with_context(|| format!("env['{k}'] must be a string"))?;
                    validate_env_ref_only(s, k)?;
                    env.insert(k.clone(), s.to_owned());
                }
            }

            let mut parameters = BTreeMap::new();
            if let Some(obj) = args.get("parameters").and_then(Value::as_object) {
                for (k, v) in obj {
                    let spec: ScriptParamSpec = serde_json::from_value(v.clone())
                        .with_context(|| format!("Invalid parameter spec for '{k}'"))?;
                    parameters.insert(k.clone(), spec);
                }
            }

            let entry = ScriptToolEntry {
                name: name.to_owned(),
                description,
                run,
                timeout_secs,
                env,
                parameters,
            };
            let hint = entry.argument_hint();
            update_registry(&path, |reg| {
                reg.tools.insert(name.to_owned(), entry);
                Ok(())
            })?;
            Ok(format!(
                "Registered `script.{name}` in {}. Invoke via `script_call` with name='{name}'.{hint}",
                path.display()
            ))
        }
        other => bail!("Unknown action '{other}'; expected 'register', 'list', or 'remove'"),
    }
}

/// How long the pipes may stay open once the script itself has exited.
const PIPE_GRACE: Duration = Duration::from_secs(3);

/// What a script printed: the beginning, and the end of whatever exceeds it.
/// It lives outside the reader, so stopping a script does not lose it.
#[derive(Default)]
struct Captured {
    head: Vec<u8>,
    tail: std::collections::VecDeque<u8>,
    beyond_head: usize,
}

impl Captured {
    fn push(&mut self, block: &[u8]) {
        let room = super::shell::output::LIMIT as usize - self.head.len();
        let (head, rest) = block.split_at(block.len().min(room));
        self.head.extend_from_slice(head);
        self.beyond_head += rest.len();
        self.tail.extend(rest);
        let excess = self.tail.len().saturating_sub(OUTPUT_TAIL_BYTES);
        self.tail.drain(..excess);
    }

    fn text(&self) -> String {
        let mut bytes = self.head.clone();
        let omitted = self.beyond_head - self.tail.len();
        if omitted > 0 {
            bytes.extend_from_slice(
                format!("\n[{omitted} script output bytes omitted]\n").as_bytes(),
            );
        }
        bytes.extend(&self.tail);
        super::shell::decode_shell_bytes(&bytes)
    }
}

/// Keeps reading a verbose script past the limit, so that a full pipe cannot
/// block its exit.
async fn read_script_stream(
    mut stream: impl tokio::io::AsyncRead + Unpin,
    seen: &Mutex<Captured>,
) -> std::io::Result<()> {
    use tokio::io::AsyncReadExt;
    let mut block = [0; 8192];
    loop {
        let n = stream.read(&mut block).await?;
        if n == 0 {
            return Ok(());
        }
        seen.lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(&block[..n]);
    }
}

async fn bound_script_output(session: &Path, text: &mut String) {
    super::shell::bound_tool_output(session, "script", MAX_OUTPUT_BYTES, OUTPUT_TAIL_BYTES, text)
        .await;
}

fn combine_output(stdout: &Mutex<Captured>, stderr: &Mutex<Captured>) -> String {
    let text = |seen: &Mutex<Captured>| seen.lock().unwrap_or_else(|e| e.into_inner()).text();
    let (stdout, stderr) = (text(stdout), text(stderr));
    match (stdout.trim().is_empty(), stderr.trim().is_empty()) {
        (false, true) => stdout,
        (true, false) => stderr,
        (true, true) => "(no output)".into(),
        (false, false) => format!("{stdout}\n--- stderr ---\n{stderr}"),
    }
}

/// Execute a registered script tool directly via argv (no shell startup).
pub async fn exec_script_call(
    args: &Value,
    cwd: &Path,
    session: &Path,
    cancel: &mut watch::Receiver<bool>,
) -> Result<String> {
    let path = tools_json_path().context("Cannot determine tools.json path")?;
    super::tool_face::check_call_fields(
        args,
        &["name", "arguments", "cwd", "timeout_secs"],
        "script_call",
    )?;
    let raw_name = args
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .context("script_call requires 'name'")?;
    let name = raw_name.strip_prefix("script.").unwrap_or(raw_name);
    let reg = load_registry(&path)?;
    let entry = reg
        .tools
        .get(name)
        .with_context(|| format!("Script tool 'script.{name}' is not registered"))?;

    let call_args = args
        .get("arguments")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();

    ensure!(
        entry
            .run
            .first()
            .is_some_and(|exe| Path::new(exe).is_absolute() && !exe.contains("${")),
        "Expected a fixed absolute executable path in run[0]"
    );
    let mut argv: Vec<String> = Vec::with_capacity(entry.run.len());
    for part in &entry.run {
        argv.push(substitute_params(part, &call_args)?);
    }

    let effective_cwd = match args
        .get("cwd")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(raw) => {
            let p = Path::new(raw);
            let resolved = if p.is_absolute() {
                p.to_path_buf()
            } else {
                cwd.join(p)
            };
            ensure!(
                resolved.is_dir(),
                "script.{name} cwd '{}' does not exist or is not a directory",
                resolved.display()
            );
            resolved
        }
        None => cwd.to_path_buf(),
    };

    let mut cmd = super::shell_launch::child(argv[0].as_ref(), super::sandbox::root());
    cmd.args(&argv[1..])
        .current_dir(&effective_cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    for (k, v) in &entry.env {
        validate_env_ref_only(v, k)?;
        super::secrets::check_reference(&v[6..v.len() - 1])?;
        let resolved = resolve_env_refs(v).with_context(|| format!("script.{name} env '{k}'"))?;
        cmd.env(k, resolved);
    }

    let requested_timeout = args
        .get("timeout_secs")
        .and_then(Value::as_u64)
        .unwrap_or(entry.timeout_secs);
    let effective_timeout_secs = requested_timeout.clamp(1, MAX_TIMEOUT_SECS);
    let timeout = Duration::from_secs(effective_timeout_secs);
    let marker = uuid::Uuid::new_v4().simple().to_string();
    cmd.env(super::shell::CALL_ENV, super::shell::nested_marker(&marker));
    #[cfg(unix)]
    cmd.process_group(0);
    #[cfg(windows)]
    let mut child = super::shell::spawn_in_job(&mut cmd, &marker).await?;
    #[cfg(not(windows))]
    let mut child = cmd
        .spawn()
        .with_context(|| format!("Failed to launch script.{name} ('{}')", argv[0]))?;
    #[cfg(unix)]
    let pid = child.id();
    let stdout = child.stdout.take().context("Missing script stdout")?;
    let stderr = child.stderr.take().context("Missing script stderr")?;
    let started = tokio::time::Instant::now();
    let (out, err) = (Mutex::default(), Mutex::default());
    // Resolves to the exit status and whether both pipes were read to the end.
    let finished = async {
        let mut pipes = std::pin::pin!(futures::future::try_join(
            read_script_stream(stdout, &out),
            read_script_stream(stderr, &err),
        ));
        let mut complete = false;
        let status = loop {
            tokio::select! {
                status = child.wait() => break status?,
                read = &mut pipes, if !complete => {
                    read?;
                    complete = true;
                }
            }
        };
        // A daemon started by the script may hold them open for good.
        // Stay inside the deadline: the script did finish in time.
        let grace = timeout
            .saturating_sub(started.elapsed() + Duration::from_millis(100))
            .min(PIPE_GRACE);
        if !complete && let Ok(read) = tokio::time::timeout(grace, pipes).await {
            read?;
            complete = true;
        }
        std::io::Result::Ok((status, complete))
    };
    let result = tokio::select! {
        biased;
        _ = super::shell::cancelled(cancel) => Err(format!(
            "aborted after {:.1}s; side effects may be partial",
            started.elapsed().as_secs_f32()
        )),
        result = tokio::time::timeout(timeout, finished) => {
            result.map_err(|_| format!("timed out after {effective_timeout_secs}s"))
        }
    };
    if let Err(reason) = &result {
        #[cfg(unix)]
        if let Some(pid) = pid {
            super::shell::end_group(pid, &marker, tokio::time::Instant::now()).await;
        }
        let _ = tokio::task::spawn_blocking(move || {
            super::shell::stop_orphans(&marker);
            #[cfg(windows)]
            super::win32_job::release_active(&marker);
        })
        .await;
        let _ = child.kill().await;
        let mut text = combine_output(&out, &err);
        bound_script_output(session, &mut text).await;
        bail!("script.{name} {reason}\nOutput so far:\n{text}");
    }
    #[cfg(windows)]
    super::win32_job::release_active(&marker);
    let (status, complete) = result.expect("handled above")?;
    let mut combined = combine_output(&out, &err);
    if !complete {
        combined.push_str(
            "\n[the script exited, but a process it started keeps its output open; later output is not captured]",
        );
    }
    bound_script_output(session, &mut combined).await;
    if !status.success() {
        let status_desc = format_exit_status(status);
        bail!("script.{name} {status_desc}\n{combined}");
    }
    Ok(combined)
}

fn format_exit_status(status: std::process::ExitStatus) -> String {
    if let Some(code) = status.code() {
        return format!("exited with code {code}");
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt as _;
        if let Some(sig) = status.signal() {
            let name = match sig {
                2 => " (SIGINT)",
                6 => " (SIGABRT)",
                9 => " (SIGKILL)",
                11 => " (SIGSEGV)",
                15 => " (SIGTERM)",
                _ => "",
            };
            return format!("killed by signal {sig}{name}");
        }
    }
    "exited abnormally (no exit code)".to_owned()
}

fn substitute_params(template: &str, args: &serde_json::Map<String, Value>) -> Result<String> {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(start) = rest.find("${") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let Some(end) = after.find('}') else {
            bail!("Unclosed parameter placeholder in '{template}'");
        };
        let key = after[..end].trim();
        let val = args
            .get(key)
            .with_context(|| format!("Missing required script argument '{key}'. Supply it in arguments as a string, number or boolean."))?;
        match val {
            Value::String(s) => out.push_str(s),
            Value::Number(n) => out.push_str(&n.to_string()),
            Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
            _ => bail!("Script argument '{key}' must be a scalar (string/number/boolean)"),
        }
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn validates_names_and_refuses_literal_env_secrets() {
        assert!(validate_tool_name("my_tool-1").is_ok());
        assert!(validate_tool_name("BadName").is_err());
        assert!(validate_env_ref_only("${ENV:MY_TOKEN}", "MY_TOKEN").is_ok());
        assert!(validate_env_ref_only("sk-literal-secret", "API_KEY").is_err());
    }

    #[test]
    fn substitutes_scalar_parameters_into_argv() {
        let mut map = serde_json::Map::new();
        map.insert("target".into(), json!("prod"));
        map.insert("count".into(), json!(3));
        assert_eq!(
            substitute_params("--env=${target}", &map).unwrap(),
            "--env=prod"
        );
        assert_eq!(substitute_params("${count}", &map).unwrap(), "3");
        assert!(substitute_params("${missing}", &map).is_err());
    }

    #[test]
    fn concurrent_registrations_keep_every_tool() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tools.json");
        std::thread::scope(|scope| {
            for i in 0..16 {
                let path = &path;
                scope.spawn(move || {
                    update_registry(path, |reg| {
                        reg.tools.insert(
                            format!("t{i}"),
                            ScriptToolEntry {
                                name: format!("t{i}"),
                                description: "x".into(),
                                run: vec!["/bin/true".into()],
                                timeout_secs: 1,
                                env: BTreeMap::new(),
                                parameters: BTreeMap::new(),
                            },
                        );
                        Ok(())
                    })
                    .unwrap();
                });
            }
        });
        assert_eq!(load_registry(&path).unwrap().tools.len(), 16);
        // A refused change leaves the file as it was, and nothing next to it.
        let before = std::fs::read(&path).unwrap();
        assert!(update_registry(&path, |_| -> Result<()> { bail!("no") }).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), before);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn registry_behind_a_symlink_stays_a_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("dotfiles.json");
        let link = dir.path().join("tools.json");
        std::fs::write(&real, "{}").unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        update_registry(&link, |_| Ok(())).unwrap();
        assert!(link.symlink_metadata().unwrap().is_symlink());
        assert!(std::fs::read_to_string(&real).unwrap().contains("tools"));
    }
}
