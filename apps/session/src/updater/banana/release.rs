//! Eden's public Forgejo endpoint serves both artifacts directly. Generate the
//! HTTPS URLs locally, require exact matches, and never follow a redirect.
use super::{
    job::{self, Job, CHANGED, STORAGE},
    Result,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{fs::File, io::Write, process::Command};
use wdeck_proxy::Route;

const API: &str =
    "https://git.eden-emu.dev/api/v1/repos/endSly/BananaNative-AppImage/releases/latest";
const SOURCE: &str = "https://git.eden-emu.dev/endSly/BananaNative-AppImage/releases/download";
const NETWORK: &str = "无法从 Eden 下载，请检查网络和 wDeck 代理后重试";
const INVALID: &str = "社区发布信息不完整，未找到唯一的 ARM64 制品及校验文件";
const CHECKSUM: &str = "Banana 安装包完整性校验失败";
const MAX: u64 = 256 << 20;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) struct Release {
    pub tag: String,
    pub bytes: u64,
    pub digest: String,
    id: u64,
    published: i64,
    package: u64,
    checksum: u64,
}

#[derive(Deserialize)]
struct Asset {
    id: u64,
    name: String,
    browser_download_url: String,
    size: u64,
}

#[derive(Deserialize)]
struct Manifest {
    id: u64,
    tag_name: String,
    draft: bool,
    prerelease: bool,
    published_at: String,
    assets: Vec<Asset>,
}

fn valid_tag(tag: &str) -> bool {
    !tag.is_empty()
        && tag.len() <= 96
        && tag.as_bytes()[0].is_ascii_alphanumeric()
        && tag
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b))
}

fn asset_name(tag: &str) -> String {
    format!("BananaNative-{tag}-community-aarch64.AppImage")
}

fn url(tag: &str, name: &str) -> String {
    format!("{SOURCE}/{tag}/{name}")
}

impl Release {
    pub fn valid(&self) -> bool {
        valid_tag(&self.tag)
            && self.digest.len() == 64
            && self.digest.bytes().all(|c| c.is_ascii_hexdigit())
            && (1..=MAX).contains(&self.bytes)
            && self.id > 0
            && self.published > 0
            && self.package > 0
            && self.checksum > 0
            && self.package != self.checksum
    }

    pub fn newer(&self, current: Option<&Release>) -> Result<bool> {
        if !self.valid() {
            return Err(INVALID);
        }
        let Some(old) = current else {
            return Ok(true);
        };
        if self == old {
            return Ok(false);
        }
        if self.tag == old.tag || self.id == old.id {
            return Err("同一发布的制品发生变化，已停止自动替换");
        }
        if (self.published, self.id) < (old.published, old.id) {
            return Err("发布源返回了较旧的版本，已保留当前运行器");
        }
        Ok(true)
    }
}

pub(super) fn parse(raw: &[u8], proof: impl FnOnce(&str) -> Result<Vec<u8>>) -> Result<Release> {
    let info: Manifest = serde_json::from_slice(raw).map_err(|_| INVALID)?;
    let tag = &info.tag_name;
    if info.draft || info.prerelease || !valid_tag(tag) || info.assets.len() > 64 {
        return Err(INVALID);
    }
    let published = chrono::DateTime::parse_from_rfc3339(&info.published_at)
        .map_err(|_| INVALID)?
        .timestamp();
    let find = |name: &str, suffix: &str| {
        let mut assets = info.assets.iter().filter(|a| a.name.ends_with(suffix));
        let a = assets.next().ok_or(INVALID)?;
        if assets.next().is_some() || a.name != name || a.browser_download_url != url(tag, name) {
            return Err(INVALID);
        }
        Ok(a)
    };
    let name = asset_name(tag);
    let package = find(&name, "-aarch64.AppImage")?;
    let check = find(&format!("{name}.sha256"), "-aarch64.AppImage.sha256")?;
    if !(1..=MAX).contains(&package.size) || !(64..=1024).contains(&check.size) {
        return Err(INVALID);
    }
    let data = proof(&check.browser_download_url)?;
    if data.len() as u64 != check.size {
        return Err(CHECKSUM);
    }
    let text = std::str::from_utf8(&data).map_err(|_| CHECKSUM)?.trim_end();
    let (digest, file) = text.split_once("  ").ok_or(CHECKSUM)?;
    if file != name {
        return Err(CHECKSUM);
    }
    let release = Release {
        tag: tag.clone(),
        bytes: package.size,
        digest: digest.to_ascii_lowercase(),
        id: info.id,
        published,
        package: package.id,
        checksum: check.id,
    };
    if !release.valid() {
        return Err(INVALID);
    }
    Ok(release)
}

fn request(route: &Route, url: &str, max: u64, seconds: u64) -> Command {
    let mut cmd = Command::new("/usr/bin/curl");
    cmd.env_clear();
    route.apply(&mut cmd);
    cmd.args([
        "--disable",
        "--silent",
        "--globoff",
        "--proto",
        "=https",
        "--max-redirs",
        "0",
        "--connect-timeout",
        "12",
        "--speed-limit",
        "256",
        "--speed-time",
        "45",
        "--max-time",
        &seconds.to_string(),
        "--max-filesize",
        &max.to_string(),
        "--write-out",
        "%{http_code}",
        "--",
        url,
    ]);
    cmd
}

pub(super) fn latest(job: &Job, route: Option<&Route>) -> Result<Release> {
    if !std::path::Path::new("/usr/bin/curl").is_file() {
        return Err("系统缺少 curl，暂时无法检查运行器版本");
    }
    let get = |url: &str, limit: usize| {
        let mut cmd = request(&super::request_route(route)?, url, limit as u64, 30);
        let mut body = job.output(&mut cmd, 32, limit + 3, NETWORK)?;
        if !body.ends_with(b"200") {
            return Err(NETWORK);
        }
        body.truncate(body.len() - 3);
        Ok(body)
    };
    parse(&get(API, 256 * 1024)?, |url| get(url, 1024))
}

pub(super) fn download(
    job: &Job,
    route: Option<&Route>,
    expected: &Release,
    file: &mut File,
) -> Result<()> {
    if latest(job, route)? != *expected {
        return Err(CHANGED);
    }
    let url = url(&expected.tag, &asset_name(&expected.tag));
    let mut cmd = request(&super::request_route(route)?, &url, expected.bytes, 1200);
    let mut hash = Sha256::new();
    let mut status = Vec::new();
    let mut total = 0;
    let mut shown = 0;
    let progress = |done| crate::updater::Progress::measured("正在下载", done, expected.bytes);
    job.stage(progress(0));
    job.run(
        &mut cmd,
        1205,
        expected.bytes as usize + 3,
        NETWORK,
        |chunk| {
            let n = chunk.len().min((expected.bytes - total) as usize);
            file.write_all(&chunk[..n]).map_err(|_| STORAGE)?;
            hash.update(&chunk[..n]);
            status.extend_from_slice(&chunk[n..]);
            total += n as u64;
            let percent = total * 100 / expected.bytes;
            if percent != shown {
                job.progress(progress(total));
                shown = percent;
            }
            Ok(())
        },
    )?;
    if total != expected.bytes || status != b"200" {
        return Err(NETWORK);
    }
    if format!("{:x}", hash.finalize()) != expected.digest {
        return Err(CHECKSUM);
    }
    file.sync_all().map_err(|_| job::STORAGE)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    fn fixture() -> (serde_json::Value, Vec<u8>) {
        let tag = "20261226-test-master";
        let name = asset_name(tag);
        let hash = format!("{:064x}  {name}\n", 1).into_bytes();
        let check = format!("{name}.sha256");
        (
            json!({"id":78, "tag_name":tag,"published_at":"2026-12-26T16:41:35+08:00",
            "draft":false,"prerelease":false,"assets":[
            {"id":1,"name":name,"size":123456,"browser_download_url":url(tag,&name)},
            {"id":2,"name":check,"size":hash.len(),"browser_download_url":url(tag,&check)}]}),
            hash,
        )
    }
    #[test]
    fn rejects_redirected_ambiguous_or_invalid_metadata_before_any_download() {
        let (f, proof) = fixture();
        let decode =
            |value: &serde_json::Value| parse(value.to_string().as_bytes(), |_| Ok(proof.clone()));
        let r = decode(&f).unwrap();
        assert!(r.newer(None).unwrap());
        assert!(!r.newer(Some(&r)).unwrap());
        let mut changed = r.clone();
        changed.package += 20;
        assert!(changed.newer(Some(&r)).is_err());
        changed.id += 1;
        changed.published -= 1;
        changed.tag.push('a');
        assert!(changed.newer(Some(&r)).is_err());
        for pointer in [
            "/draft",
            "/prerelease",
            "/assets/0/browser_download_url",
            "/tag_name",
            "/assets/1/size",
        ] {
            let mut invalid = f.clone();
            *invalid.pointer_mut(pointer).unwrap() = match pointer {
                "/draft" | "/prerelease" => json!(true),
                "/assets/1/size" => json!(MAX),
                _ => json!("https://elsewhere.test/../x"),
            };
            assert!(parse(invalid.to_string().as_bytes(), |_| panic!(
                "should not request hash"
            ))
            .is_err());
        }
        let mut duplicate = f.clone();
        duplicate["assets"]
            .as_array_mut()
            .unwrap()
            .push(f["assets"][0].clone());
        assert_eq!(decode(&duplicate), Err(INVALID));
        assert!(parse(f.to_string().as_bytes(), |_| Ok(vec![b'a'; proof.len()])).is_err());
    }

    #[test]
    fn downloads_inherit_wdeck_proxy_and_no_ambient_route() {
        let route = Route::Http {
            endpoint: "http://127.0.0.1:1080".parse().unwrap(),
            no_proxy: "localhost".into(),
        };
        let cmd = request(&route, API, 1000, 5);
        assert!(cmd
            .get_envs()
            .any(|(k, v)| k == "https_proxy"
                && v.is_some_and(|s| s.to_string_lossy().contains("1080"))));
        assert!(!cmd
            .get_args()
            .any(|s| s.to_string_lossy().contains("1080") || s == "--location"));
        let cmd = request(&Route::default(), API, 1000, 5);
        assert!(!cmd
            .get_envs()
            .any(|(k, v)| k == "https_proxy" && v.is_some()));
    }
}
