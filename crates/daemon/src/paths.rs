use anyhow::{Context, Result};
use neals_common::{ensure_dir, runtime_dir, ServiceDecl, ServiceKind};
use std::path::{Path, PathBuf};

pub fn project_runtime_dir(project: &str) -> Result<PathBuf> {
    Ok(runtime_dir()?.join(project))
}

pub fn ensure_neals_symlinks(
    project_dir: &Path,
    project: &str,
    services: &[ServiceDecl],
) -> Result<()> {
    let runtime_proj = project_runtime_dir(project)?;
    ensure_dir(&runtime_proj)?;

    let unix_sockets: Vec<_> = services
        .iter()
        .filter_map(|s| match &s.kind {
            ServiceKind::Unix { socket_file } => Some(socket_file.as_str()),
            ServiceKind::Tcp { .. } => None,
        })
        .collect();

    if unix_sockets.is_empty() {
        return Ok(());
    }

    let neals_dir = project_dir.join(".neals");
    ensure_dir(&neals_dir)?;

    for socket_file in unix_sockets {
        let target = runtime_proj.join(socket_file);
        let link = neals_dir.join(socket_file);
        if link.exists() || link.symlink_metadata().is_ok() {
            std::fs::remove_file(&link)
                .with_context(|| format!("failed to remove {}", link.display()))?;
        }
        std::os::unix::fs::symlink(&target, &link).with_context(|| {
            format!(
                "failed to symlink {} -> {}",
                link.display(),
                target.display()
            )
        })?;
    }
    Ok(())
}

pub fn cleanup_neals_dir(project_dir: &Path) -> Result<()> {
    let neals_dir = project_dir.join(".neals");
    if neals_dir.is_dir() {
        std::fs::remove_dir_all(&neals_dir)
            .with_context(|| format!("failed to remove {}", neals_dir.display()))?;
    }
    Ok(())
}
