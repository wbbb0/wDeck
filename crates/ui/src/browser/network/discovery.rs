use super::*;

pub(super) enum AddPage {
    Choose,
    Discover {
        serial: Option<u64>,
        hosts: Vec<DiscoveredHost>,
    },
}

impl AddPage {
    pub(super) fn page(&self, pending: bool, failed: bool) -> Page {
        let mut page = match self {
            Self::Choose => {
                return Page::new("network-add", "添加连接")
                    .style(Style::Browser)
                    .fields([
                        action("discover", "发现局域网设备").note("查找已广播的 SMB 服务"),
                        action("manual", "手动输入").note("填写 SMB 服务器与共享路径"),
                    ]);
            }
            Self::Discover { hosts, .. } => {
                let mut page =
                    Page::new("network-discovery", "发现局域网设备").style(Style::Browser);
                page.note = if pending {
                    "正在查找 SMB 服务…"
                } else if failed {
                    ""
                } else if hosts.is_empty() {
                    "没有发现已广播的 SMB 服务，可以手动输入地址"
                } else {
                    "选择设备后填写共享路径"
                }
                .into();
                for (index, host) in hosts.iter().enumerate() {
                    page.push(
                        action(&format!("discovered.{index}"), &host.host)
                            .value(host.port.to_string())
                            .note(format!("SMB  ·  {}", host.interface)),
                    );
                }
                page
            }
        };
        if !pending {
            page.push(action("discover", "重新发现"));
        }
        page.push(action("manual", "手动输入"));
        page
    }
}

impl Network {
    pub(super) fn add(&mut self, c: &mut Context) {
        self.reset(c);
        self.active = true;
        self.add = Some(AddPage::Choose);
    }

    pub(super) fn add_action(&mut self, c: &mut Context, key: &str) {
        match key {
            "discover" => {
                self.end_discovery(c);
                let serial = self.query(c, NetworkQuery::Discover, None);
                self.add = Some(AddPage::Discover {
                    serial: Some(serial),
                    hosts: Vec::new(),
                });
            }
            "manual" => self.add_editor(c, Editor::new(ConnectionInfo::default(), false)),
            _ => {
                let Some(AddPage::Discover { hosts, .. }) = self.add.as_ref() else {
                    return;
                };
                let Some(host) = key
                    .strip_prefix("discovered.")
                    .and_then(|n| n.parse::<usize>().ok())
                    .and_then(|i| hosts.get(i))
                else {
                    return;
                };
                match Editor::discovered(host) {
                    Ok(editor) => self.add_editor(c, editor),
                    Err(error) => self.error = error.into(),
                }
            }
        }
    }

    fn add_editor(&mut self, c: &mut Context, editor: Editor) {
        self.end_discovery(c);
        self.cancel(c);
        self.add = Some(AddPage::Choose);
        self.edit = Some(editor);
        self.error.clear();
    }

    pub(super) fn discovery_result(
        &mut self,
        serial: u64,
        result: &Result<Vec<DiscoveredHost>, NetworkError>,
    ) -> bool {
        let Some(AddPage::Discover { hosts, .. }) = self.add.as_mut() else {
            return false;
        };
        if !self.pending.as_ref().is_some_and(|(pending, query)| {
            *pending == serial && matches!(query, NetworkQuery::Discover)
        }) {
            return false;
        }
        self.pending = None;
        match result {
            Ok(items) => hosts.clone_from(items),
            Err(error) => self.error = error.message().into(),
        }
        true
    }

    pub(super) fn reset_discovery(&mut self, c: &mut Context) -> bool {
        let Some(AddPage::Discover { serial, hosts }) = self.add.as_mut() else {
            return false;
        };
        *serial = None;
        hosts.clear();
        self.cancel(c);
        self.error = "网络已更改，请重新发现或手动输入地址".into();
        true
    }

    pub(super) fn end_discovery(&mut self, c: &mut Context) {
        if let Some(AddPage::Discover { serial, hosts }) = self.add.as_mut() {
            hosts.clear();
            if let Some(serial) = serial.take() {
                self.cancel(c);
                send(c, NetworkCommand::EndDiscovery(serial));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discovery_is_opt_in_and_late_results_do_not_repopulate_a_page() {
        let mut network = Network {
            add: Some(AddPage::Choose),
            ..Default::default()
        };
        let found = Ok(vec![DiscoveredHost {
            host: "nas.local".into(),
            port: 1445,
            interface: "wlan0".into(),
            protocol: DiscoveryProtocol::Smb,
        }]);
        assert!(!network.discovery_result(1, &found));
        assert!(network.pending.is_none());
        network.add = Some(AddPage::Discover {
            serial: Some(2),
            hosts: Vec::new(),
        });
        network.pending = Some((2, NetworkQuery::Discover));
        assert!(!network.discovery_result(1, &found));
        let page = network.add.as_ref().unwrap().page(true, false);
        assert_eq!(page.fields[0].key, "manual");
        assert!(network.discovery_result(2, &found));
        let page = network.add.as_ref().unwrap().page(false, false);
        assert_eq!(page.fields[0].label, "nas.local");
        assert_eq!(page.fields[0].value, "1445");
        assert_eq!(page.fields[0].detail, "SMB  ·  wlan0");
        assert!(!network.discovery_result(2, &found));
    }
}
