//! Interactive, disposable receiver for tests/firefox/probe.py.
use super::*;
use crate::downloads::firefox::model::Action;
use std::path::Path;

fn publish(dir: &Path, name: &str, data: Value) -> Result<()> {
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    serde_json::to_writer(&mut file, &data)?;
    file.persist(dir.join(name))?;
    Ok(())
}

#[test]
#[ignore = "requires the isolated Firefox response-header experiment"]
fn firefox_headers_owner() -> Result<()> {
    let dir = std::env::var("WDECK_FIREFOX_PROBE")?;
    let dir = Path::new(&dir);
    ensure!(dir.is_absolute() && dir.canonicalize()? == dir && std::env::temp_dir() == dir);
    ensure!(
        fs::read_dir("/sys/class/net")?.all(|e| e.is_ok_and(|v| v.file_name() == "lo"))
            || fs::read_to_string("/proc/net/dev")?
                .lines()
                .skip(2)
                .all(|s| s.trim().starts_with("lo:"))
    );
    connection_actor(|core| {
        let input: Value = serde_json::from_slice(&fs::read(dir.join("input.json"))?)?;
        let mut rules = Vec::new();
        for name in input["rules"].as_array().context("rules")? {
            let url = url::Url::parse(name.as_str().context("url")?)?;
            ensure!(
                url.scheme() == "http" && url.host_str() == Some("127.0.0.1") && rules.len() < 12
            );
            rules.push(json!({"id":Uuid::new_v4(),"url":url.as_str(),"origin":url.origin().ascii_serialization(),"enabled":true}));
        }
        setup(core, &json!({"enabled":true,"mode":2,"rules":rules}))?;
        let home = &core.paths.home;
        ensure!(home.starts_with(dir) && home.join("wdeck-downloads.sock").exists());
        publish(
            dir,
            "ready.json",
            json!({"home":home, "runtime":home, "out": home}),
        )?;
        let cmd = dir.join("cmd.json");
        let deadline = Instant::now() + Duration::from_secs(600);
        let (mut legacy, mut delay, mut last) = (false, false, 0);
        while Instant::now() < deadline {
            core.probe_pump(&mut legacy, &mut delay)?;
            core.poll_firefox()?;
            pump_download(core)?;
            if cmd.exists() {
                let msg: Value = serde_json::from_slice(&fs::read(&cmd)?)?;
                fs::remove_file(&cmd)?;
                let seq = msg["seq"].as_u64().context("seq")?;
                ensure!(seq > last);
                last = seq;
                let op = msg["op"].as_str().context("op")?;
                match op {
                    "legacy" => legacy = true,
                    "delay" => delay = true,
                    "disconnect" => core.probe_disconnect(),
                    "ask" => core.browser_action(DOWNLOADS, Action::AskLocation(true))?,
                    "background" => {
                        core.go("home")?;
                        present_actor(core, Role::Home)?;
                    }
                    "foreground" => {
                        core.downloads.closing = false;
                        core.open(Role::Home, Route::Downloads)?;
                        present_actor(core, DOWNLOADS)?;
                        if core.browser_downloads.status().ask_location {
                            core.browser_action(DOWNLOADS, Action::AskLocation(false))?;
                        }
                    }
                    "close" => {
                        core.freeze_downloads().map_err(anyhow::Error::msg)?;
                        core.pause_for_exit();
                    }
                    "status" | "stop" => {}
                    _ => anyhow::bail!("unsupported fixture command"),
                }
                core.poll_firefox()?;
                let (held, ready) = core.probe_capture_status();
                let pending: i64 = core.db.query_row(
                    "SELECT count(*) FROM firefox_handoffs WHERE result='pending'",
                    [],
                    |r| r.get(0),
                )?;
                let tasks = &core.downloads.tasks;
                publish(
                    dir,
                    "reply.json",
                    json!({"seq":seq,"held":held,"ready":ready,"pending":pending,
                  "tasks":tasks.len(),"completed":tasks.iter().filter(|t|t.done()).count(),
                  "paused":tasks.iter().filter(|t|!t.done()&&!t.live()).count()}),
                )?;
                if op == "stop" {
                    return Ok(());
                }
            }
            thread::sleep(Duration::from_millis(4));
        }
        anyhow::bail!("browser probe timeout")
    })
}
