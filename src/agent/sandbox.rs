//! Linux workspace write policy. Session storage remains outside this policy.
#[cfg(target_os = "linux")]
use anyhow::Context;
use anyhow::{Result, ensure};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::OnceLock,
};

struct Workspace {
    path: PathBuf,
    #[cfg(target_os = "linux")]
    dir: fs::File,
}
static WORKSPACE: OnceLock<Workspace> = OnceLock::new();

pub fn init(cwd: &Path, requested: bool) -> Result<()> {
    let configured = std::env::var_os("GAP_SHELL_WRITE_ROOT").map(PathBuf::from);
    let path = if requested {
        let workspace = super::pipeline::write_root(&cwd.canonicalize()?)?;
        if let Some(dir) = configured {
            ensure!(
                super::pipeline::write_root(&dir)? == workspace,
                "--sandbox workspace-write conflicts with GAP_SHELL_WRITE_ROOT"
            );
        }
        workspace
    } else if let Some(dir) = configured {
        super::pipeline::write_root(&dir)?
    } else {
        return Ok(());
    };
    ensure!(
        Path::new("/usr/bin/bwrap").is_file(),
        "workspace-write requires /usr/bin/bwrap"
    );
    WORKSPACE
        .set(Workspace {
            #[cfg(target_os = "linux")]
            dir: fs::File::open(&path)?,
            path,
        })
        .map_err(|_| anyhow::anyhow!("workspace already initialized"))
}

pub fn root() -> Option<&'static Path> {
    WORKSPACE.get().map(|w| w.path.as_path())
}

pub fn check(path: &Path) -> Result<()> {
    if let Some(root) = root() {
        let key = super::edit::file_key(path);
        ensure!(
            key != root && key.starts_with(root),
            "workspace-write: outside write root: {}",
            path.display()
        );
        ensure!(
            !path.is_symlink(),
            "workspace-write: symlink target refused"
        );
    }
    Ok(())
}

/// Keep the parent open through publication, so swapping a checked directory
/// for a symlink cannot redirect a create, atomic rename or undo to a new parent.
pub struct Target {
    pub path: PathBuf,
    #[cfg(target_os = "linux")]
    _parent: Option<fs::File>,
}

pub fn target(path: &Path, create: bool) -> Result<Target> {
    check(path)?;
    #[cfg(target_os = "linux")]
    if let Some(workspace) = WORKSPACE.get() {
        use std::os::{fd::AsRawFd, unix::fs::OpenOptionsExt};
        let key = super::edit::file_key(path);
        let relative = key.strip_prefix(&workspace.path)?;
        let mut dir = workspace.dir.try_clone()?;
        for part in relative.parent().context("missing parent")?.components() {
            ensure!(
                matches!(part, std::path::Component::Normal(_)),
                "invalid workspace path"
            );
            let next = PathBuf::from(format!("/proc/self/fd/{}", dir.as_raw_fd())).join(part);
            if create
                && let Err(e) = fs::create_dir(&next)
                && e.kind() != std::io::ErrorKind::AlreadyExists
            {
                return Err(e.into());
            }
            dir = fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
                .open(next)?;
        }
        let path = PathBuf::from(format!("/proc/self/fd/{}", dir.as_raw_fd()))
            .join(relative.file_name().context("missing file name")?);
        return Ok(Target {
            path,
            _parent: Some(dir),
        });
    }
    if create && let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    Ok(Target {
        path: path.into(),
        #[cfg(target_os = "linux")]
        _parent: None,
    })
}
