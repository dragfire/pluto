use std::path::PathBuf;
use anyhow::Result;

pub struct ExecutionContext {
    pub workspace_root: PathBuf,
}

impl ExecutionContext {
    pub fn new(workspace_root: PathBuf) -> Self {
        // Canonicalize eagerly so the root itself is a clean absolute path.
        // If the path doesn't exist yet, fall back to the original.
        let workspace_root = std::fs::canonicalize(&workspace_root)
            .unwrap_or(workspace_root);
        Self { workspace_root }
    }

    pub fn resolve_sandboxed(&self, raw: &str) -> Result<PathBuf> {
        let raw_path = PathBuf::from(raw);

        // Build the candidate: absolute as-is, relative joined to workspace.
        let candidate = if raw_path.is_absolute() {
            raw_path
        } else {
            self.workspace_root.join(raw_path)
        };

        // Canonicalize to resolve `..`, `.`, and symlinks.
        // If the file doesn't exist yet (e.g. write_file target),
        // canonicalize the parent directory and re-append the file name.
        let canonical = match std::fs::canonicalize(&candidate) {
            Ok(p) => p,
            Err(_) => {
                // File/dir may not exist yet — canonicalize what we can.
                let parent = candidate
                    .parent()
                    .filter(|p| !p.as_os_str().is_empty())
                    .ok_or_else(|| {
                        anyhow::anyhow!(
                            "Permission denied: '{}' has no parent directory",
                            candidate.display()
                        )
                    })?;
                let canonical_parent = std::fs::canonicalize(parent).unwrap_or_else(|_| parent.to_path_buf());
                
                if canonical_parent.components().any(|c| matches!(c, std::path::Component::ParentDir | std::path::Component::CurDir)) {
                    anyhow::bail!(
                        "Permission denied: '{}' contains unresolved relative components",
                        candidate.display()
                    );
                }

                canonical_parent.join(
                    candidate
                        .file_name()
                        .ok_or_else(|| {
                            anyhow::anyhow!(
                                "Permission denied: '{}' has no file name component",
                                candidate.display()
                            )
                        })?,
                )
            }
        };

        // Final check: the canonical path must be inside the workspace root.
        if !canonical.starts_with(&self.workspace_root) {
            anyhow::bail!(
                "Permission denied: '{}' resolves to '{}' which is outside the workspace root '{}'",
                raw,
                canonical.display(),
                self.workspace_root.display()
            );
        }

        Ok(canonical)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::{self, File};
    use tempfile::TempDir;
    #[cfg(unix)]
    use std::os::unix::fs::symlink;

    fn setup_sandbox() -> (TempDir, ExecutionContext) {
        let temp_dir = TempDir::new().unwrap();
        let ctx = ExecutionContext::new(temp_dir.path().to_path_buf());
        (temp_dir, ctx)
    }

    #[test]
    fn test_normal_relative_path() {
        let (dir, ctx) = setup_sandbox();
        let file_path = dir.path().join("test.txt");
        File::create(&file_path).unwrap();

        let resolved = ctx.resolve_sandboxed("test.txt").unwrap();
        assert_eq!(resolved, fs::canonicalize(file_path).unwrap());
    }

    #[test]
    fn test_absolute_path_inside() {
        let (dir, ctx) = setup_sandbox();
        let file_path = dir.path().join("test.txt");
        File::create(&file_path).unwrap();

        let resolved = ctx.resolve_sandboxed(file_path.to_str().unwrap()).unwrap();
        assert_eq!(resolved, fs::canonicalize(file_path).unwrap());
    }

    #[test]
    fn test_absolute_path_outside() {
        let (_dir, ctx) = setup_sandbox();
        let res = ctx.resolve_sandboxed("/etc/passwd");
        assert!(res.is_err());
    }

    #[test]
    fn test_llm_relative_slash_hallucination_fails_securely() {
        let (dir, ctx) = setup_sandbox();
        let file_path = dir.path().join("test.txt");
        File::create(&file_path).unwrap();

        let res = ctx.resolve_sandboxed("/test.txt");
        assert!(res.is_err());
    }

    #[test]
    fn test_llm_absolute_slash_hallucination_non_existent() {
        let (_dir, ctx) = setup_sandbox();
        let res = ctx.resolve_sandboxed("/non_existent_file.txt");
        assert!(res.is_err());
    }

    #[test]
    fn test_path_traversal_safe() {
        let (dir, ctx) = setup_sandbox();
        let sub_dir = dir.path().join("subdir");
        fs::create_dir(&sub_dir).unwrap();
        let file_path = dir.path().join("test.txt");
        File::create(&file_path).unwrap();

        let resolved = ctx.resolve_sandboxed("subdir/../test.txt").unwrap();
        assert_eq!(resolved, fs::canonicalize(file_path).unwrap());
    }

    #[test]
    fn test_path_traversal_escape() {
        let (dir, ctx) = setup_sandbox();
        let sub_dir = dir.path().join("subdir");
        fs::create_dir(&sub_dir).unwrap();

        let res = ctx.resolve_sandboxed("subdir/../../../etc/passwd");
        assert!(res.is_err());
    }

    #[test]
    #[cfg(unix)]
    fn test_symlink_escape() {
        let (dir, ctx) = setup_sandbox();
        let link_path = dir.path().join("evil_link");
        symlink("/etc/passwd", &link_path).unwrap();

        let res = ctx.resolve_sandboxed("evil_link");
        assert!(res.is_err());
    }

    #[test]
    fn test_uncreated_file_fallback() {
        let (dir, ctx) = setup_sandbox();
        let sub_dir = dir.path().join("subdir");
        fs::create_dir(&sub_dir).unwrap();

        let resolved = ctx.resolve_sandboxed("subdir/new_file.txt").unwrap();
        let expected = fs::canonicalize(&sub_dir).unwrap().join("new_file.txt");
        assert_eq!(resolved, expected);
    }

    #[test]
    fn test_uncreated_file_with_traversal_escape() {
        let (dir, ctx) = setup_sandbox();
        let sub_dir = dir.path().join("subdir");
        fs::create_dir(&sub_dir).unwrap();

        let res = ctx.resolve_sandboxed("subdir/../../../new_file.txt");
        assert!(res.is_err());
    }
}
