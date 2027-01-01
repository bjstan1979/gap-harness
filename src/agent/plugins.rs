//! Opt-in, user-installed turn.completed hooks. No workspace discovery.
use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use serde_json::json;
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::Command,
};

pub type Outputs = BTreeMap<String, String>;
#[derive(Clone, Default)]
pub struct Registry(Vec<Plugin>);

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Plugin {
    id: String,
    api_version: u32,
    event: String,
    command: Vec<String>,
    windows_command: Option<Vec<String>>,
    timeout_ms: u64,
    output: Option<Field>,
    #[serde(skip)]
    dir: PathBuf,
}
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Field {
    name: String,
    instruction: String,
    max_chars: usize,
}

fn valid(s: &str) -> bool {
    (1..=64).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

fn enabled(root: &Path) -> Result<Vec<String>> {
    let config = root.join("plugins.json");
    if !config.try_exists()? {
        return Ok(vec![]);
    }
    let ids: Vec<String> =
        serde_json::from_slice(&fs::read(&config)?).context("invalid plugins.json")?;
    ensure!(ids.iter().all(|id| valid(id)), "invalid id in plugins.json");
    Ok(ids)
}

pub fn root() -> Result<PathBuf> {
    let home = super::home_dir().context("missing plugin home")?;
    ensure!(home.is_absolute(), "plugin home must be absolute");
    Ok(home.join(".gap-harness"))
}

pub fn installed(root: &Path) -> Result<BTreeMap<String, bool>> {
    let mut rows = BTreeMap::new();
    let dir = root.join("plugins");
    if dir.try_exists()? {
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let id = entry.file_name().to_string_lossy().into_owned();
            if valid(&id) && entry.path().join("plugin.json").is_file() {
                rows.insert(id, false);
            }
        }
    }
    for id in enabled(root)? {
        rows.insert(id, true);
    }
    Ok(rows)
}

pub fn set_enabled(root: &Path, id: &str, on: bool) -> Result<()> {
    ensure!(valid(id), "invalid plugin id");
    let before = enabled(root)?;
    let mut ids = before.clone();
    if on {
        if !ids.iter().any(|item| item == id) {
            ids.push(id.to_owned());
        }
        Registry::validate(root, ids.clone())?;
    } else {
        ids.retain(|item| item != id);
        ensure!(
            ids != before || root.join("plugins").join(id).join("plugin.json").is_file(),
            "unknown plugin: {id}"
        );
    }
    if ids != before {
        super::edit::atomic_write_checked(
            &root.join("plugins.json"),
            &serde_json::to_vec_pretty(&ids)?,
            || {
                ensure!(enabled(root)? == before, "plugins.json changed; try again");
                Ok(())
            },
        )?;
    }
    Ok(())
}

impl Registry {
    pub fn load() -> Result<Self> {
        let Some(home) = super::home_dir() else {
            return Ok(Self::default());
        };
        Self::from_root(&home.join(".gap-harness"))
    }

    fn from_root(root: &Path) -> Result<Self> {
        ensure!(root.is_absolute(), "plugin root must be absolute");
        Self::validate(root, enabled(root)?)
    }

    fn validate(root: &Path, ids: Vec<String>) -> Result<Self> {
        let mut registry = Self::default();
        for id in ids {
            ensure!(valid(&id), "invalid plugin id");
            let dir = root.join("plugins").join(&id);
            let mut p: Plugin =
                serde_json::from_slice(&fs::read(dir.join("plugin.json")).context(id.clone())?)
                    .context(id.clone())?;
            ensure!(
                p.id == id
                    && p.api_version == 1
                    && p.event == "turn.completed"
                    && (1..=30000).contains(&p.timeout_ms),
                "invalid plugin: {id}"
            );
            ensure!(
                !registry.0.iter().any(|q| q.id == id),
                "duplicate plugin: {id}"
            );
            if let Some(f) = &p.output {
                ensure!(
                    valid(&f.name)
                        && (1..=4096).contains(&f.max_chars)
                        && !f.instruction.trim().is_empty()
                        && f.instruction.len() <= 2048
                        && registry.field(&f.name).is_none(),
                    "invalid or duplicate output: {id}"
                );
            }
            if cfg!(windows)
                && let Some(args) = p.windows_command.take()
            {
                p.command = args;
            }
            let exe = p.command.first_mut().context("missing plugin executable")?;
            #[cfg(windows)]
            if let Some(suffix) = exe.strip_prefix("${USERPROFILE}/") {
                *exe =
                    PathBuf::from(std::env::var_os("USERPROFILE").context("missing USERPROFILE")?)
                        .join(suffix)
                        .to_string_lossy()
                        .into_owned();
            }
            ensure!(
                Path::new(exe).is_absolute(),
                "plugin {id} requires absolute executable"
            );
            p.dir = dir;
            registry.0.push(p);
        }
        Ok(registry)
    }

    fn field(&self, name: &str) -> Option<&Field> {
        self.0
            .iter()
            .filter_map(|p| p.output.as_ref())
            .find(|f| f.name == name)
    }

    pub fn append_prompt(&self, base: &mut String) {
        for f in self.0.iter().filter_map(|p| p.output.as_ref()) {
            base.push_str(&format!(
                "\nOptional final trailer (separate last line, max {} chars): <gap-{}>{}</gap-{}>",
                f.max_chars, f.name, f.instruction, f.name
            ));
        }
    }

    pub fn extract(&self, text: &mut String) -> Outputs {
        let mut fields = Outputs::new();
        if self.0.is_empty() {
            return fields;
        }
        while let Some((body, line)) = text.trim_end().rsplit_once("\n<gap-") {
            let Some((name, rest)) = line.split_once('>') else {
                break;
            };
            let Some(field) = self.field(name) else { break };
            let Some(value) = rest.strip_suffix(&format!("</gap-{name}>")) else {
                break;
            };
            if value.contains(['\n', '\r', '<']) {
                break;
            }
            let value = value.trim();
            if !value.is_empty() && value.chars().count() <= field.max_chars {
                fields
                    .entry(name.to_owned())
                    .or_insert_with(|| value.to_owned());
            }
            text.truncate(body.len());
        }
        fields
    }

    pub fn filter(&self) -> Filter {
        Filter {
            enabled: self.0.iter().any(|p| p.output.is_some()),
            pending: String::new(),
        }
    }

    pub async fn dispatch(self, turn_id: uuid::Uuid, outputs: Outputs, notice: impl Fn(String)) {
        for plugin in self.0 {
            let mut output = Outputs::new();
            if let Some(field) = &plugin.output {
                let Some(value) = outputs.get(&field.name) else {
                    continue;
                };
                output.insert(field.name.clone(), value.clone());
            }
            let payload = json!({"api_version":1,"event":"turn.completed","turn_id":turn_id.to_string(),"output":output});
            let timeout = Duration::from_millis(plugin.timeout_ms);
            match tokio::time::timeout(timeout, plugin.invoke(payload.to_string())).await {
                Ok(Ok(())) => (),
                Ok(Err(_)) => notice(format!("Plugin {}: delivery not confirmed", plugin.id)),
                Err(_) => notice(format!("Plugin {} timed out", plugin.id)),
            }
        }
    }
}

impl Plugin {
    async fn invoke(&self, payload: String) -> Result<()> {
        let mut cmd = Command::new(&self.command[0]);
        super::secrets::strip(cmd.as_std_mut());
        #[cfg(windows)]
        cmd.creation_flags(0x08000000);
        let mut child = cmd
            .args(&self.command[1..])
            .current_dir(&self.dir)
            .kill_on_drop(true)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        child
            .stdin
            .take()
            .unwrap()
            .write_all(payload.as_bytes())
            .await?;
        let mut reply = Vec::new();
        child
            .stdout
            .take()
            .unwrap()
            .take(8193)
            .read_to_end(&mut reply)
            .await?;
        ensure!(
            reply.len() <= 8192 && child.wait().await?.success(),
            "plugin failed"
        );
        let receipt: serde_json::Value = serde_json::from_slice(&reply)?;
        ensure!(receipt["ok"] == true, "plugin rejected event");
        Ok(())
    }
}

#[cfg(test)]
mod tests;

// Delay only possible trailer lines. Use the same parser for live and stored text.
pub struct Filter {
    enabled: bool,
    pending: String,
}
impl Filter {
    pub fn push(&mut self, delta: String) -> String {
        if !self.enabled || (self.pending.is_empty() && !delta.contains('\n')) {
            return delta;
        }
        const PREFIX: &str = "\n<gap-";
        self.pending.push_str(&delta);
        let keep = self.pending.find(PREFIX).or_else(|| {
            self.pending
                .rfind('\n')
                .filter(|&i| PREFIX.starts_with(&self.pending[i..]))
        });
        match keep {
            Some(i) => self.pending.drain(..i).collect(),
            None => std::mem::take(&mut self.pending),
        }
    }
    pub fn finish(mut self, registry: &Registry) -> String {
        registry.extract(&mut self.pending);
        self.pending
    }
}
