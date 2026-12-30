use super::*;

impl Migration {
    fn candidates(settings: &Settings) -> Vec<&wdeck_proxy::Profile> {
        settings
            .profiles()
            .iter()
            .filter(|p| {
                ASSIGNMENTS
                    .iter()
                    .any(|(scope, _, _)| settings.selected(*scope) == Some(&p.id))
            })
            .collect()
    }

    fn targets<'a>(facts: &'a Networks, source: Option<&'a Target>) -> Vec<&'a Network> {
        let mut rows = Vec::new();
        for n in source
            .map(|t| &t.network)
            .into_iter()
            .chain(facts.primary())
            .chain(&facts.profiles)
        {
            if n.kind == Kind::Saved && rows.iter().all(|r: &&Network| r.uuid != n.uuid) {
                rows.push(n);
            }
        }
        rows
    }

    pub(super) fn page(
        &self,
        settings: &Settings,
        facts: &Networks,
        source: Option<&Target>,
    ) -> Page {
        let mut page = Page::new("proxy.migration", "按网络使用代理")
            .note("原功能开关将保留，其他未设置的网络将直连。稍后处理会继续使用原配置。");
        for (scope, key, label) in assignments(integration::external_hooks_supported()) {
            if let Some(id) = settings.selected(scope) {
                page.push(
                    Field::new(key, label)
                        .value(networks::profile_name(settings, id))
                        .readonly(),
                );
            }
        }
        let profiles = Self::candidates(settings);
        let targets = Self::targets(facts, source);
        if !profiles.is_empty() {
            if !targets.is_empty() {
                page.push(
                    Field::new("network", "已保存的网络")
                        .choice(targets.iter().map(|n| networks::label(n)), self.network),
                );
                page.push(
                    Field::new("profile", "使用原代理")
                        .choice(profiles.iter().map(|p| p.name.as_str()), self.profile),
                );
            } else {
                page.push(Field::new("empty", "请选择已保存的网络，或稍后处理").readonly());
            }
            facts.paging(&mut page);
        }
        page.push(
            Field::new("migrate", "确认迁移")
                .confirm(Emphasis::Primary)
                .off(!profiles.is_empty() && targets.is_empty()),
        );
        page.push(Field::new("later", "稍后处理").cancel());
        page
    }

    pub(super) fn prepare(
        &self,
        settings: &Settings,
        facts: &Networks,
        source: Option<&Target>,
        epoch: Option<Epoch>,
    ) -> std::io::Result<(Settings, Option<Target>)> {
        let mut next = settings.clone();
        let profiles = Self::candidates(settings);
        if profiles.is_empty() {
            next.migrate_to_network(None)?;
            return Ok((next, None));
        }
        let gone = || std::io::Error::other("迁移目标已变化");
        let n = *Self::targets(facts, source)
            .get(self.network)
            .ok_or_else(gone)?;
        let profile = profiles.get(self.profile).ok_or_else(gone)?;
        next.migrate_to_network(Some((&NetworkKey::from(n), &profile.id)))?;
        let primary = source.is_none() && facts.primary() == Some(n);
        let mut network = n.clone();
        if !primary {
            network.active.clear();
        }
        Ok((
            next,
            Some(Target {
                network,
                primary,
                epoch,
            }),
        ))
    }
}
