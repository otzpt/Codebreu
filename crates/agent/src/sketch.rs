//! The write limit of a `sketch_only` profile, such as the built-in Check.
//!
//! Such a profile tests things before it answers, without changing the project:
//! it may only write inside `.sketch/` in the project root. Terminal commands are
//! held to it by the OS sandbox and the file tools by [`ensure_inside`], so
//! a tool that does neither must not be added to [`allowed_in_sketch_only`].

use crate::{
    AgentTool, DiagnosticsTool, EditFileTool, FindPathTool, GrepTool, ListDirectoryTool,
    ReadFileTool, TerminalTool, WriteFileTool,
};
use anyhow::{Context as _, Result, anyhow, ensure};
use fs::Fs;
use gpui::{App, AsyncApp, Entity};
use project::{Project, Worktree};
use std::path::{Path, PathBuf};
use util::rel_path::RelPath;

pub(crate) const SKETCH_FOLDER: &str = ".sketch";

/// Whether a `sketch_only` profile may use this tool, whatever its settings say.
pub(crate) fn allowed_in_sketch_only(tool_name: &str) -> bool {
    [
        DiagnosticsTool::NAME,
        EditFileTool::NAME,
        FindPathTool::NAME,
        GrepTool::NAME,
        ListDirectoryTool::NAME,
        ReadFileTool::NAME,
        TerminalTool::NAME,
        WriteFileTool::NAME,
    ]
    .contains(&tool_name)
}

/// Creates `.sketch/` in the worktree if needed and returns its real path.
///
/// The folder ignores itself in Git, so the project's own `.gitignore` is not
/// touched.
pub(crate) async fn prepare_sketch_folder(
    project: &Entity<Project>,
    worktree: &Entity<Worktree>,
    cx: &mut AsyncApp,
) -> Result<PathBuf> {
    let (is_local, fs, root) = cx.update(|cx| {
        let project = project.read(cx);
        (
            project.is_local(),
            project.fs().clone(),
            worktree.read(cx).abs_path(),
        )
    });
    ensure!(is_local, "this mode only works in local projects");

    let folder = RelPath::from_unix_str(SKETCH_FOLDER)?;
    let folder_path = root.join(SKETCH_FOLDER);
    if !fs.is_dir(&folder_path).await {
        worktree
            .update(cx, |worktree, cx| {
                worktree.create_entry(folder.into_arc(), true, None, cx)
            })
            .await?;
    }
    let sketch = fs.canonicalize(&root).await?.join(SKETCH_FOLDER);
    ensure!(
        fs.canonicalize(&folder_path).await? == sketch,
        "`{SKETCH_FOLDER}` is a link to another folder"
    );

    let ignore_path = folder_path.join(".gitignore");
    if !fs.is_file(&ignore_path).await {
        ensure_inside(fs.as_ref(), &sketch, &ignore_path).await?;
        worktree
            .update(cx, |worktree, cx| {
                let path = folder.join(RelPath::from_unix_str(".gitignore")?);
                anyhow::Ok(worktree.create_entry(path.into(), false, Some(b"*\n".to_vec()), cx))
            })?
            .await?;
    }
    Ok(sketch)
}

/// Fails unless `path`, as given by the model, names a file inside `.sketch/`.
/// Creates the folder first, because the file tools need it to exist.
///
/// Returns the real path of the folder, and the path to use for the file. That one
/// is absolute if the model left out the root name, as in `.sketch/a.c`, because
/// the file tools ask the user about a new file they cannot place in the project.
pub(crate) async fn prepare_sketch_path(
    project: &Entity<Project>,
    path: &Path,
    cx: &mut AsyncApp,
) -> Result<(PathBuf, PathBuf)> {
    let (worktree, path) = cx.update(|cx| find_in_sketch(project, path, cx))?;
    let sketch = prepare_sketch_folder(project, &worktree, cx).await?;
    Ok((sketch, path))
}

fn find_in_sketch(
    project: &Entity<Project>,
    path: &Path,
    cx: &App,
) -> Result<(Entity<Worktree>, PathBuf)> {
    let project = project.read(cx);
    // Without the root name, as in `.sketch/a.c`, the path only has one meaning
    // when one folder is open.
    if path.starts_with(SKETCH_FOLDER) {
        let mut worktrees = project.visible_worktrees(cx);
        let worktree = worktrees.next().context("no project folder is open")?;
        ensure!(
            worktrees.next().is_none(),
            "several project folders are open. Start the path with the name of one of them."
        );
        let path = worktree.read(cx).abs_path().join(path);
        return Ok((worktree, path));
    }
    let project_path = project
        .find_project_path(path, cx)
        .ok_or_else(outside_sketch)?;
    ensure!(
        project_path
            .path
            .starts_with(RelPath::from_unix_str(SKETCH_FOLDER)?),
        outside_sketch()
    );
    let worktree = project
        .worktree_for_id(project_path.worktree_id, cx)
        .ok_or_else(outside_sketch)?;
    Ok((worktree, path.to_path_buf()))
}

/// Fails unless writing to `path` stays inside `sketch`, which must be a real path.
///
/// SIMPLIFICATION: checks before the write, so a program left running by an earlier
/// command could still swap a folder for a link in between. Closing that needs the
/// file tools to write relative to an open folder handle.
pub(crate) async fn ensure_inside(fs: &dyn Fs, sketch: &Path, path: &Path) -> Result<()> {
    let parent = path.parent().context("path has no parent folder")?;
    let parent = fs.canonicalize(parent).await?;
    // Writing through a link would reach its target, even one that does not exist yet.
    ensure!(
        parent.starts_with(sketch) && fs.read_link(path).await.is_err(),
        outside_sketch()
    );
    Ok(())
}

fn outside_sketch() -> anyhow::Error {
    anyhow!(
        "This mode can only write inside `{SKETCH_FOLDER}/` in the project root. \
         Put test files there, or explain the change to the user instead of making it."
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use fs::RealFs;
    use gpui::TestAppContext;

    #[cfg(unix)]
    #[gpui::test]
    async fn test_ensure_inside_follows_links(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let fs = RealFs::new(None, cx.executor());
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let sketch = root.join(SKETCH_FOLDER);
        std::fs::create_dir_all(sketch.join("sub")).unwrap();
        std::fs::create_dir(root.join("src")).unwrap();
        std::fs::write(root.join("src/main.c"), "").unwrap();
        std::fs::write(sketch.join("old.c"), "").unwrap();
        let link = |target: &str, name: &str| {
            std::os::unix::fs::symlink(root.join(target), sketch.join(name)).unwrap()
        };
        link("src", "folder_link");
        link("src/main.c", "file_link.c");
        link("src/missing.c", "dangling_link.c");

        for allowed in ["new.c", "old.c", "sub/new.c", "sub/../new.c"] {
            let result = ensure_inside(fs.as_ref(), &sketch, &sketch.join(allowed)).await;
            assert!(result.is_ok(), "{allowed}: {result:?}");
        }
        for refused in [
            "../src/main.c",
            "../new.c",
            "folder_link/main.c",
            "folder_link/new.c",
            "file_link.c",
            "dangling_link.c",
            "sub/../../new.c",
        ] {
            let result = ensure_inside(fs.as_ref(), &sketch, &sketch.join(refused)).await;
            assert!(result.is_err(), "{refused} was allowed");
        }
        // A sibling whose name only starts the same is not inside.
        std::fs::create_dir(root.join(".sketch2")).unwrap();
        let sibling = root.join(".sketch2/new.c");
        assert!(ensure_inside(fs.as_ref(), &sketch, &sibling).await.is_err());
    }
}
