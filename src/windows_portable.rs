//! Standalone Windows builds keep state next to the executable, even with -C.
use anyhow::{Context, Result, ensure};
use std::{
    env, fs,
    io::Write,
    path::{Path, PathBuf},
    sync::OnceLock,
};

pub static ROOT: OnceLock<PathBuf> = OnceLock::new();
pub const USER_SAMPLE: &str = include_str!("../portable/user.md");

const STARTERS: &[(&str, &str)] = &[
    (".gitignore", "*\n"),
    ("user.md", USER_SAMPLE),
    ("README.md", include_str!("../portable/README.md")),
    ("providers.json", "{\"providers\": {}}\n"),
    (
        "providers.example.json",
        include_str!("../portable/providers.example.json"),
    ),
    ("connections.json", "{\"mcpServers\": {}}\n"),
    ("tools.json", "{\"schema_version\": 1, \"tools\": {}}\n"),
    ("model-thinking-levels.json", "{}\n"),
    ("subagent-models.json", "{}\n"),
    ("auth.json", "{}\n"),
];

pub fn initialize() -> Result<()> {
    // Explicit homes (including existing installations) manage their own files.
    if env::var_os("GAP_HOME").is_some_and(|v| !v.is_empty()) {
        return Ok(());
    }
    let exe = crate::agent::win32_job::strip_verbatim_prefix(env::current_exe()?);
    let root = exe.parent().context("Missing executable directory")?;
    let dir = root.join(".gap-harness");
    seed(&dir).with_context(|| {
        format!(
            "Cannot initialize {}. Move the exe to a writable folder or set GAP_HOME.",
            dir.display()
        )
    })?;
    ROOT.set(root.to_owned())
        .expect("initialized once at startup");
    Ok(())
}

fn seed(dir: &Path) -> Result<()> {
    fs::create_dir_all(dir.join("bin"))?;
    fs::create_dir_all(dir.join("skills"))?;
    for &(name, contents) in STARTERS {
        let path = dir.join(name);
        if path.try_exists()? {
            ensure!(path.is_file(), "{} is not a file", path.display());
            continue;
        }
        // Concurrent first launches must never truncate or replace a user's file.
        let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
        tmp.write_all(contents.as_bytes())?;
        if let Err(err) = tmp.persist_noclobber(&path)
            && !path.is_file()
        {
            return Err(err.error).with_context(|| format!("Cannot create {}", path.display()));
        }
    }
    Ok(())
}
