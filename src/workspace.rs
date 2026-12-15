//! Which devcontainer a pane belongs to, and where its command should run.
//!
//! Docker is the source of truth for membership: the container whose
//! `devcontainer.local_folder` label is an ancestor of the pane's cwd, deepest
//! match winning (`docker::container_ancestor`). What's left is turning the
//! pane's cwd into a path inside that container, which the workspace bind
//! mount supplies: the mount whose source is the labelled folder is where the
//! root lives in the container, and the worktree sits under it at the same
//! relative path as on the host.
//!
//! `HERDR_HOST_WORKSPACE` keeps its existing role for dogfooding — this binary
//! running *inside* its own devcontainer against the host daemon — where the
//! cwd is a container path and the label a host path, and the mapping has to
//! run the other way: `HERDR_HOST_WORKSPACE` names the host root, the
//! container's own mounts say where that lives here, and a cwd outside that
//! mount is declined rather than hijacked.

use std::path::{Path, PathBuf};

use crate::docker::{self, Container};

/// Where, inside the container, `exec`'s command should run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CwdTarget {
    /// The pane's cwd *is* the workspace folder — run at the CLI's default.
    Root,
    /// An absolute container-side path to cd into (the workspace mount mapped
    /// the pane's cwd).
    Absolute(PathBuf),
    /// A path relative to the container's workspace folder. Fallback for when
    /// the mount lookup found nothing but the cwd still sits under the
    /// labelled folder on the host: the devcontainer CLI execs at the
    /// workspace folder, so a relative cd lands on the same subdir whenever
    /// workspaceFolder is the mount — the default, and the custom norm.
    Relative(PathBuf),
}

/// One pane's place in docker.
#[derive(Debug)]
pub struct Resolved<'a> {
    /// The devcontainer that will run the pane's command.
    pub container: &'a Container,
    /// Host-side project root: the `devcontainer.local_folder` that matched.
    pub root: PathBuf,
    /// The path handed to `devcontainer exec --workspace-folder`. On a real
    /// host that's `root` itself; in the dogfood container the CLI runs inside
    /// and needs a path it can actually read, so the container-side mount is
    /// used instead, falling back to config discovery's root.
    pub cli_root: PathBuf,
    pub target: CwdTarget,
}

/// Resolve `cwd` against `containers`. `config_root` is discovery's answer —
/// the nearest ancestor carrying devcontainer config — used only to keep the
/// dogfood fallback working when the mount lookup can't.
pub fn resolve<'a>(
    cwd: &Path,
    containers: &'a [Container],
    config_root: Option<&Path>,
) -> Option<Resolved<'a>> {
    ancestor_target(cwd, containers).or_else(|| host_workspace_target(cwd, containers, config_root))
}

/// Host path space: the pane's cwd lives under the labelled folder — the
/// folder itself, a worktree under it, or any deeper subdirectory.
fn ancestor_target<'a>(cwd: &Path, containers: &'a [Container]) -> Option<Resolved<'a>> {
    let container = docker::container_ancestor(containers, cwd)?;
    let root = PathBuf::from(docker::normalize_wsl_path(&container.local_folder));
    // `container_ancestor` matched with this very normalization, so the strip
    // below always succeeds; the catch-all only guards a wrap-around race.
    let target = match cwd.strip_prefix(&root) {
        Ok(rel) if !rel.as_os_str().is_empty() => {
            let dest = docker::mounts(&container.id)
                .ok()
                .and_then(|mounts| docker::dest_for_source(&mounts, &root).map(str::to_string));
            subdir_target(rel, dest.as_deref())
        }
        _ => CwdTarget::Root,
    };
    Some(Resolved {
        container,
        cli_root: root.clone(),
        root,
        target,
    })
}

/// The container-side path for a cwd sitting `rel` under the labelled folder:
/// through the workspace mount when one can be found, relative to the CLI's
/// exec cwd otherwise.
fn subdir_target(rel: &Path, dest: Option<&str>) -> CwdTarget {
    match dest {
        Some(dest) => CwdTarget::Absolute(Path::new(dest).join(rel)),
        None => CwdTarget::Relative(rel.to_path_buf()),
    }
}

/// Container path space (dogfood): the cwd can't match any label directly, so
/// `HERDR_HOST_WORKSPACE` names the host root, and that container's own mounts
/// say where it lives *here*.
fn host_workspace_target<'a>(
    cwd: &Path,
    containers: &'a [Container],
    config_root: Option<&Path>,
) -> Option<Resolved<'a>> {
    let host = PathBuf::from(std::env::var_os("HERDR_HOST_WORKSPACE")?);
    if !host.is_absolute() {
        return None;
    }
    let container = docker::best_match(containers, &host)?;
    let root = PathBuf::from(docker::normalize_wsl_path(&container.local_folder));
    let mounts = docker::mounts(&container.id).ok();
    let dest = mounts
        .as_ref()
        .and_then(|ms| docker::dest_for_source(ms, &root))
        .map(PathBuf::from);
    let target = host_target_with(cwd, dest.as_deref())?;
    let cli_root = dest
        .or_else(|| config_root.map(Path::to_path_buf))
        .unwrap_or_else(|| root.clone());
    Some(Resolved {
        container,
        root,
        cli_root,
        target,
    })
}

/// Pure core of the dogfood branch. `dest` is the container-side home of the
/// host workspace (`None` when the mount lookup found nothing — keep the
/// pre-worktree behavior rather than guess). `None` here means the cwd isn't
/// this container's workspace after all: decline instead of hijacking the
/// pane, so `exec` fails the same way it would without the variable set.
fn host_target_with(cwd: &Path, dest: Option<&Path>) -> Option<CwdTarget> {
    match dest {
        Some(dest) => match cwd.strip_prefix(dest) {
            // Deep inside the mount: the same path exists in this container,
            // because the whole workspace was mounted — run right there.
            Ok(rel) if !rel.as_os_str().is_empty() => Some(CwdTarget::Absolute(cwd.to_path_buf())),
            Ok(_) => Some(CwdTarget::Root),
            Err(_) => None,
        },
        None => Some(CwdTarget::Root),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subdir_target_goes_through_the_workspace_mount_when_mapped() {
        assert_eq!(
            subdir_target(Path::new("worktree"), Some("/workspaces/repo")),
            CwdTarget::Absolute(PathBuf::from("/workspaces/repo/worktree"))
        ); // Multi-level cwd under the root keeps every component.
        assert_eq!(
            subdir_target(Path::new("worktree/src/deep"), Some("/workspaces/repo")),
            CwdTarget::Absolute(PathBuf::from("/workspaces/repo/worktree/src/deep"))
        );
    }

    #[test]
    fn subdir_target_falls_back_to_relative_when_the_mount_is_unknown() {
        assert_eq!(
            subdir_target(Path::new("worktree"), None),
            CwdTarget::Relative(PathBuf::from("worktree"))
        );
    }

    #[test]
    fn host_target_runs_in_the_panes_cwd_inside_the_mount() {
        // Dogfood worktree: the container path of the pane's cwd exists here.
        assert_eq!(
            host_target_with(
                Path::new("/workspaces/repo/worktree"),
                Some(Path::new("/workspaces/repo"))
            ),
            Some(CwdTarget::Absolute(PathBuf::from(
                "/workspaces/repo/worktree"
            )))
        );
    }

    #[test]
    fn host_target_at_the_mount_root_needs_no_cd() {
        assert_eq!(
            host_target_with(
                Path::new("/workspaces/repo"),
                Some(Path::new("/workspaces/repo"))
            ),
            Some(CwdTarget::Root)
        );
    }

    #[test]
    fn host_target_declines_a_cwd_outside_the_workspace_mount() {
        // Another project's pane in the same dogfood container must not be
        // hijacked into this repo's container.
        assert_eq!(
            host_target_with(
                Path::new("/workspaces/other"),
                Some(Path::new("/workspaces/repo"))
            ),
            None
        );
    }

    #[test]
    fn host_target_keeps_the_workspace_root_when_unmapped() {
        assert_eq!(
            host_target_with(Path::new("/workspaces/repo"), None),
            Some(CwdTarget::Root)
        );
    }

    #[test]
    fn resolve_reports_the_enclosing_container_for_a_worktree_pane() {
        // The ancestor branch answers before the HERDR_HOST_WORKSPACE fallback
        // is ever consulted, so this needs no env setup. The mount lookup
        // fails for a nonexistent container id, exercising the Relative
        // fallback deterministically (docker missing or daemon down errors the
        // same way).
        let cs = vec![Container {
            id: "id-not-a-real-container".to_string(),
            state: "running".to_string(),
            local_folder: "/h/repo".to_string(),
            config_file: String::new(),
            name: "repo-1".to_string(),
        }];
        let resolved = resolve(Path::new("/h/repo/worktree"), &cs, None).unwrap();
        assert_eq!(resolved.container.name, "repo-1");
        assert_eq!(resolved.root, Path::new("/h/repo"));
        assert_eq!(resolved.cli_root, Path::new("/h/repo"));
        assert_eq!(
            resolved.target,
            CwdTarget::Relative(PathBuf::from("worktree"))
        );
    }

    #[test]
    fn resolve_at_the_workspace_folder_itself_needs_no_mount_lookup() {
        let cs = vec![Container {
            id: "id-also-not-real".to_string(),
            state: "running".to_string(),
            local_folder: "/h/repo".to_string(),
            config_file: String::new(),
            name: "repo-1".to_string(),
        }];
        let resolved = resolve(Path::new("/h/repo"), &cs, None).unwrap();
        assert_eq!(resolved.target, CwdTarget::Root);
    }
}
