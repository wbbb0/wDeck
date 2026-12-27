//! The field is the only focus stop. Editing and choosing a sourced value
//! have separate page permissions so X cannot be interpreted as a text reset.
use super::*;

enum PickValue {
    Work(usize, usize),
    Local(&'static str),
}
struct PickRow {
    value: String,
    sources: Vec<String>,
    pick: PickValue,
}

fn picks(t: &Task, key: &str) -> Vec<PickRow> {
    let mut out: Vec<PickRow> = Vec::new();
    let mut add = |value: String, origin: String, pick| {
        if value.is_empty()
            || key == "aliases"
                && (t.details.aliases.len() >= 32 || t.details.aliases.contains(&value))
        {
            return;
        }
        if let Some(existing) = out.iter_mut().find(|p| p.value == value) {
            if !existing.sources.contains(&origin) {
                existing.sources.push(origin);
            }
        } else {
            out.push(PickRow {
                value,
                sources: vec![origin],
                pick,
            });
        }
    };
    for (group, work) in provider_works(t).enumerate() {
        for (index, value) in choices(work, key).into_iter().enumerate() {
            add(value, source_label(work), PickValue::Work(group, index));
        }
    }
    if let Some(pe) = &t.pe {
        let value = match key {
            "maker" => &pe.evidence.company_name,
            "name" => &pe.evidence.product_name,
            _ => &None,
        };
        if let Some(v) = value {
            add(v.clone(), "EXE".into(), PickValue::Local("EXE"));
        }
    }
    if let Some(nup) = t.nup.as_ref().filter(|_| matches!(key, "name" | "aliases")) {
        for title in nup.title.iter().chain(&nup.aliases) {
            add(title.clone(), "NUP".into(), PickValue::Local("本体资料"));
        }
    }
    out
}

fn metadata_field(t: &Task, key: &str) -> Field {
    let current = chosen(t, key);
    let mut hints = Vec::new();
    if let Some(source) = t.details.provenance.get(key) {
        hints.push(source.clone());
    }
    if key == "maker" && t.details.makers.len() > 1 {
        hints.push(format!("共 {} 个制作组", t.details.makers.len()));
    }
    if key == "released" {
        hints.push("年、年月或日期".into());
    }
    if key == "aliases" {
        hints.push("多项用「 / 」分隔".into());
    }
    if current.is_empty() && hints.is_empty() {
        hints.push("未填写".into());
    }
    let limit = match key {
        "released" => 10,
        "aliases" => 32 * 243,
        _ => 240,
    };
    let mut field = Field::new(key, field_name(key))
        .edit(limit)
        .value(current)
        .note(hints.join(" · "))
        .keep_edit();
    if key == "maker"
        || key == "aliases" && !t.details.aliases.is_empty()
        || !picks(t, key).is_empty()
    {
        field = field.details(format!("pick-{key}"));
    }
    field
}

pub(super) fn basic(page: &mut Page, t: &Task) {
    let index = GAME_CATEGORIES
        .iter()
        .position(|(c, _)| *c == t.category)
        .unwrap_or(GAME_CATEGORIES.len() - 1);
    page.row([
        metadata_field(t, "name"),
        Field::new("category", "游戏分类")
            .choice(
                GAME_CATEGORIES.iter().map(|(id, s)| format!("{id} · {s}")),
                index,
            )
            .keep_edit(),
    ]);
    page.row([metadata_field(t, "maker"), metadata_field(t, "released")]);
    page.push(metadata_field(t, "aliases"));
    if t.managed_target().is_ok_and(|p| p.is_some()) {
        page.note = "改变分类需要另外确认移动，可在预览中撤销分类修改".into();
    }
}

pub(super) fn menu(page: &mut Page, t: &Task, k: &str) {
    page.title = field_name(k).into();
    if k == "maker" {
        if t.editor.append {
            page.push(Field::new("extra-maker", "新制作组").edit(240).keep_edit());
        } else if !t.maker.is_empty() && t.details.makers.len() < 12 {
            page.push(action("add-maker", "添加其他制作组"));
        }
        page.push(action("known-makers", "选择已有制作组"));
    }
    for (i, row) in picks(t, k).into_iter().enumerate() {
        page.push(action(&format!("value-{i}"), &row.value).note(row.sources.join(" · ")));
    }
    if k == "maker" {
        for (i, m) in t.details.makers.iter().enumerate() {
            page.push(action(
                &format!("drop-maker-{i}"),
                &format!("移除 {}", m.name),
            ));
        }
    }
    if k == "aliases" {
        for (i, a) in t.details.aliases.iter().enumerate() {
            page.push(action(&format!("drop-alias-{i}"), &format!("移除 {a}")));
        }
    }
    if k != "name" && !chosen(t, k).is_empty() {
        page.push(action("clear-field", "清空此项"));
    }
}

impl Task {
    pub(super) fn apply_pick(&mut self, db: &Connection, index: usize) -> Result<()> {
        let Overlay::Field(key) = self.editor.overlay.clone() else {
            return Ok(());
        };
        let row = picks(self, &key)
            .into_iter()
            .nth(index)
            .ok_or_else(|| anyhow!("候选已变化"))?;
        match row.pick {
            PickValue::Work(group, n) => {
                self.remember_fields();
                self.adopt_candidate(db, &key, group, n)
            }
            PickValue::Local(origin) => self.write_text(db, &key, &row.value, origin),
        }
    }

    pub(super) fn write_text(
        &mut self,
        db: &Connection,
        k: &str,
        value: &str,
        origin: &str,
    ) -> Result<()> {
        let v = value.trim();
        match k {
            "name" if v.is_empty() => self.message = "游戏名称不能为空".into(),
            "released" if !valid_date(v) => {
                self.message = "请填写有效日期，如 2024、2024-02 或 2024-02-29".into()
            }
            "extra-maker" if v.is_empty() => self.message = "请填写制作组名称".into(),
            _ => {}
        }
        if !self.message.is_empty() {
            return Ok(());
        }
        self.remember_fields();
        match k {
            "maker" | "extra-maker" => {
                return self.propose(
                    db,
                    Maker {
                        name: v.into(),
                        ..Default::default()
                    },
                    origin.into(),
                )
            }
            "name" => {
                self.name = v.into();
                self.editor.auto_title = false;
            }
            "released" => self.details.released = v.into(),
            "aliases" if origin == "手动" => {
                let mut aliases = Vec::new();
                for alias in v.split(" / ").map(str::trim).filter(|s| !s.is_empty()) {
                    if alias.chars().count() > 240 || aliases.len() >= 32 {
                        self.message = "最多 32 个别名，每项不超过 240 字".into();
                        return Ok(());
                    }
                    if !aliases.iter().any(|a| a == alias) {
                        aliases.push(alias.to_owned());
                    }
                }
                self.details.aliases = aliases;
            }
            "aliases" => self.details.aliases.push(v.into()),
            _ => return Ok(()),
        }
        self.details.provenance.insert(k.into(), origin.into());
        self.editor.overlay = Overlay::None;
        Ok(())
    }
}
