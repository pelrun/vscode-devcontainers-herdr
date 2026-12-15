use std::path::{Path, PathBuf};
use std::process::Command;

pub fn normalize_wsl_path(path: &str) -> String {
    normalize_wsl_path_for_distro(path, std::env::var("WSL_DISTRO_NAME").ok().as_deref())
}

fn normalize_wsl_path_for_distro(path: &str, current_distro: Option<&str>) -> String {
    let normalized = path.replace('\\', "/");
    let rest = ["//wsl.localhost/", "//wsl$/"].iter().find_map(|prefix| {
        normalized
            .get(..prefix.len())
            .filter(|head| head.eq_ignore_ascii_case(prefix))
            .map(|_| &normalized[prefix.len()..])
    });
    if let Some(rest) = rest {
        if let Some((distro, path)) = rest.split_once('/') {
            if current_distro.is_some_and(|current| current.eq_ignore_ascii_case(distro)) {
                return format!("/{path}");
            }
        }
    }
    normalized
}

/// One devcontainer-labelled container as reported by `docker ps -a`.
#[derive(Debug, Clone, PartialEq)]
pub struct Container {
    pub id: String,
    pub state: String,
    pub local_folder: String,
    pub config_file: String,
    pub name: String,
}

impl Container {
    pub fn is_running(&self) -> bool {
        self.state.eq_ignore_ascii_case("running")
    }
}

/// Pick the container labelled for `root`. Compose projects put several
/// containers on one local_folder; prefer a running one so callers don't flap
/// between it and a stopped sidecar.
pub fn best_match<'a>(containers: &'a [Container], root: &Path) -> Option<&'a Container> {
    containers
        .iter()
        .find(|c| Path::new(&normalize_wsl_path(&c.local_folder)) == root && c.is_running())
        .or_else(|| {
            containers
                .iter()
                .find(|c| Path::new(&normalize_wsl_path(&c.local_folder)) == root)
        })
}

/// The container whose labelled folder is the *deepest ancestor* of `cwd` —
/// the folder itself counting as an ancestor, and a running container
/// preferred over a stopped one at the same folder (`best_match` semantics).
pub fn container_ancestor<'a>(containers: &'a [Container], cwd: &Path) -> Option<&'a Container> {
    let deepest = containers
        .iter()
        .map(|c| PathBuf::from(normalize_wsl_path(&c.local_folder)))
        .filter(|folder| cwd.starts_with(folder))
        .max_by_key(|folder| folder.components().count())?;
    best_match(containers, &deepest)
}

/// One mount of a container, as reported by `docker inspect`. Named volumes
/// carry the volume name in `source`, so they never collide with a filesystem
/// path at the lookups below.
#[derive(Debug, Clone, PartialEq)]
pub struct Mount {
    pub source: String,
    pub destination: String,
}

/// The container's mounts, or why the probe failed.
pub fn mounts(id: &str) -> Result<Vec<Mount>, String> {
    let output = Command::new("docker")
        .args(["inspect", id, "--format", "{{json .Mounts}}"])
        .output()
        .map_err(|e| format!("failed to run docker: {e}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("docker inspect failed: {}", stderr.trim()));
    }
    Ok(parse_mounts(&String::from_utf8_lossy(&output.stdout)))
}

/// Parse `{{json .Mounts}}` output. Docker capitalises the field names in this
/// JSON; anything without both is skipped, and a body that isn't an array at
/// all yields an empty vec — callers treat "no mounts found" as "no mapping",
/// never as an error.
pub fn parse_mounts(json: &str) -> Vec<Mount> {
    let value: serde_json::Value = serde_json::from_str(json).unwrap_or(serde_json::Value::Null);
    value
        .as_array()
        .map(|entries| {
            entries
                .iter()
                .filter_map(|entry| {
                    let source = entry.get("Source")?.as_str()?.to_string();
                    let destination = entry.get("Destination")?.as_str()?.to_string();
                    if source.is_empty() || destination.is_empty() {
                        return None;
                    }
                    Some(Mount {
                        source,
                        destination,
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Where the host path `root` is mounted inside the container — the bind mount
/// whose source is that exact path. This is the devcontainer workspace mount
/// for the common case: the label `devcontainer.local_folder` and the mount
/// source are both the folder the container was created for.
pub fn dest_for_source<'a>(mounts: &'a [Mount], root: &Path) -> Option<&'a str> {
    let root = normalize_wsl_path(&root.to_string_lossy());
    mounts
        .iter()
        .find(|m| normalize_wsl_path(&m.source) == root)
        .map(|m| m.destination.as_str())
}

// Tab-separated on purpose: with `{{json .}}` docker flattens Labels into one
// comma-joined string that cannot be split safely when values contain commas.
const FORMAT: &str = "{{.ID}}\t{{.State}}\t{{.Label \"devcontainer.local_folder\"}}\t{{.Label \"devcontainer.config_file\"}}\t{{.Names}}";

/// List all devcontainer-labelled containers (any state).
/// Err = the probe itself failed (docker missing, daemon down) — distinct from Ok(vec![]).
pub fn list() -> Result<Vec<Container>, String> {
    let output = Command::new("docker")
        .args([
            "ps",
            "-a",
            "--filter",
            "label=devcontainer.local_folder",
            "--format",
            FORMAT,
        ])
        .output()
        .map_err(|e| format!("failed to run docker: {e}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("docker ps failed: {}", stderr.trim()));
    }
    Ok(parse(&String::from_utf8_lossy(&output.stdout)))
}

/// Parse the tab-separated `docker ps` output. Malformed lines are skipped.
pub fn parse(output: &str) -> Vec<Container> {
    output
        .lines()
        .filter_map(|line| {
            let mut parts = line.split('\t');
            let id = parts.next()?.trim();
            let state = parts.next()?.trim();
            let local_folder = parts.next()?.trim();
            let config_file = parts.next()?.trim();
            let name = parts.next().unwrap_or("").trim();
            if id.is_empty() || state.is_empty() || local_folder.is_empty() {
                return None;
            }
            Some(Container {
                id: id.to_string(),
                state: state.to_string(),
                local_folder: local_folder.to_string(),
                config_file: config_file.to_string(),
                name: name.to_string(),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_running_and_exited() {
        let out = "aaa\trunning\t/Users/x/proj\t/Users/x/proj/.devcontainer/devcontainer.json\tvibrant_cat\n\
                   bbb\texited\t/Users/x/other\t/Users/x/other/.devcontainer/devcontainer.json\tsad_dog\n";
        let cs = parse(out);
        assert_eq!(cs.len(), 2);
        assert!(cs[0].is_running());
        assert!(!cs[1].is_running());
        assert_eq!(cs[1].local_folder, "/Users/x/other");
    }

    #[test]
    fn compose_project_shares_local_folder() {
        let out = "aaa\trunning\t/Users/x/api\t/Users/x/api/.devcontainer/devcontainer.json\tapi-devcontainer-1\n\
                   bbb\trunning\t/Users/x/api\t/Users/x/api/.devcontainer/devcontainer.json\tapi-db-1\n";
        let cs = parse(out);
        assert_eq!(cs.len(), 2);
        assert_eq!(cs[0].local_folder, cs[1].local_folder);
    }

    #[test]
    fn skips_blank_and_malformed_lines() {
        let out = "\naaa\trunning\n\
                   bbb\trunning\t/Users/x/proj\t\tname-only-no-config\n";
        let cs = parse(out);
        assert_eq!(cs.len(), 1);
        assert_eq!(cs[0].config_file, "");
        assert_eq!(cs[0].name, "name-only-no-config");
    }

    #[test]
    fn empty_output_is_empty_vec() {
        assert!(parse("").is_empty());
    }

    fn container(state: &str, folder: &str, name: &str) -> Container {
        Container {
            id: format!("id-{name}"),
            state: state.into(),
            local_folder: folder.into(),
            config_file: format!("{folder}/.devcontainer/devcontainer.json"),
            name: name.into(),
        }
    }

    #[test]
    fn prefers_running_container_in_compose_project() {
        let cs = vec![
            container("exited", "/p/api", "api-db-1"),
            container("running", "/p/api", "api-devcontainer-1"),
        ];
        let m = best_match(&cs, Path::new("/p/api")).unwrap();
        assert_eq!(m.name, "api-devcontainer-1");
    }

    #[test]
    fn prefers_first_running_container_in_docker_order() {
        let cs = vec![
            container("running", "/p/api", "newest-devcontainer"),
            container("running", "/p/api", "older-sidecar"),
        ];
        assert_eq!(
            best_match(&cs, Path::new("/p/api")).unwrap().name,
            "newest-devcontainer"
        );
    }

    #[test]
    fn falls_back_to_stopped_container() {
        let cs = vec![container("exited", "/p/api", "api-db-1")];
        let m = best_match(&cs, Path::new("/p/api")).unwrap();
        assert_eq!(m.name, "api-db-1");
        assert!(!m.is_running());
    }

    #[test]
    fn no_match_for_other_project() {
        let cs = vec![container("running", "/p/api", "api-1")];
        assert!(best_match(&cs, Path::new("/p/web")).is_none());
    }

    #[test]
    fn ancestor_matches_the_folder_itself_and_deeper() {
        let cs = vec![container("running", "/p/repo", "repo-1")];
        assert_eq!(
            container_ancestor(&cs, Path::new("/p/repo")).map(|c| c.name.as_str()),
            Some("repo-1")
        );
        // The worktree case: any depth below the labelled folder.
        assert_eq!(
            container_ancestor(&cs, Path::new("/p/repo/worktree/src")).map(|c| c.name.as_str()),
            Some("repo-1")
        );
    }

    #[test]
    fn ancestor_ignores_unrelated_and_partial_prefixes() {
        let cs = vec![container("running", "/p/repo", "repo-1")];
        assert!(container_ancestor(&cs, Path::new("/p/repo-other")).is_none());
        assert!(container_ancestor(&cs, Path::new("/q/repo/worktree")).is_none());
    }

    #[test]
    fn ancestor_prefers_the_deepest_labelled_folder() {
        let cs = vec![
            container("running", "/p/repo", "repo-1"),
            container("running", "/p/repo/worktree", "worktree-1"),
        ];
        // A worktree with a container of its own beats the enclosing root.
        assert_eq!(
            container_ancestor(&cs, Path::new("/p/repo/worktree/src")).map(|c| c.name.as_str()),
            Some("worktree-1")
        );
        assert_eq!(
            container_ancestor(&cs, Path::new("/p/repo/other")).map(|c| c.name.as_str()),
            Some("repo-1")
        );
    }

    #[test]
    fn ancestor_prefers_running_at_the_same_folder() {
        let cs = vec![
            container("exited", "/p/repo", "old-1"),
            container("running", "/p/repo", "new-1"),
        ];
        assert_eq!(
            container_ancestor(&cs, Path::new("/p/repo/wt")).map(|c| c.name.as_str()),
            Some("new-1")
        );
    }

    #[test]
    fn parses_mounts_and_skips_incomplete_entries() {
        let json = r#"[
            {"Type":"bind","Source":"/h/repo","Destination":"/workspaces/repo","Mode":"","RW":true},
            {"Type":"volume","Source":"registry_vol","Destination":"/registry","Mode":"z","RW":true},
            {"Type":"bind","Destination":"/no-source"},
            {"Type":"bind","Source":"/no-destination"}
        ]"#;
        assert_eq!(
            parse_mounts(json),
            vec![
                Mount {
                    source: "/h/repo".into(),
                    destination: "/workspaces/repo".into()
                },
                Mount {
                    source: "registry_vol".into(),
                    destination: "/registry".into()
                },
            ]
        );
    }

    #[test]
    fn parses_nothing_from_garbage_mounts() {
        assert!(parse_mounts("").is_empty());
        assert!(parse_mounts("not json").is_empty());
        assert!(parse_mounts("{}").is_empty());
    }

    #[test]
    fn dest_for_source_finds_the_workspace_mount_and_skips_volumes() {
        let mounts = parse_mounts(
            r#"[
            {"Type":"volume","Source":"vol","Destination":"/v"},
            {"Type":"bind","Source":"/h/repo","Destination":"/workspaces/repo"},
            {"Type":"bind","Source":"/h/repo/.devcontainer/pi","Destination":"/home/vscode/.pi"}
        ]"#,
        );
        assert_eq!(
            dest_for_source(&mounts, Path::new("/h/repo")),
            Some("/workspaces/repo")
        );
        // Exact path match: a mount of a subdirectory isn't the root's mount.
        assert_eq!(dest_for_source(&mounts, Path::new("/h/repo/pi")), None);
        assert_eq!(dest_for_source(&mounts, Path::new("/h/other")), None);
    }

    #[test]
    fn normalizes_wsl_unc_path_for_current_distro() {
        assert_eq!(
            normalize_wsl_path_for_distro(r#"\\WSL.LocalHost\ubuntu\home\me\repo"#, Some("Ubuntu")),
            "/home/me/repo"
        );
    }

    #[test]
    fn leaves_foreign_wsl_distro_path_unmatched() {
        assert_eq!(
            normalize_wsl_path_for_distro(r#"\\wsl.localhost\Debian\home\me\repo"#, Some("Ubuntu")),
            "//wsl.localhost/Debian/home/me/repo"
        );
    }

    #[test]
    fn leaves_posix_path_unchanged() {
        assert_eq!(
            normalize_wsl_path_for_distro("/home/me/repo", Some("Ubuntu")),
            "/home/me/repo"
        );
    }
}
