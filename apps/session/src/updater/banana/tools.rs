//! Tool availability is separate from pack compatibility. Let this release's
//! own resolver verify the Python environment, .NET, shader chain and helpers.
use super::{
    install::{Build, Selection},
    job::{self, Job, STORAGE},
    Result,
};
use std::{fs, path::Path};
use wdeck_launcher::banana;

pub(super) const MISSING: &str =
    "着色器工具不可用，请检查 Python 3、spirv-val、nice 和 ionice 后重新准备";

pub(super) fn ready(job: &Job, data: &Path, selection: &Selection) -> bool {
    selection.active.as_ref().is_some_and(|build| {
        let dir = build.root(data);
        check(job, &dir.join("app"), &dir.join("tools"), build)
    })
}

pub(super) fn check(job: &Job, app: &Path, tools: &Path, build: &Build) -> bool {
    let Some(&id) = build.hosts.iter().find(|id| build.supports(**id)) else {
        return false;
    };
    if app.canonicalize().as_deref().ok() != Some(app)
        || tools.canonicalize().as_deref().ok() != Some(tools)
        || !tools.join("venv").is_dir()
    {
        return false;
    }
    let mut cmd = banana::check_tools(app, tools, id);
    job.output(&mut cmd, 5, 4096, MISSING).is_ok_and(|output| {
        output
            .split(|&b| b == b'\n')
            .any(|line| line.starts_with(b"src\t/"))
    })
}

/// Keep the previous release independent: no writable shared paths or hard
/// links. If the copy is too large or fails, require an explicit Prepare.
pub(super) fn inherit(job: &Job, old: &Path, next: &Path, build: &Build) -> Result<()> {
    let app = next.join("app");
    let tools = next.join("tools");
    if !check(job, &app, old, build) || job::space(next, 2 << 30).is_err() {
        return job.check();
    }
    job.progress("正在复用兼容的着色器工具");
    let mut cmd = banana::offline();
    banana::guard_stage(&mut cmd, next);
    cmd.arg("--ro-bind")
        .arg(old)
        .arg("/old")
        .arg("--bind")
        .arg(&tools)
        .arg("/new")
        .args([
            "--",
            "/bin/sh",
            "-ec",
            r#"
            test "$(du -sx --apparent-size --block-size=1 /old | cut -f1)" -le 1610612736
            cp -ax --reflink=auto --no-preserve=ownership /old/. /new/"#,
        ]);
    if job.output(&mut cmd, 120, 4096, STORAGE).is_err() || !check(job, &app, &tools, build) {
        job.check()?;
        fs::remove_dir_all(&tools).map_err(|_| STORAGE)?;
        job::private(next, "tools")?;
    }
    Ok(())
}
