//! Explicit maintenance for registrations made on kernels affected by
//! c2a74ed0494c. Never infer a historical device from a mismatching fsid.
use super::*;
use rusqlite::OpenFlags;
use sha2::{Digest, Sha256};
use std::{io::Read, os::unix::fs::MetadataExt};
use wdeck_storage::{
    fs::{BtrfsVolume, Dir},
    RootIdentity,
};

#[cfg(test)]
mod tests;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    filesystem: Uuid,
    subvolume: Uuid,
    tree: u64,
    devices: Vec<(u32, u32)>,
    approval: Option<String>,
}

#[derive(Serialize)]
struct Receipt {
    checked: usize,
    changes: usize,
    approval: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    backup: Option<(String, String)>,
}

pub(crate) fn run(apply: bool) -> Result<()> {
    ensure!(!crate::enabled("WDECK_TRIAL"), "试用会话不能修复正式库");
    let mut input = Vec::new();
    std::io::stdin().lock().take(4097).read_to_end(&mut input)?;
    ensure!(input.len() <= 4096, "卷核实范围过大");
    let request: Request = serde_json::from_slice(&input)?;
    ensure!(
        (1..=16).contains(&request.devices.len()),
        "请指定已核实的历史设备号"
    );
    let home = PathBuf::from(std::env::var_os("HOME").context("HOME required")?).canonicalize()?;
    let data = data_home(&home).join("wdeck");
    let anchor = Dir::open(&data)?;
    anchor.check_private()?;
    let path = data.join("library.sqlite");
    let metadata = path.symlink_metadata()?;
    ensure!(
        metadata.is_file() && metadata.nlink() == 1 && metadata.uid() == unsafe { libc::geteuid() },
        "数据库路径不安全"
    );
    let _lock = if apply {
        let runtime =
            PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR").context("XDG_RUNTIME_DIR required")?)
                .join("wdeck");
        Dir::open(&runtime)?.check_private()?;
        Some(core_lock(&runtime)?)
    } else {
        None
    };
    let flags = if apply {
        OpenFlags::SQLITE_OPEN_READ_WRITE
    } else {
        OpenFlags::SQLITE_OPEN_READ_ONLY
    };
    let db = Connection::open_with_flags(&path, flags | OpenFlags::SQLITE_OPEN_NOFOLLOW)?;
    db.execute_batch("PRAGMA trusted_schema=OFF; PRAGMA synchronous=FULL;")?;
    let volume = BtrfsVolume {
        filesystem: request.filesystem,
        subvolume: request.subvolume,
        tree: request.tree,
    };
    let receipt = reconcile(&db, apply, &request, &|root, old| {
        Ok(volume.recover_origin(root, &anchor, old, &request.devices)?)
    })?;
    println!("{}", serde_json::to_string(&receipt)?);
    Ok(())
}

type Capture<'a> = dyn Fn(&Path, &RootIdentity) -> Result<RootIdentity> + 'a;

fn reconcile(
    db: &Connection,
    apply: bool,
    request: &Request,
    capture: &Capture<'_>,
) -> Result<Receipt> {
    let tx = Transaction::new_unchecked(
        db,
        if apply {
            TransactionBehavior::Immediate
        } else {
            TransactionBehavior::Deferred
        },
    )?;
    let version = migration::check_schema(&tx)?;
    ensure!(version == migration::VERSION, "请先完成数据库升级");
    let pending: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM storage_operation_intents)
         OR EXISTS(SELECT 1 FROM storage_jobs WHERE state NOT IN ('\"published\"','\"cancelled\"'))
         OR EXISTS(SELECT 1 FROM workflow_tasks)
         OR EXISTS(SELECT 1 FROM library_transfers WHERE NOT settled)
         OR EXISTS(SELECT 1 FROM file_actions WHERE NOT settled)
         OR EXISTS(SELECT 1 FROM library_uninstalls WHERE NOT committed)",
        [],
        |row| row.get(0),
    )?;
    let media = tx.table_exists(None, "media_batches")?
        && tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM media_batches WHERE NOT settled)",
            [],
            |r| r.get::<_, bool>(0),
        )?;
    ensure!(!pending && !media, "请先完成或核实未结束的文件操作");
    let mut digest = Sha256::new();
    digest.update(serde_json::to_vec(&(
        request.filesystem,
        request.subvolume,
        request.tree,
        &request.devices,
    ))?);
    let mut updates = Vec::new();
    let mut checked = 0;
    for before in list(&tx)?
        .into_iter()
        .filter(|record| record.steam.is_none())
    {
        checked += 1;
        let after = verify(&before.install, capture)
            .with_context(|| format!("无法核实第 {checked} 项的卷、子卷、目录或启动文件"))?;
        let directory = directory_registration(
            &tx,
            after.id,
            before.install.origin.as_ref().context("缺少目录凭据")?,
        )?;
        if after != before.install {
            check_publication(&tx, &before.install, directory)
                .with_context(|| format!("第 {checked} 项的原发布证明不匹配"))?;
            digest.update(serde_json::to_vec(&(
                after.id,
                after.position_version,
                &after.root,
                &after.entry,
                &after.runner,
                &before.install.origin,
                &after.origin,
                &before.install.managed,
                &after.managed,
                directory,
            ))?);
            updates.push((before, after, directory));
        }
    }
    let mut receipt = Receipt {
        checked,
        changes: updates.len(),
        approval: format!("{:x}", digest.finalize()),
        backup: None,
    };
    if apply && !updates.is_empty() {
        ensure!(
            request.approval.as_ref() == Some(&receipt.approval),
            "核实范围已变化，请重新检查"
        );
        let path = Path::new(db.path().context("需要文件数据库")?);
        receipt.backup = Some(migration::backup(path, version)?);
        for (record, next, directory) in &updates {
            let id = record.id();
            // Keep every unrelated field (including unknown JSON fields)
            // and the original immutable storage job unchanged.
            let fresh: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM fresh_managed_imports WHERE id=?1)",
                [&id],
                |row| row.get(0),
            )?;
            let changed = tx.execute(
                "UPDATE library SET record=CASE WHEN ?3 IS NULL
                 THEN json_set(record,'$.install.origin',json(?2))
                 ELSE json_set(record,'$.install.origin',json(?2),'$.install.managed.origin',json(?3))
                 END WHERE id=?1 AND steam IS NULL",
                params![
                    id,
                    serde_json::to_string(&next.origin)?,
                    next.managed.as_ref()
                        .map(|m| serde_json::to_string(&m.origin))
                        .transpose()?
                ],
            )?;
            ensure!(changed == 1, "安装记录已变化");
            if *directory {
                remember_directory(&tx, next)?;
            }
            if fresh {
                tx.execute("INSERT INTO fresh_managed_imports(id) VALUES(?1)", [&id])?;
            }
            ensure!(
                get(&tx, &id)?.is_some_and(|r| r.install == *next)
                    && directory_registration(
                        &tx,
                        next.id,
                        next.origin.as_ref().context("缺少目录凭据")?
                    )? == *directory,
                "目录权限已变化"
            );
        }
        for (before, after, _) in &updates {
            ensure!(verify(&before.install, capture)? == *after, "目录复核失败");
        }
    }
    tx.commit()?;
    Ok(receipt)
}

fn verify(install: &Installation, capture: &Capture<'_>) -> Result<Installation> {
    ensure!(install.runner != Runner::Steam, "非法安装来源");
    let old = install.origin.as_ref().context("缺少原始目录身份")?;
    let mut next = install.clone();
    let origin = capture(&install.root, old)?;
    wdeck_storage::open_installed_entry(
        &install.root,
        &origin,
        &install.root.join(install.relative_entry()?),
    )?;
    if let Some(managed) = next.managed.as_mut() {
        ensure!(
            install.managed_location() && old.same_volume(&managed.origin),
            "托管范围不一致"
        );
        managed.origin = capture(&managed.root, &managed.origin)?;
    }
    next.origin = Some(origin);
    Ok(next)
}

fn check_publication(db: &Connection, install: &Installation, directory: bool) -> Result<()> {
    let (published, target, file_only): (String, Option<String>, bool) = db.query_row(
        "SELECT json_extract(published,'$.origin'),target_root,
         json_extract(plan,'$.mode')='reference' AND json_extract(prepared,'$.source.directory')=0 FROM storage_jobs
         WHERE id=?1 AND state=?2 AND json_extract(published,'$.job_id')=?1 AND prepared IS NOT NULL",
        params![
            install.id.to_string(),
            serde_json::to_string(&wdeck_storage::JobState::Published)?
        ],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    ensure!(file_only != directory, "原登记范围不一致");
    ensure!(
        install.origin.as_ref() == Some(&serde_json::from_str(&published)?),
        "原游戏目录未核实"
    );
    if let Some(managed) = &install.managed {
        ensure!(
            directory
                && target
                    .as_deref()
                    .map(serde_json::from_str::<RootIdentity>)
                    .transpose()?
                    .as_ref()
                    == Some(&managed.origin),
            "未核实托管目录"
        );
    }
    Ok(())
}
