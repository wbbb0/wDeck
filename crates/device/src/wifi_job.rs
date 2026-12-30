//! Capability handoff from a specific device menu to one terminal NM operation.
use super::*;

pub const SAVE: &str = "device.wifi.save";
pub const FORGET: &str = "device.wifi.delete";

// The request owns the submitted password only until it enters the helper's
// private pipe. No Clone, serialization, debug output or retry queue.
pub struct WifiJob {
    request: Value,
    adapter: Option<String>,
    original: Option<std::sync::Arc<Settings>>,
}

#[derive(Debug, Eq, PartialEq)]
pub enum WifiOutcome {
    Connected,
    Temporary,
    SaveFailed(DeviceError),
    SaveUnknown,
    ReconnectFailed,
    Deleted(String),
    DeleteUnknown,
    CleanupPending,
}

impl fmt::Display for WifiOutcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Connected => "已连接",
            Self::Temporary => "已连接，仅本次有效",
            Self::SaveFailed(reason) => return write!(f, "已连接，仅本次有效。保存失败，{reason}"),
            Self::SaveUnknown => "保存状态待确认，请刷新网络列表",
            Self::ReconnectFailed => "密码已保存，重新连接失败",
            Self::Deleted(_) => "已忘记网络",
            Self::DeleteUnknown => "删除状态待确认，已保留代理绑定，请重新检查已保存网络",
            Self::CleanupPending => "已忘记网络，请在网络代理的「关联网络」中核实并解除绑定",
        })
    }
}

impl Device {
    pub fn wifi_job(&mut self, revision: u64, key: &str, value: String) -> Result<WifiJob> {
        let menu = self.active.as_ref().ok_or(DeviceError::Changed)?;
        if !menu.page.accepts(revision, key, &value) {
            return Err(DeviceError::Changed);
        }
        let session = self.session.as_ref().ok_or(DeviceError::Inactive)?;
        let (mut request, adapter) = match menu.actions.get(key) {
            Some(Action::Join { point, profile }) => {
                let password = key == "device.wifi.password";
                if password && value.is_empty() {
                    return Err(DeviceError::Invalid);
                }
                let replace = profile.is_some() && password;
                let save = replace
                    || (profile.is_none()
                        && menu.page.field(SAVE).is_some_and(|field| {
                            matches!(field.control, Control::Toggle(true)) && !field.disabled
                        }));
                let mut args = json!({
                    "op":"wifi.connect","id":point.id,
                    "point":point,"profile":profile,"save":save,"replace_secret":replace
                });
                if password {
                    args["secret"] = Value::String(value);
                }
                let adapter = point.network.split_once(':').ok_or(DeviceError::Changed)?.0;
                (args, Some(adapter.to_owned()))
            }
            Some(Action::Backend {
                operation: "wifi.forget",
                id,
                args,
                ..
            }) if key == FORGET => {
                let mut args = args.clone();
                args["id"] = json!(id);
                args["op"] = json!("wifi.forget");
                (args, None)
            }
            _ => return Err(DeviceError::Changed),
        };
        request["session"] = json!(session);
        let original = self.parents.last().and_then(|menu| menu.proxy.clone());
        self.active = None;
        self.parents.clear();
        Ok(WifiJob {
            request,
            adapter,
            original,
        })
    }
}

impl WifiJob {
    pub fn submission(key: &str) -> bool {
        matches!(key, "device.wifi.connect" | "device.wifi.password" | FORGET)
            || key.starts_with("device.wifi.saved.")
    }

    /// Forget targets a configuration which can be active on multiple adapters.
    pub fn adapter(&self) -> Option<&str> {
        self.adapter.as_deref()
    }

    pub fn run(self, live: impl Fn() -> bool) -> Result<WifiOutcome> {
        if !live() {
            return Err(DeviceError::Cancelled);
        }
        let deleted = self
            .adapter
            .is_none()
            .then(|| self.request["id"].as_str().unwrap_or_default().to_owned());
        let saving = self.request["save"] == true;
        let proof = deleted.as_ref().map(|_| self.request["profile"].clone());
        let mut outcome = match command::wifi_job(self.request, live) {
            Ok(reply) => receipt(deleted.as_deref(), reply),
            Err(DeviceError::Timeout | DeviceError::Unavailable) if deleted.is_some() => {
                Ok(WifiOutcome::DeleteUnknown)
            }
            Err(DeviceError::Timeout | DeviceError::Unavailable) if saving => {
                Ok(WifiOutcome::SaveUnknown)
            }
            Err(error) => Err(error),
        }?;
        if outcome == WifiOutcome::DeleteUnknown {
            if let Ok(status) = command::backend(
                json!({"op":"wifi.forget_status","profile":proof}),
                Duration::from_secs(8),
            ) {
                outcome = receipt(deleted.as_deref(), status)?;
            }
        }
        if let WifiOutcome::Deleted(uuid) = &outcome {
            if !self
                .original
                .is_some_and(|settings| cleanup(&settings, uuid).is_ok())
            {
                return Ok(WifiOutcome::CleanupPending);
            }
        }
        Ok(outcome)
    }
}

fn cleanup(original: &Settings, uuid: &str) -> std::io::Result<()> {
    if original.saved_bindings().contains_key(uuid) {
        let mut next = original.clone();
        next.select_network(&NetworkKey::Saved(uuid.to_owned()), None)?;
        next.save_checked(original, None)?;
    }
    if Settings::load()?.saved_bindings().contains_key(uuid) {
        return Err(std::io::Error::other("网络代理绑定已变化"));
    }
    Ok(())
}

fn receipt(deleted: Option<&str>, reply: Value) -> Result<WifiOutcome> {
    let status = reply["status"].as_str();
    if let Some(uuid) = deleted {
        return Ok(
            if status == Some("deleted") && !uuid.is_empty() && reply["uuid"] == uuid {
                WifiOutcome::Deleted(uuid.into())
            } else {
                WifiOutcome::DeleteUnknown
            },
        );
    }
    Ok(match status {
        Some("connected" | "saved") => WifiOutcome::Connected,
        Some("temporary") => WifiOutcome::Temporary,
        Some("save_failed") => WifiOutcome::SaveFailed(DeviceError::from_backend(
            reply["reason"].as_str().unwrap_or_default(),
        )),
        Some("saved_reconnect_failed") => WifiOutcome::ReconnectFailed,
        Some("save_unknown") => WifiOutcome::SaveUnknown,
        _ => return Err(DeviceError::Unavailable),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn menu(security: &str, saved: bool, incomplete: bool) -> (Device, Page) {
        let mut device = Device::for_session("fixture").unwrap();
        let mut point = json!({
            "id":"/ap", "network":"dev:0123:sae", "name":"Lab", "bssid":"00",
            "owner":":1.2", "bus":"a", "proof":"original", "active":"",
            "security":security, "strength":75, "connected":false, "profiles":[],
            "profiles_incomplete":incomplete
        });
        let mut profiles = vec![];
        if saved {
            for id in ["a", "b"] {
                profiles.push(json!({
                    "id":id, "path":format!("/{id}"), "binding":id, "name":"Lab",
                    "ssid":"Lab","owner":":1.2","bus":"a","replace_secret":id=="b"
                }));
                point["profiles"].as_array_mut().unwrap().push(json!({
                    "profile":id,"active":false,
                    "target":{"id":format!("/ap/{id}"),"network":"dev:0123:sae","bssid":"11","bus":"a","owner":":1.2","proof":"p"}
                }));
            }
        }
        let list = device.publish(wireless::wifi_list(
            serde_json::from_value(json!({
                "enabled":true,"hardware":true,"profiles":profiles,"points":[point]
            }))
            .unwrap(),
            false,
        ));
        let menu = device
            .apply(list.revision, "device.wifi.network.dev:0123:sae", "")
            .unwrap();
        (device, menu)
    }

    #[test]
    fn new_joins_freeze_the_menu_choice_and_cannot_be_replayed() {
        for security in ["wpa-psk", "sae", "open", "owe"] {
            let protected = matches!(security, "wpa-psk" | "sae");
            let (key, value) = if protected {
                ("device.wifi.password", "sample-value")
            } else {
                ("device.wifi.connect", "")
            };
            for save in [true, false] {
                let (mut device, mut page) = menu(security, false, false);
                assert!(matches!(page.fields[0].control, Control::Toggle(true)));
                if !save {
                    let before = page.revision;
                    page = device.apply(before, SAVE, "false").unwrap();
                    assert!(matches!(
                        device.wifi_job(before, key, value.into()),
                        Err(DeviceError::Changed)
                    ));
                }
                let job = device.wifi_job(page.revision, key, value.into()).unwrap();
                assert_eq!(job.adapter(), Some("dev"));
                assert_eq!(job.request["save"], save);
                assert_eq!(job.request["replace_secret"], false);
                assert_eq!(job.request["point"]["proof"], "original");
                assert_eq!(job.request["point"]["bus"], "a");
                assert_eq!(job.request.get("secret").is_some(), protected);
                assert!(matches!(
                    device.wifi_job(page.revision, key, value.into()),
                    Err(DeviceError::Changed)
                ));
                assert_eq!(job.run(|| false), Err(DeviceError::Cancelled));
            }
        }
    }

    #[test]
    fn incomplete_or_saved_networks_never_implicitly_create_a_new_profile() {
        for saved in [true, false] {
            let (mut device, page) = menu("sae", saved, !saved);
            assert!(page.field(SAVE).is_none());
            let job = device
                .wifi_job(page.revision, "device.wifi.password", "sample-value".into())
                .unwrap();
            assert_eq!(job.request["save"], false);
            assert_eq!(job.request["replace_secret"], false);
            assert!(job.request["profile"].is_null());
        }
    }

    #[test]
    fn restore_default_on_reopen_and_require_explicit_password_update_and_target() {
        let (mut device, page) = menu("open", false, false);
        let disabled = device.apply(page.revision, SAVE, "false").unwrap();
        let back = device
            .apply(disabled.revision, "device.cancel", "")
            .unwrap();
        let page = device
            .apply(back.revision, "device.wifi.network.dev:0123:sae", "")
            .unwrap();
        assert!(matches!(page.fields[0].control, Control::Toggle(true)));

        let (mut device, page) = menu("sae", true, false);
        assert!(page.field("device.wifi.update.a").is_none());
        let confirm = device
            .apply(page.revision, "device.wifi.update.b", "")
            .unwrap();
        assert_eq!(confirm.style, Style::Confirm);
        assert!(confirm.field("device.wifi.password").is_none());
        let editor = device
            .apply(confirm.revision, "device.wifi.replace", "")
            .unwrap();
        let job = device
            .wifi_job(
                editor.revision,
                "device.wifi.password",
                "sample-value".into(),
            )
            .unwrap();
        assert_eq!(job.request["replace_secret"], true);
        assert_eq!(job.request["profile"]["id"], "b");
        assert_eq!(job.request["point"]["id"], "/ap/b");
        let (mut device, page) = menu("sae", true, false);
        let job = device
            .wifi_job(page.revision, "device.wifi.saved.a", String::new())
            .unwrap();
        assert_eq!(job.request["replace_secret"], false);
        assert_eq!(job.request["profile"]["id"], "a");
        assert!(job.request.get("secret").is_none());
    }

    #[test]
    fn forget_requires_a_positive_receipt_for_the_exact_profile() {
        let (mut device, page) = menu("sae", true, false);
        assert!(device
            .wifi_job(page.revision, FORGET, String::new())
            .is_err());
        let confirm = device
            .apply(page.revision, "device.wifi.forget.b", "")
            .unwrap();
        let job = device
            .wifi_job(confirm.revision, FORGET, String::new())
            .unwrap();
        assert!(job.adapter().is_none());
        assert_eq!(job.request["profile"]["id"], "b");
        assert_eq!(job.request["profile"]["binding"], "b");
        assert_eq!(job.request["profile"]["owner"], ":1.2");
        assert_eq!(job.request["was_active"], false);
        assert_eq!(job.request["point"]["id"], "/ap/b");
        for (status, id, expected) in [
            ("deleted", "a", WifiOutcome::Deleted("a".into())),
            ("unknown", "a", WifiOutcome::DeleteUnknown),
            ("deleted", "b", WifiOutcome::DeleteUnknown),
        ] {
            assert_eq!(
                receipt(Some("a"), json!({"status":status,"uuid":id})),
                Ok(expected)
            );
        }
    }

    #[test]
    fn forget_unlinks_only_the_expected_binding_and_refuses_concurrent_reassignment() {
        const CHILD: &str = "WDECK_TEST_FORGET_PROXY";
        if std::env::var_os(CHILD).is_none() {
            let temp = tempfile::tempdir().unwrap();
            let result = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "wifi_job::tests::forget_unlinks_only_the_expected_binding_and_refuses_concurrent_reassignment"])
                .env(CHILD, "1").env("HOME", temp.path())
                .env("XDG_CONFIG_HOME", temp.path().join("config"))
                .env("XDG_RUNTIME_DIR", temp.path()).output().unwrap();
            assert!(
                result.status.success()
                    && String::from_utf8_lossy(&result.stdout).contains("1 passed"),
                "{}",
                String::from_utf8_lossy(&result.stderr)
            );
            return;
        }
        let first = "da56e6f9-3097-4da2-92d7-238c93120a21";
        let second = "f0b2a900-38b5-4d17-a7cd-fce6cbe4c138";
        let mut settings = Settings::load().unwrap();
        let id = settings
            .put_profile(None, "Studio", "http://studio.test:8080")
            .unwrap();
        for uuid in [first, second] {
            settings
                .select_network(&NetworkKey::Saved(uuid.into()), Some(&id))
                .unwrap();
        }
        settings.save().unwrap();
        let original = Settings::load().unwrap();
        cleanup(&original, first).unwrap();
        let after = Settings::load().unwrap();
        assert_eq!(after.profiles(), original.profiles());
        assert_eq!(after.saved_bindings().get(second), Some(&id));
        assert!(!after.saved_bindings().contains_key(first));
        let mut concurrent = after.clone();
        let newer = concurrent
            .put_profile(None, "Other", "http://other.test:8080")
            .unwrap();
        concurrent
            .select_network(&NetworkKey::Saved(first.into()), Some(&newer))
            .unwrap();
        concurrent.save_checked(&after, None).unwrap();
        assert!(cleanup(&original, first).is_err());
        assert!(cleanup(&after, first).is_err());
        assert_eq!(
            Settings::load().unwrap().saved_bindings().get(first),
            Some(&newer)
        );
    }

    #[test]
    fn terminal_feedback_does_not_echo_untrusted_backend_text() {
        let error = receipt(
            None,
            json!({"status":"save_failed","reason":"private text"}),
        )
        .unwrap();
        assert_eq!(error, WifiOutcome::SaveFailed(DeviceError::Failed));
        assert!(!error.to_string().contains("private text"));
        assert_eq!(
            receipt(None, json!({"status":"saved_reconnect_failed"})),
            Ok(WifiOutcome::ReconnectFailed)
        );
        assert_eq!(
            receipt(None, json!({"pending":{}})),
            Err(DeviceError::Unavailable)
        );
    }
}
