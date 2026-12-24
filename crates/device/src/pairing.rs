use super::*;
use crate::command::PairProcess;

pub(super) struct Pairing {
    process: PairProcess,
    name: String,
    status: PairingStatus,
}

struct PairingStatus {
    request: u64,
    target: String,
    last_challenge: u64,
    stage: Stage,
}

#[derive(Clone, PartialEq, Eq)]
enum Stage {
    Working,
    Display(String),
    Confirm(String),
    Pin,
    Passkey,
}

impl PairingStatus {
    fn accept(&mut self, value: Value) -> Result<Option<()>> {
        // Dispatch errors can precede agent setup. This pipe is private to
        // the original child even when its agent never registered.
        if let Some(error) = value["error"].as_str() {
            return Err(DeviceError::from_backend(error));
        }
        if value["request"].as_u64() != Some(self.request)
            || value["target"].as_str() != Some(&self.target)
        {
            return Ok(None);
        }
        let code = || clean(value["code"].as_str().unwrap_or_default(), 16);
        let stage = match value["event"].as_str().unwrap_or_default() {
            "ok" => return Ok(Some(())),
            terminal @ ("rejected" | "timeout" | "changed" | "inactive") => {
                return Err(DeviceError::from_backend(terminal))
            }
            "working" => {
                self.stage = Stage::Working;
                return Ok(None);
            }
            "display" if matches!(self.stage, Stage::Working | Stage::Display(_)) => {
                self.stage = Stage::Display(code());
                return Ok(None);
            }
            "display" => return Ok(None),
            "confirm" => Stage::Confirm(code()),
            "pin" => Stage::Pin,
            "passkey" => Stage::Passkey,
            _ => return Err(DeviceError::Unavailable),
        };
        let challenge = value["challenge"]
            .as_u64()
            .ok_or(DeviceError::Unavailable)?;
        if challenge > self.last_challenge {
            self.last_challenge = challenge;
            self.stage = stage;
        }
        Ok(None)
    }

    fn answer(&self, action: &str, value: &str) -> Result<Value> {
        let allowed = match (&self.stage, action) {
            (Stage::Confirm(_), "confirm" | "reject") => true,
            (Stage::Passkey, "pin") => {
                (1..=6).contains(&value.len()) && value.bytes().all(|b| b.is_ascii_digit())
            }
            (Stage::Pin, "pin") => {
                (1..=16).contains(&value.len()) && value.bytes().all(|b| b.is_ascii_alphanumeric())
            }
            _ => false,
        };
        if !allowed {
            return Err(DeviceError::Invalid);
        }
        Ok(
            json!({"request":self.request, "target":self.target, "challenge":self.last_challenge,
                  "action":action, "value":value}),
        )
    }
}

impl Pairing {
    pub(super) fn start(
        request: u64,
        scope: PairingScope,
        target: String,
        name: String,
        mut args: Value,
    ) -> Result<Self> {
        args["request"] = json!(request);
        args["id"] = json!(target);
        let process = PairProcess::start(request, scope, args)?;
        Ok(Self {
            process,
            name,
            status: PairingStatus {
                request,
                target,
                last_challenge: 0,
                stage: Stage::Working,
            },
        })
    }

    pub(super) fn answer(&mut self, action: &str, value: &str) -> Result<()> {
        self.process.send(self.status.answer(action, value)?)?;
        self.status.stage = Stage::Working;
        Ok(())
    }

    pub(super) fn page(&self) -> DevicePage {
        let mut page = DevicePage::new(
            Page::new("device.bt.pairing", format!("配对 {}", self.name)).style(Style::Dialog),
        );
        match &self.status.stage {
            Stage::Confirm(code) => {
                page.page.note = if code.is_empty() {
                    "确认这是你正在配对的设备。".into()
                } else {
                    format!("检查两台设备显示的配对码是否一致。{code}")
                };
                page.add(
                    Field::new("device.bt.confirm", "确认配对").confirm(Emphasis::Primary),
                    Action::PairAnswer { action: "confirm" },
                );
                page.add(
                    Field::new("device.bt.reject", "拒绝配对").action(),
                    Action::PairAnswer { action: "reject" },
                );
            }
            Stage::Pin | Stage::Passkey => {
                let mut field = Field::new("device.bt.pin", "输入配对码").password();
                field.control = Control::Text {
                    secret: true,
                    limit: if self.status.stage == Stage::Pin {
                        16
                    } else {
                        6
                    },
                };
                page.add(field, Action::PairAnswer { action: "pin" });
            }
            Stage::Display(code) => page.page.note = format!("在蓝牙设备上输入 {code}。"),
            Stage::Working => page.page.note = "等待设备响应。".into(),
        }
        page.add(
            Field::new("device.bt.progress", "检查配对进度").action(),
            Action::PairProgress,
        );
        page.add(Field::new("device.cancel", "取消").cancel(), Action::Cancel);
        page
    }

    fn poll(&mut self) -> Result<Option<()>> {
        for _ in 0..64 {
            let Some(value) = self.process.event()? else {
                break;
            };
            if self.status.accept(value)?.is_some() {
                return Ok(Some(()));
            }
        }
        Ok(None)
    }
}

impl Device {
    pub fn is_pairing(&self) -> bool {
        self.pairing.is_some()
    }

    /// Poll only the active process. Duplicate progress and challenges keep
    /// the page revision, including a PIN editor that the user already opened.
    pub fn poll_pairing(&mut self) -> Option<Page> {
        if self.pairing_scope.revoked() {
            if self.pairing.take().is_some() {
                self.active = None;
            }
            return None;
        }
        let pairing = self.pairing.as_mut()?;
        let previous = (pairing.status.last_challenge, pairing.status.stage.clone());
        match pairing.poll() {
            Ok(None)
                if previous == (pairing.status.last_challenge, pairing.status.stage.clone()) =>
            {
                None
            }
            Ok(None) => {
                let page = pairing.page();
                Some(self.publish(page))
            }
            outcome => {
                self.pairing = None;
                let mut page = self.bluetooth_page();
                match outcome {
                    Ok(_) => page.page.note = "配对完成".into(),
                    Err(error) => page.page.error = error.to_string(),
                }
                Some(self.publish(page))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(kind: &str, target: &str, request: u64, challenge: u64, code: &str) -> Value {
        json!({
            "event":kind, "target":target, "request":request, "challenge":challenge, "code":code
        })
    }

    #[test]
    fn duplicate_progress_and_foreign_events_preserve_the_pin_page_revision() {
        let (send, events) = std::sync::mpsc::channel();
        let mut device = Device::new();
        let scope = device.pairing_scope.clone();
        let pairing = Pairing {
            process: PairProcess::fixture(scope.clone(), events),
            name: "Fixture".into(),
            status: PairingStatus {
                request: 1,
                target: "/test/device".into(),
                last_challenge: 0,
                stage: Stage::Working,
            },
        };
        let working = device.publish(pairing.page());
        device.pairing = Some(pairing);
        send.send(event("display", "/test/device", 1, 0, "123456"))
            .unwrap();
        let display = device.poll_pairing().unwrap();
        assert!(display.note.contains("123456") && display.revision > working.revision);
        send.send(event("display", "/test/device", 1, 0, "123456"))
            .unwrap();
        assert!(device.poll_pairing().is_none());
        send.send(event("pin", "/test/device", 1, 1, "")).unwrap();
        let pin = device.poll_pairing().unwrap();
        assert!(pin.accepts(pin.revision, "device.bt.pin", "0123"));
        for duplicate in [
            event("pin", "/test/device", 1, 1, ""),
            event("confirm", "/test/old", 1, 5, "123456"),
            event("confirm", "/test/device", 0, 5, "123456"),
            event("display", "/test/device", 1, 0, "678901"),
        ] {
            send.send(duplicate).unwrap();
        }
        assert!(device.poll_pairing().is_none());
        assert_eq!(
            device
                .apply(pin.revision, "device.bt.progress", "")
                .unwrap(),
            pin
        );
        scope.revoke();
        assert!(device.poll_pairing().is_none());
        assert!(!device.is_pairing());
        assert_eq!(
            device.apply(pin.revision, "device.bt.pin", "0123"),
            Err(DeviceError::Changed)
        );
    }

    #[test]
    fn answers_use_the_latest_challenge_and_expiry_retires_the_request() {
        let mut status = PairingStatus {
            request: 9,
            target: "/test/device".into(),
            last_challenge: 0,
            stage: Stage::Working,
        };
        status
            .accept(event("confirm", "/test/device", 9, 1, "000123"))
            .unwrap();
        assert_eq!(status.answer("reject", "").unwrap()["challenge"], 1);
        assert_eq!(
            status.answer("confirm", "").unwrap()["target"],
            "/test/device"
        );
        status
            .accept(event("passkey", "/test/device", 9, 2, ""))
            .unwrap();
        assert_eq!(status.answer("confirm", ""), Err(DeviceError::Invalid));
        assert_eq!(status.answer("pin", "Ａ12"), Err(DeviceError::Invalid));
        assert_eq!(status.answer("pin", "000042").unwrap()["challenge"], 2);
        assert_eq!(
            status.accept(event("timeout", "/test/device", 9, 0, "")),
            Err(DeviceError::Timeout)
        );
    }
}
