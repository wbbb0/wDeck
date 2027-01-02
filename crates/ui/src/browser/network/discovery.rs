use super::*;

#[derive(Default)]
pub(super) struct AddPage {
    serial: Option<u64>,
    hosts: Vec<DiscoveredHost>,
}

impl AddPage {
    pub(super) fn page(&self, pending: bool, failed: bool) -> Page {
        let mut page = Page::new("network-discovery", "添加网络连接").style(Style::Browser);
        page.push(action("manual", "手动添加 SMB").child());
        page.note = if pending {
            "正在查找局域网共享…"
        } else if failed {
            ""
        } else if self.hosts.is_empty() {
            "未发现 SMB 服务，可手动添加连接"
        } else {
            "选择服务器"
        }
        .into();
        for (index, host) in self.hosts.iter().enumerate() {
            let address = if host.port == 445 {
                host.host.clone()
            } else {
                format!("{}:{}", host.host, host.port)
            };
            let (title, detail) = if host.name.is_empty() {
                (address.as_str(), host.details.clone())
            } else if host.details.is_empty() {
                (host.name.as_str(), address.clone())
            } else {
                (
                    host.name.as_str(),
                    format!("{address}  ·  {}", host.details),
                )
            };
            page.push(
                action(&format!("discovered.{index}"), title)
                    .child()
                    .note(detail),
            );
        }
        page.push(action("webdav", "添加 WebDAV").child());
        page.push(action("ftps", "添加 FTP(S)").child());
        page
    }
}

impl Network {
    pub(super) fn add(&mut self, c: &mut Context) {
        self.reset(c);
        self.active = true;
        self.discover(c);
    }

    pub(super) fn discover(&mut self, c: &mut Context) {
        self.end_discovery(c);
        let serial = self.query(c, NetworkQuery::Discover, None);
        self.add = Some(AddPage {
            serial: Some(serial),
            hosts: Vec::new(),
        });
    }

    pub(super) fn add_action(&mut self, c: &mut Context, key: &str) {
        match key {
            "manual" => self.add_editor(c, Editor::new(ConnectionInfo::default(), false)),
            "webdav" | "ftps" => {
                let mut info = ConnectionInfo::default();
                info.endpoint.protocol = if key == "webdav" {
                    NetworkProtocol::WebDav
                } else {
                    NetworkProtocol::Ftps
                };
                self.add_editor(c, Editor::new(info, false));
            }
            _ => {
                let Some(AddPage { hosts, .. }) = self.add.as_ref() else {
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
        self.edit = Some(editor);
        self.error.clear();
    }

    pub(super) fn discovery_result(
        &mut self,
        serial: u64,
        result: &Result<Vec<DiscoveredHost>, NetworkError>,
    ) -> bool {
        if !matches!(self.pending_query(serial), Some(NetworkQuery::Discover)) {
            return false;
        }
        let Some(AddPage { hosts, .. }) = self.add.as_mut() else {
            return false;
        };
        self.pending = None;
        match result {
            Ok(items) => hosts.clone_from(items),
            Err(error) => self.error = error.message().into(),
        }
        true
    }

    pub(super) fn reset_discovery(&mut self, c: &mut Context) -> bool {
        let Some(AddPage { serial, hosts }) = self.add.as_mut() else {
            return false;
        };
        if serial.take().is_none() {
            return false;
        }
        hosts.clear();
        self.cancel(c);
        self.error = "网络已更改，请重新扫描或手动输入地址".into();
        true
    }

    pub(super) fn end_discovery(&mut self, c: &mut Context) {
        if let Some(AddPage { serial, hosts }) = self.add.as_mut() {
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
    fn discovery_starts_on_add_and_late_results_do_not_repopulate_a_page() {
        let mut network = Network {
            add: Some(AddPage::default()),
            ..Default::default()
        };
        let found = Ok(vec![DiscoveredHost {
            host: "192.0.2.8".into(),
            port: 1445,
            name: "My NAS".into(),
            details: "Linux".into(),
            protocol: DiscoveryProtocol::Smb,
        }]);
        assert!(!network.discovery_result(1, &found));
        assert!(network.pending.is_none());
        network.add = Some(AddPage {
            serial: Some(2),
            hosts: Vec::new(),
        });
        network.pending = Some((2, NetworkQuery::Discover));
        assert!(!network.discovery_result(1, &found));
        let page = network.add.as_ref().unwrap().page(true, false);
        assert_eq!(page.fields[0].key, "manual");
        assert!(network.discovery_result(2, &found));
        let page = network.add.as_ref().unwrap().page(false, false);
        assert_eq!(page.fields[0].key, "manual");
        assert_eq!(page.fields[1].label, "My NAS");
        assert!(page.fields.iter().all(|f| f.control == Control::Link));
        assert_eq!(page.fields[1].detail, "192.0.2.8:1445  ·  Linux");
        assert_eq!(page.fields[2].key, "webdav");
        assert_eq!(page.fields[3].key, "ftps");
        assert_eq!(page.fields.len(), 4);
        assert!(!network.discovery_result(2, &found));
    }
}
